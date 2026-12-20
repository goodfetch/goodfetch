//! goodfetch-confinement's integration tests (Pre-merge): each committed
//! probe table run through the probe executable, unconfined, then confined
//! by this OS's applier (ADR 0067). The tables are measured on x86-64,
//! where Linux's runs; another architecture needs tables of its own.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod launch;
#[cfg(target_os = "macos")]
mod macos_launch;
#[cfg(target_os = "macos")]
mod macos_probes;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod probes;
#[cfg(windows)]
mod windows_launch;
#[cfg(windows)]
mod windows_probes;

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    target_os = "macos",
    windows
))]
const PROBE: &str = env!("CARGO_BIN_EXE_goodfetch-confinement-probe");

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    target_os = "macos",
    windows
))]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test harness reads the optional GOODFETCH_TEST_TOOLS manifest synchronously"
)]
fn test_tools_probe() -> Option<std::path::PathBuf> {
    std::env::var_os("GOODFETCH_TEST_TOOLS")
        .filter(|value| !value.is_empty())
        .and_then(|manifest| std::fs::read_to_string(manifest).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|json| {
            json.get("confinement_probe")
                .and_then(serde_json::Value::as_str)
                .filter(|path| !path.is_empty())
                .map(std::path::PathBuf::from)
        })
}

/// The `plugin-shim` host binary: prefers runtime `NEXTEST_BIN_EXE_*` /
/// `CARGO_BIN_EXE_*` (remapped for nextest `--extract-to` archives and
/// `ASan`-instrumented under `just asan`), then compile-time `PROBE` when
/// present on disk, falling back to `GOODFETCH_TEST_TOOLS["confinement_probe"]`.
#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    target_os = "macos",
    windows
))]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test harness reads nextest/cargo binary path variables synchronously"
)]
pub(crate) fn shim_probe() -> std::path::PathBuf {
    if let Some(path) = [
        "NEXTEST_BIN_EXE_goodfetch-confinement-probe",
        "CARGO_BIN_EXE_goodfetch-confinement-probe",
    ]
    .into_iter()
    .find_map(|key| std::env::var_os(key).filter(|value| !value.is_empty()))
    {
        return std::path::PathBuf::from(path);
    }
    let compiled = std::path::PathBuf::from(PROBE);
    if compiled.exists() {
        compiled
    } else {
        test_tools_probe().unwrap_or(compiled)
    }
}

/// The child probe binary executed inside a Plugin's resource limits (e.g. a
/// 64 MiB `RLIMIT_DATA` cap) or standalone probe checks: uses the
/// `"confinement_probe"` entry from `GOODFETCH_TEST_TOOLS` when present
/// (unsanitized under `just asan` and unpacked in two-stage release cells),
/// falling back to [`shim_probe`].
#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    target_os = "macos",
    windows
))]
pub(crate) fn child_probe() -> std::path::PathBuf {
    test_tools_probe().unwrap_or_else(shim_probe)
}
