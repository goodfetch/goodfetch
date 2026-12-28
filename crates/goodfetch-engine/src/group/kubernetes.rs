//! Daemon groups on Kubernetes (ADR 0055, issue 247):
//! - Joins pods using a projected Kubernetes `ServiceAccount` token of audience
//!   `goodfetch-group`, checked by the Lead Daemon through `TokenReview`
//!   together with the pod's name and owning `StatefulSet` (no join token
//!   stored).
//! - Reads the pod's own `StatefulSet` on drain to distinguish restart from
//!   scale-down removal (`pod_ordinal >= spec.replicas`).
//! - Confirms the Lead Daemon's lead epoch from the `StatefulSet`'s
//!   `spec.template` and self-fences when it cannot re-read it within the lease
//!   period (`30s` by default) or when a re-read no longer names it.
//! - Waits until a former Lead Daemon's pod is gone (plus one lease period on
//!   force-delete) or recreated from a template that no longer names it before
//!   a promoted pod takes the new lead epoch.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::connection::TIMEOUT_HELLO;
use goodfetch_protocol::group::{
    GROUP_KUBERNETES_API_URL, GROUP_KUBERNETES_CA_PATH, GROUP_KUBERNETES_JOIN_TOKEN_PATH,
    GROUP_KUBERNETES_LEASE_PERIOD, GROUP_KUBERNETES_NAMESPACE, GROUP_KUBERNETES_POD_NAME,
    GROUP_KUBERNETES_STATEFULSET, GROUP_KUBERNETES_TOKEN_PATH, KUBERNETES_JOIN_AUDIENCE,
    KUBERNETES_LEAD_ANNOTATION, KUBERNETES_LEAD_ENV,
};
use http_body_util::{BodyExt as _, Full, LengthLimitError, Limited};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsConnector;
use url::Url;

use crate::call_error::CallError;
use crate::clock::Clock;
use crate::group::authority::GroupMemberName;
use crate::group::errors::former_lead_running;
use crate::settings::{Resolved, get_or_default};
use crate::tasks::BlockingThreads;
use crate::transport::connect_peer;

/// Standard Kubernetes in-cluster `ServiceAccount` namespace file.
const DEFAULT_NAMESPACE_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/namespace";
/// Maximum Kubernetes API response body size read into memory (1 MiB).
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Configuration for a Daemon group pod running in a Kubernetes `StatefulSet`.
#[derive(Clone, Debug)]
pub struct KubernetesConfig {
    /// Kubernetes API server base URL (e.g. `https://10.96.0.1:443`).
    pub api_url: String,
    /// Explicitly configured namespace (`group.kubernetes.namespace` or
    /// `POD_NAMESPACE`). When `None`, reads the in-cluster `ServiceAccount`
    /// namespace file and falls back to `"default"` only if absent.
    pub namespace: Option<String>,
    /// Name of the owning `StatefulSet`.
    pub statefulset: String,
    /// Name of this pod within the `StatefulSet` (e.g. `goodfetch-0`).
    pub pod_name: String,
    /// Path to the pod's `ServiceAccount` bearer token for API calls.
    /// When `None` (unauthenticated test endpoints only), omits `Authorization`.
    pub token_path: Option<PathBuf>,
    /// Path to the Kubernetes cluster CA bundle PEM file.
    pub ca_path: PathBuf,
    /// Path to the projected `ServiceAccount` token of audience `goodfetch-group`.
    pub join_token_path: PathBuf,
    /// Lease period within which the Lead Daemon must re-read its `StatefulSet`
    /// or stop acting as Lead Daemon (`30s` by default).
    pub lease_period: Duration,
    /// Per-request timeout when talking to the Kubernetes API server, derived
    /// from `timeout.hello` (`5s` by default; ADR 0059).
    pub request_timeout: Duration,
}

impl KubernetesConfig {
    /// Resolves Kubernetes mode configuration from `resolved` settings and the
    /// process environment map. Returns `None` when `group.kubernetes.statefulset`
    /// is unset (VM mode).
    #[must_use]
    pub fn from_settings(
        resolved: &Resolved,
        environment: &BTreeMap<OsString, OsString>,
        fallback_pod_name: &str,
    ) -> Option<Self> {
        let statefulset = resolved
            .get::<Option<&str>>(&GROUP_KUBERNETES_STATEFULSET)
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_owned();

        let api_url = resolved
            .get::<Option<&str>>(&GROUP_KUBERNETES_API_URL)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| in_cluster_api_url(environment))?;

        let namespace = resolved
            .get::<Option<&str>>(&GROUP_KUBERNETES_NAMESPACE)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| env_str(environment, "POD_NAMESPACE"));

        // Explicit setting overrides environment variables (ADR 0083).
        let pod_name = resolved
            .get::<Option<&str>>(&GROUP_KUBERNETES_POD_NAME)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| env_str(environment, "POD_NAME"))
            .or_else(|| env_str(environment, crate::group::drain::POD_NAME_ENV))
            .unwrap_or_else(|| fallback_pod_name.to_owned());

        let token_path = get_or_default::<&str>(Some(resolved), &GROUP_KUBERNETES_TOKEN_PATH);
        let ca_path = get_or_default::<&str>(Some(resolved), &GROUP_KUBERNETES_CA_PATH);
        let join_token_path =
            get_or_default::<&str>(Some(resolved), &GROUP_KUBERNETES_JOIN_TOKEN_PATH);
        let lease_period: Duration = get_or_default(Some(resolved), &GROUP_KUBERNETES_LEASE_PERIOD);
        let request_timeout = crate::waits::at_least_one_ms(get_or_default::<Duration>(
            Some(resolved),
            &TIMEOUT_HELLO,
        ));

        Some(Self {
            api_url,
            namespace,
            statefulset,
            pod_name,
            token_path: Some(PathBuf::from(token_path)),
            ca_path: PathBuf::from(ca_path),
            join_token_path: PathBuf::from(join_token_path),
            lease_period,
            request_timeout,
        })
    }
}

