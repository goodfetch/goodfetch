//! The one `unsafe` Windows confinement module (ADR 0033, STYLE.md, issue 873):
//! RAII wrappers around Win32 `AppContainer` profiles, alternate desktops,
//! NTFS ACL grants/revocations, Job Objects with I/O Completion Ports, and
//! `CreateProcessW` with extended process-thread attributes
//! (`PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` — deriving a 1st-generation
//! `LowBox` `AppContainer` token directly from the caller's token — and
//! `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`).
//!
//! Size: one concern — isolating every Windows `unsafe` Win32 confinement call
//! in a single auditable module (`win32_is_the_only_windows_module_that_opts_into_unsafe`).

#![expect(
    unsafe_code,
    reason = "Windows confinement calls Win32 AppContainer, Job Object, desktop and ACL APIs via windows-sys (ADR 0033)"
)]

use std::borrow::Cow;
use std::ffi::OsStr;
use std::io;
use std::marker::PhantomData;
use std::os::windows::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::Ordering;

use goodfetch_protocol::executables::is_smart_app_control_os_error;
use goodfetch_protocol::plugin::{Limits, NetworkLevel, PluginResourceLimit};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, FALSE, GENERIC_READ, GENERIC_WRITE, HANDLE,
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation, TRUE,
    WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW,
    GetSecurityInfo, REVOKE_ACCESS, SE_FILE_OBJECT, SE_WINDOW_OBJECT, SetEntriesInAclW,
    SetNamedSecurityInfoW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeleteAppContainerProfile,
    DeriveAppContainerSidFromAppContainerName, GetAppContainerFolderPath,
};
use windows_sys::Win32::Security::{
    ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, FreeSid, GetTokenInformation,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT, SUB_CONTAINERS_ONLY_INHERIT, TOKEN_QUERY,
    TokenIsAppContainer, WinCapabilityInternetClientSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_CHAR, FILE_TYPE_DISK,
    FILE_TYPE_PIPE, GetFileType, OPEN_EXISTING,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_JOB_MEMORY,
    JOB_OBJECT_LIMIT_JOB_TIME, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_UILIMIT_DESKTOP,
    JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_BASIC_PROCESS_ID_LIST,
    JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectAssociateCompletionPortInformation, JobObjectBasicProcessIdList,
    JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, CloseWindowStation, CreateDesktopW, CreateWindowStationW, DESKTOP_CREATEMENU,
    DESKTOP_CREATEWINDOW, DESKTOP_ENUMERATE, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS,
    GetProcessWindowStation, GetUserObjectInformationW, HDESK, HWINSTA, SetProcessWindowStation,
    UOI_NAME,
};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemWindowsDirectoryW, GetWindowsDirectoryW,
};
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO, SE_GROUP_ENABLED,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateMutexW, CreateProcessW, DETACHED_PROCESS,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    OpenProcess, OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION,
    ReleaseMutex, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

use super::broker::{BrokerRequest, BrokerResponse, DEFAULT_PIPE_NAME};
use super::{
    ConfineError, FilterBrokerGrant, JOB_MSG_ACTIVE_PROCESS_ZERO, JobNotificationAction,
    ProcessSpec, WindowsEnvBaseline, build_windows_env_block, cpu_time_to_100ns,
    drain_job_limit_notification, format_lp_desktop, handle_job_notification,
};
use crate::sync::StaticMutex;

const _: () = {
    assert!(JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO == JOB_MSG_ACTIVE_PROCESS_ZERO);
};

#[expect(
    clippy::disallowed_types,
    reason = "monotonic AppContainer profile name suffix outside loom-tested concurrency (ADR 0060)"
)]
static INSTANCE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

const COMPLETION_KEY: usize = 0x6766_4a4f; // "gfJO"
const POLL_TIMEOUT_MS: u32 = 50;

fn to_wide_nul(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

fn strip_windows_verbatim_prefix(display: &str) -> Cow<'_, str> {
    let Some(rest) = display.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(display);
    };
    if let Some((head, tail)) = rest.split_at_checked(4)
        && head.eq_ignore_ascii_case(r"UNC\")
    {
        Cow::Owned(format!(r"\\{tail}"))
    } else {
        Cow::Borrowed(rest)
    }
}

fn path_to_wide_nul(path: &Path) -> Vec<u16> {
    // Strip `\\?\` / `\\?\UNC\` extended prefix when canonicalized so NTFS ACL
    // APIs and working-directory calls accept the path uniformly.
    let display = path.as_os_str().to_string_lossy();
    let stripped = strip_windows_verbatim_prefix(&display);
    OsStr::new(stripped.as_ref())
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct LocalAllocGuard(*mut core::ffi::c_void);

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by a Win32 `LocalAlloc`-backed API
            // (`GetSecurityInfo`, `GetNamedSecurityInfoW`, `SetEntriesInAclW`,
            // or `ConvertSidToStringSidW`) and is freed once here.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

struct CoTaskWideString(*mut u16);

impl Drop for CoTaskWideString {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `GetAppContainerFolderPath`
            // (`CoTaskMemAlloc`) and is freed once here.
            unsafe {
                CoTaskMemFree(self.0.cast());
            }
        }
    }
}

/// Reads a non-null, NUL-terminated UTF-16 string into a Rust `String`.
///
/// # Safety
///
/// `ptr` must be non-null, 2-byte aligned, not concurrently mutated, and point
/// to a valid NUL-terminated UTF-16 string within one allocated object alive
/// for this call.
unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
    let mut len = 0_usize;
    // SAFETY: caller guarantees `ptr` points to a valid NUL-terminated UTF-16
    // string within a single allocation and is not concurrently mutated.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

#[derive(Clone, Copy)]
enum WindowsDirKind {
    System,
    Windows,
}

fn query_windows_dir(kind: WindowsDirKind) -> Option<String> {
    let mut buf = vec![0_u16; 260];
    for _ in 0..2 {
        let cap = u32::try_from(buf.len()).ok()?;
        // SAFETY: `buf` is a live writable UTF-16 buffer of `cap` code units;
        // `Get[System]WindowsDirectoryW` writes at most `cap` units and
        // returns either 0 on failure, `< cap` (written units excluding NUL),
        // or `>= cap` (required units including NUL).
        let len = unsafe {
            match kind {
                WindowsDirKind::System => GetSystemWindowsDirectoryW(buf.as_mut_ptr(), cap),
                WindowsDirKind::Windows => GetWindowsDirectoryW(buf.as_mut_ptr(), cap),
            }
        } as usize;
        if len == 0 {
            return None;
        }
        if len < buf.len() {
            let value = String::from_utf16_lossy(&buf[..len]);
            return (!value.is_empty()).then_some(value);
        }
        buf.resize(len.saturating_add(1), 0);
    }
    None
}

fn query_windows_directory() -> String {
    query_windows_dir(WindowsDirKind::System)
        .or_else(|| query_windows_dir(WindowsDirKind::Windows))
        .unwrap_or_else(|| r"C:\Windows".to_owned())
}

fn query_appcontainer_folder(profile: &AppContainerProfile) -> Option<PathBuf> {
    let sid = profile.sid();
    if sid.is_null() {
        return None;
    }
    let mut sid_str_raw: *mut u16 = ptr::null_mut();
    // SAFETY: `sid` is a valid non-null Win32 SID owned by `profile`;
    // `ConvertSidToStringSidW` allocates a NUL-terminated UTF-16 SID string
    // on success, freed by `_sid_guard`.
    let ok = unsafe { ConvertSidToStringSidW(sid, &raw mut sid_str_raw) };
    if ok == FALSE || sid_str_raw.is_null() {
        return None;
    }
    let _sid_guard = LocalAllocGuard(sid_str_raw.cast());
    let mut folder_raw: *mut u16 = ptr::null_mut();
    // SAFETY: `sid_str_raw` is a valid NUL-terminated UTF-16 SID string alive
    // through `_sid_guard`; `GetAppContainerFolderPath` allocates `*folder_raw`
    // via COM task allocator on success, freed by `_folder_guard`.
    let hr = unsafe { GetAppContainerFolderPath(sid_str_raw, &raw mut folder_raw) };
    if hr < 0 || folder_raw.is_null() {
        return None;
    }
    let _folder_guard = CoTaskWideString(folder_raw);
    // SAFETY: `GetAppContainerFolderPath` succeeded and returned a non-null
    // NUL-terminated UTF-16 path alive through `_folder_guard`.
    let path_text = unsafe { wide_ptr_to_string(folder_raw) };
    (!path_text.is_empty()).then(|| PathBuf::from(path_text))
}

