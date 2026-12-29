use crate::state::ThermalConfig;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThermalStatus {
    pub active_tier: u8,
    pub clock_cap_mhz: Option<u32>,
    pub cooldown_remaining_sec: u64,
    pub changed: bool,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct ThermalGuard {
    active_tier: u8,
    cool_elapsed_sec: u64,
}

impl ThermalGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_tier(&self) -> u8 {
        self.active_tier
    }

    pub fn reset(&mut self) {
        self.active_tier = 0;
        self.cool_elapsed_sec = 0;
    }

    pub fn force_tier_for_preview(&mut self, tier: u8) {
        self.active_tier = tier.min(2);
        self.cool_elapsed_sec = 0;
    }

    /// Evaluate GPU temperature against the editable step-down ladder with hysteresis cooldown.
    pub fn evaluate(
        &mut self,
        cfg: &ThermalConfig,
        temp_c: f64,
        nominal_clock_cap_mhz: Option<u32>,
        dt_secs: u64,
    ) -> ThermalStatus {
        let dt = dt_secs.max(1);
        if !cfg.enabled || nominal_clock_cap_mhz.is_none() || temp_c < 0.0 {
            let changed = self.active_tier != 0;
            self.active_tier = 0;
            self.cool_elapsed_sec = 0;
            return ThermalStatus {
                active_tier: 0,
                clock_cap_mhz: nominal_clock_cap_mhz,
                cooldown_remaining_sec: 0,
                changed,
                reason: "Thermal guard OK".into(),
            };
        }

        let nominal = nominal_clock_cap_mhz.unwrap_or(2100);
        let mut sorted_steps = cfg.steps.clone();
        sorted_steps.sort_by_key(|s| s.tier);

        // Determine the highest triggered step-down tier (> threshold_c for tiers >= 1).
        let mut demanded_tier = 0u8;
        for step in sorted_steps.iter().filter(|s| s.tier > 0) {
            if temp_c > step.threshold_c {
                demanded_tier = step.tier;
            }
        }

        let prev_tier = self.active_tier;

        if demanded_tier > self.active_tier {
            // Immediate protective step-down on heat spike.
            self.active_tier = demanded_tier;
            self.cool_elapsed_sec = 0;
        } else if self.active_tier > 0 {
            if temp_c <= cfg.step_up_temp_c {
                self.cool_elapsed_sec = self.cool_elapsed_sec.saturating_add(dt);
                if self.cool_elapsed_sec >= cfg.hysteresis_sec {
                    self.active_tier = self.active_tier.saturating_sub(1);
                    self.cool_elapsed_sec = 0;
                }
            } else {
                self.cool_elapsed_sec = 0;
            }
        }

        let tier_cap = sorted_steps
            .iter()
            .find(|s| s.tier == self.active_tier)
            .map(|s| s.clock_cap_mhz)
            .unwrap_or(nominal);
        let effective_cap = if self.active_tier == 0 {
            nominal
        } else {
            nominal.min(tier_cap)
        };

        let cooldown_remaining = if self.active_tier > 0 {
            cfg.hysteresis_sec.saturating_sub(self.cool_elapsed_sec)
        } else {
            0
        };

        let reason = if self.active_tier == 0 {
            "Thermal guard OK".into()
        } else {
            format!(
                "GPU {:.0} °C · Clock trimmed {} → {} MHz (step {})",
                temp_c, nominal, effective_cap, self.active_tier
            )
        };

        ThermalStatus {
            active_tier: self.active_tier,
            clock_cap_mhz: Some(effective_cap),
            cooldown_remaining_sec: cooldown_remaining,
            changed: self.active_tier != prev_tier,
            reason,
        }
    }
}