fn env_str(environment: &BTreeMap<OsString, OsString>, key: &str) -> Option<String> {
    environment
        .get(OsStr::new(key))
        .and_then(|v| v.to_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn in_cluster_api_url(environment: &BTreeMap<OsString, OsString>) -> Option<String> {
    let host = env_str(environment, "KUBERNETES_SERVICE_HOST")?;
    let port = env_str(environment, "KUBERNETES_SERVICE_PORT").unwrap_or_else(|| "443".to_owned());
    if host.contains(':') {
        Some(format!("https://[{host}]:{port}"))
    } else {
        Some(format!("https://{host}:{port}"))
    }
}

/// Failure talking to or validating against the Kubernetes API.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum KubernetesError {
    /// Invalid API URL or request construction error.
    #[error("invalid Kubernetes API URL `{url}`: {message}")]
    InvalidUrl {
        /// The configured URL.
        url: String,
        /// Reason it could not be used.
        message: String,
    },
    /// Reading a `ServiceAccount` token or CA file failed.
    #[error("could not read Kubernetes file `{path}`: {message}")]
    File {
        /// Path that failed to read.
        path: String,
        /// I/O error text.
        message: String,
    },
    /// Network, TLS, or HTTP transport error talking to the API server.
    #[error("Kubernetes API request `{path}` failed: {message}")]
    Transport {
        /// Request path.
        path: String,
        /// Underlying failure message.
        message: String,
    },
    /// Non-success HTTP status returned by the Kubernetes API.
    #[error("Kubernetes API `{path}` answered HTTP {status}")]
    HttpStatus {
        /// Request path.
        path: String,
        /// HTTP status code.
        status: u16,
    },
    /// Unexpected JSON response payload.
    #[error("Kubernetes API `{path}` returned unreadable JSON: {message}")]
    Decode {
        /// Request path.
        path: String,
        /// Parse error message.
        message: String,
    },
    /// `TokenReview` or pod ownership check refused a joining pod.
    #[error("{0}")]
    JoinRefused(String),
}

/// Verified Kubernetes pod identity from `TokenReview` + pod ownership lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedPodJoin {
    /// Authenticated pod name.
    pub pod_name: String,
    /// Authenticated pod UID when supplied by `TokenReview`.
    pub pod_uid: Option<String>,
    /// Owning `StatefulSet` name confirmed on the pod.
    pub statefulset: String,
}

/// Relevant fields of the Daemon group's `StatefulSet`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatefulSetState {
    /// Desired replica count (`spec.replicas`, defaulting to 1 per Kubernetes).
    pub replicas: u32,
    /// Pod named as Lead Daemon by `spec.template` (`goodfetch.io/lead`
    /// annotation or `GOODFETCH_GROUP_LEAD` container env var).
    pub lead_pod: Option<String>,
    /// `status.updateRevision`, if reported.
    pub update_revision: Option<String>,
}

/// Relevant fields of a pod in the `StatefulSet`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodState {
    /// Pod name (`metadata.name`).
    pub name: String,
    /// Pod UID (`metadata.uid`).
    pub uid: Option<String>,
    /// Pod phase (`status.phase`, e.g. `Running`, `Succeeded`, `Failed`).
    pub phase: Option<String>,
    /// Lead pod name carried by this pod's template (annotation or env var).
    pub lead_marker: Option<String>,
    /// Owning `StatefulSet` name from `metadata.ownerReferences`.
    pub owner_statefulset: Option<String>,
}

/// Concrete client for Kubernetes `TokenReview`, `StatefulSet`, and `Pod` APIs.
#[derive(Clone)]
pub struct KubernetesClient {
    config: KubernetesConfig,
    clock: Clock,
    blocking: BlockingThreads,
}

impl KubernetesClient {
    /// Creates a client for `config` using `clock` and `blocking`.
    #[must_use]
    pub fn new(config: KubernetesConfig, clock: Clock, blocking: BlockingThreads) -> Self {
        Self {
            config,
            clock,
            blocking,
        }
    }

    /// The resolved Kubernetes configuration.
    #[must_use]
    pub fn config(&self) -> &KubernetesConfig {
        &self.config
    }

    /// Reads the projected `ServiceAccount` join token file (audience
    /// `goodfetch-group`) on the blocking pool.
    ///
    /// # Errors
    ///
    /// [`KubernetesError::File`] if the token file cannot be read or is empty.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: performs only a read-only file read with no side effects.
    pub async fn read_join_token(
        &self,
        override_path: Option<&str>,
    ) -> Result<SecretString, KubernetesError> {
        let path = override_path.map_or_else(|| self.config.join_token_path.clone(), PathBuf::from);
        read_secret_file(&self.blocking, path).await
    }

