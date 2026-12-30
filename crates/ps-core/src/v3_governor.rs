use crate::v3_config::V3Config;
use crate::v3_thermal::ThermalGuard;
use crate::v3_types::{
    AiMode, ControlMode, FpsQuality, GameSessionKey, GovernorDecision, GovernorPhase,
    NormalizedRung, Observation, ResolvedGameTier, WorkloadKind, WorkloadState,
};
use std::collections::VecDeque;

const ANTI_FLAP_WINDOW_MS: u64 = 120_000;
const ANTI_FLAP_LATCH_REVERSALS: usize = 4;

const UP_CONFIRM_MS: u64 = 2_500;
const CALIBRATING_DOWN_CONFIRM_MS: u64 = 10_000;
const CRUISING_DOWN_CONFIRM_MS: u64 = 18_000;
const BOUNCE_BACK_WINDOW_MS: u64 = 10_000;
const CALIBRATION_MIN_SESSION_MS: u64 = 15_000;
const CALIBRATION_SETTLE_MS: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CommittedAutoStep {
    at_ms: u64,
    dir: i8, // +1 up, -1 down
    from_rung: u8,
    to_rung: u8,
}

/// Anti-flap ratchet keyed by `(pid, start_time, gpu_uuid)`.
/// Counts sign reversals of **committed automatic nonzero** steps in rolling `120_000 ms`.
/// On the 4th reversal, latches at the **higher of the last two adjacent rungs**.
/// Excludes holds, manual requests, thermal clamps, failed writes, and recovery actions.
#[derive(Debug, Clone, Default)]
pub struct AntiFlapRatchet {
    session_key: Option<GameSessionKey>,
    steps: VecDeque<CommittedAutoStep>,
    latched_rung: Option<u8>,
}

impl AntiFlapRatchet {
    pub fn bind_session(&mut self, key: Option<&GameSessionKey>) {
        if self.session_key.as_ref() != key {
            self.session_key = key.cloned();
            self.steps.clear();
            self.latched_rung = None;
        }
    }

    pub fn clear(&mut self) {
        self.session_key = None;
        self.steps.clear();
        self.latched_rung = None;
    }

    pub fn latched_rung(&self) -> Option<u8> {
        self.latched_rung
    }

    pub fn reversal_count(&self, now_ms: u64) -> usize {
        let cutoff = now_ms.saturating_sub(ANTI_FLAP_WINDOW_MS);
        let mut reversals = 0usize;
        let mut prev_dir: Option<i8> = None;
        for step in &self.steps {
            if step.at_ms < cutoff {
                continue;
            }
            if let Some(pd) = prev_dir {
                if pd != step.dir {
                    reversals += 1;
                }
            }
            prev_dir = Some(step.dir);
        }
        reversals
    }

    /// Record a committed automatic nonzero step. Never call for holds, manual, thermal,
    /// failed writes, or recovery actions.
    pub fn record_committed_auto_step(&mut self, now_ms: u64, from_rung: u8, to_rung: u8) {
        if from_rung == to_rung {
            return;
        }
        let dir = if to_rung > from_rung { 1 } else { -1 };

        let cutoff = now_ms.saturating_sub(ANTI_FLAP_WINDOW_MS);
        while let Some(front) = self.steps.front() {
            if front.at_ms < cutoff {
                self.steps.pop_front();
            } else {
                break;
            }
        }

        self.steps.push_back(CommittedAutoStep {
            at_ms: now_ms,
            dir,
            from_rung,
            to_rung,
        });

        let reversals = self.reversal_count(now_ms);
        if reversals >= ANTI_FLAP_LATCH_REVERSALS {
            let latch = from_rung.max(to_rung);
            self.latched_rung = Some(match self.latched_rung {
                Some(existing) => existing.max(latch),
                None => latch,
            });
        }
    }
}

fn initial_game_rung(rungs: &[NormalizedRung; 6]) -> u8 {
    for idx in (2..=4).rev() {
        if rungs[idx].available {
            return idx as u8;
        }
    }
    5
}

