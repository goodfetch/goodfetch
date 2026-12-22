//! The CLI helper's pseudo-terminal runs (ADRs 0069 and 0073): `pty(&env,
//! executable)` runs the Product's executable a test gives on a pseudo-terminal
//! (expectrl on Linux and macOS, native `windows-sys` `ConPTY` on Windows), with
//! the test's cleared environment, `COLUMNS=100` and `TERM=xterm-256color`
//! and no `NO_COLOR`, so that colour, progress and person-only prompts show
//! as they do to a person. A test reads the terminal with
//! [`PtyRun::expect`], answers with [`PtyRun::send_line`] and ends with
//! [`PtyRun::finish`], which gives the whole transcript and the exit code
//! and appends the command to the test's command record, as `cli` does.
//!
//! Unlike `cli`, a run here never refuses an escape byte: a terminal is
//! where colour belongs. [`PtyOutput::stripped`] gives the transcript
//! without its escape sequences.
#[cfg(windows)]
mod windows;

use std::ffi::OsStr;
use std::fmt;
#[cfg(any(windows, test))]
use std::io;
use std::sync::LazyLock;
use std::time::Duration;

#[cfg(unix)]
use expectrl::session::OsSession;
#[cfg(unix)]
use expectrl::{Expect as _, Session};
use regex::bytes::Regex;

use crate::cli::{CliError, Invocation, record_command};
use crate::env::TestEnv;

/// How long [`PtyRun::expect`] and [`PtyRun::finish`] wait for the text or
/// the end they wait for: an upper bound for a loaded runner, never a
/// pause.
const DEADLINE: Duration = Duration::from_secs(60);

/// Every escape sequence a terminal program writes: CSI (colour, cursor
/// and erase), OSC (titles, links) up to its BEL or ST, and the two-byte
/// ones.
static ESCAPE_SEQUENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]")
        .expect("invariant: the escape-sequence pattern parses")
});

/// One SGR sequence, which sets colour and style, with its parameters.
static SGR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?-u)\x1b\[([0-9;:]*)m").expect("invariant: the SGR pattern parses")
});

/// One run of a Product's executable on a pseudo-terminal, which
/// [`Pty::spawn`] starts.
pub struct Pty<'env> {
    env: &'env TestEnv,
    invocation: Invocation,
}

/// A run of `executable`, the path of the Product's executable the test
/// gives, on a pseudo-terminal (`ConPTY` on Windows), in the test's folder
/// with its cleared environment, `COLUMNS=100` and `TERM=xterm-256color`.
pub fn pty(env: &TestEnv, executable: impl AsRef<OsStr>) -> Pty<'_> {
    Pty {
        env,
        invocation: Invocation::of(
            env,
            executable,
            &[("COLUMNS", "100"), ("TERM", "xterm-256color")],
        ),
    }
}

impl<'env> Pty<'env> {
    /// Adds one argument.
    #[must_use]
    pub fn arg(mut self, argument: impl AsRef<str>) -> Self {
        self.invocation.arg(argument.as_ref());
        self
    }

    /// Adds these arguments.
    #[must_use]
    pub fn args<I>(self, arguments: I) -> Self
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
    {
        arguments.into_iter().fold(self, Pty::arg)
    }

    /// Sets one more variable, over the test's map and the helper's own.
    #[must_use]
    pub fn env(mut self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.invocation.env(name, value);
        self
    }

    /// Starts the executable on its terminal.
    pub fn spawn(self) -> Result<PtyRun<'env>, PtyError> {
        let (command, arguments) = self.invocation.into_parts();
        let session = spawn_session(command, false)?;
        Ok(PtyRun {
            env: self.env,
            session,
            arguments,
            transcript: Vec::new(),
        })
    }

    /// Runs the executable to its end, answering nothing, and gives its
    /// output.
    pub fn run(self) -> Result<PtyOutput, PtyError> {
        self.spawn()?.finish()
    }
}

