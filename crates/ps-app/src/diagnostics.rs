//! Scrubbed rolling flight recorder & GitHub issue log exporter for Downshift v3.3.
//!
//! Privacy guarantees:
//! - Strictly excludes Windows username, machine name, folder paths, GPU UUID, and window titles.
//! - Writes diagnostic JSON atomically inside `<store>/diagnostics/` after reparse-point checks.
//! - Generates percent-encoded `https://github.com/zacariec/downshift/issues/new?...` URLs
//!   strictly `<= 6500` chars that pass `updater::is_allowed_external_url`.

use crate::updater::{APP_VERSION, BUILD_SHA, GITHUB_REPO_URL};
use chrono::Local;
use ps_core::storage::{check_ancestors_no_reparse, ensure_no_reparse_point, FileStore};
use ps_core::{
    DeviceCapabilities, DisplayInfo, FpsQuality, GameTier, GovernorDecision, GovernorPhase,
    Observation, ThermalPreset, V3Config, WorkloadKind, WorkloadState,
};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;

pub const MAX_TELEMETRY_SAMPLES: usize = 450;
pub const MAX_TRANSITIONS: usize = 64;
pub const MAX_GITHUB_ISSUE_URL_LEN: usize = 6500;
const DIAGNOSTICS_DIR: &str = "diagnostics";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticSample {
    pub t_ms: u64,
    pub time: String,
    pub workload: WorkloadKind,
    pub phase: GovernorPhase,
    pub rung: u8,
    pub temp_c: Option<f64>,
    pub power_w: Option<f64>,
    pub gpu_util_pct: Option<f64>,
    pub cpu_pct: Option<f64>,
    pub fps_p50: Option<f64>,
    pub fps_low: Option<f64>,
    pub fps_quality: FpsQuality,
    pub fg_exe: Option<String>,
    pub target_fps: Option<f64>,
    pub clamped: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticTransition {
    pub t_ms: u64,
    pub time: String,
    pub workload: WorkloadKind,
    pub phase: GovernorPhase,
    pub from_rung: Option<u8>,
    pub to_rung: u8,
    pub clamped: bool,
    pub dry_run: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticDisplay {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: Option<f64>,
    pub primary: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticCapabilities {
    pub admin: String,
    pub nvml: String,
    pub etw: String,
    pub pdh: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticConfig {
    pub dry_run: bool,
    pub thermal_preset: ThermalPreset,
    pub game_tiers: BTreeMap<String, GameTier>,
    pub learned_game_rungs: BTreeMap<String, u8>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticBundle {
    pub version: String,
    pub build_sha: String,
    pub generated_at: String,
    pub gpu_model: String,
    pub driver_generation: Option<String>,
    pub displays: Vec<DiagnosticDisplay>,
    pub capabilities: DiagnosticCapabilities,
    pub config: DiagnosticConfig,
    pub recent_transitions: Vec<DiagnosticTransition>,
    pub telemetry: Vec<DiagnosticSample>,
}

/// Rolling in-memory flight recorder (450 samples ~ 15 min @ 2s, 64 transitions).
#[derive(Debug, Default)]
pub struct DiagnosticsRecorder {
    samples: VecDeque<DiagnosticSample>,
    transitions: VecDeque<DiagnosticTransition>,
    last_transition_key: Option<(WorkloadKind, GovernorPhase, u8, bool)>,
    last_rung: Option<u8>,
}

impl DiagnosticsRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(
        &mut self,
        obs: &Observation,
        wl: &WorkloadState,
        decision: &GovernorDecision,
    ) {
        let time = Local::now().format("%H:%M:%S").to_string();
        let fg_exe = obs
            .foreground
            .exe
            .as_deref()
            .map(scrub_exe_name)
            .filter(|s| !s.is_empty());

        let sample = DiagnosticSample {
            t_ms: obs.now_ms,
            time: time.clone(),
            workload: wl.observed_kind,
            phase: decision.phase,
            rung: decision.effective_rung,
            temp_c: obs.gpu_temp_c.map(round1),
            power_w: obs.gpu_power_mw.map(|mw| round1(mw as f64 / 1000.0)),
            gpu_util_pct: obs.gpu_util_pct.map(round1),
            cpu_pct: obs.cpu_total_pct.map(round1),
            fps_p50: obs.fps_p50.map(round1),
            fps_low: obs.fps_low_p99.map(round1),
            fps_quality: obs.fps_quality,
            fg_exe,
            target_fps: decision.target_fps.map(round1),
            clamped: decision.is_clamped,
            dry_run: decision.is_dry_run,
        };
        if self.samples.len() >= MAX_TELEMETRY_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);

        let key = (
            wl.observed_kind,
            decision.phase,
            decision.effective_rung,
            decision.is_clamped,
        );
        if self.last_transition_key != Some(key) {
            let from_rung = self.last_rung;
            self.last_transition_key = Some(key);
            self.last_rung = Some(decision.effective_rung);
            if self.transitions.len() >= MAX_TRANSITIONS {
                self.transitions.pop_front();
            }
            self.transitions.push_back(DiagnosticTransition {
                t_ms: obs.now_ms,
                time,
                workload: wl.observed_kind,
                phase: decision.phase,
                from_rung,
                to_rung: decision.effective_rung,
                clamped: decision.is_clamped,
                dry_run: decision.is_dry_run,
                reason: scrub_text(&decision.reason),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_bundle(
        &self,
        caps: &DeviceCapabilities,
        displays: &[DisplayInfo],
        cfg: &V3Config,
        admin_status: &str,
        nvml_status: &str,
        etw_status: &str,
        pdh_status: &str,
    ) -> DiagnosticBundle {
        let diag_displays = displays
            .iter()
            .map(|d| DiagnosticDisplay {
                width: d.width,
                height: d.height,
                refresh_hz: d.refresh_hz().map(round1),
                primary: d.primary,
            })
            .collect();

        DiagnosticBundle {
            version: APP_VERSION.to_string(),
            build_sha: BUILD_SHA.to_string(),
            generated_at: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            gpu_model: scrub_text(&caps.name),
            driver_generation: caps.driver_generation.as_deref().map(scrub_text),
            displays: diag_displays,
            capabilities: DiagnosticCapabilities {
                admin: scrub_text(admin_status),
                nvml: scrub_text(nvml_status),
                etw: scrub_text(etw_status),
                pdh: scrub_text(pdh_status),
            },
            config: DiagnosticConfig {
                dry_run: cfg.dry_run,
                thermal_preset: cfg.thermal_preset,
                game_tiers: cfg
                    .game_tiers
                    .iter()
                    .map(|(k, v)| (scrub_exe_name(k), *v))
                    .collect(),
                learned_game_rungs: cfg
                    .learned_game_rungs
                    .iter()
                    .map(|(k, v)| (scrub_exe_name(k), *v))
                    .collect(),
            },
            recent_transitions: self.transitions.iter().cloned().collect(),
            telemetry: self.samples.iter().cloned().collect(),
        }
    }

    #[allow(dead_code)]
    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }

    #[allow(dead_code)]
    pub fn transition_count(&self) -> usize {
        self.transitions.len()
    }
}

fn round1(v: f64) -> f64 {
    if v.is_finite() {
        (v * 10.0).round() / 10.0
    } else {
        0.0
    }
}

/// Keep only the bare executable filename (no directory paths).
pub fn scrub_exe_name(raw: &str) -> String {
    let base = raw
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(raw)
        .trim();
    scrub_text(base)
}

/// Scrub usernames, machine names, local paths, and GPU/standard UUIDs from any diagnostic string.
pub fn scrub_text(input: &str) -> String {
    let mut out = input.to_string();

    // Redact known environment identifiers if non-empty and >= 3 chars to avoid mangling short words.
    for key in ["USERNAME", "COMPUTERNAME", "USERDOMAIN", "USERPROFILE", "LOCALAPPDATA", "APPDATA"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if trimmed.len() >= 3 {
                out = replace_case_insensitive(&out, trimmed, "<redacted>");
            }
        }
    }

    // Redact any Windows drive path fragments like `C:\foo\bar`.
    out = redact_windows_paths(&out);
    // Redact `GPU-...` UUIDs.
    out = redact_gpu_uuids(&out);
    // Redact standard hyphenated UUIDs (8-4-4-4-12 hex).
    out = redact_std_uuids(&out);

    out
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    let h_lower = haystack.to_ascii_lowercase();
    let n_lower = needle.to_ascii_lowercase();
    if n_lower.is_empty() || !h_lower.contains(&n_lower) {
        return haystack.to_string();
    }
    let mut result = String::with_capacity(haystack.len());
    let mut i = 0;
    while i < haystack.len() {
        if i + needle.len() <= haystack.len()
            && haystack.is_char_boundary(i)
            && haystack.is_char_boundary(i + needle.len())
            && haystack[i..i + needle.len()].eq_ignore_ascii_case(needle)
        {
            result.push_str(replacement);
            i += needle.len();
        } else if let Some(ch) = haystack[i..].chars().next() {
            result.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    result
}

fn redact_windows_paths(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 3 <= bytes.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
        {
            out.push_str("<path>");
            i += 3;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'"' | b'\'' | b',' | b';' | b')') {
                i += 1;
            }
        } else if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn redact_gpu_uuids(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if i + 4 <= bytes.len() && bytes[i..i + 4].eq_ignore_ascii_case(b"GPU-") {
            out.push_str("<gpu-uuid>");
            i += 4;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                i += 1;
            }
        } else if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn redact_std_uuids(s: &str) -> String {
    const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
    const TOTAL_LEN: usize = 36;
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + TOTAL_LEN <= bytes.len() && matches_uuid_at(&bytes[i..i + TOTAL_LEN], &GROUPS) {
            out.push_str("<uuid>");
            i += TOTAL_LEN;
        } else if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn matches_uuid_at(slice: &[u8], groups: &[usize; 5]) -> bool {
    let mut pos = 0;
    for (gi, &len) in groups.iter().enumerate() {
        if pos + len > slice.len() {
            return false;
        }
        if !slice[pos..pos + len].iter().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        pos += len;
        if gi < 4 {
            if pos >= slice.len() || slice[pos] != b'-' {
                return false;
            }
            pos += 1;
        }
    }
    true
}

pub fn diagnostics_dir(store: &FileStore) -> PathBuf {
    store.root().join(DIAGNOSTICS_DIR)
}

/// Write a scrubbed `DiagnosticBundle` atomically to `<store>/diagnostics/downshift-diagnostics-YYYYMMDD-HHMMSS.json`.
pub fn export_diagnostics_file(store: &FileStore, bundle: &DiagnosticBundle) -> io::Result<PathBuf> {
    let dir = diagnostics_dir(store);
    check_ancestors_no_reparse(store.root())?;
    ensure_no_reparse_point(&dir)?;
    if !dir.exists() {
        std::fs::create_dir_all(&dir)?;
    }
    ensure_no_reparse_point(&dir)?;

    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let path = dir.join(format!("downshift-diagnostics-{stamp}.json"));
    let bytes = serde_json::to_vec_pretty(bundle)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    store.atomic_write::<fn() -> io::Result<bool>>(&path, &bytes, false, None)?;
    Ok(path)
}

/// Format a compact Markdown diagnostic summary (used for clipboard copy and GitHub issue body).
pub fn format_markdown_report(
    bundle: &DiagnosticBundle,
    saved_filename: Option<&str>,
    max_transitions: usize,
    max_samples: usize,
) -> String {
    let mut md = String::new();
    let _ = writeln!(
        &mut md,
        "### System\n- Downshift: v{} ({})",
        bundle.version, bundle.build_sha
    );
    let drv = bundle.driver_generation.as_deref().unwrap_or("unknown");
    let _ = writeln!(&mut md, "- GPU: {} (driver {})", bundle.gpu_model, drv);

    let disp_line = if bundle.displays.is_empty() {
        "none".to_string()
    } else {
        bundle
            .displays
            .iter()
            .map(|d| {
                let hz = d
                    .refresh_hz
                    .map(|h| format!(" @ {:.0} Hz", h))
                    .unwrap_or_default();
                let pri = if d.primary { " (primary)" } else { "" };
                format!("{}x{}{hz}{pri}", d.width, d.height)
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _ = writeln!(&mut md, "- Displays: {disp_line}");
    let _ = writeln!(
        &mut md,
        "- Capabilities: admin={}, nvml={}, etw={}, pdh={}",
        bundle.capabilities.admin,
        bundle.capabilities.nvml,
        bundle.capabilities.etw,
        bundle.capabilities.pdh
    );
    let _ = writeln!(
        &mut md,
        "- Config: dryRun={}, thermalPreset={:?}, gameTiers={}, learnedGameRungs={}",
        bundle.config.dry_run,
        bundle.config.thermal_preset,
        bundle.config.game_tiers.len(),
        bundle.config.learned_game_rungs.len()
    );
    if !bundle.config.learned_game_rungs.is_empty() {
        let learned = bundle
            .config
            .learned_game_rungs
            .iter()
            .map(|(e, r)| format!("{e}=R{r}"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(&mut md, "- Learned gears: {learned}");
    }
    if let Some(file) = saved_filename {
        let _ = writeln!(&mut md, "- Exported JSON: `{}` (attach manually if helpful)", scrub_exe_name(file));
    }

    if !bundle.recent_transitions.is_empty() {
        let _ = writeln!(&mut md, "\n### Recent transitions");
        let start = bundle
            .recent_transitions
            .len()
            .saturating_sub(max_transitions);
        for tr in &bundle.recent_transitions[start..] {
            let from = tr.from_rung.map(|r| format!("R{r}")).unwrap_or_else(|| "—".into());
            let _ = writeln!(
                &mut md,
                "- `{}` {:?}/{:?} {} -> R{}: {}",
                tr.time, tr.workload, tr.phase, from, tr.to_rung, tr.reason
            );
        }
    }

    if !bundle.telemetry.is_empty() && max_samples > 0 {
        let _ = writeln!(&mut md, "\n### Recent telemetry");
        let _ = writeln!(&mut md, "| Time | State | Rung | Temp | Power | GPU% | FPS |");
        let _ = writeln!(&mut md, "|---|---|---|---|---|---|---|");
        let start = bundle.telemetry.len().saturating_sub(max_samples);
        for s in &bundle.telemetry[start..] {
            let temp = s.temp_c.map(|v| format!("{v:.0}C")).unwrap_or_else(|| "—".into());
            let pwr = s.power_w.map(|v| format!("{v:.0}W")).unwrap_or_else(|| "—".into());
            let util = s.gpu_util_pct.map(|v| format!("{v:.0}%")).unwrap_or_else(|| "—".into());
            let fps = s.fps_p50.map(|v| format!("{v:.0}")).unwrap_or_else(|| "—".into());
            let _ = writeln!(
                &mut md,
                "| {} | {:?} | R{} | {} | {} | {} | {} |",
                s.time, s.workload, s.rung, temp, pwr, util, fps
            );
        }
    }

    scrub_text(&md)
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 32);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// Build a strictly allowlisted, percent-encoded GitHub issue URL (`<= 6500` chars).
/// Uses standard `labels=bug&title=...&body=...` query params so pre-filled diagnostics work
/// reliably both before and after `.github/ISSUE_TEMPLATE/bug_report.yml` is pushed to GitHub.
pub fn format_github_issue_url(bundle: &DiagnosticBundle, saved_filename: Option<&str>) -> String {
    let title = format!("Bug report: {} (v{})", bundle.gpu_model, bundle.version);
    let prefix = format!(
        "{GITHUB_REPO_URL}/issues/new?labels=bug&title={}&body=",
        percent_encode(&title)
    );

    let full_tiers = [
        (12usize, 12usize),
        (8, 6),
        (5, 4),
        (3, 0),
        (0, 0),
    ];

    for (max_tr, max_smp) in full_tiers {
        let report = format_markdown_report(bundle, saved_filename, max_tr, max_smp);
        let body = format!(
            "### What happened?\n_Describe what Downshift did and what you expected._\n\n{report}"
        );
        let url = format!("{prefix}{}", percent_encode(&body));
        if url.len() <= MAX_GITHUB_ISSUE_URL_LEN {
            return url;
        }
    }

    // Hard truncation fallback on body bytes if GPU model or config is unusually huge.
    let minimal = format!(
        "Downshift v{} ({})\nGPU: {}\n(Full diagnostics copied to clipboard / saved locally.)",
        bundle.version, bundle.build_sha, bundle.gpu_model
    );
    let mut url = format!("{prefix}{}", percent_encode(&minimal));
    if url.len() > MAX_GITHUB_ISSUE_URL_LEN {
        url.truncate(MAX_GITHUB_ISSUE_URL_LEN);
        // Avoid cutting mid percent-escape (`%XX`).
        while url.ends_with('%')
            || url.as_bytes().len() >= 2 && url.as_bytes()[url.len() - 2] == b'%'
        {
            url.pop();
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updater::is_allowed_external_url;
    use ps_core::{
        ConstrainedTarget, ControlMode, ForegroundContext, GpuVendor, RungIntent, SignalQuality,
    };

    fn sample_caps() -> DeviceCapabilities {
        DeviceCapabilities {
            vendor: GpuVendor::Nvidia,
            name: "NVIDIA GeForce RTX 5090".into(),
            uuid: "GPU-12345678-1234-1234-1234-1234567890ab".into(),
            driver_generation: Some("572.60".into()),
            ..Default::default()
        }
    }

    fn sample_decision(phase: GovernorPhase, rung: u8, reason: &str) -> GovernorDecision {
        GovernorDecision {
            observed_workload: WorkloadKind::Game,
            control_mode: ControlMode::Auto,
            user_intent_rung: None,
            proposed_rung: rung,
            ceiling_rung: None,
            effective_rung: rung,
            constrained: ConstrainedTarget {
                rung,
                intent: RungIntent::Cap {
                    max_clock_mhz: Some(2530),
                    power_limit_mw: Some(500_000),
                },
                max_clock_mhz: Some(2530),
                power_limit_mw: Some(500_000),
                ceiling_rung: None,
                clamped_by_thermal: false,
                thermal_blocked_release: false,
                protection_unavailable: false,
                blocked_reason: None,
            },
            verified_rung: Some(rung),
            is_dry_run: false,
            is_clamped: false,
            is_stabilized: false,
            is_frozen: false,
            freeze_reason: None,
            cpu_bottleneck_uncertain: false,
            resolved_game_tier: Some(ps_core::ResolvedGameTier::Smooth),
            tier_tentative: false,
            phase,
            phase_label: phase.label().into(),
            target_fps: Some(313.5),
            learned_rung_update: None,
            reason: reason.into(),
            dry_run_line: "Live control enabled".into(),
        }
    }

    #[test]
    fn diagnostics_scrubs_pii_paths_uuids_and_caps_rolling_buffers() {
        let mut rec = DiagnosticsRecorder::new();
        let caps = sample_caps();

        for i in 0..500u64 {
            let obs = Observation {
                now_ms: i * 1_000,
                gpu_uuid: Some("GPU-99999999-aaaa-bbbb-cccc-111122223333".into()),
                gpu_temp_c: Some(62.5),
                gpu_temp_quality: SignalQuality::Fresh,
                gpu_power_mw: Some(221_000),
                gpu_util_pct: Some(49.0),
                cpu_total_pct: Some(31.0),
                fps_p50: Some(280.0),
                fps_low_p99: Some(245.0),
                fps_quality: FpsQuality::Qualified,
                foreground: ForegroundContext {
                    exe: Some(r"C:\Users\Alice\Games\cs2.exe".into()),
                    ..Default::default()
                },
                ..Default::default()
            };
            let wl = WorkloadState {
                observed_kind: WorkloadKind::Game,
                ..Default::default()
            };
            let reason = format!(
                "Step {i} on C:\\Users\\Alice\\Secret\\app.exe GPU-abcdef01-2345-6789-abcd-ef0123456789 uuid 123e4567-e89b-12d3-a456-426614174000"
            );
            let rung = if i % 2 == 0 { 4 } else { 3 };
            rec.record(&obs, &wl, &sample_decision(GovernorPhase::Calibrating, rung, &reason));
        }

        assert_eq!(rec.sample_count(), MAX_TELEMETRY_SAMPLES);
        assert_eq!(rec.transition_count(), MAX_TRANSITIONS);

        let displays = vec![DisplayInfo {
            id: "DISPLAY1".into(),
            name: "Display 1".into(),
            primary: true,
            width: 2560,
            height: 1440,
            refresh_num: 330,
            refresh_den: 1,
            dpi: 96,
            rc_work: (0, 0, 2560, 1400),
            rc_monitor: (0, 0, 2560, 1440),
        }];
        let mut cfg = V3Config::default();
        cfg.learned_game_rungs.insert("cs2.exe".into(), 3);

        let bundle = rec.build_bundle(&caps, &displays, &cfg, "Yes", "Live", "Qualified", "Available");
        let json = serde_json::to_string(&bundle).unwrap();

        assert!(!json.contains("GPU-12345678"));
        assert!(!json.contains("GPU-abcdef01"));
        assert!(!json.contains("123e4567-e89b-12d3-a456-426614174000"));
        assert!(!json.contains(r"C:\Users\Alice"));
        assert!(!json.contains("Alice"));
        assert!(json.contains("cs2.exe"));
        assert!(json.contains("NVIDIA GeForce RTX 5090"));

        // Verify env username/computername are never leaked if set.
        if let Ok(u) = std::env::var("USERNAME") {
            if u.trim().len() >= 3 {
                assert!(!json.to_ascii_lowercase().contains(&u.trim().to_ascii_lowercase()));
            }
        }

        assert_eq!(scrub_text("Holding R1 · Desktop calm."), "Holding R1 · Desktop calm.");
        assert_eq!(scrub_text("Would hold R1 · Desktop calm. GPU-1234-ABCD"), "Would hold R1 · Desktop calm. <gpu-uuid>");

        let url = format_github_issue_url(&bundle, Some("downshift-diagnostics-20261230-010000.json"));
        assert!(url.len() <= MAX_GITHUB_ISSUE_URL_LEN);
        assert!(is_allowed_external_url(&url), "URL must pass external allowlist: {url}");
        assert!(url.starts_with("https://github.com/zacariec/downshift/issues/new?labels=bug&title="));
    }

    #[test]
    fn export_diagnostics_file_writes_atomically() {
        let root = std::env::temp_dir().join(format!("Downshift.Diag.{}", uuid::Uuid::new_v4().simple()));
        let store = FileStore::new(root.join("data"), root.join("Config.wtf"), vec![]);
        let rec = DiagnosticsRecorder::new();
        let bundle = rec.build_bundle(&sample_caps(), &[], &V3Config::default(), "No", "Read-only", "Available", "Available");
        let path = export_diagnostics_file(&store, &bundle).unwrap();
        assert!(path.exists());
        assert!(path.file_name().unwrap().to_string_lossy().starts_with("downshift-diagnostics-"));
        let parsed: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed["version"], APP_VERSION);
        let _ = std::fs::remove_dir_all(&root);
    }
}
