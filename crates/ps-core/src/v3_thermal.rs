use crate::v3_types::{
    ConstrainedTarget, NormalizedRung, Observation, RungIntent, SignalQuality, ThermalPreset,
    ThermalThresholds,
};

const HYSTERESIS_C: f64 = 4.0;
const RELEASE_COOLDOWN_MS: u64 = 15_000;
const STALE_TEMP_MS: u64 = 10_000;

/// Always-last thermal guard.
///
/// Invariants (PREBUILD-SCRUTINY-V3.md §3 & P0.4):
/// - Wins over `Manual`, `R5`, and automatic governor intent.
/// - Heat history (`active_ceiling_rung`, `peak_temp_c`, `last_temp_c`, `last_temp_ms`,
///   `below_since_ms`) is NEVER cleared by mode switches.
/// - When temperature is stale or missing, blocks raises and releases and retains the last
///   safe ceiling constraint.
/// - Never lets `R0` (`Release`) unlock clocks above an active thermal clock ceiling.
#[derive(Debug, Clone)]
pub struct ThermalGuard {
    preset: ThermalPreset,
    gpu_target_c: Option<f64>,
    gpu_slowdown_c: Option<f64>,
    active_ceiling_rung: Option<u8>,
    peak_temp_c: Option<f64>,
    last_temp_c: Option<f64>,
    last_temp_ms: Option<u64>,
    below_since_ms: Option<u64>,
    last_change_ms: Option<u64>,
    last_safe_rung: Option<u8>,
    stale_or_missing: bool,
}

impl ThermalGuard {
    pub fn new(preset: ThermalPreset) -> Self {
        Self {
            preset,
            gpu_target_c: None,
            gpu_slowdown_c: None,
            active_ceiling_rung: None,
            peak_temp_c: None,
            last_temp_c: None,
            last_temp_ms: None,
            below_since_ms: None,
            last_change_ms: None,
            last_safe_rung: None,
            stale_or_missing: false,
        }
    }

    pub fn preset(&self) -> ThermalPreset {
        self.preset
    }

    /// Configure hardware-derived GPU thermal target and slowdown limits (°C).
    pub fn set_gpu_thermal_limits(&mut self, target_c: Option<f64>, slowdown_c: Option<f64>) {
        self.gpu_target_c = target_c;
        self.gpu_slowdown_c = slowdown_c;
    }

    pub fn resolved_thresholds(&self) -> Option<ThermalThresholds> {
        self.preset
            .resolve_thresholds(self.gpu_target_c, self.gpu_slowdown_c)
    }

    /// Change preset without discarding accumulated heat history.
    /// Switching to `Open` clears any active software thermal ceiling immediately.
    pub fn set_preset(&mut self, preset: ThermalPreset) {
        self.preset = preset;
        if preset == ThermalPreset::Open {
            self.active_ceiling_rung = None;
            self.below_since_ms = None;
        }
    }

    pub fn active_ceiling_rung(&self) -> Option<u8> {
        self.active_ceiling_rung
    }

    pub fn peak_temp_c(&self) -> Option<f64> {
        self.peak_temp_c
    }

    pub fn is_stale_or_missing(&self) -> bool {
        self.stale_or_missing
    }

