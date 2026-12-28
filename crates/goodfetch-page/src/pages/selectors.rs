//! Read-only bounded text location (`page.locate_text`, #4862) and
//! example-based related selector suggestion (`page.suggest_related`, #4863)
//! over one immutable Page observation (Spec #4756).
//!
//! Served HTML documents reuse their [`crate::kept_tree::KeptTree`] with zero
//! extra HTML parses and zero tree copies; live browser pages read one
//! [`page_reads::document`] observation and analyze on `TaskOwner::analysis`.
//! Never waits, navigates, dispatches input, or confers Guard authority.

use goodfetch_counted_work::{CountedWork, ParsedHtml};
use goodfetch_engine::{CallContext, CallError, named};
use goodfetch_extractor::Serialization;
use goodfetch_extractor::selectors::{
    self as ext, AmbiguityReason as ExtAmbiguityReason, DocumentSnapshot, ElementIndex,
    ExampleLocator as ExtExampleLocator, ExampleTarget as ExtExampleTarget, LocateTextBounds,
    LocateTextError, LocateTextRequest, MatchSelector as ExtMatchSelector,
    RelatedNode as ExtRelatedNode, RelatedSuggestion as ExtRelatedSuggestion,
    RelatedSuggestionReport, SearchTruncation as ExtSearchTruncation, SnapshotRevision,
    SuggestRelatedBounds, SuggestRelatedError, SuggestRelatedRequest,
    SuggestTruncation as ExtSuggestTruncation, SuggestionAmbiguity as ExtSuggestionAmbiguity,
    TextLocateReport, TextMatch as ExtTextMatch, TextQuery as ExtTextQuery,
    UniqueSelectorFailureReason as ExtUniqueFailureReason,
};
use goodfetch_protocol::connection::{CancelledBy, cancelled_call};
use goodfetch_protocol::page::selectors::{
    AmbiguityReason, ExampleLocator, LocateTextLimits, LocateTextParams, LocateTextResult,
    MatchSelector, PAGE_LOCATE_TEXT, PAGE_SUGGEST_RELATED, RelatedNode, RelatedSuggestion,
    SNAPSHOT_STALE, SUGGESTION_EXAMPLE_INVALID, SearchTruncation, SnapshotStaleDetails,
    SuggestRelatedLimits, SuggestRelatedParams, SuggestRelatedResult, SuggestTruncation,
    SuggestionAmbiguity, SuggestionExampleInvalidDetails, SuggestionExampleInvalidReason,
    TEXT_PATTERN_INVALID, TextLocationMatch, TextPatternInvalidDetails, TextQuery,
    UniqueSelectorFailureReason,
};
use goodfetch_protocol::page::{PageId, SELECTOR_INVALID, SelectorInvalidDetails};

use super::Pages;
use crate::cdp::CdpPage;
use crate::page_reads;
use crate::sessions::{self, OpenPage, PageEvent};

