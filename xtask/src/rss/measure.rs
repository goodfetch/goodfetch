//! Measuring: each scenario on each Product's executable it runs on, each
//! run in a probe, `xtask rss probe` started anew, whose process tree is
//! measured via Linux rootless `cgroup v2` `sum(PSS)` + working set (or
//! cross-platform process-tree accounting on macOS and Windows). The crawls'
//! Proving ground is served from here, outside every probe, and each
//! executable is dropped from the page cache before each run, so the run
//! pages it in as a first start does (spec #2165), or, with `--page-cache
//! cached`, read into it, so the run finds it there.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and process bans target async crates (STYLE.md)"
)]

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use goodfetch_protocol::catalog::Product;

use crate::output;
use crate::quiet_host::{QuietHostOptions, acquire_quiet_host};
use crate::test_tools::{Tool, ToolManifest};

use super::RssMetric;
use super::crawl::{self, Site};
use super::page_cache::{self, PageCache};
use super::peak::{self, Phase, PhasePeaks, Resident};
use super::peaks::{self, Peak};
use super::platform::Platform;
use super::scenario::Scenario;

/// Formats a [`Resident`] measurement into the `xtask rss probe` stdout
/// protocol: `peak-bytes=<N>` is always first, followed by additive
/// `metric=<name>`, `working-set-bytes=<N>`, phase figures, descendant
/// statistics, and fallback/invalid-sample disclosures.
pub(crate) fn format_probe_output(resident: &Resident) -> Vec<String> {
    let mut lines = vec![
        format!("peak-bytes={}", resident.peak_bytes),
        format!("metric={}", resident.metric.as_str()),
    ];
    if let Some(bytes) = resident.working_set_bytes {
        lines.push(format!("working-set-bytes={bytes}"));
    }
    if let Some(bytes) = resident.executable_bytes {
        lines.push(format!("executable-bytes={bytes}"));
    }
    if let Some(bytes) = resident.cgroup_peak_bytes {
        lines.push(format!("cgroup-peak-bytes={bytes}"));
    }
    if let Some(bytes) = resident.child_peak_bytes {
        lines.push(format!("child-peak-bytes={bytes}"));
    }
    if resident.descendants_observed > 0 {
        lines.push(format!(
            "descendants-observed={}",
            resident.descendants_observed
        ));
    }
    if let Some(bytes) = resident.phases.first_exchange {
        lines.push(format!("first-exchange-bytes={bytes}"));
    }
    if let Some(bytes) = resident.phases.first_delivered_result {
        lines.push(format!("first-delivered-result-bytes={bytes}"));
    }
    if let Some(bytes) = resident.phases.idle {
        lines.push(format!("idle-bytes={bytes}"));
    }
    if let Some(bytes) = resident.phases.workload_peak {
        lines.push(format!("workload-peak-bytes={bytes}"));
    }
    if let Some(metric) = resident.fallback_metric {
        lines.push(format!("fallback-metric={}", metric.as_str()));
    }
    if let Some(reason) = &resident.fallback_reason {
        lines.push(format!("fallback-reason={}", sanitize_single_line(reason)));
    }
    if resident.invalid_samples > 0 {
        lines.push(format!("invalid-samples={}", resident.invalid_samples));
    }
    if let Some(reason) = &resident.invalid_sample_reason {
        lines.push(format!(
            "invalid-sample-reason={}",
            sanitize_single_line(reason)
        ));
    }
    lines
}

fn sanitize_single_line(raw: &str) -> String {
    raw.replace(['\r', '\n'], " ").trim().to_owned()
}

