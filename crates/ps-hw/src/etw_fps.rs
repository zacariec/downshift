use ps_core::FpsQuality;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use uuid::Uuid;
use windows::core::{GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::WIN32_ERROR;
use windows::Win32::System::Diagnostics::Etw::{
    CloseTrace, ControlTraceW, EnableTraceEx2, OpenTraceW, ProcessTrace, StartTraceW,
    CONTROLTRACE_HANDLE, ENABLE_TRACE_PARAMETERS, ENABLE_TRACE_PARAMETERS_VERSION_2,
    EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_FILTER_DESCRIPTOR, EVENT_FILTER_TYPE_EVENT_ID,
    EVENT_RECORD, EVENT_TRACE_CONTROL_QUERY, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW,
    EVENT_TRACE_PROPERTIES, EVENT_TRACE_REAL_TIME_MODE, PROCESSTRACE_HANDLE,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, WNODE_FLAG_TRACED_GUID,
};
use windows::Win32::System::Performance::QueryPerformanceFrequency;

// Microsoft-Windows-DXGI {CA11C036-0102-4A2D-A6AD-F03CFED5D3C9}
const DXGI_PROVIDER: GUID = GUID::from_u128(0xca11c036_0102_4a2d_a6ad_f03cfed5d3c9);
const TRACE_LEVEL_INFORMATION: u8 = 4;

/// DXGI ETW event IDs (per PresentMon's generated Microsoft_Windows_DXGI.h).
/// Event ID 45 is `ResizeBuffers_Start` and MUST NOT be counted as a presented frame.
pub const DXGI_EVENT_PRESENT_START: u16 = 42;
pub const DXGI_EVENT_RESIZE_BUFFERS_START: u16 = 45;
pub const DXGI_EVENT_PRESENT_MPO_START: u16 = 55;

/// Proposed replay qualification gates (PREBUILD-SCRUTINY-V3.md §4).
pub const MIN_QUALIFIED_INTERVALS: usize = 300;
pub const MIN_QUALIFIED_WINDOW_MS: u64 = 5_000;
pub const MAX_EVENT_WINDOW_MS: u64 = 10_000;
pub const STALE_AFTER_MS: u64 = 3_000;
pub const MAX_VALID_INTERVAL_MS: f64 = 2_000.0;
pub const LOSS_RECOVERY_GRACE_MS: u64 = 2_000;
const TRIM_KEEP_WINDOW_MS: u64 = 12_000;
const MAX_STORED_EVENTS_PER_PID: usize = 16_384;
const MAX_TRACKED_PIDS: usize = 64;

#[repr(C)]
struct EventFilterEventIdTwo {
    filter_in: u8,
    reserved: u8,
    count: u16,
    events: [u16; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawDxgiEvent {
    pub event_id: u16,
    pub pid: u32,
    pub swap_chain: u64,
    pub qpc_timestamp: i64,
    pub process_start_time_100ns: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FpsMetrics {
    pub median_fps: Option<f64>,
    pub low_p99_fps: Option<f64>,
    pub interval_count: usize,
    pub window_ms: u64,
    pub quality: FpsQuality,
    pub events_lost: u32,
    pub buffers_lost: u32,
}

impl FpsMetrics {
    pub fn unavailable(quality: FpsQuality, events_lost: u32, buffers_lost: u32) -> Self {
        Self {
            median_fps: None,
            low_p99_fps: None,
            interval_count: 0,
            window_ms: 0,
            quality,
            events_lost,
            buffers_lost,
        }
    }
}

pub fn is_present_event_id(event_id: u16) -> bool {
    event_id == DXGI_EVENT_PRESENT_START || event_id == DXGI_EVENT_PRESENT_MPO_START
}

/// Tracks cumulative Windows ETW `EventsLost` / `RealTimeBuffersLost` counters as per-poll deltas
/// so a transient Alt+Tab or mode-switch drop automatically recovers `Lost -> Warming -> Qualified`
/// once fresh post-loss frames arrive, while sustained drops remain honestly `Lost`.
#[derive(Debug, Clone, Default)]
pub struct EtwLossTracker {
    last_seen_events_lost: u32,
    last_seen_buffers_lost: u32,
    last_loss_qpc: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LossPollOutcome {
    pub delta_events_lost: u32,
    pub delta_buffers_lost: u32,
    pub active_loss: bool,
    pub filter_after_qpc: Option<i64>,
}

impl EtwLossTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_loss_qpc(&self) -> Option<i64> {
        self.last_loss_qpc
    }

    /// Observe cumulative ETW session counters and return delta loss state.
    pub fn record_poll(
        &mut self,
        cumulative_events_lost: u32,
        cumulative_buffers_lost: u32,
        now_qpc: Option<i64>,
    ) -> LossPollOutcome {
        let delta_ev = cumulative_events_lost.saturating_sub(self.last_seen_events_lost);
        let delta_buf = cumulative_buffers_lost.saturating_sub(self.last_seen_buffers_lost);
        self.last_seen_events_lost = self.last_seen_events_lost.max(cumulative_events_lost);
        self.last_seen_buffers_lost = self.last_seen_buffers_lost.max(cumulative_buffers_lost);

        if delta_ev > 0 || delta_buf > 0 {
            if let Some(nq) = now_qpc {
                self.last_loss_qpc = Some(nq);
            }
            return LossPollOutcome {
                delta_events_lost: delta_ev,
                delta_buffers_lost: delta_buf,
                active_loss: true,
                filter_after_qpc: self.last_loss_qpc,
            };
        }

        LossPollOutcome {
            delta_events_lost: 0,
            delta_buffers_lost: 0,
            active_loss: false,
            filter_after_qpc: self.last_loss_qpc,
        }
    }

    /// Record cumulative loss counters and compute FPS metrics with automatic post-loss recovery.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_metrics(
        &mut self,
        events: &[RawDxgiEvent],
        pid: u32,
        process_start_time_100ns: Option<u64>,
        qpc_freq: i64,
        now_qpc: Option<i64>,
        cumulative_events_lost: u32,
        cumulative_buffers_lost: u32,
    ) -> FpsMetrics {
        let outcome = self.record_poll(cumulative_events_lost, cumulative_buffers_lost, now_qpc);
        if outcome.active_loss {
            return FpsMetrics::unavailable(
                FpsQuality::Lost,
                outcome.delta_events_lost,
                outcome.delta_buffers_lost,
            );
        }

        if let Some(loss_qpc) = outcome.filter_after_qpc {
            let fresh: Vec<RawDxgiEvent> = events
                .iter()
                .copied()
                .filter(|ev| ev.qpc_timestamp > loss_qpc)
                .collect();

            let fresh_present_count = fresh
                .iter()
                .filter(|ev| {
                    is_present_event_id(ev.event_id)
                        && ev.pid == pid
                        && ev.qpc_timestamp > 0
                        && match (process_start_time_100ns, ev.process_start_time_100ns) {
                            (Some(exp), Some(got)) => exp == got,
                            _ => true,
                        }
                })
                .count();

            let within_grace = match (now_qpc, qpc_freq > 0) {
                (Some(nq), true) => {
                    let elapsed_ms = (nq.saturating_sub(loss_qpc) as f64 / qpc_freq as f64) * 1000.0;
                    elapsed_ms < LOSS_RECOVERY_GRACE_MS as f64
                }
                _ => false,
            };

            if fresh_present_count < 2 && within_grace {
                return FpsMetrics::unavailable(FpsQuality::Lost, 0, 0);
            }

            return compute_fps_metrics_from_events(
                &fresh,
                pid,
                process_start_time_100ns,
                qpc_freq,
                now_qpc,
                0,
                0,
            );
        }

        compute_fps_metrics_from_events(
            events,
            pid,
            process_start_time_100ns,
            qpc_freq,
            now_qpc,
            0,
            0,
        )
    }
}

/// Pure, deterministic FPS & p99-derived low calculator from raw QPC-timestamped DXGI events.
///
/// Guarantees:
/// - Accepts ONLY Event IDs `42` (`Present_Start`) and `55` (`PresentMultiplaneOverlay_Start`).
/// - Rejects Event ID `45` (`ResizeBuffers_Start`).
/// - Uses QPC timestamps and `qpc_freq` consistently (never callback wall/arrival time).
/// - Produces identical results under ordered or batched/out-of-order callback delivery.
/// - Separates PID lifetimes when `process_start_time_100ns` is known.
/// - Groups by swap chain and uses the primary (busiest) swap chain for `N-1` intervals.
/// - Reports `p50` median FPS (`1000 / median_ms`) and `p99`-derived low (`1000 / p99_ms`).
/// - Surfaces `Lost` on any ETW event/buffer loss, `Stale` when newest event exceeds threshold,
///   `Warming` before `>= 300` valid intervals over `>= 5 s`, and `Unavailable` when empty.
/// - Never labels missing events as anti-cheat blocking.
pub fn compute_fps_metrics_from_events(
    events: &[RawDxgiEvent],
    pid: u32,
    process_start_time_100ns: Option<u64>,
    qpc_freq: i64,
    now_qpc: Option<i64>,
    events_lost: u32,
    buffers_lost: u32,
) -> FpsMetrics {
    if qpc_freq <= 0 {
        return FpsMetrics::unavailable(FpsQuality::Unavailable, events_lost, buffers_lost);
    }
    if events_lost > 0 || buffers_lost > 0 {
        return FpsMetrics::unavailable(FpsQuality::Lost, events_lost, buffers_lost);
    }

    // First collect all matching valid present events so we can window BEFORE picking swap chain.
    let mut matching: Vec<(u64, i64)> = Vec::new();
    let mut newest_any: i64 = 0;
    for ev in events {
        if !is_present_event_id(ev.event_id) {
            continue;
        }
        if ev.pid != pid || ev.qpc_timestamp <= 0 {
            continue;
        }
        if let (Some(expected_start), Some(ev_start)) =
            (process_start_time_100ns, ev.process_start_time_100ns)
        {
            if expected_start != ev_start {
                continue;
            }
        }
        if ev.qpc_timestamp > newest_any {
            newest_any = ev.qpc_timestamp;
        }
        matching.push((ev.swap_chain, ev.qpc_timestamp));
    }

    if matching.is_empty() {
        return FpsMetrics::unavailable(FpsQuality::Unavailable, events_lost, buffers_lost);
    }

    let freq_f = qpc_freq as f64;
    let window_ticks = ((MAX_EVENT_WINDOW_MS as i128 * qpc_freq as i128) / 1000) as i64;
    let ref_qpc = now_qpc.unwrap_or(newest_any);
    let cutoff_qpc = ref_qpc.saturating_sub(window_ticks);

    // Filter to the recent MAX_EVENT_WINDOW_MS window BEFORE grouping/selecting the swap chain
    // so an old pre-Alt+Tab dead swap chain cannot outvote a freshly recreated swap chain.
    let mut chains: HashMap<u64, Vec<i64>> = HashMap::new();
    for &(sc, ts) in &matching {
        if ts >= cutoff_qpc {
            chains.entry(sc).or_default().push(ts);
        }
    }

    if chains.is_empty() {
        if let Some(nq) = now_qpc {
            let age_ms = (nq.saturating_sub(newest_any) as f64 / freq_f) * 1000.0;
            if age_ms > STALE_AFTER_MS as f64 {
                return FpsMetrics::unavailable(FpsQuality::Stale, events_lost, buffers_lost);
            }
        }
        return FpsMetrics::unavailable(FpsQuality::Unavailable, events_lost, buffers_lost);
    }

    // Prefer active non-stale swap chains (newest event within STALE_AFTER_MS of now_qpc) over
    // stale dead chains; break ties by highest event count, then lowest swap-chain ID.
    let stale_ticks = ((STALE_AFTER_MS as i128 * qpc_freq as i128) / 1000) as i64;
    let Some((_, mut timestamps)) = chains.into_iter().max_by(|(id_a, a), (id_b, b)| {
        let newest_a = a.iter().copied().max().unwrap_or(0);
        let newest_b = b.iter().copied().max().unwrap_or(0);
        let fresh_a = match now_qpc {
            Some(nq) => nq.saturating_sub(newest_a) <= stale_ticks,
            None => true,
        };
        let fresh_b = match now_qpc {
            Some(nq) => nq.saturating_sub(newest_b) <= stale_ticks,
            None => true,
        };
        fresh_a
            .cmp(&fresh_b)
            .then_with(|| a.len().cmp(&b.len()))
            .then_with(|| id_b.cmp(id_a))
    }) else {
        return FpsMetrics::unavailable(FpsQuality::Unavailable, events_lost, buffers_lost);
    };

    if timestamps.is_empty() {
        return FpsMetrics::unavailable(FpsQuality::Unavailable, events_lost, buffers_lost);
    }

    // Sort ascending so ordered vs batched/out-of-order delivery yields identical metrics.
    timestamps.sort_unstable();

    let newest = *timestamps.last().unwrap();
    let oldest_allowed = newest.saturating_sub(window_ticks);
    let first_idx = timestamps.partition_point(|&t| t < oldest_allowed);
    let slice = &timestamps[first_idx..];

    let mut stale = false;
    if let Some(nq) = now_qpc {
        let age_ms = (nq.saturating_sub(newest) as f64 / freq_f) * 1000.0;
        if age_ms > STALE_AFTER_MS as f64 {
            stale = true;
        }
    }

    if slice.len() < 2 {
        return FpsMetrics::unavailable(
            if stale {
                FpsQuality::Stale
            } else {
                FpsQuality::Warming
            },
            events_lost,
            buffers_lost,
        );
    }

    // Compute N-1 valid intervals in milliseconds, discarding zero/negative/discontinuity jumps.
    let mut intervals_ms: Vec<f64> = Vec::with_capacity(slice.len() - 1);
    for pair in slice.windows(2) {
        let dt_ticks = pair[1] - pair[0];
        if dt_ticks <= 0 {
            continue;
        }
        let dt_ms = (dt_ticks as f64 / freq_f) * 1000.0;
        if dt_ms <= 0.0 || dt_ms > MAX_VALID_INTERVAL_MS || !dt_ms.is_finite() {
            continue;
        }
        intervals_ms.push(dt_ms);
    }

    if intervals_ms.is_empty() {
        return FpsMetrics::unavailable(
            if stale {
                FpsQuality::Stale
            } else {
                FpsQuality::Warming
            },
            events_lost,
            buffers_lost,
        );
    }

    let window_ms = ((slice.last().unwrap() - slice.first().unwrap()) as f64 / freq_f * 1000.0)
        .max(0.0) as u64;

    intervals_ms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = intervals_ms.len();
    let median_ms = if n % 2 == 1 {
        intervals_ms[n / 2]
    } else {
        (intervals_ms[n / 2 - 1] + intervals_ms[n / 2]) * 0.5
    };
    let p99_idx = (((n - 1) as f64) * 0.99).ceil() as usize;
    let p99_ms = intervals_ms[p99_idx.min(n - 1)];

    let median_fps = (1000.0 / median_ms).clamp(0.5, 2000.0);
    let low_p99_fps = (1000.0 / p99_ms).clamp(0.5, 2000.0);

    let quality = if stale {
        FpsQuality::Stale
    } else if n >= MIN_QUALIFIED_INTERVALS && window_ms >= MIN_QUALIFIED_WINDOW_MS {
        FpsQuality::Qualified
    } else {
        FpsQuality::Warming
    };

    FpsMetrics {
        median_fps: Some(median_fps),
        low_p99_fps: Some(low_p99_fps),
        interval_count: n,
        window_ms,
        quality,
        events_lost,
        buffers_lost,
    }
}

/// Safely aligned `EVENT_TRACE_PROPERTIES` storage (8-byte alignment guaranteed via `Vec<u64>`).
pub struct AlignedTraceProperties {
    words: Vec<u64>,
}

impl AlignedTraceProperties {
    pub fn new(session_name_w: &[u16]) -> Self {
        let hdr_size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>();
        let name_bytes = session_name_w.len() * 2;
        let total_bytes = hdr_size + name_bytes + 32;
        let word_count = (total_bytes + 7) / 8;
        let mut words = vec![0u64; word_count];
        let ptr = words.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
        unsafe {
            (*ptr).Wnode.BufferSize = (word_count * 8) as u32;
            (*ptr).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
            (*ptr).Wnode.ClientContext = 1; // QPC timestamps in EVENT_HEADER.TimeStamp
            (*ptr).BufferSize = 128; // 128 KB per buffer for high-FPS bursts
            (*ptr).MinimumBuffers = 32;
            (*ptr).MaximumBuffers = 128;
            (*ptr).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
            (*ptr).LoggerNameOffset = hdr_size as u32;
            (*ptr).FlushTimer = 1;
        }
        Self { words }
    }

    pub fn as_mut_ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.words.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES
    }

    pub fn byte_ptr(&self) -> *const u8 {
        self.words.as_ptr() as *const u8
    }

    pub fn events_lost(&self) -> u32 {
        unsafe { (*(self.words.as_ptr() as *const EVENT_TRACE_PROPERTIES)).EventsLost }
    }

    pub fn buffers_lost(&self) -> u32 {
        unsafe { (*(self.words.as_ptr() as *const EVENT_TRACE_PROPERTIES)).RealTimeBuffersLost }
    }
}

struct EtwSharedState {
    buckets: Mutex<HashMap<u32, Vec<RawDxgiEvent>>>,
    events_lost: AtomicU32,
    buffers_lost: AtomicU32,
    qpc_freq: i64,
    stopping: AtomicBool,
}

impl EtwSharedState {
    fn new(qpc_freq: i64) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            events_lost: AtomicU32::new(0),
            buffers_lost: AtomicU32::new(0),
            qpc_freq,
            stopping: AtomicBool::new(false),
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn current_qpc() -> Option<i64> {
    let mut counter = 0i64;
    let ok = unsafe { windows::Win32::System::Performance::QueryPerformanceCounter(&mut counter) };
    if ok.is_ok() && counter > 0 {
        Some(counter)
    } else {
        None
    }
}

fn query_qpc_freq() -> i64 {
    let mut freq = 0i64;
    let ok = unsafe { QueryPerformanceFrequency(&mut freq) };
    if ok.is_ok() && freq > 0 {
        freq
    } else {
        10_000_000
    }
}

fn extract_swap_chain_hint(rec: &EVENT_RECORD) -> u64 {
    if rec.UserData.is_null() || rec.UserDataLength < 8 {
        return 0;
    }
    let bytes = unsafe { std::slice::from_raw_parts(rec.UserData as *const u8, 8) };
    u64::from_ne_bytes(bytes.try_into().unwrap_or([0u8; 8]))
}

unsafe extern "system" fn event_record_callback(record: *mut EVENT_RECORD) {
    if record.is_null() {
        return;
    }
    let rec = unsafe { &*record };
    if rec.UserContext.is_null() {
        return;
    }
    let state = unsafe { &*(rec.UserContext as *const EtwSharedState) };
    if state.stopping.load(Ordering::Relaxed) {
        return;
    }
    // Strictly validate DXGI provider and Event ID (42 or 55 only; reject 45 ResizeBuffers).
    if rec.EventHeader.ProviderId != DXGI_PROVIDER {
        return;
    }
    let eid = rec.EventHeader.EventDescriptor.Id;
    if !is_present_event_id(eid) {
        return;
    }
    let pid = rec.EventHeader.ProcessId;
    if pid == 0 {
        return;
    }
    let qpc_ts = rec.EventHeader.TimeStamp;
    if qpc_ts <= 0 {
        return;
    }
    let ev = RawDxgiEvent {
        event_id: eid,
        pid,
        swap_chain: extract_swap_chain_hint(rec),
        qpc_timestamp: qpc_ts,
        process_start_time_100ns: None,
    };

    if let Ok(mut map) = state.buckets.try_lock() {
        let buf = map.entry(pid).or_default();
        if buf.len() >= MAX_STORED_EVENTS_PER_PID {
            // Prune events older than 12s relative to the newest timestamp (or oldest 25% fallback
            // if a game runs > 1,365 FPS) so high-FPS play never drops below MIN_QUALIFIED_WINDOW_MS.
            let keep_ticks =
                ((TRIM_KEEP_WINDOW_MS as i128 * state.qpc_freq as i128) / 1000) as i64;
            let cutoff = qpc_ts.saturating_sub(keep_ticks);
            let before_len = buf.len();
            buf.retain(|e| e.qpc_timestamp >= cutoff);
            if buf.len() == before_len {
                let drain = (buf.len() / 4).max(1);
                buf.drain(0..drain);
            }
        }
        buf.push(ev);
        if map.len() > MAX_TRACKED_PIDS {
            if let Some((&oldest_pid, _)) = map.iter().min_by_key(|(_, v)| {
                v.last().map(|e| e.qpc_timestamp).unwrap_or(0)
            }) {
                map.remove(&oldest_pid);
            }
        }
    }
}

/// Strictly external, read-only Windows ETW DXGI Present observer.
/// Uses a unique owned session per instance (never kills another consumer's session),
/// properly aligned `EVENT_TRACE_PROPERTIES`, QPC `EVENT_HEADER.TimeStamp` timing,
/// buffer-loss tracking, and explicit worker thread join on drop.
pub struct EtwFpsMonitor {
    session_name: String,
    session_handle: CONTROLTRACE_HANDLE,
    trace_handle: PROCESSTRACE_HANDLE,
    qpc_freq: i64,
    state: Arc<EtwSharedState>,
    loss_tracker: Mutex<EtwLossTracker>,
    worker: Option<JoinHandle<()>>,
}

unsafe impl Send for EtwFpsMonitor {}
unsafe impl Sync for EtwFpsMonitor {}

impl EtwFpsMonitor {
    pub fn start() -> io::Result<Self> {
        let session_name = format!(
            "Downshift-V3-DXGI-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        );
        let name_w = to_wide(&session_name);
        let mut props = AlignedTraceProperties::new(&name_w);

        let mut session_handle = CONTROLTRACE_HANDLE::default();
        let start_err = unsafe {
            StartTraceW(
                &mut session_handle,
                PCWSTR(name_w.as_ptr()),
                props.as_mut_ptr(),
            )
        };
        if start_err != WIN32_ERROR(0) {
            return Err(io::Error::new(
                if start_err.0 == 5 {
                    io::ErrorKind::PermissionDenied
                } else {
                    io::ErrorKind::Other
                },
                format!("ETW StartTraceW failed ({}).", start_err.0),
            ));
        }

        let qpc_freq = query_qpc_freq();
        let state = Arc::new(EtwSharedState::new(qpc_freq));
        let state_for_ctx = Arc::clone(&state);
        let state_ptr = Arc::as_ptr(&state_for_ctx) as *mut core::ffi::c_void;

        let mut logger_name = to_wide(&session_name);
        let mut logfile = EVENT_TRACE_LOGFILEW::default();
        logfile.LoggerName = PWSTR(logger_name.as_mut_ptr());
        logfile.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        logfile.Anonymous2.EventRecordCallback = Some(event_record_callback);
        logfile.Context = state_ptr;

        // Open and start the consumer thread BEFORE enabling the DXGI provider so initial bursts
        // are drained immediately without filling real-time buffers.
        let trace_handle = unsafe { OpenTraceW(&mut logfile) };
        if trace_handle.Value == u64::MAX {
            let mut stop_props = AlignedTraceProperties::new(&name_w);
            unsafe {
                let _ = ControlTraceW(
                    session_handle,
                    PCWSTR(name_w.as_ptr()),
                    stop_props.as_mut_ptr(),
                    EVENT_TRACE_CONTROL_STOP,
                );
            }
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "ETW OpenTraceW failed.",
            ));
        }

        let raw_val = trace_handle.Value;
        let worker_state = state_for_ctx;
        let worker = match thread::Builder::new()
            .name("ps-v3-etw-dxgi".into())
            .spawn(move || {
                crate::cpu_proc::enable_background_thread_eco_qos();
                let _keep_alive = worker_state;
                let handles = [PROCESSTRACE_HANDLE { Value: raw_val }];
                unsafe {
                    let _ = ProcessTrace(&handles, None, None);
                }
            }) {
            Ok(h) => h,
            Err(e) => {
                state.stopping.store(true, Ordering::Relaxed);
                let mut stop_props = AlignedTraceProperties::new(&name_w);
                unsafe {
                    let _ = ControlTraceW(
                        session_handle,
                        PCWSTR(name_w.as_ptr()),
                        stop_props.as_mut_ptr(),
                        EVENT_TRACE_CONTROL_STOP,
                    );
                    let _ = CloseTrace(trace_handle);
                }
                return Err(e);
            }
        };

        // Enable DXGI with a kernel Event ID filter for Present_Start (42) & PresentMPO_Start (55).
        // Fall back to unfiltered EnableTraceEx2 if the OS rejects the filter descriptor.
        let event_filter = EventFilterEventIdTwo {
            filter_in: 1,
            reserved: 0,
            count: 2,
            events: [DXGI_EVENT_PRESENT_START, DXGI_EVENT_PRESENT_MPO_START],
        };
        let mut filter_desc = EVENT_FILTER_DESCRIPTOR {
            Ptr: &event_filter as *const EventFilterEventIdTwo as u64,
            Size: std::mem::size_of::<EventFilterEventIdTwo>() as u32,
            Type: EVENT_FILTER_TYPE_EVENT_ID,
        };
        let mut enable_params = ENABLE_TRACE_PARAMETERS {
            Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
            FilterDescCount: 1,
            EnableFilterDesc: &mut filter_desc,
            ..Default::default()
        };

        let mut enable_err = unsafe {
            EnableTraceEx2(
                session_handle,
                &DXGI_PROVIDER,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_INFORMATION,
                u64::MAX,
                0,
                0,
                Some(&enable_params),
            )
        };
        if enable_err != WIN32_ERROR(0) {
            enable_err = unsafe {
                EnableTraceEx2(
                    session_handle,
                    &DXGI_PROVIDER,
                    EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                    TRACE_LEVEL_INFORMATION,
                    u64::MAX,
                    0,
                    0,
                    None,
                )
            };
        }
        // Suppress unused-mut lint on targets where EnableFilterDesc takes *mut.
        let _ = &mut enable_params;

        if enable_err != WIN32_ERROR(0) {
            state.stopping.store(true, Ordering::Relaxed);
            let mut stop_props = AlignedTraceProperties::new(&name_w);
            unsafe {
                let _ = ControlTraceW(
                    session_handle,
                    PCWSTR(name_w.as_ptr()),
                    stop_props.as_mut_ptr(),
                    EVENT_TRACE_CONTROL_STOP,
                );
                let _ = CloseTrace(trace_handle);
            }
            let _ = worker.join();
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("ETW EnableTraceEx2 failed ({}).", enable_err.0),
            ));
        }

        Ok(Self {
            session_name,
            session_handle,
            trace_handle,
            qpc_freq,
            state,
            loss_tracker: Mutex::new(EtwLossTracker::new()),
            worker: Some(worker),
        })
    }

    pub fn session_name(&self) -> &str {
        &self.session_name
    }

    pub fn poll_losses(&self) -> (u32, u32) {
        let name_w = to_wide(&self.session_name);
        let mut props = AlignedTraceProperties::new(&name_w);
        let err = unsafe {
            ControlTraceW(
                self.session_handle,
                PCWSTR(name_w.as_ptr()),
                props.as_mut_ptr(),
                EVENT_TRACE_CONTROL_QUERY,
            )
        };
        if err == WIN32_ERROR(0) {
            let ev_lost = props.events_lost();
            let buf_lost = props.buffers_lost();
            self.state.events_lost.store(ev_lost, Ordering::Relaxed);
            self.state.buffers_lost.store(buf_lost, Ordering::Relaxed);
            (ev_lost, buf_lost)
        } else {
            (
                self.state.events_lost.load(Ordering::Relaxed),
                self.state.buffers_lost.load(Ordering::Relaxed),
            )
        }
    }

    pub fn metrics_for_pid(&self, pid: u32, process_start_time_100ns: Option<u64>) -> FpsMetrics {
        let (ev_lost, buf_lost) = self.poll_losses();
        let now_qpc = current_qpc();
        let snapshot: Vec<RawDxgiEvent> = self
            .state
            .buckets
            .lock()
            .ok()
            .and_then(|map| map.get(&pid).cloned())
            .unwrap_or_default();
        if let Ok(mut tracker) = self.loss_tracker.lock() {
            tracker.compute_metrics(
                &snapshot,
                pid,
                process_start_time_100ns,
                self.qpc_freq,
                now_qpc,
                ev_lost,
                buf_lost,
            )
        } else {
            compute_fps_metrics_from_events(
                &snapshot,
                pid,
                process_start_time_100ns,
                self.qpc_freq,
                now_qpc,
                0,
                0,
            )
        }
    }

    /// Backwards-compatible v2 helper returning rounded median FPS when available.
    pub fn fps_for_pid(&self, pid: u32) -> Option<f64> {
        let m = self.metrics_for_pid(pid, None);
        if matches!(m.quality, FpsQuality::Qualified | FpsQuality::Warming) {
            m.median_fps.map(|v| v.round())
        } else {
            None
        }
    }
}

impl Drop for EtwFpsMonitor {
    fn drop(&mut self) {
        self.state.stopping.store(true, Ordering::Relaxed);
        let name_w = to_wide(&self.session_name);
        let mut props = AlignedTraceProperties::new(&name_w);
        unsafe {
            let _ = ControlTraceW(
                self.session_handle,
                PCWSTR(name_w.as_ptr()),
                props.as_mut_ptr(),
                EVENT_TRACE_CONTROL_STOP,
            );
            let _ = CloseTrace(self.trace_handle);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}
