use crate::state::{AppConfig, AutoRule, GameDraft, SavedState};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use uuid::Uuid;

pub const STATE_FILE: &str = "saved-state.json";
pub const CONFIG_FILE: &str = "config.json";
pub const RULES_FILE: &str = "rules.json";
pub const DRAFTS_FILE: &str = "drafts.json";
pub const WOW_BACKUP_FILE: &str = "Config.wtf.normal-backup";

const MAX_JSON_BYTES: u64 = 512 * 1024;
const MAX_WOW_BYTES: u64 = 4 * 1024 * 1024;

#[cfg(windows)]
fn is_reparse_point(path: &Path) -> io::Result<bool> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    let meta = fs::symlink_metadata(path)?;
    Ok((meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
}

#[cfg(not(windows))]
fn is_reparse_point(path: &Path) -> io::Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    Ok(meta.file_type().is_symlink())
}

pub fn ensure_no_reparse_point(path: &Path) -> io::Result<()> {
    if path.exists() || fs::symlink_metadata(path).is_ok() {
        if is_reparse_point(path)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "A link or reparse point was found where a regular file or directory was required.",
            ));
        }
    }
    Ok(())
}

pub fn check_ancestors_no_reparse(dir: &Path) -> io::Result<()> {
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() {
            break;
        }
        if fs::symlink_metadata(p).is_ok() {
            if is_reparse_point(p)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "A link or reparse point was found in the storage path.",
                ));
            }
        }
        cur = p.parent();
    }
    Ok(())
}

fn read_checked_bytes(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    if let Some(parent) = path.parent() {
        check_ancestors_no_reparse(parent)?;
    }
    ensure_no_reparse_point(path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected a regular file.",
        ));
    }
    let len = meta.len();
    if len == 0 || len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "An empty or unusually large file was found.",
        ));
    }
    fs::read(path)
}

#[cfg(windows)]
fn replace_file(tmp: &Path, target: &Path, target_exists: bool, create_only: bool) -> io::Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    fn wide(p: &Path) -> Vec<u16> {
        OsStr::new(p)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ReplaceFileW(
            lpReplacedFileName: *const u16,
            lpReplacementFileName: *const u16,
            lpBackupFileName: *const u16,
            dwReplaceFlags: u32,
            lpExclude: *mut core::ffi::c_void,
            lpReserved: *mut core::ffi::c_void,
        ) -> i32;
    }

    if create_only || !target_exists {
        fs::rename(tmp, target)
    } else {
        let t_w = wide(target);
        let s_w = wide(tmp);
        let ok = unsafe {
            ReplaceFileW(
                t_w.as_ptr(),
                s_w.as_ptr(),
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(windows))]
fn replace_file(tmp: &Path, target: &Path, _target_exists: bool, create_only: bool) -> io::Result<()> {
    if create_only && target.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "Target exists."));
    }
    fs::rename(tmp, target)
}

fn is_retryable_lock_error(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(32) | Some(33) | Some(1175))
}

#[derive(Debug, Clone)]
pub struct FileStore {
    root: PathBuf,
    wow_config: PathBuf,
    legacy_dirs: Vec<PathBuf>,
}