/// Parses `xtask rss probe` stdout lines into a [`Resident`] measurement.
pub(crate) fn parse_probe_output(stdout: &str) -> Result<Resident> {
    let field = |name: &str| {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
    };
    let figure = |name: &str| -> Result<Option<u64>> {
        field(name)
            .map(|value| {
                value
                    .trim()
                    .parse::<u64>()
                    .with_context(|| format!("parsing the probe's {name}"))
            })
            .transpose()
    };
    let count_u32 = |name: &str| -> Result<Option<u32>> {
        field(name)
            .map(|value| {
                value
                    .trim()
                    .parse::<u32>()
                    .with_context(|| format!("parsing the probe's {name}"))
            })
            .transpose()
    };

    let peak_bytes = figure("peak-bytes")?.context("xtask rss probe printed no peak")?;
    let metric = match field("metric") {
        Some(raw) => RssMetric::parse(raw)?,
        None => RssMetric::SumPss,
    };
    let fallback_metric = field("fallback-metric").map(RssMetric::parse).transpose()?;

    Ok(Resident {
        peak_bytes,
        metric,
        working_set_bytes: figure("working-set-bytes")?,
        executable_bytes: figure("executable-bytes")?,
        cgroup_peak_bytes: figure("cgroup-peak-bytes")?,
        child_peak_bytes: figure("child-peak-bytes")?,
        descendants_observed: count_u32("descendants-observed")?.unwrap_or(0),
        phases: PhasePeaks {
            first_exchange: figure("first-exchange-bytes")?,
            first_delivered_result: figure("first-delivered-result-bytes")?,
            idle: figure("idle-bytes")?,
            workload_peak: figure("workload-peak-bytes")?,
        },
        fallback_metric,
        fallback_reason: field("fallback-reason").map(str::to_owned),
        invalid_samples: figure("invalid-samples")?.unwrap_or(0),
        invalid_sample_reason: field("invalid-sample-reason").map(str::to_owned),
    })
}

/// Runs each scenario `runs` times on each executable it runs on, each run
/// once `page_cache` has left the executable's pages where it says, and
/// appends each peak to `out`.
pub(crate) fn measure(
    root: &Path,
    scenarios: &[Scenario],
    tools: &Path,
    out: &Path,
    runs: u32,
    page_cache: PageCache,
    quiet_host: &QuietHostOptions,
) -> Result<()> {
    let _host_lock = acquire_quiet_host(root, "xtask-rss-measure", quiet_host)?;
    let tools = ToolManifest::read(tools)?;
    let platform = Platform::current()?;
    let probe = std::env::current_exe().context("finding xtask's own executable")?;
    match page_cache {
        PageCache::Dropped if !page_cache::DROPS => output::line(page_cache::NOT_DROPPED),
        PageCache::Dropped => {}
        PageCache::Cached => output::line(
            "Each executable is read into the page cache before each run: its figures are a cached start's, save any pages memory pressure evicts first.",
        ),
    }
    // Every executable a scenario runs on is measured, or none is.
    let mut measured = Vec::new();
    for &scenario in scenarios {
        if !scenario.runs_here() {
            output::line(&format!(
                "{} runs on Linux alone, whose allocator `governor.huge_pages` changes: not run on {}",
                scenario.name(),
                platform.name()
            ));
            continue;
        }
        for &product in scenario.products() {
            let Some(executable) = tools.get(Tool::of_product(product)) else {
                bail!(
                    "the test tool manifest names no executable of {}, which {} runs on",
                    product.name(),
                    scenario.name()
                );
            };
            measured.push((scenario, product, executable));
        }
    }
    let crawling = measured
        .iter()
        .find(|(scenario, ..)| scenario.crawl().is_some());
    let serving = if let Some((scenario, ..)) = crawling {
        let proving_ground = tools.get(Tool::ProvingGround).with_context(|| {
            format!(
                "the test tool manifest names no Proving ground, which {} crawls",
                scenario.name()
            )
        })?;
        Some(crawl::serve(proving_ground, "none")?)
    } else {
        None
    };
    let address = serving.as_ref().map(|serving| serving.address.as_str());
    for run in 1..=runs {
        for &(scenario, product, executable) in &measured {
            let address = address.filter(|_| scenario.crawl().is_some());
            page_cache.prepare(executable)?;
            let resident = run_probe(&probe, scenario, product, executable, address)?;
            output::line(&format_measure_line(
                product, scenario, platform, run, runs, &resident,
            ));
            peaks::append(
                out,
                &peak_from_resident(product, platform, scenario, resident),
            )?;
        }
    }
    Ok(())
}

