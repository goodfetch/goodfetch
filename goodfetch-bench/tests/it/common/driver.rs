//! Launch native adapter controllers with a private home and temporary storage.

use std::path::Path;
use std::process::Command;

use goodfetch_bench::validate::ValidateReport;
use goodfetch_test_support::{TestEnv, tools};

pub(crate) fn controller(env: &TestEnv, executable: &Path) -> Command {
    let tmp = env.folder().join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let mut command = env.process_command(executable);
    command
        .env("TMPDIR", &tmp)
        .env("TMP", &tmp)
        .env("TEMP", &tmp);

    // The native Linux launcher needs the user bus to create systemd scopes.
    #[cfg(target_os = "linux")]
    for key in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

pub(crate) fn validate(env: &TestEnv, arm: &str, dir: &Path, args: &[&str]) -> ValidateReport {
    let proving_ground = tools().unwrap().proving_ground.expect("Proving ground");
    let output = controller(env, &crate::bench_bin())
        .args(["validate", arm, "--dir"])
        .arg(dir)
        .arg("--proving-ground-bin")
        .arg(proving_ground)
        .args(args)
        .output()
        .expect("launch validate");
    let report: ValidateReport = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(output.status.code(), Some(i32::from(!report.passed)));
    report
}
