//! Silence during one RPC can span most of a crawl. Receiving a different
//! frame must not grant an additional interval to the matching reply.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::rendered_spec_with_mismatched_expectations;
use crate::ablation::rpc_call;
use crate::competitor::GuaranteeAxis;
use crate::first_party::trial_settings::with_job_deadline;
use crate::schema::MicroError;

async fn exchange(method: &str, seconds: u64, progress: bool) -> Result<Value, MicroError> {
    let (client, mut server) = tokio::io::duplex(128);
    let mut lines = BufReader::new(client).lines();
    let mut writer = tokio::io::sink();
    let params = json!({});
    let request = rpc_call(&mut lines, &mut writer, 7, method, &params, "job");
    let respond = async {
        let delay = if progress {
            tokio::time::sleep(Duration::from_secs(50)).await;
            server.write_all(b"{\"id\":6}\n").await.unwrap();
            seconds - 50
        } else {
            seconds
        };
        tokio::time::sleep(Duration::from_secs(delay)).await;
        server
            .write_all(b"{\"id\":7,\"result\":42}\n")
            .await
            .unwrap();
    };
    // If both timers fire together the matching line is ready for the read.
    tokio::join!(biased; respond, request).1
}

#[rstest::rstest]
#[case::ordinary("run.finish", 90, 61, false, GuaranteeAxis::Matched, true)]
#[case::many_pages("run.finish", 300, 299, false, GuaranteeAxis::Matched, true)]
#[case::before("run.finish", 90, 89, false, GuaranteeAxis::Matched, true)]
#[case::at("run.finish", 90, 90, false, GuaranteeAxis::Matched, true)]
#[case::after("run.finish", 90, 91, false, GuaranteeAxis::Matched, false)]
#[case::navigation("page.goto", 90, 61, false, GuaranteeAxis::Matched, true)]
#[case::different_id("run.finish", 90, 91, true, GuaranteeAxis::Matched, false)]
#[case::short_job("page.goto", 30, 31, false, GuaranteeAxis::Matched, false)]
#[case::native("run.finish", 90, 61, false, GuaranteeAxis::Default, false)]
fn a_job_shares_one_reply_deadline(
    #[case] method: &str,
    #[case] seconds: u64,
    #[case] delay: u64,
    #[case] progress: bool,
    #[case] axis: GuaranteeAxis,
    #[case] accepted: bool,
) {
    let runtime = paused_runtime();
    let mut spec = rendered_spec_with_mismatched_expectations();
    spec.guarantee_axis = axis;
    spec.timeout_ms = seconds * 1_000;
    let run = || runtime.block_on(exchange(method, delay, progress));

    let started = runtime.block_on(async { tokio::time::Instant::now().into_std() });
    let result = with_job_deadline(&spec, started, run);

    assert_deadline(result, accepted);
}

enum Scope {
    SameJob,
    NextJob(GuaranteeAxis),
    Ablation,
}

// A persistent client shares one deadline across all of a job's calls.
// A later job starts a fresh clock and an ablation has no job override.
#[rstest::rstest]
#[case::same_job(Scope::SameJob, false)]
#[case::next_job(Scope::NextJob(GuaranteeAxis::Matched), true)]
#[case::next_default(Scope::NextJob(GuaranteeAxis::Default), false)]
#[case::next_ablation(Scope::Ablation, false)]
fn a_reused_client_scopes_its_deadline_to_one_job(#[case] scope: Scope, #[case] accepted: bool) {
    let runtime = paused_runtime();
    let now = || runtime.block_on(async { tokio::time::Instant::now().into_std() });
    let mut spec = rendered_spec_with_mismatched_expectations();
    spec.timeout_ms = 90_000;
    let first = || runtime.block_on(exchange("run.finish", 40, false));
    let second = || runtime.block_on(exchange("run.outcomes", 61, false));

    let result = match scope {
        Scope::SameJob => with_job_deadline(&spec, now(), || {
            first().unwrap();
            second()
        }),
        Scope::NextJob(axis) => {
            with_job_deadline(&spec, now(), first).unwrap();
            spec.guarantee_axis = axis;
            with_job_deadline(&spec, now(), second)
        }
        Scope::Ablation => {
            with_job_deadline(&spec, now(), first).unwrap();
            second()
        }
    };

    assert_deadline(result, accepted);
}

fn paused_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
}

fn assert_deadline(result: Result<Value, MicroError>, accepted: bool) {
    if accepted {
        assert_eq!(result.unwrap()["result"], 42);
    } else {
        let Err(MicroError::Io { source, .. }) = result else {
            panic!("expected a reply timeout, got {result:?}");
        };
        assert_eq!(source.kind(), std::io::ErrorKind::TimedOut);
    }
}
