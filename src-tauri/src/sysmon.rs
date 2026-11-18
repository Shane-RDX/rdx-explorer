//! Live CPU, memory and GPU load for the system monitor under the preview panel.
//! A background thread samples once a second; the UI reads the latest sample.
//! GPU load comes from the same "GPU Engine" counters Task Manager uses.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[derive(serde::Serialize, Clone, Default)]
pub struct Gpu {
    name: String,
    load: f32,
}

#[derive(serde::Serialize, Clone, Default)]
pub struct Stats {
    cpu: f32,
    threads: usize,
    mem_used: u64,
    mem_total: u64,
    gpus: Vec<Gpu>,
}

static LATEST: OnceLock<Mutex<Stats>> = OnceLock::new();

/// Latest sample; the first call starts the sampler.
#[tauri::command]
pub fn sys_stats() -> Stats {
    let m = LATEST.get_or_init(|| {
        std::thread::spawn(sampler);
        Mutex::new(Stats::default())
    });
    m.lock().unwrap().clone()
}

fn sampler() {
    let adapters = adapters();
    let mut gpu = GpuQuery::new();
    let mut last = cpu_times();
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    loop {
        std::thread::sleep(Duration::from_millis(1000));
        let now = cpu_times();
        let cpu = match (last, now) {
            (Some((i0, t0)), Some((i1, t1))) if t1 > t0 => (100.0 * (1.0 - (i1 - i0) as f64 / (t1 - t0) as f64)).clamp(0.0, 100.0) as f32,
            _ => 0.0,
        };
        last = now;
        let (mem_used, mem_total) = memory();
        let loads = gpu.as_mut().map(|q| q.sample()).unwrap_or_default();
        let gpus = adapters
            .iter()
            .map(|(luid, name)| Gpu { name: name.clone(), load: loads.get(luid).copied().unwrap_or(0.0) })
            .collect();
        if let Some(m) = LATEST.get() {
            *m.lock().unwrap() = Stats { cpu, threads, mem_used, mem_total, gpus };
        }
    }
}

/// (idle, kernel + user) in 100 ns units.
fn cpu_times() -> Option<(u64, u64)> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
    let (mut i, mut k, mut u) = unsafe { std::mem::zeroed::<(FILETIME, FILETIME, FILETIME)>() };
    if unsafe { GetSystemTimes(&mut i, &mut k, &mut u) } == 0 {
        return None;
    }
    // Kernel time includes idle time.
    Some((ft(i), ft(k) + ft(u)))
}

fn memory() -> (u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return (0, 0);
    }
    (m.ullTotalPhys - m.ullAvailPhys, m.ullTotalPhys)
}

/// Graphics adapters as ("luid_0xHHHHHHHH_0xLLLLLLLL", name), hardware only.
fn adapters() -> Vec<(String, String)> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};
    let mut out: Vec<(String, String)> = Vec::new();
    let Ok(f) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else { return out };
    let mut i = 0;
    while let Ok(a) = unsafe { f.EnumAdapters1(i) } {
        i += 1;
        let Ok(d) = (unsafe { a.GetDesc1() }) else { continue };
        if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let end = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
        let name = String::from_utf16_lossy(&d.Description[..end]).trim().to_string();
        let luid = format!("luid_0x{:08x}_0x{:08x}", d.AdapterLuid.HighPart as u32, d.AdapterLuid.LowPart);
        if !out.iter().any(|(l, _)| *l == luid) {
            out.push((luid, name));
        }
    }
    out
}

/// "\GPU Engine(*)\Utilization Percentage", summed per adapter and engine type; the busiest engine
/// type is the adapter's load (what Task Manager shows).
struct GpuQuery {
    query: isize,
    counter: isize,
}

impl GpuQuery {
    fn new() -> Option<Self> {
        use windows_sys::Win32::System::Performance::{PdhAddEnglishCounterW, PdhCollectQueryData, PdhOpenQueryW};
        unsafe {
            let mut query = 0isize;
            if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 {
                return None;
            }
            let path: Vec<u16> = "\\GPU Engine(*)\\Utilization Percentage\0".encode_utf16().collect();
            let mut counter = 0isize;
            if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) != 0 {
                return None;
            }
            PdhCollectQueryData(query);
            Some(Self { query, counter })
        }
    }

    fn sample(&mut self) -> HashMap<String, f32> {
        use windows_sys::Win32::System::Performance::{
            PdhCollectQueryData, PdhGetFormattedCounterArrayW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
        };
        let mut per: HashMap<(String, String), f64> = HashMap::new();
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return HashMap::new();
            }
            let (mut size, mut count) = (0u32, 0u32);
            PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, std::ptr::null_mut());
            if size == 0 {
                return HashMap::new();
            }
            let mut buf = vec![0u8; size as usize];
            let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, items) != 0 {
                return HashMap::new();
            }
            for i in 0..count as usize {
                let it = &*items.add(i);
                let mut n = 0;
                while *it.szName.add(n) != 0 {
                    n += 1;
                }
                let name = String::from_utf16_lossy(std::slice::from_raw_parts(it.szName, n));
                // pid_1234_luid_0x00000000_0x0000D1B5_phys_0_eng_0_engtype_3D
                let (Some(l), Some(e)) = (name.find("luid_"), name.find("engtype_")) else { continue };
                let luid = name[l..].split("_phys").next().unwrap_or("").to_lowercase();
                let eng = name[e + 8..].to_string();
                *per.entry((luid, eng)).or_default() += it.FmtValue.Anonymous.doubleValue;
            }
        }
        let mut out: HashMap<String, f32> = HashMap::new();
        for ((luid, _), v) in per {
            let e = out.entry(luid).or_default();
            *e = e.max(v.min(100.0) as f32);
        }
        out
    }
}
