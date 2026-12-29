//! Provider-specific HTTP transfer, multipart/staged upload, and retry loops
//! for [`super::Driver`].

use std::time::Duration;

use hyper::body::Bytes;
use hyper::{Method, Request};
use secrecy::SecretString;

use super::url::{self, ObjectLocation};
use super::{
    Driver, GetResponse, ObjectVersion, PutCondition, StoreError, StoreKind, azure, gcs, s3,
};
use crate::http_client::WholeFailure;
use crate::retry_after;

/// Maximum object response size downloaded in one request (512 MiB).
const MAX_RESPONSE_BYTES: usize = 512 * 1024 * 1024;

/// Maximum `OAuth2` token exchange response size (1 MiB).
const MAX_TOKEN_RESPONSE_BYTES: usize = 1024 * 1024;

/// Maximum retry attempts on retryable responses (`Throttled`, `Transient`, `Network`).
const MAX_ATTEMPTS: usize = 4;

impl Driver {
    pub(super) async fn get_s3(
        &self,
        cfg: &s3::S3Config,
        object: &ObjectLocation,
    ) -> Result<GetResponse, StoreError> {
        let url = cfg.object_url(object, None)?;
        let (headers, bytes) = self
            .send_with_retry(
                || cfg.sign(Method::GET, &url, &[], Bytes::new(), self.clock.wall()),
                |status, body, _| s3::translate_error(status, body),
            )
            .await?;
        let etag = headers
            .get(hyper::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        Ok(GetResponse {
            bytes,
            version: ObjectVersion {
                etag,
                generation: None,
            },
        })
    }

    pub(super) async fn get_gcs(
        &self,
        cfg: &gcs::GcsConfig,
        object: &ObjectLocation,
    ) -> Result<GetResponse, StoreError> {
        let url = cfg.download_url(object)?;
        let token = self.gcs_token(cfg).await?;
        let (headers, bytes) = self
            .send_with_retry(
                || {
                    gcs::GcsConfig::request_with_token(
                        Method::GET,
                        &url,
                        None,
                        token.as_ref(),
                        Bytes::new(),
                    )
                },
                |status, body, _| gcs::translate_error(status, body),
            )
            .await?;
        let header_gen = headers
            .get("x-goog-generation")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let header_etag = headers
            .get(hyper::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let version = if header_gen.is_some() {
            ObjectVersion {
                etag: header_etag,
                generation: header_gen,
            }
        } else {
            // Fallback for emulators (such as fake-gcs-server) that omit
            // `x-goog-generation` on `?alt=media` downloads.
            let meta_url = cfg.metadata_url(object)?;
            let (_, meta_body) = self
                .send_with_retry(
                    || {
                        gcs::GcsConfig::request_with_token(
                            Method::GET,
                            &meta_url,
                            None,
                            token.as_ref(),
                            Bytes::new(),
                        )
                    },
                    |status, body, _| gcs::translate_error(status, body),
                )
                .await?;
            let mut parsed = gcs::parse_metadata_json(&meta_body);
            if parsed.etag.is_none() {
                parsed.etag = header_etag;
            }
            parsed
        };
        Ok(GetResponse { bytes, version })
    }

    pub(super) async fn get_azure(
        &self,
        cfg: &azure::AzureConfig,
        object: &ObjectLocation,
    ) -> Result<GetResponse, StoreError> {
        let url = cfg.blob_url(object, &[])?;
        let (headers, bytes) = self
            .send_with_retry(
                || cfg.signed_request(&Method::GET, &url, &[], Bytes::new(), self.clock.wall()),
                azure::translate_error,
            )
            .await?;
        let etag = headers
            .get(hyper::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        Ok(GetResponse {
            bytes,
            version: ObjectVersion {
                etag,
                generation: None,
            },
        })
    }

    pub(super) async fn gcs_token(
        &self,
        cfg: &gcs::GcsConfig,
    ) -> Result<Option<SecretString>, StoreError> {
        match &cfg.auth {
            gcs::GcsAuth::None => Ok(None),
            gcs::GcsAuth::Bearer(token) => Ok(Some(token.clone())),
            gcs::GcsAuth::ServiceAccount(sa) => {
                let now = self.clock.wall();
                let token = sa
                    .bearer_token(now, || async {
                        let (_, body) = self
                            .send_with_retry_limit(
                                MAX_TOKEN_RESPONSE_BYTES,
                                || sa.token_request(self.clock.wall()),
                                |status, body, _| gcs::translate_token_error(status, body),
                            )
                            .await?;
                        Ok(body)
                    })
                    .await?;
                Ok(Some(token))
            }
        }
    }

    pub(super) async fn upload_s3(
        &self,
        cfg: &s3::S3Config,
        object: &ObjectLocation,
        bytes: Bytes,
        condition: &PutCondition,
    ) -> Result<(), StoreError> {
        let cond_header = s3::condition_header(condition)?;
        if bytes.len() <= self.s3_part_size {
            let url = cfg.object_url(object, None)?;
            let mut headers = vec![("content-type", "application/octet-stream")];
            if let Some(cond) = cond_header {
                headers.push(cond);
            }
            self.send_with_retry(
                || {
                    cfg.sign(
                        Method::PUT,
                        &url,
                        &headers,
                        bytes.clone(),
                        self.clock.wall(),
                    )
                },
                |status, body, _| s3::translate_error(status, body),
            )
            .await?;
            return Ok(());
        }

        // Multipart upload: Initiate -> UploadPart* -> Complete, Abort on any error.
        let init_url = cfg.object_url(object, Some("uploads="))?;
        let (_, init_body) = self
            .send_with_retry(
                || {
                    cfg.sign(
                        Method::POST,
                        &init_url,
                        &[("content-type", "application/octet-stream")],
                        Bytes::new(),
                        self.clock.wall(),
                    )
                },
                |status, body, _| s3::translate_error(status, body),
            )
            .await?;
        let init_text = String::from_utf8_lossy(&init_body);
        let upload_id =
            s3::xml_tag(&init_text, "UploadId").ok_or_else(|| StoreError::Unrecognized {
                store: StoreKind::S3,
                status: 200,
                code: Some("MissingUploadId".to_owned()),
            })?;

        let result = self
            .upload_s3_parts(cfg, object, &upload_id, &bytes, cond_header)
            .await;
        if result.is_err() {
            // Best-effort abort so no partial multipart upload remains.
            let abort_query = format!("uploadId={}", url::encode_component(&upload_id));
            if let Ok(abort_url) = cfg.object_url(object, Some(&abort_query)) {
                let _ = self
                    .send_once(
                        MAX_RESPONSE_BYTES,
                        || {
                            cfg.sign(
                                Method::DELETE,
                                &abort_url,
                                &[],
                                Bytes::new(),
                                self.clock.wall(),
                            )
                        },
                        |status, body, _| s3::translate_error(status, body),
                    )
                    .await;
            }
        }
        result
    }

    async fn upload_s3_parts(
        &self,
        cfg: &s3::S3Config,
        object: &ObjectLocation,
        upload_id: &str,
        bytes: &Bytes,
        cond_header: Option<(&'static str, &str)>,
    ) -> Result<(), StoreError> {
        let mut parts = Vec::new();
        let encoded_id = url::encode_component(upload_id);
        for (idx, chunk) in bytes.chunks(self.s3_part_size).enumerate() {
            let part_number = u32::try_from(idx + 1).map_err(|_| {
                StoreError::InvalidConfig("object exceeds S3 part count limit".to_owned())
            })?;
            let query = format!("partNumber={part_number}&uploadId={encoded_id}");
            let part_url = cfg.object_url(object, Some(&query))?;
            let part_bytes = bytes.slice_ref(chunk);
            let (headers, _) = self
                .send_with_retry(
                    || {
                        cfg.sign(
                            Method::PUT,
                            &part_url,
                            &[],
                            part_bytes.clone(),
                            self.clock.wall(),
                        )
                    },
                    |status, body, _| s3::translate_error(status, body),
                )
                .await?;
            let etag = headers
                .get(hyper::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| StoreError::Unrecognized {
                    store: StoreKind::S3,
                    status: 200,
                    code: Some("MissingETag".to_owned()),
                })?
                .to_owned();
            parts.push((part_number, etag));
        }

        let complete_query = format!("uploadId={encoded_id}");
        let complete_url = cfg.object_url(object, Some(&complete_query))?;
        let body = s3::complete_multipart_xml(&parts);
        let mut complete_headers = vec![("content-type", "application/xml")];
        if let Some(cond) = cond_header {
            complete_headers.push(cond);
        }
        self.send_with_retry(
            || {
                cfg.sign(
                    Method::POST,
                    &complete_url,
                    &complete_headers,
                    body.clone(),
                    self.clock.wall(),
                )
            },
            |status, body, _| s3::translate_error(status, body),
        )
        .await?;
        Ok(())
    }

    pub(super) async fn upload_gcs(
        &self,
        cfg: &gcs::GcsConfig,
        object: &ObjectLocation,
        bytes: Bytes,
        condition: &PutCondition,
    ) -> Result<(), StoreError> {
        let url = cfg.upload_url(object, condition)?;
        let token = self.gcs_token(cfg).await?;
        self.send_with_retry(
            || {
                gcs::GcsConfig::request_with_token(
                    Method::POST,
                    &url,
                    Some("application/octet-stream"),
                    token.as_ref(),
                    bytes.clone(),
                )
            },
            |status, body, _| gcs::translate_error(status, body),
        )
        .await?;
        Ok(())
    }

    pub(super) async fn upload_azure(
        &self,
        cfg: &azure::AzureConfig,
        object: &ObjectLocation,
        bytes: Bytes,
        condition: &PutCondition,
    ) -> Result<(), StoreError> {
        let cond_header = azure::condition_header(condition)?;
        if bytes.len() <= self.azure_block_size {
            let url = cfg.blob_url(object, &[])?;
            let mut headers = vec![
                ("x-ms-blob-type", "BlockBlob"),
                ("content-type", "application/octet-stream"),
            ];
            if let Some(cond) = cond_header {
                headers.push(cond);
            }
            self.send_with_retry(
                || {
                    cfg.signed_request(
                        &Method::PUT,
                        &url,
                        &headers,
                        bytes.clone(),
                        self.clock.wall(),
                    )
                },
                azure::translate_error,
            )
            .await?;
            return Ok(());
        }

        // Stage blocks then commit with PutBlockList (uncommitted blocks are never visible).
        let mut block_ids = Vec::new();
        for (idx, chunk) in bytes.chunks(self.azure_block_size).enumerate() {
            let block_id = data_encoding::BASE64.encode(format!("blk-{idx:08}").as_bytes());
            let block_url = cfg.blob_url(object, &[("comp", "block"), ("blockid", &block_id)])?;
            let block_bytes = bytes.slice_ref(chunk);
            self.send_with_retry(
                || {
                    cfg.signed_request(
                        &Method::PUT,
                        &block_url,
                        &[],
                        block_bytes.clone(),
                        self.clock.wall(),
                    )
                },
                azure::translate_error,
            )
            .await?;
            block_ids.push(block_id);
        }
        let list_url = cfg.blob_url(object, &[("comp", "blocklist")])?;
        let list_body = azure::block_list_xml(&block_ids);
        let mut list_headers = vec![("content-type", "application/xml")];
        if let Some(cond) = cond_header {
            list_headers.push(cond);
        }
        self.send_with_retry(
            || {
                cfg.signed_request(
                    &Method::PUT,
                    &list_url,
                    &list_headers,
                    list_body.clone(),
                    self.clock.wall(),
                )
            },
            azure::translate_error,
        )
        .await?;
        Ok(())
    }

    pub(super) async fn send_with_retry<F, T>(
        &self,
        build: F,
        translate: T,
    ) -> Result<(hyper::HeaderMap, Bytes), StoreError>
    where
        F: FnMut() -> Result<Request<Bytes>, StoreError>,
        T: Fn(u16, &str, Option<&str>) -> StoreError,
    {
        self.send_with_retry_limit(MAX_RESPONSE_BYTES, build, translate)
            .await
    }

    /// Shared retry loop honoring `Retry-After` (ADR 0118) and exponential backoff.
    async fn send_with_retry_limit<F, T>(
        &self,
        max_bytes: usize,
        mut build: F,
        translate: T,
    ) -> Result<(hyper::HeaderMap, Bytes), StoreError>
    where
        F: FnMut() -> Result<Request<Bytes>, StoreError>,
        T: Fn(u16, &str, Option<&str>) -> StoreError,
    {
        for attempt in 0..MAX_ATTEMPTS {
            match self.send_once(max_bytes, &mut build, &translate).await {
                Ok(ok) => return Ok(ok),
                Err(boxed) => {
                    let (error, retry_after_wait) = *boxed;
                    if !error.is_retryable() || attempt + 1 >= MAX_ATTEMPTS {
                        return Err(error);
                    }
                    let backoff = retry_after_wait
                        .unwrap_or_else(|| {
                            self.waits
                                .checkpoint_base_backoff
                                .saturating_mul(1_u32 << attempt)
                        })
                        .min(self.waits.checkpoint_max_backoff);
                    self.clock.sleep(backoff).await;
                }
            }
        }
        unreachable!("invariant: loop returns on final attempt")
    }

    async fn send_once<F, T>(
        &self,
        max_bytes: usize,
        build: F,
        translate: T,
    ) -> Result<(hyper::HeaderMap, Bytes), Box<(StoreError, Option<Duration>)>>
    where
        F: FnOnce() -> Result<Request<Bytes>, StoreError>,
        T: Fn(u16, &str, Option<&str>) -> StoreError,
    {
        let request = build().map_err(|e| Box::new((e, None)))?;
        let sent = tokio::time::timeout(
            self.waits.checkpoint_request_timeout,
            self.endpoint.send_whole(self.kind, request, max_bytes),
        )
        .await
        .map_err(|_| Box::new((StoreError::Network("request timed out".to_owned()), None)))?
        .map_err(|failure| Box::new((map_whole_failure(failure, max_bytes), None)))?;

        let status = sent.status().as_u16();
        let headers = sent.headers().clone();
        let wait = retry_after::wait_of(&headers, self.clock.wall());
        let body = sent.into_body();

        if (200..300).contains(&status) {
            Ok((headers, body))
        } else {
            let text = String::from_utf8_lossy(&body);
            let header_code = headers.get("x-ms-error-code").and_then(|v| v.to_str().ok());
            let translated = translate(status, &text, header_code);
            if let StoreError::Unrecognized {
                store,
                status,
                ref code,
            } = translated
            {
                tracing::warn!(
                    store = store.as_str(),
                    status,
                    code = code.as_deref(),
                    "object store returned an unrecognized HTTP error response"
                );
            }
            Err(Box::new((translated, wait)))
        }
    }
}

fn map_whole_failure(failure: WholeFailure, max_bytes: usize) -> StoreError {
    match failure {
        WholeFailure::Refused(refused) => StoreError::Refused(refused),
        WholeFailure::CertificateInvalid(invalid) => StoreError::CertificateInvalid(invalid),
        WholeFailure::ClientCertificate(err) => StoreError::ClientCertificate(err),
        WholeFailure::Network => StoreError::Network("endpoint did not answer".to_owned()),
        WholeFailure::TooLong { .. } => StoreError::Network(format!(
            "object-storage response exceeded {max_bytes} bytes"
        )),
    }
}