fn build_env_baseline(profile: &AppContainerProfile, folder: &Path) -> WindowsEnvBaseline {
    let system_root = query_windows_directory();
    let system_drive = WindowsEnvBaseline::system_drive_from_root(&system_root);
    let folder_display = folder.as_os_str().to_string_lossy();
    let folder_str = strip_windows_verbatim_prefix(&folder_display).into_owned();
    let (local_app_data, user_profile, temp_dir) = match query_appcontainer_folder(profile) {
        Some(ac) => {
            let ac_display = ac.as_os_str().to_string_lossy();
            let ac_str = strip_windows_verbatim_prefix(&ac_display).into_owned();
            let ac_temp = ac.join("Temp");
            let temp_str = if ac_temp.is_dir() {
                let temp_display = ac_temp.as_os_str().to_string_lossy();
                strip_windows_verbatim_prefix(&temp_display).into_owned()
            } else {
                folder_str
            };
            (ac_str.clone(), ac_str, temp_str)
        }
        None => (folder_str.clone(), folder_str.clone(), folder_str),
    };
    WindowsEnvBaseline {
        system_root,
        system_drive,
        local_app_data,
        user_profile,
        temp_dir,
    }
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> io::Result<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: handle is owned by this RAII guard and closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct AppContainerProfile {
    name_wide: Vec<u16>,
    sid: PSID,
    owned_profile: bool,
}

impl AppContainerProfile {
    fn create_unique() -> Result<Self, ConfineError> {
        let seq = INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("goodfetch.plugin.{}.{seq}", std::process::id());
        Self::create_named(&name)
    }

    fn create_named(name: &str) -> Result<Self, ConfineError> {
        let name_wide = to_wide_nul(OsStr::new(name));
        let display = to_wide_nul(OsStr::new("Goodfetch Plugin"));
        let desc = to_wide_nul(OsStr::new("Goodfetch confined Plugin instance"));
        let mut sid: PSID = ptr::null_mut();
        // SAFETY: wide strings are NUL-terminated and live across the call;
        // zero capabilities at `none`.
        let hr = unsafe {
            CreateAppContainerProfile(
                name_wide.as_ptr(),
                display.as_ptr(),
                desc.as_ptr(),
                ptr::null(),
                0,
                &raw mut sid,
            )
        };
        if hr < 0 {
            // `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)` = 0x8007_00B7.
            let already_exists = hr.cast_unsigned() == (0x8007_0000 | ERROR_ALREADY_EXISTS);
            if already_exists {
                // SAFETY: derives SID for existing profile name.
                let hr2 = unsafe {
                    DeriveAppContainerSidFromAppContainerName(name_wide.as_ptr(), &raw mut sid)
                };
                if hr2 < 0 || sid.is_null() {
                    return Err(ConfineError::Unavailable(format!(
                        "DeriveAppContainerSidFromAppContainerName failed: HRESULT 0x{:08x}",
                        hr2.cast_unsigned()
                    )));
                }
            } else {
                return Err(ConfineError::Unavailable(format!(
                    "CreateAppContainerProfile failed: HRESULT 0x{:08x}",
                    hr.cast_unsigned()
                )));
            }
        }
        if sid.is_null() {
            return Err(ConfineError::Unavailable(
                "CreateAppContainerProfile returned a null SID".to_owned(),
            ));
        }
        Ok(Self {
            name_wide,
            sid,
            owned_profile: true,
        })
    }

    fn sid(&self) -> PSID {
        self.sid
    }
}

impl Drop for AppContainerProfile {
    fn drop(&mut self) {
        if !self.sid.is_null() {
            // SAFETY: SID was allocated by `CreateAppContainerProfile` or
            // `DeriveAppContainerSidFromAppContainerName`.
            unsafe {
                FreeSid(self.sid);
            }
        }
        if self.owned_profile {
            // SAFETY: deletes the per-instance profile we created.
            unsafe {
                let _ = DeleteAppContainerProfile(self.name_wide.as_ptr());
            }
        }
    }
}

/// Standard and window-station access rights (`WinNT.h` / `WinUser.h`) used to
/// create or open the logon session's shared non-interactive alternate window
/// station (`Service-0x<LUID>$`, shared across concurrent `plugin-shim` runs
/// and Chromium's `CreateAltWindowStation`) and grant each child's
/// `AppContainer` SID minimal read/enumeration/atom access without ever
/// mutating interactive `WinSta0`.
const READ_CONTROL: u32 = 0x0002_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const WINSTA_ENUMDESKTOPS: u32 = 0x0001;
const WINSTA_READATTRIBUTES: u32 = 0x0002;
const WINSTA_CREATEDESKTOP: u32 = 0x0008;
const WINSTA_ACCESSGLOBALATOMS: u32 = 0x0020;
const WINSTA_ENUMERATE: u32 = 0x0100;
const WINSTA_ALT_CREATE_ACCESS: u32 = WINSTA_CREATEDESKTOP
    | WINSTA_READATTRIBUTES
    | WINSTA_ENUMDESKTOPS
    | WINSTA_ENUMERATE
    | READ_CONTROL
    | WRITE_DAC;
const WINSTA_ALT_APPCONTAINER_ACCESS: u32 = READ_CONTROL
    | WINSTA_ENUMDESKTOPS
    | WINSTA_READATTRIBUTES
    | WINSTA_ACCESSGLOBALATOMS
    | WINSTA_ENUMERATE;

/// Serializes process-wide `GetProcessWindowStation` / `SetProcessWindowStation`
/// queries and temporary swaps to `Service-0x<LUID>$` during alternate desktop
/// creation (ADR 0148).
static PROCESS_WINSTA_LOCK: StaticMutex<()> = StaticMutex::new(());

/// Session-local named mutex serializing read-modify-write DACL edits on the
/// logon session's shared alternate window station (`Service-0x<LUID>$`)
/// across concurrent `plugin-shim` runs.
const ALT_WINSTA_DACL_MUTEX_NAME: &str = r"Local\goodfetch-alt-winsta-dacl-v1";
const ALT_WINSTA_DACL_LOCK_TIMEOUT_MS: u32 = 10_000;

/// RAII guard holding ownership of [`ALT_WINSTA_DACL_MUTEX_NAME`]; constructed
/// only after `WaitForSingleObject` grants ownership (`WAIT_OBJECT_0` or
/// `WAIT_ABANDONED`).
struct AltWinstaDaclLock(OwnedHandle);

impl AltWinstaDaclLock {
    fn acquire() -> Result<Self, ConfineError> {
        let name = to_wide_nul(OsStr::new(ALT_WINSTA_DACL_MUTEX_NAME));
        // SAFETY: `name` is NUL-terminated; creates or opens the session-local
        // named mutex with default security attributes and initial owner FALSE.
        let raw = unsafe { CreateMutexW(ptr::null(), FALSE, name.as_ptr()) };
        let handle = OwnedHandle::new(raw).map_err(|err| {
            ConfineError::Confine(format!(
                "CreateMutexW({ALT_WINSTA_DACL_MUTEX_NAME}) failed: {err}"
            ))
        })?;
        // SAFETY: `handle.raw()` is a live mutex handle. Both `WAIT_OBJECT_0`
        // and `WAIT_ABANDONED` grant ownership to this thread; the mutex only
        // serializes atomic kernel `SetSecurityInfo` DACL updates, so an
        // abandoned lock from a terminated sibling process leaves the station
        // DACL intact and must still be released on drop.
        let wait = unsafe { WaitForSingleObject(handle.raw(), ALT_WINSTA_DACL_LOCK_TIMEOUT_MS) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Ok(Self(handle))
        } else {
            Err(ConfineError::Confine(format!(
                "WaitForSingleObject({ALT_WINSTA_DACL_MUTEX_NAME}) failed with status 0x{wait:08x}: {}",
                io::Error::last_os_error()
            )))
        }
    }
}

impl Drop for AltWinstaDaclLock {
    fn drop(&mut self) {
        // SAFETY: this thread acquired ownership of `self.0` in `acquire`;
        // release before `OwnedHandle::drop` closes the handle.
        unsafe {
            let _ = ReleaseMutex(self.0.raw());
        }
    }
}

/// RAII guard for a handle to the logon session's alternate window station
/// (`Service-0x<LUID>$`) opened/created via `CreateWindowStationW`.
struct OwnedWindowStation(HWINSTA);

impl OwnedWindowStation {
    fn raw(&self) -> HWINSTA {
        self.0
    }
}

impl Drop for OwnedWindowStation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a handle to `Service-0x<LUID>$` returned by
            // `CreateWindowStationW` and owned by this guard; closed once here.
            unsafe {
                CloseWindowStation(self.0);
            }
        }
    }
}

/// RAII guard for an alternate desktop handle created via `CreateDesktopW`.
struct OwnedDesktop(HDESK);

impl OwnedDesktop {
    fn raw(&self) -> HDESK {
        self.0
    }
}

impl Drop for OwnedDesktop {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an alternate desktop created by
            // `CreateDesktopW` and owned exclusively by this guard.
            unsafe {
                CloseDesktop(self.0);
            }
        }
    }
}

/// RAII guard restoring the calling process's original window station handle
/// after temporarily switching to `Service-0x<LUID>$` for `CreateDesktopW`.
struct ProcessWindowStationRestore {
    orig: Option<HWINSTA>,
}

impl ProcessWindowStationRestore {
    fn restore(mut self) -> Result<(), ConfineError> {
        if let Some(orig) = self.orig.take() {
            // SAFETY: `orig` is the calling process's prior live borrowed
            // window station handle captured under `PROCESS_WINSTA_LOCK`.
            if unsafe { SetProcessWindowStation(orig) } == FALSE {
                return Err(ConfineError::Confine(format!(
                    "SetProcessWindowStation(restore) failed: {}",
                    io::Error::last_os_error()
                )));
            }
        }
        Ok(())
    }
}

impl Drop for ProcessWindowStationRestore {
    fn drop(&mut self) {
        if let Some(orig) = self.orig.take() {
            // SAFETY: restores the calling process's prior borrowed window
            // station handle on error or unwind while `PROCESS_WINSTA_LOCK` is
            // still held.
            unsafe {
                let _ = SetProcessWindowStation(orig);
            }
        }
    }
}