    pub fn update(&mut self, obs: &Observation) {
        let now = obs.now_ms;
        let fresh_temp = match (obs.gpu_temp_c, obs.gpu_temp_quality) {
            (Some(t), SignalQuality::Fresh) if t.is_finite() && t > -20.0 && t < 150.0 => Some(t),
            _ => None,
        };

        let Some(temp_c) = fresh_temp else {
            self.stale_or_missing = true;
            self.below_since_ms = None;
            if self.preset == ThermalPreset::Open {
                self.active_ceiling_rung = None;
            }
            return;
        };

        // Guard against stale timestamp gap even when sample claims Fresh.
        if obs.session_discontinuity {
            self.stale_or_missing = true;
            self.below_since_ms = None;
            if self.preset == ThermalPreset::Open {
                self.active_ceiling_rung = None;
            }
            return;
        }

        self.stale_or_missing = false;
        self.last_temp_c = Some(temp_c);
        self.last_temp_ms = Some(now);
        self.peak_temp_c = Some(self.peak_temp_c.map_or(temp_c, |p| p.max(temp_c)));

        let Some(th) = self.resolved_thresholds() else {
            // Open mode: VBIOS handles thermals; clear any software ceiling.
            self.active_ceiling_rung = None;
            self.below_since_ms = None;
            return;
        };

        let target_ceiling = if temp_c >= th.r1_c {
            Some(1)
        } else if temp_c >= th.r2_c {
            Some(2)
        } else if temp_c >= th.r3_c {
            Some(3)
        } else if temp_c >= th.r4_c {
            Some(4)
        } else {
            None
        };

        match (self.active_ceiling_rung, target_ceiling) {
            // Immediate tighten when crossing a higher threshold.
            (None, Some(c)) => {
                self.active_ceiling_rung = Some(c);
                self.below_since_ms = None;
                self.last_change_ms = Some(now);
            }
            (Some(cur), Some(new_c)) if new_c < cur => {
                self.active_ceiling_rung = Some(new_c);
                self.below_since_ms = None;
                self.last_change_ms = Some(now);
            }
            // Potential relaxation (one rung at a time after hysteresis + cooldown).
            (Some(cur), _) => {
                let release_below = match cur {
                    1 => th.r1_c - HYSTERESIS_C,
                    2 => th.r2_c - HYSTERESIS_C,
                    3 => th.r3_c - HYSTERESIS_C,
                    4 => th.r4_c - HYSTERESIS_C,
                    _ => th.r4_c - HYSTERESIS_C,
                };
                if temp_c <= release_below {
                    let below_start = *self.below_since_ms.get_or_insert(now);
                    if now.saturating_sub(below_start) >= RELEASE_COOLDOWN_MS {
                        self.active_ceiling_rung = match cur {
                            1 => Some(2),
                            2 => Some(3),
                            3 => Some(4),
                            _ => None,
                        };
                        self.below_since_ms = None;
                        self.last_change_ms = Some(now);
                    }
                } else {
                    self.below_since_ms = None;
                }
            }
            (None, None) => {
                self.below_since_ms = None;
            }
        }
    }

