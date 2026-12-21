//! What a `TestEnv`'s teardown does: it keeps and lists the folder of a
//! failed test, fails a test that left a process alive (ADR 0069), and fails
//! a test whose crash-dump folder holds a dump (ADR 0074).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use goodfetch_test_support::{
    CRASH_DUMP_VARIABLE, CrashDumps, DROP_KEPT_FOLDER_VARIABLE, ProcessesAlive, TOOLS_VARIABLE,
    TestEnv,
};

use crate::{TEST_ENV, manifest, probe, shell};

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_owned();
    }
    panic!("expected a formatted string panic payload, not an opaque Box<dyn Any>");
}

#[test]
fn a_kept_folder_is_listed_on_failure() {
    let env = TestEnv::new();

    let output = probe(&env, "probe::fails_with_a_test_env")
        .output()
        .unwrap();

    let stderr = String::from_utf8(output.stderr).unwrap();
    let kept = stderr
        .lines()
        .find_map(|line| line.strip_prefix("goodfetch-test-folder-kept="))
        .unwrap_or_else(|| panic!("no kept folder listed: {stderr}"));
    assert!(!output.status.success());
    assert!(Path::new(kept).is_dir(), "{kept}");
    assert!(Path::new(kept).starts_with(env.folder()), "{kept}");
}

#[test]
fn a_kept_folder_is_removed_on_failure_when_drop_kept_folder_is_set() {
    let env = TestEnv::new();
    let before: Vec<_> = std::fs::read_dir(env.folder())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();

    let output = probe(&env, "probe::fails_with_a_test_env")
        .env(DROP_KEPT_FOLDER_VARIABLE, "1")
        .output()
        .unwrap();

    let stderr = String::from_utf8(output.stderr).unwrap();
    let after: Vec<_> = std::fs::read_dir(env.folder())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(!output.status.success());
    assert!(
        !stderr.contains("goodfetch-test-folder-kept="),
        "unexpected kept folder line: {stderr}"
    );
    assert_eq!(after, before);
}

/// A failed in-memory test's folder is kept in the temporary folder on
/// disk, not on the memory file system, where every kept folder would hold
/// RAM until someone deletes it (TESTING.md, Shared helpers).
#[cfg(target_os = "linux")]
#[test]
fn an_in_memory_folder_of_a_failed_test_is_kept_on_disk() {
    let env = TestEnv::new();

    let output = probe(&env, "probe::fails_with_an_in_memory_test_env")
        .output()
        .unwrap();

    let stderr = String::from_utf8(output.stderr).unwrap();
    let kept = stderr
        .lines()
        .find_map(|line| line.strip_prefix("goodfetch-test-folder-kept="))
        .map_or_else(|| panic!("no kept folder listed: {stderr}"), Path::new);
    let name = kept.file_name().unwrap();
    let left_in_memory = Path::new("/dev/shm").join(name);
    let still_there = left_in_memory.exists();
    if still_there {
        std::fs::remove_dir_all(&left_in_memory).unwrap();
    }
    assert!(!output.status.success());
    assert!(
        !still_there,
        "{} is left in memory",
        left_in_memory.display()
    );
    assert!(kept.starts_with(env.folder()), "{}", kept.display());
    assert_eq!(
        std::fs::read_to_string(kept.join("evidence.txt")).unwrap(),
        "kept"
    );
}

/// A test killed on its timeout runs no teardown, so its in-memory folder
/// stays: the next in-memory setup finds its owner gone and moves it to
/// the temporary folder on disk.
#[cfg(target_os = "linux")]
#[test]
fn an_in_memory_folder_a_killed_test_left_is_moved_to_disk_by_the_next_setup() {
    let mut exited = std::process::Command::new("true").spawn().unwrap();
    let gone = exited.id();
    exited.wait().unwrap();
    let name = format!("probe-killed é pid{gone}-left-by-{}", std::process::id());
    let left = Path::new("/dev/shm").join(&name);
    std::fs::create_dir(&left).unwrap();
    std::fs::write(left.join("evidence.txt"), "kept").unwrap();

    let _env = TestEnv::in_memory();

    let moved = std::env::temp_dir().join(&name);
    let still_left = left.exists();
    let evidence = std::fs::read_to_string(moved.join("evidence.txt"));
    let _ = std::fs::remove_dir_all(&left);
    let _ = std::fs::remove_dir_all(&moved);
    assert!(!still_left, "{} is left in memory", left.display());
    assert_eq!(evidence.unwrap(), "kept");
}