    /// Verifies a joining pod's projected `ServiceAccount` token through
    /// Kubernetes `TokenReview` (audience `goodfetch-group`) and confirms the
    /// pod's name and owning `StatefulSet` (ADR 0055).
    ///
    /// # Errors
    ///
    /// [`KubernetesError::JoinRefused`] when the token is unauthenticated,
    /// lacks audience `goodfetch-group`, names another pod, or the pod does
    /// not belong to this `StatefulSet`.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: performs only idempotent Kubernetes API reads/reviews and
    /// mutates no local state.
    pub async fn verify_pod_join(
        &self,
        projected_token: &SecretString,
        expected_pod_name: &str,
    ) -> Result<VerifiedPodJoin, KubernetesError> {
        if GroupMemberName::new(expected_pod_name).is_err() {
            return Err(KubernetesError::JoinRefused(format!(
                "invalid Kubernetes pod name `{expected_pod_name}`"
            )));
        }
        let review_body = json!({
            "apiVersion": "authentication.k8s.io/v1",
            "kind": "TokenReview",
            "spec": {
                "token": projected_token.expose_secret(),
                "audiences": [KUBERNETES_JOIN_AUDIENCE],
            },
        });
        let (status, body) = self
            .request(
                Method::POST,
                "/apis/authentication.k8s.io/v1/tokenreviews",
                Some(serde_json::to_vec(&review_body).expect("invariant: TokenReview JSON")),
            )
            .await?;
        if !status.is_success() {
            return Err(KubernetesError::HttpStatus {
                path: "/apis/authentication.k8s.io/v1/tokenreviews".to_owned(),
                status: status.as_u16(),
            });
        }
        let review: TokenReviewResponse =
            serde_json::from_slice(&body).map_err(|error| KubernetesError::Decode {
                path: "/apis/authentication.k8s.io/v1/tokenreviews".to_owned(),
                message: error.to_string(),
            })?;
        let status = review.status.unwrap_or_default();
        if !status.authenticated {
            let reason = status
                .error
                .unwrap_or_else(|| "TokenReview returned authenticated=false".to_owned());
            return Err(KubernetesError::JoinRefused(format!(
                "Kubernetes TokenReview rejected the projected ServiceAccount token: {reason}"
            )));
        }
        if !status
            .audiences
            .iter()
            .any(|aud| aud == KUBERNETES_JOIN_AUDIENCE)
        {
            return Err(KubernetesError::JoinRefused(format!(
                "projected ServiceAccount token does not carry required audience `{KUBERNETES_JOIN_AUDIENCE}`"
            )));
        }
        let extra = status.user.as_ref().and_then(|u| u.extra.as_ref());
        let token_pod_name = extra
            .and_then(|m| m.get("authentication.kubernetes.io/pod-name"))
            .and_then(|vals| vals.first())
            .map(String::as_str);
        if token_pod_name != Some(expected_pod_name) {
            return Err(KubernetesError::JoinRefused(format!(
                "projected ServiceAccount token pod-name `{}` does not match joining member `{expected_pod_name}`",
                token_pod_name.unwrap_or("<missing>")
            )));
        }
        let token_pod_uid = extra
            .and_then(|m| m.get("authentication.kubernetes.io/pod-uid"))
            .and_then(|vals| vals.first())
            .cloned();

        // Confirm the pod exists in our namespace and is owned by our StatefulSet.
        let ns = self.resolved_namespace().await;
        let pod = self.read_pod(expected_pod_name).await?.ok_or_else(|| {
            KubernetesError::JoinRefused(format!(
                "pod `{expected_pod_name}` was not found in namespace `{ns}`",
            ))
        })?;
        if pod.owner_statefulset.as_deref() != Some(self.config.statefulset.as_str()) {
            return Err(KubernetesError::JoinRefused(format!(
                "pod `{expected_pod_name}` is owned by StatefulSet `{}`, not `{}`",
                pod.owner_statefulset.as_deref().unwrap_or("<none>"),
                self.config.statefulset
            )));
        }
        if let (Some(expected_uid), Some(actual_uid)) = (&token_pod_uid, &pod.uid)
            && expected_uid != actual_uid
        {
            return Err(KubernetesError::JoinRefused(format!(
                "pod `{expected_pod_name}` UID `{actual_uid}` does not match TokenReview pod-uid `{expected_uid}`"
            )));
        }

        Ok(VerifiedPodJoin {
            pod_name: expected_pod_name.to_owned(),
            pod_uid: token_pod_uid,
            statefulset: self.config.statefulset.clone(),
        })
    }

    /// Reads the Daemon group's `StatefulSet` to inspect `spec.replicas` and
    /// `spec.template`'s `lead` pod designation (ADR 0055).
    ///
    /// # Errors
    ///
    /// [`KubernetesError`] if the API server cannot be reached or returns an
    /// error status or unreadable body.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: performs only a read-only GET request with no side effects.
    pub async fn read_statefulset(&self) -> Result<StatefulSetState, KubernetesError> {
        let ns = self.resolved_namespace().await;
        let path = format!(
            "/apis/apps/v1/namespaces/{ns}/statefulsets/{}",
            self.config.statefulset
        );
        let (status, body) = self.request(Method::GET, &path, None).await?;
        if !status.is_success() {
            return Err(KubernetesError::HttpStatus {
                path,
                status: status.as_u16(),
            });
        }
        let raw: StatefulSetResponse =
            serde_json::from_slice(&body).map_err(|error| KubernetesError::Decode {
                path,
                message: error.to_string(),
            })?;
        let replicas = raw.spec.as_ref().and_then(|s| s.replicas).unwrap_or(1);
        let lead_pod = raw
            .spec
            .as_ref()
            .and_then(|s| s.template.as_ref())
            .and_then(extract_template_lead);
        let update_revision = raw.status.and_then(|s| s.update_revision);
        Ok(StatefulSetState {
            replicas,
            lead_pod,
            update_revision,
        })
    }