fn format_measure_line(
    product: Product,
    scenario: Scenario,
    platform: Platform,
    run: u32,
    runs: u32,
    resident: &Resident,
) -> String {
    let mut details = format!(
        "{} {} {}, run {run} of {runs}: {} bytes ({})",
        product.as_str(),
        scenario.name(),
        platform.name(),
        resident.peak_bytes,
        resident.metric.as_str()
    );
    if let Some(ws) = resident.working_set_bytes {
        let _ = write!(details, ", working-set {ws} bytes");
    }
    if let Some(exec_bytes) = resident.executable_bytes {
        let _ = write!(details, ", {exec_bytes} of them the executable's own pages");
    }
    if let Some(reason) = &resident.fallback_reason {
        let _ = write!(details, " [fallback: {reason}]");
    }
    if resident.invalid_samples > 0 {
        let _ = write!(
            details,
            " [invalid-samples={}: {}]",
            resident.invalid_samples,
            resident
                .invalid_sample_reason
                .as_deref()
                .unwrap_or("unspecified")
        );
    }
    details
}

fn peak_from_resident(
    product: Product,
    platform: Platform,
    scenario: Scenario,
    resident: Resident,
) -> Peak {
    Peak {
        product,
        platform,
        scenario,
        bytes: resident.peak_bytes,
        executable_bytes: resident.executable_bytes,
        metric: Some(resident.metric.as_str().to_owned()),
        working_set_bytes: resident.working_set_bytes,
        cgroup_peak_bytes: resident.cgroup_peak_bytes,
        child_peak_bytes: resident.child_peak_bytes,
        descendants_observed: (resident.descendants_observed > 0)
            .then_some(resident.descendants_observed),
        first_exchange_bytes: resident.phases.first_exchange,
        first_delivered_result_bytes: resident.phases.first_delivered_result,
        idle_bytes: resident.phases.idle,
        workload_peak_bytes: resident.phases.workload_peak,
        fallback_metric: resident.fallback_metric.map(|m| m.as_str().to_owned()),
        fallback_reason: resident.fallback_reason,
        invalid_samples: (resident.invalid_samples > 0).then_some(resident.invalid_samples),
        invalid_sample_reason: resident.invalid_sample_reason,
    }
}

fn run_probe(
    probe: &Path,
    scenario: Scenario,
    product: Product,
    executable: &Path,
    address: Option<&str>,
) -> Result<Resident> {
    let output = Command::new(probe)
        .args([
            "rss",
            "probe",
            "--scenario",
            scenario.name(),
            "--needs",
            product.as_str(),
        ])
        .args(address.iter().flat_map(|address| ["--address", address]))
        .arg("--")
        .arg(executable)
        .args(scenario.arguments())
        .stderr(Stdio::inherit())
        .output()
        .context("running xtask rss probe")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        bail!(
            "xtask rss probe of {} on {} failed",
            scenario.name(),
            product.name()
        );
    }
    parse_probe_output(&stdout)
}

const fn map_phase(phase: crawl::Phase) -> Phase {
    match phase {
        crawl::Phase::FirstExchange => Phase::FirstExchange,
        crawl::Phase::FirstDeliveredResult => Phase::FirstDeliveredResult,
        crawl::Phase::Idle => Phase::Idle,
        crawl::Phase::Workload => Phase::Workload,
    }
}

