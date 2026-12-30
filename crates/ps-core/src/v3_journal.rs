use crate::storage::{ensure_no_reparse_point, FileStore};
use crate::v3_types::{NormalizedRung, PciBusId, RungIntent, V3_SCHEMA_VERSION};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const V3_JOURNAL_FILE: &str = "v3-journal.json";
const MAX_JOURNAL_BYTES: u64 = 512 * 1024;
/// 1 W (1,000 mW) driver rounding tolerance for power-limit verification & external-owner checks.
pub const POWER_TOLERANCE_MW: u32 = 1_000;

fn power_within_tolerance(a: Option<u32>, b: Option<u32>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.abs_diff(y) <= POWER_TOLERANCE_MW,
        (None, None) => true,
        _ => false,
    }
}

fn clamp_to_baseline(target: Option<u32>, baseline: Option<u32>) -> Option<u32> {
    match (target, baseline) {
        (Some(t), Some(b)) => Some(t.min(b)),
        (Some(t), None) => Some(t),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterIdentity {
    pub uuid: String,
    pub pci_bus: Option<PciBusId>,
    pub adapter_index: u32,
    pub luid: Option<(i32, u32)>,
}

impl AdapterIdentity {
    /// Identity matches ONLY when UUID matches (and PCI bus matches if both known).
    /// Adapter index alone is NEVER sufficient for recovery!
    pub fn strictly_matches(&self, other: &AdapterIdentity) -> bool {
        if self.uuid.is_empty() || other.uuid.is_empty() {
            return false;
        }
        if self.uuid != other.uuid {
            return false;
        }
        match (self.pci_bus, other.pci_bus) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PowerValuesMw {
    pub power_limit_mw: Option<u32>,
    pub min_clock_mhz: Option<u32>,
    pub max_clock_mhz: Option<u32>,
    pub clock_locked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JournalOpKind {
    SetPowerLimit,
    SetClockLock,
    ResetClockLock,
    RestoreBaseline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JournalOpStatus {
    Prepared,
    Dispatched,
    Verified,
    Failed,
    Ambiguous,
    RolledBack,
    RecoveryNeeded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingOperation {
    pub op_id: String,
    pub kind: JournalOpKind,
    pub requested: PowerValuesMw,
    pub started_at_ms: u64,
    pub status: JournalOpStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum RollbackStatus {
    Clean,
    Pending,
    Restored,
    Failed { reason: String },
    BlockedIdentityMismatch { reason: String },
    BlockedReboot { reason: String },
    BlockedExternalOwner { reason: String },
    BlockedCorrupt { reason: String },
}

impl Default for RollbackStatus {
    fn default() -> Self {
        Self::Clean
    }
}

/// Versioned durable recovery journal stored at `%LocalAppData%\Downshift\v3-journal.json`.
/// Never touches v1/v2 `saved-state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryJournal {
    pub schema_version: u32,
    pub owner_id: String,
    pub boot_stamp: i64,
    pub driver_generation: Option<String>,
    pub adapter: AdapterIdentity,
    /// First baseline captured before ANY mutation; preserved through ALL rung changes.
    pub baseline: PowerValuesMw,
    pub last_verified: PowerValuesMw,
    pub pending: Option<PendingOperation>,
    pub external_change_detected: bool,
    pub rollback_status: RollbackStatus,
}

impl RecoveryJournal {
    pub fn new(
        owner_id: String,
        boot_stamp: i64,
        driver_generation: Option<String>,
        adapter: AdapterIdentity,
        baseline: PowerValuesMw,
    ) -> Self {
        Self {
            schema_version: V3_SCHEMA_VERSION,
            owner_id,
            boot_stamp,
            driver_generation,
            adapter,
            last_verified: baseline.clone(),
            baseline,
            pending: None,
            external_change_detected: false,
            rollback_status: RollbackStatus::Clean,
        }
    }
}

pub fn v3_journal_path(store: &FileStore) -> PathBuf {
    store.root().join(V3_JOURNAL_FILE)
}

pub fn load_journal(path: &Path) -> Result<Option<RecoveryJournal>, String> {
    if !path.exists() && fs::symlink_metadata(path).is_err() {
        return Ok(None);
    }
    ensure_no_reparse_point(path).map_err(|e| format!("Journal reparse-point check failed: {e}"))?;
    let meta = fs::symlink_metadata(path).map_err(|e| format!("Journal metadata failed: {e}"))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_JOURNAL_BYTES {
        return Err("Journal file is missing, empty, or oversized.".into());
    }
    let bytes = fs::read(path).map_err(|e| format!("Journal read failed: {e}"))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| "Journal is not valid UTF-8.".to_string())?
        .trim_start_matches('\u{FEFF}');
    let journal: RecoveryJournal =
        serde_json::from_str(text).map_err(|e| format!("Journal JSON corrupt: {e}"))?;
    if journal.schema_version != V3_SCHEMA_VERSION {
        return Err(format!(
            "Unsupported journal schema version {} (expected {}).",
            journal.schema_version, V3_SCHEMA_VERSION
        ));
    }
    if journal.adapter.uuid.is_empty() {
        return Err("Journal is missing adapter UUID identity.".into());
    }
    Ok(Some(journal))
}

pub fn save_journal(store: &FileStore, journal: &RecoveryJournal) -> io::Result<()> {
    let path = v3_journal_path(store);
    let bytes = serde_json::to_vec_pretty(journal)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    store.atomic_write::<fn() -> io::Result<bool>>(&path, &bytes, false, None)
}

/// Hardware write gate abstraction.
/// Phases 1–3 strictly bind `NoWriter` so ZERO hardware mutations are reachable.
pub trait WriteGate: Send + Sync {
    fn can_write(&self) -> bool;
    fn writer_name(&self) -> &'static str;
    fn set_power_limit_mw(&self, adapter: &AdapterIdentity, mw: u32) -> io::Result<()>;
    fn set_gpu_locked_clocks(
        &self,
        adapter: &AdapterIdentity,
        min_mhz: u32,
        max_mhz: u32,
    ) -> io::Result<()>;
    fn reset_gpu_locked_clocks(&self, adapter: &AdapterIdentity) -> io::Result<()>;
    fn read_back(&self, adapter: &AdapterIdentity) -> io::Result<PowerValuesMw>;
}

/// Read-only / Phases 1–3 default `WriteGate` implementation.
/// Rejects every write unconditionally.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoWriter;

impl WriteGate for NoWriter {
    fn can_write(&self) -> bool {
        false
    }

    fn writer_name(&self) -> &'static str {
        "NoWriter (observe-only)"
    }

    fn set_power_limit_mw(&self, _adapter: &AdapterIdentity, _mw: u32) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Observe-only build: hardware writes are disabled.",
        ))
    }

    fn set_gpu_locked_clocks(
        &self,
        _adapter: &AdapterIdentity,
        _min_mhz: u32,
        _max_mhz: u32,
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Observe-only build: hardware writes are disabled.",
        ))
    }

    fn reset_gpu_locked_clocks(&self, _adapter: &AdapterIdentity) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Observe-only build: hardware writes are disabled.",
        ))
    }

    fn read_back(&self, _adapter: &AdapterIdentity) -> io::Result<PowerValuesMw> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "NoWriter does not perform live hardware readback.",
        ))
    }
}