    /// Reads one pod in the `StatefulSet`'s namespace; returns `Ok(None)` when
    /// the pod is gone (`404 Not Found`).
    ///
    /// # Errors
    ///
    /// [`KubernetesError`] on invalid pod name, transport, HTTP error other
    /// than 404, or decode failure.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: performs only a read-only GET request with no side effects.
    pub async fn read_pod(&self, pod_name: &str) -> Result<Option<PodState>, KubernetesError> {
        let valid_name = GroupMemberName::new(pod_name).map_err(|_| {
            KubernetesError::JoinRefused(format!("invalid Kubernetes pod name `{pod_name}`"))
        })?;
        let ns = self.resolved_namespace().await;
        let path = format!("/api/v1/namespaces/{ns}/pods/{}", valid_name.as_str());
        let (status, body) = self.request(Method::GET, &path, None).await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(KubernetesError::HttpStatus {
                path,
                status: status.as_u16(),
            });
        }
        let raw: PodResponse =
            serde_json::from_slice(&body).map_err(|error| KubernetesError::Decode {
                path,
                message: error.to_string(),
            })?;
        let owner_statefulset = raw
            .metadata
            .owner_references
            .iter()
            .find_map(|owner| (owner.kind == "StatefulSet").then(|| owner.name.clone()));
        let lead_marker = extract_pod_lead(Some(&raw.metadata.annotations), raw.spec.as_ref());
        Ok(Some(PodState {
            name: raw.metadata.name,
            uid: raw.metadata.uid,
            phase: raw.status.and_then(|s| s.phase),
            lead_marker,
            owner_statefulset,
        }))
    }

    /// Checks that `former_lead_pod` is gone or recreated from a template that
    /// no longer names it as lead before a promoted pod takes the new lead
    /// epoch (ADR 0055). When `force_deleted` is true and the pod is gone,
    /// waits one `lease_period` so a cut-off former Lead Daemon on an
    /// unreachable node has self-fenced before the new epoch begins.
    ///
    /// # Errors
    ///
    /// [`CallError`] (`former_lead_running`) if the former Lead Daemon's pod
    /// still exists with a template naming it as lead, or if the Kubernetes API
    /// cannot confirm its state.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: performs only a read-only pod lookup and an optional sleep;
    /// dropping the future leaves no partial state.
    pub async fn verify_former_lead_cleared(
        &self,
        former_lead_pod: &str,
        force_deleted: bool,
    ) -> Result<(), CallError> {
        let pod = self.read_pod(former_lead_pod).await.map_err(|error| {
            former_lead_running(format!(
                "Could not verify former Lead Daemon pod `{former_lead_pod}` via Kubernetes API: {error}"
            ))
        })?;
        match pod {
            None => {
                if force_deleted && !self.config.lease_period.is_zero() {
                    self.clock.sleep(self.config.lease_period).await;
                }
                Ok(())
            }
            Some(state) => {
                let terminal = matches!(state.phase.as_deref(), Some("Succeeded" | "Failed"));
                let recreated_without_lead = state.lead_marker.as_deref() != Some(former_lead_pod);
                if terminal || recreated_without_lead {
                    Ok(())
                } else {
                    Err(former_lead_running(format!(
                        "Former Lead Daemon pod `{former_lead_pod}` is still running from a template that names it as lead: wait for it to be deleted or recreated from the updated StatefulSet template."
                    )))
                }
            }
        }
    }

    async fn resolved_namespace(&self) -> String {
        if let Some(ns) = &self.config.namespace {
            return ns.clone();
        }
        read_trimmed_file(&self.blocking, PathBuf::from(DEFAULT_NAMESPACE_PATH))
            .await
            .unwrap_or_else(|_| "default".to_owned())
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, Vec<u8>), KubernetesError> {
        let url =
            Url::parse(&self.config.api_url).map_err(|error| KubernetesError::InvalidUrl {
                url: self.config.api_url.clone(),
                message: error.to_string(),
            })?;
        let host = url
            .host_str()
            .ok_or_else(|| KubernetesError::InvalidUrl {
                url: self.config.api_url.clone(),
                message: "missing host".to_owned(),
            })?
            .to_owned();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| KubernetesError::InvalidUrl {
                url: self.config.api_url.clone(),
                message: "unsupported scheme".to_owned(),
            })?;
        let authority = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let host_header =
            if (url.scheme() == "https" && port == 443) || (url.scheme() == "http" && port == 80) {
                host.clone()
            } else {
                authority.clone()
            };
        let bearer = match &self.config.token_path {
            Some(path) => Some(read_secret_file(&self.blocking, path.clone()).await?),
            None => None,
        };
        let full_path = format!("{}{}", url.path().trim_end_matches('/'), path);

        let mut req_builder = Request::builder()
            .method(method)
            .uri(&full_path)
            .header("host", host_header)
            .header("accept", "application/json");
        if let Some(token) = bearer {
            req_builder =
                req_builder.header("authorization", format!("Bearer {}", token.expose_secret()));
        }
        if body.is_some() {
            req_builder = req_builder.header("content-type", "application/json");
        }
        let req = req_builder
            .body(Full::new(Bytes::from(body.unwrap_or_default())))
            .map_err(|error| KubernetesError::Transport {
                path: path.to_owned(),
                message: error.to_string(),
            })?;

        let send = async {
            let stream =
                connect_peer(&authority)
                    .await
                    .map_err(|error| KubernetesError::Transport {
                        path: path.to_owned(),
                        message: error.to_string(),
                    })?;
            match url.scheme() {
                "http" => send_http1(stream, req, path).await,
                "https" => {
                    let ca_bytes =
                        read_file_bytes(&self.blocking, self.config.ca_path.clone()).await?;
                    let tls = build_tls_connector(&ca_bytes, path)?;
                    let server_name = ServerName::try_from(host).map_err(|error| {
                        KubernetesError::InvalidUrl {
                            url: self.config.api_url.clone(),
                            message: error.to_string(),
                        }
                    })?;
                    let tls_stream = tls.connect(server_name, stream).await.map_err(|error| {
                        KubernetesError::Transport {
                            path: path.to_owned(),
                            message: error.to_string(),
                        }
                    })?;
                    send_http1(tls_stream, req, path).await
                }
                other => Err(KubernetesError::InvalidUrl {
                    url: self.config.api_url.clone(),
                    message: format!("unsupported scheme `{other}`"),
                }),
            }
        };

        tokio::select! {
            result = send => result,
            () = self.clock.sleep(self.config.request_timeout) => Err(KubernetesError::Transport {
                path: path.to_owned(),
                message: "Kubernetes API request timed out".to_owned(),
            }),
        }
    }
}

