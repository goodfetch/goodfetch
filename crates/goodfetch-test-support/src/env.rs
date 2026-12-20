//! `TestEnv`, each test's one entry point (ADRs 0059 and 0062): its own
//! folder, Goodfetch home and cleared environment map, its printed seed, the
//! fixed start time, unique names, the commands and processes it starts, the
//! crash-dump folder of the browsers they launch, and the engine's JSON log
//! in its home, which it copies into the test's exercise record (ADR 0072).
#![expect(
    clippy::disallowed_methods,
    reason = "test support creates folders and starts processes outside any async worker (ADR 0062)"
)]

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use crate::crash_dumps::{self, CRASH_DUMP_VARIABLE, CrashDumps};
use crate::exercise::{self, ExerciseRecord};
use crate::facts::{DISPATCH_TARGET, OUTCOME_TARGET};
use crate::locales::{LocaleTableError, table_lang, table_zone};
use crate::process::{Process, ProcessTracker, ProcessesAlive};
use crate::runtime_file::{
    DaemonEndpoint, RUNTIME_FILE, RuntimeFile, SOCKET_FOLDER_PREFIX, major_folder,
};
#[cfg(target_os = "linux")]
use crate::variables::LAZYFS_FOLDER_VARIABLE;
use crate::variables::{
    COVERAGE_VARIABLE, SeedError, Suite, SuiteError, Variables, WINDOWS_VARIABLES, current_test,
};

/// Every test's start time, 2026-01-05T09:00:00Z: a Monday outside any DST
/// change in the shared time zones. A test that needs another passes its own.
pub const START_TIME: &str = "2026-01-05T09:00:00Z";

/// [`START_TIME`] in seconds since the Unix epoch.
const START_SECONDS: u64 = 1_767_603_600;

/// Which logs every engine the test starts writes: `rpc`'s dispatch records
/// and the engine's outcome records, which ADR 0072's exercise audit reads,
/// beside the default level.
fn log_level() -> String {
    format!("info,{DISPATCH_TARGET}=trace,{OUTCOME_TARGET}=trace")
}

/// How long a folder name keeps the test's name.
const NAME_LENGTH: usize = 64;

/// Where a LazyFS test's folder is made unless [`LAZYFS_FOLDER_VARIABLE`]
/// names another folder. A FUSE mount is refused outside the folders the
/// operating system lets a user mount in: Ubuntu's AppArmor profile of
/// `fusermount3` allows only `$HOME`, `/mnt`, `/run/user/<uid>`, `/media` and
/// `/tmp`, so a `TMPDIR` elsewhere, such as the local gate's `/g`, cannot
/// hold the mount. `/tmp` is in that list and on every Linux, and short
/// enough that `<home>/0.0/daemon.sock` stays within the engine's 103-byte
/// limit for a Unix socket's path (the OS's is 108).
#[cfg(target_os = "linux")]
const LAZYFS_PARENT: &str = "/tmp";

/// The settings every test's user configuration starts with: every machine
/// Daemon binds an ephemeral loopback port (`daemon.address = "127.0.0.1:0"`)
/// for Live view channels so parallel tests never collide on the default
/// port 7600 (#4496); every engine process writes its JSON log into the
/// home's log folder (ADR 0122), at the test's level (`log.level`,
/// [`TestEnv::log_level`]), keeping every process's files
/// (`log.file.max_files`): a process other than the Daemon keeps only its
/// executable's newest sets at its start, and the test's exercise record
/// reads every engine's log when the test ends, so a test that starts more
/// processes than the default 5 would lose the first ones' records. The
/// Resource governor judges the engine's own memory alone
/// (`governor.host_memory`): the host's pressure comes from whatever else
/// runs beside the test, and once critical it sheds the Run's browsers, so
/// a test's browsers would come and go with the host's load (#2115,
/// #2116). The governor's host rules are tested on a `/proc` the test
/// writes. The keys are in the order the engine's settings writer keeps,
/// each group of dotted keys sharing a first segment together where its
/// first key is, with `log.level` after them: a setting
/// `config set` writes leaves every other byte of the file as it was.
pub const TEST_SETTINGS: &str = "daemon.address = \"127.0.0.1:0\"\ngovernor.host_memory = false\nlog.output = \"file\"\nlog.file.max_files = 10000\n";

/// The user configuration's file in the per-major folder.
const USER_CONFIGURATION: &str = "configuration.toml";