fn format_watts_suffix(gpu_power_mw: Option<u32>) -> String {
    match gpu_power_mw {
        Some(mw) => format!(", {:.0} W", mw as f64 / 1000.0),
        None => String::new(),
    }
}

/// Pure deterministic smart-transmission adaptive governor.
/// Never touches hardware directly; always intersects `ThermalGuard` last.
#[derive(Debug, Clone)]
pub struct AdaptiveGovernor {
    control_mode: ControlMode,
    manual_rung: Option<u8>,
    current_proposed_rung: u8,
    step_up_since_ms: Option<u64>,
    step_down_since_ms: Option<u64>,
    shadow_ratchet: AntiFlapRatchet,
    live_ratchet: AntiFlapRatchet,
    last_now_ms: Option<u64>,
    dry_run_locked: bool,
    // v3.3 smart-transmission game session state
    in_game: bool,
    active_game_session: Option<GameSessionKey>,
    session_started_ms: Option<u64>,
    calibrating: bool,
    last_step_ms: Option<u64>,
    last_downshift_check: Option<(u64, u8, f64)>,
}

impl AdaptiveGovernor {
    pub fn new(dry_run_locked: bool) -> Self {
        Self {
            control_mode: ControlMode::Auto,
            manual_rung: None,
            current_proposed_rung: 2,
            step_up_since_ms: None,
            step_down_since_ms: None,
            shadow_ratchet: AntiFlapRatchet::default(),
            live_ratchet: AntiFlapRatchet::default(),
            last_now_ms: None,
            dry_run_locked,
            in_game: false,
            active_game_session: None,
            session_started_ms: None,
            calibrating: false,
            last_step_ms: None,
            last_downshift_check: None,
        }
    }

    pub fn set_control_mode(&mut self, mode: ControlMode) {
        self.control_mode = mode;
        if mode == ControlMode::Auto {
            self.manual_rung = None;
        } else if self.manual_rung.is_none() {
            self.manual_rung = Some(self.current_proposed_rung);
        }
        self.reset_confirm_timers();
    }

    pub fn select_manual_rung(&mut self, rung: u8) {
        let clamped = rung.min(5);
        self.control_mode = ControlMode::Manual;
        self.manual_rung = Some(clamped);
        self.reset_confirm_timers();
    }

    pub fn control_mode(&self) -> ControlMode {
        self.control_mode
    }

    pub fn manual_rung(&self) -> Option<u8> {
        self.manual_rung
    }

    pub fn reset_policy(&mut self) {
        self.shadow_ratchet.clear();
        self.live_ratchet.clear();
        self.clear_game_session();
        self.reset_confirm_timers();
    }

    /// Record a **verified live** committed automatic nonzero step.
    /// Separate from shadow replay history!
    pub fn record_verified_live_auto_step(
        &mut self,
        session: Option<&GameSessionKey>,
        now_ms: u64,
        from_rung: u8,
        to_rung: u8,
        is_manual: bool,
        is_thermal_clamp: bool,
        is_recovery: bool,
    ) {
        if is_manual || is_thermal_clamp || is_recovery {
            return;
        }
        self.live_ratchet.bind_session(session);
        self.live_ratchet
            .record_committed_auto_step(now_ms, from_rung, to_rung);
    }

    fn reset_confirm_timers(&mut self) {
        self.step_up_since_ms = None;
        self.step_down_since_ms = None;
    }

    fn clear_game_session(&mut self) {
        self.in_game = false;
        self.active_game_session = None;
        self.session_started_ms = None;
        self.calibrating = false;
        self.last_step_ms = None;
        self.last_downshift_check = None;
    }