async fn send_http1<S>(
    stream: S,
    req: Request<Full<Bytes>>,
    path: &str,
) -> Result<(StatusCode, Vec<u8>), KubernetesError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|error| KubernetesError::Transport {
            path: path.to_owned(),
            message: error.to_string(),
        })?;

    let request_fut = async move {
        let response =
            sender
                .send_request(req)
                .await
                .map_err(|error| KubernetesError::Transport {
                    path: path.to_owned(),
                    message: error.to_string(),
                })?;
        let status = response.status();
        let collected = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map_err(|error| {
                if error.downcast_ref::<LengthLimitError>().is_some() {
                    KubernetesError::Decode {
                        path: path.to_owned(),
                        message: format!("response exceeded {MAX_RESPONSE_BYTES} bytes"),
                    }
                } else {
                    KubernetesError::Transport {
                        path: path.to_owned(),
                        message: error.to_string(),
                    }
                }
            })?;
        let bytes = collected.to_bytes();
        Ok((status, bytes.to_vec()))
    };

    tokio::pin!(request_fut);
    tokio::pin!(conn);

    // Drive the HTTP/1.1 connection driver alongside the single request so no
    // detached task is spawned (ADR 0038).
    let mut conn_done = false;
    loop {
        tokio::select! {
            res = &mut request_fut => return res,
            conn_res = &mut conn, if !conn_done => {
                conn_done = true;
                if let Err(error) = conn_res {
                    return Err(KubernetesError::Transport {
                        path: path.to_owned(),
                        message: error.to_string(),
                    });
                }
            }
        }
    }
}

fn build_tls_connector(ca_pem: &[u8], path: &str) -> Result<TlsConnector, KubernetesError> {
    let mut roots = RootCertStore::empty();
    let mut added = 0_usize;
    for cert in CertificateDer::pem_slice_iter(ca_pem) {
        let der = cert.map_err(|error| KubernetesError::Transport {
            path: path.to_owned(),
            message: format!("invalid Kubernetes CA PEM: {error}"),
        })?;
        roots.add(der).map_err(|error| KubernetesError::Transport {
            path: path.to_owned(),
            message: format!("could not add Kubernetes CA certificate: {error}"),
        })?;
        added += 1;
    }
    if added == 0 {
        return Err(KubernetesError::Transport {
            path: path.to_owned(),
            message: "Kubernetes CA bundle contains no certificates".to_owned(),
        });
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads Kubernetes ServiceAccount files inside owner.blocking, never on an async worker"
)]
async fn read_trimmed_file(
    blocking: &BlockingThreads,
    path: PathBuf,
) -> Result<String, KubernetesError> {
    let display = path.display().to_string();
    let raw = blocking
        .run(move || std::fs::read_to_string(&path))
        .await
        .map_err(|error| KubernetesError::File {
            path: display.clone(),
            message: error.to_string(),
        })?;
    let trimmed = raw.trim().to_owned();
    if trimmed.is_empty() {
        return Err(KubernetesError::File {
            path: display,
            message: "file is empty".to_owned(),
        });
    }
    Ok(trimmed)
}

async fn read_secret_file(
    blocking: &BlockingThreads,
    path: PathBuf,
) -> Result<SecretString, KubernetesError> {
    read_trimmed_file(blocking, path)
        .await
        .map(SecretString::from)
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads Kubernetes CA bundle inside owner.blocking, never on an async worker"
)]
async fn read_file_bytes(
    blocking: &BlockingThreads,
    path: PathBuf,
) -> Result<Vec<u8>, KubernetesError> {
    let display = path.display().to_string();
    blocking
        .run(move || std::fs::read(&path))
        .await
        .map_err(|error| KubernetesError::File {
            path: display,
            message: error.to_string(),
        })
}

fn extract_template_lead(template: &PodTemplateSpec) -> Option<String> {
    extract_pod_lead(
        template.metadata.as_ref().map(|m| &m.annotations),
        template.spec.as_ref(),
    )
}

fn extract_pod_lead(
    annotations: Option<&BTreeMap<String, String>>,
    spec: Option<&PodSpec>,
) -> Option<String> {
    if let Some(lead) = annotations
        .and_then(|a| a.get(KUBERNETES_LEAD_ANNOTATION))
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(lead.to_owned());
    }
    spec.and_then(|spec| {
        spec.containers.iter().find_map(|container| {
            container.env.iter().find_map(|var| {
                (var.name == KUBERNETES_LEAD_ENV)
                    .then(|| {
                        var.value
                            .as_deref()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                    })
                    .flatten()
                    .map(str::to_owned)
            })
        })
    })
}

#[derive(Deserialize)]
struct TokenReviewResponse {
    status: Option<TokenReviewStatus>,
}