/// Queries the UTF-16 name (`UOI_NAME`) of a window station handle.
///
/// # Safety
///
/// `winsta` must be null or a valid, live Win32 `HWINSTA` handle for this call.
unsafe fn query_window_station_name(winsta: HWINSTA) -> Option<String> {
    if winsta.is_null() {
        return None;
    }
    let mut needed_bytes = 0_u32;
    // SAFETY: queries required byte length (`UOI_NAME`) for the live window
    // station handle; writes into stack `needed_bytes` without touching a buffer.
    unsafe {
        let _ =
            GetUserObjectInformationW(winsta, UOI_NAME, ptr::null_mut(), 0, &raw mut needed_bytes);
    }
    if needed_bytes == 0 {
        return None;
    }
    let word_cap = (needed_bytes as usize).div_ceil(size_of::<u16>());
    let mut buf = vec![0_u16; word_cap];
    let byte_cap = u32::try_from(buf.len().saturating_mul(size_of::<u16>())).ok()?;
    let mut actual_bytes = 0_u32;
    // SAFETY: `winsta` is a live window station handle; `buf` is 2-byte aligned
    // and `byte_cap` equals its byte length.
    let ok = unsafe {
        GetUserObjectInformationW(
            winsta,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            byte_cap,
            &raw mut actual_bytes,
        )
    };
    if ok == FALSE {
        return None;
    }
    let valid_words = ((actual_bytes as usize) / size_of::<u16>()).min(buf.len());
    let slice = &buf[..valid_words];
    let end = slice
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(slice.len());
    (end > 0).then(|| String::from_utf16_lossy(&slice[..end]))
}

pub(super) fn current_window_station_name() -> Option<String> {
    let _lock = PROCESS_WINSTA_LOCK.lock_if_live()?;
    // SAFETY: `GetProcessWindowStation` returns the calling process's current
    // borrowed window station handle (never closed via `CloseWindowStation`),
    // stabilized for the duration of `query_window_station_name` while
    // `PROCESS_WINSTA_LOCK` serializes `SetProcessWindowStation` transitions.
    let winsta = unsafe { GetProcessWindowStation() };
    // SAFETY: `winsta` is null or the live handle returned above and remains
    // valid until `_lock` releases.
    unsafe { query_window_station_name(winsta) }
}

/// Creates or opens the logon session's shared non-interactive alternate window
/// station (`Service-0x<LUID>$`), seeding a newly created station with a
/// read-only copy of `orig`'s DACL (matching Chromium's
/// `CreateAltWindowStation` so Chromium's LPAC/AppContainer GPU &
/// `NetworkService` keep their `S-1-15-2-1` / `WinSta0` ACEs even if Goodfetch
/// creates `Service-0x<LUID>$` first) and failing closed if its `UOI_NAME` is
/// missing or resolves to interactive `WinSta0`.
///
/// # Safety
///
/// `orig` must be a live, non-null Win32 `HWINSTA` handle for this call.
unsafe fn open_or_create_alt_window_station(
    orig: HWINSTA,
) -> Result<(OwnedWindowStation, String), ConfineError> {
    let mut orig_dacl: *mut ACL = ptr::null_mut();
    let mut orig_sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: caller guarantees `orig` is a live window station handle;
    // `sd_guard` frees `orig_sd` via `LocalFree`.
    let sd_err = unsafe {
        GetSecurityInfo(
            orig,
            SE_WINDOW_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut orig_dacl,
            ptr::null_mut(),
            &raw mut orig_sd,
        )
    };
    if sd_err != 0 || orig_sd.is_null() {
        return Err(ConfineError::Confine(format!(
            "GetSecurityInfo(process window station) failed: win32 error {sd_err}"
        )));
    }
    let sd_guard = LocalAllocGuard(orig_sd);
    let sa = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>())
            .expect("invariant: SECURITY_ATTRIBUTES size fits in u32"),
        lpSecurityDescriptor: orig_sd,
        bInheritHandle: FALSE,
    };

    // SAFETY: passing null name creates or opens the logon session's shared
    // non-interactive alternate window station (`Service-0x<LUID>$`), seeding a
    // newly created station with a read-only copy of `orig`'s DACL (`sa` /
    // `sd_guard` outlives the call) and requesting only desktop-creation,
    // attribute/enumeration, and DACL rights (omitting `WRITE_OWNER | DELETE`).
    let raw_winsta =
        unsafe { CreateWindowStationW(ptr::null(), 0, WINSTA_ALT_CREATE_ACCESS, &raw const sa) };
    drop(sd_guard);
    if raw_winsta.is_null() {
        return Err(ConfineError::Confine(format!(
            "CreateWindowStationW failed: {}",
            io::Error::last_os_error()
        )));
    }
    let winsta = OwnedWindowStation(raw_winsta);

    // SAFETY: `winsta.raw()` is a live handle to `Service-0x<LUID>$` owned by
    // `winsta`.
    let winsta_name = unsafe { query_window_station_name(winsta.raw()) }.ok_or_else(|| {
        ConfineError::Confine(
            "GetUserObjectInformationW(UOI_NAME) returned no name for alternate window station"
                .to_owned(),
        )
    })?;
    if winsta_name.eq_ignore_ascii_case("WinSta0") {
        return Err(ConfineError::Confine(
            "CreateWindowStationW returned WinSta0; refusing to mutate interactive window station"
                .to_owned(),
        ));
    }
    Ok((winsta, winsta_name))
}

struct AlternateDesktop<'a> {
    profile: &'a AppContainerProfile,
    lp_desktop_wide: Vec<u16>,
    winsta_dacl_granted: bool,
    // Drop order is significant: `Drop::drop` runs BEFORE struct fields drop,
    // revoking the per-instance `AppContainer` SID ACE from `winsta` while
    // `winsta` is still live. Fields then drop top-to-bottom: `desktop`
    // (`CloseDesktop`) before `winsta` (`CloseWindowStation`).
    desktop: OwnedDesktop,
    winsta: OwnedWindowStation,
}

impl<'a> AlternateDesktop<'a> {
    fn create_unique(profile: &'a AppContainerProfile) -> Result<Self, ConfineError> {
        let seq = INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("goodfetch_desk_{}_{seq}", std::process::id());
        let create_name_wide = to_wide_nul(OsStr::new(&name));
        let desktop_access = DESKTOP_READOBJECTS
            | DESKTOP_WRITEOBJECTS
            | DESKTOP_CREATEWINDOW
            | DESKTOP_CREATEMENU
            | DESKTOP_ENUMERATE;
        let desired_access = desktop_access | READ_CONTROL | WRITE_DAC;

        let (winsta, winsta_name, desktop) = {
            let _lock = PROCESS_WINSTA_LOCK.lock_if_live().ok_or_else(|| {
                ConfineError::Confine("process window station lock interrupted".to_owned())
            })?;
            // SAFETY: `GetProcessWindowStation` returns the calling process's
            // current borrowed window station handle (never closed).
            let orig = unsafe { GetProcessWindowStation() };
            if orig.is_null() {
                return Err(ConfineError::Confine(format!(
                    "GetProcessWindowStation failed: {}",
                    io::Error::last_os_error()
                )));
            }
            // SAFETY: `orig` is non-null and stabilized by `PROCESS_WINSTA_LOCK`.
            let (winsta, winsta_name) = unsafe { open_or_create_alt_window_station(orig)? };

            // SAFETY: `winsta.raw()` is a live handle to `Service-0x<LUID>$`
            // declared before `restore` so `restore` always restores `orig`
            // before `winsta` can close and before `_lock` releases.
            if unsafe { SetProcessWindowStation(winsta.raw()) } == FALSE {
                return Err(ConfineError::Confine(format!(
                    "SetProcessWindowStation(alternate) failed: {}",
                    io::Error::last_os_error()
                )));
            }
            let restore = ProcessWindowStationRestore { orig: Some(orig) };
            // SAFETY: `create_name_wide` is NUL-terminated and unqualified
            // (no `\`); creates a unique empty desktop on the logon session's
            // `Service-0x<LUID>$` window station under `PROCESS_WINSTA_LOCK`.
            let raw_desktop = unsafe {
                CreateDesktopW(
                    create_name_wide.as_ptr(),
                    ptr::null(),
                    ptr::null(),
                    0,
                    desired_access,
                    ptr::null(),
                )
            };
            let desktop_res = if raw_desktop.is_null() {
                Err(io::Error::last_os_error())
            } else {
                Ok(OwnedDesktop(raw_desktop))
            };
            restore.restore()?;
            let desktop = desktop_res
                .map_err(|err| ConfineError::Confine(format!("CreateDesktopW failed: {err}")))?;
            (winsta, winsta_name, desktop)
        };

        let lp_desktop_wide =
            to_wide_nul(OsStr::new(&format_lp_desktop(Some(&winsta_name), &name)));
        let mut alt_desktop = Self {
            profile,
            lp_desktop_wide,
            winsta_dacl_granted: false,
            desktop,
            winsta,
        };

        let winsta_granted = {
            let _dacl_lock = AltWinstaDaclLock::acquire()?;
            modify_handle_ace(
                alt_desktop.winsta.raw(),
                SE_WINDOW_OBJECT,
                profile.sid(),
                WINSTA_ALT_APPCONTAINER_ACCESS,
                GRANT_ACCESS,
            )?
        };
        alt_desktop.winsta_dacl_granted = winsta_granted;

        let _ = modify_handle_ace(
            alt_desktop.desktop.raw(),
            SE_WINDOW_OBJECT,
            profile.sid(),
            desktop_access,
            GRANT_ACCESS,
        )?;

        Ok(alt_desktop)
    }

    fn lp_desktop(&mut self) -> *mut u16 {
        self.lp_desktop_wide.as_mut_ptr()
    }
}

