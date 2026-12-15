//! The tests the base lists and the head does not: the Floor's "no skipped
//! or deleted test without a `Quality-change` trailer" (`TESTING.md`), read
//! from what each runner collects and unified with `floor_guard::moves` for
//! 1-for-1 cross-file/cross-module move cancellation. A test moved to another
//! file or module keeping the same leaf name cancels out once; a test deleted,
//! renamed, collapsed (2-to-1), or no longer compiled in fails the selection
//! unless a trailer names that ID, a module/suite prefix, or a bulk-deletion
//! manifest.
//!
//! An rstest case is matched on its description, not its number: rstest
//! names each case `case_<n>_<description>`, `<n>` its position zero-padded
//! to the width of the case count, so a case inserted or reordered renumbers
//! the ones after it. A case with no description, `case_<n>`, has only its
//! position to be matched on. A deleted case's finding, and the trailer that
//! accepts it, name its ID at the base, number and all.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Result;

use crate::check::Finding;
use crate::floor_guard::Trailers;
use crate::floor_guard::moves::filter_unmoved_deleted;
use crate::runners::{Runner, TestId};

/// What the trailers make of the deleted tests.
pub(super) struct Judged {
    /// A `quality-change` note for each deleted test a trailer names.
    pub(super) accepted: Vec<Finding>,
    /// A `deleted-test` finding for each one no trailer names.
    pub(super) refused: Vec<Finding>,
}

/// Each test of a runner's listing at `base` that its listing at the head
/// lacks, judged by the trailers of the commits from `base` to HEAD. A
/// runner absent from `head` listed nothing, so it deletes nothing.
pub(super) fn judge(
    root: &Path,
    base: &str,
    at_base: &BTreeMap<Runner, BTreeSet<TestId>>,
    at_head: &BTreeMap<Runner, BTreeSet<TestId>>,
) -> Result<Judged> {
    let range = format!("{base}..HEAD");
    let mut deleted = Vec::new();
    for (runner, head) in at_head {
        let Some(base_tests) = at_base.get(runner) else {
            continue;
        };
        let head_listed: BTreeSet<Cow<'_, str>> = head
            .iter()
            .map(|test| matched_name(*runner, test))
            .collect();
        let base_listed: BTreeSet<Cow<'_, str>> = base_tests
            .iter()
            .map(|test| matched_name(*runner, test))
            .collect();
        let removed: Vec<(&TestId, String)> = base_tests
            .iter()
            .filter_map(|test| {
                let matched = matched_name(*runner, test);
                (!head_listed.contains(&matched)).then(|| (test, matched.into_owned()))
            })
            .collect();
        let added: Vec<String> = head
            .iter()
            .filter_map(|test| {
                let matched = matched_name(*runner, test);
                (!base_listed.contains(&matched)).then(|| matched.into_owned())
            })
            .collect();
        let unmoved = filter_unmoved_deleted(*runner, removed, added);
        deleted.extend(unmoved.into_iter().map(|test| {
            Finding::new(
                "deleted-test",
                test.to_string(),
                format!(
                    "{} lists it at the base and not at the head (range `{range}`; inspect with `git log --stat {range}`); a `Quality-change` trailer naming this test ID, a module prefix, or a bulk-deletion manifest records why and names its replacement",
                    runner.name()
                ),
            )
        }));
    }
    if deleted.is_empty() {
        return Ok(Judged {
            accepted: Vec::new(),
            refused: Vec::new(),
        });
    }
    let (accepted, refused) = Trailers::read(root, &range)?.judge(deleted);
    Ok(Judged { accepted, refused })
}

/// The name `test` is matched on between the base and the head: its ID,
/// with each rstest case of a nextest test that has a description written
/// `case_*_<description>`. No Rust name holds a `*`, so that name is no
/// other test's.
fn matched_name(runner: Runner, test: &TestId) -> Cow<'_, str> {
    if runner != Runner::Nextest {
        return Cow::Borrowed(test.as_str());
    }
    let segments: Vec<Cow<'_, str>> = test
        .as_str()
        .split("::")
        .map(|segment| {
            described_case(segment).map_or(Cow::Borrowed(segment), |description| {
                Cow::Owned(format!("case_*_{description}"))
            })
        })
        .collect();
    Cow::Owned(segments.join("::"))
}

/// The description of an rstest case named `case_<n>_<description>`.
fn described_case(segment: &str) -> Option<&str> {
    let (position, description) = segment.strip_prefix("case_")?.split_once('_')?;
    (!position.is_empty() && position.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(description)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::process::Command;

    use super::judge;
    use crate::runners::{Runner, TestId};

    fn git(root: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .expect("git invocation");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf8 git output")
            .trim()
            .to_owned()
    }

    #[test]
    fn deleted_test_finding_names_commit_range_and_git_log_hint_while_keeping_adr_0064() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        git(root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "one\n").expect("write base");
        git(root, &["add", "a.txt"]);
        git(root, &["commit", "-q", "-m", "chore: base"]);
        let base = git(root, &["rev-parse", "HEAD"]);

        std::fs::write(root.join("a.txt"), "two\n").expect("write head");
        git(root, &["add", "a.txt"]);
        git(
            root,
            &[
                "commit",
                "-q",
                "-m",
                "refactor: remove test\n\nQuality-change: pkg tests::accepted_gone: replaced by tests::replacement",
            ],
        );

        let at_base = BTreeMap::from([(
            Runner::Nextest,
            BTreeSet::from([
                TestId::parse(Runner::Nextest, "pkg tests::refused_gone").expect("test id"),
                TestId::parse(Runner::Nextest, "pkg tests::accepted_gone").expect("test id"),
                TestId::parse(Runner::Nextest, "pkg tests::kept").expect("test id"),
            ]),
        )]);
        let at_head = BTreeMap::from([(
            Runner::Nextest,
            BTreeSet::from([TestId::parse(Runner::Nextest, "pkg tests::kept").expect("test id")]),
        )]);

        let judged = judge(root, &base, &at_base, &at_head).expect("judge deleted tests");
        assert_eq!(judged.accepted.len(), 1);
        assert_eq!(judged.accepted[0].subject, "pkg tests::accepted_gone");
        assert_eq!(judged.refused.len(), 1);
        let refused = &judged.refused[0];
        assert_eq!(refused.kind, "deleted-test");
        assert_eq!(refused.subject, "pkg tests::refused_gone");
        let expected_range = format!("{base}..HEAD");
        assert!(
            refused.message.contains(&expected_range),
            "expected commit range `{expected_range}` in message: {}",
            refused.message
        );
        assert!(
            refused
                .message
                .contains(&format!("git log --stat {expected_range}")),
            "expected actionable git log hint in message: {}",
            refused.message
        );
    }
}