/// One test's isolated setup. Its folder is removed when it drops, unless
/// the test failed: then it is kept and listed on stderr. Dropping it also
/// fails the test if a process it started is still alive, or if its
/// crash-dump folder holds a file. Its user configuration turns on the
/// JSON log of every engine the test starts, whose lines it copies into
/// the test's exercise record when it drops, under `just test`.
pub struct TestEnv {
    folder: tempfile::TempDir,
    home: PathBuf,
    /// The lines its user configuration starts with, `log.level` aside.
    defaults: String,
    /// The `log.level` of its user configuration.
    log_level: std::cell::RefCell<String>,
    crash_dumps: PathBuf,
    env: BTreeMap<String, String>,
    seed: u64,
    suite: Suite,
    names: Cell<u64>,
    processes: ProcessTracker,
    /// Whether its teardown also stops each process running from its home
    /// and fails the test for it: [`TestEnv::fail_on_processes_from_home`].
    checks_home: Cell<bool>,
    /// Whether a failed test removes its folder on teardown instead of keeping
    /// it (`GOODFETCH_TEST_DROP_KEPT_FOLDER`, set by `ci/mutants.sh`).
    drop_kept_folder: bool,
    /// Whether `T3` Swarm Testing is active (`GOODFETCH_SWARM_T3=1`).
    swarm_t3: bool,
    record: Option<ExerciseRecord>,
}

impl TestEnv {
    /// The running test's setup, from its thread's name and the process's
    /// variables.
    ///
    /// # Panics
    ///
    /// If its folder cannot be made or a variable cannot be read.
    pub fn new() -> Self {
        let env = Self::create(&current_test(), &Variables::from_process())
            .unwrap_or_else(|error| panic!("the test's TestEnv cannot start: {error}"));
        crate::trace::install_exercise_subscriber();
        env
    }

    /// The running test's setup as [`TestEnv::new`] makes it, its folder on
    /// a memory file system where the OS keeps one at a known place
    /// (`/dev/shm` on Linux), else in the temporary folder as `new`'s: for
    /// an in-process test of a store, whose synced writes and new files
    /// then wait for no disk, however busy other writers keep it
    /// (fix-queue 123), and for the Daemon soak, whose HTTP crawls start no
    /// browser and whose Runs' stores a busy disk slowed past its cap
    /// (fix-queue 128). Any other test that starts a browser or an engine
    /// keeps [`TestEnv::new`]: its copies would sit in memory. A failed
    /// test's folder is kept on disk, in the temporary folder, and removed
    /// from memory; the folder of a test killed before its teardown is
    /// moved there by the next in-memory setup.
    ///
    /// # Panics
    ///
    /// As [`TestEnv::new`].
    pub fn in_memory() -> Self {
        let env = Self::create_in(
            &current_test(),
            &Variables::from_process(),
            memory_folder().as_deref(),
        )
        .unwrap_or_else(|error| panic!("the test's TestEnv cannot start: {error}"));
        crate::trace::install_exercise_subscriber();
        env
    }

    /// The setup of the test with this full name, from these variables.
    /// Prints `goodfetch-test-seed=<n>` to stderr once the seed is known,
    /// before anything else, so a test killed on a timeout still shows it.
    pub fn create(test: &str, variables: &Variables) -> Result<Self, TestEnvError> {
        Self::create_in(test, variables, None)
    }

    /// The running test's setup for a LazyFS mount of its folders
    /// ([`crate::LazyFs`]): its folder made in [`LAZYFS_FOLDER_VARIABLE`]'s
    /// folder, or in `/tmp`, whatever `TMPDIR` names.
    ///
    /// # Panics
    ///
    /// If its folder cannot be made or a variable cannot be read.
    #[cfg(target_os = "linux")]
    pub fn for_lazyfs() -> Self {
        let env = Self::create_for_lazyfs(&current_test(), &Variables::from_process())
            .unwrap_or_else(|error| panic!("the test's TestEnv cannot start: {error}"));
        crate::trace::install_exercise_subscriber();
        env
    }

    /// [`TestEnv::for_lazyfs`] of the test with this full name, from these
    /// variables.
    #[cfg(target_os = "linux")]
    pub fn create_for_lazyfs(test: &str, variables: &Variables) -> Result<Self, TestEnvError> {
        let parent = variables
            .get(LAZYFS_FOLDER_VARIABLE)
            .unwrap_or(LAZYFS_PARENT);
        Self::create_in(test, variables, Some(Path::new(parent)))
    }