/// Runs `command` directly on a pseudo-terminal (`ConPTY` on Windows),
/// optionally waiting for `expect` and typing `send_line`, and returns its
/// transcript and exit code (used by `goodfetch-test-env pty` for cross-OS
/// TypeScript and Python interactive CLI tests).
pub fn run_command_in_pty(
    command: std::process::Command,
    expect: Option<&str>,
    send_line: Option<&str>,
) -> Result<PtyOutput, PtyError> {
    let mut session = spawn_session(command, true)?;
    let mut transcript = Vec::new();
    if let Some(prompt) = expect {
        let found = expect_text(&mut session, prompt)?;
        transcript.extend_from_slice(&found);
    }
    if let Some(line) = send_line {
        send_text_line(&mut session, line)?;
    }
    let (rest, exit) = end(session)?;
    transcript.extend_from_slice(&rest);
    let text = String::from_utf8(transcript).map_err(|_| PtyError::NotUtf8)?;
    Ok(PtyOutput { exit, text })
}

#[cfg(unix)]
type PlatformSession = OsSession;
#[cfg(windows)]
type PlatformSession = windows::ConPtySession;

/// A running executable on its pseudo-terminal.
pub struct PtyRun<'env> {
    env: &'env TestEnv,
    session: PlatformSession,
    arguments: Vec<String>,
    transcript: Vec<u8>,
}

impl PtyRun<'_> {
    /// Waits until the terminal shows `text`, such as a prompt.
    pub fn expect(&mut self, text: &str) -> Result<(), PtyError> {
        let found = expect_text(&mut self.session, text)?;
        self.transcript.extend_from_slice(&found);
        Ok(())
    }

    /// Types `line` and Enter, as a person answering a prompt does.
    pub fn send_line(&mut self, line: &str) -> Result<(), PtyError> {
        send_text_line(&mut self.session, line)
    }

    /// Reads the terminal until the executable ended, then appends the
    /// command and its exit code to the test's command record, and gives
    /// the whole transcript.
    pub fn finish(self) -> Result<PtyOutput, PtyError> {
        let Self {
            env,
            session,
            arguments,
            mut transcript,
        } = self;
        let (rest, exit) = end(session)?;
        transcript.extend_from_slice(&rest);
        record_command(env, &arguments, exit).map_err(PtyError::Record)?;
        let text = String::from_utf8(transcript).map_err(|_| PtyError::NotUtf8)?;
        Ok(PtyOutput { exit, text })
    }
}

#[cfg(unix)]
fn spawn_session(
    command: std::process::Command,
    _inherit_env: bool,
) -> Result<OsSession, PtyError> {
    let mut session = Session::spawn(command).map_err(PtyError::Start)?;
    session.set_expect_timeout(Some(DEADLINE));
    Ok(session)
}

#[cfg(windows)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "matches the Unix spawn_session signature which moves Command into expectrl::Session::spawn"
)]
fn spawn_session(
    command: std::process::Command,
    inherit_env: bool,
) -> Result<windows::ConPtySession, PtyError> {
    windows::ConPtySession::spawn(&command, inherit_env)
        .map_err(|error| PtyError::Start(expectrl::Error::IO(error)))
}

#[cfg(unix)]
fn expect_text(session: &mut OsSession, text: &str) -> Result<Vec<u8>, PtyError> {
    match session.expect(text) {
        Ok(found) => Ok(found.as_bytes().to_vec()),
        Err(error) => Err(PtyError::NotShown {
            text: text.to_owned(),
            reason: error.to_string(),
        }),
    }
}

#[cfg(windows)]
fn expect_text(session: &mut windows::ConPtySession, text: &str) -> Result<Vec<u8>, PtyError> {
    session.expect(text, DEADLINE)
}

#[cfg(unix)]
fn send_text_line(session: &mut OsSession, line: &str) -> Result<(), PtyError> {
    session
        .send_line(line)
        .map_err(|error| PtyError::Io(error.to_string()))
}

#[cfg(windows)]
fn send_text_line(session: &mut windows::ConPtySession, line: &str) -> Result<(), PtyError> {
    session.send_line(line)
}

