//! A browser's recycle, in the browser pool against the scripted browser
//! (B2's pool cell, ADR 0140): the browser's owner stops and waits for every
//! task it started, its supervision and the readers of its connection among
//! them (ADR 0146; spec #2256, issue 3264).

use goodfetch_engine::metrics::Metrics;
use goodfetch_test_support::TestEnv;

use crate::session_counts::session::{alive_around_a_recycle, recycle_on_governor_sample};

#[test]
fn a_recycled_browser_leaves_none_of_its_tasks_running() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let (before, after) = alive_around_a_recycle(home.path(), Metrics::none());
    assert_eq!(
        after, before,
        "the tasks alive once a browser was recycled and its replacement served a page, against those while the first served one"
    );
}

/// Over a stand-in `/proc` whose synthetic browser PID exists nowhere in real
/// `/proc`, the pool recycles from the governor's last measure once a sample
/// observes the browser past `memory_cap`, with zero process walk when any
/// page opens (ADR 0143, issue 3243).
#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "the test writes stand-in /proc files on its own thread before and between async calls"
)]
#[test]
fn a_pool_recycles_from_the_governors_last_sample_with_no_walk_at_page_opening() {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    const FAKE_BROWSER_PID: u32 = 999_999;

    let env = TestEnv::new();
    env.user_configuration("governor.sample_interval = 25\n");

    let proc_dir = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let proc = proc_dir.path().join("proc");
    let cgroup = proc_dir.path().join("cgroup");
    let write = |path: std::path::PathBuf, text: &str| {
        std::fs::create_dir_all(path.parent().expect("invariant: path has a parent"))
            .expect("invariant: stand-in directory creates");
        std::fs::write(path, text).expect("invariant: stand-in file writes");
    };
    let rollup = |pss: u64| format!("Rss: {} kB\nPss: {} kB\n", pss / 1024 * 2, pss / 1024);

    write(
        proc.join("meminfo"),
        &format!(
            "MemTotal: {} kB\nMemAvailable: {} kB\n",
            8 * GIB / 1024,
            6 * GIB / 1024
        ),
    );
    write(
        proc.join("pressure/memory"),
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
    );
    write(proc.join("self/smaps_rollup"), &rollup(64 * MIB));
    write(
        proc.join("self/stat"),
        "1 (engine) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0\n",
    );
    write(proc.join("self/cgroup"), "0::/pod.scope\n");
    write(
        proc.join("self/mountinfo"),
        &format!(
            "48 22 0:30 / {} rw,relatime - cgroup2 cgroup2 rw\n",
            cgroup.display()
        ),
    );
    write(cgroup.join("memory.max"), "max\n");
    write(
        cgroup.join("pod.scope/memory.max"),
        &format!("{}\n", 2 * GIB),
    );
    // Start below the 100 MiB memory_cap.
    let browser_rollup = proc.join(format!("{FAKE_BROWSER_PID}/smaps_rollup"));
    write(browser_rollup.clone(), &rollup(40 * MIB));

    let (before_growth, after_growth, pool_walks) = recycle_on_governor_sample(
        env.home(),
        proc,
        FAKE_BROWSER_PID,
        100 * MIB,
        150 * MIB,
        || {
            write(browser_rollup, &rollup(200 * MIB));
        },
    );

    assert_eq!(
        (before_growth, after_growth, pool_walks),
        (1, 2, 0),
        "browser stays unrecycled below memory_cap, recycles once the governor sample exceeds it, with zero pool walks"
    );
}
