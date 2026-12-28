//! Daemon groups on Kubernetes contracts (ADR 0055, issue 247): settings for
//! `StatefulSet` membership, `TokenReview` projected `ServiceAccount` token
//! joining (`audience = "goodfetch-group"`), `StatefulSet` drain and
//! lead-epoch confirmation, and lease-period self-fencing (`30s` default).

use crate::catalog::{Authority, ProtocolVersion, Setting, ValueKind};

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// Projected Kubernetes `ServiceAccount` token audience required when a pod joins
/// a Daemon group through `TokenReview` (ADR 0055).
pub const KUBERNETES_JOIN_AUDIENCE: &str = "goodfetch-group";

/// Pod template annotation naming the `StatefulSet` Lead Daemon pod (ADR 0055).
pub const KUBERNETES_LEAD_ANNOTATION: &str = "goodfetch.io/lead";

/// Container environment variable in `StatefulSet.spec.template` naming the
/// Lead Daemon pod (ADR 0055).
pub const KUBERNETES_LEAD_ENV: &str = "GOODFETCH_GROUP_LEAD";

fn none() -> serde_json::Value {
    serde_json::Value::Null
}

fn default_sa_token_path() -> serde_json::Value {
    serde_json::json!("/var/run/secrets/kubernetes.io/serviceaccount/token")
}

fn default_sa_ca_path() -> serde_json::Value {
    serde_json::json!("/var/run/secrets/kubernetes.io/serviceaccount/ca.crt")
}

fn default_join_token_path() -> serde_json::Value {
    serde_json::json!("/var/run/secrets/goodfetch-group/token")
}

fn thirty_seconds() -> serde_json::Value {
    serde_json::json!(30_000_u64)
}

/// `group.kubernetes.api_url` (ADR 0055): Kubernetes API server base URL; when
/// unset, resolved from `KUBERNETES_SERVICE_HOST` and `KUBERNETES_SERVICE_PORT`.
pub const GROUP_KUBERNETES_API_URL: Setting = Setting {
    name: "group.kubernetes.api_url",
    description: "Kubernetes API server base URL used by Daemon group pods for `TokenReview`, `StatefulSet` reads and pod checks (ADR 0055). Defaults to `https://$KUBERNETES_SERVICE_HOST:$KUBERNETES_SERVICE_PORT` when unset.",
    kind: ValueKind::Text,
    default: none,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.kubernetes.namespace` (ADR 0055): Kubernetes namespace of the Daemon
/// group's `StatefulSet`.
pub const GROUP_KUBERNETES_NAMESPACE: Setting = Setting {
    name: "group.kubernetes.namespace",
    description: "Kubernetes namespace of the Daemon group's `StatefulSet` (ADR 0055). Defaults to `/var/run/secrets/kubernetes.io/serviceaccount/namespace` when unset.",
    kind: ValueKind::Text,
    default: none,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.kubernetes.statefulset` (ADR 0055): `StatefulSet` name owning this
/// Daemon group's pods; setting it enables Kubernetes mode (`TokenReview` join,
/// `StatefulSet` drain classification, lead confirmation and self-fencing).
pub const GROUP_KUBERNETES_STATEFULSET: Setting = Setting {
    name: "group.kubernetes.statefulset",
    description: "Name of the Kubernetes `StatefulSet` owning this Daemon group's pods (ADR 0055). Setting it enables Kubernetes `TokenReview` join, `StatefulSet` drain classification, lead confirmation, and lease-period self-fencing.",
    kind: ValueKind::Text,
    default: none,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.kubernetes.pod_name` (ADR 0055): this pod's name within its
/// `StatefulSet` (e.g. `goodfetch-0`).
pub const GROUP_KUBERNETES_POD_NAME: Setting = Setting {
    name: "group.kubernetes.pod_name",
    description: "Name of this pod within its Kubernetes `StatefulSet` (e.g. `goodfetch-0`, ADR 0055). Defaults to the pod's Downward API name or Group member name when unset.",
    kind: ValueKind::Text,
    default: none,
    clearable: true,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.kubernetes.token_path` (ADR 0055): path to the pod's `ServiceAccount`
/// bearer token used to call the Kubernetes API.
pub const GROUP_KUBERNETES_TOKEN_PATH: Setting = Setting {
    name: "group.kubernetes.token_path",
    description: "Path to the Kubernetes ServiceAccount bearer token file used when calling the Kubernetes API (ADR 0055).",
    kind: ValueKind::Text,
    default: default_sa_token_path,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.kubernetes.ca_path` (ADR 0055): path to the Kubernetes cluster CA
/// bundle PEM file.
pub const GROUP_KUBERNETES_CA_PATH: Setting = Setting {
    name: "group.kubernetes.ca_path",
    description: "Path to the Kubernetes cluster CA certificate PEM file used to verify the API server (ADR 0055).",
    kind: ValueKind::Text,
    default: default_sa_ca_path,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.kubernetes.join_token_path` (ADR 0055): path to the projected
/// `ServiceAccount` token of audience `goodfetch-group` used to join the group.
pub const GROUP_KUBERNETES_JOIN_TOKEN_PATH: Setting = Setting {
    name: "group.kubernetes.join_token_path",
    description: "Path to the projected Kubernetes ServiceAccount token file with audience `goodfetch-group` used when joining a Daemon group without a join token (ADR 0055).",
    kind: ValueKind::Text,
    default: default_join_token_path,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `group.kubernetes.lease_period` (ADR 0055): lease period within which a
/// Kubernetes Lead Daemon must re-read its `StatefulSet`'s `spec.template` or
/// stop acting as Lead Daemon (`30s` by default).
pub const GROUP_KUBERNETES_LEASE_PERIOD: Setting = Setting {
    name: "group.kubernetes.lease_period",
    description: "Lease period within which a Kubernetes Lead Daemon must re-read its `StatefulSet`'s `spec.template` and find itself named as lead, or stop acting as Lead Daemon (ADR 0055): 30 seconds by default.",
    kind: ValueKind::Duration,
    default: thirty_seconds,
    clearable: false,
    authority: Authority::Machine,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};
