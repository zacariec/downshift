use ps_core::state::compute_boot_stamp;
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, HANDLE, HLOCAL, WAIT_ABANDONED,
    WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenUser, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::LibraryLoader::{
    SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenProcessToken, ReleaseMutex, WaitForSingleObject,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub fn harden_dll_search_path() {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
}

pub fn system32_dir() -> PathBuf {
    if let Some(root) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR")) {
        PathBuf::from(root).join("System32")
    } else {
        PathBuf::from(r"C:\Windows\System32")
    }
}

pub fn boot_stamp() -> i64 {
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let uptime_secs = unsafe { GetTickCount64() } / 1000;
    compute_boot_stamp(unix_secs, uptime_secs)
}

pub fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

pub fn current_user_sid() -> io::Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e.to_string()))?;
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        let mut buf = vec![0u8; needed.max(64) as usize];
        let res = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut _),
            buf.len() as u32,
            &mut needed,
        );
        let _ = CloseHandle(token);
        res.map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;

        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_ptr = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid_ptr)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        let sid = sid_ptr
            .to_string()
            .unwrap_or_else(|_| "unknown-sid".to_string());
        let _ = LocalFree(Some(HLOCAL(sid_ptr.0 as *mut _)));
        Ok(sid)
    }
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
    owned: bool,
}

impl SingleInstanceGuard {
    pub fn acquire(smoke: bool, wait_for_elevation: bool) -> io::Result<Option<Self>> {
        let sid = current_user_sid()?;
        let name = if smoke {
            format!(r"Local\Downshift.{sid}.smoke")
        } else {
            format!(r"Local\Downshift.{sid}")
        };
        let wide = to_wide(&name);
        unsafe {
            let handle = CreateMutexW(None, false, PCWSTR(wide.as_ptr()))
                .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
            let existed = GetLastError() == ERROR_ALREADY_EXISTS;
            let timeout_ms = if wait_for_elevation { 12_000 } else { 0 };
            let wait = WaitForSingleObject(handle, timeout_ms);
            if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
                Ok(Some(Self {
                    handle,
                    owned: true,
                }))
            } else {
                let _ = CloseHandle(handle);
                let _ = existed;
                Ok(None)
            }
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            if self.owned {
                let _ = ReleaseMutex(self.handle);
            }
            let _ = CloseHandle(self.handle);
        }
    }
}

pub fn relaunch_elevated() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let verb = to_wide("runas");
    let file = to_wide(&exe.to_string_lossy());
    let params = to_wide("--elevated");
    let dir = to_wide(&system32_dir().to_string_lossy());
    unsafe {
        let inst = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(params.as_ptr()),
            PCWSTR(dir.as_ptr()),
            SW_SHOWNORMAL,
        );
        let code = inst.0 as isize;
        if code <= 32 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(1223) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Administrator request cancelled. Still in view-only mode.",
                ));
            }
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("Windows did not launch the administrator session (code {code})."),
            ));
        }
    }
    Ok(())
}

/// Instant, read-only check of whether the per-SID Scheduled Task from `Install-AutoStart.ps1` exists.
pub fn is_logon_task_installed() -> bool {
    let Ok(sid) = current_user_sid() else {
        return false;
    };
    let subkey = format!(
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Schedule\TaskCache\Tree\Downshift-{sid}"
    );
    let wide = to_wide(&subkey);
    unsafe {
        let mut hkey = HKEY::default();
        let ok = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_ok();
        if ok {
            let _ = RegCloseKey(hkey);
        }
        ok
    }
}