/// The rest of the transcript once the terminal's other end closed, and
/// the exit code.
#[cfg(unix)]
fn end(mut session: OsSession) -> Result<(Vec<u8>, Option<i32>), PtyError> {
    use expectrl::Eof;
    use expectrl::process::unix::WaitStatus;

    let rest = session
        .expect(Eof)
        .map_err(|error| PtyError::NotEnded(error.to_string()))?
        .as_bytes()
        .to_vec();
    let status = session
        .get_process()
        .wait()
        .map_err(|error| PtyError::Io(error.to_string()))?;
    let exit = match status {
        WaitStatus::Exited(_, code) => Some(code),
        _ => None,
    };
    Ok((rest, exit))
}

/// The rest of the transcript once the executable exited and its
/// pseudo-console closed, and the exit code.
#[cfg(windows)]
fn end(session: windows::ConPtySession) -> Result<(Vec<u8>, Option<i32>), PtyError> {
    session.finish(DEADLINE)
}

/// Appends one UTF-16 argument to a Win32 `CommandLineToArgvW`-compatible
/// command line (`CreateProcessW` `lpCommandLine`), quoting empty arguments or
/// arguments containing space, tab, or double quote and doubling backslashes
/// before quotes and the closing quote.
#[cfg(any(windows, test))]
pub(crate) fn push_windows_arg_wide(out: &mut Vec<u16>, arg: &[u16]) {
    const SPACE: u16 = b' ' as u16;
    const TAB: u16 = b'\t' as u16;
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;

    let needs_quotes = arg.is_empty()
        || arg
            .iter()
            .any(|&unit| unit == SPACE || unit == TAB || unit == QUOTE);
    if !needs_quotes {
        out.extend_from_slice(arg);
        return;
    }
    out.push(QUOTE);
    let mut backslashes = 0_usize;
    for &unit in arg {
        if unit == BACKSLASH {
            backslashes += 1;
        } else if unit == QUOTE {
            out.resize(out.len() + backslashes * 2 + 1, BACKSLASH);
            out.push(QUOTE);
            backslashes = 0;
        } else {
            out.resize(out.len() + backslashes, BACKSLASH);
            backslashes = 0;
            out.push(unit);
        }
    }
    out.resize(out.len() + backslashes * 2, BACKSLASH);
    out.push(QUOTE);
}

/// Whether an I/O error from a Windows `ConPTY` output pipe represents a clean
/// pseudo-console EOF (`ERROR_BROKEN_PIPE` = `109` or its `HRESULT`
/// `0x8007006D` = `-2147024787`).
#[cfg(any(windows, test))]
pub(crate) fn is_conpty_eof(error: &io::Error) -> bool {
    const ERROR_BROKEN_PIPE_CODE: i32 = 109;
    const HRESULT_BROKEN_PIPE_CODE: i32 = -2_147_024_787;

    error.kind() == io::ErrorKind::BrokenPipe
        || matches!(
            error.raw_os_error(),
            Some(ERROR_BROKEN_PIPE_CODE | HRESULT_BROKEN_PIPE_CODE)
        )
}

/// The I/O error for a failed `HRESULT` that `call` (a Win32 API such as
/// `CreatePseudoConsole`) returned: the Win32 error code an
/// `HRESULT_FROM_WIN32` value wraps (facility 7, `0x8007xxxx`), so the error
/// names that Win32 error, or else the `HRESULT` itself in hexadecimal, which
/// no Win32 error code describes.
#[cfg(any(windows, test))]
pub(crate) fn hresult_error(call: &str, hr: i32) -> io::Error {
    const FACILITY_WIN32: u32 = 7;

    let bits = hr.cast_unsigned();
    if (bits >> 16) & 0x1FFF == FACILITY_WIN32 {
        io::Error::from_raw_os_error(hr & 0xFFFF)
    } else {
        io::Error::other(format!("{call} failed with HRESULT {bits:#010X}"))
    }
}