/// Runs `on_tree` (reusing a served `KeptTree` with zero extra HTML parses) or
/// `on_html` (analyzing served raw HTML or one browser `page_reads::document`
/// observation on `TaskOwner::analysis`), sharing cancellation checks and
/// `run_id` span recording between `page.locate_text` and `page.suggest_related`.
async fn read_snapshot<T, FTree, FHtml>(
    pages: &Pages,
    page_id: &PageId,
    operation: &'static str,
    context: &CallContext,
    on_tree: FTree,
    on_html: FHtml,
) -> Result<T, CallError>
where
    T: Send + 'static,
    FTree: FnOnce(&ParsedHtml, SnapshotRevision, &CountedWork) -> Result<T, CallError>
        + Send
        + 'static,
    FHtml: FnOnce(&str, SnapshotRevision, &CountedWork) -> Result<T, CallError> + Send + 'static,
{
    if context.is_cancelled() {
        return Err(cancelled(operation));
    }

    if let Some(served) = pages.product.document(page_id) {
        let identity = &served.run.identity;
        tracing::Span::current().record("run_id", identity.id().as_str());
        let html = served.html.clone();
        let work = identity.metrics().counted_work().clone();
        let outcome = if let Some(tree) = &served.tree {
            tree.read(move |kept| {
                let revision = SnapshotRevision::from_html(&html);
                on_tree(kept, revision, &work)
            })
            .await
            .ok_or_else(|| sessions::page_closed(page_id))?
        } else {
            let counted = identity.metrics().counted_work();
            identity
                .owner()
                .analysis(counted, move || {
                    let revision = SnapshotRevision::from_html(&html);
                    on_html(&html, revision, &work)
                })
                .await
        };
        if context.is_cancelled() {
            return Err(cancelled(operation));
        }
        return outcome;
    }

    let deadline = |page: &OpenPage| page.driver.navigation_deadline(None);
    let (page, _) = pages.open(page_id, deadline, Some(context)).await?;
    tracing::Span::current().record("run_id", page.run.identity.id().as_str());
    if context.is_cancelled() {
        return Err(cancelled(operation));
    }
    let cdp = CdpPage::of(&page.driver);
    let for_model = context.surface().acts_for_model();
    let document = page
        .life
        .call(
            PageEvent::read(for_model),
            page_reads::document(&cdp, page.run.identity.settings()),
        )
        .await?;
    if context.is_cancelled() {
        return Err(cancelled(operation));
    }
    let work = page.run.identity.metrics().counted_work().clone();
    let outcome = page
        .run
        .identity
        .owner()
        .analysis(page.run.identity.metrics().counted_work(), move || {
            let html = Serialization::Dom.as_content(&document.html);
            let revision = SnapshotRevision::from_html(&html);
            on_html(&html, revision, &work)
        })
        .await;
    if context.is_cancelled() {
        return Err(cancelled(operation));
    }
    outcome
}

/// Handles `page.locate_text` (#4862) on served HTML documents and live browser pages.
#[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_LOCATE_TEXT.name, run_id = tracing::field::Empty))]
pub(super) async fn locate_text(
    pages: &Pages,
    params: LocateTextParams,
    context: &CallContext,
) -> Result<LocateTextResult, CallError> {
    let page_id = params.page_id.clone();
    let expected_for_tree = params.expected_revision.clone();
    let expected_for_html = params.expected_revision.clone();
    let request_for_tree = to_locate_request(&params);
    let request_for_html = request_for_tree.clone();

    let report = read_snapshot(
        pages,
        &page_id,
        PAGE_LOCATE_TEXT.name,
        context,
        move |kept, revision, work| {
            run_locate_on_snapshot(
                &DocumentSnapshot::new(kept, revision),
                expected_for_tree.as_deref(),
                &request_for_tree,
                work,
            )
        },
        move |html, revision, work| {
            if let Some(err) = check_blank_expected(expected_for_html.as_deref(), &revision) {
                return Err(err);
            }
            ext::locate_text_html(html, revision, &request_for_html, work).map_err(map_locate_error)
        },
    )
    .await?;
    Ok(project_locate_report(report))
}

/// Handles `page.suggest_related` (#4863) on served HTML documents and live browser pages.
#[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %params.page_id.0, operation = PAGE_SUGGEST_RELATED.name, run_id = tracing::field::Empty))]
pub(super) async fn suggest_related(
    pages: &Pages,
    params: SuggestRelatedParams,
    context: &CallContext,
) -> Result<SuggestRelatedResult, CallError> {
    let page_id = params.page_id.clone();
    let example_revision_tree = params.example.revision.clone();
    let example_revision_html = params.example.revision.clone();
    let example_selector_tree = match &params.example.locator {
        ExampleLocator::Selector { selector } => Some(selector.clone()),
        ExampleLocator::Element { .. } => None,
    };
    let example_selector_html = example_selector_tree.clone();
    let scope_tree = params.subtree_scope.clone();
    let scope_html = params.subtree_scope.clone();
    let parsed_tree = to_suggest_request(&params);
    let parsed_html = parsed_tree.clone();

    let report = read_snapshot(
        pages,
        &page_id,
        PAGE_SUGGEST_RELATED.name,
        context,
        move |kept, revision, work| {
            let Some(request) = parsed_tree else {
                return Err(stale_error(&example_revision_tree, revision.as_str()));
            };
            ext::suggest_related(&DocumentSnapshot::new(kept, revision), &request, work).map_err(
                |err| {
                    map_suggest_error(err, example_selector_tree.as_deref(), scope_tree.as_deref())
                },
            )
        },
        move |html, revision, work| {
            let Some(request) = parsed_html else {
                return Err(stale_error(&example_revision_html, revision.as_str()));
            };
            ext::suggest_related_html(html, revision, &request, work).map_err(|err| {
                map_suggest_error(err, example_selector_html.as_deref(), scope_html.as_deref())
            })
        },
    )
    .await?;
    Ok(project_suggest_report(report))
}

