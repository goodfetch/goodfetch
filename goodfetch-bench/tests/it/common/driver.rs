//! Launch native adapter controllers with a private home and temporary storage.

use std::io::Write as _;
use std::path::Path;
use std::process::Command;

use goodfetch_bench::competitor::resolve_executable_on_path;
use goodfetch_bench::validate::ValidateReport;
use goodfetch_test_support::{TOOLS_VARIABLE, TestEnv, Variables, current_test, tools};

fn controller(env: &TestEnv, executable: &Path) -> Command {
    let tmp = env.folder().join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let mut command = env.process_command(executable);
    command
        .env("TMPDIR", &tmp)
        .env("TMP", &tmp)
        .env("TEMP", &tmp);
    command
}

pub(crate) const PYTHON: &str = "GOODFETCH_BENCH_TEST_PYTHON";
const CHILD_CASE: &str = "GOODFETCH_BENCH_TEST_CASE";

// The native adapter inherits its controller's environment. Run this exact
// case in a cleared process so it exercises the real launch and cleanup paths.
pub(crate) fn python_controller(check: impl FnOnce()) {
    let case = current_test();
    let receipt = Path::new("adapter-case.receipt");
    // A pre-existing file in the runner's working directory is never a request.
    if std::env::var_os(PYTHON).is_some()
        && std::env::var(CHILD_CASE).is_ok_and(|requested| requested == case)
    {
        check();
        std::fs::File::create_new(receipt)
            .unwrap()
            .write_all(case.as_bytes())
            .unwrap();
    } else {
        let env = TestEnv::new();
        let receipt = env.folder().join(receipt);
        let interpreter = if cfg!(windows) { "python" } else { "python3" };
        let python = resolve_executable_on_path(interpreter).expect("Python for the adapter");
        let mut command = controller(&env, &std::env::current_exe().unwrap());
        if let Some(manifest) = Variables::from_process().get(TOOLS_VARIABLE)
            && Path::new(manifest).is_absolute()
        {
            command.env(TOOLS_VARIABLE, manifest);
        }
        // A case can install its own Podman stand-in without finding a host runtime.
        #[cfg(target_os = "linux")]
        {
            let bin = env.folder().join("bin");
            std::fs::create_dir(&bin).unwrap();
            command.env("PATH", std::env::join_paths([bin]).unwrap());
        }
        let output = command
            .args(["--exact", &case, "--nocapture"])
            .env(PYTHON, std::path::absolute(python).unwrap())
            .env(CHILD_CASE, &case)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "controller for {case} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // libtest also exits successfully when an exact filter matched no case.
        assert_eq!(std::fs::read_to_string(receipt).unwrap(), case);
    }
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
