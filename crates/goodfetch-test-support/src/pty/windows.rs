//! Minimal Win32 `ConPTY` session wrapper using `windows-sys` (fixes `RC-6`):
//!
//! - Sets `STARTF_USESTDHANDLES` with null standard handles on `STARTUPINFOEXW`
//!   so redirected parent pipes (such as `cargo nextest`) are never inherited
//!   over the pseudo-console's console handles (`stdin().is_terminal() == true`).
//! - Quotes program and arguments with Win32 `CommandLineToArgvW` semantics so
//!   space- and Unicode-containing paths (`... é ...`) execute reliably.
//! - Drains the `ConPTY` output pipe on a dedicated reader thread and maps
//!   `ERROR_BROKEN_PIPE` / `HRESULT(0x8007006D)` (`-2147024787`) to clean EOF
//!   so `ClosePseudoConsole` never deadlocks or surfaces spurious pipe errors.
#![deny(unsafe_op_in_unsafe_fn)]
#![expect(
    unsafe_code,
    reason = "Windows ConPTY requires Win32 CreatePseudoConsole, ProcThreadAttributeList and CreateProcessW with STARTF_USESTDHANDLES (STYLE.md, `unsafe`)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "test support spawns a reader thread, reads the wall clock for expect timeouts and inspects inherited env outside any async worker (ADR 0062)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "test-only Windows ConPTY reader thread coordinates with the test thread outside any engine or loom model (ADR 0062)"
)]

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::io::{self, PipeReader, PipeWriter, Read as _, Write as _};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::process::Command;
use std::ptr;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON};
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::{
    PtyError, conpty_timeout_message, encode_conpty_line, hresult_error, is_conpty_eof,
    push_windows_arg_wide,
};

/// Default pseudo-console dimensions matching `COLUMNS=100` in [`super::pty`].
const DEFAULT_COLS: i16 = 100;
const DEFAULT_ROWS: i16 = 30;

/// Grace period when terminating a still-running child during `Drop`.
const DROP_TERMINATE_WAIT_MS: u32 = 5_000;

/// Poll interval while waiting in [`ConPtySession::expect`] so child exit is
/// detected promptly even while `self.console` keeps the output pipe open.
const EXPECT_POLL_SLICE: Duration = Duration::from_millis(50);

/// Owned `HPCON` pseudo-console handle closed via `ClosePseudoConsole`.
struct OwnedPseudoConsole(HPCON);

impl Drop for OwnedPseudoConsole {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: `self.0` was created by `CreatePseudoConsole` and is
            // closed exactly once here.
            unsafe { ClosePseudoConsole(self.0) };
        }
    }
}

/// Aligned, RAII-managed `PROC_THREAD_ATTRIBUTE_LIST` holding one attribute.
struct AttributeList {
    storage: Vec<usize>,
}

