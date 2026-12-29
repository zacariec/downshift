use crate::hardware::{HardwareBackend, PowerPlan, TelemetryReading};
use crate::profile::{is_managed_plan_name, PowerGuids, ProfileId};
use crate::state::{IoPackConfig, SavedState};
use crate::storage::FileStore;
use chrono::Local;
use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("Administrator access is required.")]
    PermissionDenied,
    #[error("{0}")]
    Hardware(String),
    #[error("{0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub message: String,
    pub warning: bool,
}

pub struct ProfileEngine<H: HardwareBackend> {
    hw: Arc<H>,
    store: FileStore,
    writable: bool,
}

impl<H: HardwareBackend> ProfileEngine<H> {
    pub fn new(hw: Arc<H>, store: FileStore, writable: bool) -> Self {
        Self {
            hw,
            store,
            writable,
        }
    }

    pub fn hardware(&self) -> &Arc<H> {
        &self.hw
    }

    pub fn store(&self) -> &FileStore {
        &self.store
    }

    pub fn is_writable(&self) -> bool {
        self.writable && self.hw.is_elevated()
    }

    pub fn status(&self) -> TelemetryReading {
        let mut r = self.hw.read_telemetry();
        match self.store.load_saved_state() {
            Ok(saved) => r.identify(saved.as_ref(), self.hw.boot_stamp()),
            Err(e) => r.error = Some(e.to_string()),
        }
        r
    }

    fn set_ac_setting(
        &self,
        plan: Uuid,
        group: Uuid,
        setting: Uuid,
        value: u32,
    ) -> Result<(), EngineError> {
        let token = if setting == PowerGuids::PROC_THROTTLE_MIN {
            "PROCTHROTTLEMIN".to_string()
        } else if setting == PowerGuids::PROC_THROTTLE_MAX {
            "PROCTHROTTLEMAX".to_string()
        } else {
            setting.to_string()
        };
        let args = vec![
            "/setacvalueindex".to_string(),
            plan.to_string(),
            group.to_string(),
            token,
            value.to_string(),
        ];
        self.hw.run_powercfg(&args)?;
        let confirmed = self.hw.read_ac_value(plan, group, setting)?;
        if confirmed != value {
            return Err(EngineError::Hardware(
                "Windows did not confirm the power setting.".into(),
            ));
        }
        Ok(())
    }

    fn enforce_io_power_settings(
        &self,
        plan_id: Uuid,
        io_pack: &IoPackConfig,
    ) -> Result<(), EngineError> {
        if io_pack.disable_usb_selective_suspend {
            self.set_ac_setting(
                plan_id,
                PowerGuids::SUB_USB,
                PowerGuids::USB_SELECTIVE_SUSPEND,
                0,
            )?;
        }
        if io_pack.disable_pcie_aspm {
            self.set_ac_setting(
                plan_id,
                PowerGuids::SUB_PCIEXPRESS,
                PowerGuids::PCIE_ASPM,
                0,
            )?;
        }
        if io_pack.disable_usb3_lpm {
            self.set_ac_setting(plan_id, PowerGuids::SUB_USB, PowerGuids::USB3_LPM, 0)?;
        }
        Ok(())
    }