    /// Constrain a requested rung (`0..=5`) against thermal ceiling and sensor freshness.
    /// Always call this LAST after Manual/Auto/Governor decisions.
    pub fn constrain(
        &mut self,
        requested_rung: u8,
        now_ms: u64,
        rungs: &[NormalizedRung; 6],
        current_safe_rung: u8,
    ) -> ConstrainedTarget {
        let req = requested_rung.min(5);

        // Check staleness window in case `update` wasn't called with a fresh sample recently.
        let temp_stale = self.stale_or_missing
            || self
                .last_temp_ms
                .map(|t| now_ms.saturating_sub(t) > STALE_TEMP_MS)
                .unwrap_or(true);

        if let Some(last) = self.last_safe_rung {
            // Keep tracking the most conservative known safe rung when temp is healthy.
            if !temp_stale {
                self.last_safe_rung = Some(current_safe_rung.min(5));
            } else {
                let _ = last;
            }
        } else {
            self.last_safe_rung = Some(current_safe_rung.min(5));
        }

        // Open mode: never clamp by software thermal ceiling and never block raises due to stale temp.
        if self.preset == ThermalPreset::Open {
            self.active_ceiling_rung = None;
            self.below_since_ms = None;
            let resolved_idx = resolve_available_rung_index(req, None, rungs);
            let chosen = &rungs[resolved_idx as usize];
            let (max_clock_mhz, power_limit_mw) = match chosen.intent {
                RungIntent::Release { power_limit_mw } => (None, power_limit_mw),
                RungIntent::Cap {
                    max_clock_mhz,
                    power_limit_mw,
                } => (max_clock_mhz, power_limit_mw),
                RungIntent::Unlocked { power_limit_mw } => (None, power_limit_mw),
            };
            return ConstrainedTarget {
                rung: resolved_idx,
                intent: chosen.intent,
                max_clock_mhz,
                power_limit_mw,
                ceiling_rung: None,
                clamped_by_thermal: false,
                thermal_blocked_release: false,
                protection_unavailable: false,
                blocked_reason: None,
            };
        }

        let ceiling = self.active_ceiling_rung;
        let is_release_req = matches!(rungs[req as usize].intent, RungIntent::Release { .. });

        let mut effective = req;
        let mut clamped_by_thermal = false;
        let mut thermal_blocked_release = false;
        let mut protection_unavailable = false;
        let mut blocked_reason = None;

        // 1. Active thermal ceiling ALWAYS wins (including over Manual, R5, and R0 release!).
        if let Some(ceil) = ceiling {
            if is_release_req {
                // R0 release can raise max clocks above R1/R2; hold at ceiling instead.
                effective = ceil;
                clamped_by_thermal = true;
                thermal_blocked_release = true;
                blocked_reason = Some(format!(
                    "Thermal ceiling R{ceil} active · blocked R0 clock release."
                ));
            } else if effective > ceil {
                effective = ceil;
                clamped_by_thermal = true;
                blocked_reason = Some(format!(
                    "Thermal ceiling clamped request from R{req} to R{ceil}."
                ));
            }
        }

        // 2. Stale/missing temperature blocks raises and releases; retains last safe constraint.
        if temp_stale {
            protection_unavailable = true;
            let safe_hold = ceiling
                .or(self.last_safe_rung)
                .unwrap_or(current_safe_rung.min(5));
            if is_release_req && safe_hold < 5 {
                effective = safe_hold;
                thermal_blocked_release = true;
                blocked_reason = Some(format!(
                    "Temperature stale · holding R{safe_hold} and blocking clock release."
                ));
            } else if effective > safe_hold {
                effective = safe_hold;
                blocked_reason = Some(format!(
                    "Temperature stale · holding R{safe_hold} and blocking raise to R{req}."
                ));
            } else if blocked_reason.is_none() {
                blocked_reason = Some("Temperature sensor stale or unavailable.".into());
            }
        }

        // Resolve nearest available capped rung if collapsed.
        let resolved_idx = resolve_available_rung_index(effective, ceiling, rungs);
        let chosen = &rungs[resolved_idx as usize];
        let (max_clock_mhz, power_limit_mw) = match chosen.intent {
            RungIntent::Release { power_limit_mw } => (None, power_limit_mw),
            RungIntent::Cap {
                max_clock_mhz,
                power_limit_mw,
            } => (max_clock_mhz, power_limit_mw),
            RungIntent::Unlocked { power_limit_mw } => (None, power_limit_mw),
        };

        ConstrainedTarget {
            rung: resolved_idx,
            intent: chosen.intent,
            max_clock_mhz,
            power_limit_mw,
            ceiling_rung: ceiling,
            clamped_by_thermal,
            thermal_blocked_release,
            protection_unavailable,
            blocked_reason,
        }
    }
}

fn resolve_available_rung_index(
    idx: u8,
    ceiling: Option<u8>,
    rungs: &[NormalizedRung; 6],
) -> u8 {
    let i = idx.min(5);
    if rungs[i as usize].available {
        return i;
    }
    if let Some(prev) = rungs[i as usize].collapsed_into {
        if ceiling.map_or(true, |c| prev <= c) && rungs[prev as usize].available {
            return prev;
        }
    }
    // Walk down to find a safe available rung.
    for candidate in (0..=i).rev() {
        if rungs[candidate as usize].available {
            return candidate;
        }
    }
    i
}
