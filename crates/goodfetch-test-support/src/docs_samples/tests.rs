use std::collections::BTreeMap;

use serde_json::json;

use super::*;

fn path_env() -> Vec<(String, String)> {
    std::env::var("PATH")
        .map(|p| vec![("PATH".to_owned(), p)])
        .unwrap_or_default()
}

#[test]
fn trycmd_runner_substitutes_origin_matches_wildcards_and_fails_on_changed_output() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("sample.trycmd");
    std::fs::write(
        &source,
        "```console\n$ echo __GOODFETCH_DOCS_ORIGIN__/catalog\nhttp://127.0.0.1:[..]/catalog\n```\n",
    )
    .unwrap();

    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let bins = BTreeMap::new();
    let env = path_env();
    run_trycmd_file(&source, &work, "http://127.0.0.1:43210", &bins, &env)
        .expect("matching trycmd sample should pass");

    // Mutate expected output so the runner fails with typed StdoutMismatch.
    std::fs::write(
        &source,
        "```console\n$ echo __GOODFETCH_DOCS_ORIGIN__/catalog\nhttp://127.0.0.1:[..]/wrong\n```\n",
    )
    .unwrap();
    let err = run_trycmd_file(&source, &work, "http://127.0.0.1:43210", &bins, &env)
        .expect_err("changed trycmd output must fail");
    assert!(
        matches!(err, DocsSamplesError::StdoutMismatch(_)),
        "expected StdoutMismatch, got: {err:?}"
    );
}

#[test]
fn trycmd_runner_clears_ambient_env_and_omits_docs_origin() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("env.trycmd");
    std::fs::write(
        &source,
        "```console\n$ sh -c 'env | grep ^GOODFETCH_ | sort'\nGOODFETCH_HOME=/tmp/isolated\n```\n",
    )
    .unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut env = path_env();
    env.push(("GOODFETCH_HOME".to_owned(), "/tmp/isolated".to_owned()));
    run_trycmd_file(
        &source,
        &work,
        "http://127.0.0.1:43210",
        &BTreeMap::new(),
        &env,
    )
    .expect("cleared child env should hold only explicit GOODFETCH_HOME");
}

#[test]
fn trycmd_runner_catches_unexpected_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("stderr.trycmd");
    std::fs::write(
        &source,
        "```console\n$ sh -c 'echo ok; echo leaked >&2'\nok\n```\n",
    )
    .unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let err = run_trycmd_file(
        &source,
        &work,
        "http://127.0.0.1:43210",
        &BTreeMap::new(),
        &path_env(),
    )
    .expect_err("unexpected stderr on exit 0 must fail");
    assert!(
        matches!(err, DocsSamplesError::StderrMismatch(_)),
        "expected StderrMismatch, got: {err:?}"
    );
}

#[test]
fn split_shell_words_preserves_empty_quotes_and_escapes() {
    let words =
        split_shell_words(r#"cmd "" '' "a\"b" foo\ bar 'raw\n'"#).expect("valid shell words");
    assert_eq!(words, vec!["cmd", "", "", "a\"b", "foo bar", "raw\\n"]);
    let err = split_shell_words(r#"cmd "unclosed"#).expect_err("unclosed quote must fail");
    assert!(matches!(err, DocsSamplesError::TrycmdParse { .. }));
}

#[test]
fn output_matches_trycmd_handles_many_wildcards_in_polynomial_time() {
    // 30 consecutive `...` wildcards before a mismatch would hang exponential
    // recursion (2^30) but finishes instantaneously with DP.
    let mut expected: Vec<String> = (0..30).map(|_| "...".to_owned()).collect();
    expected.push("never-present".to_owned());
    let actual = (0..40)
        .map(|i| format!("line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!output_matches_trycmd(&expected, &actual));
}

#[test]
fn materialize_sample_refuses_online_origin() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("bad.trycmd");
    std::fs::write(
        &source,
        "$ collie fetch https://proving-ground.goodfetch.dev/x\n",
    )
    .unwrap();

    let err = materialize_sample(
        &source,
        &dir.path().join("out.trycmd"),
        "http://127.0.0.1:1",
    )
    .expect_err("online origin must be refused");
    assert!(
        matches!(err, DocsSamplesError::OnlineOrigin { .. }),
        "expected OnlineOrigin, got: {err:?}"
    );
}

#[test]
fn mcp_pair_matching_passes_subset_and_fails_on_changed_answer() {
    let expected = json!({ "result": { "content": [{ "type": "text", "text": "ok" }] } });
    let actual_ok = json!({
        "result": {
            "content": [{ "type": "text", "text": "ok" }],
            "isError": false
        }
    });
    let actual_bad = json!({
        "result": {
            "content": [{ "type": "text", "text": "changed" }]
        }
    });
    assert!(json_matches_expected(&expected, &actual_ok));
    assert!(!json_matches_expected(&expected, &actual_bad));
}
