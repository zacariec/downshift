use crate::security::system32_dir;
use ps_core::PowerPlan;
use std::io::{self, Read};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows::core::GUID;
use windows::Win32::Foundation::{LocalFree, HLOCAL, WIN32_ERROR};
use windows::Win32::System::Power::{
    PowerGetActiveScheme, PowerReadACValueIndex, PowerReadFriendlyName,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn uuid_to_guid(u: Uuid) -> GUID {
    let (d1, d2, d3, d4) = u.as_fields();
    GUID {
        data1: d1,
        data2: d2,
        data3: d3,
        data4: *d4,
    }
}

fn guid_to_uuid(g: GUID) -> Uuid {
    Uuid::from_fields(g.data1, g.data2, g.data3, &g.data4)
}

pub fn active_plan() -> io::Result<PowerPlan> {
    unsafe {
        let mut scheme_ptr: *mut GUID = std::ptr::null_mut();
        let err = PowerGetActiveScheme(None, &mut scheme_ptr);
        if err != WIN32_ERROR(0) || scheme_ptr.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "Windows active power plan unavailable.",
            ));
        }
        let guid = *scheme_ptr;
        let _ = LocalFree(Some(HLOCAL(scheme_ptr as *mut _)));

        let mut buf = vec![0u8; 2048];
        let mut size = buf.len() as u32;
        let name_err = PowerReadFriendlyName(
            None,
            Some(&guid),
            None,
            None,
            Some(buf.as_mut_ptr()),
            &mut size,
        );
        if name_err != WIN32_ERROR(0) || size < 2 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "Cannot read the active Windows power plan name.",
            ));
        }
        let u16_len = (size as usize) / 2;
        let words: Vec<u16> = buf[..u16_len * 2]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let name = String::from_utf16_lossy(&words)
            .trim_end_matches('\0')
            .to_string();
        Ok(PowerPlan {
            id: guid_to_uuid(guid),
            name,
        })
    }
}

pub fn read_ac_value(plan: Uuid, group: Uuid, setting: Uuid) -> io::Result<u32> {
    unsafe {
        let p = uuid_to_guid(plan);
        let g = uuid_to_guid(group);
        let s = uuid_to_guid(setting);
        let mut val = 0u32;
        let err = PowerReadACValueIndex(None, Some(&p), Some(&g), Some(&s), &mut val);
        if err != WIN32_ERROR(0) {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("Could not read back Windows power setting (error {}).", err.0),
            ));
        }
        Ok(val)
    }
}

pub fn run_system32(exe_name: &str, args: &[String]) -> io::Result<String> {
    let sys32 = system32_dir();
    let exe_path = sys32.join(exe_name);
    if !exe_path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{exe_name} was not found in System32."),
        ));
    }

    let mut child = Command::new(&exe_path)
        .args(args)
        .current_dir(&sys32)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdout_pipe = child.stdout.take().unwrap();
    let mut stderr_pipe = child.stderr.take().unwrap();
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(9);
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{exe_name} timed out. Check status before retrying."),
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    };

    let stdout_raw = out_thread.join().unwrap_or_default();
    let stderr_raw = err_thread.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_raw).trim().to_string();
    let stderr = String::from_utf8_lossy(&stderr_raw).trim().to_string();

    let smi_err = exe_name.eq_ignore_ascii_case("nvidia-smi.exe") && {
        let lower = stdout.to_ascii_lowercase();
        lower.contains("failed")
            || lower.contains("unsupported")
            || lower.contains("not supported")
            || lower.contains("insufficient permissions")
            || lower.contains("error")
    };

    if !status.success() || smi_err {
        let raw_reason = if !stderr.is_empty() { &stderr } else { &stdout };
        let collapsed: String = raw_reason.split_whitespace().collect::<Vec<_>>().join(" ");
        let short = if collapsed.len() > 148 {
            format!("{}…", &collapsed[..145])
        } else {
            collapsed
        };
        let stem = exe_name.trim_end_matches(".exe");
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!(
                "{stem} failed ({}). {short}",
                status.code().unwrap_or(-1)
            ),
        ));
    }

    Ok(stdout)
}
