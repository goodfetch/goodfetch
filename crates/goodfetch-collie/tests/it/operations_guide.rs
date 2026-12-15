//! The Operations guide (spec #583), `docs/operations.md`, which an operator
//! reads to find and bound the Daemon's logs and to turn off the age notice:
//! each log folder it names is the one the Goodfetch home lays out, each
//! setting it names is in Collie's generated settings reference, and each
//! settings file it shows reads as one.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use goodfetch_engine::home::Home;
use goodfetch_engine::settings::{SettingsFiles, operator_policy, user_configuration};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::log::{LOG_FILE_MAX_FILES, LOG_FILE_MAX_SIZE, LOG_OUTPUT};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::versions::VERSION_AGE_NOTICE;
use rstest::rstest;

const GUIDE: &str = include_str!("../../../../docs/operations.md");

/// The guide's spans of code, in order.
fn code_spans(guide: &str) -> impl Iterator<Item = &str> {
    guide.split('`').skip(1).step_by(2)
}

/// A folder's parts, whichever separator it is written with.
fn parts(folder: &str) -> Vec<String> {
    folder.split(['/', '\\']).map(str::to_owned).collect()
}

/// The log folder's parts below the Goodfetch home, as the engine lays it
/// out.
fn logs_below_home() -> Vec<String> {
    let root = Path::new("home");
    Home::new(root.to_owned())
        .logs()
        .strip_prefix(root)
        .expect("invariant: the log folder is in the home")
        .components()
        .map(|part| match part {
            Component::Normal(part) => part.to_string_lossy().into_owned(),
            other => panic!("the log folder's part {other:?} is no folder name"),
        })
        .collect()
}

/// Every documented log-folder code span in `guide`, matched structurally by
/// ending with the engine's `logs_below_home()` path components rather than
/// scraping section headings or Markdown table column headers.
fn documented_log_folders(guide: &str) -> Vec<&str> {
    let below_home = logs_below_home();
    code_spans(guide)
        .filter(|span| span.contains(['/', '\\']))
        .filter(|span| parts(span).ends_with(&below_home))
        .collect()
}

/// The guide documents the exact set of log-folder paths across every
/// supported OS and `GOODFETCH_HOME`, independent of Markdown table prose.
///
/// Covers: story:13-47
#[test]
fn the_operations_guide_names_the_log_folder_of_each_os_and_of_a_set_goodfetch_home() {
    let below_home = logs_below_home();
    let documented: BTreeSet<Vec<String>> = documented_log_folders(GUIDE)
        .into_iter()
        .map(parts)
        .collect();
    let expected: BTreeSet<Vec<String>> = [
        "~/.local/share/goodfetch",
        "$XDG_DATA_HOME/goodfetch",
        "~/Library/Application Support/goodfetch",
        "%APPDATA%/goodfetch",
        "$GOODFETCH_HOME",
    ]
    .into_iter()
    .map(|home| [parts(home), below_home.clone()].concat())
    .collect();

    assert_eq!(documented, expected);
}

/// Each OS's documented log folder sits in that OS's data folder, as `dirs`
/// documents it (`$XDG_DATA_HOME` or `~/.local/share`,
/// `~/Library/Application Support`, `{FOLDERID_RoamingAppData}`), on every
/// host; a set `GOODFETCH_HOME` is the home itself.
///
/// Covers: story:13-47
#[rstest]
#[case::linux(&["~/.local/share/goodfetch", "$XDG_DATA_HOME/goodfetch"])]
#[case::macos(&["~/Library/Application Support/goodfetch"])]
#[case::windows(&["%APPDATA%/goodfetch"])]
#[case::goodfetch_home(&["$GOODFETCH_HOME"])]
fn the_operations_guide_names_the_log_folder_of_the_goodfetch_home_in_each_places_data_folder(
    #[case] homes: &[&str],
) {
    let below_home = logs_below_home();
    let documented: BTreeSet<Vec<String>> = documented_log_folders(GUIDE)
        .into_iter()
        .map(parts)
        .collect();

    for home in homes {
        let expected = [parts(home), below_home.clone()].concat();
        assert!(
            documented.contains(&expected),
            "the guide is missing log folder {expected:?} (documented: {documented:?})"
        );
    }
}

/// `folder` as a path, its `~` and variables (`$NAME`, `%NAME%`) expanded
/// by `variables`; `None` when it names one `variables` leaves unset.
fn expand(folder: &str, variables: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    for part in folder.split(['/', '\\']) {
        let value = match part {
            "~" => dirs::home_dir()?.display().to_string(),
            variable if variable.starts_with('$') => variables(&variable[1..])?,
            variable
                if variable.len() > 1 && variable.starts_with('%') && variable.ends_with('%') =>
            {
                variables(variable.trim_matches('%'))?
            }
            plain => plain.to_owned(),
        };
        path.push(value);
    }
    Some(path)
}

