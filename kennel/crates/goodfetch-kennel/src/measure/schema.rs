//! Spec #4659-compatible telemetry schema for the Kennel measurement CLI:
//! tagged `Metric<T>`, `MissingReason`, `HostIdentityHard` (with deterministic
//! `host_hard_hash` SHA-256 identical to `goodfetch-bench`), and
//! `HostIdentitySoft`.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

const HOST_HARD_HASH_DOMAIN: &[u8] = b"goodfetch-bench.host-identity-hard.v1\0";

/// Reason why a telemetry [`Metric`] could not be measured.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum MissingReason {
    /// Telemetry was not instrumented or collected for this workload.
    NotInstrumented,
    /// Target process exited before a sample could be read.
    ProcessExitedBeforeSample,
    /// Zero telemetry samples were captured during execution.
    NoSamplesCollected,
    /// OS or kernel telemetry source was unavailable.
    SourceUnavailable {
        /// Diagnostic detail explaining why the source was unavailable.
        detail: String,
    },
}

/// Tagged telemetry measurement distinguishing real values from partial,
/// missing, denied, unsupported, or not-applicable counters (Spec #4659).
///
/// Missing, denied, unsupported, and not-applicable states carry no numeric
/// payload and never serialize or round-trip as `0`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
pub enum Metric<T> {
    /// Complete measurement captured from the authoritative source.
    Measured(T),
    /// Partial measurement captured with degraded coverage.
    Partial {
        /// Partial value observed.
        value: T,
        /// Explanation of why coverage was partial.
        reason: String,
    },
    /// Measurement could not be collected.
    Missing(MissingReason),
    /// OS permissions or security policy denied reading the telemetry source.
    Denied,
    /// Telemetry counter is not supported on this OS or kernel.
    Unsupported,
    /// Telemetry counter does not apply to this workload, mode, or platform.
    NotApplicable,
}

impl<T> Metric<T> {
    /// Wraps a complete measured value.
    pub const fn measured(value: T) -> Self {
        Self::Measured(value)
    }

    /// Returns `true` only when this metric is completely measured.
    pub const fn is_measured(&self) -> bool {
        matches!(self, Self::Measured(_))
    }

    /// Borrows the inner value for `Measured` or `Partial` states.
    pub const fn value(&self) -> Option<&T> {
        match self {
            Self::Measured(value) | Self::Partial { value, .. } => Some(value),
            Self::Missing(_) | Self::Denied | Self::Unsupported | Self::NotApplicable => None,
        }
    }
}

/// Host transparent huge pages (THP) setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransparentHugePagesState {
    /// Kernel allocates transparent huge pages for all anonymous mappings.
    Always,
    /// Kernel allocates transparent huge pages only for `MADV_HUGEPAGE` regions.
    Madvise,
    /// Transparent huge pages are disabled.
    Never,
    /// Platform does not expose Linux transparent huge pages (e.g. macOS).
    Unsupported,
    /// Setting could not be determined.
    Unknown,
}

impl TransparentHugePagesState {
    /// Stable `snake_case` label hashed into `host_hard_hash`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Madvise => "madvise",
            Self::Never => "never",
            Self::Unsupported => "unsupported",
            Self::Unknown => "unknown",
        }
    }
}

/// Binary enabled/disabled optimization disclosure flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptimizationFlag {
    /// Optimization was applied to the measured build.
    Enabled,
    /// Optimization was not applied to the measured build.
    Disabled,
}

impl OptimizationFlag {
    /// Stable `snake_case` label hashed into `host_hard_hash`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
        }
    }
}

/// Profile-guided optimization (PGO) disclosure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PgoDisclosure {
    /// PGO was enabled, with its training workload summary disclosed.
    Enabled {
        /// Summary of workloads used to generate the PGO profile.
        training_workloads: String,
    },
    /// PGO was not enabled.
    Disabled,
}

