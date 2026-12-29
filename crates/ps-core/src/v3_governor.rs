use crate::v3_config::V3Config;
use crate::v3_thermal::ThermalGuard;
use crate::v3_types::{
    AiMode, ControlMode, FpsQuality, GameSessionKey, GovernorDecision, NormalizedRung,
    Observation, ResolvedGameTier, WorkloadKind, WorkloadState,
};
use std::collections::VecDeque;

const ANTI_FLAP_WINDOW_MS: u64 = 120_000;
const ANTI_FLAP_LATCH_REVERSALS: usize = 4;

const SMOOTH_UP_CONFIRM_MS: u64 = 3_000;
const SMOOTH_DOWN_CONFIRM_MS: u64 = 25_000;
const HEAVY_UP_CONFIRM_MS: u64 = 3_000;
const HEAVY_DOWN_CONFIRM_MS: u64 = 30_000;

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

        // Prune expired steps outside the rolling 120s window.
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
            // Higher of the last two adjacent rungs (from_rung vs to_rung).
            let latch = from_rung.max(to_rung);
            self.latched_rung = Some(match self.latched_rung {
                Some(existing) => existing.max(latch),
                None => latch,
            });
        }
    }
}

/// Pure deterministic shadow/adaptive governor.
/// Never touches hardware; Phase 1–3 always run with `is_dry_run = true`.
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
        self.reset_confirm_timers();
    }

    /// Record a **verified live** committed automatic nonzero step (Phase 4+ only).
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

        // Bind ratchets to the current game session (clearing on confirmed exit).
        if workload.observed_kind == WorkloadKind::Game {
            self.shadow_ratchet
                .bind_session(workload.session_key.as_ref());
            self.live_ratchet
                .bind_session(workload.session_key.as_ref());
        } else {
            self.shadow_ratchet.clear();
            self.live_ratchet.clear();
            self.reset_confirm_timers();
        }

        let active_ratchet = if is_dry_run {
            &self.shadow_ratchet
        } else {
            &self.live_ratchet
        };

        // Manual intent overrides governor proposal (but NOT thermal ceiling!).
        if self.control_mode == ControlMode::Manual {
            let requested = self.manual_rung.unwrap_or(self.current_proposed_rung).min(5);
            let constrained = thermal.constrain(
                requested,
                obs.now_ms,
                rungs,
                verified_rung.unwrap_or(requested),
            );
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
                reason,
                dry_run_line,
            };
        }

        // Automatic governor proposal by observed workload.
        let mut is_frozen = false;
        let mut freeze_reason = None;
        let mut cpu_bottleneck_uncertain = false;
        let mut is_stabilized = active_ratchet.latched_rung().is_some();
        let mut reason;

        let prev_rung = self.current_proposed_rung;
        let mut next_rung = prev_rung;

        match workload.observed_kind {
            WorkloadKind::Idle => {
                next_rung = 0;
                reason = if is_dry_run {
                    "Would release to R0 · Idle quiet.".into()
                } else {
                    "Releasing to R0 · Idle quiet.".into()
                };
            }
            WorkloadKind::Desktop => {
                next_rung = 1;
                reason = if is_dry_run {
                    "Would hold R1 · Desktop calm.".into()
                } else {
                    "Holding R1 · Desktop calm.".into()
                };
            }
            WorkloadKind::Media => {
                next_rung = 1;
                reason = if is_dry_run {
                    "Would hold R1 · Media playback.".into()
                } else {
                    "Holding R1 · Media playback.".into()
                };
            }
            WorkloadKind::LocalAi => {
                next_rung = match cfg.ai_mode {
                    AiMode::Efficiency => 3,
                    AiMode::Max => 5,
                    AiMode::Whisper => 1,
                };
                reason = if is_dry_run {
                    format!("Would target R{next_rung} · Local AI ({:?}).", cfg.ai_mode)
                } else {
                    format!("Local AI ({:?}) at R{next_rung}.", cfg.ai_mode)
                };
            }
            WorkloadKind::Game => {
                let tier = workload.suggested_game_tier;

                // Check freeze conditions FIRST (always beat missing-FPS fallback and latches!).
                if let Some(fr) = Self::check_freeze(obs, workload) {
                    is_frozen = true;
                    freeze_reason = Some(fr.clone());
                    self.reset_confirm_timers();
                    reason = fr;
                } else if obs.shared_gpu_busy {
                    // Never reduce shared resources on ambiguous ownership.
                    self.reset_confirm_timers();
                    reason = format!(
                        "Shared GPU workload active · holding R{prev_rung} on ambiguous ownership."
                    );
                } else if tier == Some(ResolvedGameTier::Competitive) {
                    // Competitive games unlock immediately to R5 (full default envelope, no clock
                    // cap) and stay hands-off during the match; thermal ceiling still constrains R5.
                    self.reset_confirm_timers();
                    next_rung = 5;
                    if obs.fps_quality == FpsQuality::Qualified {
                        if let Some(gpu_util) = obs.gpu_util_pct {
                            if gpu_util < 80.0 {
                                cpu_bottleneck_uncertain = true;
                                reason = format!(
                                    "Competitive unlocked (R5) · GPU at {gpu_util:.0}%, uncertain headroom."
                                );
                            } else {
                                reason =
                                    "Competitive unlocked (R5) · hands-off during match.".into();
                            }
                        } else {
                            reason = "Competitive unlocked (R5) · hands-off during match.".into();
                        }
                    } else {
                        reason = format!(
                            "Competitive unlocked (R5) · FPS {:?}, hands-off during match.",
                            obs.fps_quality
                        );
                    }
                } else if let Some(latched) = active_ratchet.latched_rung() {
                    is_stabilized = true;
                    next_rung = latched;
                    self.reset_confirm_timers();
                    reason = format!("Stabilized at R{latched} after repeated reversals.");
                } else if obs.fps_quality != FpsQuality::Qualified {
                    // Missing/warming/stale/denied/lost FPS: NEVER downshift on telemetry!
                    self.reset_confirm_timers();
                    let advisory = if obs.gpu_util_pct.map_or(false, |u| u >= 92.0) {
                        "high GPU load (advisory only)"
                    } else {
                        "holding without FPS"
                    };
                    reason = format!(
                        "FPS {:?} · {advisory}, holding R{prev_rung}.",
                        obs.fps_quality
                    );
                } else if obs.fps_frame_gen_or_cap_suspected {
                    self.reset_confirm_timers();
                    reason = format!(
                        "Frame cap/generation suspected · holding R{prev_rung}."
                    );
                } else {
                    // Qualified FPS for Smooth / Heavy / unknown-refresh game.
                    let fg_exe = obs.foreground.exe.as_deref().unwrap_or("");
                    let declared_cap = cfg.lookup_game_fps_cap(fg_exe);
                    let display_hz = obs
                        .foreground
                        .refresh_hz()
                        .or_else(|| obs.active_display.as_ref().and_then(|d| d.refresh_hz()));

                    let (target_fps, floor_fps, up_ms, down_ms, down_target_mult, down_floor_mult) =
                        match tier {
                            Some(ResolvedGameTier::Smooth) => {
                                let Some(hz) = display_hz else {
                                    // Unknown refresh -> no FPS target invented!
                                    self.reset_confirm_timers();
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
                                        format!("Unknown refresh rate · holding R{prev_rung}."),
                                    );
                                };
                                let eff_hz = declared_cap.map_or(hz, |c| hz.min(c));
                                (
                                    0.90 * eff_hz,
                                    0.75 * eff_hz,
                                    SMOOTH_UP_CONFIRM_MS,
                                    SMOOTH_DOWN_CONFIRM_MS,
                                    1.05,
                                    1.05,
                                )
                            }
                            Some(ResolvedGameTier::Heavy) => {
                                let floor = declared_cap.unwrap_or(60.0).min(60.0);
                                (
                                    floor * 1.05,
                                    floor,
                                    HEAVY_UP_CONFIRM_MS,
                                    HEAVY_DOWN_CONFIRM_MS,
                                    1.35 / 1.05,
                                    1.15,
                                )
                            }
                            _ => {
                                // Unknown refresh / unassigned tier: hold conservatively.
                                self.reset_confirm_timers();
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
                                    format!("No FPS target for display · holding R{prev_rung}."),
                                );
                            }
                        };

                    let p50 = obs.fps_p50.unwrap_or(0.0);
                    let low = obs.fps_low_p99.unwrap_or(0.0);
                    let gpu_util = obs.gpu_util_pct;

                    let below_target = p50 < target_fps || low < floor_fps;
                    let comfortably_above =
                        p50 >= target_fps * down_target_mult && low >= floor_fps * down_floor_mult;

                    if below_target {
                        self.step_down_since_ms = None;
                        // CPU-bottleneck gate: NEVER step UP when GPU util < 80% (or unknown)!
                        match gpu_util {
                            Some(u) if u >= 80.0 => {
                                if time_advanced {
                                    let since = *self.step_up_since_ms.get_or_insert(obs.now_ms);
                                    if obs.now_ms.saturating_sub(since) >= up_ms && prev_rung < 5 {
                                        next_rung = (prev_rung + 1).min(5);
                                        self.step_up_since_ms = None;
                                    }
                                }
                                reason = if is_dry_run {
                                    format!(
                                        "Would choose R{next_rung} · {p50:.0} FPS (low {low:.0}), GPU {u:.0}%."
                                    )
                                } else {
                                    format!(
                                        "Stepping to R{next_rung} · {p50:.0} FPS (low {low:.0}), GPU {u:.0}%."
                                    )
                                };
                            }
                            Some(u) => {
                                self.step_up_since_ms = None;
                                cpu_bottleneck_uncertain = true;
                                reason = format!(
                                    "Holding R{prev_rung} · GPU at {u:.0}%, uncertain headroom (never stepping up below 80%)."
                                );
                            }
                            None => {
                                self.step_up_since_ms = None;
                                cpu_bottleneck_uncertain = true;
                                reason = format!(
                                    "Holding R{prev_rung} · GPU utilization unavailable, uncertain headroom."
                                );
                            }
                        }
                    } else if comfortably_above {
                        self.step_up_since_ms = None;
                        // Opt-in streaming floor (capped at R3) applies only to lower floors.
                        let floor_rung = if cfg.nvenc_stream_bonus
                            && obs.video_encode_pct.unwrap_or(0.0) >= 15.0
                        {
                            3
                        } else {
                            2
                        };
                        if prev_rung > floor_rung {
                            if time_advanced {
                                let since = *self.step_down_since_ms.get_or_insert(obs.now_ms);
                                if obs.now_ms.saturating_sub(since) >= down_ms {
                                    next_rung = prev_rung.saturating_sub(1).max(floor_rung);
                                    self.step_down_since_ms = None;
                                }
                            }
                            reason = if is_dry_run {
                                format!(
                                    "Would step down to R{next_rung} · {p50:.0} FPS above target."
                                )
                            } else {
                                format!("Stepping down to R{next_rung} · {p50:.0} FPS above target.")
                            };
                        } else {
                            self.step_down_since_ms = None;
                            reason = format!("Holding R{prev_rung} · {p50:.0} FPS at target floor.");
                        }
                    } else {
                        self.reset_confirm_timers();
                        reason = format!(
                            "Holding R{prev_rung} · {p50:.0} FPS (low {low:.0}) in deadband."
                        );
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
            reason,
            dry_run_line,
        }
    }
}
