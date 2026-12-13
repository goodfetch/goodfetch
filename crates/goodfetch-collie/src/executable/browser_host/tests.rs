#![expect(
    clippy::disallowed_methods,
    reason = "unit tests run synchronously on their own thread and use seeded Entropy (ADR 0059)"
)]

use std::collections::BTreeMap;
use std::process::ExitCode;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::settings::SettingsFiles;
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::home::OPERATOR_POLICY_FILE;

use super::super::daemon::Machine;
use super::super::output::{ColourChoice, ColourFlag};
use super::{Arguments, run};

fn test_machine<'a>(
    home: &'a Home,
    identity: &'a Identity,
    environment: &'a BTreeMap<std::ffi::OsString, std::ffi::OsString>,
    settings: &'a Result<
        goodfetch_engine::settings::Resolved,
        goodfetch_engine::settings::SettingsError,
    >,
) -> Machine<'a> {
    Machine {
        identity,
        home,
        environment,
        executable: None,
        clock: Clock::system(),
        settings,
    }
}

fn test_dependencies(
    home: &Home,
    environment: &BTreeMap<std::ffi::OsString, std::ffi::OsString>,
) -> Dependencies {
    Dependencies {
        environment: environment.clone(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: home.clone(),
        clock: Clock::system(),
        entropy: goodfetch_engine::entropy::Entropy::seeded(4028),
        blocking: goodfetch_engine::tasks::BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: goodfetch_engine::run_state::RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

fn listen_arguments(token_path: std::path::PathBuf) -> Arguments {
    Arguments {
        listen: Some("127.0.0.1:0".to_owned()),
        connect: None,
        token_file: token_path,
        allow_raw_cdp: false,
        _colour: ColourFlag {
            color: ColourChoice::Never,
        },
    }
}

#[test]
fn browser_host_run_fails_closed_when_operator_policy_cannot_be_copied() {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().to_owned());
    let token_path = folder.path().join("host.token");
    std::fs::write(&token_path, "browser-host-unit-token-not-a-secret").unwrap();

    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let environment = BTreeMap::new();
    // Resolve valid machine settings first, then place an uncopyable directory
    // at `operator-policy.toml` so `run` reaches ephemeral-home policy copying
    // and fails closed instead of listening without the Operator policy.
    let settings =
        SettingsFiles::of(&home, &identity.product_version).machine_settings(Product::Collie);
    assert!(settings.is_ok(), "expected valid baseline machine settings");
    let major = home.per_major(&identity.product_version);
    std::fs::create_dir_all(major.join(OPERATOR_POLICY_FILE)).unwrap();

    let machine = test_machine(&home, &identity, &environment, &settings);
    let engine = Engine::new(
        identity.clone(),
        &crate::composition::browser_host_composition(true, false),
    )
    .unwrap();

    let exit = run(
        &listen_arguments(token_path),
        &engine,
        test_dependencies(&home, &environment),
        &machine,
    );
    assert_ne!(
        exit,
        ExitCode::SUCCESS,
        "browser-host --listen must fail closed when operator-policy.toml cannot be copied"
    );
}

#[test]
fn browser_host_run_fails_closed_on_older_major_operator_policy() {
    let folder = tempfile::tempdir().unwrap();
    let home = Home::new(folder.path().to_owned());
    let older_major = home.root().join("1");
    std::fs::create_dir_all(&older_major).unwrap();
    std::fs::write(
        older_major.join(OPERATOR_POLICY_FILE),
        "version = \"0.1\"\n\n[lock.security]\nbrowser_sandbox = true\n",
    )
    .unwrap();
    let token_path = folder.path().join("host.token");
    std::fs::write(&token_path, "browser-host-unit-token-not-a-secret").unwrap();

    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("2.0.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let environment = BTreeMap::new();
    let settings =
        SettingsFiles::of(&home, &identity.product_version).machine_settings(Product::Collie);
    assert!(
        settings.is_err(),
        "expected OlderMajorPolicy refusal from machine settings"
    );
    let machine = test_machine(&home, &identity, &environment, &settings);
    let engine = Engine::new(
        identity.clone(),
        &crate::composition::browser_host_composition(true, false),
    )
    .unwrap();

    let exit = run(
        &listen_arguments(token_path),
        &engine,
        test_dependencies(&home, &environment),
        &machine,
    );
    assert_ne!(
        exit,
        ExitCode::SUCCESS,
        "browser-host --listen must refuse to start when an older major holds operator-policy.toml"
    );
}