    fn configure_managed_plan(
        &self,
        choice: ProfileId,
        plans: &[PowerPlan],
        original: Uuid,
        io_pack: &IoPackConfig,
    ) -> Result<Uuid, EngineError> {
        let plan_name = choice
            .spec()
            .managed_plan
            .ok_or_else(|| EngineError::Hardware("Profile has no managed plan.".into()))?;
        let matches: Vec<&PowerPlan> = plans
            .iter()
            .filter(|p| p.name.eq_ignore_ascii_case(plan_name))
            .collect();
        if matches.len() > 1 {
            return Err(EngineError::Hardware(format!(
                "Duplicate power plans named {plan_name}. Rename one and retry."
            )));
        }

        let id = if matches.is_empty() {
            if !plans.iter().any(|p| p.id == PowerGuids::BALANCED) {
                return Err(EngineError::Hardware(
                    "Windows Balanced plan is missing.".into(),
                ));
            }
            let new_id = Uuid::new_v4();
            self.hw.run_powercfg(&[
                "/duplicatescheme".into(),
                PowerGuids::BALANCED.to_string(),
                new_id.to_string(),
            ])?;
            let desc = if choice == ProfileId::CS2Cool {
                "Balanced, CPU boost up to 4.9 GHz, USB/PCIe I/O Protection Pack"
            } else {
                "Balanced, CPU boost off, USB/PCIe I/O Protection Pack"
            };
            self.hw.run_powercfg(&[
                "/changename".into(),
                new_id.to_string(),
                plan_name.to_string(),
                desc.to_string(),
            ])?;
            new_id
        } else {
            matches[0].id
        };

        if id == PowerGuids::HIGH_PERF
            || id == PowerGuids::BALANCED
            || id == original
            || id.is_nil()
        {
            return Err(EngineError::Hardware(
                "A cooling plan conflicts with a protected power plan.".into(),
            ));
        }

        let is_cs2 = choice == ProfileId::CS2Cool;
        self.set_ac_setting(
            id,
            PowerGuids::SUB_PROCESSOR,
            PowerGuids::PROC_BOOST,
            if is_cs2 { 1 } else { 0 },
        )?;
        self.set_ac_setting(
            id,
            PowerGuids::SUB_PROCESSOR,
            PowerGuids::PROC_THROTTLE_MIN,
            5,
        )?;
        self.set_ac_setting(
            id,
            PowerGuids::SUB_PROCESSOR,
            PowerGuids::PROC_THROTTLE_MAX,
            if is_cs2 { 100 } else { 99 },
        )?;
        if is_cs2 {
            self.set_ac_setting(
                id,
                PowerGuids::SUB_PROCESSOR,
                PowerGuids::PROC_FREQ_MAX,
                4900,
            )?;
        }
        self.enforce_io_power_settings(id, io_pack)?;
        Ok(id)
    }

    fn apply_gpu_limits(
        &self,
        gpu_index: u32,
        target: ProfileId,
        watts: u32,
        clock_mhz: Option<u32>,
        on_touched: &mut dyn FnMut(),
    ) -> Result<(), EngineError> {
        let idx = gpu_index.to_string();
        if target == ProfileId::Normal {
            self.hw
                .run_nvidia_smi(&["-i".into(), idx.clone(), "-rgc".into()])?;
            on_touched();
            self.hw.run_nvidia_smi(&[
                "-i".into(),
                idx,
                "-pl".into(),
                watts.to_string(),
            ])?;
        } else {
            self.hw.run_nvidia_smi(&[
                "-i".into(),
                idx.clone(),
                "-pl".into(),
                watts.to_string(),
            ])?;
            on_touched();
            let cap = clock_mhz.unwrap_or_else(|| target.spec().max_clock_mhz.unwrap_or(1800));
            self.hw.run_nvidia_smi(&[
                "-i".into(),
                idx,
                "-lgc".into(),
                format!("180,{cap}"),
            ])?;
        }
        Ok(())
    }

    /// Lightweight clock-only update used by Thermal Guard to step down or step back up
    /// without touching Windows power plans or rewriting restore targets.
    pub fn apply_clock_cap_only(&self, clock_mhz: u32) -> Result<(), EngineError> {
        if !self.is_writable() {
            return Err(EngineError::PermissionDenied);
        }
        let reading = self.hw.read_telemetry();
        let Some(gpu_index) = reading.gpu_index else {
            return Err(EngineError::Hardware(
                "Cannot confirm RTX 5090 index for thermal clock update.".into(),
            ));
        };
        let clamped = clock_mhz.clamp(1200, 2700);
        self.hw.run_nvidia_smi(&[
            "-i".into(),
            gpu_index.to_string(),
            "-lgc".into(),
            format!("180,{clamped}"),
        ])?;
        Ok(())
    }

