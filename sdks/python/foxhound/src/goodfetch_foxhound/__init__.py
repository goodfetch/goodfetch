"""Foxhound's Python SDK, built on the Collie client package (ADR 0095).

Where the main types live (ADR 0117): `goodfetch_collie` holds
`AsyncCollie` and the sync `Collie`; the Collie client package,
`goodfetch_collie_client`, holds `AsyncRun` and `Run`, `AsyncSession` and
`Session`, `AsyncPage` and `Page`, `AsyncLocator` and `Locator`, with the
results and the errors; this package, `goodfetch_foxhound`, holds
`AsyncFoxhound` and `Foxhound`, and a crawl's `Crawl`, `Label`, `Dataset`
and `CrawlContext` belong to it.

This package, `goodfetch_foxhound`, holds `AsyncFoxhound` and the sync
`Foxhound`, which carry every member of Collie's Connection under the same
names and extend the Collie client package's `AsyncConnection` and
`Connection`. Its Runs, results and error classes are the client package's
own, `goodfetch_collie_client`'s, so a helper written for Collie takes them
and an `except` on a Collie error class catches them. It re-exports
`ExperimentalWarning`, the category of an Experimental member's warning
(ADR 0030), which a program's filter names. `generated` holds the
layer `xtask codegen` writes from Foxhound's own entries of the catalog, and
`goodfetch_foxhound.testing` opens a Connection over a transport a test
holds. `connect()` registers the program's own Fetch backends and Sinks by
name, typed by `handlers` (ADR 0104).

The Connection reaches a Daemon or finds Foxhound's executable, reading
`GOODFETCH_URL`, `GOODFETCH_TOKEN`, `GOODFETCH_HOME` and
`GOODFETCH_FOXHOUND_ENGINE_PATH`, never Collie's variable. Importing it
reads, starts, patches and logs nothing (ADR 0078).
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from goodfetch_collie_client.cdp_endpoint import AsyncCDPEndpoint, CDPEndpoint
from goodfetch_collie_client.generated.closed_values import AriaRoleName
from goodfetch_collie_client.generated.handles import (
    AsyncLocator,
    AsyncPage,
    Locator,
    Page,
)
from goodfetch_collie_client.lending import (
    lend_to_browser_use,
    lend_to_playwright,
)
from goodfetch_collie_client.locator import TextMatch
from goodfetch_collie_client.markers import ExperimentalWarning
from goodfetch_collie_client.secrets import SecretPlaceholder, secret
from goodfetch_collie_client.selection import (
    AsyncRunSelection,
    DispatchDecision,
    InspectRunOutcome,
    PlannedRun,
    RunSelection,
    SelectedRunSpec,
    SelectionCancel,
    SelectionReview,
    StartRunOutcome,
    StartSelectionOptions,
    StopRunOutcome,
    StopRunTarget,
    UnsentReason,
    async_inspect_runs,
    async_stop_runs,
    inspect_runs,
    new_planned_run_id,
    sort_needs_you_items,
    stop_runs,
)

from goodfetch_foxhound.batch import (
    AsyncBatchRun,
    AsyncBatchView,
    BatchRun,
    BatchView,
)
from goodfetch_foxhound.crawl import (
    AfterResponseContext,
    AsyncAfterResponseContext,
    AsyncAttemptRun,
    AsyncBeforeRecordCommitContext,
    AsyncBeforeRequestContext,
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncPageHookContext,
    AttemptRun,
    BeforeRecordCommitContext,
    BeforeRequestContext,
    Crawl,
    CrawlContext,
    CrawlRequest,
    Dataset,
    DatasetRecord,
    Label,
    LinkPattern,
    PageHookContext,
    RequestChange,
    ResponseChange,
    seed,
    sitemap,
    syndication,
)
from goodfetch_foxhound.crawl_run import AsyncCrawlRun, CodeFreeCrawl, CrawlRun
from goodfetch_foxhound.crawl_run_view import AsyncCrawlRunView, CrawlRunView
from goodfetch_foxhound.export import (
    AsyncExport,
    AsyncStaticExport,
    Export,
    StaticExport,
)
from goodfetch_foxhound.foxhound import AsyncFoxhound, Connecting, Foxhound
from goodfetch_foxhound.generated.open_values import (
    CrawlHookStage,
    FetchTier,
    OutcomeKind,
    SkipReason,
)
from goodfetch_foxhound.generated.settings import DatasetSettings, SinkSettings
from goodfetch_foxhound.handlers import (
    AsyncFetchBackendHandler,
    AsyncSinkHandler,
    BackendRequest,
    BackendResponse,
    FetchBackendHandler,
    SinkDelivery,
    SinkHandler,
)
from goodfetch_foxhound.selection import (
    AsyncCrawlSelection,
    CrawlSelection,
    CrawlSelectionReview,
    PlannedCrawl,
    SelectedCrawlSpec,
    StartCrawlOutcome,
    StartCrawlSelectionOptions,
)

if TYPE_CHECKING:
    from goodfetch_collie_client.generated.models import AriaRole, TextLocationMatch

    from goodfetch_foxhound.generated.models import (
        AdmissionDecision,
        AdmissionIdentityProof,
        AttemptError,
        BatchAppended,
        BatchAppendParams,
        BatchDeliveriesPage,
        BatchDeliverParams,
        BatchDeliveryItem,
        BatchDeliveryKind,
        BatchInput,
        BatchInputReceipt,
        BatchRetried,
        BatchRetryParams,
        BatchSnapshotEntry,
        BatchSnapshotPage,
        BatchSnapshotParams,
        BatchStarted,
        BatchStartParams,
        CandidateSourceOccurrence,
        CrawlDeclaration,
        CrawlExtraction,
        CrawlMapParams,
        CrawlMapResult,
        CrawlReadParams,
        CrawlReadResult,
        CrawlRequestId,
        CrawlRequestOutcome,
        CursorInvalidDetails,
        DatasetRecordRef,
        DatasetSequence,
        DeliveryCursor,
        ExportCompression,
        ExportFormat,
        ExportId,
        ExportSaved,
        FieldCoverage,
        InputPosition,
        MapCandidate,
        MapLimits,
        MapOmission,
        MapOmissionKind,
        MapPriority,
        MapPriorityRule,
        MapSourceKind,
        MapSourceOutcome,
        MapSources,
        MapSourceStatus,
        MapStatus,
        NothingCommitted,
        OutcomeRequest,
        PositionCorrelation,
        QualityErrorBreakdown,
        QualityFinding,
        QualityFindingSeverity,
        QualityPopulation,
        QualityStatus,
        QualityThresholds,
        RunCompareQualityParams,
        RunCompareQualityResult,
        RunQualityEntry,
        StaticExportedFile,
        StaticExportSaved,
        StaticMissingReason,
        StaticMissingResource,
        StaticResourceKind,
        YieldComparisonInput,
        YieldEndingSnapshot,
        YieldReport,
        YieldStatus,
    )

_LAZY_COLLIE_MODELS = frozenset({"AriaRole", "TextLocationMatch"})
_LAZY_FOXHOUND_MODELS = frozenset(
    {
        "AdmissionDecision",
        "AdmissionIdentityProof",
        "AttemptError",
        "BatchAppendParams",
        "BatchAppended",
        "BatchDeliverParams",
        "BatchDeliveriesPage",
        "BatchDeliveryItem",
        "BatchDeliveryKind",
        "BatchInput",
        "BatchInputReceipt",
        "BatchRetried",
        "BatchRetryParams",
        "BatchSnapshotEntry",
        "BatchSnapshotPage",
        "BatchSnapshotParams",
        "BatchStartParams",
        "BatchStarted",
        "CandidateSourceOccurrence",
        "CrawlDeclaration",
        "CrawlExtraction",
        "CrawlMapParams",
        "CrawlMapResult",
        "CrawlReadParams",
        "CrawlReadResult",
        "CrawlRequestId",
        "CrawlRequestOutcome",
        "CursorInvalidDetails",
        "DatasetRecordRef",
        "DatasetSequence",
        "DeliveryCursor",
        "ExportCompression",
        "ExportFormat",
        "ExportId",
        "ExportSaved",
        "FieldCoverage",
        "InputPosition",
        "MapCandidate",
        "MapLimits",
        "MapOmission",
        "MapOmissionKind",
        "MapPriority",
        "MapPriorityRule",
        "MapSourceKind",
        "MapSourceOutcome",
        "MapSourceStatus",
        "MapSources",
        "MapStatus",
        "NothingCommitted",
        "OutcomeRequest",
        "PositionCorrelation",
        "QualityErrorBreakdown",
        "QualityFinding",
        "QualityFindingSeverity",
        "QualityPopulation",
        "QualityStatus",
        "QualityThresholds",
        "RunCompareQualityParams",
        "RunCompareQualityResult",
        "RunQualityEntry",
        "StaticExportSaved",
        "StaticExportedFile",
        "StaticMissingReason",
        "StaticMissingResource",
        "StaticResourceKind",
        "YieldComparisonInput",
        "YieldEndingSnapshot",
        "YieldReport",
        "YieldStatus",
    }
)


if not TYPE_CHECKING:

    def __getattr__(name: str) -> object:
        """Lazily resolves re-exported generated models on attribute access."""
        if name in _LAZY_COLLIE_MODELS:
            from goodfetch_collie_client.generated import models as collie_models

            value: object = getattr(collie_models, name)
            globals()[name] = value
            return value
        if name in _LAZY_FOXHOUND_MODELS:
            from goodfetch_foxhound.generated import models as foxhound_models

            value = getattr(foxhound_models, name)
            globals()[name] = value
            return value
        message = f"module {__name__!r} has no attribute {name!r}"
        raise AttributeError(message)


__all__ = [
    "AdmissionDecision",
    "AdmissionIdentityProof",
    "AfterResponseContext",
    "AriaRole",
    "AriaRoleName",
    "AsyncAfterResponseContext",
    "AsyncAttemptRun",
    "AsyncBatchRun",
    "AsyncBatchView",
    "AsyncBeforeRecordCommitContext",
    "AsyncBeforeRequestContext",
    "AsyncCDPEndpoint",
    "AsyncCrawl",
    "AsyncCrawlContext",
    "AsyncCrawlRun",
    "AsyncCrawlRunView",
    "AsyncCrawlSelection",
    "AsyncExport",
    "AsyncFetchBackendHandler",
    "AsyncFoxhound",
    "AsyncLocator",
    "AsyncPage",
    "AsyncPageHookContext",
    "AsyncRunSelection",
    "AsyncSinkHandler",
    "AsyncStaticExport",
    "AttemptError",
    "AttemptRun",
    "BackendRequest",
    "BackendResponse",
    "BatchAppendParams",
    "BatchAppended",
    "BatchDeliverParams",
    "BatchDeliveriesPage",
    "BatchDeliveryItem",
    "BatchDeliveryKind",
    "BatchInput",
    "BatchInputReceipt",
    "BatchRetried",
    "BatchRetryParams",
    "BatchRun",
    "BatchSnapshotEntry",
    "BatchSnapshotPage",
    "BatchSnapshotParams",
    "BatchStartParams",
    "BatchStarted",
    "BatchView",
    "BeforeRecordCommitContext",
    "BeforeRequestContext",
    "CDPEndpoint",
    "CandidateSourceOccurrence",
    "CodeFreeCrawl",
    "Connecting",
    "Crawl",
    "CrawlContext",
    "CrawlDeclaration",
    "CrawlExtraction",
    "CrawlHookStage",
    "CrawlMapParams",
    "CrawlMapResult",
    "CrawlReadParams",
    "CrawlReadResult",
    "CrawlRequest",
    "CrawlRequestId",
    "CrawlRequestOutcome",
    "CrawlRun",
    "CrawlRunView",
    "CrawlSelection",
    "CrawlSelectionReview",
    "CursorInvalidDetails",
    "Dataset",
    "DatasetRecord",
    "DatasetRecordRef",
    "DatasetSequence",
    "DatasetSettings",
    "DeliveryCursor",
    "DispatchDecision",
    "ExperimentalWarning",
    "Export",
    "ExportCompression",
    "ExportFormat",
    "ExportId",
    "ExportSaved",
    "FetchBackendHandler",
    "FetchTier",
    "FieldCoverage",
    "Foxhound",
    "InputPosition",
    "InspectRunOutcome",
    "Label",
    "LinkPattern",
    "Locator",
    "MapCandidate",
    "MapLimits",
    "MapOmission",
    "MapOmissionKind",
    "MapPriority",
    "MapPriorityRule",
    "MapSourceKind",
    "MapSourceOutcome",
    "MapSourceStatus",
    "MapSources",
    "MapStatus",
    "NothingCommitted",
    "OutcomeKind",
    "OutcomeRequest",
    "Page",
    "PageHookContext",
    "PlannedCrawl",
    "PlannedRun",
    "PositionCorrelation",
    "QualityErrorBreakdown",
    "QualityFinding",
    "QualityFindingSeverity",
    "QualityPopulation",
    "QualityStatus",
    "QualityThresholds",
    "RequestChange",
    "ResponseChange",
    "RunCompareQualityParams",
    "RunCompareQualityResult",
    "RunQualityEntry",
    "RunSelection",
    "SecretPlaceholder",
    "SelectedCrawlSpec",
    "SelectedRunSpec",
    "SelectionCancel",
    "SelectionReview",
    "SinkDelivery",
    "SinkHandler",
    "SinkSettings",
    "SkipReason",
    "StartCrawlOutcome",
    "StartCrawlSelectionOptions",
    "StartRunOutcome",
    "StartSelectionOptions",
    "StaticExport",
    "StaticExportSaved",
    "StaticExportedFile",
    "StaticMissingReason",
    "StaticMissingResource",
    "StaticResourceKind",
    "StopRunOutcome",
    "StopRunTarget",
    "TextLocationMatch",
    "TextMatch",
    "UnsentReason",
    "YieldComparisonInput",
    "YieldEndingSnapshot",
    "YieldReport",
    "YieldStatus",
    "async_inspect_runs",
    "async_stop_runs",
    "inspect_runs",
    "lend_to_browser_use",
    "lend_to_playwright",
    "new_planned_run_id",
    "secret",
    "seed",
    "sitemap",
    "sort_needs_you_items",
    "stop_runs",
    "syndication",
]