#[derive(Default, Deserialize)]
struct TokenReviewStatus {
    #[serde(default)]
    authenticated: bool,
    #[serde(default)]
    audiences: Vec<String>,
    user: Option<TokenReviewUser>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct TokenReviewUser {
    extra: Option<BTreeMap<String, Vec<String>>>,
}

#[derive(Deserialize)]
struct StatefulSetResponse {
    spec: Option<StatefulSetSpec>,
    status: Option<StatefulSetStatus>,
}

#[derive(Deserialize)]
struct StatefulSetSpec {
    replicas: Option<u32>,
    template: Option<PodTemplateSpec>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatefulSetStatus {
    update_revision: Option<String>,
}

#[derive(Deserialize)]
struct PodTemplateSpec {
    metadata: Option<TemplateMetadata>,
    spec: Option<PodSpec>,
}

#[derive(Deserialize)]
struct TemplateMetadata {
    #[serde(default)]
    annotations: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct PodResponse {
    metadata: PodMetadata,
    spec: Option<PodSpec>,
    status: Option<PodStatus>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PodMetadata {
    name: String,
    uid: Option<String>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
    #[serde(default)]
    owner_references: Vec<OwnerReference>,
}

#[derive(Deserialize)]
struct OwnerReference {
    kind: String,
    name: String,
}

#[derive(Deserialize)]
struct PodSpec {
    #[serde(default)]
    containers: Vec<ContainerSpec>,
}

#[derive(Deserialize)]
struct ContainerSpec {
    #[serde(default)]
    env: Vec<EnvVar>,
}

#[derive(Deserialize)]
struct EnvVar {
    name: String,
    value: Option<String>,
}

#[derive(Deserialize)]
struct PodStatus {
    phase: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::group::{KUBERNETES_JOIN_AUDIENCE, LeadEpoch};
    use http_body_util::{BodyExt as _, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use secrecy::SecretString;
    use serde_json::{Value, json};

    use super::{KubernetesClient, KubernetesConfig, KubernetesError};
    use crate::clock::Clock;
    use crate::group::drain::{DrainMode, classify_drain, pod_ordinal};
    use crate::group::leadership::{LeadRefusal, Leadership};
    use crate::home::Home;
    use crate::settings::{Settings, SettingsFiles};
    use crate::sync::Mutex as SyncMutex;
    use crate::tasks::{BlockingPolicy, TaskOwner};
    use crate::transport::listen_peer;

    #[derive(Clone, Default)]
    struct MockK8sState {
        replicas: u32,
        template_lead: Option<String>,
        pods: std::collections::BTreeMap<String, Value>,
        token_review: Option<Value>,
        cut_off: bool,
    }

    async fn start_mock_k8s(state: Arc<SyncMutex<MockK8sState>>, owner: &TaskOwner) -> String {
        let listener = listen_peer("127.0.0.1:0").await.unwrap();
        let addr = listener.local_address().unwrap().to_string();
        let stopped = owner.token().clone();
        owner.spawn(async move {
            loop {
                let stream = tokio::select! {
                    () = stopped.cancelled() => return,
                    accepted = listener.accept() => match accepted {
                        Ok(stream) => stream,
                        Err(_) => return,
                    },
                };
                let state = Arc::clone(&state);
                let io = TokioIo::new(stream);
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req: Request<Incoming>| {
                            let state = Arc::clone(&state);
                            async move { Ok::<_, hyper::Error>(handle_mock_k8s(req, &state).await) }
                        }),
                    )
                    .await;
            }
        });
        format!("http://{addr}")
    }

    async fn handle_mock_k8s(
        req: Request<Incoming>,
        state: &Arc<SyncMutex<MockK8sState>>,
    ) -> Response<Full<Bytes>> {
        let path = req.uri().path().to_owned();
        let body_bytes = req
            .into_body()
            .collect()
            .await
            .map(http_body_util::Collected::to_bytes)
            .unwrap_or_default();
        let snapshot = state.lock().clone();
        if snapshot.cut_off {
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(Full::new(Bytes::from_static(b"{}")))
                .unwrap();
        }
        if path == "/apis/authentication.k8s.io/v1/tokenreviews" {
            let sent: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let audiences = sent["spec"]["audiences"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(
                audiences.iter().any(|a| a == KUBERNETES_JOIN_AUDIENCE),
                "TokenReview must request audience `{KUBERNETES_JOIN_AUDIENCE}`: {sent}"
            );
            let reply = snapshot
                .token_review
                .unwrap_or_else(|| json!({ "status": { "authenticated": false } }));
            return Response::builder()
                .status(StatusCode::OK)
                .body(Full::new(Bytes::from(reply.to_string())))
                .unwrap();
        }
        if let Some(pod_name) = path.strip_prefix("/api/v1/namespaces/goodfetch-ns/pods/") {
            if let Some(pod) = snapshot.pods.get(pod_name) {
                return Response::builder()
                    .status(StatusCode::OK)
                    .body(Full::new(Bytes::from(pod.to_string())))
                    .unwrap();
            }
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Full::new(Bytes::from_static(
                    b"{\"kind\":\"Status\",\"code\":404}",
                )))
                .unwrap();
        }
        if path == "/apis/apps/v1/namespaces/goodfetch-ns/statefulsets/goodfetch" {
            let lead_ann = snapshot
                .template_lead
                .as_ref()
                .map_or_else(|| json!({}), |lead| json!({ "goodfetch.io/lead": lead }));
            let doc = json!({
                "spec": {
                    "replicas": snapshot.replicas,
                    "template": {
                        "metadata": { "annotations": lead_ann },
                        "spec": { "containers": [] }
                    }
                },
                "status": { "updateRevision": "goodfetch-rev-2" }
            });
            return Response::builder()
                .status(StatusCode::OK)
                .body(Full::new(Bytes::from(doc.to_string())))
                .unwrap();
        }
        Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Full::new(Bytes::from_static(b"{}")))
            .unwrap()
    }

    fn test_config(api_url: String, pod_name: &str, lease_period: Duration) -> KubernetesConfig {
        KubernetesConfig {
            api_url,
            namespace: Some("goodfetch-ns".to_owned()),
            statefulset: "goodfetch".to_owned(),
            pod_name: pod_name.to_owned(),
            token_path: None,
            ca_path: PathBuf::from("/nonexistent/ca.crt"),
            join_token_path: PathBuf::from("/nonexistent/join-token"),
            lease_period,
            request_timeout: Duration::from_secs(5),
        }
    }

