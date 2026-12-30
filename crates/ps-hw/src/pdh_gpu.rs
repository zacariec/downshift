use ps_core::SignalQuality;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use windows::core::PCWSTR;
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
};

const GPU_ENGINE_COUNTER_PATH: &str = r"\GPU Engine(*)\Utilization Percentage";
const GPU_PROC_MEM_COUNTER_PATH: &str = r"\GPU Process Memory(*)\Dedicated Usage";
const MAX_PDH_RETRIES: usize = 4;
const ERROR_SUCCESS: u32 = 0;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GpuEngineType {
    Engine3D,
    Compute,
    VideoDecode,
    VideoEncode,
    Other(String),
}

impl GpuEngineType {
    pub fn from_raw(raw: &str) -> Self {
        let lower = raw.to_ascii_lowercase();
        if lower == "3d" {
            Self::Engine3D
        } else if lower == "compute"
            || lower.starts_with("compute_")
            || lower == "cuda"
            || lower == "high priority compute"
            || lower == "highprioritycompute"
            || lower == "hip"
            || lower == "rocm"
            || lower == "directml"
            || lower == "npu"
        {
            Self::Compute
        } else if lower == "videodecode" || lower.starts_with("videodecode") {
            Self::VideoDecode
        } else if lower == "videoencode" || lower.starts_with("videoencode") {
            Self::VideoEncode
        } else {
            Self::Other(raw.to_string())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGpuEngineInstance {
    pub pid: u32,
    pub luid: (i32, u32), // (high_part as i32, low_part as u32)
    pub phys: u32,
    pub eng: u32,
    pub eng_type: GpuEngineType,
    pub raw_type: String,
}

fn parse_hex_or_dec_u32(s: &str) -> Option<u32> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u32>().ok().or_else(|| u32::from_str_radix(s, 16).ok())
    }
}

/// Parse a Windows WDDM PDH GPU Engine instance name:
/// `pid_<N>_luid_0x<hi>_0x<lo>_phys_<P>_eng_<E>_engtype_<Type>`
pub fn parse_gpu_engine_instance(instance: &str) -> Option<ParsedGpuEngineInstance> {
    let parts: Vec<&str> = instance.split('_').collect();
    let mut pid: Option<u32> = None;
    let mut luid: Option<(i32, u32)> = None;
    let mut phys: Option<u32> = None;
    let mut eng: Option<u32> = None;
    let mut raw_type: Option<String> = None;

    let mut i = 0;
    while i < parts.len() {
        let key = parts[i].to_ascii_lowercase();
        match key.as_str() {
            "pid" if i + 1 < parts.len() => {
                pid = parts[i + 1].parse::<u32>().ok();
                i += 2;
            }
            "luid" if i + 2 < parts.len() => {
                let hi = parse_hex_or_dec_u32(parts[i + 1])?;
                let lo = parse_hex_or_dec_u32(parts[i + 2])?;
                luid = Some((hi as i32, lo));
                i += 3;
            }
            "phys" if i + 1 < parts.len() => {
                phys = parts[i + 1].parse::<u32>().ok();
                i += 2;
            }
            "eng" if i + 1 < parts.len() => {
                eng = parts[i + 1].parse::<u32>().ok();
                i += 2;
            }
            "engtype" if i + 1 < parts.len() => {
                raw_type = Some(parts[i + 1..].join("_"));
                break;
            }
            _ => i += 1,
        }
    }

    let raw = raw_type?;
    let eng_type = GpuEngineType::from_raw(&raw);
    Some(ParsedGpuEngineInstance {
        pid: pid?,
        luid: luid?,
        phys: phys.unwrap_or(0),
        eng: eng.unwrap_or(0),
        eng_type,
        raw_type: raw,
    })
}

/// Per-adapter utilization grouped strictly by engine type.
/// Never sums unrelated engine types into one percentage!
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AdapterEngineUtil {
    pub luid: (i32, u32),
    pub util_3d_pct: f64,
    pub util_compute_pct: f64,
    pub util_video_decode_pct: f64,
    pub util_video_encode_pct: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PidEngineUtil {
    pub pid: u32,
    pub util_3d_pct: f64,
    pub util_compute_pct: f64,
    pub util_video_decode_pct: f64,
    pub util_video_encode_pct: f64,
}

#[derive(Debug, Clone, Default)]
pub struct AdapterEngineMap {
    pub by_adapter: HashMap<(i32, u32), AdapterEngineUtil>,
    pub by_pid: HashMap<u32, PidEngineUtil>,
    pub by_pid_vram_mb: HashMap<u32, u64>,
    pub quality: SignalQuality,
    pub degraded_reason: Option<String>,
    pub instance_count: usize,
}

impl AdapterEngineMap {
    pub fn total_3d_pct(&self) -> Option<f64> {
        if self.quality != SignalQuality::Fresh {
            return None;
        }
        Some(
            self.by_adapter
                .values()
                .map(|a| a.util_3d_pct)
                .fold(0.0f64, f64::max),
        )
    }

    pub fn total_compute_pct(&self) -> Option<f64> {
        if self.quality != SignalQuality::Fresh {
            return None;
        }
        Some(
            self.by_adapter
                .values()
                .map(|a| a.util_compute_pct)
                .fold(0.0f64, f64::max),
        )
    }

    pub fn total_video_decode_pct(&self) -> Option<f64> {
        if self.quality != SignalQuality::Fresh {
            return None;
        }
        Some(
            self.by_adapter
                .values()
                .map(|a| a.util_video_decode_pct)
                .fold(0.0f64, f64::max),
        )
    }

    pub fn total_video_encode_pct(&self) -> Option<f64> {
        if self.quality != SignalQuality::Fresh {
            return None;
        }
        Some(
            self.by_adapter
                .values()
                .map(|a| a.util_video_encode_pct)
                .fold(0.0f64, f64::max),
        )
    }

    pub fn pid_3d_pct(&self, pid: u32) -> Option<f64> {
        if self.quality != SignalQuality::Fresh {
            return None;
        }
        Some(self.by_pid.get(&pid).map_or(0.0, |p| p.util_3d_pct))
    }

    pub fn pid_compute_pct(&self, pid: u32) -> Option<f64> {
        if self.quality != SignalQuality::Fresh {
            return None;
        }
        Some(self.by_pid.get(&pid).map_or(0.0, |p| p.util_compute_pct))
    }

    pub fn pid_vram_mb(&self, pid: u32) -> Option<u64> {
        if self.quality != SignalQuality::Fresh {
            return None;
        }
        self.by_pid_vram_mb.get(&pid).copied()
    }
}

/// Parse a Windows WDDM PDH GPU Process Memory instance name:
/// `pid_<N>_luid_0x<hi>_0x<lo>_phys_<P>`
pub fn parse_gpu_proc_mem_instance(instance: &str) -> Option<u32> {
    let parts: Vec<&str> = instance.split('_').collect();
    let mut i = 0;
    while i + 1 < parts.len() {
        if parts[i].eq_ignore_ascii_case("pid") {
            return parts[i + 1].parse::<u32>().ok();
        }
        i += 1;
    }
    None
}

/// Aggregate raw `(pid, dedicated_bytes)` samples into per-PID dedicated VRAM in MB.
pub fn aggregate_vram_samples(samples: &[(u32, f64)]) -> HashMap<u32, u64> {
    let mut bytes_by_pid: HashMap<u32, f64> = HashMap::new();
    for &(pid, bytes) in samples {
        if pid == 0 || !bytes.is_finite() || bytes < 0.0 {
            continue;
        }
        *bytes_by_pid.entry(pid).or_insert(0.0) += bytes;
    }
    bytes_by_pid
        .into_iter()
        .map(|(pid, b)| (pid, (b / (1024.0 * 1024.0)).round() as u64))
        .collect()
}

/// Pure aggregation helper so unit tests verify multi-adapter grouping and
/// no cross-engine summing without touching Windows PDH APIs.
pub fn aggregate_engine_samples(samples: &[(ParsedGpuEngineInstance, f64)]) -> AdapterEngineMap {
    // Accumulate clients sharing the SAME physical engine node: (luid, phys, eng, type) -> sum
    let mut node_sums: HashMap<((i32, u32), u32, u32, GpuEngineType), f64> = HashMap::new();
    let mut pid_node_sums: HashMap<(u32, (i32, u32), u32, u32, GpuEngineType), f64> =
        HashMap::new();

    for (inst, val) in samples {
        if !val.is_finite() || *val < 0.0 {
            continue;
        }
        if matches!(inst.eng_type, GpuEngineType::Other(_)) {
            continue;
        }
        let clamped_val = val.clamp(0.0, 100.0);
        *node_sums
            .entry((inst.luid, inst.phys, inst.eng, inst.eng_type.clone()))
            .or_insert(0.0) += clamped_val;
        *pid_node_sums
            .entry((
                inst.pid,
                inst.luid,
                inst.phys,
                inst.eng,
                inst.eng_type.clone(),
            ))
            .or_insert(0.0) += clamped_val;
    }

    // For each adapter and engine type, take MAX across nodes of the SAME type (clamped to 100).
    let mut by_adapter: HashMap<(i32, u32), AdapterEngineUtil> = HashMap::new();
    for ((luid, _phys, _eng, eng_type), sum) in node_sums {
        let entry = by_adapter
            .entry(luid)
            .or_insert_with(|| AdapterEngineUtil {
                luid,
                ..Default::default()
            });
        let pct = sum.clamp(0.0, 100.0);
        match eng_type {
            GpuEngineType::Engine3D => entry.util_3d_pct = entry.util_3d_pct.max(pct),
            GpuEngineType::Compute => entry.util_compute_pct = entry.util_compute_pct.max(pct),
            GpuEngineType::VideoDecode => {
                entry.util_video_decode_pct = entry.util_video_decode_pct.max(pct)
            }
            GpuEngineType::VideoEncode => {
                entry.util_video_encode_pct = entry.util_video_encode_pct.max(pct)
            }
            GpuEngineType::Other(_) => {}
        }
    }

    let mut by_pid: HashMap<u32, PidEngineUtil> = HashMap::new();
    for ((pid, _luid, _phys, _eng, eng_type), sum) in pid_node_sums {
        let entry = by_pid.entry(pid).or_insert_with(|| PidEngineUtil {
            pid,
            ..Default::default()
        });
        let pct = sum.clamp(0.0, 100.0);
        match eng_type {
            GpuEngineType::Engine3D => entry.util_3d_pct = entry.util_3d_pct.max(pct),
            GpuEngineType::Compute => entry.util_compute_pct = entry.util_compute_pct.max(pct),
            GpuEngineType::VideoDecode => {
                entry.util_video_decode_pct = entry.util_video_decode_pct.max(pct)
            }
            GpuEngineType::VideoEncode => {
                entry.util_video_encode_pct = entry.util_video_encode_pct.max(pct)
            }
            GpuEngineType::Other(_) => {}
        }
    }

    AdapterEngineMap {
        by_adapter,
        by_pid,
        by_pid_vram_mb: HashMap::new(),
        quality: SignalQuality::Fresh,
        degraded_reason: None,
        instance_count: samples.len(),
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// Reusable single-query WDDM PDH GPU Engine sensor.
/// Performs two-sample warm-up, reuses its item buffer, bounds retries on `PDH_MORE_DATA`
/// under PID churn, and degrades safely without panicking.
pub struct PdhGpuSensor {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    mem_counter: Option<PDH_HCOUNTER>,
    buffer: Vec<u8>,
    mem_buffer: Vec<u8>,
    seen_instances: HashSet<String>,
    collections: u64,
    degraded: bool,
    degraded_reason: Option<String>,
}

unsafe impl Send for PdhGpuSensor {}

impl PdhGpuSensor {
    pub fn new() -> Self {
        let mut query = PDH_HQUERY::default();
        let mut counter = PDH_HCOUNTER::default();
        let open_res = unsafe {
            windows::Win32::System::Performance::PdhOpenQueryW(PCWSTR::null(), 0, &mut query)
        };
        if open_res != ERROR_SUCCESS {
            return Self::degraded(format!("PDH PdhOpenQueryW failed (0x{open_res:X})."));
        }

        let path_w = to_wide(GPU_ENGINE_COUNTER_PATH);
        let add_res = unsafe {
            PdhAddEnglishCounterW(query, PCWSTR(path_w.as_ptr()), 0, &mut counter)
        };
        if add_res != ERROR_SUCCESS {
            unsafe {
                let _ = PdhCloseQuery(query);
            }
            return Self::degraded(format!(
                "PDH PdhAddEnglishCounterW failed (0x{add_res:X})."
            ));
        }

        // Optional universal per-PID dedicated VRAM counter (AMD/NVIDIA/Intel WDDM).
        let mut mem_counter_raw = PDH_HCOUNTER::default();
        let mem_path_w = to_wide(GPU_PROC_MEM_COUNTER_PATH);
        let mem_add = unsafe {
            PdhAddEnglishCounterW(query, PCWSTR(mem_path_w.as_ptr()), 0, &mut mem_counter_raw)
        };
        let mem_counter = if mem_add == ERROR_SUCCESS {
            Some(mem_counter_raw)
        } else {
            None
        };

        let mut sensor = Self {
            query,
            counter,
            mem_counter,
            buffer: Vec::with_capacity(64 * 1024),
            mem_buffer: Vec::with_capacity(32 * 1024),
            seen_instances: HashSet::new(),
            collections: 0,
            degraded: false,
            degraded_reason: None,
        };
        // Initial warm-up collection.
        let _ = sensor.sample();
        sensor
    }

    fn degraded(reason: String) -> Self {
        Self {
            query: PDH_HQUERY::default(),
            counter: PDH_HCOUNTER::default(),
            mem_counter: None,
            buffer: Vec::new(),
            mem_buffer: Vec::new(),
            seen_instances: HashSet::new(),
            collections: 0,
            degraded: true,
            degraded_reason: Some(reason),
        }
    }

    pub fn is_degraded(&self) -> bool {
        self.degraded
    }

    pub fn sample(&mut self) -> AdapterEngineMap {
        if self.degraded {
            return AdapterEngineMap {
                quality: SignalQuality::Unavailable,
                degraded_reason: self.degraded_reason.clone(),
                ..Default::default()
            };
        }

        let collect_res = unsafe { PdhCollectQueryData(self.query) };
        if collect_res != ERROR_SUCCESS {
            return AdapterEngineMap {
                quality: SignalQuality::Unavailable,
                degraded_reason: Some(format!("PdhCollectQueryData failed (0x{collect_res:X}).")),
                ..Default::default()
            };
        }

        self.collections += 1;
        if self.collections < 2 {
            return AdapterEngineMap {
                quality: SignalQuality::Warming,
                ..Default::default()
            };
        }

        let mut buf_size = self.buffer.len() as u32;
        let mut item_count = 0u32;

        for attempt in 0..=MAX_PDH_RETRIES {
            let ptr = if self.buffer.is_empty() {
                None
            } else {
                Some(self.buffer.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W)
            };
            let status = unsafe {
                PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut buf_size,
                    &mut item_count,
                    ptr,
                )
            };
            if status == ERROR_SUCCESS {
                break;
            }
            if status == PDH_MORE_DATA && attempt < MAX_PDH_RETRIES {
                let needed = (buf_size as usize).max(16 * 1024);
                self.buffer.resize(needed + 4096, 0);
                buf_size = self.buffer.len() as u32;
                continue;
            }
            return AdapterEngineMap {
                quality: SignalQuality::Stale,
                degraded_reason: Some(format!(
                    "PdhGetFormattedCounterArrayW failed (0x{status:X})."
                )),
                ..Default::default()
            };
        }

        let items = unsafe {
            std::slice::from_raw_parts(
                self.buffer.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W,
                item_count as usize,
            )
        };

        let mut current_instances = HashSet::with_capacity(items.len());
        let mut samples = Vec::with_capacity(items.len());
        for item in items {
            // Check per-item CStatus (PDH_CSTATUS_VALID_DATA = 0, PDH_CSTATUS_NEW_DATA = 1).
            if item.FmtValue.CStatus > 1 {
                continue;
            }
            let name = unsafe { item.szName.to_string().unwrap_or_default() };
            if name.is_empty() {
                continue;
            }
            let is_new = !self.seen_instances.contains(&name);
            current_instances.insert(name.clone());
            // Discard first delta for newly appeared instances.
            if is_new {
                continue;
            }
            let val = unsafe { item.FmtValue.Anonymous.doubleValue };
            if let Some(parsed) = parse_gpu_engine_instance(&name) {
                samples.push((parsed, val));
            }
        }
        self.seen_instances = current_instances;

        let mut map = aggregate_engine_samples(&samples);

        if let Some(mem_c) = self.mem_counter {
            let mut m_size = self.mem_buffer.len() as u32;
            let mut m_count = 0u32;
            let mut m_ok = false;
            for attempt in 0..=MAX_PDH_RETRIES {
                let ptr = if self.mem_buffer.is_empty() {
                    None
                } else {
                    Some(self.mem_buffer.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W)
                };
                let status = unsafe {
                    PdhGetFormattedCounterArrayW(
                        mem_c,
                        PDH_FMT_DOUBLE,
                        &mut m_size,
                        &mut m_count,
                        ptr,
                    )
                };
                if status == ERROR_SUCCESS {
                    m_ok = true;
                    break;
                }
                if status == PDH_MORE_DATA && attempt < MAX_PDH_RETRIES {
                    let needed = (m_size as usize).max(16 * 1024);
                    self.mem_buffer.resize(needed + 4096, 0);
                    m_size = self.mem_buffer.len() as u32;
                    continue;
                }
                break;
            }
            if m_ok && m_count > 0 {
                let mem_items = unsafe {
                    std::slice::from_raw_parts(
                        self.mem_buffer.as_ptr() as *const PDH_FMT_COUNTERVALUE_ITEM_W,
                        m_count as usize,
                    )
                };
                let mut vram_samples = Vec::with_capacity(mem_items.len());
                for item in mem_items {
                    if item.FmtValue.CStatus > 1 {
                        continue;
                    }
                    let name = unsafe { item.szName.to_string().unwrap_or_default() };
                    if let Some(pid) = parse_gpu_proc_mem_instance(&name) {
                        let val = unsafe { item.FmtValue.Anonymous.doubleValue };
                        vram_samples.push((pid, val));
                    }
                }
                map.by_pid_vram_mb = aggregate_vram_samples(&vram_samples);
            }
        }

        map
    }
}

impl Drop for PdhGpuSensor {
    fn drop(&mut self) {
        if !self.degraded && !self.query.is_invalid() {
            unsafe {
                let _ = PdhCloseQuery(self.query);
            }
        }
    }
}