/// Whether a documented log folder path belongs to `os`.
fn matches_os(os: &str, folder: &str) -> bool {
    match os {
        "linux" => folder.starts_with("~/.local/share/") || folder.starts_with("$XDG_DATA_HOME/"),
        "macos" => folder.starts_with("~/Library/Application Support/"),
        "windows" => folder.starts_with("%APPDATA%"),
        other => panic!("the guide names no log folder for {other}"),
    }
}

/// On this host, the guide documents the very folder the Goodfetch home in
/// the OS's data folder logs to: a folder naming a variable that is set is
/// the one the OS uses then.
///
/// Covers: story:13-47
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the guide's folder for this OS depends on the variables the OS's data folder reads"
)]
fn the_operations_guide_names_this_hosts_log_folder_as_its_data_folder_resolves() {
    let folders: Vec<&str> = documented_log_folders(GUIDE)
        .into_iter()
        .filter(|folder| matches_os(std::env::consts::OS, folder))
        .collect();
    assert!(
        !folders.is_empty(),
        "the guide names a log folder for {}",
        std::env::consts::OS
    );
    let environment = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());

    let named = folders
        .iter()
        .filter(|folder| folder.contains(['$', '%']))
        .find_map(|folder| expand(folder, &environment));
    let plain = folders
        .iter()
        .filter(|folder| !folder.contains(['$', '%']))
        .find_map(|folder| expand(folder, &environment));

    let home = Home::new(
        dirs::data_dir()
            .expect("the OS has a data folder")
            .join("goodfetch"),
    );
    assert_eq!(named.or(plain), Some(home.logs()));
}

/// Every `log.*` and `version.*` setting the guide names is one of Collie's
/// settings, spelled as the generated reference spells it, and the guide
/// names the age notice's setting and the settings that bound the log
/// files.
///
/// Covers: story:13-47
#[test]
fn the_operations_guide_names_the_log_and_age_notice_settings_of_the_generated_reference() {
    let catalog: serde_json::Value = serde_json::from_str(include_str!(
        "../../../goodfetch-protocol/generated/collie.json"
    ))
    .unwrap();
    let reference: Vec<&str> = catalog["settings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|setting| setting["name"].as_str().unwrap())
        .collect();

    let named: Vec<&str> = code_spans(GUIDE)
        .filter(|span| span.starts_with("log.") || span.starts_with("version."))
        .collect();

    let unknown: Vec<&&str> = named
        .iter()
        .filter(|setting| !reference.contains(setting))
        .collect();
    assert_eq!(unknown, Vec::<&&str>::new(), "not in Collie's reference");
    let missing: Vec<&str> = [
        VERSION_AGE_NOTICE.name,
        LOG_OUTPUT.name,
        LOG_FILE_MAX_SIZE.name,
        LOG_FILE_MAX_FILES.name,
    ]
    .into_iter()
    .filter(|setting| !named.contains(setting))
    .collect();
    assert_eq!(missing, Vec::<&str>::new(), "not named by the guide");
}

/// The guide's fenced `toml` blocks, each the whole text of a file.
fn toml_blocks(guide: &str) -> Vec<&str> {
    guide
        .split("```toml\n")
        .skip(1)
        .map(|block| {
            block
                .split_once("```")
                .expect("a `toml` block ends with its fence")
                .0
        })
        .collect()
}

/// Each settings file the guide shows, written as it shows it as a new user
/// configuration or Operator policy, reads as one in Collie's engine, so the
/// Daemon that loads it starts.
///
/// Covers: story:13-47
#[test]
fn each_settings_file_the_operations_guide_shows_reads_as_user_configuration_and_operator_policy() {
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    let blocks = toml_blocks(GUIDE);
    assert_ne!(
        blocks,
        Vec::<&str>::new(),
        "the guide shows a settings file"
    );

    let refused: Vec<String> = blocks
        .iter()
        .flat_map(|block| {
            [
                user_configuration(
                    SettingsLayer::UserConfiguration,
                    block,
                    Product::Collie,
                    &version,
                )
                .err()
                .map(|error| error.to_string()),
                operator_policy(block, Product::Collie, &version)
                    .err()
                    .map(|error| error.to_string()),
            ]
        })
        .flatten()
        .collect();

    assert_eq!(refused, Vec::<String>::new());
}

/// The guide names where the user configuration and the Operator policy
/// are, by the paths the engine reads them from: in the Goodfetch home of
/// its log folder table, below the major's folder, such as major 1's on
/// Linux.
///
/// Covers: story:13-47
#[test]
fn the_operations_guide_names_the_settings_files_where_the_engine_reads_them() {
    let home = Home::new(PathBuf::from("~/.local/share/goodfetch"));
    let files = SettingsFiles::of(&home, &ProductVersion::parse("1.0.0").unwrap());
    let spans: Vec<Vec<String>> = code_spans(GUIDE).map(parts).collect();

    let named: Vec<bool> = [files.user_configuration(), files.operator_policy()]
        .iter()
        .map(|path| {
            let path: Vec<String> = path
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect();
            spans.contains(&path)
        })
        .collect();

    assert_eq!(named, [true, true]);
}