    fn base_mock_state() -> MockK8sState {
        MockK8sState {
            replicas: 2,
            template_lead: Some("goodfetch-0".to_owned()),
            pods: [
                (
                    "goodfetch-1".to_owned(),
                    json!({
                        "metadata": {
                            "name": "goodfetch-1",
                            "uid": "uid-pod-1",
                            "ownerReferences": [{ "kind": "StatefulSet", "name": "goodfetch" }]
                        },
                        "spec": { "containers": [] },
                        "status": { "phase": "Running" }
                    }),
                ),
                (
                    "goodfetch-0".to_owned(),
                    json!({
                        "metadata": {
                            "name": "goodfetch-0",
                            "uid": "uid-pod-0",
                            "annotations": { "goodfetch.io/lead": "goodfetch-0" },
                            "ownerReferences": [{ "kind": "StatefulSet", "name": "goodfetch" }]
                        },
                        "spec": { "containers": [] },
                        "status": { "phase": "Running" }
                    }),
                ),
            ]
            .into_iter()
            .collect(),
            token_review: Some(json!({
                "status": {
                    "authenticated": true,
                    "audiences": [KUBERNETES_JOIN_AUDIENCE],
                    "user": {
                        "extra": {
                            "authentication.kubernetes.io/pod-name": ["goodfetch-1"],
                            "authentication.kubernetes.io/pod-uid": ["uid-pod-1"]
                        }
                    }
                }
            })),
            cut_off: false,
        }
    }

    async fn start_test_k8s(
        initial: MockK8sState,
        lease_period: Duration,
    ) -> (
        TaskOwner,
        Arc<SyncMutex<MockK8sState>>,
        String,
        Clock,
        KubernetesClient,
    ) {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let state = Arc::new(SyncMutex::new(initial));
        let api_url = start_mock_k8s(Arc::clone(&state), &owner).await;
        #[expect(
            clippy::disallowed_methods,
            reason = "test uses Clock::paused for deterministic Kubernetes client timing"
        )]
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let client = KubernetesClient::new(
            test_config(api_url.clone(), "goodfetch-1", lease_period),
            clock,
            owner.blocking_threads(),
        );
        (owner, state, api_url, clock, client)
    }