    /// [`TestEnv::create`], its folder made in `parent`, or in the
    /// operating system's temporary folder (`TMPDIR`) when it is `None`.
    fn create_in(
        test: &str,
        variables: &Variables,
        parent: Option<&Path>,
    ) -> Result<Self, TestEnvError> {
        let seed = variables.seed(test)?;
        #[expect(
            clippy::print_stderr,
            reason = "the seed is printed when the test starts (ADR 0060)"
        )]
        {
            eprintln!("goodfetch-test-seed={seed}");
        }
        let suite = variables.suite()?;
        // An in-memory folder's name carries its process, so a later setup
        // can tell the folder of a test killed before its teardown.
        let memory = memory_folder().filter(|memory| parent == Some(memory.as_path()));
        let prefix = match memory {
            Some(memory) => {
                move_folders_of_killed_tests(&memory);
                format!("{} é{OWNER_MARK}{}-", folder_name(test), std::process::id())
            }
            None => format!("{} é ", folder_name(test)),
        };
        let mut builder = tempfile::Builder::new();
        builder.prefix(&prefix);
        let folder = match parent {
            Some(parent) => builder.tempdir_in(parent)?,
            None => builder.tempdir()?,
        };
        let root = folder.path();
        let home = root.join("home");
        let browsers = home.join("browsers");
        let crash_dumps = home.join(crash_dumps::FOLDER);
        let user = root.join("user");
        let folders = [
            ("GOODFETCH_BROWSERS_PATH", browsers),
            ("GOODFETCH_HOME", home.clone()),
            (CRASH_DUMP_VARIABLE, crash_dumps.clone()),
            ("HOME", user.clone()),
            ("USERPROFILE", user.clone()),
            ("XDG_CONFIG_HOME", user.join(".config")),
            ("XDG_DATA_HOME", user.join(".local").join("share")),
            ("XDG_CACHE_HOME", user.join(".cache")),
            ("XDG_STATE_HOME", user.join(".local").join("state")),
            ("XDG_RUNTIME_DIR", root.join("runtime")),
        ];
        let mut env = BTreeMap::new();
        for (name, path) in folders {
            std::fs::create_dir_all(&path)?;
            let value = path
                .to_str()
                .ok_or_else(|| TestEnvError::NotUnicode(path.clone()))?;
            env.insert(name.to_owned(), value.to_owned());
        }
        #[cfg(unix)]
        restrict_to_owner(&root.join("runtime"))?;
        let defaults = defaults(variables);
        write_user_configuration(&home, &defaults, "", &log_level())?;
        env.insert("TZ".to_owned(), "UTC".to_owned());
        env.insert("LANG".to_owned(), "C.UTF-8".to_owned());
        let record = ExerciseRecord::of(variables);
        if let Some(record) = &record {
            record.open()?;
        }
        if let Some(profile) = variables.get(COVERAGE_VARIABLE) {
            env.insert(COVERAGE_VARIABLE.to_owned(), profile.to_owned());
        }
        if cfg!(windows) {
            for name in WINDOWS_VARIABLES {
                if let Some(value) = variables.get(name) {
                    env.insert(name.to_owned(), value.to_owned());
                }
            }
        }
        Ok(Self {
            folder,
            home,
            defaults,
            log_level: std::cell::RefCell::new(log_level()),
            crash_dumps,
            env,
            seed,
            suite,
            names: Cell::new(0),
            processes: ProcessTracker::default(),
            checks_home: Cell::new(false),
            drop_kept_folder: variables.drop_kept_folder(),
            swarm_t3: variables.swarm_t3(),
            record,
        })
    }

    /// The same setup with `LANG` for this locale of the shared table
    /// (ADR 0073), given by its BCP 47 tag (`tr-TR` becomes `tr_TR.UTF-8`).
    ///
    /// # Errors
    ///
    /// [`LocaleTableError::LocaleUnknown`] for a tag outside the table.
    pub fn with_locale(mut self, tag: &str) -> Result<Self, LocaleTableError> {
        self.env.insert("LANG".to_owned(), table_lang(tag)?);
        Ok(self)
    }

    /// The same setup with `TZ` for this time zone of the shared table.
    ///
    /// # Errors
    ///
    /// [`LocaleTableError::TimeZoneUnknown`] for a zone outside the table.
    pub fn with_time_zone(mut self, zone: &str) -> Result<Self, LocaleTableError> {
        self.env
            .insert("TZ".to_owned(), table_zone(zone)?.to_owned());
        Ok(self)
    }

    /// The same setup with one more variable in the map every child gets,
    /// such as `TERM` for a run on a pseudo-terminal.
    #[must_use]
    pub fn with_variable(mut self, name: &str, value: &str) -> Self {
        self.env.insert(name.to_owned(), value.to_owned());
        self
    }

    /// The test's own folder.
    pub fn folder(&self) -> &Path {
        self.folder.path()
    }

    /// `<folder>/home`, the `GOODFETCH_HOME` of everything the test starts.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Whether `T3` Swarm Testing is enabled (`GOODFETCH_SWARM_T3=1`).
    #[must_use]
    pub fn swarm_t3(&self) -> bool {
        self.swarm_t3
    }

    /// Makes its teardown also stop each process running from its home,
    /// whose executable or working folder lies inside it, and fail the test
    /// naming it, as it does a child it recorded. A test asks for it when
    /// something it runs starts a process test support does not record, as
    /// a CLI command starts the home's Daemon in a process group of its own
    /// (issue 1797). The check reads `/proc`, so it runs on Linux only.
    pub fn fail_on_processes_from_home(&self) {
        self.checks_home.set(true);
    }

    /// Writes the home's user configuration with `settings`, lines of TOML
    /// under `[settings]`, after [`TEST_SETTINGS`] (with
    /// `browser.headless_shell = true` where the tests run with no GUI
    /// session) and the test's `log.level`, which every test's home starts
    /// with, each unless `settings` sets its key itself.
    ///
    /// # Panics
    ///
    /// If the file cannot be written.
    pub fn user_configuration(&self, settings: &str) {
        write_user_configuration(
            &self.home,
            &self.defaults,
            settings,
            &self.log_level.borrow(),
        )
        .unwrap_or_else(|error| panic!("the test's user configuration cannot be written: {error}"));
    }

    /// Merges `settings`, lines of TOML under `[settings]`, into the home's
    /// existing user configuration, replacing any key `settings` names and
    /// keeping every other line as it was.
    ///
    /// # Panics
    ///
    /// If the file cannot be read or written.
    pub fn append_user_configuration(&self, settings: &str) {
        merge_user_configuration(&self.home, settings).unwrap_or_else(|error| {
            panic!("the test's user configuration cannot be written: {error}")
        });
    }

    /// Sets the `log.level` of every engine the test starts from now on,
    /// a `tracing` filter directive, such as `trace` for a test whose
    /// stdout must hold no log line at any level, or `info` for a
    /// pseudo-terminal's transcript two runs compare (the trace lines carry
    /// their instant): in the user configuration as it is, whoever wrote
    /// it, every other line kept (ADR 0122).
    ///
    /// # Panics
    ///
    /// If the file cannot be read or written.
    pub fn log_level(&self, filter: &str) {
        filter.clone_into(&mut self.log_level.borrow_mut());
        set_log_level(&self.home, filter).unwrap_or_else(|error| {
            panic!("the test's user configuration cannot be written: {error}")
        });
    }

    /// The lines its teardown copies into the test's exercise record, as
    /// they stand: its command record's, its answer record's, then those of
    /// the engines' logs in its home (ADR 0072), under any runner.
    ///
    /// # Panics
    ///
    /// If a record or a log file cannot be read, or holds a line that is no
    /// JSON.
    pub fn exercise_lines(&self) -> Vec<serde_json::Value> {
        exercise::taken_lines(self.folder(), &self.home)
            .unwrap_or_else(|error| panic!("the test's exercise lines cannot be read: {error}"))
            .iter()
            .map(|line| {
                serde_json::from_str(line)
                    .unwrap_or_else(|error| panic!("an exercise line is no JSON ({error}): {line}"))
            })
            .collect()
    }

    /// `<home>/crash-dumps`, which the map names in
    /// [`CRASH_DUMP_VARIABLE`] for every browser the test launches; a file
    /// in it at teardown fails the test.
    pub fn crash_dump_folder(&self) -> &Path {
        &self.crash_dumps
    }

    /// The cleared environment of every child the test starts.
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    /// [`TestEnv::env`] as a map of OS strings, the form an SDK's connect
    /// options take an environment in.
    #[must_use]
    pub fn env_os(&self) -> BTreeMap<OsString, OsString> {
        self.env
            .iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect()
    }

    /// The test's seed (ADR 0060).
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// The running suite.
    pub fn suite(&self) -> Suite {
        self.suite
    }

    /// [`START_TIME`], the same for every test.
    pub fn start_time(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(START_SECONDS)
    }

    /// `<prefix>-<seed>-<counter>`, for keychain services and service-manager
    /// units shared by the whole user.
    pub fn unique_name(&self, prefix: &str) -> String {
        let counter = self.names.get() + 1;
        self.names.set(counter);
        format!("{prefix}-{}-{counter}", self.seed)
    }

    /// A command with the environment cleared and the map applied, run in
    /// the test's folder, for [`TestEnv::spawn`].
    pub fn process_command(&self, program: impl AsRef<OsStr>) -> std::process::Command {
        let mut command = std::process::Command::new(program);
        command
            .env_clear()
            .envs(&self.env)
            .current_dir(self.folder());
        command
    }

    /// A command with the environment cleared, keeping `GOODFETCH_HOME` and
    /// stripping every other `GOODFETCH_*` variable, run in the test's folder.
    pub(crate) fn clean_command(&self, program: impl AsRef<OsStr>) -> std::process::Command {
        let mut command = std::process::Command::new(program);
        command.env_clear();
        for (key, value) in &self.env {
            if !key.starts_with("GOODFETCH_") || key == "GOODFETCH_HOME" {
                command.env(key, value);
            }
        }
        command.env("GOODFETCH_HOME", self.home());
        command.current_dir(self.folder());
        command
    }

    /// The cleared environment as `NAME=VALUE` assignments, for helpers that
    /// pass the environment through `execve` or CLI flags.
    #[cfg(target_os = "linux")]
    pub(crate) fn env_assignments(&self) -> impl Iterator<Item = String> + '_ {
        self.env
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
    }

    /// Starts `command` with the standard streams it sets, and records it,
    /// for a process whose output goes to a file, such as LazyFS's and
    /// Toxiproxy's.
    pub(crate) fn spawn_with_streams(
        &self,
        command: &mut std::process::Command,
    ) -> io::Result<Process> {
        let program = Path::new(command.get_program())
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let child = command.spawn()?;
        Ok(self.processes.record(program, child))
    }

    /// Starts a command with its standard input and output piped and records
    /// its process, which must have exited when the test's teardown runs.
    /// On Windows it starts in a process group of its own, so that
    /// [`Process::interrupt`]'s `CTRL_BREAK_EVENT` reaches it alone and not
    /// the test.
    pub fn spawn(&self, command: &mut std::process::Command) -> io::Result<Process> {
        let program = Path::new(command.get_program())
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
        }
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        Ok(self.processes.record(program, child))
    }
}