    /// Remediate I/O Protection Pack on all existing managed plans + Corsair Slipstream HID guard.
    pub fn remediate_io_pack(&self, io_pack: &IoPackConfig) -> Result<ApplyOutcome, EngineError> {
        if !self.is_writable() {
            return Err(EngineError::PermissionDenied);
        }
        let plans = self.hw.list_plans()?;
        let mut updated_plans = 0usize;
        for plan in &plans {
            if is_managed_plan_name(&plan.name)
                || (io_pack.keep_balanced_core_parking && plan.id == PowerGuids::BALANCED)
            {
                self.enforce_io_power_settings(plan.id, io_pack)?;
                updated_plans += 1;
            }
        }
        let corsair_changed = if io_pack.guard_corsair_slipstream {
            self.hw.apply_corsair_hid_guard(true)?
        } else {
            false
        };
        Ok(ApplyOutcome {
            message: format!(
                "I/O Protection Pack verified across {updated_plans} plan(s){}.",
                if corsair_changed {
                    " and Corsair Slipstream MI_03/MI_04"
                } else {
                    ""
                }
            ),
            warning: false,
        })
    }

    pub fn apply(
        &self,
        target: ProfileId,
        custom_watts: Option<u32>,
        custom_clock_mhz: Option<u32>,
        io_pack: &IoPackConfig,
    ) -> Result<ApplyOutcome, EngineError> {
        if !self.is_writable() {
            return Err(EngineError::PermissionDenied);
        }
        let before = self.status();
        if let Some(ref err) = before.error {
            return Err(EngineError::Hardware(err.clone()));
        }
        let Some(ref before_plan) = before.plan else {
            return Err(EngineError::Hardware(
                "Cannot confirm the current plan or RTX 5090.".into(),
            ));
        };
        let Some(gpu_index) = before.gpu_index else {
            return Err(EngineError::Hardware(
                "Cannot confirm the current plan or RTX 5090.".into(),
            ));
        };
        if before.power_limit_w < 1.0 {
            return Err(EngineError::Hardware(
                "Cannot confirm the current plan or RTX 5090.".into(),
            ));
        }

        let plans = self.hw.list_plans()?;
        let saved = self.store.load_saved_state()?;
        let previous = before.active_profile;

        // Default fallback is Windows Balanced (preserving 9950X3D dual-CCD V-Cache core parking).
        let fallback_original = if io_pack.keep_balanced_core_parking {
            PowerGuids::BALANCED
        } else {
            PowerGuids::HIGH_PERF
        };
        let mut original = saved
            .as_ref()
            .and_then(|s| s.original_guid())
            .unwrap_or(fallback_original);
        if target != ProfileId::Normal
            && !is_managed_plan_name(&before_plan.name)
            && (saved.is_none()
                || saved.as_ref().map(|s| s.active_mode.as_str()) == Some("Normal"))
        {
            original = before_plan.id;
        }
        if !plans
            .iter()
            .any(|p| p.id == original && !is_managed_plan_name(&p.name))
        {
            return Err(EngineError::Hardware(
                "Original power plan is missing. No profile changes made.".into(),
            ));
        }
        if !plans.iter().any(|p| p.id == before_plan.id) {
            return Err(EngineError::Hardware(
                "Current plan changed. Refresh and retry.".into(),
            ));
        }

        let effective_watts = if target == ProfileId::Normal {
            600
        } else {
            custom_watts
                .unwrap_or_else(|| target.spec().watts)
                .clamp(400, 600)
        };
        let effective_clock = if target == ProfileId::Normal {
            None
        } else {
            Some(
                custom_clock_mhz
                    .or_else(|| target.spec().max_clock_mhz)
                    .unwrap_or(1800)
                    .clamp(1200, 2700),
            )
        };

        // Write restore target BEFORE running the first hardware command.
        let mut state = SavedState {
            original_power_plan: original.to_string(),
            original_gpu_power_limit_w: 600,
            active_mode: "Applying".to_string(),
            saved_at: Local::now().to_rfc3339(),
            boot: self.hw.boot_stamp(),
            wow_pending: false,
            imported: false,
        };
        self.store.save_saved_state(&state)?;

        let mut active_tried = false;
        let mut gpu_touched = false;

        let switch_res: Result<(), EngineError> = (|| {
            let goal = if target == ProfileId::Normal {
                if io_pack.keep_balanced_core_parking
                    && plans.iter().any(|p| p.id == PowerGuids::BALANCED)
                    && original == PowerGuids::BALANCED
                {
                    PowerGuids::BALANCED
                } else {
                    original
                }
            } else {
                self.configure_managed_plan(target, &plans, original, io_pack)?
            };

            if target == ProfileId::Normal {
                self.apply_gpu_limits(gpu_index, target, effective_watts, None, &mut || {
                    gpu_touched = true;
                })?;
            }
            active_tried = true;
            self.hw
                .run_powercfg(&["/setactive".into(), goal.to_string()])?;
            if target != ProfileId::Normal {
                self.apply_gpu_limits(
                    gpu_index,
                    target,
                    effective_watts,
                    effective_clock,
                    &mut || {
                        gpu_touched = true;
                    },
                )?;
            }

            // Allow NVIDIA telemetry cache to settle without repeating GPU writes.
            for tick in 0..=3 {
                let after = self.hw.read_telemetry();
                let plan_ok = after.plan.as_ref().map(|p| p.id) == Some(goal);
                let idx_ok = after.gpu_index == Some(gpu_index);
                let uuid_ok = before.gpu_uuid.is_empty() || before.gpu_uuid == after.gpu_uuid;
                if !plan_ok || !idx_ok || !uuid_ok {
                    return Err(EngineError::Hardware(
                        "GPU identity or Windows power plan changed during verification.".into(),
                    ));
                }
                if after.matches_watts(effective_watts) {
                    return Ok(());
                }
                if tick == 3 {
                    return Err(EngineError::Hardware(
                        "Live GPU limit did not match.".into(),
                    ));
                }
                thread::sleep(Duration::from_millis(120));
            }
            Ok(())
        })();

        if let Err(err) = switch_res {
            let mut partial = false;
            if active_tried {
                if self
                    .hw
                    .run_powercfg(&["/setactive".into(), before_plan.id.to_string()])
                    .is_err()
                {
                    partial = true;
                }
            }
            if gpu_touched {
                let rollback_ok = if let Some(prev_prof) = previous.filter(|_| !before.inferred) {
                    let prev_spec = prev_prof.spec();
                    self.apply_gpu_limits(
                        gpu_index,
                        prev_prof,
                        prev_spec.watts,
                        prev_spec.max_clock_mhz,
                        &mut || {},
                    )
                    .is_ok()
                } else {
                    let res = self.hw.run_nvidia_smi(&[
                        "-i".into(),
                        gpu_index.to_string(),
                        "-pl".into(),
                        (before.power_limit_w.round() as u32).to_string(),
                    ]);
                    partial = true;
                    res.is_ok()
                };
                if !rollback_ok {
                    partial = true;
                }
            }
            if !partial {
                if let (Some(prev_saved), Some(prev_prof)) = (&saved, previous) {
                    if prev_saved.active_mode == prev_prof.as_str() {
                        if self.store.save_saved_state(prev_saved).is_err() {
                            partial = true;
                        }
                    }
                }
            }
            let suffix = if partial {
                " Check the GPU and plan before retrying."
            } else {
                " Switch not confirmed."
            };
            return Err(EngineError::Hardware(format!("{err}{suffix}")));
        }

        state.active_mode = target.as_str().to_string();

        // v2 never creates new invasive Config.wtf edits; on Normal, cleanly restore any v1 backup.
        let mut warning_note: Option<String> = None;
        let mut restore_suffix = String::new();
        if target == ProfileId::Normal && self.store.has_wow_backup() {
            match self
                .store
                .restore_wow_backup_if_present(|| self.hw.is_wow_running())
            {
                Ok(None) => restore_suffix = " Original WoW backup restored.".to_string(),
                Ok(Some(msg)) => warning_note = Some(msg),
                Err(e) => warning_note = Some(format!("WoW backup restore skipped. {e}")),
            }
        }
        state.wow_pending = warning_note.is_some();

        if self.store.save_saved_state(&state).is_err() {
            return Ok(ApplyOutcome {
                message: "Hardware changed. Could not save status. Refresh before retrying.".into(),
                warning: true,
            });
        }

        if let Some(warn) = warning_note {
            Ok(ApplyOutcome {
                message: format!("Hardware applied. {warn}"),
                warning: true,
            })
        } else {
            Ok(ApplyOutcome {
                message: format!("{} applied.{restore_suffix}", target.spec().short_name),
                warning: false,
            })
        }
    }
}