    /// Covers: story:3-114
    #[test]
    fn verify_pod_join_accepts_valid_token_and_refuses_wrong_pod_or_missing_audience() {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (owner, state, _api_url, _clock, client) =
                    start_test_k8s(base_mock_state(), Duration::from_secs(30)).await;
                let token = SecretString::from("synthetic-projected-sa-jwt".to_owned());

                let verified = client.verify_pod_join(&token, "goodfetch-1").await.unwrap();
                assert_eq!(verified.pod_name, "goodfetch-1");
                assert_eq!(verified.statefulset, "goodfetch");

                // Wrong pod name is refused.
                let err = client
                    .verify_pod_join(&token, "goodfetch-2")
                    .await
                    .unwrap_err();
                assert!(matches!(err, KubernetesError::JoinRefused(_)), "{err:?}");

                // Wrong audience is refused.
                state.lock().token_review = Some(json!({
                    "status": {
                        "authenticated": true,
                        "audiences": ["wrong-audience"],
                        "user": { "extra": { "authentication.kubernetes.io/pod-name": ["goodfetch-1"] } }
                    }
                }));
                let err = client
                    .verify_pod_join(&token, "goodfetch-1")
                    .await
                    .unwrap_err();
                assert!(matches!(err, KubernetesError::JoinRefused(_)), "{err:?}");

                // Empty/omitted audiences must fail closed, never fail open.
                state.lock().token_review = Some(json!({
                    "status": {
                        "authenticated": true,
                        "audiences": [],
                        "user": { "extra": { "authentication.kubernetes.io/pod-name": ["goodfetch-1"] } }
                    }
                }));
                let err = client
                    .verify_pod_join(&token, "goodfetch-1")
                    .await
                    .unwrap_err();
                assert!(matches!(err, KubernetesError::JoinRefused(_)), "{err:?}");

                owner.stop().await;
            });
    }

    /// Covers: story:3-114
    #[test]
    fn statefulset_read_and_drain_classification() {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (owner, _state, _api_url, _clock, client) =
                    start_test_k8s(base_mock_state(), Duration::from_secs(30)).await;

                let ss = client.read_statefulset().await.unwrap();
                assert_eq!(ss.replicas, 2);
                assert_eq!(ss.lead_pod.as_deref(), Some("goodfetch-0"));
                assert_eq!(
                    classify_drain(false, pod_ordinal("goodfetch-1"), Some(ss.replicas)),
                    DrainMode::Restart
                );
                assert_eq!(
                    classify_drain(false, pod_ordinal("goodfetch-2"), Some(ss.replicas)),
                    DrainMode::Removal
                );

                owner.stop().await;
            });
    }

    /// Covers: story:3-114
    #[test]
    fn verify_former_lead_cleared_checks_running_recreated_and_deleted_pod() {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (owner, state, _api_url, _clock, client) =
                    start_test_k8s(base_mock_state(), Duration::from_secs(30)).await;

                // Former lead pod still running with template naming it -> refused.
                let err = client
                    .verify_former_lead_cleared("goodfetch-0", false)
                    .await
                    .unwrap_err();
                assert_eq!(err.code(), "former_lead_running");

                // Former lead pod recreated from template naming `goodfetch-1` -> allowed.
                state.lock().pods.insert(
                    "goodfetch-0".to_owned(),
                    json!({
                        "metadata": {
                            "name": "goodfetch-0",
                            "uid": "uid-pod-0-recreated",
                            "annotations": { "goodfetch.io/lead": "goodfetch-1" },
                            "ownerReferences": [{ "kind": "StatefulSet", "name": "goodfetch" }]
                        },
                        "spec": { "containers": [] },
                        "status": { "phase": "Running" }
                    }),
                );
                client
                    .verify_former_lead_cleared("goodfetch-0", false)
                    .await
                    .unwrap();

                // Former lead pod deleted (404) -> allowed immediately when force_deleted = false.
                state.lock().pods.remove("goodfetch-0");
                client
                    .verify_former_lead_cleared("goodfetch-0", false)
                    .await
                    .unwrap();

                owner.stop().await;
            });
    }

    /// Covers: story:3-114
    #[test]
    fn verify_former_lead_cleared_waits_one_lease_period_on_force_delete() {
        goodfetch_runtime::current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                let mut initial = base_mock_state();
                initial.pods.remove("goodfetch-0");
                let lease_period = Duration::from_secs(30);
                let (owner, _state, _api_url, clock, client) =
                    start_test_k8s(initial, lease_period).await;

                let before = clock.now();
                let mut wait =
                    std::pin::pin!(client.verify_former_lead_cleared("goodfetch-0", true));
                // Before the lease period elapses, verify_former_lead_cleared must still be pending.
                let early = tokio::select! {
                    biased;
                    res = &mut wait => Some(res),
                    () = clock.sleep(Duration::from_secs(29)) => None,
                };
                assert!(
                    early.is_none(),
                    "force_deleted promotion must wait the full lease_period before completing"
                );
                let result = wait.await;
                assert!(result.is_ok(), "{result:?}");
                assert!(
                    clock.now().duration_since(before) >= lease_period,
                    "force_deleted wait finished before lease_period"
                );

                owner.stop().await;
            });
    }

    /// Covers: story:3-114
    #[test]
    fn kubernetes_client_rejects_invalid_pod_name_and_missing_bearer_token_file() {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (owner, _state, api_url, clock, client) =
                    start_test_k8s(base_mock_state(), Duration::from_secs(30)).await;

                // Path-traversal / non-member pod names are rejected before any request.
                let err = client.read_pod("../secrets/admin").await.unwrap_err();
                assert!(matches!(err, KubernetesError::JoinRefused(_)), "{err:?}");

                // Missing bearer token file returns KubernetesError::File instead of silently dropping auth.
                let mut cfg = test_config(api_url, "goodfetch-1", Duration::from_secs(30));
                cfg.token_path = Some(PathBuf::from("/nonexistent/goodfetch-missing-sa-token"));
                let authed = KubernetesClient::new(cfg, clock, owner.blocking_threads());
                let err = authed.read_statefulset().await.unwrap_err();
                assert!(matches!(err, KubernetesError::File { .. }), "{err:?}");

                owner.stop().await;
            });
    }

    #[expect(
        clippy::doc_markdown,
        reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
    )]
    /// Covers: story:3-114, setting:group.kubernetes.api_url,
    /// setting:group.kubernetes.ca_path,
    /// setting:group.kubernetes.join_token_path,
    /// setting:group.kubernetes.lease_period,
    /// setting:group.kubernetes.namespace,
    /// setting:group.kubernetes.pod_name,
    /// setting:group.kubernetes.statefulset,
    /// setting:group.kubernetes.token_path
    #[test]
    fn kubernetes_config_setting_precedence_and_explicit_default_namespace() {
        goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let test_env = goodfetch_test_support::TestEnv::new();
                test_env.user_configuration(
                    "group.kubernetes.api_url = \"http://127.0.0.1:6443\"\n\
                     group.kubernetes.namespace = \"default\"\n\
                     group.kubernetes.statefulset = \"goodfetch\"\n\
                     group.kubernetes.pod_name = \"setting-pod-0\"\n",
                );
                let home = Home::new(test_env.home().to_path_buf());
                let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();

                let owner = TaskOwner::root(BlockingPolicy::Inline);
                let settings = Settings::new(
                    SettingsFiles::of(&home, &version),
                    Product::Collie,
                    owner.part("settings"),
                );
                let snapshot = settings.snapshot().await;
                let resolved = snapshot.resolved().unwrap();

                let mut env = BTreeMap::new();
                env.insert(OsString::from("POD_NAME"), OsString::from("env-pod-0"));
                env.insert(
                    OsString::from(crate::group::drain::POD_NAME_ENV),
                    OsString::from("goodfetch-env-0"),
                );
                env.insert(OsString::from("POD_NAMESPACE"), OsString::from("env-ns"));

                let cfg = KubernetesConfig::from_settings(resolved, &env, "fallback-0").unwrap();
                assert_eq!(cfg.pod_name, "setting-pod-0");
                assert_eq!(cfg.namespace.as_deref(), Some("default"));
                owner.stop().await;
            });
    }

    /// Covers: story:3-114
    #[test]
    fn kubernetes_leadership_self_fences_and_reconfirms() {
        let mut lead = Leadership::starting(
            "goodfetch-0",
            LeadEpoch::new(1),
            vec!["goodfetch-0".to_owned(), "goodfetch-1".to_owned()],
        );
        assert!(lead.can_act().is_err());
        lead.confirm_from_kubernetes().unwrap();
        assert_eq!(lead.can_act().unwrap(), LeadEpoch::new(1));
        assert!(lead.self_fence("API server unreachable past lease period"));
        assert!(matches!(
            lead.can_act(),
            Err(LeadRefusal::Unconfirmed { .. })
        ));
        lead.confirm_from_kubernetes().unwrap();
        assert_eq!(lead.can_act().unwrap(), LeadEpoch::new(1));
    }
}
