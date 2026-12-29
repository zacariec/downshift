use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, WIN32_ERROR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_VALUE_TYPE,
};

const USB_ENUM_ROOT: &str = r"SYSTEM\CurrentControlSet\Enum\USB";
const CORSAIR_PREFIXES: &[&str] = &["VID_1B1C&PID_2B00&MI_03", "VID_1B1C&PID_2B00&MI_04"];
const VAL_EPM: &str = "EnhancedPowerManagementEnabled";
const VAL_IDLE_D3: &str = "AllowIdleIrpInD3";

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn enum_subkeys(parent: HKEY) -> Vec<String> {
    let mut results = Vec::new();
    let mut index = 0u32;
    let mut buf = [0u16; 256];
    loop {
        let mut len = buf.len() as u32;
        let res = unsafe {
            RegEnumKeyExW(
                parent,
                index,
                Some(PWSTR(buf.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        };
        if res == ERROR_NO_MORE_ITEMS {
            break;
        }
        if res == WIN32_ERROR(0) {
            results.push(String::from_utf16_lossy(&buf[..len as usize]));
        } else {
            break;
        }
        index += 1;
    }
    results
}

fn read_dword(key: HKEY, name: &str) -> Option<u32> {
    let w = to_wide(name);
    let mut ty = REG_VALUE_TYPE::default();
    let mut val = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let res = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(w.as_ptr()),
            None,
            Some(&mut ty),
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
    };
    if res == WIN32_ERROR(0) && ty == REG_DWORD {
        Some(val)
    } else {
        None
    }
}

fn write_dword(key: HKEY, name: &str, value: u32) -> io::Result<()> {
    let w = to_wide(name);
    let bytes = value.to_le_bytes();
    let res = unsafe { RegSetValueExW(key, PCWSTR(w.as_ptr()), Some(0), REG_DWORD, Some(&bytes)) };
    if res == WIN32_ERROR(0) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("Registry write failed for {name} (error {}).", res.0),
        ))
    }
}

fn find_corsair_device_param_paths() -> Vec<String> {
    let mut paths = Vec::new();
    let root_w = to_wide(USB_ENUM_ROOT);
    let mut root_key = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(root_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut root_key,
        )
    } != WIN32_ERROR(0)
    {
        return paths;
    }

    for dev_key_name in enum_subkeys(root_key) {
        let upper = dev_key_name.to_ascii_uppercase();
        if !CORSAIR_PREFIXES.iter().any(|p| upper.starts_with(p)) {
            continue;
        }
        let dev_path = format!(r"{USB_ENUM_ROOT}\{dev_key_name}");
        let dev_w = to_wide(&dev_path);
        let mut dev_key = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(dev_w.as_ptr()),
                Some(0),
                KEY_READ,
                &mut dev_key,
            )
        } != WIN32_ERROR(0)
        {
            continue;
        }
        for instance in enum_subkeys(dev_key) {
            paths.push(format!(r"{dev_path}\{instance}\Device Parameters"));
        }
        unsafe {
            let _ = RegCloseKey(dev_key);
        }
    }

    unsafe {
        let _ = RegCloseKey(root_key);
    }
    paths
}

/// Strictly read-only audit of Corsair Slipstream `MI_03`/`MI_04` HID keyboard power management.
/// Returns `(device_found, guard_ok)`.
pub fn audit_corsair_slipstream() -> (bool, bool) {
    let paths = find_corsair_device_param_paths();
    if paths.is_empty() {
        return (false, true);
    }
    let mut all_ok = true;
    for path in &paths {
        let w = to_wide(path);
        let mut key = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(w.as_ptr()),
                Some(0),
                KEY_READ,
                &mut key,
            )
        } != WIN32_ERROR(0)
        {
            all_ok = false;
            continue;
        }
        let epm = read_dword(key, VAL_EPM);
        let d3 = read_dword(key, VAL_IDLE_D3);
        unsafe {
            let _ = RegCloseKey(key);
        }
        if epm != Some(0) || d3 != Some(0) {
            all_ok = false;
        }
    }
    (true, all_ok)
}

/// Elevated remediation for Corsair Slipstream `MI_03`/`MI_04` `Device Parameters`.
pub fn apply_corsair_slipstream_guard(disable_power_mgmt: bool) -> io::Result<bool> {
    let paths = find_corsair_device_param_paths();
    if paths.is_empty() {
        return Ok(false);
    }
    let target = if disable_power_mgmt { 0u32 } else { 1u32 };
    for path in &paths {
        let w = to_wide(path);
        let mut key = HKEY::default();
        let open_res = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(w.as_ptr()),
                Some(0),
                KEY_READ | KEY_SET_VALUE,
                &mut key,
            )
        };
        if open_res != WIN32_ERROR(0) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("Cannot open Corsair Device Parameters (error {}).", open_res.0),
            ));
        }
        let write_res = (|| {
            write_dword(key, VAL_EPM, target)?;
            write_dword(key, VAL_IDLE_D3, target)?;
            if read_dword(key, VAL_EPM) != Some(target)
                || read_dword(key, VAL_IDLE_D3) != Some(target)
            {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "Corsair HID registry readback did not match.",
                ));
            }
            Ok(())
        })();
        unsafe {
            let _ = RegCloseKey(key);
        }
        write_res?;
    }
    Ok(true)
}