/// Runs `command` as this process's child tree, driven by the scenario if
/// one is given, the crawl against the Proving ground at `address`, and
/// returns its peak resident memory in bytes with additive metric, working-set,
/// phase, and disclosure fields. A scenario's child runs without
/// `goodfetch_variables`, this process's Goodfetch variables.
pub(crate) fn probe(
    scenario: Option<(Scenario, Product)>,
    address: Option<&str>,
    command: &[OsString],
    goodfetch_variables: &[OsString],
) -> Result<Resident> {
    let (program, arguments) = command.split_first().context("the probe needs a command")?;
    let mut child = Command::new(program);
    child.args(arguments);
    let Some((scenario, needs)) = scenario else {
        return peak::of(&mut child, peak::ChildIo::Null, Phase::Command, |_, _| {
            Ok(())
        });
    };
    // A scenario measures the executable as shipped, with its own data
    // folder and its default logging.
    let home = tempfile::tempdir().context("creating the engine's data folder")?;
    scenario.configure(home.path())?;
    super::scenario::as_shipped(&mut child, home.path(), goodfetch_variables);
    let initial_phase = if scenario.crawl().is_some() {
        Phase::FirstExchange
    } else {
        Phase::Idle
    };
    peak::of(
        &mut child,
        peak::ChildIo::Piped,
        initial_phase,
        |child, phase_handle| {
            let site = address.zip(scenario.crawl()).map(|(address, crawl)| Site {
                address,
                pages: crawl.pages,
                concurrency: crawl::CONCURRENCY,
            });
            scenario.drive(needs, site.as_ref(), child, &mut |phase| {
                phase_handle.mark(map_phase(phase));
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_stdout_protocol_round_trips_all_additive_fields() {
        let resident = Resident {
            peak_bytes: 56 * 1024 * 1024,
            metric: RssMetric::SumPss,
            working_set_bytes: Some(58 * 1024 * 1024),
            executable_bytes: Some(4 * 1024 * 1024),
            cgroup_peak_bytes: Some(60 * 1024 * 1024),
            child_peak_bytes: Some(40 * 1024 * 1024),
            descendants_observed: 2,
            phases: PhasePeaks {
                first_exchange: Some(8 * 1024 * 1024),
                first_delivered_result: Some(14 * 1024 * 1024),
                idle: Some(10 * 1024 * 1024),
                workload_peak: Some(56 * 1024 * 1024),
            },
            fallback_metric: Some(RssMetric::SumPss),
            fallback_reason: Some("rootless cgroup v2 unavailable\nusing /proc tree".to_owned()),
            invalid_samples: 1,
            invalid_sample_reason: Some("permission_denied_smaps_rollup".to_owned()),
        };

        let lines = format_probe_output(&resident);
        assert!(
            lines[0].starts_with("peak-bytes="),
            "peak-bytes must remain the first line, got {:?}",
            lines[0]
        );
        assert!(lines.iter().any(|l| l == "metric=sum_pss"));
        assert!(lines.iter().any(|l| l == "working-set-bytes=60817408"));

        let stdout = lines.join("\n");
        let parsed = parse_probe_output(&stdout).expect("stdout parses cleanly");
        assert_eq!(parsed.peak_bytes, resident.peak_bytes);
        assert_eq!(parsed.metric, RssMetric::SumPss);
        assert_eq!(parsed.working_set_bytes, resident.working_set_bytes);
        assert_eq!(parsed.executable_bytes, resident.executable_bytes);
        assert_eq!(parsed.cgroup_peak_bytes, resident.cgroup_peak_bytes);
        assert_eq!(parsed.child_peak_bytes, resident.child_peak_bytes);
        assert_eq!(parsed.descendants_observed, 2);
        assert_eq!(parsed.phases, resident.phases);
        assert_eq!(parsed.fallback_metric, Some(RssMetric::SumPss));
        assert_eq!(
            parsed.fallback_reason.as_deref(),
            Some("rootless cgroup v2 unavailable using /proc tree")
        );
        assert_eq!(parsed.invalid_samples, 1);
        assert_eq!(
            parsed.invalid_sample_reason.as_deref(),
            Some("permission_denied_smaps_rollup")
        );
    }
}