/// A child that ignores `SIGINT` is killed at the deadline and reaped, so a
/// teardown that interrupts its process first still leaves none alive.
#[cfg(unix)]
#[test]
fn a_child_that_ignores_sigint_is_killed_at_the_deadline_and_reaped() {
    use std::io::BufRead as _;

    let env = TestEnv::new();
    let mut command = env.process_command("/bin/sh");
    command.args(["-c", "trap '' INT; echo ignoring; read line"]);
    let process = env.spawn(&mut command).unwrap();
    // The interrupt waits for the child's word that its `trap` is set: one
    // sent before it would stop the shell, not reach the deadline.
    let stdout = process.child().stdout.take().unwrap();
    let mut said = String::new();
    std::io::BufReader::new(stdout)
        .read_line(&mut said)
        .unwrap();
    assert_eq!(said, "ignoring\n");

    let stopped = process.interrupt_and_wait(std::time::Duration::from_millis(300));

    assert_eq!(
        (
            stopped.map_err(|error| error.kind()).err(),
            process.child().try_wait().unwrap().is_some()
        ),
        (Some(std::io::ErrorKind::TimedOut), true)
    );
}

#[test]
fn a_child_left_alive_after_teardown_fails_the_test() {
    let outer = TestEnv::new();
    let manifest = manifest(&outer);
    let mut folder = None;

    let failure = catch_unwind(AssertUnwindSafe(|| {
        let env = TestEnv::new();
        folder = Some(env.folder().to_owned());
        let mut command = env.process_command(TEST_ENV);
        command.env(TOOLS_VARIABLE, &manifest);
        env.spawn(&mut command).unwrap();
        drop(env);
    }))
    .unwrap_err();

    std::fs::remove_dir_all(folder.unwrap()).unwrap();
    let message = panic_message(failure.as_ref());
    assert_eq!(
        message,
        ProcessesAlive {
            programs: vec![format!(
                "goodfetch-test-env{}",
                std::env::consts::EXE_SUFFIX
            )],
        }
        .to_string()
    );
}

/// A process running from the test's home that test support did not start,
/// as a CLI command starts the home's Daemon in a process group of its own,
/// escapes the record: once the test asks, its teardown finds it there,
/// stops it and fails the test, naming it (issue 1797).
#[cfg(target_os = "linux")]
#[test]
fn a_process_left_running_from_the_home_is_stopped_and_fails_the_teardown() {
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};

    // The executable `sleep` resolves to, since the failure names a process
    // by its executable's file name, not the name it was started by.
    let sleep = std::fs::canonicalize("/bin/sleep").unwrap();
    let mut folder = None;
    let mut started = None;

    let failure = catch_unwind(AssertUnwindSafe(|| {
        let env = TestEnv::new();
        env.fail_on_processes_from_home();
        folder = Some(env.folder().to_owned());
        let child = std::process::Command::new(&sleep)
            .arg("600")
            .current_dir(env.home())
            .process_group(0)
            .spawn()
            .unwrap();
        started = Some(child);
        drop(env);
    }));

    let mut child = started.unwrap();
    let pid = child.id();
    let ended = (0..1000).find_map(|_| {
        let ended = child.try_wait().unwrap();
        if ended.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        ended
    });
    if ended.is_none() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    std::fs::remove_dir_all(folder.unwrap()).unwrap();
    let message = panic_message(failure.unwrap_err().as_ref());
    assert_eq!(
        (message, ended.and_then(|status| status.signal())),
        (
            ProcessesAlive {
                programs: vec![format!(
                    "{} (process {pid}, running from the home)",
                    sleep.file_name().unwrap().display()
                )],
            }
            .to_string(),
            Some(9)
        )
    );
}

/// A test that asks for the check, and whose process that ran from its home
/// ended, passes its teardown.
#[cfg(target_os = "linux")]
#[test]
fn a_home_nothing_runs_from_passes_the_teardown() {
    let env = TestEnv::new();
    env.fail_on_processes_from_home();
    let mut command = env.process_command("/bin/sh");
    command.args(["-c", "exit 0"]).current_dir(env.home());
    let ended = env.spawn(&mut command).unwrap();
    assert!(ended.close_stdin_and_wait().unwrap().success());

    let teardown = catch_unwind(AssertUnwindSafe(|| drop(env)));

    assert!(teardown.is_ok());
}

