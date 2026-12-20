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
    PSECURITY_DESCRIPTOR, PSID, SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT, SUB_CONTAINERS_ONLY_INHERIT, TOKEN_QUERY,
    TokenIsAppContainer, WinCapabilityInternetClientSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_TRAVERSE, FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType, OPEN_EXISTING,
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
    CloseDesktop, CreateDesktopW, DESKTOP_CREATEMENU, DESKTOP_CREATEWINDOW, DESKTOP_ENUMERATE,
    DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS, GetProcessWindowStation, GetUserObjectInformationW,
    HDESK, HWINSTA, UOI_NAME,
};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemWindowsDirectoryW, GetWindowsDirectoryW,
};
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO, SE_GROUP_ENABLED,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateMutexW, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, GetProcessHandleCount, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcess, OpenProcessToken, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, ReleaseMutex, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};

use super::broker::{BrokerRequest, BrokerResponse, DEFAULT_PIPE_NAME};
use super::{
    ConfineError, FilterBrokerGrant, ProcessSpec, WindowsEnvBaseline, build_windows_env_block,
    classify_job_notification, cpu_time_to_100ns, format_lp_desktop,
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
            // (`GetNamedSecurityInfoW`, `SetEntriesInAclW`, or
            // `ConvertSidToStringSidW`) and is freed once here.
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

/// Window-station read/enumeration access rights (`WinUser.h`) granted
/// best-effort to the `AppContainer` SID so process initialization can open
/// the alternate desktop without granting clipboard, screen, atom, or desktop
/// creation access.
const WINSTA_ENUMDESKTOPS: u32 = 0x0001;
const WINSTA_READATTRIBUTES: u32 = 0x0002;
const WINSTA_ENUMERATE: u32 = 0x0100;
const WINSTA_APPCONTAINER_READ_ENUM: u32 =
    WINSTA_ENUMDESKTOPS | WINSTA_READATTRIBUTES | WINSTA_ENUMERATE;

/// Session-local named mutex serializing read-modify-write DACL edits on the
/// shared process window station across concurrent `plugin-shim` launches.
const WINSTA_DACL_MUTEX_NAME: &str = r"Local\GoodfetchWinStaDaclLock";
const WINSTA_DACL_LOCK_TIMEOUT_MS: u32 = 5_000;

/// RAII guard holding ownership of [`WINSTA_DACL_MUTEX_NAME`]; constructed only
/// after `WaitForSingleObject` grants ownership (`WAIT_OBJECT_0` or
/// `WAIT_ABANDONED`).
struct WinStaDaclLock(OwnedHandle);

impl WinStaDaclLock {
    fn acquire() -> Option<Self> {
        let name = to_wide_nul(OsStr::new(WINSTA_DACL_MUTEX_NAME));
        // SAFETY: `name` is NUL-terminated; creates or opens the session-local
        // named mutex with default security attributes and initial owner FALSE.
        let raw = unsafe { CreateMutexW(ptr::null(), FALSE, name.as_ptr()) };
        let handle = OwnedHandle::new(raw).ok()?;
        // SAFETY: `handle.raw()` is a live mutex handle; both `WAIT_OBJECT_0`
        // and `WAIT_ABANDONED` grant mutex ownership to this thread.
        let wait = unsafe { WaitForSingleObject(handle.raw(), WINSTA_DACL_LOCK_TIMEOUT_MS) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Some(Self(handle))
        } else {
            None
        }
    }
}

impl Drop for WinStaDaclLock {
    fn drop(&mut self) {
        // SAFETY: this thread acquired `self.0` in `acquire`; release before
        // `OwnedHandle::drop` closes the handle.
        unsafe {
            let _ = ReleaseMutex(self.0.raw());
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
    // SAFETY: `winsta` is the calling process's live window station handle;
    // `buf` is 2-byte aligned and `byte_cap` equals its byte length.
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

struct AlternateDesktop<'a> {
    profile: &'a AppContainerProfile,
    lp_desktop_wide: Vec<u16>,
    handle: HDESK,
    winsta_granted: Option<HWINSTA>,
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
        let desired_access = desktop_access | 0x000F_0000; // STANDARD_RIGHTS_REQUIRED
        // SAFETY: `create_name_wide` is NUL-terminated and unqualified (no `\`);
        // creates an empty non-interactive desktop on the current window station.
        let handle = unsafe {
            CreateDesktopW(
                create_name_wide.as_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                desired_access,
                ptr::null(),
            )
        };
        if handle.is_null() {
            return Err(ConfineError::Confine(format!(
                "CreateDesktopW failed: {}",
                io::Error::last_os_error()
            )));
        }
        let mut desktop = Self {
            profile,
            lp_desktop_wide: create_name_wide,
            handle,
            winsta_granted: None,
        };
        let _ = modify_handle_ace(
            handle,
            SE_WINDOW_OBJECT,
            profile.sid(),
            desktop_access,
            GRANT_ACCESS,
        )?;
        // SAFETY: `GetProcessWindowStation` returns the calling process's
        // current window station handle, which must never be closed via
        // `CloseWindowStation`.
        let winsta = unsafe { GetProcessWindowStation() };
        // SAFETY: `winsta` is either null or the calling process's live window
        // station handle returned by `GetProcessWindowStation` above.
        let winsta_name = unsafe { query_window_station_name(winsta) };
        desktop.lp_desktop_wide = to_wide_nul(OsStr::new(&format_lp_desktop(
            winsta_name.as_deref(),
            &name,
        )));
        if !winsta.is_null()
            && let Some(_guard) = WinStaDaclLock::acquire()
            && matches!(
                modify_handle_ace(
                    winsta,
                    SE_WINDOW_OBJECT,
                    profile.sid(),
                    WINSTA_APPCONTAINER_READ_ENUM,
                    GRANT_ACCESS,
                ),
                Ok(true)
            )
        {
            desktop.winsta_granted = Some(winsta);
        }
        Ok(desktop)
    }

    fn lp_desktop(&mut self) -> *mut u16 {
        self.lp_desktop_wide.as_mut_ptr()
    }
}

impl Drop for AlternateDesktop<'_> {
    fn drop(&mut self) {
        if let Some(winsta) = self.winsta_granted
            && let Some(_guard) = WinStaDaclLock::acquire()
        {
            // Revoke the temporary per-instance AppContainer ACE from the
            // process window station without closing the window station handle.
            let _ = modify_handle_ace(
                winsta,
                SE_WINDOW_OBJECT,
                self.profile.sid(),
                0,
                REVOKE_ACCESS,
            );
        }
        if !self.handle.is_null() {
            // SAFETY: closes the alternate desktop handle we created.
            unsafe {
                CloseDesktop(self.handle);
            }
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

    /// Sums the OS handle counts across every live process assigned to this
    /// Job Object (used to enforce `limits.open_files` on Windows).
    fn total_handle_count(&self) -> u32 {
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
            return 0;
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
            // SAFETY: opens process for handle-count query only.
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
            if let Ok(owned) = OwnedHandle::new(handle) {
                let mut handles = 0_u32;
                // SAFETY: reads process handle count into local `u32`.
                if unsafe { GetProcessHandleCount(owned.raw(), &raw mut handles) } != FALSE {
                    total = total.saturating_add(handles);
                }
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
) -> Result<(OwnedHandle, OwnedHandle), ConfineError> {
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
        | CREATE_NO_WINDOW;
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
    Ok((child_process, child_thread))
}

fn wait_for_confined_child(
    job: &ConfinedJob,
    child_process: &OwnedHandle,
    open_files_limit: u32,
) -> Option<PluginResourceLimit> {
    loop {
        if let Some(msg) = job.poll_notification(POLL_TIMEOUT_MS) {
            if let Some(limit) = classify_job_notification(msg) {
                job.terminate();
                return Some(limit);
            }
            if msg == JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO {
                return None;
            }
        }
        if open_files_limit > 0 && job.total_handle_count() >= open_files_limit {
            job.terminate();
            return Some(PluginResourceLimit::OpenFiles);
        }
        // SAFETY: non-blocking check whether the primary child exited.
        if unsafe { WaitForSingleObject(child_process.raw(), 0) } == WAIT_OBJECT_0 {
            while let Some(msg) = job.poll_notification(0) {
                if let Some(limit) = classify_job_notification(msg) {
                    return Some(limit);
                }
            }
            return None;
        }
    }
}

/// Confines and runs `spec` under a Windows `AppContainer` `LowBox` token,
/// alternate desktop, minimal NTFS ACLs, and Job Object.
pub(super) fn run_confined(spec: &ProcessSpec<'_>) -> Result<i32, ConfineError> {
    let folder = std::fs::canonicalize(spec.folder).map_err(ConfineError::Folder)?;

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

    let (child_process, child_thread) =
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

    if let Some(limit) =
        wait_for_confined_child(&job, &child_process, spec.policy.limits.open_files)
    {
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