fn run_locate_on_snapshot(
    snapshot: &DocumentSnapshot<'_>,
    expected_raw: Option<&str>,
    request: &LocateTextRequest,
    work: &CountedWork,
) -> Result<TextLocateReport, CallError> {
    if let Some(err) = check_blank_expected(expected_raw, snapshot.revision()) {
        return Err(err);
    }
    ext::locate_text(snapshot, request, work).map_err(map_locate_error)
}

fn check_blank_expected(
    expected_raw: Option<&str>,
    actual: &SnapshotRevision,
) -> Option<CallError> {
    let raw = expected_raw?;
    if raw.trim().is_empty() {
        Some(stale_error(raw, actual.as_str()))
    } else {
        None
    }
}

fn cancelled(operation: &'static str) -> CallError {
    CallError::from_wire(cancelled_call(
        CancelledBy::Client,
        &format!("`{operation}` was cancelled."),
    ))
}

fn stale_error(expected: &str, actual: &str) -> CallError {
    CallError::new(
        &SNAPSHOT_STALE,
        format!("Snapshot revision `{expected}` is stale; current observation is `{actual}`."),
        &SnapshotStaleDetails {
            expected: expected.to_owned(),
            actual: actual.to_owned(),
            fix: "Re-read the page with `page.locate_text` to obtain the current snapshot revision before retrying.".to_owned(),
        },
    )
}

fn sat_u32(v: usize) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

fn opt_usize(v: Option<u32>, default: usize) -> usize {
    v.map_or(default, |n| usize::try_from(n).unwrap_or(usize::MAX))
}

fn to_locate_request(params: &LocateTextParams) -> LocateTextRequest {
    let defaults = LocateTextBounds::default();
    let query = match &params.query {
        TextQuery::Literal {
            needle,
            case_sensitive,
        } => ExtTextQuery::Literal {
            needle: needle.clone(),
            case_sensitive: *case_sensitive,
        },
        TextQuery::Regex { pattern } => ExtTextQuery::Regex {
            pattern: pattern.clone(),
        },
    };
    LocateTextRequest {
        query,
        scope: params.scope.clone(),
        expected_revision: params
            .expected_revision
            .as_deref()
            .and_then(SnapshotRevision::new),
        bounds: LocateTextBounds {
            max_nodes_visited: opt_usize(params.max_nodes_visited, defaults.max_nodes_visited),
            max_depth: opt_usize(params.max_depth, defaults.max_depth),
            max_matches: opt_usize(params.max_matches, defaults.max_matches),
            max_node_text_bytes: opt_usize(
                params.max_node_text_bytes,
                defaults.max_node_text_bytes,
            ),
            max_selector_depth: opt_usize(params.max_selector_depth, defaults.max_selector_depth),
            max_selector_candidates: opt_usize(
                params.max_selector_candidates,
                defaults.max_selector_candidates,
            ),
            allow_positional_selectors: params
                .allow_positional_selectors
                .unwrap_or(defaults.allow_positional_selectors),
        }
        .clamp_to_hard_limits(),
    }
}

