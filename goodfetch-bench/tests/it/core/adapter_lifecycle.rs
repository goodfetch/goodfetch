//! Cold and warm adapter lifecycle checks with local child processes.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use goodfetch_bench::adapter::{
    AdapterError, AdapterTrialExecution, AdapterTrialSpec, WarmAdapterSession, build_competitor,
    run_cold_trial,
};
use goodfetch_bench::competitor::{
    CompileAxis, GuaranteeAxis, LifecycleKind, LoadedCompetitor, ProfileMapping,
    load_competitor_dir, resolve_executable_on_path,
};
use goodfetch_bench::container_pod::ContainerPodEvidence;
use goodfetch_bench::session::native_backend;
use goodfetch_bench::{HostBackend, PageCacheMode, RunTermination};
use goodfetch_test_support::{TestEnv, current_test};
use serde_json::Value;
use tempfile::TempDir;

use crate::common::driver::controller;

const PYTHON: &str = "GOODFETCH_BENCH_TEST_PYTHON";
const CHILD_CASE: &str = "GOODFETCH_BENCH_TEST_CASE";

// The native adapter inherits its controller's environment. Run this exact
// case in a cleared process so it exercises the real launch and cleanup paths.
fn python_controller(check: impl FnOnce()) {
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
        let output = controller(&env, &std::env::current_exe().unwrap())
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

fn scripted_competitor(dir: &Path, script_body: &str) -> (LoadedCompetitor, ProfileMapping) {
    let comp_dir = dir.join("adapter-fixture");
    std::fs::create_dir_all(&comp_dir).expect("create fixture dir");
    let script_path = comp_dir.join("adapter.py");
    std::fs::write(&script_path, script_body).expect("write python fixture");
    let python = serde_json::to_string(&std::env::var(PYTHON).unwrap()).unwrap();
    let script_json = serde_json::to_string(&script_path).expect("json path");
    let manifest = format!(
        r#"name = "adapter-fixture"
display_name = "Adapter Fixture"
ecosystem = "python"
tier = "core"
version = "0.0.0"
lockfile = "competitor.toml"
license = "MIT"
homepage = "https://example.test"
lifecycles = ["cold", "warm"]

[build_cmd]
default = []

[run_cmd]
default = [{python}, {script_json}]

[profiles.base_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_default]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[scenarios.raw]
supported = true
guarantees = ["no-browser-on-http"]
"#
    );
    std::fs::write(comp_dir.join("competitor.toml"), manifest).expect("write manifest");
    let loaded = load_competitor_dir(&comp_dir, dir).expect("load python fixture competitor");
    let profile = loaded
        .manifest
        .profiles
        .get(CompileAxis::Base, GuaranteeAxis::Matched)
        .expect("base_matched profile")
        .clone();
    (loaded, profile)
}

#[test]
fn build_failure_keeps_a_bounded_tail_from_both_pipes() {
    python_controller(|| {
        let tmp = TempDir::new().unwrap();
        let (mut competitor, profile) = scripted_competitor(
            tmp.path(),
            r#"import sys
sys.stdout.write("x" * 200000 + "last-stdout")
sys.stderr.write("y" * 200000 + "last-stderr")
sys.exit(1)
"#,
        );
        competitor.manifest.build_cmd = competitor.manifest.run_cmd.clone();
        let failure = build_competitor(&competitor, &profile, Duration::from_secs(30));
        let Err(AdapterError::BuildFailed { detail, .. }) = failure else {
            panic!("unexpected build result: {failure:?}");
        };
        assert!(detail.ends_with("last-stdout"));
        assert!(detail.contains("last-stderr"));
        assert!(detail.len() < 33 * 1024, "retained {} bytes", detail.len());
    });
}

fn trial_spec(timeout_ms: u64) -> AdapterTrialSpec {
    AdapterTrialSpec {
        scenario: "raw".to_owned(),
        seed_url: "http://127.0.0.1:8080/".to_owned(),
        proving_ground_addr: "127.0.0.1:8080".to_owned(),
        expected_pages: 1,
        concurrency: 1,
        compile_axis: CompileAxis::Base,
        guarantee_axis: GuaranteeAxis::Matched,
        profile_name: "base-matched".to_owned(),
        respect_robots: false,
        render_js: false,
        extract_main_content: false,
        timeout_ms,
        extra: BTreeMap::new(),
    }
}

#[test]
fn cold_adapter_reports_host_launch_before_the_child_starts() {
    python_controller(|| {
        let tmp = TempDir::new().expect("tempdir");
        let (comp, profile) = scripted_competitor(
            tmp.path(),
            r"import json
import sys
import time
started = time.time_ns() // 1000
with open(sys.argv[sys.argv.index('--spec') + 1], encoding='utf-8') as spec:
    observation = json.load(spec)['extra']['observation']
with open(observation, 'w', encoding='utf-8') as f:
    f.write(str(started))
with open(sys.argv[sys.argv.index('--out') + 1], 'w', encoding='utf-8') as out:
    json.dump({'ok': True, 'browser_launched': False, 'launch_unix_micros': 1}, out)
",
        );
        let observation = tmp.path().join("child-start.txt");
        let mut spec = trial_spec(10_000);
        spec.extra
            .insert("observation".to_owned(), serde_json::json!(observation));
        let backend = native_backend();
        let before = goodfetch_engine::clock::Clock::system()
            .wall()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros();

        let exec = run_cold_trial(
            backend.as_ref(),
            &comp,
            &profile,
            &spec,
            PageCacheMode::Unchanged,
            &[],
        )
        .expect("cold execution");

        assert!(exec.output.as_ref().is_some_and(|output| output.ok));
        let child_start: u128 = std::fs::read_to_string(observation)
            .unwrap()
            .parse()
            .unwrap();
        let result = serde_json::to_value(exec).unwrap();
        let launch = result["launch_unix_micros"]
            .as_u64()
            .expect("host launch stamp");
        assert!((before..=child_start).contains(&u128::from(launch)));
    });
}

#[test]
fn cold_adapter_obeys_the_same_subsecond_timeout_as_warm() {
    python_controller(|| {
        let tmp = TempDir::new().expect("tempdir");
        let (comp, profile) = scripted_competitor(tmp.path(), "import time\ntime.sleep(0.3)\n");
        let backend = native_backend();
        let exec = run_cold_trial(
            backend.as_ref(),
            &comp,
            &profile,
            &trial_spec(50),
            PageCacheMode::Unchanged,
            &[],
        )
        .expect("cold execution");
        assert_eq!(exec.termination, RunTermination::TimedOut);
        assert!(exec.output.is_none());
        assert!(exec.launch_unix_micros.is_some());
        assert_eq!(exec.surviving_children, 0);
    });
}

fn start_warm(
    backend: &dyn HostBackend,
    dir: &Path,
    script: &str,
) -> Result<WarmAdapterSession, AdapterError> {
    let (comp, profile) = scripted_competitor(dir, script);
    WarmAdapterSession::start(
        backend,
        &comp,
        &profile,
        &[],
        PageCacheMode::Unchanged,
        Duration::from_secs(10),
    )
}

fn warm_trial(
    spec: &AdapterTrialSpec,
    script: &str,
) -> (AdapterTrialExecution, Option<ContainerPodEvidence>) {
    let tmp = TempDir::new().expect("tempdir");
    let backend = native_backend();
    let mut session = start_warm(backend.as_ref(), tmp.path(), script).expect("ready");
    let trial = session
        .run_trial_with_pod_evidence(backend.as_ref(), "attempt-1", spec)
        .expect("execution");
    assert_eq!(session.close().expect("close"), 0);
    trial
}

#[test]
fn warm_session_startup_failure_includes_stderr_tail() {
    python_controller(|| {
        let tmp = TempDir::new().expect("tempdir");
        let failure = start_warm(
            native_backend().as_ref(),
            tmp.path(),
            "import sys\nsys.stderr.write('x' * 20000 + '\\nboom-startup-diagnostic\\n')\nsys.stderr.flush()\nsys.exit(1)\n",
        );
        let Err(AdapterError::Protocol { detail, .. }) = failure else {
            panic!("expected a startup protocol error");
        };
        assert!(detail.contains("boom-startup-diagnostic"), "{detail}");
        assert!(detail.len() <= 20_000, "retained {} bytes", detail.len());
    });
}

#[test]
fn warm_rejects_malformed_ready_and_keeps_stderr() {
    python_controller(|| {
        let tmp = TempDir::new().expect("tempdir");
        let failure = start_warm(
            native_backend().as_ref(),
            tmp.path(),
            "import sys\nprint('bad-handshake', file=sys.stderr, flush=True)\nprint('invalid', flush=True)\n",
        );
        let Err(AdapterError::Protocol { detail, .. }) = failure else {
            panic!("expected a handshake protocol error");
        };
        assert!(detail.contains("bad-handshake"), "{detail}");
    });
}

#[rstest::rstest]
#[case::cold(LifecycleKind::Cold)]
#[case::warm(LifecycleKind::Warm)]
fn an_interrupted_driver_leaves_no_temporary_profile(#[case] lifecycle: LifecycleKind) {
    python_controller(|| {
        let tmp = TempDir::new().unwrap();
        let backend = native_backend();
        let script = r"import json
import os
import sys
import tempfile
from pathlib import Path

if '--warm' in sys.argv:
    print(json.dumps({'type': 'ready', 'protocol': 1}), flush=True)
    request = json.loads(sys.stdin.readline())
    assert request['type'] == 'run' and request['id'] == 'interrupted'
else:
    assert '--spec' in sys.argv and '--out' in sys.argv
profile = Path(tempfile.mkdtemp(prefix='browser-profile-'))
(profile / 'Preferences').write_bytes(b'{}')
root = profile.parent
assert not {'PYTHONHOME', 'NODE_OPTIONS', 'GOODFETCH_BENCH_PARENT_MARKER'} & os.environ.keys()
assert root == Path(os.environ['TMPDIR']) == Path(os.environ['TMP']) == Path(os.environ['TEMP'])
Path(__file__).with_suffix('.root').write_text(str(root), encoding='utf-8')
sys.exit(1)
";
        let spec = trial_spec(10_000);

        let execution = match lifecycle {
            LifecycleKind::Cold => {
                let (comp, profile) = scripted_competitor(tmp.path(), script);
                run_cold_trial(
                    backend.as_ref(),
                    &comp,
                    &profile,
                    &spec,
                    PageCacheMode::Unchanged,
                    &[],
                )
                .expect("cold trial")
            }
            LifecycleKind::Warm => {
                let mut session = start_warm(backend.as_ref(), tmp.path(), script).expect("ready");
                let result = session
                    .run_trial(backend.as_ref(), "interrupted", &spec)
                    .unwrap();
                assert_eq!(session.close().unwrap(), 0);
                result
            }
        };

        assert!(execution.output.is_none());
        assert_eq!(execution.surviving_children, 0);
        let receipt =
            std::fs::read_to_string(tmp.path().join("adapter-fixture/adapter.root")).unwrap();
        let root = Path::new(&receipt);
        assert!(root.is_absolute());
        assert_eq!(root.parent(), tmp.path().parent());
        assert!(
            !root.try_exists().unwrap(),
            "driver scratch directory survived teardown"
        );
    });
}

#[test]
fn warm_session_mid_trial_crash_includes_stderr_tail() {
    python_controller(|| {
        let (exec, _) = warm_trial(
            &trial_spec(10_000),
            r"import json
import sys
print(json.dumps({'type': 'ready', 'protocol': 1}), flush=True)
request = json.loads(sys.stdin.readline())
assert request['type'] == 'run' and request['id'] == 'attempt-1'
print('boom-mid-trial-diagnostic', file=sys.stderr, flush=True)
sys.exit(1)
",
        );
        assert_eq!(exec.termination, RunTermination::Exited { code: None });
        assert!(exec.output.is_none());
        assert_eq!(exec.surviving_children, 0);
        assert!(
            exec.diagnostic
                .is_some_and(|tail| tail.contains("boom-mid-trial-diagnostic"))
        );
    });
}

#[test]
fn a_negative_delivery_leaves_the_warm_session_ready_for_another_job() {
    python_controller(|| {
        let tmp = TempDir::new().expect("tempdir");
        let backend = native_backend();
        let mut session = start_warm(
            backend.as_ref(),
            tmp.path(),
            r"import json
import sys
from pathlib import Path

print(json.dumps({'type': 'ready', 'protocol': 1}), flush=True)
for attempt, ok in [('first', False), ('second', True)]:
    request = json.loads(sys.stdin.readline())
    assert request['type'] == 'run' and request['id'] == attempt
    result = {'ok': ok, 'browser_launched': False}
    print(json.dumps({'type': 'done', 'id': request['id'], 'result': result}), flush=True)
closing = json.loads(sys.stdin.readline())
Path(__file__).with_suffix('.closed').write_text(closing['type'], encoding='utf-8')
",
        )
        .expect("ready");
        let spec = trial_spec(10_000);

        let first = session.run_trial(backend.as_ref(), "first", &spec).unwrap();
        let second = session
            .run_trial(backend.as_ref(), "second", &spec)
            .unwrap();
        let survivors = session.close().expect("close");

        assert_eq!(first.termination, RunTermination::Exited { code: Some(0) });
        assert!(!first.output.unwrap().ok);
        assert!(second.output.unwrap().ok);
        assert_eq!(survivors, 0);
        let closed = tmp.path().join("adapter-fixture/adapter.closed");
        assert_eq!(std::fs::read_to_string(closed).unwrap(), "quit");
    });
}

#[test]
fn a_failed_warm_quit_reports_the_child_diagnostic() {
    python_controller(|| {
        let tmp = TempDir::new().expect("tempdir");
        let backend = native_backend();
        let session = start_warm(
            backend.as_ref(),
            tmp.path(),
            r"import json
import sys
print(json.dumps({'type': 'ready', 'protocol': 1}), flush=True)
assert json.loads(sys.stdin.readline()) == {'type': 'quit'}
print('quit-marker', file=sys.stderr, flush=True)
sys.exit(1)
",
        )
        .expect("ready");
        let failure = session.close();
        assert!(matches!(
            failure,
            Err(AdapterError::Protocol { detail, .. }) if detail.contains("quit-marker")
        ));
    });
}

#[test]
fn a_warm_protocol_error_keeps_stderr_and_closes_the_session() {
    python_controller(|| {
        let tmp = TempDir::new().expect("tempdir");
        let backend = native_backend();
        let mut session = start_warm(
            backend.as_ref(),
            tmp.path(),
            r"import json
import sys
print(json.dumps({'type': 'ready', 'protocol': 1}), flush=True)
request = json.loads(sys.stdin.readline())
assert request['type'] == 'run' and request['id'] == 'first'
print('protocol-marker', file=sys.stderr, flush=True)
print(json.dumps({'type': 'error', 'id': request['id'], 'message': 'failed'}), flush=True)
sys.stdin.readline()
",
        )
        .expect("ready");
        let spec = trial_spec(10_000);
        let first = session.run_trial(backend.as_ref(), "first", &spec).unwrap();
        let second = session.run_trial(backend.as_ref(), "second", &spec);

        assert_eq!(first.termination, RunTermination::Exited { code: Some(1) });
        assert!(first.output.is_none());
        assert_eq!(first.surviving_children, 0);
        assert!(
            first
                .diagnostic
                .is_some_and(|tail| tail.contains("protocol-marker"))
        );
        assert!(matches!(second, Err(AdapterError::Protocol { .. })));
        assert_eq!(session.close().expect("close"), 0);
    });
}

#[test]
fn warm_rejects_an_unterminated_reply_and_keeps_stderr() {
    python_controller(|| {
        let (exec, _) = warm_trial(
            &trial_spec(10_000),
            r"import json
import sys
print(json.dumps({'type': 'ready', 'protocol': 1}), flush=True)
request = json.loads(sys.stdin.readline())
assert request['type'] == 'run' and request['id'] == 'attempt-1'
print('truncated-reply', file=sys.stderr, flush=True)
result = {'ok': True, 'browser_launched': False}
sys.stdout.write(json.dumps({'type': 'done', 'id': request['id'], 'result': result}))
",
        );
        assert_eq!(exec.termination, RunTermination::Exited { code: None });
        assert!(exec.output.is_none());
        assert_eq!(exec.surviving_children, 0);
        assert!(
            exec.diagnostic
                .is_some_and(|tail| tail.contains("truncated-reply"))
        );
    });
}

fn warm_with_backpressure(timeout_ms: u64) -> AdapterTrialExecution {
    let mut spec = trial_spec(timeout_ms);
    // A request larger than the pipe buffer forces the write to wait for the consumer.
    spec.extra.insert(
        "payload".to_owned(),
        Value::String("x".repeat(2 * 1024 * 1024)),
    );
    let (exec, _) = warm_trial(
        &spec,
        r"import json
import sys
import time
print('backpressure-marker', file=sys.stderr, flush=True)
print(json.dumps({'type': 'ready', 'protocol': 1}), flush=True)
first = sys.stdin.buffer.read(1)
time.sleep(0.2)
request = json.loads(first + sys.stdin.buffer.readline())
assert request['type'] == 'run' and request['id'] == 'attempt-1'
assert len(request['spec']['extra']['payload']) == 2097152
result = {'ok': True, 'browser_launched': False}
print(json.dumps({'type': 'done', 'id': request['id'], 'result': result}), flush=True)
assert json.loads(sys.stdin.buffer.readline()) == {'type': 'quit'}
",
    );
    exec
}

#[test]
fn warm_dispatch_delivers_the_full_command_under_backpressure() {
    python_controller(|| {
        let exec = warm_with_backpressure(10_000);
        assert_eq!(exec.termination, RunTermination::Exited { code: Some(0) });
        assert!(exec.launch_unix_micros.is_none());
        assert!(exec.output.is_some_and(|output| output.ok));
        assert_eq!(exec.surviving_children, 0);
    });
}

#[test]
fn warm_timeout_covers_the_blocked_command_write() {
    python_controller(|| {
        let exec = warm_with_backpressure(50);
        assert!(exec.launch_unix_micros.is_none());
        assert_eq!(exec.termination, RunTermination::TimedOut);
        assert!(exec.output.is_none());
        assert_eq!(exec.surviving_children, 0);
        assert!(
            exec.diagnostic
                .is_some_and(|tail| tail.contains("backpressure-marker"))
        );
    });
}

fn warm_pod_reply(container_pod: &str) -> (AdapterTrialExecution, Option<ContainerPodEvidence>) {
    let script = format!(
        r"import json
import sys
print(json.dumps({{'type': 'ready', 'protocol': 1}}), flush=True)
request = json.loads(sys.stdin.readline())
assert request['type'] == 'run' and request['id'] == 'attempt-1'
result = {{'ok': True, 'browser_launched': True, 'pages_fetched': 1, 'items': []}}
result['container_pod'] = json.loads('{container_pod}')
print('pod-marker', file=sys.stderr, flush=True)
print(json.dumps({{'type': 'done', 'id': request['id'], 'result': result}}), flush=True)
sys.stdin.readline()
"
    );
    warm_trial(&trial_spec(10_000), &script)
}

#[test]
fn decode_warm_done_line_rejects_malformed_container_pod_json() {
    python_controller(|| {
        let (exec, pod_evidence) = warm_pod_reply(r#"{"pod_name":42}"#);
        assert_eq!(exec.termination, RunTermination::Exited { code: Some(1) });
        assert!(exec.output.is_none());
        assert!(pod_evidence.is_none());
        assert_eq!(exec.surviving_children, 0);
        assert!(
            exec.diagnostic
                .is_some_and(|tail| tail.contains("pod-marker"))
        );
    });
}

#[test]
fn decode_warm_done_line_parses_typed_container_pod_evidence() {
    python_controller(|| {
        let (exec, pod_evidence) = warm_pod_reply(
            r#"{"deployment_shape":"standalone-zero-db-local","pod_name":"gf-bench-pod-1","executable":"lightpanda","image_digest":"sha256:abc123","accounted_containers":["primary"],"total_peak_sum_pss_bytes":1024,"total_ram_gb_seconds":0.25,"total_cpu_user_seconds":0.1,"total_cpu_system_seconds":0.05,"total_cpu_total_seconds":0.15,"total_processes_observed":2,"surviving_containers":0}"#,
        );
        assert_eq!(exec.termination, RunTermination::Exited { code: Some(0) });
        let output = exec.output.expect("valid warm output must parse");
        assert_eq!(output.container_pod, pod_evidence);
        let pod = pod_evidence.expect("typed container_pod must be populated");
        assert_eq!(pod.pod_name, "gf-bench-pod-1");
        assert_eq!(pod.total_peak_sum_pss_bytes, 1024);
    });
}