impl Drop for AlternateDesktop<'_> {
    fn drop(&mut self) {
        if self.winsta_dacl_granted
            && let Ok(_dacl_lock) = AltWinstaDaclLock::acquire()
        {
            // Revoke this instance's AppContainer SID ACE from the session's
            // shared `Service-0x<LUID>$` window station while `self.winsta` is
            // still live so parallel `plugin-shim` runs never leak SID ACEs
            // toward the 64 KiB ACL cap.
            let _ = modify_handle_ace(
                self.winsta.raw(),
                SE_WINDOW_OBJECT,
                self.profile.sid(),
                0,
                REVOKE_ACCESS,
            );
        }
    }
}

/// Applies one explicit ACE update on `handle`, returning `Ok(true)` when the
/// DACL was modified or `Ok(false)` when `handle` has a NULL (unrestricted)
/// DACL that must not be narrowed into a single-ACE DACL.
fn modify_handle_ace(
    handle: HANDLE,
    object_type: i32,
    sid: PSID,
    access: u32,
    mode: i32,
) -> Result<bool, ConfineError> {
    let mut old_dacl: *mut ACL = ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: reads existing DACL on the live handle.
    let err = unsafe {
        GetSecurityInfo(
            handle,
            object_type,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut old_dacl,
            ptr::null_mut(),
            &raw mut sd,
        )
    };
    if err != 0 {
        return Err(ConfineError::Confine(format!(
            "GetSecurityInfo failed: win32 error {err}"
        )));
    }
    if old_dacl.is_null() {
        // SAFETY: frees security descriptor allocated by `GetSecurityInfo`.
        // A NULL DACL already grants unrestricted access; passing it to
        // `SetEntriesInAclW` would replace it with a single-ACE DACL.
        unsafe {
            LocalFree(sd);
        }
        return Ok(false);
    }
    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: access,
        grfAccessMode: mode,
        grfInheritance: 0,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.cast(),
        },
    };
    let mut new_dacl: *mut ACL = ptr::null_mut();
    // SAFETY: builds updated ACL with one explicit entry for `sid`.
    let err = unsafe { SetEntriesInAclW(1, &raw const ea, old_dacl, &raw mut new_dacl) };
    if err != 0 {
        // SAFETY: frees security descriptor allocated by `GetSecurityInfo`.
        unsafe {
            LocalFree(sd);
        }
        return Err(ConfineError::Confine(format!(
            "SetEntriesInAclW failed: win32 error {err}"
        )));
    }
    // SAFETY: installs updated DACL on handle.
    let set_err = unsafe {
        SetSecurityInfo(
            handle,
            object_type,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            new_dacl,
            ptr::null_mut(),
        )
    };
    // SAFETY: frees ACL and security descriptor allocated by Win32.
    unsafe {
        LocalFree(new_dacl.cast());
        LocalFree(sd);
    }
    if set_err != 0 {
        return Err(ConfineError::Confine(format!(
            "SetSecurityInfo failed: win32 error {set_err}"
        )));
    }
    Ok(true)
}

/// Tracks every path granted an `AppContainer` ACE and revokes it on drop.
struct AclGrants<'a> {
    profile: &'a AppContainerProfile,
    paths: Vec<PathBuf>,
}

impl<'a> AclGrants<'a> {
    fn new(profile: &'a AppContainerProfile) -> Self {
        Self {
            profile,
            paths: Vec::new(),
        }
    }

    fn grant(&mut self, path: &Path, access: u32) -> Result<(), ConfineError> {
        if !path.exists() {
            return Ok(());
        }
        if !apply_path_ace(path, self.profile.sid(), access, GRANT_ACCESS)? {
            return Ok(());
        }
        let candidate_display = path.as_os_str().to_string_lossy();
        let candidate_norm = strip_windows_verbatim_prefix(&candidate_display);
        let already_tracked = self.paths.iter().any(|existing| {
            let existing_display = existing.as_os_str().to_string_lossy();
            strip_windows_verbatim_prefix(&existing_display)
                .eq_ignore_ascii_case(candidate_norm.as_ref())
        });
        if !already_tracked {
            self.paths.push(path.to_path_buf());
        }
        Ok(())
    }
}

impl Drop for AclGrants<'_> {
    fn drop(&mut self) {
        for path in self.paths.drain(..).rev() {
            let _ = apply_path_ace(&path, self.profile.sid(), 0, REVOKE_ACCESS);
        }
    }
}

/// Applies one explicit ACE to `old_dacl` via `SetEntriesInAclW`, returning the
/// newly allocated ACL pointer paired with an RAII guard that frees it.
///
/// # Safety
///
/// `old_dacl` must be a valid, non-null Win32 `ACL` pointer alive for this
/// call, and `ea.Trustee.ptstrName` must point to a valid SID alive for this
/// call.
unsafe fn apply_acl_entry(
    ea: &EXPLICIT_ACCESS_W,
    old_dacl: *mut ACL,
    label: &str,
    path: &Path,
) -> Result<(*mut ACL, LocalAllocGuard), ConfineError> {
    let mut new_dacl: *mut ACL = ptr::null_mut();
    // SAFETY: caller guarantees `old_dacl` is a live non-null Win32 `ACL` and
    // `ea` references a valid SID trustee; `guard` frees `new_dacl` via `LocalFree`.
    let err = unsafe { SetEntriesInAclW(1, ptr::from_ref(ea), old_dacl, &raw mut new_dacl) };
    if err != 0 {
        return Err(ConfineError::Confine(format!(
            "{label}({}) failed: win32 error {err}",
            path.display()
        )));
    }
    let guard = LocalAllocGuard(new_dacl.cast());
    Ok((new_dacl, guard))
}

/// Applies one explicit ACE update on `path`, returning `Ok(true)` when the
/// DACL was modified or `Ok(false)` when `path` has a NULL (unrestricted) DACL
/// that must not be narrowed into a single-ACE DACL.
fn apply_path_ace(path: &Path, sid: PSID, access: u32, mode: i32) -> Result<bool, ConfineError> {
    let mut wide = path_to_wide_nul(path);
    let mut old_dacl: *mut ACL = ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: reads existing DACL for the file or folder; `_sd_guard` frees `sd`
    // once `GetNamedSecurityInfoW` succeeds.
    let err = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut old_dacl,
            ptr::null_mut(),
            &raw mut sd,
        )
    };
    if err != 0 {
        return Err(ConfineError::Confine(format!(
            "GetNamedSecurityInfoW({}) failed: win32 error {err}",
            path.display()
        )));
    }
    let _sd_guard = LocalAllocGuard(sd);
    if old_dacl.is_null() {
        // A NULL DACL already grants unrestricted access; passing it to
        // `SetEntriesInAclW` would replace it with a single-ACE DACL (and
        // revoking on drop would leave an empty deny-all DACL).
        return Ok(false);
    }
    let is_dir = path.is_dir();
    let trustee = TRUSTEE_W {
        pMultipleTrustee: ptr::null_mut(),
        MultipleTrusteeOperation: 0,
        TrusteeForm: TRUSTEE_IS_SID,
        TrusteeType: TRUSTEE_IS_UNKNOWN,
        ptstrName: sid.cast(),
    };
    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: access,
        grfAccessMode: mode,
        grfInheritance: if is_dir {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            0
        },
        Trustee: trustee,
    };
    // SAFETY: `old_dacl` points inside `sd` (alive through `_sd_guard`), and
    // `sid` is a valid AppContainer SID.
    let (first_dacl, first_dacl_guard) =
        unsafe { apply_acl_entry(&ea, old_dacl, "SetEntriesInAclW", path)? };
    let (final_dacl, _final_dacl_guard) =
        if mode == GRANT_ACCESS && is_dir && (access & FILE_TRAVERSE) == 0 {
            let traverse_ea = EXPLICIT_ACCESS_W {
                grfAccessPermissions: FILE_TRAVERSE,
                grfAccessMode: GRANT_ACCESS,
                grfInheritance: SUB_CONTAINERS_ONLY_INHERIT,
                Trustee: trustee,
            };
            // SAFETY: `first_dacl` is alive through `first_dacl_guard`; chains a
            // container-only `FILE_TRAVERSE` ACE so child directories stay
            // traversable without granting `FILE_EXECUTE` on child files (W^X).
            let second = unsafe {
                apply_acl_entry(
                    &traverse_ea,
                    first_dacl,
                    "SetEntriesInAclW(FILE_TRAVERSE)",
                    path,
                )
            };
            drop(first_dacl_guard);
            second?
        } else {
            (first_dacl, first_dacl_guard)
        };
    // SAFETY: applies updated DACL (`final_dacl`, alive through
    // `_final_dacl_guard`) to the file or directory.
    let set_err = unsafe {
        SetNamedSecurityInfoW(
            wide.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            final_dacl,
            ptr::null_mut(),
        )
    };
    if set_err != 0 {
        return Err(ConfineError::Confine(format!(
            "SetNamedSecurityInfoW({}) failed: win32 error {set_err}",
            path.display()
        )));
    }
    Ok(true)
}

struct ConfinedJob {
    job: OwnedHandle,
    iocp: OwnedHandle,
}

