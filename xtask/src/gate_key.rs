//! Host-local HMAC-SHA256 signing and verification for gate run records
//! (ADR 0135), shared by `xtask::gate` and `xtask::perf` without creating a
//! module cycle (`gate -> register -> perf`).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use hmac::{Hmac, Mac as _};
use sha2::Sha256;

use crate::git;

/// The host's gate key, which signs every local record line. Its file holds
/// 64 hex digits made once from the operating system's random source and
/// readable by its owner only; the key is those digits' bytes.
pub(crate) struct Key(Vec<u8>);

impl Key {
    #[cfg(test)]
    pub(crate) const fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Default path of this host's gate key, outside every worktree:
    /// `GOODFETCH_GATE_KEY`, else `$XDG_CONFIG_HOME/goodfetch/gate-records.key`,
    /// else `$HOME/.config/goodfetch/gate-records.key`.
    pub(crate) fn default_path() -> Result<PathBuf> {
        if let Some(explicit) = std::env::var_os("GOODFETCH_GATE_KEY")
            && !explicit.is_empty()
        {
            return Ok(PathBuf::from(explicit));
        }
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return Ok(PathBuf::from(xdg).join("goodfetch/gate-records.key"));
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return Ok(PathBuf::from(home).join(".config/goodfetch/gate-records.key"));
        }
        bail!("cannot locate the host's gate key: set GOODFETCH_GATE_KEY or HOME")
    }

    /// The key in `path`.
    pub(crate) fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading the gate's key in {}", path.display()))?;
        let key = text.trim();
        if key.len() < 32 {
            bail!("the gate's key in {} is too short", path.display());
        }
        Ok(Self(key.as_bytes().to_vec()))
    }

    /// The key in `path`, created atomically with mode 0600 when absent.
    pub(crate) fn load_or_create(path: &Path) -> Result<Self> {
        if !path.exists() {
            let mut bytes = [0_u8; 32];
            getrandom::fill(&mut bytes)
                .map_err(|error| anyhow::anyhow!("reading random bytes: {error}"))?;
            let digits = bytes.iter().fold(String::new(), |mut digits, byte| {
                let _ = write!(digits, "{byte:02x}");
                digits
            });
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder)
                    .with_context(|| format!("creating {}", folder.display()))?;
            }
            let mut nonce = [0_u8; 8];
            getrandom::fill(&mut nonce)
                .map_err(|error| anyhow::anyhow!("reading random nonce: {error}"))?;
            let nonce_hex = nonce.iter().fold(String::new(), |mut out, byte| {
                let _ = write!(out, "{byte:02x}");
                out
            });
            let tmp_name = format!(".gate-key.{}.{nonce_hex}.tmp", std::process::id());
            let tmp = path.with_file_name(tmp_name);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut file = options
                .open(&tmp)
                .with_context(|| format!("creating temporary key {}", tmp.display()))?;
            let write_result =
                std::io::Write::write_all(&mut file, format!("{digits}\n").as_bytes());
            drop(file);
            if let Err(error) = write_result {
                let _ = std::fs::remove_file(&tmp);
                return Err(error).with_context(|| format!("writing {}", tmp.display()));
            }
            match std::fs::hard_link(&tmp, path) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&tmp);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let _ = std::fs::remove_file(&tmp);
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(error).with_context(|| {
                        format!("installing the gate's key in {}", path.display())
                    });
                }
            }
        }
        Self::load(path)
    }

    fn mac(&self, head: &str, line: &str) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0)
            .expect("invariant: HMAC takes a key of any length");
        mac.update(format!("{head}\n{line}").as_bytes());
        mac
    }

    pub(crate) fn sign(&self, head: &str, line: &str) -> String {
        let bytes = self.mac(head, line).finalize().into_bytes();
        let mut hex = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }

    pub(crate) fn signed(&self, head: &str, line: &str, mac: &str) -> bool {
        if mac.len() != 64 {
            return false;
        }
        let bytes: Option<Vec<u8>> = (0..mac.len())
            .step_by(2)
            .map(|at| {
                mac.get(at..at + 2)
                    .and_then(|digits| u8::from_str_radix(digits, 16).ok())
            })
            .collect();
        bytes.is_some_and(|bytes| self.mac(head, line).verify_slice(&bytes).is_ok())
    }
}

/// `line`, without its line break, signed for the run on `head`.
pub(crate) fn signed_line(head: &str, line: &str, key: &Key) -> String {
    format!("{line}\t{}\n", key.sign(head, line))
}

/// Checks whether a single `.tsv` gate record file signed under `context` has
/// EVERY non-empty line validly HMAC-SHA256 signed by `key` (ADR 0135) and
/// records a passing `perf` unit as its latest `perf` line (`not-run`,
/// `waived`, and `fail` are never green; `closed\tcomplete` is accepted). Any
/// unsigned, tampered, unknown-status, or truncated line makes the entire
/// record unreadable (`false`).
fn perf_passed_in_file(path: &Path, context: &str, key: &Key) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let mut has_base = false;
    let mut has_host = false;
    let mut latest_perf: Option<&str> = None;
    for raw in text.lines().filter(|line| !line.is_empty()) {
        let Some((line, mac)) = raw.rsplit_once('\t') else {
            return false;
        };
        if !key.signed(context, line, mac) {
            return false;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["base", _] => has_base = true,
            ["host", _] => has_host = true,
            ["closed", "complete"] => {}
            [
                "perf",
                status @ ("pass" | "fail" | "waived" | "not-run"),
                _,
                _,
                _,
                _,
                ..,
            ] if fields.len() <= 7 => {
                latest_perf = Some(*status);
            }
            [_, "pass" | "fail" | "waived" | "not-run", _, _, _, _, ..] if fields.len() <= 7 => {}
            _ => return false,
        }
    }
    has_base && has_host && latest_perf == Some("pass")
}

/// Checks whether any keyed `<commit>--<host_tag>.tsv` or legacy `<commit>.tsv`
/// record in `records` is validly HMAC-SHA256 signed by `key` and records a
/// passing `perf` unit as its latest `perf` line (ADR 0135; `R3` / `P19`).
pub(crate) fn perf_passed_signed(records: &Path, commit: &str, key: &Key) -> bool {
    if perf_passed_in_file(&records.join(format!("{commit}.tsv")), commit, key) {
        return true;
    }
    let prefix = format!("{commit}--");
    let Ok(entries) = std::fs::read_dir(records) else {
        return false;
    };
    let mut stems: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == "tsv") {
                let stem = path.file_stem()?.to_str()?;
                if stem.starts_with(&prefix) {
                    return Some(stem.to_owned());
                }
            }
            None
        })
        .collect();
    stems.sort();
    stems
        .into_iter()
        .any(|stem| perf_passed_in_file(&records.join(format!("{stem}.tsv")), &stem, key))
}

/// Walks back from `base_commit` through `records` verifying HMAC-SHA256
/// signatures under this host's gate key to locate the nearest ancestor whose
/// `perf` step passed (amended ADR 0071, #4161). Unsigned or tampered records
/// are ignored per ADR 0135.
pub(crate) fn resolve_signed_perf_base(
    root: &Path,
    base_commit: &str,
    records: &Path,
) -> Result<Option<String>> {
    let Ok(key_path) = Key::default_path() else {
        return Ok(None);
    };
    let Ok(key) = Key::load(&key_path) else {
        return Ok(None);
    };
    let history = git::text(root, &["rev-list", "--first-parent", base_commit])?;
    for ancestor in history.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if perf_passed_signed(records, ancestor, &key) {
            return Ok(Some(ancestor.to_owned()));
        }
    }
    Ok(None)
}