impl AttributeList {
    fn for_pseudo_console(hpc: HPCON) -> io::Result<Self> {
        let mut size: usize = 0;
        // SAFETY: Passing a null attribute list with `dwAttributeCount = 1`
        // queries the required buffer size in bytes into `size`.
        let ok = unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &raw mut size) };
        if ok != 0 || size == 0 {
            return Err(io::Error::last_os_error());
        }
        let query_error = io::Error::last_os_error();
        if query_error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER.cast_signed()) {
            return Err(query_error);
        }

        let mut storage = vec![0_usize; size.div_ceil(size_of::<usize>())];
        let ptr = storage.as_mut_ptr().cast::<c_void>();
        // SAFETY: `storage` is pointer-aligned and at least `size` bytes long,
        // matching the length reported by the query call above.
        if unsafe { InitializeProcThreadAttributeList(ptr, 1, 0, &raw mut size) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut attr_list = Self { storage };

        // SAFETY: `attr_list` is initialized for 1 attribute. Per Microsoft's
        // ConPTY documentation, `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` passes
        // the `HPCON` handle value directly as `lpValue` with
        // `cbSize = size_of::<HPCON>()`.
        if unsafe {
            UpdateProcThreadAttribute(
                attr_list.as_mut_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                hpc as *const c_void,
                size_of::<HPCON>(),
                ptr::null_mut(),
                ptr::null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(attr_list)
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast::<c_void>()
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: `self.storage` holds an initialized `PROC_THREAD_ATTRIBUTE_LIST`
        // and is deleted once here.
        unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
    }
}

#[derive(Default)]
struct SharedOutput {
    buf: Vec<u8>,
    eof: bool,
    error: Option<String>,
}

/// Running child process attached to a Windows `ConPTY`.
pub(super) struct ConPtySession {
    console: Option<OwnedPseudoConsole>,
    process: OwnedHandle,
    input: Option<PipeWriter>,
    shared: Arc<(Mutex<SharedOutput>, Condvar)>,
    reader: Option<JoinHandle<()>>,
}

impl ConPtySession {
    /// Spawns `command` attached to a fresh `ConPTY`. When `inherit_env` is
    /// `true`, the current process's environment is merged beneath
    /// `command.get_envs()` (matching `Command` without `env_clear()`); when
    /// `false`, only `command.get_envs()` is passed (matching `env_clear()`).
    pub(super) fn spawn(command: &Command, inherit_env: bool) -> io::Result<Self> {
        let (pty_in_read, host_in_write) = io::pipe()?;
        let (out_read, pty_out_write) = io::pipe()?;

        let mut hpc: HPCON = 0;
        let size = COORD {
            X: DEFAULT_COLS,
            Y: DEFAULT_ROWS,
        };
        // SAFETY: Both pipe handles are valid open anonymous pipe handles;
        // `hpc` is a valid out-parameter.
        let hr = unsafe {
            CreatePseudoConsole(
                size,
                pty_in_read.as_raw_handle(),
                pty_out_write.as_raw_handle(),
                0,
                &raw mut hpc,
            )
        };
        if hr < 0 {
            return Err(hresult_error("CreatePseudoConsole", hr));
        }
        let console = OwnedPseudoConsole(hpc);
        // Move `out_read` into a binding declared AFTER `console` so Rust's
        // reverse-declaration drop order closes the host read handle BEFORE
        // `ClosePseudoConsole` on any error path before the reader thread
        // starts, preventing `ClosePseudoConsole` from deadlocking on an
        // undrained pipe.
        let host_out_read = out_read;
        // Close the ConPTY-side pipe ends immediately: ConPTY duplicated them,
        // and keeping them open would prevent EOF when the pseudo-console closes.
        drop(pty_in_read);
        drop(pty_out_write);

        let mut attr_list = AttributeList::for_pseudo_console(console.0)?;
        let mut startup_info = STARTUPINFOEXW::default();
        startup_info.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>())
            .expect("invariant: STARTUPINFOEXW size fits in u32");
        startup_info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup_info.StartupInfo.hStdInput = ptr::null_mut();
        startup_info.StartupInfo.hStdOutput = ptr::null_mut();
        startup_info.StartupInfo.hStdError = ptr::null_mut();
        startup_info.lpAttributeList = attr_list.as_mut_ptr();

        let mut cmdline = build_command_line_wide(command);
        let env_block = build_environment_block_wide(command, inherit_env);
        let current_dir = command
            .get_current_dir()
            .map(|dir| encode_wide_nul(dir.as_os_str()));
        let current_dir_ptr = current_dir.as_ref().map_or(ptr::null(), Vec::as_ptr);

        let mut process_info = PROCESS_INFORMATION::default();
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
        // SAFETY: `cmdline` is NUL-terminated mutable UTF-16; `env_block` is
        // double-NUL-terminated UTF-16 matching `CREATE_UNICODE_ENVIRONMENT`;
        // `current_dir_ptr` is null or NUL-terminated UTF-16; `startup_info`
        // points to `attr_list` which remains alive for the duration of this
        // call; `process_info` is a valid out-parameter.
        let created = unsafe {
            CreateProcessW(
                ptr::null(),
                cmdline.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                flags,
                env_block.as_ptr().cast::<c_void>(),
                current_dir_ptr,
                (&raw const startup_info).cast::<STARTUPINFOW>(),
                &raw mut process_info,
            )
        };
        if created == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `CreateProcessW` succeeded and returned an owned process handle.
        let process = unsafe { OwnedHandle::from_raw_handle(process_info.hProcess) };
        // SAFETY: `CreateProcessW` succeeded and returned an owned primary-thread handle.
        let _thread = unsafe { OwnedHandle::from_raw_handle(process_info.hThread) };
        drop(attr_list);

        let shared = Arc::new((Mutex::new(SharedOutput::default()), Condvar::new()));
        let reader = spawn_output_reader(host_out_read, Arc::clone(&shared));

        Ok(Self {
            console: Some(console),
            process,
            input: Some(host_in_write),
            shared,
            reader: Some(reader),
        })
    }

    /// Closes the input pipe and `ConPTY` handle and joins the reader thread so
    /// all remaining buffered output reaches `self.shared`.
    fn drain_after_exit(&mut self) -> Result<(), PtyError> {
        drop(self.input.take());
        drop(self.console.take());
        if let Some(reader) = self.reader.take() {
            reader
                .join()
                .map_err(|_| PtyError::Io("the terminal's reader panicked".to_owned()))?;
        }
        Ok(())
    }

    pub(super) fn expect(&mut self, text: &str, timeout: Duration) -> Result<Vec<u8>, PtyError> {
        let needle = text.as_bytes();
        if needle.is_empty() {
            return Ok(Vec::new());
        }
        let deadline = Instant::now() + timeout;
        let shared = Arc::clone(&self.shared);
        let (lock, cvar) = &*shared;
        let mut guard = lock
            .lock()
            .map_err(|_| PtyError::Io("the terminal's reader lock was poisoned".to_owned()))?;
        loop {
            if let Some(found) = take_matching_prefix(&mut guard.buf, needle) {
                return Ok(found);
            }
            if let Some(reason) = guard.error.clone() {
                return Err(PtyError::NotShown {
                    text: text.to_owned(),
                    reason,
                });
            }
            if guard.eof {
                return Err(PtyError::NotShown {
                    text: text.to_owned(),
                    reason: "EOF reached before text appeared".to_owned(),
                });
            }
            // SAFETY: `self.process` is a valid owned Windows process handle.
            let exited =
                unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } == WAIT_OBJECT_0;
            if exited {
                drop(guard);
                self.drain_after_exit()?;
                guard = lock.lock().map_err(|_| {
                    PtyError::Io("the terminal's reader lock was poisoned".to_owned())
                })?;
                if let Some(found) = take_matching_prefix(&mut guard.buf, needle) {
                    return Ok(found);
                }
                let reason = guard
                    .error
                    .clone()
                    .unwrap_or_else(|| "EOF reached before text appeared".to_owned());
                return Err(PtyError::NotShown {
                    text: text.to_owned(),
                    reason,
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(PtyError::NotShown {
                    text: text.to_owned(),
                    reason: conpty_timeout_message(timeout, &guard.buf),
                });
            }
            let (next_guard, _) = cvar
                .wait_timeout(guard, remaining.min(EXPECT_POLL_SLICE))
                .map_err(|_| PtyError::Io("the terminal's reader lock was poisoned".to_owned()))?;
            guard = next_guard;
        }
    }

    pub(super) fn send_line(&mut self, line: &str) -> Result<(), PtyError> {
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| PtyError::Io("the terminal's input pipe is closed".to_owned()))?;
        // Windows ConPTY reads VT terminal input where Enter is CR (`\r`), not
        // CRLF (`\r\n` sends Enter followed by Ctrl+J). Write the whole line
        // and its terminating CR in one atomic `WriteFile` call so ConPTY's
        // input thread does not observe them across split pipe reads.
        let payload = encode_conpty_line(line);
        input
            .write_all(&payload)
            .and_then(|()| input.flush())
            .map_err(|error| PtyError::Io(error.to_string()))
    }

    pub(super) fn finish(mut self, timeout: Duration) -> Result<(Vec<u8>, Option<i32>), PtyError> {
        // Never pass `u32::MAX` (`INFINITE`) to `WaitForSingleObject`.
        let deadline_ms =
            u32::try_from(timeout.as_millis()).map_or(u32::MAX - 1, |ms| ms.min(u32::MAX - 1));
        // SAFETY: `self.process` is a valid owned Windows process handle.
        let waited = unsafe { WaitForSingleObject(self.process.as_raw_handle(), deadline_ms) };
        if waited == WAIT_TIMEOUT {
            // SAFETY: Process timed out and `self.process` is a valid owned handle.
            let _ = unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
            // SAFETY: `self.process` is a valid owned handle; wait briefly for exit.
            let _ = unsafe {
                WaitForSingleObject(self.process.as_raw_handle(), DROP_TERMINATE_WAIT_MS)
            };
            let _ = self.drain_after_exit();
            let buffered = self
                .shared
                .0
                .lock()
                .map(|mut guard| std::mem::take(&mut guard.buf))
                .unwrap_or_default();
            return Err(PtyError::NotEnded(conpty_timeout_message(
                timeout, &buffered,
            )));
        }
        if waited != WAIT_OBJECT_0 {
            return Err(PtyError::NotEnded(io::Error::last_os_error().to_string()));
        }

        let mut exit_code: u32 = 0;
        // SAFETY: `self.process` has exited and `exit_code` is a valid out-parameter.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &raw mut exit_code) } == 0 {
            return Err(PtyError::Io(io::Error::last_os_error().to_string()));
        }

        // Close the input pipe and the pseudo-console while the reader thread
        // drains any remaining ConPTY output until EOF.
        self.drain_after_exit()?;

        let mut guard = self
            .shared
            .0
            .lock()
            .map_err(|_| PtyError::Io("the terminal's reader lock was poisoned".to_owned()))?;
        if let Some(error) = guard.error.take() {
            return Err(PtyError::Io(error));
        }
        let rest = std::mem::take(&mut guard.buf);
        Ok((rest, Some(exit_code.cast_signed())))
    }
}