impl TestEnv {
    /// Keeps the test's folder after the value drops, as a failed test's
    /// is, and lists it in the test's output: `goodfetch-test-env` does so
    /// when the TypeScript or Python test it serves failed.
    pub fn keep(&mut self) {
        self.folder.disable_cleanup(true);
        #[expect(
            clippy::print_stderr,
            reason = "a failed test lists its kept folder in its output (ADR 0062)"
        )]
        {
            eprintln!("goodfetch-test-folder-kept={}", self.folder().display());
        }
    }
}

impl TestEnv {
    /// Keeps the failed test's folder and returns where: a folder on the
    /// memory file system is copied to the temporary folder on disk, under
    /// its own name, and removed from memory when the value drops, since a
    /// kept folder holds RAM there until someone deletes it; if the copy
    /// fails, the folder stays in memory.
    fn kept_folder(&mut self) -> PathBuf {
        let folder = self.folder.path();
        let in_memory = memory_folder().is_some_and(|memory| folder.starts_with(memory));
        if in_memory && let Ok(on_disk) = copy_to_disk(folder) {
            // The value's drop removes the folder from memory.
            return on_disk;
        }
        self.folder.disable_cleanup(true);
        self.folder().to_owned()
    }
}

/// What an in-memory folder's name holds before its process's ID.
const OWNER_MARK: &str = " pid";

