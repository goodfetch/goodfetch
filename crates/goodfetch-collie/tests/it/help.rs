//! `--help` through Collie's executable is the help its own command line
//! renders in process, generated commands and hand-written ones alike, in
//! English (ADRs 0069 and 0073): the help a person reads is the command
//! tree the binary runs.

use goodfetch_collie::executable::{OwnCommands, command};
use goodfetch_protocol::catalog::Product;
use goodfetch_test_support::{TestEnv, cli};
use rstest::rstest;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// The help Collie's command line renders for `path`, as its executable
/// builds it, with its version.
fn rendered(path: &[&str]) -> String {
    let arguments = std::iter::once("goodfetch-collie")
        .chain(path.iter().copied())
        .chain(std::iter::once("--help"));
    command(Product::Collie, OwnCommands::COLLIE)
        .version(env!("CARGO_PKG_VERSION"))
        .try_get_matches_from(arguments)
        .unwrap_err()
        .to_string()
}

/// Covers: story:11-219
#[rstest]
#[case::run_start(&["run", "start"])]
#[case::run_finish(&["run", "finish"])]
#[case::engine_info(&["engine", "info"])]
#[case::sample_echo(&["sample", "echo"])]
#[case::config_explain(&["config", "explain"])]
#[case::browser_clean(&["browser", "clean"])]
fn the_executable_prints_the_help_its_command_line_renders(#[case] path: &[&str]) {
    let env = TestEnv::new();

    let output = cli(&env, COLLIE).args(path).arg("--help").run().unwrap();

    assert_eq!(
        (output.exit, output.stdout.as_str()),
        (Some(0), rendered(path).as_str())
    );
}

/// Covers: story:11-218
#[test]
fn the_cli_omits_cookies_storage_page_lend_and_effect_commands() {
    let root = command(Product::Collie, OwnCommands::COLLIE);
    let top_names: Vec<&str> = root
        .get_subcommands()
        .map(clap::Command::get_name)
        .collect();
    assert!(!top_names.contains(&"cookies"), "{top_names:?}");
    assert!(!top_names.contains(&"storage"), "{top_names:?}");

    if let Some(page) = root.find_subcommand("page") {
        let page_subs: Vec<&str> = page
            .get_subcommands()
            .map(clap::Command::get_name)
            .collect();
        assert!(!page_subs.contains(&"lend"), "{page_subs:?}");
    }
    if let Some(effect) = root.find_subcommand("effect") {
        let effect_subs: Vec<&str> = effect
            .get_subcommands()
            .map(clap::Command::get_name)
            .collect();
        assert!(!effect_subs.contains(&"open"), "{effect_subs:?}");
        assert!(!effect_subs.contains(&"close"), "{effect_subs:?}");
    }

    let env = TestEnv::new();
    let output = cli(&env, COLLIE).args(["cookies"]).run().unwrap();
    assert_eq!(output.exit, Some(2), "{output}");
}