/// Journal-backed coordinator ensuring write-before-mutate, strict identity matching,
/// competing-tuner detection, reboot safety, and verified rollback.
pub struct JournalCoordinator<W: WriteGate> {
    writer: W,
    store: FileStore,
    pub journal: RecoveryJournal,
    pub generation: u64,
}

impl<W: WriteGate> JournalCoordinator<W> {
    pub fn new(writer: W, store: FileStore, journal: RecoveryJournal) -> Self {
        Self {
            writer,
            store,
            journal,
            generation: 0,
        }
    }

    pub fn writer(&self) -> &W {
        &self.writer
    }

    /// Apply a power-limit change with durable journal-before-dispatch and readback verification.
    pub fn apply_power_limit(
        &mut self,
        target_adapter: &AdapterIdentity,
        power_limit_mw: u32,
        now_ms: u64,
        request_generation: u64,
    ) -> io::Result<()> {
        if request_generation < self.generation {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Stale request generation rejected.",
            ));
        }
        if !self.writer.can_write() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Write gate is closed (observe-only).",
            ));
        }
        if !self.journal.adapter.strictly_matches(target_adapter) {
            self.journal.rollback_status = RollbackStatus::BlockedIdentityMismatch {
                reason: "Adapter UUID/PCI mismatch before dispatch.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Adapter UUID/PCI mismatch.",
            ));
        }
        if self.journal.external_change_detected {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "External tuner change detected; writes halted.",
            ));
        }

        // Check for competing external modification before mutating.
        let current = self.writer.read_back(target_adapter)?;
        if !power_within_tolerance(current.power_limit_mw, self.journal.last_verified.power_limit_mw)
        {
            self.journal.external_change_detected = true;
            self.journal.rollback_status = RollbackStatus::BlockedExternalOwner {
                reason: "Current hardware power limit differs from last verified value by > 1 W.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "External tuner modification detected.",
            ));
        }

        self.generation = request_generation;

        // Clamp to baseline so we never exceed original stock power limit.
        let clamped_mw = clamp_to_baseline(Some(power_limit_mw), self.journal.baseline.power_limit_mw)
            .unwrap_or(power_limit_mw);

        // 1. Journal Prepared state BEFORE dispatch (baseline preserved!).
        let mut req = self.journal.last_verified.clone();
        req.power_limit_mw = Some(clamped_mw);
        self.journal.pending = Some(PendingOperation {
            op_id: Uuid::new_v4().to_string(),
            kind: JournalOpKind::SetPowerLimit,
            requested: req.clone(),
            started_at_ms: now_ms,
            status: JournalOpStatus::Prepared,
        });
        self.journal.rollback_status = RollbackStatus::Pending;
        save_journal(&self.store, &self.journal)?;

        // 2. Mark Dispatched durably right before invoking hardware writer.
        if let Some(ref mut op) = self.journal.pending {
            op.status = JournalOpStatus::Dispatched;
        }
        save_journal(&self.store, &self.journal)?;

        // 3. Dispatch write.
        if let Err(e) = self.writer.set_power_limit_mw(target_adapter, clamped_mw) {
            if let Some(ref mut op) = self.journal.pending {
                op.status = JournalOpStatus::Failed;
            }
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: format!("Power limit write failed: {e}"),
            };
            let _ = save_journal(&self.store, &self.journal);
            return Err(e);
        }

        // 4. Verify per-field readback (within 1 W rounding tolerance).
        let actual = self.writer.read_back(target_adapter)?;
        if !power_within_tolerance(actual.power_limit_mw, Some(clamped_mw)) {
            if let Some(ref mut op) = self.journal.pending {
                op.status = JournalOpStatus::Ambiguous;
            }
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: format!(
                    "Verification mismatch: requested {clamped_mw} mW, read back {:?}.",
                    actual.power_limit_mw
                ),
            };
            let _ = save_journal(&self.store, &self.journal);
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "Hardware verification mismatch.",
            ));
        }

        // 5. Commit durable Verified state (still preserving original `baseline`!).
        self.journal.last_verified = PowerValuesMw {
            power_limit_mw: actual.power_limit_mw,
            min_clock_mhz: self.journal.last_verified.min_clock_mhz,
            max_clock_mhz: self.journal.last_verified.max_clock_mhz,
            clock_locked: self.journal.last_verified.clock_locked,
        };
        if let Some(ref mut op) = self.journal.pending {
            op.status = JournalOpStatus::Verified;
        }
        self.journal.pending = None;
        self.journal.rollback_status = RollbackStatus::Clean;
        save_journal(&self.store, &self.journal)?;
        Ok(())
    }

    /// Apply a normalized rung (`R0..R5`) with durable journal-before-dispatch,
    /// strict adapter identity matching, competing-owner detection (1 W tolerance on
    /// hardware-readable `power_limit_mw`), baseline clamping, and rollback on partial failure.
    pub fn apply_rung(
        &mut self,
        target_adapter: &AdapterIdentity,
        rung: &NormalizedRung,
        now_ms: u64,
        request_generation: u64,
    ) -> io::Result<()> {
        if request_generation < self.generation {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Stale request generation rejected.",
            ));
        }
        if !self.writer.can_write() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Write gate is closed (observe-only).",
            ));
        }
        if !self.journal.adapter.strictly_matches(target_adapter) {
            self.journal.rollback_status = RollbackStatus::BlockedIdentityMismatch {
                reason: "Adapter UUID/PCI mismatch before dispatch.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Adapter UUID/PCI mismatch.",
            ));
        }
        if self.journal.external_change_detected {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "External tuner change detected; writes halted.",
            ));
        }

        // Competing external owner check against hardware-readable `power_limit_mw`
        // with 1 W (1,000 mW) driver rounding tolerance.
        let current = self.writer.read_back(target_adapter)?;
        if !power_within_tolerance(current.power_limit_mw, self.journal.last_verified.power_limit_mw)
        {
            self.journal.external_change_detected = true;
            self.journal.rollback_status = RollbackStatus::BlockedExternalOwner {
                reason: format!(
                    "External tuner changed power limit (expected {:?} mW, live {:?} mW).",
                    self.journal.last_verified.power_limit_mw, current.power_limit_mw
                ),
            };
            let _ = save_journal(&self.store, &self.journal);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "External tuner modification detected.",
            ));
        }

        self.generation = request_generation;

        let base_mw = self.journal.baseline.power_limit_mw;
        let target = match rung.intent {
            RungIntent::Release { power_limit_mw } => PowerValuesMw {
                power_limit_mw: clamp_to_baseline(power_limit_mw.or(base_mw), base_mw),
                min_clock_mhz: None,
                max_clock_mhz: None,
                clock_locked: false,
            },
            RungIntent::Cap {
                max_clock_mhz,
                power_limit_mw,
            } => PowerValuesMw {
                power_limit_mw: clamp_to_baseline(power_limit_mw, base_mw),
                min_clock_mhz: max_clock_mhz.map(|_| 0),
                max_clock_mhz,
                clock_locked: max_clock_mhz.is_some(),
            },
            RungIntent::Unlocked { power_limit_mw } => PowerValuesMw {
                power_limit_mw: clamp_to_baseline(power_limit_mw.or(base_mw), base_mw),
                min_clock_mhz: None,
                max_clock_mhz: None,
                clock_locked: false,
            },
        };

        let power_changed = target.power_limit_mw.is_some()
            && !power_within_tolerance(current.power_limit_mw, target.power_limit_mw);
        let prev_locked = self.journal.last_verified.clock_locked;
        let need_reset_clock = !target.clock_locked && prev_locked;
        let need_set_clock = target.clock_locked
            && (!prev_locked
                || self.journal.last_verified.max_clock_mhz != target.max_clock_mhz
                || self.journal.last_verified.min_clock_mhz != target.min_clock_mhz);

        if !power_changed && !need_reset_clock && !need_set_clock {
            self.journal.last_verified = PowerValuesMw {
                power_limit_mw: current.power_limit_mw,
                min_clock_mhz: target.min_clock_mhz,
                max_clock_mhz: target.max_clock_mhz,
                clock_locked: target.clock_locked,
            };
            self.journal.pending = None;
            self.journal.rollback_status = RollbackStatus::Clean;
            save_journal(&self.store, &self.journal)?;
            return Ok(());
        }

        let op_kind = if need_reset_clock {
            JournalOpKind::ResetClockLock
        } else if need_set_clock {
            JournalOpKind::SetClockLock
        } else {
            JournalOpKind::SetPowerLimit
        };

        // 1. Journal Prepared state BEFORE dispatch (preserving original `baseline` forever!).
        self.journal.pending = Some(PendingOperation {
            op_id: Uuid::new_v4().to_string(),
            kind: op_kind,
            requested: target.clone(),
            started_at_ms: now_ms,
            status: JournalOpStatus::Prepared,
        });
        self.journal.rollback_status = RollbackStatus::Pending;
        save_journal(&self.store, &self.journal)?;

        // 2. Mark Dispatched durably right before invoking hardware writer.
        if let Some(ref mut op) = self.journal.pending {
            op.status = JournalOpStatus::Dispatched;
        }
        save_journal(&self.store, &self.journal)?;

        // 3. Dispatch mutations in safe order.
        if !target.clock_locked {
            if need_reset_clock {
                if let Err(e) = self.writer.reset_gpu_locked_clocks(target_adapter) {
                    if let Some(ref mut op) = self.journal.pending {
                        op.status = JournalOpStatus::Failed;
                    }
                    self.journal.rollback_status = RollbackStatus::Failed {
                        reason: format!("Clock lock reset failed: {e}"),
                    };
                    let _ = save_journal(&self.store, &self.journal);
                    return Err(e);
                }
                self.journal.last_verified.clock_locked = false;
                self.journal.last_verified.min_clock_mhz = None;
                self.journal.last_verified.max_clock_mhz = None;
            }
            if power_changed {
                let target_mw = target.power_limit_mw.unwrap();
                if let Err(e) = self.writer.set_power_limit_mw(target_adapter, target_mw) {
                    if let Some(ref mut op) = self.journal.pending {
                        op.status = JournalOpStatus::Failed;
                    }
                    self.journal.rollback_status = RollbackStatus::Failed {
                        reason: format!("Power limit write failed: {e}"),
                    };
                    let _ = save_journal(&self.store, &self.journal);
                    return Err(e);
                }
            }
        } else {
            let prev_power_mw = current.power_limit_mw;
            let mut power_written = false;
            if power_changed {
                let target_mw = target.power_limit_mw.unwrap();
                if let Err(e) = self.writer.set_power_limit_mw(target_adapter, target_mw) {
                    if let Some(ref mut op) = self.journal.pending {
                        op.status = JournalOpStatus::Failed;
                    }
                    self.journal.rollback_status = RollbackStatus::Failed {
                        reason: format!("Power limit write failed: {e}"),
                    };
                    let _ = save_journal(&self.store, &self.journal);
                    return Err(e);
                }
                power_written = true;
            }
            if need_set_clock {
                let min_mhz = target.min_clock_mhz.unwrap_or(0);
                let max_mhz = target.max_clock_mhz.unwrap_or(0);
                if let Err(e) = self
                    .writer
                    .set_gpu_locked_clocks(target_adapter, min_mhz, max_mhz)
                {
                    // Best-effort rollback of previous power limit when clock lock fails.
                    if power_written {
                        if let Some(prev_mw) = prev_power_mw {
                            if self.writer.set_power_limit_mw(target_adapter, prev_mw).is_ok() {
                                if let Ok(rb) = self.writer.read_back(target_adapter) {
                                    self.journal.last_verified.power_limit_mw = rb.power_limit_mw;
                                }
                            } else if let Ok(rb) = self.writer.read_back(target_adapter) {
                                self.journal.last_verified.power_limit_mw = rb.power_limit_mw;
                            }
                        }
                    }
                    if let Some(ref mut op) = self.journal.pending {
                        op.status = JournalOpStatus::Failed;
                    }
                    self.journal.rollback_status = RollbackStatus::Failed {
                        reason: format!("Clock lock write failed: {e}"),
                    };
                    let _ = save_journal(&self.store, &self.journal);
                    return Err(e);
                }
            }
        }

        // 4. Verify power-limit readback within 1 W rounding tolerance.
        let actual = self.writer.read_back(target_adapter)?;
        if power_changed && !power_within_tolerance(actual.power_limit_mw, target.power_limit_mw) {
            if let Some(ref mut op) = self.journal.pending {
                op.status = JournalOpStatus::Ambiguous;
            }
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: format!(
                    "Verification mismatch: requested {:?} mW, read back {:?} mW.",
                    target.power_limit_mw, actual.power_limit_mw
                ),
            };
            let _ = save_journal(&self.store, &self.journal);
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "Hardware verification mismatch.",
            ));
        }

        // 5. Commit durable Verified state (preserving original `baseline`).
        self.journal.last_verified = PowerValuesMw {
            power_limit_mw: actual.power_limit_mw,
            min_clock_mhz: target.min_clock_mhz,
            max_clock_mhz: target.max_clock_mhz,
            clock_locked: target.clock_locked,
        };
        if let Some(ref mut op) = self.journal.pending {
            op.status = JournalOpStatus::Verified;
        }
        self.journal.pending = None;
        self.journal.rollback_status = RollbackStatus::Clean;
        save_journal(&self.store, &self.journal)?;
        Ok(())
    }

    /// Restore stock baseline power limit and reset any owned locked clocks.
    /// Respects adapter identity and competing external-owner guard.
    pub fn restore_baseline(&mut self, live_adapter: &AdapterIdentity) -> RollbackStatus {
        if !self.journal.adapter.strictly_matches(live_adapter) {
            self.journal.rollback_status = RollbackStatus::BlockedIdentityMismatch {
                reason: "Live adapter UUID/PCI does not match journal owner.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }
        if !self.writer.can_write() {
            return self.journal.rollback_status.clone();
        }

        let current = match self.writer.read_back(live_adapter) {
            Ok(v) => v,
            Err(e) => {
                self.journal.rollback_status = RollbackStatus::Failed {
                    reason: format!("Readback failed during restore: {e}"),
                };
                let _ = save_journal(&self.store, &self.journal);
                return self.journal.rollback_status.clone();
            }
        };

        // Respect external-owner guard when not restoring our own changes.
        let matches_ours = power_within_tolerance(
            current.power_limit_mw,
            self.journal.last_verified.power_limit_mw,
        ) || self.journal.pending.as_ref().map_or(false, |op| {
            power_within_tolerance(current.power_limit_mw, op.requested.power_limit_mw)
        }) || power_within_tolerance(
            current.power_limit_mw,
            self.journal.baseline.power_limit_mw,
        );
        if !matches_ours {
            self.journal.external_change_detected = true;
            self.journal.rollback_status = RollbackStatus::BlockedExternalOwner {
                reason: "Another tuner modified GPU power limit; refusing to overwrite.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }

        let had_clock_lock = current.clock_locked
            || self.journal.last_verified.clock_locked
            || self
                .journal
                .pending
                .as_ref()
                .map_or(false, |op| op.requested.clock_locked);
        let need_reset_clock = had_clock_lock && !self.journal.baseline.clock_locked;
        let need_restore_power = self.journal.baseline.power_limit_mw.map_or(false, |base_mw| {
            !power_within_tolerance(current.power_limit_mw, Some(base_mw))
        });

        if need_reset_clock || need_restore_power {
            self.journal.pending = Some(PendingOperation {
                op_id: Uuid::new_v4().to_string(),
                kind: JournalOpKind::RestoreBaseline,
                requested: self.journal.baseline.clone(),
                started_at_ms: 0,
                status: JournalOpStatus::Prepared,
            });
            self.journal.rollback_status = RollbackStatus::Pending;
            let _ = save_journal(&self.store, &self.journal);
            if let Some(ref mut op) = self.journal.pending {
                op.status = JournalOpStatus::Dispatched;
            }
            let _ = save_journal(&self.store, &self.journal);
        }

        if need_reset_clock {
            if let Err(e) = self.writer.reset_gpu_locked_clocks(live_adapter) {
                self.journal.rollback_status = RollbackStatus::Failed {
                    reason: format!("Clock reset failed during restore: {e}"),
                };
                let _ = save_journal(&self.store, &self.journal);
                return self.journal.rollback_status.clone();
            }
        }
        if let Some(base_mw) = self.journal.baseline.power_limit_mw {
            if need_restore_power {
                if let Err(e) = self.writer.set_power_limit_mw(live_adapter, base_mw) {
                    self.journal.rollback_status = RollbackStatus::Failed {
                        reason: format!("Power baseline restore failed: {e}"),
                    };
                    let _ = save_journal(&self.store, &self.journal);
                    return self.journal.rollback_status.clone();
                }
            }
        }

        let after = match self.writer.read_back(live_adapter) {
            Ok(v) => v,
            Err(e) => {
                self.journal.rollback_status = RollbackStatus::Failed {
                    reason: format!("Post-restore verification read failed: {e}"),
                };
                let _ = save_journal(&self.store, &self.journal);
                return self.journal.rollback_status.clone();
            }
        };

        if !power_within_tolerance(after.power_limit_mw, self.journal.baseline.power_limit_mw)
            || (after.clock_locked && !self.journal.baseline.clock_locked)
        {
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: "Post-restore values did not match original baseline within 1 W.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }

        self.journal.last_verified = PowerValuesMw {
            power_limit_mw: after.power_limit_mw,
            min_clock_mhz: self.journal.baseline.min_clock_mhz,
            max_clock_mhz: self.journal.baseline.max_clock_mhz,
            clock_locked: self.journal.baseline.clock_locked,
        };
        self.journal.pending = None;
        self.journal.rollback_status = RollbackStatus::Restored;
        if let Err(e) = save_journal(&self.store, &self.journal) {
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: format!("Restore verified on device, but journal save failed: {e}"),
            };
        }
        self.journal.rollback_status.clone()
    }

    /// Safely recover owned changes on restart.
    /// - Blocks across reboots (`boot_stamp` mismatch).
    /// - Blocks on adapter UUID / PCI mismatch (never uses old index).
    /// - Blocks on competing external owner changes.
    pub fn recover(
        &mut self,
        current_boot_stamp: i64,
        live_adapter: &AdapterIdentity,
    ) -> RollbackStatus {
        if self.journal.boot_stamp != current_boot_stamp {
            self.journal.rollback_status = RollbackStatus::BlockedReboot {
                reason: "Journal is from a prior boot; refusing blind replay.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }
        if !self.journal.adapter.strictly_matches(live_adapter) {
            self.journal.rollback_status = RollbackStatus::BlockedIdentityMismatch {
                reason: "Live adapter UUID/PCI does not match journal owner.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }
        if !self.writer.can_write() {
            return self.journal.rollback_status.clone();
        }

        let current = match self.writer.read_back(live_adapter) {
            Ok(v) => v,
            Err(e) => {
                self.journal.rollback_status = RollbackStatus::Failed {
                    reason: format!("Readback failed during recovery: {e}"),
                };
                let _ = save_journal(&self.store, &self.journal);
                return self.journal.rollback_status.clone();
            }
        };

        // Check if current power limit matches either our last verified state, the in-flight request,
        // or the original baseline within 1 W driver rounding tolerance.
        let matches_ours = power_within_tolerance(
            current.power_limit_mw,
            self.journal.last_verified.power_limit_mw,
        ) || self.journal.pending.as_ref().map_or(false, |op| {
            power_within_tolerance(current.power_limit_mw, op.requested.power_limit_mw)
        }) || power_within_tolerance(
            current.power_limit_mw,
            self.journal.baseline.power_limit_mw,
        );
        if !matches_ours {
            self.journal.external_change_detected = true;
            self.journal.rollback_status = RollbackStatus::BlockedExternalOwner {
                reason: "Another tuner modified GPU values; refusing to overwrite.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }

        // Restore clock lock if we owned a lock (or pending op requested one), and restore baseline power limit.
        let had_clock_lock = current.clock_locked
            || self.journal.last_verified.clock_locked
            || self
                .journal
                .pending
                .as_ref()
                .map_or(false, |op| op.requested.clock_locked);
        if had_clock_lock && !self.journal.baseline.clock_locked {
            if let Err(e) = self.writer.reset_gpu_locked_clocks(live_adapter) {
                self.journal.rollback_status = RollbackStatus::Failed {
                    reason: format!("Clock reset failed during recovery: {e}"),
                };
                let _ = save_journal(&self.store, &self.journal);
                return self.journal.rollback_status.clone();
            }
        }
        if let Some(base_mw) = self.journal.baseline.power_limit_mw {
            if !power_within_tolerance(current.power_limit_mw, Some(base_mw)) {
                if let Err(e) = self.writer.set_power_limit_mw(live_adapter, base_mw) {
                    self.journal.rollback_status = RollbackStatus::Failed {
                        reason: format!("Power baseline restore failed: {e}"),
                    };
                    let _ = save_journal(&self.store, &self.journal);
                    return self.journal.rollback_status.clone();
                }
            }
        }

        let after = match self.writer.read_back(live_adapter) {
            Ok(v) => v,
            Err(e) => {
                self.journal.rollback_status = RollbackStatus::Failed {
                    reason: format!("Post-restore verification read failed: {e}"),
                };
                let _ = save_journal(&self.store, &self.journal);
                return self.journal.rollback_status.clone();
            }
        };

        if !power_within_tolerance(after.power_limit_mw, self.journal.baseline.power_limit_mw)
            || (after.clock_locked && !self.journal.baseline.clock_locked)
        {
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: "Post-restore values did not match original baseline within 1 W.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }

        self.journal.last_verified = PowerValuesMw {
            power_limit_mw: after.power_limit_mw,
            min_clock_mhz: self.journal.baseline.min_clock_mhz,
            max_clock_mhz: self.journal.baseline.max_clock_mhz,
            clock_locked: self.journal.baseline.clock_locked,
        };
        self.journal.pending = None;
        self.journal.rollback_status = RollbackStatus::Restored;
        if let Err(e) = save_journal(&self.store, &self.journal) {
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: format!("Restore verified on device, but journal save failed: {e}"),
            };
        }
        self.journal.rollback_status.clone()
    }

    /// Guaranteed shutdown/exit restore path:
    /// - Strictly requires `writer.can_write()` and matching `AdapterIdentity` (UUID + PCI).
    /// - ALWAYS attempts `reset_gpu_locked_clocks(live_adapter)` unconditionally (even if
    ///   `last_verified == baseline`, `external_change_detected` was set, or live power drifted).
    /// - Restores `baseline.power_limit_mw` whenever live power is not within 1 W of baseline
    ///   AND either `live <= base_mw` or `live` matches our last verified / pending write
    ///   (avoids clobbering an external OC `> base_mw` that we never wrote).
    /// - Persists updated clean/restored journal state.
    pub fn force_shutdown_restore(&mut self, live_adapter: &AdapterIdentity) -> RollbackStatus {
        if !self.journal.adapter.strictly_matches(live_adapter) {
            self.journal.rollback_status = RollbackStatus::BlockedIdentityMismatch {
                reason: "Live adapter UUID/PCI does not match journal owner.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }
        if !self.writer.can_write() {
            return self.journal.rollback_status.clone();
        }

        // Unconditionally unlock GPU clocks on exit.
        let clock_err = self.writer.reset_gpu_locked_clocks(live_adapter).err();

        let current = match self.writer.read_back(live_adapter) {
            Ok(v) => v,
            Err(e) => {
                let reason = match clock_err {
                    Some(ce) => format!("Clock reset failed ({ce}); readback failed ({e})."),
                    None => format!("Clock lock unlocked, but readback failed during shutdown restore: {e}"),
                };
                self.journal.rollback_status = RollbackStatus::Failed { reason };
                let _ = save_journal(&self.store, &self.journal);
                return self.journal.rollback_status.clone();
            }
        };

        let mut restored_power = false;
        let mut power_err: Option<io::Error> = None;
        let mut skipped_external_oc = false;

        if let Some(base_mw) = self.journal.baseline.power_limit_mw {
            if !power_within_tolerance(current.power_limit_mw, Some(base_mw)) {
                let is_lower_or_equal = current.power_limit_mw.map_or(false, |live| live <= base_mw);
                let matches_ours = power_within_tolerance(
                    current.power_limit_mw,
                    self.journal.last_verified.power_limit_mw,
                ) || self.journal.pending.as_ref().map_or(false, |op| {
                    power_within_tolerance(current.power_limit_mw, op.requested.power_limit_mw)
                });
                if is_lower_or_equal || matches_ours {
                    if let Err(e) = self.writer.set_power_limit_mw(live_adapter, base_mw) {
                        power_err = Some(e);
                    } else {
                        restored_power = true;
                    }
                } else {
                    skipped_external_oc = true;
                }
            }
        }

        let after_power = if restored_power {
            self.writer
                .read_back(live_adapter)
                .ok()
                .and_then(|v| v.power_limit_mw)
                .or(self.journal.baseline.power_limit_mw)
        } else {
            current.power_limit_mw
        };

        if let Some(ce) = clock_err {
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: match power_err {
                    Some(pe) => format!("Shutdown clock reset failed ({ce}); power restore failed ({pe})."),
                    None => format!("Shutdown clock reset failed: {ce}"),
                },
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }
        if let Some(pe) = power_err {
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: format!("Shutdown power baseline restore failed: {pe}"),
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }

        let power_ok = skipped_external_oc
            || power_within_tolerance(after_power, self.journal.baseline.power_limit_mw);
        if !power_ok {
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: "Post-shutdown power limit did not match baseline within 1 W.".into(),
            };
            let _ = save_journal(&self.store, &self.journal);
            return self.journal.rollback_status.clone();
        }

        self.journal.last_verified = PowerValuesMw {
            power_limit_mw: if skipped_external_oc {
                self.journal.baseline.power_limit_mw
            } else {
                after_power
            },
            min_clock_mhz: self.journal.baseline.min_clock_mhz,
            max_clock_mhz: self.journal.baseline.max_clock_mhz,
            clock_locked: false,
        };
        self.journal.pending = None;
        self.journal.rollback_status = if restored_power {
            RollbackStatus::Restored
        } else {
            RollbackStatus::Clean
        };
        if let Err(e) = save_journal(&self.store, &self.journal) {
            self.journal.rollback_status = RollbackStatus::Failed {
                reason: format!("Shutdown restore succeeded on device, but journal save failed: {e}"),
            };
        }
        self.journal.rollback_status.clone()
    }
}