fn to_suggest_request(params: &SuggestRelatedParams) -> Option<SuggestRelatedRequest> {
    let revision = SnapshotRevision::new(params.example.revision.clone())?;
    let defaults = SuggestRelatedBounds::default();
    let locator = match &params.example.locator {
        ExampleLocator::Selector { selector } => ExtExampleLocator::Selector(selector.clone()),
        ExampleLocator::Element { element_index } => ExtExampleLocator::Element(ElementIndex(
            usize::try_from(*element_index).unwrap_or(usize::MAX),
        )),
    };
    Some(SuggestRelatedRequest {
        example: ExtExampleTarget { revision, locator },
        subtree_scope: params.subtree_scope.clone(),
        bounds: SuggestRelatedBounds {
            max_nodes_visited: opt_usize(params.max_nodes_visited, defaults.max_nodes_visited),
            max_suggestions: opt_usize(params.max_suggestions, defaults.max_suggestions),
            max_members_per_suggestion: opt_usize(
                params.max_members_per_suggestion,
                defaults.max_members_per_suggestion,
            ),
            max_candidates_evaluated: opt_usize(
                params.max_candidates_evaluated,
                defaults.max_candidates_evaluated,
            ),
            max_ancestor_depth: opt_usize(params.max_ancestor_depth, defaults.max_ancestor_depth),
            max_node_text_bytes: opt_usize(
                params.max_node_text_bytes,
                defaults.max_node_text_bytes,
            ),
            include_singleton: params
                .include_singleton
                .unwrap_or(defaults.include_singleton),
        }
        .clamp_to_hard_limits(),
    })
}

fn map_locate_error(err: LocateTextError) -> CallError {
    match err {
        LocateTextError::StaleSnapshot { expected, actual } => {
            stale_error(expected.as_str(), actual.as_str())
        }
        LocateTextError::InvalidPattern { pattern, reason } => CallError::new(
            &TEXT_PATTERN_INVALID,
            format!("Invalid text query pattern `{pattern}`: {reason}"),
            &TextPatternInvalidDetails {
                pattern,
                reason,
                fix: "Pass a non-empty literal needle or a valid Rust regular expression pattern."
                    .to_owned(),
            },
        ),
        LocateTextError::InvalidScope { selector, reason } => CallError::new(
            &SELECTOR_INVALID,
            format!("Invalid CSS scope selector `{selector}`: {reason}"),
            &SelectorInvalidDetails {
                selector,
                reason,
                fix: format!(
                    "Pass a valid non-empty standard CSS selector for `{}`, or omit `{}`.",
                    named::parameter("scope"),
                    named::parameter("scope"),
                ),
            },
        ),
    }
}

fn example_invalid_error(
    message: String,
    reason: SuggestionExampleInvalidReason,
    selector: Option<String>,
    scope: Option<String>,
    match_count: Option<u32>,
    fix: String,
) -> CallError {
    CallError::new(
        &SUGGESTION_EXAMPLE_INVALID,
        message,
        &SuggestionExampleInvalidDetails {
            reason,
            selector,
            scope,
            match_count,
            fix,
        },
    )
}