/// Encodes a prompt reply line for a Windows `ConPTY` input pipe as one
/// contiguous CR-terminated byte buffer (`line` + `\r`), so `send_line`
/// submits text and Enter in a single `WriteFile` call rather than splitting
/// them across two pipe writes.
#[cfg(any(windows, test))]
pub(crate) fn encode_conpty_line(line: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(line.len() + 1);
    payload.extend_from_slice(line.as_bytes());
    payload.push(b'\r');
    payload
}

/// Returns a valid UTF-8 suffix of `text` of at most `max_bytes` bytes.
#[cfg(any(windows, test))]
fn bounded_tail(text: &str, max_bytes: usize) -> &str {
    let start = if text.len() > max_bytes {
        text.ceil_char_boundary(text.len() - max_bytes)
    } else {
        0
    };
    text.get(start..).unwrap_or("")
}

/// Formats a Windows `ConPTY` timeout reason with bounded tails of both the
/// stripped terminal output and the raw escape-debug stream buffered so far.
#[cfg(any(windows, test))]
pub(crate) fn conpty_timeout_message(timeout: Duration, buffered: &[u8]) -> String {
    const MAX_TAIL_BYTES: usize = 2048;

    if buffered.is_empty() {
        return format!("timed out after {timeout:?} (no buffered output)");
    }
    let stripped = ESCAPE_SEQUENCE.replace_all(buffered, &b""[..]);
    let text = String::from_utf8_lossy(&stripped).replace("\r\n", "\n");
    let text_tail = bounded_tail(&text, MAX_TAIL_BYTES);
    let raw = String::from_utf8_lossy(buffered);
    let raw_escaped: String = bounded_tail(&raw, MAX_TAIL_BYTES).escape_debug().collect();
    let raw_tail = bounded_tail(&raw_escaped, MAX_TAIL_BYTES);
    format!("timed out after {timeout:?}; buffered output: {text_tail:?}; raw tail: \"{raw_tail}\"")
}

/// What a run on a pseudo-terminal showed: one transcript, since stdout
/// and stderr share the terminal, and the exit code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PtyOutput {
    /// The exit code; none when a signal ended the process.
    pub exit: Option<i32>,
    /// Everything the terminal showed, escape sequences and `\r\n` line
    /// ends included.
    pub text: String,
}

impl PtyOutput {
    /// The transcript without its escape sequences and with `\n` line
    /// ends, as a person reads it.
    pub fn stripped(&self) -> String {
        let text = ESCAPE_SEQUENCE.replace_all(self.text.as_bytes(), &b""[..]);
        String::from_utf8_lossy(&text).replace("\r\n", "\n")
    }

    /// Whether the transcript sets a colour or a style: an SGR sequence
    /// with a parameter other than a reset. A pseudo-console's own cursor
    /// and erase sequences are not colour.
    pub fn has_colour(&self) -> bool {
        SGR.captures_iter(self.text.as_bytes()).any(|sequence| {
            sequence[1]
                .split(|byte| *byte == b';' || *byte == b':')
                .any(|parameter| parameter.iter().any(|digit| *digit != b'0'))
        })
    }
}

impl fmt::Display for PtyOutput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.exit {
            Some(code) => writeln!(formatter, "exit: {code}")?,
            None => writeln!(formatter, "exit: none, ended by a signal")?,
        }
        writeln!(formatter, "----- terminal -----")?;
        formatter.write_str(&self.text.escape_debug().to_string())
    }
}