    fn check_freeze(obs: &Observation, workload: &WorkloadState) -> Option<String> {
        if workload.in_focus_grace {
            return Some("Focus lost · holding during 8s grace.".into());
        }
        if obs.fps_resize_gap {
            return Some("Display/resize gap · re-warming frame cadence.".into());
        }
        if let Some(gpu_util) = obs.gpu_util_pct {
            if gpu_util < 35.0 {
                return Some(format!(
                    "Low GPU load ({gpu_util:.0}%) · menu/loading freeze active."
                ));
            }
            // Sustained ~30 or ~60 (including 59.94) cadence bands with moderate/low GPU load.
            if obs.fps_quality == FpsQuality::Qualified {
                if let Some(fps) = obs.fps_p50 {
                    let near_30 = (28.5..=31.5).contains(&fps);
                    let near_60 = (58.0..=61.5).contains(&fps);
                    if (near_30 || near_60) && gpu_util < 55.0 {
                        return Some(format!(
                            "Menu/cap cadence band ({fps:.1} FPS, GPU {gpu_util:.0}%) · holding."
                        ));
                    }
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate(
        &mut self,
        obs: &Observation,
        workload: &WorkloadState,
        cfg: &V3Config,
        rungs: &[NormalizedRung; 6],
        thermal: &mut ThermalGuard,
        verified_rung: Option<u8>,
    ) -> GovernorDecision {
        // Always update thermal guard first so heat history tracks every sample & mode.
        thermal.update(obs);

        let is_dry_run = self.dry_run_locked || cfg.dry_run;
        let dry_run_line = if is_dry_run {
            "Dry run · observing without changing clocks".to_string()
        } else {
            "Live control enabled".to_string()
        };

        // Reset confirmation timers on clock discontinuity/gap.
        if let Some(prev) = self.last_now_ms {
            if obs.session_discontinuity || obs.now_ms < prev {
                self.reset_confirm_timers();
            }
        }
        let time_advanced = self.last_now_ms.map_or(true, |p| obs.now_ms > p);
        self.last_now_ms = Some(obs.now_ms);

        let fg_exe = obs.foreground.exe.as_deref().unwrap_or("");

        // Bind ratchets and smart-transmission session tracking to the active game session.
        let mut just_entered_game = false;
        if workload.observed_kind == WorkloadKind::Game {
            self.shadow_ratchet
                .bind_session(workload.session_key.as_ref());
            self.live_ratchet
                .bind_session(workload.session_key.as_ref());

            if !self.in_game || self.active_game_session != workload.session_key {
                just_entered_game = true;
                self.in_game = true;
                self.active_game_session = workload.session_key.clone();
                self.session_started_ms = Some(obs.now_ms);
                self.last_step_ms = None;
                self.last_downshift_check = None;
                self.reset_confirm_timers();

                if workload.suggested_game_tier == Some(ResolvedGameTier::Competitive) {
                    self.current_proposed_rung = 5;
                    self.calibrating = false;
                } else if let Some(learned) = cfg.lookup_learned_rung(fg_exe) {
                    self.current_proposed_rung = learned;
                    self.calibrating = false;
                } else {
                    self.current_proposed_rung = initial_game_rung(rungs);
                    self.calibrating = true;
                }
            }
        } else {
            self.shadow_ratchet.clear();
            self.live_ratchet.clear();
            self.clear_game_session();
            self.reset_confirm_timers();
        }

        // Manual intent overrides governor proposal (but NOT thermal ceiling!).
        if self.control_mode == ControlMode::Manual {
            let requested = self.manual_rung.unwrap_or(self.current_proposed_rung).min(5);
            let constrained = thermal.constrain(
                requested,
                obs.now_ms,
                rungs,
                verified_rung.unwrap_or(requested),
            );
            let phase = if constrained.clamped_by_thermal {
                GovernorPhase::ThermalLimit
            } else {
                GovernorPhase::Locked
            };
            let phase_label = phase.label().to_string();
            let reason = if let Some(ref br) = constrained.blocked_reason {
                format!("Manual R{requested} · {br}")
            } else if is_dry_run {
                format!("Manual R{requested} selected (observe-only).")
            } else {
                format!("Manual R{requested} active.")
            };

            return GovernorDecision {
                observed_workload: workload.observed_kind,
                control_mode: ControlMode::Manual,
                user_intent_rung: Some(requested),
                proposed_rung: requested,
                ceiling_rung: constrained.ceiling_rung,
                effective_rung: constrained.rung,
                constrained: constrained.clone(),
                verified_rung,
                is_dry_run,
                is_clamped: constrained.clamped_by_thermal,
                is_stabilized: false,
                is_frozen: false,
                freeze_reason: None,
                cpu_bottleneck_uncertain: false,
                resolved_game_tier: workload.suggested_game_tier,
                tier_tentative: workload.tier_tentative,
                phase,
                phase_label,
                target_fps: None,
                learned_rung_update: None,
                reason,
                dry_run_line,
            };
        }

        // Automatic governor proposal by observed workload.
        let mut is_frozen = false;
        let mut freeze_reason = None;
        let mut cpu_bottleneck_uncertain = false;
        let mut is_stabilized = false;
        let mut phase = GovernorPhase::Idle;
        let mut target_fps_out: Option<f64> = None;
        let mut pending_learned_update: Option<(String, u8)> = None;
        let mut reason;

        let prev_rung = self.current_proposed_rung;
        let mut next_rung = prev_rung;

        let active_ratchet_latched = if is_dry_run {
            self.shadow_ratchet.latched_rung()
        } else {
            self.live_ratchet.latched_rung()
        };

        match workload.observed_kind {
            WorkloadKind::Idle => {
                next_rung = 0;
                phase = GovernorPhase::Idle;
                reason = if is_dry_run {
                    "Would release to R0 · Idle quiet.".into()
                } else {
                    "Releasing to R0 · Idle quiet.".into()
                };
            }
            WorkloadKind::Desktop => {
                next_rung = 1;
                phase = GovernorPhase::Idle;
                reason = if is_dry_run {
                    "Would hold R1 · Desktop calm.".into()
                } else {
                    "Holding R1 · Desktop calm.".into()
                };
            }
            WorkloadKind::Media => {
                next_rung = 1;
                phase = GovernorPhase::Idle;
                reason = if is_dry_run {
                    "Would hold R1 · Media playback.".into()
                } else {
                    "Holding R1 · Media playback.".into()
                };
            }
            WorkloadKind::LocalAi => {
                next_rung = match cfg.ai_mode {
                    AiMode::Efficiency => 4,
                    AiMode::Max => 5,
                    AiMode::Whisper => 2,
                };
                phase = GovernorPhase::Cruising;
                reason = if is_dry_run {
                    format!("Would target R{next_rung} · {} ({:?}).", workload.label, cfg.ai_mode)
                } else {
                    format!("{} ({:?}) at R{next_rung}.", workload.label, cfg.ai_mode)
                };
            }
            WorkloadKind::Game => {
                let tier = workload.suggested_game_tier;
                let declared_cap = cfg.lookup_game_fps_cap(fg_exe);
                let display_hz = obs
                    .foreground
                    .refresh_hz()
                    .or_else(|| obs.active_display.as_ref().and_then(|d| d.refresh_hz()));

                // Compute display/tier FPS target for UI & smart shifting (never for Competitive).
                if let Some(t) = tier {
                    match t {
                        ResolvedGameTier::Smooth => {
                            if let Some(hz) = display_hz {
                                let eff_hz = declared_cap.map_or(hz, |c| hz.min(c));
                                target_fps_out = Some(0.95 * eff_hz);
                            }
                        }
                        ResolvedGameTier::Heavy => {
                            let floor = declared_cap.unwrap_or(60.0).min(60.0);
                            target_fps_out = Some(floor * 1.05);
                        }
                        ResolvedGameTier::Competitive => {
                            target_fps_out = None;
                        }
                    }
                }

                // Explicit Competitive override locks R5 hands-off mid-match (thermal still applies).
                if tier == Some(ResolvedGameTier::Competitive) {
                    self.reset_confirm_timers();
                    self.calibrating = false;
                    self.last_downshift_check = None;
                    next_rung = 5;
                    phase = GovernorPhase::Locked;
                    if obs.fps_quality == FpsQuality::Qualified {
                        if let Some(gpu_util) = obs.gpu_util_pct {
                            if gpu_util < 60.0 {
                                cpu_bottleneck_uncertain = true;
                                reason = format!(
                                    "Competitive locked (R5) · GPU at {gpu_util:.0}%, uncertain headroom."
                                );
                            } else {
                                reason = "Competitive locked (R5) · hands-off during match.".into();
                            }
                        } else {
                            reason = "Competitive locked (R5) · hands-off during match.".into();
                        }
                    } else {
                        reason = format!(
                            "Competitive locked (R5) · FPS {:?}, hands-off during match.",
                            obs.fps_quality
                        );
                    }
                } else if let Some(fr) = Self::check_freeze(obs, workload) {
                    // Never stay trapped at R0/R1 on game entry: `prev_rung` is already R4/learned.
                    is_frozen = true;
                    freeze_reason = Some(fr.clone());
                    self.reset_confirm_timers();
                    phase = if self.calibrating {
                        GovernorPhase::Calibrating
                    } else {
                        GovernorPhase::Cruising
                    };
                    reason = fr;
                } else if obs.shared_gpu_busy {
                    self.reset_confirm_timers();
                    phase = if self.calibrating {
                        GovernorPhase::Calibrating
                    } else {
                        GovernorPhase::Cruising
                    };
                    reason = format!(
                        "Shared GPU workload active · holding R{prev_rung} on ambiguous ownership."
                    );
                } else if let Some(latched) = active_ratchet_latched {
                    is_stabilized = true;
                    next_rung = latched;
                    self.calibrating = false;
                    self.reset_confirm_timers();
                    phase = GovernorPhase::Stabilized;
                    reason = format!("Stabilized at R{latched} after repeated reversals.");
                } else if obs.fps_quality != FpsQuality::Qualified {
                    // Missing/warming/stale/denied/lost FPS: hold initial game rung (R4 or learned).
                    // NEVER downshift without qualified FPS!
                    self.reset_confirm_timers();
                    phase = if self.calibrating {
                        GovernorPhase::Calibrating
                    } else {
                        GovernorPhase::Cruising
                    };
                    let advisory = if obs.gpu_util_pct.map_or(false, |u| u >= 92.0) {
                        "high GPU load (advisory only)"
                    } else {
                        "holding without FPS"
                    };
                    reason = if self.calibrating {
                        format!(
                            "Calibrating at R{prev_rung} · FPS {:?}, {advisory}.",
                            obs.fps_quality
                        )
                    } else {
                        format!("FPS {:?} · {advisory}, holding R{prev_rung}.", obs.fps_quality)
                    };
                } else if obs.fps_frame_gen_or_cap_suspected {
                    self.reset_confirm_timers();
                    phase = if self.calibrating {
                        GovernorPhase::Calibrating
                    } else {
                        GovernorPhase::Cruising
                    };
                    reason = format!("Frame cap/generation suspected · holding R{prev_rung}.");
                } else {
                    // Qualified FPS for Smooth (ALL displays, including 240/330/360 Hz) or Heavy.
                    let (target_fps, floor_fps, down_case_a_p50, down_case_a_low) = match tier {
                        Some(ResolvedGameTier::Smooth) => {
                            let Some(hz) = display_hz else {
                                self.reset_confirm_timers();
                                phase = if self.calibrating {
                                    GovernorPhase::Calibrating
                                } else {
                                    GovernorPhase::Cruising
                                };
                                return self.finish_decision(
                                    obs,
                                    workload,
                                    rungs,
                                    thermal,
                                    verified_rung,
                                    is_dry_run,
                                    dry_run_line,
                                    prev_rung,
                                    is_stabilized,
                                    is_frozen,
                                    freeze_reason,
                                    cpu_bottleneck_uncertain,
                                    phase,
                                    target_fps_out,
                                    None,
                                    format!("Unknown refresh rate · holding R{prev_rung}."),
                                );
                            };
                            let eff_hz = declared_cap.map_or(hz, |c| hz.min(c));
                            (0.95 * eff_hz, 0.82 * eff_hz, 0.98 * eff_hz, 0.88 * eff_hz)
                        }
                        Some(ResolvedGameTier::Heavy) => {
                            let floor = declared_cap.unwrap_or(60.0).min(60.0);
                            (floor * 1.05, floor, floor * 1.35, floor * 1.15)
                        }
                        _ => {
                            self.reset_confirm_timers();
                            phase = if self.calibrating {
                                GovernorPhase::Calibrating
                            } else {
                                GovernorPhase::Cruising
                            };
                            return self.finish_decision(
                                obs,
                                workload,
                                rungs,
                                thermal,
                                verified_rung,
                                is_dry_run,
                                dry_run_line,
                                prev_rung,
                                is_stabilized,
                                is_frozen,
                                freeze_reason,
                                cpu_bottleneck_uncertain,
                                phase,
                                target_fps_out,
                                None,
                                format!("No FPS target for display · holding R{prev_rung}."),
                            );
                        }
                    };

                    let down_ms = if self.calibrating {
                        CALIBRATING_DOWN_CONFIRM_MS
                    } else {
                        CRUISING_DOWN_CONFIRM_MS
                    };
                    let p50 = obs.fps_p50.unwrap_or(0.0);
                    let low = obs.fps_low_p99.unwrap_or(0.0);
                    let gpu_util = obs.gpu_util_pct;
                    let watts_sfx = format_watts_suffix(obs.gpu_power_mw);

                    // 1. Bounce-back guard after inverse-redline downshift (10s window, >6% FPS drop).
                    let mut bounced_back = false;
                    reason = String::new();
                    if let Some((down_at, from_rung, baseline_fps)) = self.last_downshift_check {
                        if obs.now_ms.saturating_sub(down_at) <= BOUNCE_BACK_WINDOW_MS {
                            if baseline_fps > 0.0 && p50 < baseline_fps * 0.94 {
                                bounced_back = true;
                                next_rung = from_rung;
                                self.calibrating = false;
                                self.last_downshift_check = None;
                                self.last_step_ms = Some(obs.now_ms);
                                self.reset_confirm_timers();
                                phase = GovernorPhase::Upshifting;
                                if !fg_exe.is_empty() && from_rung >= 2 {
                                    pending_learned_update =
                                        Some((fg_exe.to_ascii_lowercase(), from_rung));
                                }
                                reason = if is_dry_run {
                                    format!(
                                        "Would bounce back to R{from_rung} · {p50:.0} FPS dropped >6% below {baseline_fps:.0} FPS{watts_sfx}."
                                    )
                                } else {
                                    format!(
                                        "Bounced back to R{from_rung} · {p50:.0} FPS dropped >6% below {baseline_fps:.0} FPS{watts_sfx}."
                                    )
                                };
                            }
                        } else {
                            self.last_downshift_check = None;
                        }
                    }

                    if !bounced_back {
                        let floor_rung = if cfg.nvenc_stream_bonus
                            && obs.video_encode_pct.unwrap_or(0.0) >= 15.0
                        {
                            3
                        } else {
                            2
                        };

                        let below_target = p50 < target_fps || low < floor_fps;
                        let can_upshift = match gpu_util {
                            Some(u) if u >= 60.0 => true,
                            Some(u) if prev_rung == 2 && p50 < floor_fps && u >= 45.0 => true,
                            _ => false,
                        };

                        let case_a_headroom = p50 >= down_case_a_p50 && low >= down_case_a_low;
                        let case_b_cpu_excess = prev_rung >= 4
                            && gpu_util.map_or(false, |u| u < 55.0)
                            && p50 >= 45.0
                            && low >= 0.85 * p50
                            && obs.gpu_power_mw.map_or(true, |mw| mw >= 120_000);

                        if prev_rung < 2 {
                            // Escape R0/R1 immediately to R2 regardless of GPU utilization.
                            self.reset_confirm_timers();
                            next_rung = 2;
                            self.last_step_ms = Some(obs.now_ms);
                            phase = GovernorPhase::Upshifting;
                            reason = if is_dry_run {
                                format!("Would shift up to R2 · exiting low gear for game ({p50:.0} FPS).")
                            } else {
                                format!("Shifting up to R2 · exiting low gear for game ({p50:.0} FPS).")
                            };
                        } else if below_target && can_upshift {
                            self.step_down_since_ms = None;
                            let u = gpu_util.unwrap_or(0.0);
                            if prev_rung < 5 {
                                phase = GovernorPhase::Upshifting;
                                if time_advanced {
                                    let since = *self.step_up_since_ms.get_or_insert(obs.now_ms);
                                    if obs.now_ms.saturating_sub(since) >= UP_CONFIRM_MS {
                                        next_rung = (prev_rung + 1).min(5);
                                        self.step_up_since_ms = None;
                                        self.last_step_ms = Some(obs.now_ms);
                                    }
                                }
                                reason = if is_dry_run {
                                    format!(
                                        "Would choose R{next_rung} · {p50:.0} FPS (low {low:.0}), GPU {u:.0}%{watts_sfx}."
                                    )
                                } else {
                                    format!(
                                        "Upshifting to R{next_rung} · {p50:.0} FPS (low {low:.0}), GPU {u:.0}%{watts_sfx}."
                                    )
                                };
                            } else {
                                self.step_up_since_ms = None;
                                phase = if self.calibrating {
                                    GovernorPhase::Calibrating
                                } else {
                                    GovernorPhase::Cruising
                                };
                                reason = format!(
                                    "Holding R5 · {p50:.0} FPS (low {low:.0}), GPU {u:.0}%{watts_sfx}."
                                );
                            }
                        } else if (case_a_headroom || case_b_cpu_excess) && prev_rung > floor_rung {
                            self.step_up_since_ms = None;
                            if case_b_cpu_excess {
                                cpu_bottleneck_uncertain = true;
                            }
                            phase = GovernorPhase::Downshifting;
                            if time_advanced {
                                let since = *self.step_down_since_ms.get_or_insert(obs.now_ms);
                                if obs.now_ms.saturating_sub(since) >= down_ms {
                                    next_rung = prev_rung.saturating_sub(1).max(floor_rung);
                                    self.step_down_since_ms = None;
                                    self.last_step_ms = Some(obs.now_ms);
                                    self.last_downshift_check = Some((obs.now_ms, prev_rung, p50));
                                }
                            }
                            let label = if case_b_cpu_excess {
                                "excess power while CPU-bound"
                            } else {
                                "refresh ceiling headroom"
                            };
                            reason = if is_dry_run {
                                format!(
                                    "Would step down to R{next_rung} · {p50:.0} FPS{watts_sfx} ({label})."
                                )
                            } else {
                                format!(
                                    "Stepping down to R{next_rung} · {p50:.0} FPS{watts_sfx} ({label})."
                                )
                            };
                        } else if below_target {
                            // GPU util < 60% (or unavailable) and Case B did not apply.
                            self.step_up_since_ms = None;
                            self.step_down_since_ms = None;
                            cpu_bottleneck_uncertain = true;
                            phase = if self.calibrating {
                                GovernorPhase::Calibrating
                            } else {
                                GovernorPhase::Cruising
                            };
                            reason = match gpu_util {
                                Some(u) => format!(
                                    "Holding R{prev_rung} · GPU at {u:.0}%, uncertain headroom (not upshifting below 60%){watts_sfx}."
                                ),
                                None => format!(
                                    "Holding R{prev_rung} · GPU utilization unavailable, uncertain headroom."
                                ),
                            };
                        } else {
                            self.reset_confirm_timers();
                            phase = if self.calibrating {
                                GovernorPhase::Calibrating
                            } else {
                                GovernorPhase::Cruising
                            };
                            reason = if case_a_headroom && prev_rung <= floor_rung {
                                format!(
                                    "Holding R{prev_rung} · {p50:.0} FPS at gear floor{watts_sfx}."
                                )
                            } else {
                                format!(
                                    "Holding R{prev_rung} · {p50:.0} FPS (low {low:.0}) in target band{watts_sfx}."
                                )
                            };
                        }

                        if just_entered_game && self.calibrating && next_rung == prev_rung {
                            phase = GovernorPhase::Calibrating;
                        }

                        // Complete calibration and persist learned gear when settled.
                        let session_elapsed = obs
                            .now_ms
                            .saturating_sub(self.session_started_ms.unwrap_or(obs.now_ms));
                        let since_last_step = self
                            .last_step_ms
                            .map_or(session_elapsed, |s| obs.now_ms.saturating_sub(s));
                        if session_elapsed >= CALIBRATION_MIN_SESSION_MS
                            && since_last_step >= CALIBRATION_SETTLE_MS
                            && self.step_up_since_ms.is_none()
                            && self.step_down_since_ms.is_none()
                        {
                            self.calibrating = false;
                            if matches!(phase, GovernorPhase::Calibrating) {
                                phase = GovernorPhase::Cruising;
                            }
                            if !fg_exe.is_empty() && next_rung >= 2 {
                                pending_learned_update =
                                    Some((fg_exe.to_ascii_lowercase(), next_rung));
                            }
                        }
                    }
                }
            }
        }

        // Update shadow anti-flap ratchet ONLY for simulated automatic nonzero game steps
        // that were NOT frozen, NOT thermal-clamped, and NOT manual.
        let thermal_ceiling = thermal.active_ceiling_rung();
        let would_be_thermal_clamped =
            thermal_ceiling.map_or(false, |c| next_rung > c || next_rung == 0);
        if is_dry_run
            && workload.observed_kind == WorkloadKind::Game
            && workload.suggested_game_tier != Some(ResolvedGameTier::Competitive)
            && !is_frozen
            && !would_be_thermal_clamped
            && next_rung != prev_rung
        {
            self.shadow_ratchet
                .record_committed_auto_step(obs.now_ms, prev_rung, next_rung);
            if let Some(latched) = self.shadow_ratchet.latched_rung() {
                is_stabilized = true;
                next_rung = latched;
                self.calibrating = false;
                phase = GovernorPhase::Stabilized;
                reason = format!("Stabilized at R{latched} after 4th reversal in 120s.");
            }
        }

        self.current_proposed_rung = next_rung;

        self.finish_decision(
            obs,
            workload,
            rungs,
            thermal,
            verified_rung,
            is_dry_run,
            dry_run_line,
            next_rung,
            is_stabilized,
            is_frozen,
            freeze_reason,
            cpu_bottleneck_uncertain,
            phase,
            target_fps_out,
            pending_learned_update,
            reason,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_decision(
        &self,
        obs: &Observation,
        workload: &WorkloadState,
        rungs: &[NormalizedRung; 6],
        thermal: &mut ThermalGuard,
        verified_rung: Option<u8>,
        is_dry_run: bool,
        dry_run_line: String,
        proposed_rung: u8,
        is_stabilized: bool,
        is_frozen: bool,
        freeze_reason: Option<String>,
        cpu_bottleneck_uncertain: bool,
        phase: GovernorPhase,
        target_fps: Option<f64>,
        pending_learned_update: Option<(String, u8)>,
        mut reason: String,
    ) -> GovernorDecision {
        // Thermal guard ALWAYS intersects LAST.
        let constrained = thermal.constrain(
            proposed_rung,
            obs.now_ms,
            rungs,
            verified_rung.unwrap_or(self.current_proposed_rung),
        );
        if let Some(ref br) = constrained.blocked_reason {
            reason = format!("{reason} · {br}");
        }

        let final_phase = if constrained.clamped_by_thermal {
            GovernorPhase::ThermalLimit
        } else {
            phase
        };
        let phase_label = final_phase.label().to_string();

        let learned_rung_update = if !is_dry_run
            && !constrained.clamped_by_thermal
            && !is_frozen
            && constrained.rung >= 2
        {
            pending_learned_update.map(|(exe, _)| (exe, constrained.rung))
        } else {
            None
        };

        GovernorDecision {
            observed_workload: workload.observed_kind,
            control_mode: ControlMode::Auto,
            user_intent_rung: None,
            proposed_rung,
            ceiling_rung: constrained.ceiling_rung,
            effective_rung: constrained.rung,
            constrained: constrained.clone(),
            verified_rung,
            is_dry_run,
            is_clamped: constrained.clamped_by_thermal,
            is_stabilized,
            is_frozen,
            freeze_reason,
            cpu_bottleneck_uncertain,
            resolved_game_tier: workload.suggested_game_tier,
            tier_tentative: workload.tier_tentative,
            phase: final_phase,
            phase_label,
            target_fps,
            learned_rung_update,
            reason,
            dry_run_line,
        }
    }
}
