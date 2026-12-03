//! Saving and managing Saved identities through the client crate (ADRs 0056,
//! 0078 and 0092; issue 1311): the `identities-save-manage-and-pause` client
//! conformance case played against the Scripted engine as a Daemon.
//! TypeScript's `identities.test.ts` and Python's `test_identities.py` are its
//! twins.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, Error, ErrorCode};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::page::identity::{
    IdentityDeleted, IdentityExportParams, IdentityExported, IdentityImportParams,
    SavedIdentityInfo,
};
use goodfetch_protocol::page::pause::HumanPauseDeclinedDetails;
use goodfetch_protocol::page::session::SessionNotSavableDetails;
use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource, StateFileFormat};
use goodfetch_test_support::{TestEnv, case_logs};

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::failure;

const EXPORT_PASSPHRASE_REF: &str = "env:PORTAL_EXPORT_PASS";
const CANARY_SENTINEL: &str = "gf-secret-canary-not-on-wire-1311";

struct Outcomes {
    saved_name: String,
    listed: Vec<SavedIdentityInfo>,
    exported: IdentityExported,
    imported: SavedIdentityInfo,
    deleted: IdentityDeleted,
    not_savable: Error,
    model_declines: [Error; 4],
}

fn export_source() -> SessionSource {
    SessionSource::StateFile {
        path: Some("/tmp/portal.age".to_owned()),
        upload: None,
        format: Some(StateFileFormat::SessionExport),
        key: Some(EXPORT_PASSPHRASE_REF.to_owned()),
        domains: None,
    }
}

async fn play(endpoint: DaemonEndpoint) -> Outcomes {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        daemon_hello(),
    )
    .await
    .unwrap();

    // Reached without I/O before any call.
    let identities = connection.identities();

    let run = connection.start().await.unwrap();
    let fresh = run.new_session().source(None).await.unwrap();
    let saved_name = fresh.save_identity("portal").await.unwrap();
    let listed = identities.list().await.unwrap();
    let exported = identities
        .export(IdentityExportParams {
            name: "portal".to_owned(),
            public_key: None,
            passphrase: Some(EXPORT_PASSPHRASE_REF.to_owned()),
        })
        .await
        .unwrap();
    let imported = identities
        .import(IdentityImportParams {
            name: "portal-copy".to_owned(),
            source: export_source(),
            access_mode: None,
            locale: None,
            timezone_id: None,
            proxy_server: None,
            proxy_country: None,
            proxy_kind: None,
        })
        .await
        .unwrap();
    let deleted = identities.delete("portal-copy").await.unwrap();

    let profile = run
        .new_session()
        .source(Some(SessionSource::ProfileDirectory {
            path: "/tmp/chrome-profile".to_owned(),
            browser: BrowserName::Chromium,
            chromium_profile: None,
            domains: vec!["scope.test".to_owned()],
        }))
        .await
        .unwrap();
    let not_savable = failure(profile.save_identity("unsavable").await);

    let model_save = failure(fresh.save_identity("model-save").await);
    let model_import = failure(
        identities
            .import(IdentityImportParams {
                name: "model-import".to_owned(),
                source: export_source(),
                access_mode: None,
                locale: None,
                timezone_id: None,
                proxy_server: None,
                proxy_country: None,
                proxy_kind: None,
            })
            .await,
    );
    let model_delete = failure(identities.delete("portal").await);
    let model_export = failure(
        identities
            .export(IdentityExportParams {
                name: "portal".to_owned(),
                public_key: None,
                passphrase: Some(EXPORT_PASSPHRASE_REF.to_owned()),
            })
            .await,
    );

    run.finish().await.unwrap();
    connection.close().await.unwrap();
    drop((fresh, profile));

    Outcomes {
        saved_name,
        listed,
        exported,
        imported,
        deleted,
        not_savable,
        model_declines: [model_save, model_import, model_delete, model_export],
    }
}

/// The `identities-save-manage-and-pause` client conformance case, played by
/// the Scripted engine's Daemon: `collie.identities()` is reached without I/O,
/// saves/lists/exports (as `age`-encrypted bundle)/imports/deletes a Saved
/// identity, raises `session_not_savable` naming `state_file` on a Profile
/// directory Session, surfaces `human_pause_declined` when a model Client's
/// save/import/delete/export is declined in a Human pause, and keeps any Secret
/// canary out of returned structs, Debug representations, and errors.
///
/// Covers: story:11-93, operation:session.save_identity, operation:identity.list, operation:identity.import, operation:identity.delete, operation:identity.export, error:session_not_savable, error:human_pause_declined
#[test]
fn identities_save_manage_and_pause() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "identities-save-manage-and-pause",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, "run/identities-save-manage-and-pause.json");
    let outcomes = goodfetch_test_support::real_time_runtime().block_on(play(endpoint));

    assert_eq!(outcomes.saved_name, "portal");
    assert_eq!(outcomes.listed.len(), 1);
    let info = &outcomes.listed[0];
    assert_eq!(info.name, "portal");
    assert_eq!(info.access_mode, "standard");
    assert_eq!(info.domains, vec!["scope.test"]);
    assert_eq!(info.domain_expiries.len(), 1);
    assert_eq!(info.domain_expiries[0].domain, "scope.test");
    assert!(info.machine_bound);

    assert!(
        outcomes
            .exported
            .bundle
            .starts_with("-----BEGIN AGE ENCRYPTED FILE-----"),
        "export must be an age-encrypted bundle: {}",
        outcomes.exported.bundle
    );
    assert_eq!(outcomes.imported.name, "portal-copy");
    assert_eq!(outcomes.imported.source_kind.as_deref(), Some("state_file"));
    assert!(outcomes.deleted.deleted);

    assert_eq!(
        (
            outcomes.not_savable.code(),
            outcomes.not_savable.group(),
            outcomes.not_savable.retryable()
        ),
        (ErrorCode::SESSION_NOT_SAVABLE, ErrorGroup::Program, false)
    );
    let details = outcomes
        .not_savable
        .details::<SessionNotSavableDetails>()
        .expect("session_not_savable carries typed details");
    assert_eq!(details.source, "profile_directory");
    assert_eq!(details.alternative, "state_file");
    assert!(
        outcomes.not_savable.message().contains("state_file"),
        "message should name the import: {}",
        outcomes.not_savable.message()
    );

    let expected_notes = [
        "save requires approval",
        "import requires approval",
        "delete requires approval",
        "export requires approval",
    ];
    for (error, expected_note) in outcomes.model_declines.iter().zip(expected_notes) {
        assert_eq!(
            (error.code(), error.group(), error.retryable()),
            (ErrorCode::HUMAN_PAUSE_DECLINED, ErrorGroup::Refused, false),
            "{error:?}"
        );
        let pause = error
            .details::<HumanPauseDeclinedDetails>()
            .expect("human_pause_declined carries typed details");
        assert_eq!(pause.person.as_deref(), Some("alice"));
        assert_eq!(pause.note.as_deref(), Some(expected_note));
    }

    let rendered = format!(
        "{:?} {:?} {:?} {:?}",
        outcomes.listed, outcomes.exported, outcomes.not_savable, outcomes.model_declines
    );
    assert!(!rendered.contains(CANARY_SENTINEL));

    assert!(
        process.child().wait().unwrap().success(),
        "the Scripted engine played its script whole"
    );
}