/// Why a run on a pseudo-terminal fails.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PtyError {
    /// The executable cannot be started on a pseudo-terminal.
    #[error("the executable cannot be started on a pseudo-terminal: {0}")]
    Start(expectrl::Error),
    /// The terminal never showed the text the test waited for before the
    /// executable ended or the deadline passed.
    #[error("the terminal never showed {text:?}: {reason}")]
    NotShown {
        /// The text.
        text: String,
        /// Why the wait ended.
        reason: String,
    },
    /// The executable had not ended by the deadline.
    #[error("the executable had not ended: {0}")]
    NotEnded(String),
    /// Reading or writing the terminal failed.
    #[error("the terminal cannot be read or written: {0}")]
    Io(String),
    /// The transcript is not UTF-8.
    #[error("the terminal's transcript is not UTF-8")]
    NotUtf8,
    /// The test's command record cannot be written.
    #[error(transparent)]
    Record(CliError),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(arg: &str) -> String {
        let mut out = Vec::new();
        let wide: Vec<u16> = arg.encode_utf16().collect();
        push_windows_arg_wide(&mut out, &wide);
        String::from_utf16(&out).unwrap()
    }

    #[test]
    fn windows_command_line_quoting_preserves_spaces_unicode_and_backslashes() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(quote(""), "\"\"");
        assert_eq!(
            quote(r"C:\Users\RUNNER~1\AppData\Local\Temp\pty é abc\goodfetch-collie.exe"),
            r#""C:\Users\RUNNER~1\AppData\Local\Temp\pty é abc\goodfetch-collie.exe""#
        );
        assert_eq!(quote(r"C:\path with spaces\"), r#""C:\path with spaces\\""#);
        assert_eq!(quote(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote(r#"a\"b"#), r#""a\\\"b""#);
    }

    #[test]
    fn conpty_eof_matches_broken_pipe_and_hresult_forms() {
        assert!(is_conpty_eof(&io::Error::from(io::ErrorKind::BrokenPipe)));
        assert!(is_conpty_eof(&io::Error::from_raw_os_error(109)));
        assert!(is_conpty_eof(&io::Error::from_raw_os_error(-2_147_024_787)));
        assert!(!is_conpty_eof(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn hresult_error_unwraps_win32_codes_and_names_other_hresults() {
        // HRESULT_FROM_WIN32(ERROR_ACCESS_DENIED = 5) is 0x80070005.
        let win32 = hresult_error("CreatePseudoConsole", -2_147_024_891);
        assert_eq!(win32.raw_os_error(), Some(5));

        // E_INVALIDARG (0x80070057) is also FACILITY_WIN32: ERROR_INVALID_PARAMETER.
        let invalid_arg = hresult_error("CreatePseudoConsole", -2_147_024_809);
        assert_eq!(invalid_arg.raw_os_error(), Some(87));

        // E_UNEXPECTED (0x8000FFFF) is not a Win32 code: keep the HRESULT itself.
        let other = hresult_error("CreatePseudoConsole", -2_147_418_113);
        assert_eq!(other.raw_os_error(), None);
        assert_eq!(
            other.to_string(),
            "CreatePseudoConsole failed with HRESULT 0x8000FFFF"
        );
    }

    #[test]
    fn encode_conpty_line_builds_single_cr_terminated_payload() {
        assert_eq!(encode_conpty_line("y"), b"y\r");
        assert_eq!(encode_conpty_line("yes"), b"yes\r");
        assert_eq!(encode_conpty_line(""), b"\r");
    }

    #[test]
    fn conpty_timeout_message_strips_escapes_and_bounds_multibyte_output() {
        let timeout = Duration::from_secs(60);
        assert_eq!(
            conpty_timeout_message(timeout, b""),
            "timed out after 60s (no buffered output)"
        );
        assert_eq!(
            conpty_timeout_message(timeout, b"\x1b[1mThe pin was kept.\x1b[0m\r\n"),
            "timed out after 60s; buffered output: \"The pin was kept.\\n\"; raw tail: \"\\u{1b}[1mThe pin was kept.\\u{1b}[0m\\r\\n\""
        );
        let huge = "é".repeat(1500);
        let message = conpty_timeout_message(timeout, huge.as_bytes());
        assert!(message.starts_with("timed out after 60s; buffered output: "));
        assert!(message.contains("; raw tail: \""));
        assert!(message.len() < 5000, "{message}");
    }

    #[test]
    fn conpty_timeout_message_includes_raw_escape_debug_tail_when_stripped_is_empty() {
        let timeout = Duration::from_secs(60);
        assert_eq!(
            conpty_timeout_message(timeout, b"\x1b[?9001h\x1b[2;1H"),
            "timed out after 60s; buffered output: \"\"; raw tail: \"\\u{1b}[?9001h\\u{1b}[2;1H\""
        );
    }
}