impl Drop for ConPtySession {
    fn drop(&mut self) {
        if self.console.is_some() {
            // SAFETY: `self.process` is a valid owned process handle; terminate
            // if the caller dropped the session without waiting for exit.
            let status = unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) };
            if status == WAIT_TIMEOUT {
                // SAFETY: `self.process` is still running and is a valid owned handle.
                let _ = unsafe { TerminateProcess(self.process.as_raw_handle(), 1) };
                // SAFETY: `self.process` is a valid owned handle; wait briefly for exit.
                let _ = unsafe {
                    WaitForSingleObject(self.process.as_raw_handle(), DROP_TERMINATE_WAIT_MS)
                };
            }
        }
        drop(self.input.take());
        drop(self.console.take());
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn take_matching_prefix(buf: &mut Vec<u8>, needle: &[u8]) -> Option<Vec<u8>> {
    let pos = buf
        .windows(needle.len())
        .position(|window| window == needle)?;
    let end = pos + needle.len();
    Some(buf.drain(..end).collect())
}

fn spawn_output_reader(
    mut host_out_read: PipeReader,
    shared: Arc<(Mutex<SharedOutput>, Condvar)>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut chunk = [0_u8; 4096];
        loop {
            match host_out_read.read(&mut chunk) {
                Ok(0) => {
                    if let Ok(mut guard) = shared.0.lock() {
                        guard.eof = true;
                        shared.1.notify_all();
                    }
                    break;
                }
                Ok(n) => {
                    if let Ok(mut guard) = shared.0.lock() {
                        guard.buf.extend_from_slice(&chunk[..n]);
                        shared.1.notify_all();
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if is_conpty_eof(&error) => {
                    if let Ok(mut guard) = shared.0.lock() {
                        guard.eof = true;
                        shared.1.notify_all();
                    }
                    break;
                }
                Err(error) => {
                    if let Ok(mut guard) = shared.0.lock() {
                        guard.error = Some(error.to_string());
                        guard.eof = true;
                        shared.1.notify_all();
                    }
                    break;
                }
            }
        }
    })
}

