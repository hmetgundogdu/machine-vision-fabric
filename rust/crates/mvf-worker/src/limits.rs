//! Limits on this process and everything it starts: a Job Object on Windows, a cgroup on Linux.
//! A limit that cannot be applied is an error, never a silent no-op.

/// What a line may use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Limits {
    /// Committed memory of all its processes together.
    pub memory_mib: Option<u64>,
    /// Processors' worth of CPU time (2 = two cores).
    pub cpus: Option<u32>,
    /// `Some(false)`: below normal priority; `Some(true)`: above normal.
    pub high_priority: Option<bool>,
}

impl Limits {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Applies `limits` to this process, before it starts children.
#[cfg(windows)]
pub fn apply(limits: &Limits) -> std::io::Result<()> {
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
        JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_JOB_MEMORY,
        JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectCpuRateControlInformation, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess,
        SetPriorityClass,
    };
    let check = |ok: i32| {
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    if let Some(high) = limits.high_priority {
        let class = if high {
            ABOVE_NORMAL_PRIORITY_CLASS
        } else {
            BELOW_NORMAL_PRIORITY_CLASS
        };
        // SAFETY: the pseudo handle of this process.
        check(unsafe { SetPriorityClass(GetCurrentProcess(), class) })?;
    }
    if limits.memory_mib.is_none() && limits.cpus.is_none() {
        return Ok(());
    }
    // SAFETY: an unnamed job with default security; the handle stays open for the life of the
    // process, so the limits do too.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    if let Some(mib) = limits.memory_mib {
        // SAFETY: plain data, valid when zeroed.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_JOB_MEMORY;
        info.JobMemoryLimit = (mib as usize).saturating_mul(1024 * 1024);
        // SAFETY: the structure the information class names, with its size.
        check(unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        })?;
    }
    if let Some(cpus) = limits.cpus {
        let all = std::thread::available_parallelism().map_or(1, |n| n.get()) as u32;
        // SAFETY: plain data, valid when zeroed.
        let mut info: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION = unsafe { std::mem::zeroed() };
        info.ControlFlags =
            JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
        // In hundredths of a percent of the whole machine.
        info.Anonymous.CpuRate = (10_000 * cpus.min(all) / all).max(1);
        // SAFETY: as above.
        check(unsafe {
            SetInformationJobObject(
                job,
                JobObjectCpuRateControlInformation,
                (&raw const info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        })?;
    }
    // SAFETY: our job and our own process; children join the job.
    check(unsafe { AssignProcessToJobObject(job, GetCurrentProcess()) })
}

/// Applies `limits` to this process, before it starts children. Memory and CPU limits need a
/// cgroup v2 directory this user may create in: `MVF_CGROUP` (the agent sets it), else
/// `/sys/fs/cgroup/mvf`.
#[cfg(unix)]
pub fn apply(limits: &Limits) -> std::io::Result<()> {
    if let Some(high) = limits.high_priority {
        // SAFETY: this process.
        let r = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, if high { -5 } else { 10 }) };
        if r != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    if limits.memory_mib.is_none() && limits.cpus.is_none() {
        return Ok(());
    }
    let parent = std::env::var_os("MVF_CGROUP")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "/sys/fs/cgroup/mvf".into());
    let named = |e: std::io::Error| {
        std::io::Error::other(format!("cgroup under {}: {e}", parent.display()))
    };
    std::fs::create_dir_all(&parent).map_err(named)?;
    std::fs::write(parent.join("cgroup.subtree_control"), "+memory +cpu").map_err(named)?;
    let own = parent.join(format!("line-{}", std::process::id()));
    std::fs::create_dir_all(&own).map_err(named)?;
    if let Some(mib) = limits.memory_mib {
        std::fs::write(own.join("memory.max"), (mib * 1024 * 1024).to_string()).map_err(named)?;
    }
    if let Some(cpus) = limits.cpus {
        std::fs::write(own.join("cpu.max"), format!("{} 100000", cpus * 100_000)).map_err(named)?;
    }
    std::fs::write(own.join("cgroup.procs"), std::process::id().to_string()).map_err(named)
}

/// What one node may use, together with what it starts (`spec.resources` with
/// `enforcement: required`). Windows only; see [`NODE_LIMITS`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NodeLimits {
    /// Committed memory in MiB.
    pub memory_mib: Option<u64>,
    /// Processor time in thousandths of a processor.
    pub cpu_millis: Option<u64>,
    /// Processes at a time, the node's own included.
    pub processes: Option<u64>,
}

/// Whether this system can hold a single node to limits.
pub const NODE_LIMITS: bool = cfg!(windows);

impl NodeLimits {
    /// The limits a contract requires, if it requires any.
    pub fn required(resources: &mvf_contract::Resources) -> Option<Self> {
        let limits = Self {
            memory_mib: resources.memory_mib,
            cpu_millis: resources.cpu_millis,
            processes: resources.pids,
        };
        (resources.enforcement == mvf_contract::Enforcement::Required && limits != Self::default())
            .then_some(limits)
    }

    /// For the node's log.
    pub fn describe(&self) -> String {
        [
            self.memory_mib.map(|v| format!("memory {v} MiB")),
            self.cpu_millis.map(|v| format!("CPU {v} millicores")),
            self.processes.map(|v| format!("{v} process(es)")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ")
    }
}

/// Puts `process`, which must not have run yet, in a job of its own with `limits`.
#[cfg(windows)]
pub(crate) fn confine(
    process: std::os::windows::io::RawHandle,
    limits: &NodeLimits,
) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
        JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
        JOB_OBJECT_LIMIT_JOB_MEMORY, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectCpuRateControlInformation,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    let check = |ok: i32| {
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    // SAFETY: an unnamed job with default security.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let applied = (|| {
        // SAFETY: plain data, valid when zeroed.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        if let Some(mib) = limits.memory_mib {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            info.JobMemoryLimit = (mib as usize).saturating_mul(1024 * 1024);
        }
        if let Some(processes) = limits.processes {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            info.BasicLimitInformation.ActiveProcessLimit =
                u32::try_from(processes).unwrap_or(u32::MAX);
        }
        // SAFETY: the structure the information class names, with its size.
        check(unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        })?;
        if let Some(millis) = limits.cpu_millis {
            let all = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
            // SAFETY: plain data, valid when zeroed.
            let mut info: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION = unsafe { std::mem::zeroed() };
            info.ControlFlags =
                JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
            // In hundredths of a percent of the whole machine.
            info.Anonymous.CpuRate = (millis.saturating_mul(10) / all).clamp(1, 10_000) as u32;
            // SAFETY: as above.
            check(unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectCpuRateControlInformation,
                    (&raw const info).cast(),
                    std::mem::size_of_val(&info) as u32,
                )
            })?;
        }
        // SAFETY: our job and a live process handle.
        check(unsafe { AssignProcessToJobObject(job, process.cast()) })
    })();
    // The job, and so its limits, lasts as long as a process is in it.
    // SAFETY: the handle created above, closed once.
    unsafe { CloseHandle(job) };
    applied
}
