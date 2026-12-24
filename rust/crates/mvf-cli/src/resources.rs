//! What a running line costs: CPU, memory and GPU of each node's processes, the PC's own load, and
//! how full the line's shared-memory arena is. Measured only when asked, over half a second.
//! Windows only so far; elsewhere the answer says so.

use serde_json::Value;

/// `engine` is the line's process, `snapshot` what its management endpoint says.
pub fn measure(engine: u32, snapshot: &Value) -> Result<Value, String> {
    let nodes: std::collections::BTreeMap<u32, String> = snapshot["pids"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(node, pid)| Some((u32::try_from(pid.as_u64()?).ok()?, node.clone())))
        .collect();
    let mut report = platform::measure(engine, &nodes)?;
    report["arena"] = snapshot["arena"].clone();
    Ok(report)
}

/// The node a process belongs to: the nearest of itself and its parents that runs a node.
/// What belongs to none is the engine's.
#[cfg(any(windows, test))]
fn owner<'a>(
    mut pid: u32,
    parents: &std::collections::BTreeMap<u32, u32>,
    nodes: &'a std::collections::BTreeMap<u32, String>,
) -> &'a str {
    for _ in 0..32 {
        if let Some(node) = nodes.get(&pid) {
            return node;
        }
        match parents.get(&pid) {
            Some(parent) => pid = *parent,
            None => break,
        }
    }
    "engine"
}

#[cfg(not(windows))]
mod platform {
    use std::collections::BTreeMap;

    use serde_json::Value;

