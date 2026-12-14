//! License expressions judged against an allowlist of the notices fixture
//! (a copy of the repository's, so the owner's changes to the real list do
//! not change these verdicts), as named cases of SPDX's operators and of ADR
//! 0018's rules for each use.

use std::path::Path;

use rstest::rstest;

use super::{Allowlist, Refusal, Verdict};
use crate::notices::entry::{Ecosystem, Entry, Usage};

fn allowlist() -> Allowlist {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/notices");
    Allowlist::read(&root).unwrap()
}

/// The verdict on a crate that states `stated`, used as `usage`.
fn judge(stated: Option<&str>, usage: Usage) -> Verdict {
    judge_package(Ecosystem::Cargo, "example", stated, usage)
}

fn judge_package(ecosystem: Ecosystem, name: &str, stated: Option<&str>, usage: Usage) -> Verdict {
    allowlist().judge(&Entry {
        ecosystem,
        name: name.to_owned(),
        version: "1.0.0".to_owned(),
        license: stated.map(str::to_owned),
        source: Some("https://example.invalid".to_owned()),
        usage,
    })
}

fn allowed(license: &str) -> Verdict {
    Verdict::Allowed(license.to_owned())
}

#[rstest]
#[case::exception(
    "Apache-2.0 WITH LLVM-exception",
    allowed("Apache-2.0 WITH LLVM-exception")
)]
#[case::parentheses(
    "(MIT OR Apache-2.0) AND Unicode-3.0",
    allowed("(MIT OR Apache-2.0) AND Unicode-3.0")
)]
#[case::cargo_legacy_slash("MIT/Apache-2.0", allowed("MIT/Apache-2.0"))]
#[case::lowercase_operators("mit or apache-2.0", allowed("mit or apache-2.0"))]
#[case::gpl_option_left_aside("GPL-2.0-only OR MIT", allowed("GPL-2.0-only OR MIT"))]
#[case::gpl_part_required("MIT AND GPL-2.0-only", Verdict::Refused(Refusal::GplEmbedded))]
#[case::lgpl("LGPL-2.1-or-later", Verdict::Refused(Refusal::GplEmbedded))]
#[case::agpl("AGPL-3.0-only", Verdict::Refused(Refusal::GplEmbedded))]
#[case::other_license("SSPL-1.0", Verdict::Refused(Refusal::NotAllowed))]
#[case::unclosed_parenthesis("(MIT OR Apache-2.0", Verdict::Refused(Refusal::Unknown))]
#[case::exception_missing("Apache-2.0 WITH", Verdict::Refused(Refusal::Unknown))]
#[case::operator_alone("OR", Verdict::Refused(Refusal::Unknown))]
#[case::empty("", Verdict::Refused(Refusal::Unknown))]
fn shipped_unmodified(#[case] stated: &str, #[case] verdict: Verdict) {
    assert_eq!(judge(Some(stated), Usage::Unmodified), verdict);
}

#[rstest]
#[case::cc_by_sa_or_gpl("GPL-3.0-or-later OR CC-BY-SA-3.0", allowed("CC-BY-SA-4.0"))]
#[case::cc_by("CC-BY-4.0", allowed("CC-BY-SA-4.0"))]
#[case::mpl("MPL-2.0", allowed("MPL-2.0"))]
#[case::gpl_only("GPL-3.0-only", Verdict::Refused(Refusal::GplEmbedded))]
#[case::non_commercial("CC-BY-NC-SA-4.0", Verdict::Refused(Refusal::NotAllowed))]
fn compiled_filter_list(#[case] stated: &str, #[case] verdict: Verdict) {
    assert_eq!(judge(Some(stated), Usage::CompiledFilterList), verdict);
}

#[rstest]
#[case::gpl("GPL-3.0-only", allowed("GPL-3.0-only"))]
#[case::cc_by_sa("CC-BY-SA-4.0", Verdict::Refused(Refusal::NotAllowed))]
#[case::non_commercial("CC-BY-NC-SA-4.0", Verdict::Refused(Refusal::NotAllowed))]
fn download_only(#[case] stated: &str, #[case] verdict: Verdict) {
    assert_eq!(judge(Some(stated), Usage::DownloadOnly), verdict);
}

#[rstest]
#[case::mpl("MPL-2.0", Verdict::Refused(Refusal::Modified))]
#[case::permissive("BSD-3-Clause", allowed("BSD-3-Clause"))]
fn modified(#[case] stated: &str, #[case] verdict: Verdict) {
    assert_eq!(judge(Some(stated), Usage::Modified), verdict);
}