/// Immutable hardware, kernel, frequency/THP policy, and build equivalence tier
/// hashed deterministically into `host_hard_hash` (Spec #4659 wire-compatible).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentityHard {
    /// CPU architecture (`aarch64`, `x86_64`, etc.).
    pub arch: String,
    /// Operating system name and version (e.g. `macOS 27.2`).
    pub os: String,
    /// Kernel release string (e.g. `Darwin 26.2.0`).
    pub kernel: String,
    /// CPU brand/model string (e.g. `Apple M4 Pro`).
    pub cpu_model: String,
    /// CPU stepping identifier, when exposed by the OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_stepping: Option<String>,
    /// CPU microcode revision, when exposed by the OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_microcode: Option<String>,
    /// Logical CPU count visible to the host.
    pub logical_cpus: usize,
    /// Whether simultaneous multithreading (SMT) is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smt_enabled: Option<bool>,
    /// Number of NUMA nodes visible to the host, when readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numa_nodes: Option<u32>,
    /// Total physical RAM in bytes, if readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_memory_bytes: Option<u64>,
    /// Active CPU frequency scaling governor, when exposed by the OS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_governor: Option<String>,
    /// Whether CPU frequency boost / turbo is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turbo_enabled: Option<bool>,
    /// Host transparent huge pages (THP) setting.
    pub thp_state: TransparentHugePagesState,
    /// Global allocator disclosure.
    pub allocator: String,
    /// Cargo build profile (for example `release`).
    pub build_profile: String,
    /// Profile-guided optimization (PGO) status and training workload summary.
    pub pgo: PgoDisclosure,
    /// Linker symbol-ordering status.
    pub symbol_ordering: OptimizationFlag,
}

impl HostIdentityHard {
    /// Computes the deterministic SHA-256 digest (`sha256:<64-hex>`) over every
    /// field of [`HostIdentityHard`], matching `goodfetch-bench` byte-for-byte.
    pub fn host_hard_hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(HOST_HARD_HASH_DOMAIN);
        hash_str(&mut hasher, "arch", &self.arch);
        hash_str(&mut hasher, "os", &self.os);
        hash_str(&mut hasher, "kernel", &self.kernel);
        hash_str(&mut hasher, "cpu_model", &self.cpu_model);
        hash_opt_str(&mut hasher, "cpu_stepping", self.cpu_stepping.as_deref());
        hash_opt_str(&mut hasher, "cpu_microcode", self.cpu_microcode.as_deref());
        hash_u64(
            &mut hasher,
            "logical_cpus",
            u64::try_from(self.logical_cpus).unwrap_or(u64::MAX),
        );
        hash_opt_bool(&mut hasher, "smt_enabled", self.smt_enabled);
        hash_opt_u64(&mut hasher, "numa_nodes", self.numa_nodes.map(u64::from));
        hash_opt_u64(
            &mut hasher,
            "physical_memory_bytes",
            self.physical_memory_bytes,
        );
        hash_opt_str(&mut hasher, "cpu_governor", self.cpu_governor.as_deref());
        hash_opt_bool(&mut hasher, "turbo_enabled", self.turbo_enabled);
        hash_str(&mut hasher, "thp_state", self.thp_state.label());
        hash_str(&mut hasher, "allocator", &self.allocator);
        hash_str(&mut hasher, "build_profile", &self.build_profile);
        match &self.pgo {
            PgoDisclosure::Disabled => {
                hash_str(&mut hasher, "pgo", "disabled");
                hash_opt_str(&mut hasher, "pgo_training", None);
            }
            PgoDisclosure::Enabled { training_workloads } => {
                hash_str(&mut hasher, "pgo", "enabled");
                hash_opt_str(&mut hasher, "pgo_training", Some(training_workloads));
            }
        }
        hash_str(&mut hasher, "symbol_ordering", self.symbol_ordering.label());

        let digest = hasher.finalize();
        let mut hex = String::with_capacity("sha256:".len() + digest.len() * 2);
        hex.push_str("sha256:");
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }
}

/// Transient environmental, labeling, and reproducibility metadata excluded
/// from `host_hard_hash` (Spec #4659 wire-compatible).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentitySoft {
    /// Human-readable hardware description (for example `Mac15,11`).
    pub hardware: String,
    /// Hostname observed when capturing the card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// UTC capture timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<String>,
    /// Transient environmental annotations (power, thermal, crawl state).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub transient_notes: BTreeMap<String, String>,
    /// Pinned tool and runtime versions (sorted deterministically).
    #[serde(default)]
    pub pinned_versions: BTreeMap<String, String>,
    /// Exact command line that reproduces this run.
    pub reproduction_command: String,
}

fn hash_str(hasher: &mut Sha256, field: &str, value: &str) {
    hasher.update(field.as_bytes());
    hasher.update(b"=");
    let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(value.as_bytes());
    hasher.update(b"\0");
}

fn hash_opt_str(hasher: &mut Sha256, field: &str, value: Option<&str>) {
    hasher.update(field.as_bytes());
    match value {
        Some(v) => {
            hasher.update(b"=1:");
            let len = u64::try_from(v.len()).unwrap_or(u64::MAX);
            hasher.update(&len.to_le_bytes());
            hasher.update(v.as_bytes());
        }
        None => hasher.update(b"=0"),
    }
    hasher.update(b"\0");
}

fn hash_u64(hasher: &mut Sha256, field: &str, value: u64) {
    hasher.update(field.as_bytes());
    hasher.update(b"=");
    hasher.update(&value.to_le_bytes());
    hasher.update(b"\0");
}