fn encode_wide_nul(text: &OsStr) -> Vec<u16> {
    let mut wide: Vec<u16> = text.encode_wide().collect();
    wide.push(0);
    wide
}

fn build_command_line_wide(command: &Command) -> Vec<u16> {
    let mut cmdline = Vec::new();
    let program: Vec<u16> = command.get_program().encode_wide().collect();
    push_windows_arg_wide(&mut cmdline, &program);
    for arg in command.get_args() {
        cmdline.push(u16::from(b' '));
        let wide: Vec<u16> = arg.encode_wide().collect();
        push_windows_arg_wide(&mut cmdline, &wide);
    }
    cmdline.push(0);
    cmdline
}

fn uppercase_env_key(key: &OsStr) -> Vec<u16> {
    key.to_string_lossy()
        .to_uppercase()
        .encode_utf16()
        .collect()
}

fn build_environment_block_wide(command: &Command, inherit_env: bool) -> Vec<u16> {
    let mut vars: BTreeMap<Vec<u16>, (OsString, OsString)> = BTreeMap::new();
    if inherit_env {
        for (key, value) in std::env::vars_os() {
            vars.insert(uppercase_env_key(&key), (key, value));
        }
    }
    for (key, value) in command.get_envs() {
        let sort_key = uppercase_env_key(key);
        match value {
            Some(val) => {
                vars.insert(sort_key, (key.to_os_string(), val.to_os_string()));
            }
            None => {
                vars.remove(&sort_key);
            }
        }
    }
    if vars.is_empty() {
        return vec![0, 0];
    }
    let mut block = Vec::new();
    for (key, value) in vars.into_values() {
        block.extend(key.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}
