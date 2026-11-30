"""Goodfetch's shared pytest plugin (ADR 0062).

Its fixtures reach the setup `goodfetch-test-env` prepares, as Rust tests get
it from `TestEnv::new()`; nothing of that setup is rewritten in Python.
"""

from goodfetch_test_support.answering import EngineAnswering
from goodfetch_test_support.canaries import (
    Canary,
    CanaryHit,
    CanaryOutputUnreadable,
    Encoding,
    NamedOutput,
    Placement,
    SecretKind,
    search_canaries,
)
from goodfetch_test_support.case_log import (
    CaseListInvalid,
    CaseLogEntryInvalid,
    ClientCaseRecord,
    ClientCaseUntagged,
)
from goodfetch_test_support.daemon import Daemon, DaemonNotRequested
from goodfetch_test_support.environment import (
    BrowserDownload,
    ProcessesAlive,
    Product,
    TestEnv,
    TestEnvError,
    project_script,
    scripted_engine_client_methods,
    scripted_engine_env,
    scripted_engine_environment,
    scripted_engine_record,
    until_scripted_engine_read,
)
from goodfetch_test_support.fork import (
    FORK_DEADLINE_SECONDS,
    FORK_FIX,
    run_in_forked_child,
)
from goodfetch_test_support.journey import (
    EngineVersionUnreported,
    FinishedJourneyRun,
    JourneyInvalid,
    JourneyOther,
    JourneyRun,
    JourneyUnreadable,
    SurfaceUnlisted,
    VariantNotProved,
    journey,
    judge_task,
    start_journey_run,
)
from goodfetch_test_support.journey_surfaces import (
    AirbyteIntegrationJourneyContext,
    IntegrationRpcError,
    PythonAdapterJourneyContext,
    configure_journey_proving_ground_access,
    run_airbyte_integration_journey,
    run_python_adapter_journey,
)
from goodfetch_test_support.locales import TimeZoneCase, locales, time_zones
from goodfetch_test_support.play_script import (
    Closed,
    DropUnsupported,
    Ending,
    Exited,
    Finished,
    InMemoryTransport,
    NothingToAnswer,
    PlayedMessage,
    PlayedRaw,
    PlayedScript,
    PlayFailed,
    UnexpectedMessage,
    UnusedStep,
    play_script,
)
from goodfetch_test_support.protocol_counts import (
    ProtocolBytes,
    ProtocolCounts,
    protocol_counts,
)
from goodfetch_test_support.proving_ground import (
    OracleRefused,
    ProvingGround,
    ProvingGroundFixtures,
    ProvingGroundRoutes,
    ProvingGroundUnseeded,
    ProxyCredentials,
    proving_ground_routes,
)
from goodfetch_test_support.result_document import write_journey_document
from goodfetch_test_support.schemas import SchemaError
from goodfetch_test_support.scripted_daemon import (
    ScriptedDaemon,
    ScriptedDaemonFailed,
    ScriptedDaemonMode,
    start_scripted_daemon,
)
from goodfetch_test_support.snapshot import redact
from goodfetch_test_support.tools import Tool, Tools, ToolsError
from goodfetch_test_support.unicode_record import (
    UnicodeField,
    UnicodeRecord,
    unicode_record,
)
from goodfetch_test_support.ways import Way, three_ways, until
from goodfetch_test_support.webhook_signatures import (
    SignedVector,
    VerificationCase,
    WebhookSignatures,
    webhook_signatures,
)
from goodfetch_test_support.workspace import WORKSPACE

__all__ = [
    "FORK_DEADLINE_SECONDS",
    "FORK_FIX",
    "WORKSPACE",
    "AirbyteIntegrationJourneyContext",
    "BrowserDownload",
    "Canary",
    "CanaryHit",
    "CanaryOutputUnreadable",
    "CaseListInvalid",
    "CaseLogEntryInvalid",
    "ClientCaseRecord",
    "ClientCaseUntagged",
    "Closed",
    "Daemon",
    "DaemonNotRequested",
    "DropUnsupported",
    "Encoding",
    "Ending",
    "EngineAnswering",
    "EngineVersionUnreported",
    "Exited",
    "Finished",
    "FinishedJourneyRun",
    "InMemoryTransport",
    "IntegrationRpcError",
    "JourneyInvalid",
    "JourneyOther",
    "JourneyRun",
    "JourneyUnreadable",
    "NamedOutput",
    "NothingToAnswer",
    "OracleRefused",
    "Placement",
    "PlayFailed",
    "PlayedMessage",
    "PlayedRaw",
    "PlayedScript",
    "ProcessesAlive",
    "Product",
    "ProtocolBytes",
    "ProtocolCounts",
    "ProvingGround",
    "ProvingGroundFixtures",
    "ProvingGroundRoutes",
    "ProvingGroundUnseeded",
    "ProxyCredentials",
    "PythonAdapterJourneyContext",
    "SchemaError",
    "ScriptedDaemon",
    "ScriptedDaemonFailed",
    "ScriptedDaemonMode",
    "SecretKind",
    "SignedVector",
    "SurfaceUnlisted",
    "TestEnv",
    "TestEnvError",
    "TimeZoneCase",
    "Tool",
    "Tools",
    "ToolsError",
    "UnexpectedMessage",
    "UnicodeField",
    "UnicodeRecord",
    "UnusedStep",
    "VariantNotProved",
    "VerificationCase",
    "Way",
    "WebhookSignatures",
    "configure_journey_proving_ground_access",
    "journey",
    "judge_task",
    "locales",
    "play_script",
    "project_script",
    "protocol_counts",
    "proving_ground_routes",
    "redact",
    "run_airbyte_integration_journey",
    "run_in_forked_child",
    "run_python_adapter_journey",
    "scripted_engine_client_methods",
    "scripted_engine_env",
    "scripted_engine_environment",
    "scripted_engine_record",
    "search_canaries",
    "start_journey_run",
    "start_scripted_daemon",
    "three_ways",
    "time_zones",
    "unicode_record",
    "until",
    "until_scripted_engine_read",
    "webhook_signatures",
    "write_journey_document",
]