impl ConfinedJob {
    fn new(limits: &Limits) -> Result<Self, ConfineError> {
        // SAFETY: anonymous Job Object.
        let raw_job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        let job = OwnedHandle::new(raw_job).map_err(ConfineError::Limits)?;

        // Extended limits: kill on close, memory, CPU time, active process count.
        // SAFETY: zero-initialized Win32 limit struct.
        let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let mut flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        ext.BasicLimitInformation.ActiveProcessLimit = limits.processes.max(1);
        if limits.memory > 0 {
            flags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            ext.JobMemoryLimit = usize::try_from(limits.memory).unwrap_or(usize::MAX);
        }
        if limits.cpu_time > 0 {
            flags |= JOB_OBJECT_LIMIT_JOB_TIME;
            ext.BasicLimitInformation.PerJobUserTimeLimit = cpu_time_to_100ns(limits.cpu_time);
        }
        ext.BasicLimitInformation.LimitFlags = flags;
        // SAFETY: sets extended limits on the newly created Job Object.
        let ok = unsafe {
            SetInformationJobObject(
                job.raw(),
                JobObjectExtendedLimitInformation,
                (&raw const ext).cast(),
                u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                    .expect("invariant: Win32 limit struct size fits in u32"),
            )
        };
        if ok == FALSE {
            return Err(ConfineError::Limits(io::Error::last_os_error()));
        }

        // UI restrictions: isolate clipboard, handles, desktop, display, atoms.
        let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
            UIRestrictionsClass: JOB_OBJECT_UILIMIT_HANDLES
                | JOB_OBJECT_UILIMIT_READCLIPBOARD
                | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
                | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
                | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
                | JOB_OBJECT_UILIMIT_GLOBALATOMS
                | JOB_OBJECT_UILIMIT_DESKTOP
                | JOB_OBJECT_UILIMIT_EXITWINDOWS,
        };
        // SAFETY: applies UI restrictions to the Job Object.
        let ok = unsafe {
            SetInformationJobObject(
                job.raw(),
                JobObjectBasicUIRestrictions,
                (&raw const ui).cast(),
                u32::try_from(size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>())
                    .expect("invariant: UI restriction struct size fits in u32"),
            )
        };
        if ok == FALSE {
            return Err(ConfineError::Limits(io::Error::last_os_error()));
        }

