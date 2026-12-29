use crate::hardware::{ProcessSnapshot, TelemetryReading};
use crate::profile::{is_wow_process_name, ProfileId};
use crate::state::{AutoRule, RuleMatchKind};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleDecision {
    pub target_profile: ProfileId,
    pub custom_watts: Option<u32>,
    pub custom_clock_mhz: Option<u32>,
    pub matched_rule_id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct RuleEvaluator {
    heavy_gpu_secs: u64,
    idle_secs: u64,
    last_rule_id: Option<String>,
    candidate_rule_id: Option<String>,
    candidate_secs: u64,
    pub heavy_gpu_threshold_pct: f64,
    pub heavy_gpu_hold_secs: u64,
    pub switch_debounce_secs: u64,
    pub idle_hold_secs: u64,
}

impl RuleEvaluator {
    pub fn new() -> Self {
        Self {
            heavy_gpu_secs: 0,
            idle_secs: 0,
            last_rule_id: None,
            candidate_rule_id: None,
            candidate_secs: 0,
            heavy_gpu_threshold_pct: 85.0,
            heavy_gpu_hold_secs: 30,
            switch_debounce_secs: 3,
            idle_hold_secs: 10,
        }
    }

    fn normalize_exe(s: &str) -> String {
        s.trim().to_ascii_lowercase()
    }

    fn pattern_matches_exe(pattern: &str, exe: &str) -> bool {
        let p = Self::normalize_exe(pattern);
        let e = Self::normalize_exe(exe);
        if p.is_empty() || e.is_empty() {
            return false;
        }
        // Support slash or comma separated triggers like "llama-server / ollama / klein"
        for raw_token in p.split(|c| c == '/' || c == ',' || c == ';') {
            let tok = raw_token.trim();
            if tok.is_empty() {
                continue;
            }
            if tok.contains('*') {
                let parts: Vec<&str> = tok.split('*').collect();
                if parts.len() == 2 && e.starts_with(parts[0]) && e.ends_with(parts[1]) {
                    return true;
                }
            } else {
                let tok_exe = if tok.ends_with(".exe") {
                    tok.to_string()
                } else {
                    format!("{tok}.exe")
                };
                if e == tok || e == tok_exe || e.trim_end_matches(".exe") == tok.trim_end_matches(".exe") {
                    return true;
                }
            }
        }
        false
    }

    fn matches_rule(
        &self,
        rule: &AutoRule,
        procs: &ProcessSnapshot,
        heavy_gpu_active: bool,
    ) -> Option<String> {
        if !rule.enabled {
            return None;
        }
        match rule.match_kind {
            RuleMatchKind::ForegroundWindow => {
                let fg = procs.foreground_exe.as_deref()?;
                if Self::pattern_matches_exe(&rule.trigger, fg) {
                    Some(format!("{fg} detected in foreground"))
                } else {
                    None
                }
            }
            RuleMatchKind::AnyWowClient => {
                if procs.running_exes.iter().any(|e| is_wow_process_name(e))
                    || procs
                        .foreground_exe
                        .as_deref()
                        .map(is_wow_process_name)
                        .unwrap_or(false)
                {
                    Some("World of Warcraft client open".into())
                } else {
                    None
                }
            }
            RuleMatchKind::ProcessRunning | RuleMatchKind::LocalAiCompute => {
                for exe in &procs.running_exes {
                    if Self::pattern_matches_exe(&rule.trigger, exe) {
                        return Some(format!("{exe} running"));
                    }
                }
                if let Some(ref fg) = procs.foreground_exe {
                    if Self::pattern_matches_exe(&rule.trigger, fg) {
                        return Some(format!("{fg} running"));
                    }
                }
                None
            }
            RuleMatchKind::GpuHeavyLoad => {
                if heavy_gpu_active {
                    Some(format!(
                        "Sustained 3D GPU load (>{:.0}% for {}s)",
                        self.heavy_gpu_threshold_pct, self.heavy_gpu_hold_secs
                    ))
                } else {
                    None
                }
            }
            RuleMatchKind::DesktopIdle => Some("Desktop idle".into()),
        }
    }

    /// Evaluate priority-ordered rules given elapsed seconds `dt_secs` since last tick.
    /// Returns `Some(RuleDecision)` when a debounced rule is active.
    pub fn evaluate(
        &mut self,
        rules: &[AutoRule],
        procs: &ProcessSnapshot,
        telemetry: &TelemetryReading,
        dt_secs: u64,
    ) -> RuleDecision {
        let dt = dt_secs.max(1);
        if telemetry.gpu_util_pct > self.heavy_gpu_threshold_pct {
            self.heavy_gpu_secs = self.heavy_gpu_secs.saturating_add(dt);
        } else {
            self.heavy_gpu_secs = 0;
        }
        let heavy_active = self.heavy_gpu_secs >= self.heavy_gpu_hold_secs;

        let mut sorted: Vec<&AutoRule> = rules.iter().collect();
        sorted.sort_by_key(|r| r.priority);

        let mut raw_match: Option<(&AutoRule, String)> = None;
        for rule in &sorted {
            if let Some(reason) = self.matches_rule(rule, procs, heavy_active) {
                raw_match = Some((rule, reason));
                break;
            }
        }

        let Some((matched_rule, reason)) = raw_match else {
            return RuleDecision {
                target_profile: ProfileId::Normal,
                custom_watts: None,
                custom_clock_mhz: None,
                matched_rule_id: None,
                reason: "No auto-switch rule matched".into(),
            };
        };

        // First evaluation locks immediately; subsequent transitions respect debounce/idle hold.
        if self.last_rule_id.is_none() {
            self.last_rule_id = Some(matched_rule.id.clone());
            return RuleDecision {
                target_profile: matched_rule.profile_id,
                custom_watts: matched_rule.custom_watts,
                custom_clock_mhz: matched_rule.custom_clock_mhz,
                matched_rule_id: Some(matched_rule.id.clone()),
                reason,
            };
        }

        if self.last_rule_id.as_deref() == Some(matched_rule.id.as_str()) {
            self.candidate_rule_id = None;
            self.candidate_secs = 0;
            if matched_rule.match_kind == RuleMatchKind::DesktopIdle {
                self.idle_secs = self.idle_secs.saturating_add(dt);
            } else {
                self.idle_secs = 0;
            }
            return RuleDecision {
                target_profile: matched_rule.profile_id,
                custom_watts: matched_rule.custom_watts,
                custom_clock_mhz: matched_rule.custom_clock_mhz,
                matched_rule_id: Some(matched_rule.id.clone()),
                reason,
            };
        }

        let required_hold = if matched_rule.match_kind == RuleMatchKind::DesktopIdle {
            self.idle_hold_secs
        } else {
            self.switch_debounce_secs
        };

        if self.candidate_rule_id.as_deref() == Some(matched_rule.id.as_str()) {
            self.candidate_secs = self.candidate_secs.saturating_add(dt);
        } else {
            self.candidate_rule_id = Some(matched_rule.id.clone());
            self.candidate_secs = dt;
        }

        if self.candidate_secs >= required_hold {
            self.last_rule_id = Some(matched_rule.id.clone());
            self.candidate_rule_id = None;
            self.candidate_secs = 0;
            return RuleDecision {
                target_profile: matched_rule.profile_id,
                custom_watts: matched_rule.custom_watts,
                custom_clock_mhz: matched_rule.custom_clock_mhz,
                matched_rule_id: Some(matched_rule.id.clone()),
                reason,
            };
        }

        // Keep holding previous rule until debounce completes.
        if let Some(prev) = sorted
            .iter()
            .find(|r| Some(r.id.as_str()) == self.last_rule_id.as_deref())
        {
            RuleDecision {
                target_profile: prev.profile_id,
                custom_watts: prev.custom_watts,
                custom_clock_mhz: prev.custom_clock_mhz,
                matched_rule_id: Some(prev.id.clone()),
                reason: format!("Holding {} (verifying transition)", prev.profile_id.spec().short_name),
            }
        } else {
            RuleDecision {
                target_profile: matched_rule.profile_id,
                custom_watts: matched_rule.custom_watts,
                custom_clock_mhz: matched_rule.custom_clock_mhz,
                matched_rule_id: Some(matched_rule.id.clone()),
                reason,
            }
        }
    }
}