fn map_suggest_error(
    err: SuggestRelatedError,
    example_selector: Option<&str>,
    scope_hint: Option<&str>,
) -> CallError {
    let example_sel = example_selector.map(ToOwned::to_owned);
    let scope_opt = scope_hint.map(ToOwned::to_owned);
    match err {
        SuggestRelatedError::StaleExample { expected, actual } => {
            stale_error(expected.as_str(), actual.as_str())
        }
        SuggestRelatedError::InvalidExampleSelector { selector, reason } => CallError::new(
            &SELECTOR_INVALID,
            format!("Invalid example CSS selector `{selector}`: {reason}"),
            &SelectorInvalidDetails {
                selector,
                reason,
                fix: format!(
                    "Pass a valid standard CSS selector for `{}.{}`, or pass an `{}` from `page.locate_text`.",
                    named::parameter("example"),
                    named::parameter("locator"),
                    named::parameter("element_index"),
                ),
            },
        ),
        SuggestRelatedError::InvalidScope { selector, reason } => CallError::new(
            &SELECTOR_INVALID,
            format!("Invalid subtree scope CSS selector `{selector}`: {reason}"),
            &SelectorInvalidDetails {
                selector,
                reason,
                fix: format!(
                    "Pass a valid non-empty standard CSS selector for `{}`, or omit `{}`.",
                    named::parameter("subtree_scope"),
                    named::parameter("subtree_scope"),
                ),
            },
        ),
        SuggestRelatedError::ExampleNotFound { reason } => example_invalid_error(
            format!("Example node not found on snapshot: {reason}"),
            SuggestionExampleInvalidReason::ExampleNotFound,
            example_sel,
            scope_opt,
            None,
            format!(
                "Locate the target element with `page.locate_text` first and supply its verified selector or `{}`.",
                named::parameter("element_index"),
            ),
        ),
        SuggestRelatedError::AmbiguousExample {
            selector,
            match_count,
        } => example_invalid_error(
            format!(
                "Example selector `{selector}` matched {match_count} elements (expected exactly 1)."
            ),
            SuggestionExampleInvalidReason::AmbiguousExample,
            Some(selector),
            scope_opt,
            Some(sat_u32(match_count)),
            format!(
                "Provide a unique CSS selector or `{}` identifying one specific example element.",
                named::parameter("element_index"),
            ),
        ),
        SuggestRelatedError::ScopeNotFound { selector } => example_invalid_error(
            format!("Declared subtree scope `{selector}` matched zero elements."),
            SuggestionExampleInvalidReason::ScopeNotFound,
            example_sel,
            Some(selector),
            None,
            format!(
                "Use a `{}` selector that matches an existing container on the current snapshot.",
                named::parameter("subtree_scope"),
            ),
        ),
        SuggestRelatedError::ExampleOutsideSubtree { scope } => example_invalid_error(
            format!("Example element lies outside declared subtree `{scope}`."),
            SuggestionExampleInvalidReason::ExampleOutsideSubtree,
            example_sel,
            Some(scope),
            None,
            format!(
                "Choose an example inside `{}` or widen `{}` to enclose the example.",
                named::parameter("subtree_scope"),
                named::parameter("subtree_scope"),
            ),
        ),
    }
}

fn project_locate_report(report: TextLocateReport) -> LocateTextResult {
    LocateTextResult {
        revision: report.revision.as_str().to_owned(),
        matches: report.matches.into_iter().map(project_text_match).collect(),
        nodes_visited: sat_u32(report.nodes_visited),
        truncation: report.truncation.map(|t| match t {
            ExtSearchTruncation::MaxNodesVisited { limit } => SearchTruncation::MaxNodesVisited {
                limit: sat_u32(limit),
            },
            ExtSearchTruncation::MaxMatches { limit } => SearchTruncation::MaxMatches {
                limit: sat_u32(limit),
            },
            ExtSearchTruncation::MaxDepth { limit } => SearchTruncation::MaxDepth {
                limit: sat_u32(limit),
            },
        }),
        limits: LocateTextLimits {
            max_nodes_visited: sat_u32(report.limits.max_nodes_visited),
            max_depth: sat_u32(report.limits.max_depth),
            max_matches: sat_u32(report.limits.max_matches),
            max_node_text_bytes: sat_u32(report.limits.max_node_text_bytes),
            max_selector_depth: sat_u32(report.limits.max_selector_depth),
            max_selector_candidates: sat_u32(report.limits.max_selector_candidates),
            allow_positional_selectors: report.limits.allow_positional_selectors,
        },
    }
}

fn project_text_match(item: ExtTextMatch) -> TextLocationMatch {
    let selector = match item.selector {
        ExtMatchSelector::Unique(verified) => MatchSelector::Unique {
            selector: verified.as_str().to_owned(),
        },
        ExtMatchSelector::NotUnique(failure) => MatchSelector::NotUnique {
            reason: match failure.reason {
                ExtUniqueFailureReason::AmbiguousWithinBounds => {
                    UniqueSelectorFailureReason::AmbiguousWithinBounds
                }
                ExtUniqueFailureReason::CandidateBudgetExhausted => {
                    UniqueSelectorFailureReason::CandidateBudgetExhausted
                }
                ExtUniqueFailureReason::UnselectableNode => {
                    UniqueSelectorFailureReason::UnselectableNode
                }
            },
            smallest_match_count: failure.smallest_match_count.map(sat_u32),
            candidates_tried: sat_u32(failure.candidates_tried),
        },
    };
    TextLocationMatch {
        element_index: sat_u32(item.element_index.0),
        tag: item.tag,
        text: item.text,
        matched_text: item.matched_text,
        selector,
    }
}