        // Associate an I/O Completion Port so we observe Job limit notifications.
        // SAFETY: creates a standalone completion port.
        let raw_iocp =
            unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1) };
        let iocp = OwnedHandle::new(raw_iocp).map_err(ConfineError::Limits)?;
        let assoc = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: COMPLETION_KEY as *mut core::ffi::c_void,
            CompletionPort: iocp.raw(),
        };
        // SAFETY: associates completion port with the Job Object.
        let ok = unsafe {
            SetInformationJobObject(
                job.raw(),
                JobObjectAssociateCompletionPortInformation,
                (&raw const assoc).cast(),
                u32::try_from(size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>())
                    .expect("invariant: completion-port struct size fits in u32"),
            )
        };
        if ok == FALSE {
            return Err(ConfineError::Limits(io::Error::last_os_error()));
        }
        Ok(Self { job, iocp })
    }

    fn assign(&self, process: HANDLE) -> Result<(), ConfineError> {
        // SAFETY: both handles are live.
        if unsafe { AssignProcessToJobObject(self.job.raw(), process) } == FALSE {
            return Err(ConfineError::Limits(io::Error::last_os_error()));
        }
        Ok(())
    }

    fn terminate(&self) {
        // SAFETY: terminates all remaining processes in the Job Object.
        unsafe {
            TerminateJobObject(self.job.raw(), 1);
        }
    }

    /// Sums open kernel `File` handles across every live process assigned to
    /// this Job Object (used to enforce `limits.open_files` on Windows without
    /// counting non-file OS handles such as events, keys, sections, or ALPC ports).
    fn total_file_handle_count(
        &self,
        primary_process: HANDLE,
        primary_pid: u32,
        file_type_index: u32,
    ) -> u32 {
        // Space for up to 64 PIDs in the job's process ID list.
        const MAX_PIDS: usize = 64;
        #[repr(C)]
        struct PidListBuffer {
            header: JOBOBJECT_BASIC_PROCESS_ID_LIST,
            extra: [usize; MAX_PIDS - 1],
        }
        // SAFETY: zero-initialized Win32 output buffer.
        let mut buf: PidListBuffer = unsafe { std::mem::zeroed() };
        let mut returned = 0_u32;
        // SAFETY: queries assigned process IDs from the live Job Object.
        let ok = unsafe {
            QueryInformationJobObject(
                self.job.raw(),
                JobObjectBasicProcessIdList,
                (&raw mut buf).cast(),
                u32::try_from(size_of::<PidListBuffer>())
                    .expect("invariant: PID buffer size fits in u32"),
                &raw mut returned,
            )
        };
        if ok == FALSE {
            // SAFETY: `primary_process` is the live primary child handle created
            // by `CreateProcessW` with `PROCESS_ALL_ACCESS`.
            return unsafe { count_file_handles(primary_process, file_type_index) }.unwrap_or(0);
        }
        let count = usize::try_from(buf.header.NumberOfProcessIdsInList)
            .unwrap_or(0)
            .min(MAX_PIDS);
        let mut total = 0_u32;
        for index in 0..count {
            let pid = if index == 0 {
                buf.header.ProcessIdList[0]
            } else {
                buf.extra[index - 1]
            };
            let Ok(pid) = u32::try_from(pid) else {
                continue;
            };
            let handles = if pid == primary_pid {
                // SAFETY: `primary_process` is the live primary child handle
                // owned by `run_confined` with full query access.
                unsafe { count_file_handles(primary_process, file_type_index) }
            } else {
                // SAFETY: opens an additional assigned process in this Job
                // Object with `PROCESS_QUERY_INFORMATION`, required by
                // `NtQueryInformationProcess(ProcessHandleInformation)`.
                let handle = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION, FALSE, pid) };
                OwnedHandle::new(handle).ok().and_then(|owned| {
                    // SAFETY: `owned.raw()` is a live process handle opened
                    // above with `PROCESS_QUERY_INFORMATION`.
                    unsafe { count_file_handles(owned.raw(), file_type_index) }
                })
            };
            if let Some(handles) = handles {
                total = total.saturating_add(handles);
            }
        }
        total
    }

    /// Polls the completion port for up to `timeout_ms` milliseconds.
    fn poll_notification(&self, timeout_ms: u32) -> Option<u32> {
        let mut msg_id = 0_u32;
        let mut key = 0_usize;
        let mut overlapped = ptr::null_mut();
        // SAFETY: polls completion port for Job Object messages.
        let ok = unsafe {
            GetQueuedCompletionStatus(
                self.iocp.raw(),
                &raw mut msg_id,
                &raw mut key,
                &raw mut overlapped,
                timeout_ms,
            )
        };
        if ok != FALSE && key == COMPLETION_KEY {
            Some(msg_id)
        } else {
            None
        }
    }
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationProcess(
        process_handle: HANDLE,
        process_information_class: u32,
        process_information: *mut core::ffi::c_void,
        process_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

const PROCESS_HANDLE_INFORMATION_CLASS: u32 = 51;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32.cast_signed();
const STATUS_BUFFER_TOO_SMALL: i32 = 0xC000_0023_u32.cast_signed();
const HANDLE_SNAPSHOT_INITIAL_BYTES: usize = 64 * 1024;
const HANDLE_SNAPSHOT_HEADROOM_BYTES: usize = 16 * 1024;
const HANDLE_SNAPSHOT_MAX_BYTES: usize = 16 * 1024 * 1024;
const HANDLE_SNAPSHOT_MAX_ATTEMPTS: usize = 10;

/// Fixed prefix of NT `PROCESS_HANDLE_SNAPSHOT_INFORMATION` (`ntpsapi.h`,
/// class `ProcessHandleInformation = 51`).
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcessHandleSnapshotHeader {
    number_of_handles: usize,
    reserved: usize,
}

/// Entry layout of NT `PROCESS_HANDLE_TABLE_ENTRY_INFO` (`ntpsapi.h`,
/// class `ProcessHandleInformation = 51`).
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcessHandleTableEntryInfo {
    handle_value: usize,
    handle_count: usize,
    pointer_count: usize,
    granted_access: u32,
    object_type_index: u32,
    handle_attributes: u32,
    reserved: u32,
}

const _: () = {
    assert!(size_of::<ProcessHandleSnapshotHeader>() == 2 * size_of::<usize>());
    assert!(align_of::<ProcessHandleSnapshotHeader>() == align_of::<usize>());
    assert!(
        size_of::<ProcessHandleTableEntryInfo>() == 3 * size_of::<usize>() + 4 * size_of::<u32>()
    );
    assert!(align_of::<ProcessHandleTableEntryInfo>() == align_of::<usize>());
    assert!(
        size_of::<ProcessHandleSnapshotHeader>()
            .is_multiple_of(align_of::<ProcessHandleTableEntryInfo>())
    );
};

struct ProcessHandleSnapshot {
    buf: Vec<usize>,
    entry_count: usize,
}

impl ProcessHandleSnapshot {
    fn entries(&self) -> &[ProcessHandleTableEntryInfo] {
        const HEADER_WORDS: usize = size_of::<ProcessHandleSnapshotHeader>() / size_of::<usize>();
        if self.entry_count == 0 {
            return &[];
        }
        // SAFETY: `self.buf` is pointer-aligned (`align_of::<usize>() ==
        // align_of::<ProcessHandleTableEntryInfo>()`), `HEADER_WORDS *
        // size_of::<usize>() == size_of::<ProcessHandleSnapshotHeader>()`, and
        // `query_process_handle_snapshot` verified that
        // `size_of::<ProcessHandleSnapshotHeader>() + self.entry_count *
        // size_of::<ProcessHandleTableEntryInfo>() <= self.buf.len() *
        // size_of::<usize>()`. All elements of `self.buf` are initialized and
        // immutable for the lifetime of `&self`.
        unsafe {
            let base = self
                .buf
                .as_ptr()
                .add(HEADER_WORDS)
                .cast::<ProcessHandleTableEntryInfo>();
            std::slice::from_raw_parts(base, self.entry_count)
        }
    }
}

/// Queries a live process handle snapshot via
/// `NtQueryInformationProcess(ProcessHandleInformation = 51)`.
///
/// # Safety
///
/// `process` must be a live Win32 process handle (or the `GetCurrentProcess()`
/// pseudo-handle) with `PROCESS_QUERY_INFORMATION` access.
unsafe fn query_process_handle_snapshot(process: HANDLE) -> Option<ProcessHandleSnapshot> {
    let mut byte_cap = HANDLE_SNAPSHOT_INITIAL_BYTES;
    for _ in 0..HANDLE_SNAPSHOT_MAX_ATTEMPTS {
        let word_len = byte_cap.div_ceil(size_of::<usize>());
        let actual_bytes = word_len.checked_mul(size_of::<usize>())?;
        if actual_bytes > HANDLE_SNAPSHOT_MAX_BYTES {
            return None;
        }
        let Ok(buf_bytes_u32) = u32::try_from(actual_bytes) else {
            return None;
        };
        let mut buf = vec![0_usize; word_len];
        let mut return_length = 0_u32;
        // SAFETY: caller guarantees `process` is a live process handle with
        // `PROCESS_QUERY_INFORMATION`; `buf` is pointer-aligned, writable for
        // `buf_bytes_u32` bytes, and `return_length` is a valid stack `u32`.
        let status = unsafe {
            NtQueryInformationProcess(
                process,
                PROCESS_HANDLE_INFORMATION_CLASS,
                buf.as_mut_ptr().cast(),
                buf_bytes_u32,
                &raw mut return_length,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH || status == STATUS_BUFFER_TOO_SMALL {
            let needed = return_length as usize;
            if needed > HANDLE_SNAPSHOT_MAX_BYTES {
                return None;
            }
            let next_bytes = if needed > actual_bytes {
                needed
                    .saturating_add(HANDLE_SNAPSHOT_HEADROOM_BYTES)
                    .min(HANDLE_SNAPSHOT_MAX_BYTES)
            } else {
                actual_bytes
                    .saturating_mul(2)
                    .min(HANDLE_SNAPSHOT_MAX_BYTES)
            };
            if next_bytes <= actual_bytes {
                return None;
            }
            byte_cap = next_bytes;
            continue;
        }
        if status < 0 {
            return None;
        }
        let valid_bytes = if return_length == 0 {
            actual_bytes
        } else {
            (return_length as usize).min(actual_bytes)
        };
        if valid_bytes < size_of::<ProcessHandleSnapshotHeader>() {
            return None;
        }
        // SAFETY: `buf` is pointer-aligned (`align_of::<usize>() ==
        // align_of::<ProcessHandleSnapshotHeader>()`), initialized, and
        // `valid_bytes >= size_of::<ProcessHandleSnapshotHeader>()`.
        let header = unsafe { buf.as_ptr().cast::<ProcessHandleSnapshotHeader>().read() };
        let max_entries = valid_bytes.saturating_sub(size_of::<ProcessHandleSnapshotHeader>())
            / size_of::<ProcessHandleTableEntryInfo>();
        let entry_count = header.number_of_handles.min(max_entries);
        return Some(ProcessHandleSnapshot { buf, entry_count });
    }
    None
}

static FILE_OBJECT_TYPE_INDEX: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

/// Learns the kernel `File` object type index once per process by opening
/// `\\.\NUL` on `GetCurrentProcess()` and inspecting its handle snapshot entry.
fn file_object_type_index() -> Result<u32, io::Error> {
    if let Some(&index) = FILE_OBJECT_TYPE_INDEX.get() {
        return Ok(index);
    }
    let nul_wide = to_wide_nul(OsStr::new(r"\\.\NUL"));
    // SAFETY: `nul_wide` is a NUL-terminated UTF-16 Win32 device-namespace path
    // (`\\.\NUL`); opening with access `0` obtains a kernel `File` handle with
    // minimal rights so we can read this OS boot's `File` `ObjectTypeIndex`.
    let raw = unsafe {
        CreateFileW(
            nul_wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    let nul_file = OwnedHandle::new(raw)?;
    let target_handle = nul_file.raw().addr();
    // SAFETY: `GetCurrentProcess()` returns the live pseudo-handle for this
    // process with full query rights; `nul_file` stays open across the query
    // so `target_handle` remains live and unique in the handle table.
    let snapshot = unsafe { query_process_handle_snapshot(GetCurrentProcess()) }.ok_or_else(
        || {
            io::Error::other(
                "NtQueryInformationProcess(ProcessHandleInformation) failed while resolving File ObjectTypeIndex",
            )
        },
    )?;
    let index = snapshot
        .entries()
        .iter()
        .find(|entry| entry.handle_value == target_handle)
        .map(|entry| entry.object_type_index)
        .ok_or_else(|| {
            io::Error::other("NUL device handle missing from ProcessHandleInformation snapshot")
        })?;
    drop(nul_file);
    let _ = FILE_OBJECT_TYPE_INDEX.set(index);
    Ok(index)
}

/// Counts open kernel `File` handles in `process`.
///
/// # Safety
///
/// `process` must be a live Win32 process handle with
/// `PROCESS_QUERY_INFORMATION` access.
unsafe fn count_file_handles(process: HANDLE, file_type_index: u32) -> Option<u32> {
    // SAFETY: caller guarantees `process` is a live handle with
    // `PROCESS_QUERY_INFORMATION` access.
    let snapshot = unsafe { query_process_handle_snapshot(process) }?;
    let count = snapshot
        .entries()
        .iter()
        .filter(|entry| entry.object_type_index == file_type_index)
        .count();
    Some(u32::try_from(count).unwrap_or(u32::MAX))
}

fn build_command_line(program: &Path, args: &[String]) -> Result<Vec<u16>, ConfineError> {
    let display = program.as_os_str().to_string_lossy();
    if display.contains('\0') {
        return Err(ConfineError::Start {
            step: "build_command_line",
            source: io::Error::new(io::ErrorKind::InvalidInput, "program contains NUL"),
        });
    }
    let stripped = strip_windows_verbatim_prefix(&display);
    let mut cmd = String::new();
    push_windows_arg(&mut cmd, &stripped);
    for arg in args {
        if arg.contains('\0') {
            return Err(ConfineError::Start {
                step: "build_command_line",
                source: io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL"),
            });
        }
        cmd.push(' ');
        push_windows_arg(&mut cmd, arg);
    }
    Ok(OsStr::new(&cmd)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect())
}

fn build_process_env_block(
    env: &[(&str, &str)],
    profile: &AppContainerProfile,
    folder: &Path,
) -> Result<Vec<u16>, ConfineError> {
    let baseline = build_env_baseline(profile, folder);
    build_windows_env_block(env, &baseline)
}

/// Quotes one Windows command-line argument per Microsoft C runtime parsing
/// rules.
fn push_windows_arg(out: &mut String, arg: &str) {
    let needs_quotes = arg.is_empty() || arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"'));
    if !needs_quotes {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0_usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..=(backslashes * 2) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(other);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
}

fn validated_inheritable_handle(handle: HANDLE) -> Option<HANDLE> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `GetFileType` queries the kernel handle type for a non-null,
    // non-invalid handle returned by `GetStdHandle`.
    let file_type = unsafe { GetFileType(handle) };
    let allowed_type = match file_type {
        FILE_TYPE_DISK | FILE_TYPE_PIPE => true,
        FILE_TYPE_CHAR => {
            let mut mode = 0_u32;
            // SAFETY: `GetConsoleMode` returns `FALSE` for non-console
            // character devices such as `NUL` (`Stdio::null()`), while
            // succeeding for console pseudo-handles that cannot appear in
            // `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
            unsafe { GetConsoleMode(handle, &raw mut mode) == FALSE }
        }
        _ => false,
    };
    if !allowed_type {
        return None;
    }
    // SAFETY: marks the validated standard handle inheritable so
    // `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` accepts it; rejects handles the OS
    // refuses to mark inheritable.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == FALSE {
        return None;
    }
    Some(handle)
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads inherited stdio handles for PROC_THREAD_ATTRIBUTE_HANDLE_LIST; does not write to stderr"
)]
fn inheritable_stdio() -> (HANDLE, HANDLE, HANDLE, Vec<HANDLE>) {
    // SAFETY: reads this process's standard handles.
    let (raw_in, raw_out, raw_err) = unsafe {
        (
            GetStdHandle(STD_INPUT_HANDLE),
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
        )
    };
    let stdin = validated_inheritable_handle(raw_in);
    let stdout = validated_inheritable_handle(raw_out);
    let stderr = validated_inheritable_handle(raw_err);
    let mut list = Vec::with_capacity(3);
    for handle in [stdin, stdout, stderr].into_iter().flatten() {
        if !list.contains(&handle) {
            list.push(handle);
        }
    }
    (
        stdin.unwrap_or(ptr::null_mut()),
        stdout.unwrap_or(ptr::null_mut()),
        stderr.unwrap_or(ptr::null_mut()),
        list,
    )
}

struct ProcThreadAttrs<'a> {
    buf: Vec<usize>,
    _borrowed: PhantomData<(&'a SECURITY_CAPABILITIES, &'a [HANDLE])>,
}

impl<'a> ProcThreadAttrs<'a> {
    fn new(
        caps: &'a SECURITY_CAPABILITIES,
        handle_list: &'a [HANDLE],
    ) -> Result<Self, ConfineError> {
        let attr_count = if handle_list.is_empty() { 1 } else { 2 };
        let mut attr_size = 0_usize;
        // SAFETY: queries required byte length for `attr_count` attributes;
        // Win32 writes the required size into `attr_size`.
        unsafe {
            InitializeProcThreadAttributeList(ptr::null_mut(), attr_count, 0, &raw mut attr_size);
        }
        if attr_size == 0 {
            return Err(ConfineError::Confine(format!(
                "InitializeProcThreadAttributeList(size query) failed: {}",
                io::Error::last_os_error()
            )));
        }
        let words = attr_size.div_ceil(size_of::<usize>());
        let mut buf = vec![0_usize; words];
        let list: LPPROC_THREAD_ATTRIBUTE_LIST = buf.as_mut_ptr().cast();
        // SAFETY: `buf` is pointer-aligned (`Vec<usize>`) and at least
        // `attr_size` bytes long; `list` points to its start and is destroyed
        // by `DeleteProcThreadAttributeList` in `Drop`.
        if unsafe { InitializeProcThreadAttributeList(list, attr_count, 0, &raw mut attr_size) }
            == FALSE
        {
            return Err(ConfineError::Confine(format!(
                "InitializeProcThreadAttributeList failed: {}",
                io::Error::last_os_error()
            )));
        }
        let mut attrs = Self {
            buf,
            _borrowed: PhantomData,
        };
        // SAFETY: `caps` is borrowed for `'a`, outliving `attrs` (and thus
        // `CreateProcessW`), and `attrs.list_ptr()` is an initialized attribute
        // list.
        if unsafe {
            UpdateProcThreadAttribute(
                attrs.list_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                ptr::from_ref(caps).cast(),
                size_of::<SECURITY_CAPABILITIES>(),
                ptr::null_mut(),
                ptr::null(),
            )
        } == FALSE
        {
            return Err(ConfineError::Confine(format!(
                "UpdateProcThreadAttribute(SECURITY_CAPABILITIES) failed: {}",
                io::Error::last_os_error()
            )));
        }
        if !handle_list.is_empty() {
            // SAFETY: `handle_list` is borrowed for `'a`, outliving `attrs`
            // (and thus `CreateProcessW`), and holds only validated inheritable
            // handles.
            if unsafe {
                UpdateProcThreadAttribute(
                    attrs.list_ptr(),
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    handle_list.as_ptr().cast(),
                    std::mem::size_of_val(handle_list),
                    ptr::null_mut(),
                    ptr::null(),
                )
            } == FALSE
            {
                return Err(ConfineError::Confine(format!(
                    "UpdateProcThreadAttribute(HANDLE_LIST) failed: {}",
                    io::Error::last_os_error()
                )));
            }
        }
        Ok(attrs)
    }

    fn list_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buf.as_mut_ptr().cast()
    }
}

impl Drop for ProcThreadAttrs<'_> {
    fn drop(&mut self) {
        // SAFETY: paired with `InitializeProcThreadAttributeList` on `self.buf`.
        unsafe {
            DeleteProcThreadAttributeList(self.list_ptr());
        }
    }
}