/// Moves to disk each in-memory test folder in `memory` whose process is
/// gone: a test killed on its timeout runs no teardown, and its folder
/// would hold RAM until someone deleted it. Each is listed on stderr as
/// `goodfetch-test-folder-moved=<path>`. Best effort: a folder another
/// setup is moving, or one that cannot be copied, stays.
fn move_folders_of_killed_tests(memory: &Path) {
    let Ok(entries) = std::fs::read_dir(memory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(owner) = owner_of(&name.to_string_lossy()) else {
            continue;
        };
        if Path::new("/proc").join(owner.to_string()).exists() {
            continue;
        }
        let left = entry.path();
        if let Ok(on_disk) = copy_to_disk(&left) {
            let _ = std::fs::remove_dir_all(&left);
            #[expect(
                clippy::print_stderr,
                reason = "a killed test's folder is listed where it was moved to, as a kept folder is (ADR 0062)"
            )]
            {
                eprintln!("goodfetch-test-folder-moved={}", on_disk.display());
            }
        }
    }
}

/// The process ID an in-memory test folder's name holds, if it is one.
fn owner_of(name: &str) -> Option<u32> {
    let (_, rest) = name.rsplit_once(" é")?;
    let (owner, _) = rest.strip_prefix(OWNER_MARK)?.split_once('-')?;
    owner.parse().ok()
}