fn project_related_node(node: ExtRelatedNode) -> RelatedNode {
    RelatedNode {
        element_index: sat_u32(node.element_index.0),
        tag: node.tag,
        text: node.text,
        is_example: node.is_example,
    }
}

fn project_suggestion(suggestion: ExtRelatedSuggestion) -> RelatedSuggestion {
    RelatedSuggestion {
        selector: suggestion.selector.as_str().to_owned(),
        total_matched: sat_u32(suggestion.total_matched),
        members: suggestion
            .members
            .into_iter()
            .map(project_related_node)
            .collect(),
        members_truncated: suggestion.members_truncated,
        heterogeneous_parents: suggestion.heterogeneous_parents,
        container_signatures: suggestion.container_signatures,
    }
}

fn project_ambiguity(ambiguity: ExtSuggestionAmbiguity) -> SuggestionAmbiguity {
    SuggestionAmbiguity {
        is_ambiguous: ambiguity.is_ambiguous,
        distinct_group_count: sat_u32(ambiguity.distinct_group_count),
        reasons: ambiguity
            .reasons
            .into_iter()
            .map(|reason| match reason {
                ExtAmbiguityReason::MultipleCandidateGroups {
                    distinct_group_count,
                } => AmbiguityReason::MultipleCandidateGroups {
                    distinct_group_count: sat_u32(distinct_group_count),
                },
                ExtAmbiguityReason::MixedContainersInCandidate {
                    selector,
                    container_signatures,
                } => AmbiguityReason::MixedContainersInCandidate {
                    selector,
                    container_signatures,
                },
            })
            .collect(),
    }
}

fn project_suggest_report(report: RelatedSuggestionReport) -> SuggestRelatedResult {
    SuggestRelatedResult {
        revision: report.revision.as_str().to_owned(),
        example: project_related_node(report.example),
        suggestions: report
            .suggestions
            .into_iter()
            .map(project_suggestion)
            .collect(),
        ambiguity: project_ambiguity(report.ambiguity),
        candidates_evaluated: sat_u32(report.candidates_evaluated),
        omitted_unreproducible: sat_u32(report.omitted_unreproducible),
        truncation: report.truncation.map(|t| match t {
            ExtSuggestTruncation::MaxNodesVisited { limit } => SuggestTruncation::MaxNodesVisited {
                limit: sat_u32(limit),
            },
            ExtSuggestTruncation::MaxCandidatesEvaluated { limit } => {
                SuggestTruncation::MaxCandidatesEvaluated {
                    limit: sat_u32(limit),
                }
            }
            ExtSuggestTruncation::MaxSuggestions { limit } => SuggestTruncation::MaxSuggestions {
                limit: sat_u32(limit),
            },
            ExtSuggestTruncation::MaxMembersPerSuggestion { limit } => {
                SuggestTruncation::MaxMembersPerSuggestion {
                    limit: sat_u32(limit),
                }
            }
        }),
        limits: SuggestRelatedLimits {
            max_nodes_visited: sat_u32(report.limits.max_nodes_visited),
            max_suggestions: sat_u32(report.limits.max_suggestions),
            max_members_per_suggestion: sat_u32(report.limits.max_members_per_suggestion),
            max_candidates_evaluated: sat_u32(report.limits.max_candidates_evaluated),
            max_ancestor_depth: sat_u32(report.limits.max_ancestor_depth),
            max_node_text_bytes: sat_u32(report.limits.max_node_text_bytes),
            include_singleton: report.limits.include_singleton,
        },
    }
}