fn internet_client_capability(sid_buf: &mut [u32; 17]) -> Result<SID_AND_ATTRIBUTES, ConfineError> {
    let mut sid_len = u32::try_from(std::mem::size_of_val(sid_buf))
        .expect("invariant: SID buffer byte length fits in u32");
    // SAFETY: `sid_buf` is 4-byte aligned (`[u32; 17]`, 68 bytes) matching
    // Win32 `struct _SID`; fills it with the well-known `internetClient`
    // AppContainer capability SID (`S-1-15-3-1`).
    let ok = unsafe {
        CreateWellKnownSid(
            WinCapabilityInternetClientSid,
            ptr::null_mut(),
            sid_buf.as_mut_ptr().cast(),
            &raw mut sid_len,
        )
    };
    if ok == FALSE {
        return Err(ConfineError::Confine(format!(
            "CreateWellKnownSid(WinCapabilityInternetClientSid) failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(SID_AND_ATTRIBUTES {
        Sid: sid_buf.as_mut_ptr().cast(),
        Attributes: SE_GROUP_ENABLED.cast_unsigned(),
    })
}

fn spawn_suspended_child(
    spec: &ProcessSpec<'_>,
    folder: &Path,
    profile: &AppContainerProfile,
    desktop: &mut AlternateDesktop<'_>,
) -> Result<(OwnedHandle, OwnedHandle, u32), ConfineError> {
    let use_internet_cap = matches!(
        spec.policy.network_level,
        NetworkLevel::ProxyTcp | NetworkLevel::Direct
    );
    let mut internet_client_sid_buf = [0_u32; 17];
    let mut cap_attr = if use_internet_cap {
        internet_client_capability(&mut internet_client_sid_buf)?
    } else {
        SID_AND_ATTRIBUTES {
            Sid: ptr::null_mut(),
            Attributes: 0,
        }
    };
    let caps = SECURITY_CAPABILITIES {
        AppContainerSid: profile.sid(),
        Capabilities: if use_internet_cap {
            &raw mut cap_attr
        } else {
            ptr::null_mut()
        },
        CapabilityCount: u32::from(use_internet_cap),
        Reserved: 0,
    };

    let (stdin, stdout, stderr, handle_list) = inheritable_stdio();
    let mut attrs = ProcThreadAttrs::new(&caps, &handle_list)?;

    // SAFETY: zero-initialized `STARTUPINFOEXW` populated below.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>())
        .expect("invariant: STARTUPINFOEXW size fits in u32");
    if !handle_list.is_empty() {
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = stdin;
        startup.StartupInfo.hStdOutput = stdout;
        startup.StartupInfo.hStdError = stderr;
    }
    startup.StartupInfo.lpDesktop = desktop.lp_desktop();
    startup.lpAttributeList = attrs.list_ptr();

    let app_wide = path_to_wide_nul(spec.program);
    let mut cmd_wide = build_command_line(spec.program, spec.args)?;
    let dir_wide = path_to_wide_nul(folder);
    let env_block = build_process_env_block(spec.env, profile, folder)?;

    // SAFETY: zero-initialized `PROCESS_INFORMATION` populated by OS.
    let mut proc_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let inherit = if handle_list.is_empty() { FALSE } else { TRUE };
    let flags = CREATE_SUSPENDED
        | EXTENDED_STARTUPINFO_PRESENT
        | CREATE_UNICODE_ENVIRONMENT
        | DETACHED_PROCESS;
    // SAFETY: all wide buffers (`app_wide`, `cmd_wide`, `dir_wide`),
    // `env_block`, `startup`, `attrs`, `caps`, `cap_attr`,
    // `internet_client_sid_buf`, `handle_list`, and `desktop.lp_desktop()`
    // outlive `CreateProcessW`. Passing `(&raw const startup).cast()` retains
    // pointer provenance over the full `STARTUPINFOEXW` struct when
    // `EXTENDED_STARTUPINFO_PRESENT` is set. With
    // `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`, the kernel
    // (`NtCreateLowBoxToken`) derives a 1st-generation LowBox AppContainer
    // token directly from the caller's token, stripping admin privileges and
    // setting Low IL + `TokenIsAppContainer=1`.
    let created = unsafe {
        CreateProcessW(
            app_wide.as_ptr(),
            cmd_wide.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            inherit,
            flags,
            env_block.as_ptr().cast(),
            dir_wide.as_ptr(),
            (&raw const startup).cast(),
            &raw mut proc_info,
        )
    };
    if created == FALSE {
        let error = io::Error::last_os_error();
        if error
            .raw_os_error()
            .is_some_and(is_smart_app_control_os_error)
        {
            return Err(ConfineError::BlockedBySmartAppControl(
                spec.program.to_path_buf(),
            ));
        }
        return Err(ConfineError::Start {
            step: "CreateProcessW",
            source: error,
        });
    }
    let child_process =
        OwnedHandle::new(proc_info.hProcess).map_err(|source| ConfineError::Start {
            step: "OwnedHandle(hProcess)",
            source,
        })?;
    let child_thread =
        OwnedHandle::new(proc_info.hThread).map_err(|source| ConfineError::Start {
            step: "OwnedHandle(hThread)",
            source,
        })?;
    Ok((child_process, child_thread, proc_info.dwProcessId))
}

#[derive(Clone, Copy)]
struct OpenFilesMonitor {
    limit: u32,
    file_type_index: u32,
}

fn wait_for_confined_child(
    job: &ConfinedJob,
    child_process: &OwnedHandle,
    primary_pid: u32,
    open_files: Option<OpenFilesMonitor>,
) -> Option<PluginResourceLimit> {
    loop {
        if let Some(msg) = job.poll_notification(POLL_TIMEOUT_MS) {
            match handle_job_notification(msg, || job.poll_notification(0)) {
                JobNotificationAction::LimitExceeded(limit) => {
                    job.terminate();
                    return Some(limit);
                }
                JobNotificationAction::JobEnded => return None,
                JobNotificationAction::Continue => {}
            }
        }
        if let Some(monitor) = open_files
            && job.total_file_handle_count(
                child_process.raw(),
                primary_pid,
                monitor.file_type_index,
            ) >= monitor.limit
        {
            job.terminate();
            return Some(PluginResourceLimit::OpenFiles);
        }
        // SAFETY: non-blocking check whether the primary child exited.
        if unsafe { WaitForSingleObject(child_process.raw(), 0) } == WAIT_OBJECT_0 {
            return drain_job_limit_notification(|| job.poll_notification(0));
        }
    }
}

/// Confines and runs `spec` under a Windows `AppContainer` `LowBox` token,
/// alternate desktop, minimal NTFS ACLs, and Job Object.
pub(super) fn run_confined(spec: &ProcessSpec<'_>) -> Result<i32, ConfineError> {
    let folder = std::fs::canonicalize(spec.folder).map_err(ConfineError::Folder)?;
    let open_files = (spec.policy.limits.open_files > 0)
        .then(|| {
            file_object_type_index().map(|file_type_index| OpenFilesMonitor {
                limit: spec.policy.limits.open_files,
                file_type_index,
            })
        })
        .transpose()
        .map_err(ConfineError::Limits)?;

    let profile = match spec.broker_grant {
        Some(grant) => AppContainerProfile::create_named(&grant.app_container_name)?,
        None => AppContainerProfile::create_unique()?,
    };
    let mut grants = AclGrants::new(&profile);
    for path in &spec.policy.reads {
        grants.grant(path, FILE_GENERIC_READ)?;
    }
    for path in &spec.policy.executables {
        grants.grant(path, FILE_GENERIC_READ | FILE_GENERIC_EXECUTE)?;
    }
    for path in &spec.policy.writes {
        grants.grant(path, FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)?;
    }
    grants.grant(spec.program, FILE_GENERIC_READ | FILE_GENERIC_EXECUTE)?;
    grants.grant(&folder, FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)?;

    let mut desktop = AlternateDesktop::create_unique(&profile)?;
    let job = ConfinedJob::new(&spec.policy.limits)?;

    // When `broker_grant` names a live broker pipe, register the refusing
    // persistent WFP filters BEFORE creating or starting the confined child
    // (ADR 0033, issue 879). The guard releases the filters on drop once the
    // Job Object has terminated and drained.
    let broker_session = match spec.broker_grant {
        Some(grant) if grant.pipe_name.is_some() => Some(BrokerLease::prepare(
            grant,
            spec.policy.network_level,
            job.job.raw() as usize as u64,
        )?),
        _ => None,
    };

    let (child_process, child_thread, primary_pid) =
        spawn_suspended_child(spec, &folder, &profile, &mut desktop)?;

    if let Err(error) = job.assign(child_process.raw()) {
        // SAFETY: terminates the suspended process if Job assignment failed.
        unsafe {
            windows_sys::Win32::System::Threading::TerminateProcess(child_process.raw(), 1);
        }
        return Err(error);
    }
    // SAFETY: resumes the confined child's main thread now that it is inside
    // its Job Object.
    if unsafe { ResumeThread(child_thread.raw()) } == u32::MAX {
        let source = io::Error::last_os_error();
        job.terminate();
        return Err(ConfineError::Start {
            step: "ResumeThread",
            source,
        });
    }
    drop(child_thread);

    if let Some(limit) = wait_for_confined_child(&job, &child_process, primary_pid, open_files) {
        job.terminate();
        drop(broker_session);
        return Err(ConfineError::LimitExceeded(limit));
    }

    let mut exit_code = 0_u32;
    // SAFETY: reads exit code of the exited child process.
    if unsafe { GetExitCodeProcess(child_process.raw(), &raw mut exit_code) } == FALSE {
        let source = io::Error::last_os_error();
        job.terminate();
        drop(broker_session);
        return Err(ConfineError::Start {
            step: "GetExitCodeProcess",
            source,
        });
    }
    job.terminate();
    drop(broker_session);
    #[expect(
        clippy::cast_possible_wrap,
        reason = "Windows process exit codes are 32-bit values carried as i32 in std::process::exit"
    )]
    Ok(exit_code as i32)
}