#[test]
fn a_dump_a_child_writes_in_the_crash_dump_folder_fails_teardown_naming_it() {
    let mut folder = None;

    let failure = catch_unwind(AssertUnwindSafe(|| {
        let env = TestEnv::new();
        folder = Some(env.folder().to_owned());
        let child = shell(
            &env,
            &format!("echo dump > \"${CRASH_DUMP_VARIABLE}/renderer.dmp\""),
            &format!("echo dump> \"%{CRASH_DUMP_VARIABLE}%\\renderer.dmp\""),
        );
        assert!(child.close_stdin_and_wait().unwrap().success());
        drop(env);
    }))
    .unwrap_err();

    let folder = folder.unwrap();
    let dump = folder.join("home").join("crash-dumps").join("renderer.dmp");
    let kept = dump.is_file();
    std::fs::remove_dir_all(&folder).unwrap();
    let message = panic_message(failure.as_ref());
    assert_eq!(message, CrashDumps { dumps: vec![dump] }.to_string());
    assert!(kept, "the failed test's folder keeps its dump");
}

#[test]
fn a_dump_in_a_subfolder_of_the_crash_dump_folder_fails_teardown() {
    let mut folder = None;

    let failure = catch_unwind(AssertUnwindSafe(|| {
        let env = TestEnv::new();
        folder = Some(env.folder().to_owned());
        let completed = env.crash_dump_folder().join("completed");
        std::fs::create_dir(&completed).unwrap();
        std::fs::write(completed.join("renderer.dmp"), "dump").unwrap();
        drop(env);
    }))
    .unwrap_err();

    let folder = folder.unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    let message = panic_message(failure.as_ref());
    assert_eq!(
        message,
        CrashDumps {
            dumps: vec![
                folder
                    .join("home")
                    .join("crash-dumps")
                    .join("completed")
                    .join("renderer.dmp")
            ],
        }
        .to_string()
    );
}

#[test]
fn an_empty_crash_dump_folder_passes_teardown() {
    let env = TestEnv::new();
    let child = shell(&env, "exit 0", "exit 0");
    child.close_stdin_and_wait().unwrap();
    std::fs::create_dir(env.crash_dump_folder().join("completed")).unwrap();

    let teardown = catch_unwind(AssertUnwindSafe(|| drop(env)));

    assert!(teardown.is_ok());
}

/// Crashpad's database, as every Chromium that ran with the folder writes
/// it, crash or no crash: its settings, Windows metadata, and empty report
/// folders.
#[test]
fn the_crash_reporters_own_database_passes_teardown() {
    let env = TestEnv::new();
    let folder = env.crash_dump_folder();
    std::fs::write(folder.join("settings.dat"), "settings").unwrap();
    std::fs::write(folder.join("metadata"), "metadata").unwrap();
    for report_folder in ["reports", "new", "pending", "completed", "attachments"] {
        std::fs::create_dir(folder.join(report_folder)).unwrap();
    }

    let teardown = catch_unwind(AssertUnwindSafe(|| drop(env)));

    assert!(teardown.is_ok());
}

#[test]
fn a_child_that_exited_passes_teardown() {
    let env = TestEnv::new();
    let mut command = env.process_command(TEST_ENV);
    command.env(TOOLS_VARIABLE, manifest(&env));
    let process = env.spawn(&mut command).unwrap();
    process.close_stdin_and_wait().unwrap();

    let teardown = catch_unwind(AssertUnwindSafe(|| drop(env)));

    assert!(teardown.is_ok());
}

#[cfg(unix)]
#[test]
fn the_socket_folder_a_killed_daemon_left_outside_the_home_goes_at_teardown() {
    use goodfetch_test_support::{DAEMON_SOCKET, DaemonEndpoint, RuntimeFile};

    let outside = tempfile::Builder::new()
        .prefix("goodfetch é ")
        .tempdir_in("/tmp")
        .unwrap()
        .keep();
    let env = TestEnv::new();
    let runtime_file = RuntimeFile::path(env.home(), "0.0.0");
    std::fs::create_dir_all(runtime_file.parent().unwrap()).unwrap();
    RuntimeFile {
        endpoint: DaemonEndpoint::Unix(outside.join(DAEMON_SOCKET)),
        token: "a-token".to_owned(),
        version: "0.0.0".to_owned(),
        pid: 1,
    }
    .write(&runtime_file)
    .unwrap();

    drop(env);

    let left = outside.exists();
    if left {
        std::fs::remove_dir_all(&outside).unwrap();
    }
    assert!(!left, "{}", outside.display());
}