/// Copies `folder` to the temporary folder on disk under its own name and
/// returns the copy. Fails when that name is taken, as by another setup
/// moving the same folder, and removes a partial copy of its own.
fn copy_to_disk(folder: &Path) -> io::Result<PathBuf> {
    let name = folder
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let on_disk = std::env::temp_dir().join(name);
    std::fs::create_dir(&on_disk)?;
    if let Err(error) = copy_contents(folder, &on_disk) {
        let _ = std::fs::remove_dir_all(&on_disk);
        return Err(error);
    }
    Ok(on_disk)
}

/// Copies what the folder `from` holds into the folder `to`: its folders,
/// files and, on Unix, symbolic links; a socket or other special file is
/// left out.
fn copy_contents(from: &Path, to: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            std::fs::create_dir(&target)?;
            copy_contents(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)?;
        } else if kind.is_symlink() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(std::fs::read_link(entry.path())?, &target)?;
        }
    }
    Ok(())
}

impl Default for TestEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        // Children first, so a browser that crashes while it is stopped has
        // finished writing its dump.
        let mut alive = self.processes.stop_alive();
        if self.checks_home.get() {
            alive.extend(crate::process::stop_running_from(&self.home));
        }
        remove_socket_folders_outside(&self.home);
        let panicking = std::thread::panicking();
        let recorded = self.record.as_ref().map_or(Ok(()), |record| {
            record.append_logs(self.folder.path(), &self.home)
        });
        if let Err(error) = recorded
            && !panicking
        {
            if !self.drop_kept_folder {
                self.folder.disable_cleanup(true);
            }
            panic!(
                "the test's exercise record cannot take the logs of {}: {error}",
                self.home.display()
            );
        }
        let dumps = match crash_dumps::find(&self.crash_dumps) {
            Ok(dumps) => dumps,
            Err(_) if panicking => Vec::new(),
            Err(error) => {
                if !self.drop_kept_folder {
                    self.folder.disable_cleanup(true);
                }
                panic!(
                    "the test's crash-dump folder {} cannot be listed: {error}",
                    self.crash_dumps.display()
                );
            }
        };
        if !panicking && alive.is_empty() && dumps.is_empty() {
            return;
        }
        let kept = (!self.drop_kept_folder).then(|| self.kept_folder());
        let alive = ProcessesAlive { programs: alive };
        let dumps = CrashDumps { dumps };
        #[expect(
            clippy::print_stderr,
            reason = "a failed test lists its kept folder and any teardown failures that occur while already unwinding (ADRs 0062 and 0069)"
        )]
        {
            if let Some(kept) = kept {
                eprintln!("goodfetch-test-folder-kept={}", kept.display());
            }
            if panicking {
                if !alive.programs.is_empty() {
                    eprintln!("{alive}");
                }
                if !dumps.dumps.is_empty() {
                    eprintln!("{dumps}");
                }
                return;
            }
        }
        match (alive.programs.is_empty(), dumps.dumps.is_empty()) {
            (true, false) => panic!("{dumps}"),
            (false, true) => panic!("{alive}"),
            (false, false) => panic!("{alive}\n{dumps}"),
            (true, true) => {}
        }
    }
}