fn hash_opt_u64(hasher: &mut Sha256, field: &str, value: Option<u64>) {
    hasher.update(field.as_bytes());
    match value {
        Some(v) => {
            hasher.update(b"=1:");
            hasher.update(&v.to_le_bytes());
        }
        None => hasher.update(b"=0"),
    }
    hasher.update(b"\0");
}

fn hash_opt_bool(hasher: &mut Sha256, field: &str, value: Option<bool>) {
    hasher.update(field.as_bytes());
    match value {
        Some(true) => hasher.update(b"=1:1"),
        Some(false) => hasher.update(b"=1:0"),
        None => hasher.update(b"=0"),
    }
    hasher.update(b"\0");
}

/// Pure safe Rust FIPS 180-4 SHA-256 used for `HostIdentityHard::host_hard_hash`
/// without adding a crypto dependency to the standalone Kennel workspace.
struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len_bytes: u64,
}

impl Sha256 {
    const H0: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    const fn new() -> Self {
        Self {
            state: Self::H0,
            buffer: [0; 64],
            buffer_len: 0,
            total_len_bytes: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_len_bytes = self
            .total_len_bytes
            .wrapping_add(u64::try_from(input.len()).unwrap_or(0));
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(input.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&input[..take]);
            self.buffer_len += take;
            input = &input[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }
        while input.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&input[..64]);
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buffer[..input.len()].copy_from_slice(input);
            self.buffer_len = input.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total_len_bytes.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buffer_len > 56 {
            let mut pad = [0u8; 64];
            let rem = 64 - self.buffer_len;
            self.update(&pad[..rem]);
            pad[56..].copy_from_slice(&total_bits.to_be_bytes());
            self.compress(&pad);
        } else {
            let rem = 56 - self.buffer_len;
            let zeros = [0u8; 56];
            self.update(&zeros[..rem]);
            self.update(&total_bits.to_be_bytes());
        }
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    #[expect(
        clippy::many_single_char_names,
        reason = "FIPS 180-4 SHA-256 working variables use the standard a..h names"
    )]
    fn compress(&mut self, block: &[u8; 64]) {
        let mut schedule = [0u32; 64];
        for (slot, chunk) in schedule.iter_mut().zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = schedule[i - 15].rotate_right(7)
                ^ schedule[i - 15].rotate_right(18)
                ^ (schedule[i - 15] >> 3);
            let s1 = schedule[i - 2].rotate_right(17)
                ^ schedule[i - 2].rotate_right(19)
                ^ (schedule[i - 2] >> 10);
            schedule[i] = schedule[i - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&word, &round_k) in schedule.iter().zip(&Self::K) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(round_k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_fips_180_4_vector() {
        let mut hasher = Sha256::new();
        hasher.update(b"abc");
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn metric_non_measured_states_never_serialize_as_zero() {
        let denied: Metric<u64> = Metric::Denied;
        let missing: Metric<u64> = Metric::Missing(MissingReason::NoSamplesCollected);
        let denied_json = serde_json::to_string(&denied).expect("serialize denied");
        let missing_json = serde_json::to_string(&missing).expect("serialize missing");
        assert_eq!(denied_json, r#"{"status":"denied"}"#);
        assert_eq!(
            missing_json,
            r#"{"status":"missing","data":{"reason":"no_samples_collected"}}"#
        );
        assert!(!denied_json.contains('0'));
        assert!(!missing_json.contains('0'));
    }

    #[test]
    fn host_hard_hash_is_deterministic_and_sensitive() {
        let mut hard = HostIdentityHard {
            arch: "aarch64".to_owned(),
            os: "macOS 27.2".to_owned(),
            kernel: "Darwin 26.2.0".to_owned(),
            cpu_model: "Apple M4 Pro".to_owned(),
            cpu_stepping: None,
            cpu_microcode: None,
            logical_cpus: 14,
            smt_enabled: Some(false),
            numa_nodes: Some(1),
            physical_memory_bytes: Some(48 * 1024 * 1024 * 1024),
            cpu_governor: None,
            turbo_enabled: None,
            thp_state: TransparentHugePagesState::Unsupported,
            allocator: "system".to_owned(),
            build_profile: "release".to_owned(),
            pgo: PgoDisclosure::Disabled,
            symbol_ordering: OptimizationFlag::Disabled,
        };
        let first = hard.host_hard_hash();
        let second = hard.host_hard_hash();
        assert_eq!(first, second);
        assert!(first.starts_with("sha256:"));
        assert_eq!(first.len(), "sha256:".len() + 64);

        hard.logical_cpus = 16;
        assert_ne!(first, hard.host_hard_hash());
    }
}