    pub fn measure(_engine: u32, _nodes: &BTreeMap<u32, String>) -> Result<Value, String> {
        Err("resource use is measured on Windows only so far".into())
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod platform {
    use std::collections::{BTreeMap, BTreeSet};
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Performance::{
        PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PdhAddEnglishCounterW, PdhCloseQuery,
        PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, GetSystemTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const WINDOW: Duration = Duration::from_millis(500);

    fn ticks(t: FILETIME) -> u64 {
        u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)
    }

    fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain([0]).collect()
    }

    /// Every process with its parent.
    fn parents() -> BTreeMap<u32, u32> {
        let mut all = BTreeMap::new();
        // SAFETY: the snapshot handle is checked and closed; the entry carries its own size.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return all;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry);
            while more != 0 {
                all.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                more = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        all
    }

    /// CPU time used so far, working set and private bytes.
    fn process(pid: u32) -> Option<(u64, u64, u64)> {
        // SAFETY: the handle is checked and closed; every buffer is as large as it says.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let zero = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
            let timed =
                GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0;
            let mut memory: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
            let measured = K32GetProcessMemoryInfo(
                handle,
                (&raw mut memory).cast::<PROCESS_MEMORY_COUNTERS>(),
                size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ) != 0;
            CloseHandle(handle);
            (timed && measured).then(|| {
                (
                    ticks(kernel) + ticks(user),
                    memory.WorkingSetSize as u64,
                    memory.PrivateUsage as u64,
                )
            })
        }
    }

    /// Busy and total processor time of the PC.
    fn system() -> Option<(u64, u64)> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut idle, mut kernel, mut user) = (zero, zero, zero);
        // SAFETY: three valid out pointers. Kernel time includes idle time.
        if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
            return None;
        }
        let total = ticks(kernel) + ticks(user);
        Some((total - ticks(idle), total))
    }

    /// One performance counter with many instances, such as the GPU engines of every process.
    struct Counter {
        query: *mut core::ffi::c_void,
        counter: *mut core::ffi::c_void,
    }

    impl Counter {
        fn open(path: &str) -> Option<Self> {
            let path = wide(std::ffi::OsStr::new(path));
            let (mut query, mut counter) = (std::ptr::null_mut(), std::ptr::null_mut());
            // SAFETY: valid out pointers and a terminated path; the query is closed on drop.
            unsafe {
                if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 {
                    return None;
                }
                let opened = Self { query, counter };
                if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut counter) != 0 {
                    return None;
                }
                PdhCollectQueryData(query);
                Some(Self { counter, ..opened })
            }
        }

        /// Instance name and value, since the query was opened.
        fn read(&self) -> Vec<(String, f64)> {
            // SAFETY: the first call asks for the size; the buffer is aligned for the items and
            // as large as that; every name is a terminated string inside it.
            unsafe {
                if PdhCollectQueryData(self.query) != 0 {
                    return Vec::new();
                }
                let (mut bytes, mut count) = (0u32, 0u32);
                PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut bytes,
                    &mut count,
                    std::ptr::null_mut(),
                );
                if bytes == 0 {
                    return Vec::new();
                }
                let mut buffer = vec![0u64; (bytes as usize).div_ceil(8)];
                let items = buffer.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
                if PdhGetFormattedCounterArrayW(
                    self.counter,
                    PDH_FMT_DOUBLE,
                    &mut bytes,
                    &mut count,
                    items,
                ) != 0
                {
                    return Vec::new();
                }
                std::slice::from_raw_parts(items, count as usize)
                    .iter()
                    .map(|item| {
                        let mut length = 0;
                        while *item.szName.add(length) != 0 {
                            length += 1;
                        }
                        let name = std::slice::from_raw_parts(item.szName, length);
                        (
                            String::from_utf16_lossy(name),
                            item.FmtValue.Anonymous.doubleValue,
                        )
                    })
                    .collect()
            }
        }
    }

    impl Drop for Counter {
        fn drop(&mut self) {
            // SAFETY: the query was opened in `open`.
            unsafe { PdhCloseQuery(self.query) };
        }
    }

    /// `pid_1234_luid_…_engtype_3D` -> 1234 and what follows.
    fn instance(name: &str) -> Option<(u32, &str)> {
        let rest = name.strip_prefix("pid_")?;
        let (pid, rest) = rest.split_once('_')?;
        Some((pid.parse().ok()?, rest))
    }

    /// Per process, the busiest kind of GPU engine, as Task Manager shows it.
    fn gpu_load(values: &[(String, f64)]) -> BTreeMap<u32, f64> {
        let mut engines: BTreeMap<(u32, &str), f64> = BTreeMap::new();
        for (name, value) in values {
            if let Some((pid, rest)) = instance(name) {
                let kind = rest.rsplit_once("engtype_").map_or("", |(_, k)| k);
                *engines.entry((pid, kind)).or_default() += value;
            }
        }
        let mut busiest: BTreeMap<u32, f64> = BTreeMap::new();
        for ((pid, _), value) in engines {
            let entry = busiest.entry(pid).or_default();
            *entry = entry.max(value);
        }
        busiest
    }

    fn gpu_memory(values: &[(String, f64)]) -> BTreeMap<u32, f64> {
        let mut all = BTreeMap::new();
        for (name, value) in values {
            if let Some((pid, _)) = instance(name) {
                *all.entry(pid).or_insert(0.0) += value;
            }
        }
        all
    }

    fn disk() -> Option<(u64, u64)> {
        let path = wide(super::super::line::root().as_os_str());
        let (mut free, mut total) = (0, 0);
        // SAFETY: a terminated path and valid out pointers.
        let ok = unsafe {
            GetDiskFreeSpaceExW(path.as_ptr(), &mut free, &mut total, std::ptr::null_mut())
        };
        (ok != 0).then_some((free, total))
    }

    fn memory() -> Option<(u64, u64)> {
        // SAFETY: the structure carries its own size.
        unsafe {
            let mut status: MEMORYSTATUSEX = std::mem::zeroed();
            status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
            (GlobalMemoryStatusEx(&mut status) != 0).then(|| {
                (
                    status.ullTotalPhys - status.ullAvailPhys,
                    status.ullTotalPhys,
                )
            })
        }
    }

    #[derive(Default)]
    struct Use {
        processes: u32,
        cpu: u64,
        working_set: u64,
        private: u64,
        gpu: f64,
        gpu_memory: f64,
    }

    pub fn measure(engine: u32, nodes: &BTreeMap<u32, String>) -> Result<Value, String> {
        let parents = parents();
        // The engine and everything it started.
        let mut tree = BTreeSet::from([engine]);
        loop {
            let before = tree.len();
            for (pid, parent) in &parents {
                if tree.contains(parent) && *pid != 0 {
                    tree.insert(*pid);
                }
            }
            if tree.len() == before {
                break;
            }
        }
        let engines = Counter::open("\\GPU Engine(*)\\Utilization Percentage");
        let dedicated = Counter::open("\\GPU Process Memory(*)\\Dedicated Usage");
        let shared = Counter::open("\\GPU Process Memory(*)\\Shared Usage");
        let first: BTreeMap<u32, u64> = tree
            .iter()
            .filter_map(|pid| Some((*pid, process(*pid)?.0)))
            .collect();
        if !first.contains_key(&engine) {
            return Err("the line's process cannot be read".into());
        }
        let before = system();
        let started = Instant::now();
        std::thread::sleep(WINDOW);
        let elapsed = started.elapsed();

        let load = engines.as_ref().map(|c| gpu_load(&c.read()));
        let own = dedicated.map(|c| gpu_memory(&c.read()));
        let borrowed = shared.map(|c| gpu_memory(&c.read()));
        let mut uses: BTreeMap<&str, Use> = BTreeMap::new();
        for (pid, cpu) in &first {
            let Some((later, working_set, private)) = process(*pid) else {
                continue;
            };
            let entry = uses.entry(super::owner(*pid, &parents, nodes)).or_default();
            entry.processes += 1;
            entry.cpu += later.saturating_sub(*cpu);
            entry.working_set += working_set;
            entry.private += private;
            entry.gpu += load.as_ref().and_then(|l| l.get(pid)).unwrap_or(&0.0);
            for memory in [&own, &borrowed].into_iter().flatten() {
                entry.gpu_memory += memory.get(pid).unwrap_or(&0.0);
            }
        }
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        // Processor time is in 100 ns ticks; a percentage is of the whole PC.
        let all = elapsed.as_nanos() as f64 / 100.0 * cores as f64;
        let round = |v: f64| (v * 10.0).round() / 10.0;
        let gpu = load.is_some();
        let processes: Vec<Value> = uses
            .into_iter()
            .map(|(node, u)| {
                json!({"node": node, "processes": u.processes,
                       "cpuPercent": round(u.cpu as f64 * 100.0 / all),
                       "workingSet": u.working_set, "private": u.private,
                       "gpuPercent": gpu.then(|| round(u.gpu)),
                       "gpuMemory": gpu.then_some(u.gpu_memory as u64)})
            })
            .collect();
        let busy = match (before, system()) {
            (Some((b0, t0)), Some((b1, t1))) if t1 > t0 => {
                Some(round((b1 - b0) as f64 * 100.0 / (t1 - t0) as f64))
            }
            _ => None,
        };
        let (memory, disk) = (memory(), disk());
        Ok(json!({
            "windowMs": elapsed.as_millis() as u64,
            "host": {
                "cores": cores,
                "cpuPercent": busy,
                "memoryUsed": memory.map(|m| m.0),
                "memoryTotal": memory.map(|m| m.1),
                "diskFree": disk.map(|d| d.0),
                "diskTotal": disk.map(|d| d.1),
            },
            "nodes": processes,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    #[test]
    fn a_child_of_a_node_belongs_to_it_and_the_rest_to_the_engine() {
        let parents = BTreeMap::from([(2, 1), (3, 2), (4, 1)]);
        let nodes = BTreeMap::from([(2, "camera".to_string())]);
        assert_eq!(super::owner(3, &parents, &nodes), "camera");
        assert_eq!(super::owner(4, &parents, &nodes), "engine");
    }
}