impl FileStore {
    pub fn live() -> io::Result<Self> {
        let local_app = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is not set."))?;
        let root = local_app.join("Downshift");
        let wow = PathBuf::from(r"C:\Program Files (x86)\World of Warcraft\_forever_\WTF\Config.wtf");
        let mut legacy = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                legacy.push(dir.join("hot-day-state"));
            }
        }
        Ok(Self::new(root, wow, legacy))
    }

    pub fn new(root: PathBuf, wow_config: PathBuf, legacy_dirs: Vec<PathBuf>) -> Self {
        Self {
            root,
            wow_config,
            legacy_dirs,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn state_path(&self) -> PathBuf {
        self.root.join(STATE_FILE)
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join(CONFIG_FILE)
    }

    pub fn rules_path(&self) -> PathBuf {
        self.root.join(RULES_FILE)
    }

    pub fn drafts_path(&self) -> PathBuf {
        self.root.join(DRAFTS_FILE)
    }

    pub fn wow_backup_path(&self) -> PathBuf {
        self.root.join(WOW_BACKUP_FILE)
    }

    pub fn wow_config_path(&self) -> &Path {
        &self.wow_config
    }

    pub fn webview_data_dir(&self) -> io::Result<PathBuf> {
        let dir = self.root.join("WebView2");
        check_ancestors_no_reparse(&self.root)?;
        ensure_no_reparse_point(&dir)?;
        Ok(dir)
    }

    fn find_legacy_file(&self, name: &str, max_bytes: u64) -> io::Result<Option<PathBuf>> {
        let mut found: Vec<PathBuf> = Vec::new();
        for dir in &self.legacy_dirs {
            let candidate = dir.join(name);
            if candidate.exists() && !found.iter().any(|p| p.to_string_lossy().eq_ignore_ascii_case(&candidate.to_string_lossy())) {
                found.push(candidate);
            }
        }
        if found.len() > 1 {
            let a = read_checked_bytes(&found[0], max_bytes)?;
            let b = read_checked_bytes(&found[1], max_bytes)?;
            if a != b {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Two different previous backups were found. Check hot-day-state.",
                ));
            }
        }
        Ok(found.into_iter().next())
    }

    pub fn atomic_write<F>(
        &self,
        path: &Path,
        data: &[u8],
        create_only: bool,
        mut allow_check: Option<F>,
    ) -> io::Result<()>
    where
        F: FnMut() -> io::Result<bool>,
    {
        let folder = path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid target path."))?;
        check_ancestors_no_reparse(folder)?;
        if !folder.exists() {
            fs::create_dir_all(folder)?;
        }
        check_ancestors_no_reparse(folder)?;

        let tmp = folder.join(format!(".ps-{}.tmp", Uuid::new_v4().simple()));
        let mut created = false;
        let result = (|| -> io::Result<()> {
            {
                let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
                created = true;
                f.write_all(data)?;
                f.sync_all()?;
            }
            let existed = path.exists();
            for attempt in 0..=6u32 {
                if existed {
                    ensure_no_reparse_point(path)?;
                }
                if let Some(ref mut check) = allow_check {
                    if !check()? {
                        return Err(io::Error::new(io::ErrorKind::ResourceBusy, "GAME_BUSY"));
                    }
                }
                match replace_file(&tmp, path, existed, create_only) {
                    Ok(()) => {
                        created = false;
                        return Ok(());
                    }
                    Err(e) => {
                        if attempt >= 6
                            || !is_retryable_lock_error(&e)
                            || !tmp.exists()
                            || path.exists() != existed
                        {
                            return Err(e);
                        }
                        thread::sleep(Duration::from_millis(12u64 << attempt));
                    }
                }
            }
            unreachable!()
        })();

        if created && tmp.exists() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    pub fn load_saved_state(&self) -> io::Result<Option<SavedState>> {
        let primary = self.state_path();
        let (path, imported) = if primary.exists() {
            (primary, false)
        } else if let Some(old) = self.find_legacy_file(STATE_FILE, 32_768)? {
            (old, true)
        } else {
            return Ok(None);
        };

        let raw = read_checked_bytes(&path, 32_768).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("Saved power plan is unreadable. Check saved-state.json. ({e})"),
            )
        })?;
        let text = std::str::from_utf8(&raw)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Saved power plan is unreadable. Check saved-state.json."))?
            .trim_start_matches('\u{FEFF}');
        let mut state: SavedState = serde_json::from_str(text).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Saved power plan is unreadable. Check saved-state.json.",
            )
        })?;
        if state.original_guid().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Saved power plan is unreadable. Check saved-state.json.",
            ));
        }
        state.imported = imported;
        Ok(Some(state))
    }

    pub fn save_saved_state(&self, state: &SavedState) -> io::Result<()> {
        if state.original_guid().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid original power plan GUID.",
            ));
        }
        let bytes = serde_json::to_vec(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.atomic_write::<fn() -> io::Result<bool>>(&self.state_path(), &bytes, false, None)
    }

    pub fn load_config(&self) -> io::Result<AppConfig> {
        let path = self.config_path();
        if !path.exists() {
            return Ok(AppConfig::default());
        }
        let bytes = read_checked_bytes(&path, MAX_JSON_BYTES)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .trim_start_matches('\u{FEFF}');
        serde_json::from_str(text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn save_config(&self, cfg: &AppConfig) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(cfg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.atomic_write::<fn() -> io::Result<bool>>(&self.config_path(), &bytes, false, None)
    }

    pub fn load_rules(&self) -> io::Result<Vec<AutoRule>> {
        let path = self.rules_path();
        if !path.exists() {
            return Ok(AutoRule::defaults());
        }
        let bytes = read_checked_bytes(&path, MAX_JSON_BYTES)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .trim_start_matches('\u{FEFF}');
        let mut rules: Vec<AutoRule> =
            serde_json::from_str(text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        rules.sort_by_key(|r| r.priority);
        Ok(rules)
    }

    pub fn save_rules(&self, rules: &[AutoRule]) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(rules)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.atomic_write::<fn() -> io::Result<bool>>(&self.rules_path(), &bytes, false, None)
    }

    pub fn load_drafts(&self) -> io::Result<Vec<GameDraft>> {
        let path = self.drafts_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let bytes = read_checked_bytes(&path, MAX_JSON_BYTES)?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .trim_start_matches('\u{FEFF}');
        serde_json::from_str(text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    pub fn save_drafts(&self, drafts: &[GameDraft]) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(drafts)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.atomic_write::<fn() -> io::Result<bool>>(&self.drafts_path(), &bytes, false, None)
    }

    pub fn has_wow_backup(&self) -> bool {
        self.wow_backup_path().exists()
            || self
                .find_legacy_file(WOW_BACKUP_FILE, MAX_WOW_BYTES)
                .ok()
                .flatten()
                .is_some()
    }

    /// Cleanly restore an existing v1 `Config.wtf.normal-backup` when returning to Normal.
    /// v2 never writes new invasive WoW Config.wtf edits; it only restores existing backups safely.
    /// Returns `Ok(Some(note))` if deferred/skipped with warning, `Ok(None)` if restored or no backup.
    pub fn restore_wow_backup_if_present<F>(&self, mut is_wow_running: F) -> io::Result<Option<String>>
    where
        F: FnMut() -> bool,
    {
        let primary_backup = self.wow_backup_path();
        let source = if primary_backup.exists() {
            Some(primary_backup.clone())
        } else {
            self.find_legacy_file(WOW_BACKUP_FILE, MAX_WOW_BYTES)?
        };
        let Some(source_path) = source else {
            return Ok(None);
        };

        let busy_msg = "WoW is running. Close it and select Normal again to restore Config.wtf.";
        if is_wow_running() {
            return Ok(Some(busy_msg.to_string()));
        }

        let Some(wow_parent) = self.wow_config.parent() else {
            return Ok(Some("WoW folder was not found.".to_string()));
        };
        if !wow_parent.exists() {
            return Ok(Some("WoW folder was not found.".to_string()));
        }

        let baseline = read_checked_bytes(&source_path, MAX_WOW_BYTES)?;
        let baseline_text = std::str::from_utf8(&baseline)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "The WoW backup format is invalid."))?
            .trim_start_matches('\u{FEFF}');
        let looks_valid = baseline_text.lines().any(|line| {
            let l = line.trim_start();
            l.len() > 4 && l[..3].eq_ignore_ascii_case("SET") && l.as_bytes()[3].is_ascii_whitespace()
        });
        if baseline_text.contains('\0') || !looks_valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The WoW backup format is invalid.",
            ));
        }

        let existed = self.wow_config.exists();
        let before = if existed {
            Some(read_checked_bytes(&self.wow_config, MAX_WOW_BYTES)?)
        } else {
            None
        };

        // Import legacy backup into primary folder without ever replacing an existing primary backup.
        if source_path != primary_backup && !primary_backup.exists() {
            match self.atomic_write(&primary_backup, &baseline, true, Some(|| Ok(!is_wow_running()))) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::ResourceBusy => {
                    return Ok(Some(busy_msg.to_string()));
                }
                Err(e) => return Err(e),
            }
            if read_checked_bytes(&primary_backup, MAX_WOW_BYTES)? != baseline {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    "Backup verification failed.",
                ));
            }
        }

        if before.as_deref() == Some(baseline.as_slice()) {
            return Ok(None);
        }

        let wow_path = self.wow_config.clone();
        let write_res = self.atomic_write(
            &wow_path,
            &baseline,
            false,
            Some(|| {
                if existed != wow_path.exists() {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "Config.wtf changed during the switch. Try again.",
                    ));
                }
                if let Some(ref orig_before) = before {
                    if read_checked_bytes(&wow_path, MAX_WOW_BYTES)? != *orig_before {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            "Config.wtf changed during the switch. Try again.",
                        ));
                    }
                }
                Ok(!is_wow_running())
            }),
        );

        match write_res {
            Ok(()) => {
                if read_checked_bytes(&self.wow_config, MAX_WOW_BYTES)? != baseline {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "WoW file verification failed.",
                    ));
                }
                Ok(None)
            }
            Err(e) if e.kind() == io::ErrorKind::ResourceBusy => Ok(Some(busy_msg.to_string())),
            Err(e) => Err(e),
        }
    }
}