/// Removes each socket folder a Daemon of `home` made under `/tmp`, its
/// socket's path in the home being too long for the OS, and left behind
/// when it was killed: a folder named `SOCKET_FOLDER_PREFIX…` that holds the
/// socket a runtime file of the home names.
fn remove_socket_folders_outside(home: &Path) {
    let Ok(majors) = std::fs::read_dir(home) else {
        return;
    };
    for major in majors.flatten() {
        let Ok(found) = RuntimeFile::read(&major.path().join(RUNTIME_FILE)) else {
            continue;
        };
        if let DaemonEndpoint::Unix(socket) = found.endpoint
            && !socket.starts_with(home)
            && let Some(folder) = socket.parent()
            && folder
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(SOCKET_FOLDER_PREFIX))
        {
            // Best effort: a folder another test removed is fine.
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

/// An `assert_cmd` command with the environment cleared and the test's map
/// applied, run in the test's folder.
pub fn command(env: &TestEnv, program: impl AsRef<OsStr>) -> assert_cmd::Command {
    assert_cmd::Command::from_std(env.process_command(program))
}

/// The memory file system an in-memory setup's folder lies in, where the
/// OS keeps one at a known place: `/dev/shm` on Linux.
fn memory_folder() -> Option<PathBuf> {
    let shm = Path::new("/dev/shm");
    (cfg!(target_os = "linux") && shm.is_dir()).then(|| shm.to_path_buf())
}

/// The test's name as a folder name every OS accepts.
fn folder_name(test: &str) -> String {
    test.replace("::", "-")
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || "-_.".contains(character) {
                character
            } else {
                '-'
            }
        })
        .take(NAME_LENGTH)
        .collect()
}

/// Sets `log.level` to `filter` in `home`'s user configuration: its line
/// replaced, or one added after the last `log.` key under `[settings]`
/// (where the engine's settings writer keeps it, [`TEST_SETTINGS`]), or
/// first under `[settings]` without one, every other line kept.
fn set_log_level(home: &Path, filter: &str) -> io::Result<()> {
    let file = home
        .join(major_folder(env!("CARGO_PKG_VERSION")))
        .join(USER_CONFIGURATION);
    let level = format!("log.level = \"{filter}\"");
    let mut lines: Vec<String> = std::fs::read_to_string(&file)?
        .lines()
        .filter(|line| !line.trim_start().starts_with("log.level"))
        .map(str::to_owned)
        .collect();
    match lines.iter().position(|line| line.trim() == "[settings]") {
        Some(table) => {
            let entries = lines[table + 1..]
                .iter()
                .take_while(|line| !line.trim_start().starts_with('['));
            let after = entries
                .enumerate()
                .filter(|(_, line)| line.trim_start().starts_with("log."))
                .last()
                .map_or(table + 1, |(index, _)| table + index + 2);
            lines.insert(after, level);
        }
        None => lines.extend(["[settings]".to_owned(), level]),
    }
    replace(&file, &(lines.join("\n") + "\n"))
}

/// Merges `settings` (`key = value` lines) into `[settings]` of `home`'s user
/// configuration, replacing matching keys and preserving all other lines.
fn merge_user_configuration(home: &Path, settings: &str) -> io::Result<()> {
    let file = home
        .join(major_folder(env!("CARGO_PKG_VERSION")))
        .join(USER_CONFIGURATION);
    let additions: Vec<&str> = settings
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let new_keys: Vec<&str> = additions.iter().map(|line| key_of(line)).collect();
    let mut lines: Vec<String> = std::fs::read_to_string(&file)?
        .lines()
        .filter(|line| !new_keys.contains(&key_of(line)))
        .map(str::to_owned)
        .collect();
    if let Some(table) = lines.iter().position(|line| line.trim() == "[settings]") {
        let section_len = lines[table + 1..]
            .iter()
            .take_while(|line| !line.trim_start().starts_with('['))
            .count();
        let insert_at = table + 1 + section_len;
        for (offset, line) in additions.into_iter().enumerate() {
            lines.insert(insert_at + offset, line.to_owned());
        }
    } else {
        lines.push("[settings]".to_owned());
        lines.extend(additions.into_iter().map(str::to_owned));
    }
    replace(&file, &(lines.join("\n") + "\n"))
}

/// The setting a test's user configuration adds to [`TEST_SETTINGS`] where
/// the tests run with no GUI session ([`Variables::no_gui_session`]): there
/// Chrome for Testing's full build cannot start headless, and its headless
/// shell can (#3224). Its first segment sorts before every other one's, so
/// the file stays in the order the engine's settings writer keeps.
const NO_GUI_SESSION_SETTINGS: &str = "browser.headless_shell = true\n";

/// The lines a test's user configuration starts with under `variables`,
/// `log.level` aside: [`TEST_SETTINGS`], after
/// [`NO_GUI_SESSION_SETTINGS`] where the tests run with no GUI session.
fn defaults(variables: &Variables) -> String {
    if variables.no_gui_session() {
        format!("{NO_GUI_SESSION_SETTINGS}{TEST_SETTINGS}")
    } else {
        TEST_SETTINGS.to_owned()
    }
}