/// Active named-pipe session with `goodfetch-filter-broker` that prepares
/// persistent WFP filters before child start and releases them on drop once
/// the Job Object is empty.
struct BrokerLease {
    writer: std::fs::File,
    reader: std::io::BufReader<std::fs::File>,
    instance_id: String,
}

impl BrokerLease {
    fn prepare(
        grant: &FilterBrokerGrant,
        network_level: NetworkLevel,
        job_handle: u64,
    ) -> Result<Self, ConfineError> {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::windows::io::FromRawHandle as _;

        let Some(attestation) = &grant.attestation else {
            return Err(ConfineError::Unavailable(
                "filter broker requires a Goodfetch release provenance attestation".to_owned(),
            ));
        };
        let pipe_name = grant.pipe_name.as_deref().unwrap_or(DEFAULT_PIPE_NAME);
        let wide = to_wide_nul(OsStr::new(pipe_name));
        // SAFETY: opens the broker's named pipe for read/write IPC.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(ConfineError::Unavailable(format!(
                "cannot connect to filter broker pipe `{pipe_name}`: {}",
                io::Error::last_os_error()
            )));
        }
        // SAFETY: `handle` is an exclusive valid Win32 file handle.
        let mut writer = unsafe { std::fs::File::from_raw_handle(handle.cast()) };
        let read_half = writer
            .try_clone()
            .map_err(|error| ConfineError::Unavailable(error.to_string()))?;
        let mut reader = BufReader::new(read_half);
        let seq = INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let instance_id = format!("inst-{}-{seq}", std::process::id());
        let auth = BrokerRequest::Authenticate {
            engine_id: format!("shim-{}-{seq}", std::process::id()),
            attestation: attestation.clone(),
        };
        let line = serde_json::to_string(&auth)
            .map_err(|error| ConfineError::Confine(error.to_string()))?;
        writeln!(writer, "{line}").map_err(|error| ConfineError::Unavailable(error.to_string()))?;
        let mut reply_line = String::new();
        reader
            .read_line(&mut reply_line)
            .map_err(|error| ConfineError::Unavailable(error.to_string()))?;
        match serde_json::from_str::<BrokerResponse>(&reply_line) {
            Ok(BrokerResponse::Authenticated { .. }) => {}
            Ok(BrokerResponse::Error { code, message }) => {
                return Err(ConfineError::Unavailable(format!(
                    "filter broker refused authentication ({code}): {message}"
                )));
            }
            _ => {
                return Err(ConfineError::Unavailable(
                    "filter broker returned unexpected authentication reply".to_owned(),
                ));
            }
        }
        let prep = BrokerRequest::PrepareInstance {
            instance_id: instance_id.clone(),
            app_container_name: grant.app_container_name.clone(),
            job_handle,
            network_level,
            proxy_port: grant.proxy_port,
            allowed_destinations: grant.allowed_destinations.clone(),
        };
        let line = serde_json::to_string(&prep)
            .map_err(|error| ConfineError::Confine(error.to_string()))?;
        writeln!(writer, "{line}").map_err(|error| ConfineError::Unavailable(error.to_string()))?;
        reply_line.clear();
        reader
            .read_line(&mut reply_line)
            .map_err(|error| ConfineError::Unavailable(error.to_string()))?;
        match serde_json::from_str::<BrokerResponse>(&reply_line) {
            Ok(BrokerResponse::Prepared { .. }) => Ok(Self {
                writer,
                reader,
                instance_id,
            }),
            Ok(BrokerResponse::Error { code, message }) => Err(ConfineError::Unavailable(format!(
                "filter broker refused instance filters ({code}): {message}"
            ))),
            _ => Err(ConfineError::Unavailable(
                "filter broker returned unexpected prepare reply".to_owned(),
            )),
        }
    }
}

impl Drop for BrokerLease {
    fn drop(&mut self) {
        use std::io::{BufRead as _, Write as _};

        let req = BrokerRequest::ReleaseInstance {
            instance_id: self.instance_id.clone(),
        };
        if let Ok(line) = serde_json::to_string(&req)
            && writeln!(self.writer, "{line}").is_ok()
        {
            let mut reply = String::new();
            let _ = self.reader.read_line(&mut reply);
        }
    }
}

/// Checks whether the current process is executing inside an `AppContainer`
/// (`TokenIsAppContainer != 0`).
pub(super) fn is_current_process_appcontainer() -> bool {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: opens calling process token for query.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == FALSE {
        return false;
    }
    let Ok(token) = OwnedHandle::new(token) else {
        return false;
    };
    let mut is_appcontainer = 0_u32;
    let mut returned = 0_u32;
    // SAFETY: queries `TokenIsAppContainer` (`u32`) from the process token.
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenIsAppContainer,
            (&raw mut is_appcontainer).cast(),
            u32::try_from(size_of::<u32>()).expect("invariant: u32 size fits in u32"),
            &raw mut returned,
        )
    };
    ok != FALSE && is_appcontainer != 0
}

/// Probes whether this Windows host can create and delete an `AppContainer`
/// profile (called once at startup by `windows::host::read`).
pub(super) fn probe_appcontainer() -> bool {
    AppContainerProfile::create_unique().is_ok()
}

/// Probes whether `goodfetch-filter-broker`'s named pipe is currently serving
/// (called once at startup by `windows::host::read`, issue 879).
pub(super) fn probe_filter_broker() -> bool {
    let wide = to_wide_nul(OsStr::new(DEFAULT_PIPE_NAME));
    // SAFETY: non-destructive existence/availability probe of the broker pipe.
    unsafe { WaitNamedPipeW(wide.as_ptr(), 100) != FALSE }
}