#[test]
fn nothing_stated_is_unknown() {
    assert_eq!(
        judge(None, Usage::Unmodified),
        Verdict::Refused(Refusal::Unknown)
    );
}

/// PSF-2.0 is allowed for typing-extensions from PyPI alone (the owner's
/// decision of 2026-10-19).
#[rstest]
#[case::the_package(Ecosystem::Python, "typing-extensions", allowed("PSF-2.0"))]
#[case::another_package(
    Ecosystem::Python,
    "typing-inspection",
    Verdict::Refused(Refusal::NotAllowed)
)]
#[case::same_name_on_npm(
    Ecosystem::Npm,
    "typing-extensions",
    Verdict::Refused(Refusal::NotAllowed)
)]
#[case::same_name_as_a_crate(
    Ecosystem::Cargo,
    "typing-extensions",
    Verdict::Refused(Refusal::NotAllowed)
)]
fn license_allowed_for_one_package(
    #[case] ecosystem: Ecosystem,
    #[case] name: &str,
    #[case] verdict: Verdict,
) {
    assert_eq!(
        judge_package(ecosystem, name, Some("PSF-2.0"), Usage::Unmodified),
        verdict
    );
}

/// CC-BY-4.0 is allowed for runtime-downloaded mouse trajectory data under
/// `human-input` (`use = "download-only"`) and for `npm caniuse-lite`, never
/// embedded into any Product executable or used by another ecosystem (#4624).
#[rstest]
#[case::human_input_download_only(
    Ecosystem::HumanInput,
    "Boğaziçi University Mouse Dynamics Dataset",
    Usage::DownloadOnly,
    allowed("CC-BY-4.0")
)]
#[case::human_input_unmodified_embedded(
    Ecosystem::HumanInput,
    "Boğaziçi University Mouse Dynamics Dataset",
    Usage::Unmodified,
    Verdict::Refused(Refusal::NotAllowed)
)]
#[case::human_input_modified_embedded(
    Ecosystem::HumanInput,
    "Boğaziçi University Mouse Dynamics Dataset",
    Usage::Modified,
    Verdict::Refused(Refusal::NotAllowed)
)]
#[case::cargo_crate(
    Ecosystem::Cargo,
    "some-crate",
    Usage::Unmodified,
    Verdict::Refused(Refusal::NotAllowed)
)]
#[case::cargo_download_only(
    Ecosystem::Cargo,
    "some-crate",
    Usage::DownloadOnly,
    Verdict::Refused(Refusal::NotAllowed)
)]
#[case::other_input_set_download_only(
    Ecosystem::CleanUpRules,
    "some-list",
    Usage::DownloadOnly,
    Verdict::Refused(Refusal::NotAllowed)
)]
#[case::npm_caniuse_lite_still_allowed(
    Ecosystem::Npm,
    "caniuse-lite",
    Usage::Unmodified,
    allowed("CC-BY-4.0")
)]
#[case::npm_other_package_refused(
    Ecosystem::Npm,
    "other-package",
    Usage::Unmodified,
    Verdict::Refused(Refusal::NotAllowed)
)]
#[case::compiled_filter_list_still_adapts_to_cc_by_sa(
    Ecosystem::CleanUpRules,
    "Fanboy Annoyance",
    Usage::CompiledFilterList,
    allowed("CC-BY-SA-4.0")
)]
fn cc_by_4_0_downloaded_mouse_trajectories_scope(
    #[case] ecosystem: Ecosystem,
    #[case] name: &str,
    #[case] usage: Usage,
    #[case] verdict: Verdict,
) {
    assert_eq!(
        judge_package(ecosystem, name, Some("CC-BY-4.0"), usage),
        verdict
    );
}

/// CC-BY-SA-4.0 under `only = "compiled-filter-lists"` is allowed solely for
/// `Usage::CompiledFilterList`; `Unmodified`, `Modified`, and `DownloadOnly`
/// are all refused (ADR 0018, ADR 0047).
#[rstest]
#[case::compiled_filter_list(Usage::CompiledFilterList, allowed("CC-BY-SA-4.0"))]
#[case::unmodified(Usage::Unmodified, Verdict::Refused(Refusal::NotAllowed))]
#[case::modified(Usage::Modified, Verdict::Refused(Refusal::NotAllowed))]
#[case::download_only(Usage::DownloadOnly, Verdict::Refused(Refusal::NotAllowed))]
fn cc_by_sa_4_0_compiled_filter_lists_only(#[case] usage: Usage, #[case] verdict: Verdict) {
    assert_eq!(judge(Some("CC-BY-SA-4.0"), usage), verdict);
}