/// Writes `home`'s user configuration: `defaults` and `log.level` at
/// `log_level`, each unless `settings` sets its key, then `settings`.
/// When a dotted default (such as `browser.headless_shell = true`) targets a
/// section `[settings.<section>]` already declared as a table in `settings`,
/// it is merged into that table instead of prepending a conflicting dotted key
/// under `[settings]`.
fn write_user_configuration(
    home: &Path,
    defaults: &str,
    settings: &str,
    log_level: &str,
) -> io::Result<()> {
    let folder = home.join(major_folder(env!("CARGO_PKG_VERSION")));
    std::fs::create_dir_all(&folder)?;
    let level = format!("log.level = \"{log_level}\"");
    let top_level_set: Vec<&str> = settings
        .lines()
        .take_while(|line| !line.trim_start().starts_with('['))
        .map(key_of)
        .collect();
    let mut settings_lines: Vec<String> = settings.lines().map(str::to_owned).collect();
    let mut top_defaults = String::new();
    for line in defaults.lines().chain(std::iter::once(level.as_str())) {
        let key = key_of(line);
        if top_level_set.contains(&key) {
            continue;
        }
        if let Some((section, subkey)) = key.split_once('.')
            && let Some(header_pos) = settings_lines
                .iter()
                .position(|existing| existing.trim() == format!("[settings.{section}]"))
        {
            let section_has_key = settings_lines[header_pos + 1..]
                .iter()
                .take_while(|existing| !existing.trim_start().starts_with('['))
                .any(|existing| key_of(existing) == subkey);
            if !section_has_key && let Some((_, rhs)) = line.split_once('=') {
                settings_lines.insert(header_pos + 1, format!("{subkey} ={rhs}"));
            }
            continue;
        }
        top_defaults.push_str(line);
        top_defaults.push('\n');
    }
    let merged_settings = if settings_lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", settings_lines.join("\n"))
    };
    replace(
        &folder.join(USER_CONFIGURATION),
        &format!("version = \"0.1\"\n\n[settings]\n{top_defaults}{merged_settings}"),
    )
}

/// The key a `key = value` line of the configuration sets.
fn key_of(line: &str) -> &str {
    line.split('=').next().unwrap_or_default().trim()
}

/// Replaces `file` with `text` at once: an engine reading it meanwhile, as
/// one the test started before does while the test starts another, reads
/// it before or after, never cut. The text and the rename are synced: a
/// LazyFS test's power cut after a write on its mounted home, such as the
/// `log.level` each engine start sets, leaves the file as written, never
/// empty.
///
/// The rename is the standard library's: on Windows it replaces a file an
/// engine holds open, with POSIX semantics, where `persist`'s plain
/// `MoveFileExW` is refused with Access denied (#2916). The temporary file
/// is kept before the rename, since keeping it clears its Windows temporary
/// attribute at its own path, and removed if the rename fails.
fn replace(file: &Path, text: &str) -> io::Result<()> {
    let folder = file.parent().unwrap_or(Path::new("."));
    let mut replacement = tempfile::NamedTempFile::new_in(folder)?;
    io::Write::write_all(&mut replacement, text.as_bytes())?;
    replacement.as_file().sync_all()?;
    let replacement = replacement
        .into_temp_path()
        .keep()
        .map_err(|error| error.error)?;
    if let Err(error) = std::fs::rename(&replacement, file) {
        // The rename's error is the one to report; a leftover temporary
        // file in the test's folder goes with the folder.
        let _ = std::fs::remove_file(&replacement);
        return Err(error);
    }
    #[cfg(unix)]
    std::fs::File::open(folder)?.sync_all()?;
    Ok(())
}

#[cfg(unix)]
fn restrict_to_owner(folder: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
}

/// Why a test's setup cannot start.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TestEnvError {
    /// `GOODFETCH_TEST_SEED` cannot be read.
    #[error(transparent)]
    Seed(#[from] SeedError),
    /// `GOODFETCH_TEST_SUITE` names no suite.
    #[error(transparent)]
    Suite(#[from] SuiteError),
    /// The folder cannot be made.
    #[error("the test's folder cannot be made: {0}")]
    Folder(#[from] io::Error),
    /// A path of the folder is not Unicode, so no environment map holds it.
    #[error("the test's folder {} is not Unicode", .0.display())]
    NotUnicode(PathBuf),
}

#[cfg(test)]
mod tests;
