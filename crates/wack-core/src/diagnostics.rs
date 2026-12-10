//! Developer diagnostics: native macOS process & memory sampling, app disk-call tracking,
//! `v3/` storage breakdown, persisted Developer settings, and privacy-redacted bug reports.
//!
//! Nothing here depends on GPUI (docs/architecture.md), and nothing contacts the network or reads
//! credentials (docs/security.md):
//! - OS metrics come strictly from macOS `libproc` (`proc_pid_rusage` v4, `proc_listchildpids`,
//!   `proc_pidinfo`) and `sysctlbyname` on our own process tree.
//! - Disk-call tracking uses relaxed atomics + a bounded ring of non-sensitive labels (never
//!   prompts, API keys, URLs, or file contents; `secrets.json` records count, byte length and
//!   duration only).
//! - Storage scanning walks `v3/` and its sibling `usage/v1/` without following symlinks and
//!   never reads file contents.
//! - Diagnostic reports shorten `$HOME` to `~` and carry only metrics, versions, counts, and
//!   sanitised folder sizes.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::{CStr, CString, c_void},
    fs,
    mem::{MaybeUninit, size_of},
    path::Path,
    ptr,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

/// Persisted Developer mode & overlay preferences, stored under `developer` in `v3/state.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeveloperConfig {
    /// Unlocked via 5 clicks on the Settings sidebar duck + version footer; re-hidden via
    /// Settings › Developer › Hide.
    pub unlocked: bool,
    /// Whether the always-on-top floating HUD overlay is showing.
    pub overlay_visible: bool,
    /// Whether the floating overlay is expanded into its tabbed inspector.
    pub overlay_expanded: bool,
    /// Which window corner the floating overlay anchors to.
    pub overlay_corner: OverlayCorner,
    /// Which inspector tab is active when the overlay is expanded.
    pub overlay_tab: OverlayTab,
    /// Live sampling cadence in milliseconds (`500`, `1000`, or `2000`).
    pub sample_ms: u32,
}

impl Default for DeveloperConfig {
    fn default() -> Self {
        Self {
            unlocked: false,
            overlay_visible: false,
            overlay_expanded: false,
            overlay_corner: OverlayCorner::TopRight,
            overlay_tab: OverlayTab::Overview,
            sample_ms: 1000,
        }
    }
}

impl DeveloperConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn clamped_sample_ms(&self) -> u32 {
        match self.sample_ms {
            0..=750 => 500,
            751..=1500 => 1000,
            _ => 2000,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverlayCorner {
    #[default]
    TopRight,
    BottomRight,
    BottomLeft,
    TopLeft,
}

impl OverlayCorner {
    pub const ALL: [OverlayCorner; 4] = [
        OverlayCorner::TopRight,
        OverlayCorner::BottomRight,
        OverlayCorner::BottomLeft,
        OverlayCorner::TopLeft,
    ];

    pub fn next(self) -> Self {
        match self {
            Self::TopRight => Self::BottomRight,
            Self::BottomRight => Self::BottomLeft,
            Self::BottomLeft => Self::TopLeft,
            Self::TopLeft => Self::TopRight,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::TopRight => "Top right",
            Self::BottomRight => "Bottom right",
            Self::BottomLeft => "Bottom left",
            Self::TopLeft => "Top left",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverlayTab {
    #[default]
    Overview,
    Memory,
    Disk,
    App,
}

impl OverlayTab {
    pub const ALL: [OverlayTab; 4] = [
        OverlayTab::Overview,
        OverlayTab::Memory,
        OverlayTab::Disk,
        OverlayTab::App,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Memory => "Memory",
            Self::Disk => "Disk",
            Self::App => "App",
        }
    }
}

// ---------------------------------------------------------------------------
// Native macOS system & process tree metrics (`libproc` + `sysctlbyname`)
// ---------------------------------------------------------------------------

const RUSAGE_INFO_V4: libc::c_int = 4;
const PROC_PIDLISTFDS: libc::c_int = 1;
const PROC_PIDTASKINFO: libc::c_int = 4;
const PROC_PIDPATHINFO_MAXSIZE: usize = 4 * 1024;
const MAX_TREE_DEPTH: usize = 8;
const MAX_TREE_PIDS: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
struct RusageInfoV4 {
    ri_uuid: [u8; 16],
    ri_user_time: u64,
    ri_system_time: u64,
    ri_pkg_idle_wkups: u64,
    ri_interrupt_wkups: u64,
    ri_pageins: u64,
    ri_wired_size: u64,
    ri_resident_size: u64,
    ri_phys_footprint: u64,
    ri_proc_start_abstime: u64,
    ri_proc_exit_abstime: u64,
    ri_child_user_time: u64,
    ri_child_system_time: u64,
    ri_child_pkg_idle_wkups: u64,
    ri_child_interrupt_wkups: u64,
    ri_child_pageins: u64,
    ri_child_elapsed_abstime: u64,
    ri_diskio_bytesread: u64,
    ri_diskio_byteswritten: u64,
    ri_cpu_time_qos_default: u64,
    ri_cpu_time_qos_maintenance: u64,
    ri_cpu_time_qos_background: u64,
    ri_cpu_time_qos_utility: u64,
    ri_cpu_time_qos_legacy: u64,
    ri_cpu_time_qos_user_initiated: u64,
    ri_cpu_time_qos_user_interactive: u64,
    ri_billed_system_time: u64,
    ri_serviced_system_time: u64,
    ri_logical_writes: u64,
    ri_lifetime_max_phys_footprint: u64,
    ri_instructions: u64,
    ri_cycles: u64,
    ri_billed_energy: u64,
    ri_serviced_energy: u64,
    ri_interval_max_phys_footprint: u64,
    ri_runnable_time: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ProcTaskInfo {
    pti_virtual_size: u64,
    pti_resident_size: u64,
    pti_total_user: u64,
    pti_total_system: u64,
    pti_threads_user: u64,
    pti_threads_system: u64,
    pti_policy: i32,
    pti_faults: i32,
    pti_pageins: i32,
    pti_cow_faults: i32,
    pti_messages_sent: i32,
    pti_messages_received: i32,
    pti_syscalls_mach: i32,
    pti_syscalls_unix: i32,
    pti_csw: i32,
    pti_threadnum: i32,
    pti_numrunning: i32,
    pti_priority: i32,
}

#[repr(C)]
struct ProcFdInfo {
    proc_fd: i32,
    proc_fdtype: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn proc_pid_rusage(pid: libc::c_int, flavor: libc::c_int, buffer: *mut c_void) -> libc::c_int;
    fn proc_listchildpids(ppid: libc::pid_t, buffer: *mut c_void, buffersize: libc::c_int) -> libc::c_int;
    fn proc_pidinfo(
        pid: libc::c_int,
        flavor: libc::c_int,
        arg: u64,
        buffer: *mut c_void,
        buffersize: libc::c_int,
    ) -> libc::c_int;
    fn proc_name(pid: libc::c_int, buffer: *mut c_void, buffersize: u32) -> libc::c_int;
    fn proc_pidpath(pid: libc::c_int, buffer: *mut c_void, buffersize: u32) -> libc::c_int;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::c_int;
}

fn timebase() -> (u64, u64) {
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    *TIMEBASE.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
        // SAFETY: `info` is a valid mutable pointer to a `MachTimebaseInfo`.
        unsafe {
            let _ = mach_timebase_info(&mut info);
        }
        (u64::from(info.numer.max(1)), u64::from(info.denom.max(1)))
    })
}

fn abstime_to_nanos(ticks: u64) -> u64 {
    let (numer, denom) = timebase();
    ((u128::from(ticks) * u128::from(numer)) / u128::from(denom)) as u64
}

fn sysctl_string(name: &str) -> Option<String> {
    let cname = CString::new(name).ok()?;
    let mut size: usize = 0;
    // SAFETY: queries buffer length for `cname` with null output pointer.
    if unsafe { libc::sysctlbyname(cname.as_ptr(), ptr::null_mut(), &mut size, ptr::null_mut(), 0) } != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: `buf` has `size` writable bytes matching the length query above.
    if unsafe { libc::sysctlbyname(cname.as_ptr(), buf.as_mut_ptr().cast(), &mut size, ptr::null_mut(), 0) } != 0 {
        return None;
    }
    if let Some(nul) = buf.iter().position(|byte| *byte == 0) {
        buf.truncate(nul);
    }
    String::from_utf8(buf).ok().map(|text| text.trim().to_string()).filter(|text| !text.is_empty())
}

fn sysctl_u64(name: &str) -> Option<u64> {
    let cname = CString::new(name).ok()?;
    let mut value: u64 = 0;
    let mut size = size_of::<u64>();
    // SAFETY: `value` has exact size `size_of::<u64>()`.
    if unsafe { libc::sysctlbyname(cname.as_ptr(), (&mut value as *mut u64).cast(), &mut size, ptr::null_mut(), 0) } == 0 {
        Some(value)
    } else {
        None
    }
}

fn sysctl_i32(name: &str) -> Option<i32> {
    let cname = CString::new(name).ok()?;
    let mut value: i32 = 0;
    let mut size = size_of::<i32>();
    // SAFETY: `value` has exact size `size_of::<i32>()`.
    if unsafe { libc::sysctlbyname(cname.as_ptr(), (&mut value as *mut i32).cast(), &mut size, ptr::null_mut(), 0) } == 0 {
        Some(value)
    } else {
        None
    }
}

/// Static host facts, read once from macOS `sysctl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemInfo {
    pub os_version: String,
    pub os_build: String,
    pub chip: String,
    pub cpu_cores: u32,
    pub total_ram_bytes: u64,
    pub arch: String,
}

impl SystemInfo {
    pub fn current() -> &'static Self {
        static INFO: OnceLock<SystemInfo> = OnceLock::new();
        INFO.get_or_init(|| Self {
            os_version: sysctl_string("kern.osproductversion").unwrap_or_else(|| "macOS".into()),
            os_build: sysctl_string("kern.osversion").unwrap_or_default(),
            chip: sysctl_string("machdep.cpu.brand_string").unwrap_or_else(|| "Apple Silicon".into()),
            cpu_cores: sysctl_i32("hw.ncpu").map(|n| n.max(1) as u32).unwrap_or(1),
            total_ram_bytes: sysctl_u64("hw.memsize").unwrap_or(0),
            arch: std::env::consts::ARCH.to_string(),
        })
    }
}

/// macOS system-wide VM memory pressure (`kern.memorystatus_vm_pressure_level`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryPressure {
    #[default]
    Normal,
    Warning,
    Critical,
}

impl MemoryPressure {
    pub fn current() -> Self {
        match sysctl_i32("kern.memorystatus_vm_pressure_level").unwrap_or(1) {
            2 => Self::Warning,
            4.. => Self::Critical,
            _ => Self::Normal,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Warning => "Warning",
            Self::Critical => "Critical",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProcessRole {
    #[default]
    Main,
    CefRenderer,
    CefGpu,
    CefHelper,
    Shell,
    Git,
    Child,
}

impl ProcessRole {
    pub fn is_browser(self) -> bool {
        matches!(self, Self::CefRenderer | Self::CefGpu | Self::CefHelper)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Main => "Main",
            Self::CefRenderer => "CEF Renderer",
            Self::CefGpu => "CEF GPU",
            Self::CefHelper => "CEF Helper",
            Self::Shell => "Shell / PTY",
            Self::Git => "Git",
            Self::Child => "Child",
        }
    }
}

/// Resource metrics for one process in WackCode's tree.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessMetrics {
    pub pid: i32,
    pub name: String,
    pub role: ProcessRoleKind,
    /// Physical memory footprint — the figure Activity Monitor reports as "Memory".
    pub phys_footprint: u64,
    pub peak_footprint: u64,
    pub resident_size: u64,
    pub virtual_size: u64,
    /// CPU usage percentage over the last interval (100% = one full core).
    pub cpu_percent: f32,
    pub threads: u32,
    pub open_fds: u32,
    pub disk_read_bytes: u64,
    pub disk_write_bytes: u64,
    pub logical_write_bytes: u64,
    pub disk_read_bps: u64,
    pub disk_write_bps: u64,
    pub logical_write_bps: u64,
    pub pageins: u64,
    pub wakeups_per_sec: f32,
}

/// Wrapper so `ProcessMetrics` derives `Default` cleanly.
pub type ProcessRoleKind = ProcessRole;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TreeTotals {
    pub process_count: usize,
    pub phys_footprint: u64,
    pub peak_footprint: u64,
    pub resident_size: u64,
    pub cpu_percent: f32,
    pub threads: u32,
    pub open_fds: u32,
    pub disk_read_bytes: u64,
    pub disk_write_bytes: u64,
    pub logical_write_bytes: u64,
    pub disk_read_bps: u64,
    pub disk_write_bps: u64,
    pub logical_write_bps: u64,
    pub wakeups_per_sec: f32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessGroups {
    pub main_footprint: u64,
    pub main_cpu: f32,
    pub browser_footprint: u64,
    pub browser_cpu: f32,
    pub browser_count: usize,
    pub children_footprint: u64,
    pub children_cpu: f32,
    pub children_count: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProcessSnapshot {
    pub sampled_at_ms: u64,
    pub pressure: MemoryPressure,
    pub main: ProcessMetrics,
    pub totals: TreeTotals,
    pub groups: ProcessGroups,
    /// Non-main descendants, sorted by physical footprint descending.
    pub children: Vec<ProcessMetrics>,
}

#[derive(Clone, Copy)]
struct PrevSample {
    cpu_nanos: u64,
    disk_read: u64,
    disk_write: u64,
    logical_write: u64,
    wakeups: u64,
}

/// Stateful macOS process-tree sampler computing per-interval CPU % and disk I/O rates.
pub struct ProcessSampler {
    root_pid: i32,
    last_at: Option<Instant>,
    prev: HashMap<i32, PrevSample>,
}

impl Default for ProcessSampler {
    fn default() -> Self {
        Self::new(std::process::id() as i32)
    }
}

impl ProcessSampler {
    pub fn new(root_pid: i32) -> Self {
        Self { root_pid, last_at: None, prev: HashMap::new() }
    }

    /// Samples the root process and every descendant process currently alive.
    pub fn sample(&mut self) -> ProcessSnapshot {
        let now = Instant::now();
        let elapsed_secs = self.last_at.map(|last| now.duration_since(last).as_secs_f64()).unwrap_or(0.0);
        let pids = collect_process_tree(self.root_pid);

        let mut next_prev = HashMap::with_capacity(pids.len());
        let mut main = ProcessMetrics { pid: self.root_pid, name: "WackCode".into(), role: ProcessRole::Main, ..Default::default() };
        let mut children = Vec::new();

        for pid in pids {
            let is_main = pid == self.root_pid;
            let Some((mut metrics, sample)) = sample_pid(pid, is_main) else {
                continue;
            };
            if elapsed_secs > 0.05
                && let Some(prev) = self.prev.get(&pid)
            {
                let d_cpu = sample.cpu_nanos.saturating_sub(prev.cpu_nanos) as f64;
                metrics.cpu_percent = ((d_cpu / (elapsed_secs * 1e9)) * 100.0).clamp(0.0, 10_000.0) as f32;
                metrics.disk_read_bps = (sample.disk_read.saturating_sub(prev.disk_read) as f64 / elapsed_secs) as u64;
                metrics.disk_write_bps = (sample.disk_write.saturating_sub(prev.disk_write) as f64 / elapsed_secs) as u64;
                metrics.logical_write_bps = (sample.logical_write.saturating_sub(prev.logical_write) as f64 / elapsed_secs) as u64;
                metrics.wakeups_per_sec = (sample.wakeups.saturating_sub(prev.wakeups) as f64 / elapsed_secs) as f32;
            }
            next_prev.insert(pid, sample);
            if is_main {
                main = metrics;
            } else {
                children.push(metrics);
            }
        }

        children.sort_by(|a, b| b.phys_footprint.cmp(&a.phys_footprint).then_with(|| a.pid.cmp(&b.pid)));

        let mut totals = TreeTotals {
            process_count: 1 + children.len(),
            phys_footprint: main.phys_footprint,
            peak_footprint: main.peak_footprint,
            resident_size: main.resident_size,
            cpu_percent: main.cpu_percent,
            threads: main.threads,
            open_fds: main.open_fds,
            disk_read_bytes: main.disk_read_bytes,
            disk_write_bytes: main.disk_write_bytes,
            logical_write_bytes: main.logical_write_bytes,
            disk_read_bps: main.disk_read_bps,
            disk_write_bps: main.disk_write_bps,
            logical_write_bps: main.logical_write_bps,
            wakeups_per_sec: main.wakeups_per_sec,
        };
        let mut groups = ProcessGroups {
            main_footprint: main.phys_footprint,
            main_cpu: main.cpu_percent,
            ..Default::default()
        };
        for child in &children {
            totals.phys_footprint = totals.phys_footprint.saturating_add(child.phys_footprint);
            totals.peak_footprint = totals.peak_footprint.saturating_add(child.peak_footprint);
            totals.resident_size = totals.resident_size.saturating_add(child.resident_size);
            totals.cpu_percent += child.cpu_percent;
            totals.threads = totals.threads.saturating_add(child.threads);
            totals.open_fds = totals.open_fds.saturating_add(child.open_fds);
            totals.disk_read_bytes = totals.disk_read_bytes.saturating_add(child.disk_read_bytes);
            totals.disk_write_bytes = totals.disk_write_bytes.saturating_add(child.disk_write_bytes);
            totals.logical_write_bytes = totals.logical_write_bytes.saturating_add(child.logical_write_bytes);
            totals.disk_read_bps = totals.disk_read_bps.saturating_add(child.disk_read_bps);
            totals.disk_write_bps = totals.disk_write_bps.saturating_add(child.disk_write_bps);
            totals.logical_write_bps = totals.logical_write_bps.saturating_add(child.logical_write_bps);
            totals.wakeups_per_sec += child.wakeups_per_sec;
            if child.role.is_browser() {
                groups.browser_footprint = groups.browser_footprint.saturating_add(child.phys_footprint);
                groups.browser_cpu += child.cpu_percent;
                groups.browser_count += 1;
            } else {
                groups.children_footprint = groups.children_footprint.saturating_add(child.phys_footprint);
                groups.children_cpu += child.cpu_percent;
                groups.children_count += 1;
            }
        }

        self.last_at = Some(now);
        self.prev = next_prev;

        ProcessSnapshot {
            sampled_at_ms: now_millis(),
            pressure: MemoryPressure::current(),
            main,
            totals,
            groups,
            children,
        }
    }
}

fn collect_process_tree(root_pid: i32) -> Vec<i32> {
    let mut visited = HashSet::new();
    let mut order = Vec::new();
    let mut queue = VecDeque::new();
    visited.insert(root_pid);
    order.push(root_pid);
    queue.push_back((root_pid, 0usize));

    let mut buf = [0 as libc::pid_t; 128];
    while let Some((pid, depth)) = queue.pop_front() {
        if depth >= MAX_TREE_DEPTH || order.len() >= MAX_TREE_PIDS {
            break;
        }
        // SAFETY: `buf` is valid writable memory of `buf.len() * size_of::<pid_t>()` bytes.
        let count = unsafe {
            proc_listchildpids(pid, buf.as_mut_ptr().cast(), (buf.len() * size_of::<libc::pid_t>()) as libc::c_int)
        };
        if count <= 0 {
            continue;
        }
        let n = (count as usize).min(buf.len());
        for &child in &buf[..n] {
            if child > 0 && visited.insert(child) {
                order.push(child);
                if order.len() >= MAX_TREE_PIDS {
                    break;
                }
                queue.push_back((child, depth + 1));
            }
        }
    }
    order
}

fn sample_pid(pid: i32, is_main: bool) -> Option<(ProcessMetrics, PrevSample)> {
    let mut ri = MaybeUninit::<RusageInfoV4>::zeroed();
    // SAFETY: `ri` is a zeroed `RusageInfoV4` struct matching macOS `RUSAGE_INFO_V4`.
    let rc = unsafe { proc_pid_rusage(pid, RUSAGE_INFO_V4, ri.as_mut_ptr().cast()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `proc_pid_rusage` returned 0, initializing `ri`.
    let ri = unsafe { ri.assume_init() };

    let mut task = MaybeUninit::<ProcTaskInfo>::zeroed();
    // SAFETY: `task` matches `PROC_PIDTASKINFO`.
    let task_bytes = unsafe {
        proc_pidinfo(pid, PROC_PIDTASKINFO, 0, task.as_mut_ptr().cast(), size_of::<ProcTaskInfo>() as libc::c_int)
    };
    let (threads, virtual_size) = if task_bytes == size_of::<ProcTaskInfo>() as libc::c_int {
        // SAFETY: `proc_pidinfo` wrote the complete `ProcTaskInfo`.
        let task = unsafe { task.assume_init() };
        (task.pti_threadnum.max(0) as u32, task.pti_virtual_size)
    } else {
        (0, 0)
    };

    // Passing a null buffer to `PROC_PIDLISTFDS` returns the required byte count directly.
    // SAFETY: querying buffer size with null pointer and 0 length is documented by `libproc`.
    let fd_bytes = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
    let open_fds = if fd_bytes > 0 { (fd_bytes as usize / size_of::<ProcFdInfo>()) as u32 } else { 0 };

    let (name, role) = classify_process(pid, is_main);
    let cpu_nanos = abstime_to_nanos(ri.ri_user_time.saturating_add(ri.ri_system_time));
    let wakeups = ri.ri_pkg_idle_wkups.saturating_add(ri.ri_interrupt_wkups);

    let metrics = ProcessMetrics {
        pid,
        name,
        role,
        phys_footprint: ri.ri_phys_footprint,
        peak_footprint: ri.ri_lifetime_max_phys_footprint.max(ri.ri_phys_footprint),
        resident_size: ri.ri_resident_size,
        virtual_size,
        cpu_percent: 0.0,
        threads,
        open_fds,
        disk_read_bytes: ri.ri_diskio_bytesread,
        disk_write_bytes: ri.ri_diskio_byteswritten,
        logical_write_bytes: ri.ri_logical_writes,
        disk_read_bps: 0,
        disk_write_bps: 0,
        logical_write_bps: 0,
        pageins: ri.ri_pageins,
        wakeups_per_sec: 0.0,
    };
    let prev = PrevSample {
        cpu_nanos,
        disk_read: ri.ri_diskio_bytesread,
        disk_write: ri.ri_diskio_byteswritten,
        logical_write: ri.ri_logical_writes,
        wakeups,
    };
    Some((metrics, prev))
}

fn classify_process(pid: i32, is_main: bool) -> (String, ProcessRole) {
    if is_main {
        return ("WackCode".into(), ProcessRole::Main);
    }
    let name = read_proc_name(pid).or_else(|| read_proc_basename(pid)).unwrap_or_else(|| format!("pid {pid}"));
    let lower = name.to_ascii_lowercase();
    let role = if lower.contains("helper") && lower.contains("renderer") {
        ProcessRole::CefRenderer
    } else if lower.contains("helper") && lower.contains("gpu") {
        ProcessRole::CefGpu
    } else if lower.contains("helper") || lower.contains("cef") || lower.contains("chromium") {
        ProcessRole::CefHelper
    } else if matches!(lower.as_str(), "zsh" | "bash" | "sh" | "fish" | "nu" | "login") {
        ProcessRole::Shell
    } else if lower == "git" || lower.starts_with("git-") {
        ProcessRole::Git
    } else {
        ProcessRole::Child
    };
    (name, role)
}

fn read_proc_name(pid: i32) -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid writable memory of `buf.len()` bytes.
    let len = unsafe { proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    c_str_lossy(&buf)
}

fn read_proc_basename(pid: i32) -> Option<String> {
    let mut buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
    // SAFETY: `buf` is `PROC_PIDPATHINFO_MAXSIZE` writable bytes.
    let len = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    let path = c_str_lossy(&buf)?;
    Path::new(&path).file_name().and_then(|name| name.to_str()).map(str::to_string)
}

fn c_str_lossy(buf: &[u8]) -> Option<String> {
    let nul = buf.iter().position(|byte| *byte == 0).unwrap_or(buf.len());
    if nul == 0 {
        return None;
    }
    CStr::from_bytes_with_nul(&buf[..=nul.min(buf.len() - 1)])
        .ok()
        .map(|cs| cs.to_string_lossy().into_owned())
        .or_else(|| Some(String::from_utf8_lossy(&buf[..nul]).into_owned()))
}

// ---------------------------------------------------------------------------
// App disk-call instrumentation (lock-free counters + bounded event ring)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiskCategory {
    StateSave,
    SecretsSave,
    SessionWrite,
    SessionRead,
    Checkpoint,
    GitCli,
    UsageLedger,
    WorkspaceScan,
    Catalog,
}

impl DiskCategory {
    pub const ALL: [DiskCategory; 9] = [
        Self::StateSave,
        Self::SecretsSave,
        Self::SessionWrite,
        Self::SessionRead,
        Self::Checkpoint,
        Self::GitCli,
        Self::UsageLedger,
        Self::WorkspaceScan,
        Self::Catalog,
    ];

    fn index(self) -> usize {
        match self {
            Self::StateSave => 0,
            Self::SecretsSave => 1,
            Self::SessionWrite => 2,
            Self::SessionRead => 3,
            Self::Checkpoint => 4,
            Self::GitCli => 5,
            Self::UsageLedger => 6,
            Self::WorkspaceScan => 7,
            Self::Catalog => 8,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::StateSave => "state.json saves",
            Self::SecretsSave => "secrets.json saves",
            Self::SessionWrite => "Session appends",
            Self::SessionRead => "Session reads",
            Self::Checkpoint => "Checkpoints",
            Self::GitCli => "Git CLI calls",
            Self::UsageLedger => "Usage ledger",
            Self::WorkspaceScan => "Workspace scans",
            Self::Catalog => "Model catalogue",
        }
    }
}

struct AtomicCategory {
    calls: AtomicU64,
    bytes: AtomicU64,
    total_us: AtomicU64,
    max_us: AtomicU64,
    errors: AtomicU64,
}

impl AtomicCategory {
    const fn new() -> Self {
        Self {
            calls: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            total_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
            errors: AtomicU64::new(0),
        }
    }

    fn record(&self, bytes: u64, duration_us: u64, ok: bool) {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.total_us.fetch_add(duration_us, Ordering::Relaxed);
        self.max_us.fetch_max(duration_us, Ordering::Relaxed);
        if !ok {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn read(&self, category: DiskCategory) -> DiskCategoryStats {
        DiskCategoryStats {
            category,
            calls: self.calls.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            total_us: self.total_us.load(Ordering::Relaxed),
            max_us: self.max_us.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
        }
    }
}

const RECENT_DISK_EVENTS: usize = 64;

static DISK_COUNTERS: [AtomicCategory; 9] = [
    AtomicCategory::new(),
    AtomicCategory::new(),
    AtomicCategory::new(),
    AtomicCategory::new(),
    AtomicCategory::new(),
    AtomicCategory::new(),
    AtomicCategory::new(),
    AtomicCategory::new(),
    AtomicCategory::new(),
];

static DISK_EVENTS: OnceLock<Mutex<VecDeque<DiskEvent>>> = OnceLock::new();

fn disk_events() -> &'static Mutex<VecDeque<DiskEvent>> {
    DISK_EVENTS.get_or_init(|| Mutex::new(VecDeque::with_capacity(RECENT_DISK_EVENTS)))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskCategoryStats {
    pub category: DiskCategory,
    pub calls: u64,
    pub bytes: u64,
    pub total_us: u64,
    pub max_us: u64,
    pub errors: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskEvent {
    pub at_ms: u64,
    pub category: DiskCategory,
    /// Fixed, non-sensitive operation label (e.g. `"state.json"`, `"git status"`).
    pub label: String,
    pub bytes: u64,
    pub duration_us: u64,
    pub ok: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskIoSnapshot {
    pub total_calls: u64,
    pub total_bytes: u64,
    pub total_errors: u64,
    pub categories: Vec<DiskCategoryStats>,
    /// Newest first.
    pub recent: Vec<DiskEvent>,
}

/// Records one app disk or local CLI operation. `label` must be a short, non-sensitive operation
/// description (never user content, paths, URLs, or credentials).
pub fn record_disk_call(category: DiskCategory, label: &str, bytes: u64, duration: Duration, ok: bool) {
    record_disk_call_us(category, label, bytes, duration.as_micros() as u64, ok);
}

pub(crate) fn record_disk_call_us(category: DiskCategory, label: &str, bytes: u64, duration_us: u64, ok: bool) {
    DISK_COUNTERS[category.index()].record(bytes, duration_us, ok);
    if let Ok(mut ring) = disk_events().lock() {
        if ring.len() >= RECENT_DISK_EVENTS {
            ring.pop_front();
        }
        ring.push_back(DiskEvent {
            at_ms: now_millis(),
            category,
            label: label.to_string(),
            bytes,
            duration_us,
            ok,
        });
    }
}

/// Registers the `wack_agent::session` IO observer into this registry (safe to call repeatedly).
pub(crate) fn install_session_io_observer() {
    wack_agent::session::set_io_observer(|is_write, bytes, duration_us, ok| {
        if is_write {
            record_disk_call_us(DiskCategory::SessionWrite, "session append", bytes, duration_us, ok);
        } else {
            record_disk_call_us(DiskCategory::SessionRead, "session read", bytes, duration_us, ok);
        }
    });
}

/// Snapshot of every app disk-call category and the most recent events (newest first).
pub fn disk_io_snapshot() -> DiskIoSnapshot {
    let mut categories = Vec::with_capacity(DiskCategory::ALL.len());
    let mut total_calls = 0u64;
    let mut total_bytes = 0u64;
    let mut total_errors = 0u64;
    for category in DiskCategory::ALL {
        let stats = DISK_COUNTERS[category.index()].read(category);
        total_calls = total_calls.saturating_add(stats.calls);
        total_bytes = total_bytes.saturating_add(stats.bytes);
        total_errors = total_errors.saturating_add(stats.errors);
        categories.push(stats);
    }
    let recent = disk_events()
        .lock()
        .map(|ring| ring.iter().rev().cloned().collect())
        .unwrap_or_default();
    DiskIoSnapshot { total_calls, total_bytes, total_errors, categories, recent }
}

// ---------------------------------------------------------------------------
// `v3/` and `usage/v1/` storage breakdown scanner (blocking, call off-thread)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageArea {
    pub key: String,
    pub label: String,
    pub bytes: u64,
    pub files: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageBreakdown {
    pub root_display: String,
    pub total_bytes: u64,
    pub total_files: u64,
    pub scan_ms: u64,
    pub scanned_at_ms: u64,
    pub areas: Vec<StorageArea>,
}

const KNOWN_DIRS: [(&str, &str); 10] = [
    ("sessions", "Chat sessions"),
    ("checkpoints", "Checkpoints"),
    ("browser", "Browser profile"),
    ("canvases", "Canvases"),
    ("backgrounds", "Backdrops"),
    ("tasks", "Task logs"),
    ("memory", "Memory notes"),
    ("scratch", "Chat scratchpads"),
    ("mcp-cache", "MCP cache"),
    ("commands", "Commands & agents"),
];

/// Walks `v3_dir` and its sibling `usage/v1/` without following symlinks and never reading file
/// contents. Blocking: call on a worker thread.
pub fn scan_storage(v3_dir: &Path) -> StorageBreakdown {
    let started = Instant::now();
    let mut areas: Vec<StorageArea> = Vec::new();
    let mut seen_top: HashSet<&str> = HashSet::new();

    // Known subdirectories of `v3/`.
    for (dir, label) in KNOWN_DIRS {
        seen_top.insert(dir);
        let mut bytes = 0u64;
        let mut files = 0u64;
        if dir == "commands" {
            // Group user commands + custom sub-agent definitions together.
            seen_top.insert("agents");
            walk_size(&v3_dir.join("commands"), &mut bytes, &mut files);
            walk_size(&v3_dir.join("agents"), &mut bytes, &mut files);
        } else {
            walk_size(&v3_dir.join(dir), &mut bytes, &mut files);
        }
        if bytes > 0 || files > 0 {
            areas.push(StorageArea { key: dir.into(), label: label.into(), bytes, files });
        }
    }

    // `state.json` + backup.
    seen_top.insert("state.json");
    seen_top.insert("state.json.bak");
    let mut state_bytes = 0u64;
    let mut state_files = 0u64;
    for name in ["state.json", "state.json.bak"] {
        add_file_meta(&v3_dir.join(name), &mut state_bytes, &mut state_files);
    }
    if state_bytes > 0 || state_files > 0 {
        areas.push(StorageArea { key: "state".into(), label: "App state".into(), bytes: state_bytes, files: state_files });
    }

    // Sibling TokenTrail ledger (`../usage/v1`).
    if let Some(parent) = v3_dir.parent() {
        let mut usage_bytes = 0u64;
        let mut usage_files = 0u64;
        walk_size(&parent.join("usage/v1"), &mut usage_bytes, &mut usage_files);
        if usage_bytes > 0 || usage_files > 0 {
            areas.push(StorageArea {
                key: "usage".into(),
                label: "TokenTrail ledger".into(),
                bytes: usage_bytes,
                files: usage_files,
            });
        }
    }

    // Everything else in `v3/` (catalog, web-usage, lock, secrets metadata size only).
    let mut other_bytes = 0u64;
    let mut other_files = 0u64;
    if let Ok(entries) = fs::read_dir(v3_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_str().is_some_and(|name| seen_top.contains(name)) {
                continue;
            }
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    walk_size(&path, &mut other_bytes, &mut other_files);
                } else if meta.is_file() {
                    other_bytes = other_bytes.saturating_add(meta.len());
                    other_files = other_files.saturating_add(1);
                }
            }
        }
    }
    if other_bytes > 0 || other_files > 0 {
        areas.push(StorageArea { key: "other".into(), label: "Other v3 files".into(), bytes: other_bytes, files: other_files });
    }

    areas.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.label.cmp(&b.label)));
    let total_bytes = areas.iter().fold(0u64, |sum, area| sum.saturating_add(area.bytes));
    let total_files = areas.iter().fold(0u64, |sum, area| sum.saturating_add(area.files));

    StorageBreakdown {
        root_display: redact_home(v3_dir),
        total_bytes,
        total_files,
        scan_ms: started.elapsed().as_millis() as u64,
        scanned_at_ms: now_millis(),
        areas,
    }
}

fn add_file_meta(path: &Path, bytes: &mut u64, files: &mut u64) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.is_file()
        && !meta.file_type().is_symlink()
    {
        *bytes = bytes.saturating_add(meta.len());
        *files = files.saturating_add(1);
    }
}

fn walk_size(root: &Path, bytes: &mut u64, files: &mut u64) {
    let Ok(meta) = fs::symlink_metadata(root) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_file() {
        *bytes = bytes.saturating_add(meta.len());
        *files = files.saturating_add(1);
        return;
    }
    if !meta.is_dir() {
        return;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                *bytes = bytes.saturating_add(meta.len());
                *files = files.saturating_add(1);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Redacted diagnostic report (Markdown + JSON)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameSnapshot {
    pub fps_1s: u32,
    pub idle: bool,
    pub last_draw_ms: f32,
    pub avg_draw_ms: f32,
    pub p95_draw_ms: f32,
    pub max_draw_ms: f32,
    pub slow_16ms: u32,
    pub late_25ms: u32,
    pub total_frames: u64,
    pub drawables: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuCachesSnapshot {
    pub canvas_images: usize,
    pub canvas_capacity: usize,
    pub backdrop_images: usize,
    pub backdrop_capacity: usize,
    pub picture_thumbs: usize,
    pub picture_full: usize,
    pub picture_capacity: usize,
    pub backdrop_artworks: usize,
    pub backdrop_vibrant: usize,
    pub backdrop_baked: usize,
    pub backdrop_sources: usize,
    pub rings: usize,
    pub rings_capacity: usize,
}

impl GpuCachesSnapshot {
    pub fn total_textures(&self) -> usize {
        self.canvas_images
            + self.backdrop_images
            + self.picture_thumbs
            + self.picture_full
            + self.backdrop_artworks
            + self.backdrop_vibrant
            + self.backdrop_baked * 2
            + self.rings
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubsystemsSnapshot {
    pub open_sessions: usize,
    pub total_chats: usize,
    pub total_projects: usize,
    pub active_runs: usize,
    pub transcript_items: usize,
    pub terminals: usize,
    pub active_commands: usize,
    pub running_tasks: usize,
    pub total_tasks: usize,
    pub active_subagents: usize,
    pub total_subagents: usize,
    pub browser_phase: String,
    pub browser_version: String,
    pub browser_tabs: usize,
    pub browser_pages: usize,
    pub canvases: usize,
    pub mcp_connected: usize,
    pub mcp_connecting: usize,
    pub mcp_failed: usize,
    pub mcp_idle: usize,
    pub usage_enabled: bool,
    pub usage_pending: usize,
    pub usage_dropped: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiDiagnosticsSnapshot {
    pub window_width: u32,
    pub window_height: u32,
    pub scale_factor: f32,
    pub theme: String,
    pub appearance: String,
    pub has_backdrop: bool,
    pub reduce_motion: bool,
    pub frames: FrameSnapshot,
    pub gpu_caches: GpuCachesSnapshot,
    pub subsystems: SubsystemsSnapshot,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppMeta {
    pub version: String,
    pub build: String,
    pub uptime_secs: u64,
    pub data_folder: String,
    pub generated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticReport {
    pub schema: u32,
    pub app: AppMeta,
    pub system: SystemInfo,
    pub process: ProcessSnapshot,
    pub disk_io: DiskIoSnapshot,
    pub storage: Option<StorageBreakdown>,
    pub ui: UiDiagnosticsSnapshot,
}

impl DiagnosticReport {
    pub fn to_json_pretty(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|error| format!("Could not format diagnostic report: {error}"))
    }

    pub fn to_markdown(&self) -> String {
        let mut out = String::with_capacity(2048);
        out.push_str("# WackCode Diagnostic Report\n\n");
        out.push_str("> Redacted local diagnostics — excludes API keys, prompts, messages, chat titles, browser URLs/cookies, MCP secrets, and tool arguments.\n\n");
        out.push_str("## Environment\n");
        out.push_str(&format!("- **WackCode:** v{} ({}), uptime {}\n", self.app.version, self.app.build, format_uptime(self.app.uptime_secs)));
        out.push_str(&format!("- **macOS:** {} ({})\n", self.system.os_version, self.system.os_build));
        out.push_str(&format!(
            "- **Hardware:** {} ({} cores, {}, arch {})\n",
            self.system.chip,
            self.system.cpu_cores,
            format_bytes(self.system.total_ram_bytes),
            self.system.arch
        ));
        out.push_str(&format!(
            "- **Window:** {}×{} @{:.1}x · Theme {} ({}){} · Reduce Motion: {}\n",
            self.ui.window_width,
            self.ui.window_height,
            self.ui.scale_factor,
            self.ui.theme,
            self.ui.appearance,
            if self.ui.has_backdrop { " · Backdrop" } else { "" },
            if self.ui.reduce_motion { "on" } else { "off" }
        ));
        out.push_str(&format!("- **Data folder:** `{}`\n\n", self.app.data_folder));

        out.push_str("## Memory & Processes\n");
        out.push_str(&format!(
            "- **Total tree ({} processes):** {} footprint (peak {}) · {} RSS · {:.1}% CPU · {} threads · {} FDs · Pressure: {}\n",
            self.process.totals.process_count,
            format_bytes(self.process.totals.phys_footprint),
            format_bytes(self.process.totals.peak_footprint),
            format_bytes(self.process.totals.resident_size),
            self.process.totals.cpu_percent,
            self.process.totals.threads,
            self.process.totals.open_fds,
            self.process.pressure.label()
        ));
        out.push_str(&format!(
            "- **Breakdown:** Main {} ({:.1}%) · Browser/CEF {} ({} procs, {:.1}%) · Children {} ({} procs, {:.1}%)\n",
            format_bytes(self.process.groups.main_footprint),
            self.process.groups.main_cpu,
            format_bytes(self.process.groups.browser_footprint),
            self.process.groups.browser_count,
            self.process.groups.browser_cpu,
            format_bytes(self.process.groups.children_footprint),
            self.process.groups.children_count,
            self.process.groups.children_cpu,
        ));
        if !self.process.children.is_empty() {
            out.push_str("\n| PID | Role | Name | Footprint | CPU |\n|---:|---|---|---:|---:|\n");
            for child in self.process.children.iter().take(12) {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {:.1}% |\n",
                    child.pid,
                    child.role.label(),
                    child.name,
                    format_bytes(child.phys_footprint),
                    child.cpu_percent
                ));
            }
        }
        out.push('\n');

        out.push_str("## Disk I/O & Storage\n");
        out.push_str(&format!(
            "- **OS Disk I/O (tree):** Read {} ({}) · Written {} ({}) · Logical writes {} ({})\n",
            format_bytes(self.process.totals.disk_read_bytes),
            format_rate(self.process.totals.disk_read_bps),
            format_bytes(self.process.totals.disk_write_bytes),
            format_rate(self.process.totals.disk_write_bps),
            format_bytes(self.process.totals.logical_write_bytes),
            format_rate(self.process.totals.logical_write_bps),
        ));
        if let Some(storage) = &self.storage {
            out.push_str(&format!(
                "- **Data folder (`{}`):** {} across {} files (scanned in {} ms)\n",
                storage.root_display,
                format_bytes(storage.total_bytes),
                storage.total_files,
                storage.scan_ms
            ));
            for area in &storage.areas {
                out.push_str(&format!("  - {}: {} ({} files)\n", area.label, format_bytes(area.bytes), area.files));
            }
        }
        let active_disk: Vec<&DiskCategoryStats> = self.disk_io.categories.iter().filter(|c| c.calls > 0).collect();
        if !active_disk.is_empty() {
            out.push_str("\n| App I/O category | Calls | Bytes | Max ms | Errors |\n|---|---:|---:|---:|---:|\n");
            for cat in active_disk {
                out.push_str(&format!(
                    "| {} | {} | {} | {:.2} | {} |\n",
                    cat.category.label(),
                    cat.calls,
                    format_bytes(cat.bytes),
                    cat.max_us as f64 / 1000.0,
                    cat.errors
                ));
            }
        }
        out.push('\n');

        out.push_str("## Render, GPU Caches & Subsystems\n");
        let f = &self.ui.frames;
        out.push_str(&format!(
            "- **Frames:** {} ({} fps) · last {:.2} ms · avg {:.2} ms · p95 {:.2} ms · slow (>16.7ms): {} · late (>25ms): {} · drawables: {}\n",
            if f.idle { "idle" } else { "active" },
            f.fps_1s,
            f.last_draw_ms,
            f.avg_draw_ms,
            f.p95_draw_ms,
            f.slow_16ms,
            f.late_25ms,
            f.drawables.map_or_else(|| "n/a".into(), |n| n.to_string())
        ));
        let g = &self.ui.gpu_caches;
        out.push_str(&format!(
            "- **GPU caches ({} textures):** canvas {}/{} · backdrops {}/{} · pictures {} thumb + {} full (cap {}) · baked {} · vibrant {} · artworks {} · rings {}/{}\n",
            g.total_textures(),
            g.canvas_images,
            g.canvas_capacity,
            g.backdrop_images,
            g.backdrop_capacity,
            g.picture_thumbs,
            g.picture_full,
            g.picture_capacity,
            g.backdrop_baked,
            g.backdrop_vibrant,
            g.backdrop_artworks,
            g.rings,
            g.rings_capacity
        ));
        let s = &self.ui.subsystems;
        out.push_str(&format!(
            "- **Subsystems:** {} open sessions ({} transcript items, {} active runs) · {} projects / {} chats · {} terminals · {} Build/Run PTYs · {} running / {} tasks · {} active / {} sub-agents\n",
            s.open_sessions,
            s.transcript_items,
            s.active_runs,
            s.total_projects,
            s.total_chats,
            s.terminals,
            s.active_commands,
            s.running_tasks,
            s.total_tasks,
            s.active_subagents,
            s.total_subagents,
        ));
        out.push_str(&format!(
            "- **Browser & Canvases:** {} ({}) · {} tabs ({} live pages) · {} canvases\n",
            s.browser_phase, s.browser_version, s.browser_tabs, s.browser_pages, s.canvases
        ));
        out.push_str(&format!(
            "- **MCP Hub:** {} connected · {} connecting · {} failed · {} idle\n",
            s.mcp_connected, s.mcp_connecting, s.mcp_failed, s.mcp_idle
        ));
        out.push_str(&format!(
            "- **TokenTrail ledger:** {} · {} pending · {} dropped\n",
            if s.usage_enabled { "on" } else { "off" },
            s.usage_pending,
            s.usage_dropped
        ));
        out
    }
}

/// Replaces the user's `$HOME` prefix with `~` so usernames never leak into reports or UI strings.
pub fn redact_home(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(home) = std::env::var_os("HOME").map(|h| Path::new(&h).display().to_string())
        && !home.is_empty()
        && let Some(rest) = text.strip_prefix(&home)
    {
        return if rest.is_empty() { "~".into() } else { format!("~{rest}") };
    }
    text
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= 100.0 * MB {
        format!("{:.0} MB", b / MB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_rate(bytes_per_sec: u64) -> String {
    format!("{}/s", format_bytes(bytes_per_sec))
}

pub fn format_uptime(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_current_process_and_child_tree() {
        let mut child = std::process::Command::new("/bin/sleep").arg("5").spawn().expect("spawn sleep");
        let child_pid = child.id() as i32;

        let mut sampler = ProcessSampler::default();
        let first = sampler.sample();
        assert_eq!(first.main.pid, std::process::id() as i32);
        assert!(first.main.phys_footprint > 0, "expected non-zero physical footprint");
        assert!(first.main.resident_size > 0, "expected non-zero RSS");
        assert!(first.main.threads > 0, "expected at least one thread");
        assert!(first.main.open_fds > 0, "expected open file descriptors");
        assert!(
            first.children.iter().any(|proc| proc.pid == child_pid),
            "expected spawned child pid {child_pid} in {:?}",
            first.children.iter().map(|c| c.pid).collect::<Vec<_>>()
        );

        std::thread::sleep(Duration::from_millis(60));
        let second = sampler.sample();
        assert!(second.totals.phys_footprint >= second.main.phys_footprint);
        assert!(second.main.cpu_percent >= 0.0);

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn system_info_reads_macos_facts() {
        let info = SystemInfo::current();
        assert!(!info.os_version.is_empty());
        assert!(info.cpu_cores >= 1);
        assert!(info.total_ram_bytes > 0);
    }

    #[test]
    fn disk_io_tracks_categories_and_bounds_ring() {
        let before = disk_io_snapshot().categories[DiskCategory::StateSave.index()].calls;
        for i in 0..(RECENT_DISK_EVENTS + 10) {
            record_disk_call(DiskCategory::StateSave, "state.json", 1024, Duration::from_micros(500 + i as u64), true);
        }
        let snap = disk_io_snapshot();
        let state = &snap.categories[DiskCategory::StateSave.index()];
        assert!(state.calls >= before + RECENT_DISK_EVENTS as u64 + 10);
        assert!(state.max_us >= 500);
        assert!(snap.recent.len() <= RECENT_DISK_EVENTS);
        assert_eq!(snap.recent[0].label, "state.json");
    }

    #[test]
    fn storage_scan_counts_v3_folders_without_following_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let v3 = root.path().join("v3");
        fs::create_dir_all(v3.join("sessions")).unwrap();
        fs::create_dir_all(v3.join("checkpoints/c1")).unwrap();
        fs::create_dir_all(root.path().join("usage/v1/2026-12")).unwrap();
        fs::write(v3.join("state.json"), vec![b'a'; 120]).unwrap();
        fs::write(v3.join("sessions/chat-1.jsonl"), vec![b'b'; 400]).unwrap();
        fs::write(v3.join("checkpoints/c1/blob"), vec![b'c'; 800]).unwrap();
        fs::write(root.path().join("usage/v1/2026-12/w.jsonl"), vec![b'd'; 200]).unwrap();

        // External target behind a symlink must not be counted.
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("huge.bin"), vec![b'z'; 10_000]).unwrap();
        std::os::unix::fs::symlink(outside.path(), v3.join("sessions/link")).unwrap();

        let breakdown = scan_storage(&v3);
        assert_eq!(breakdown.total_bytes, 120 + 400 + 800 + 200);
        assert_eq!(breakdown.total_files, 4);
        assert_eq!(breakdown.areas[0].key, "checkpoints");
        assert_eq!(breakdown.areas[0].bytes, 800);
    }

    #[test]
    fn diagnostic_report_redacts_home_and_formats_markdown_and_json() {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap();
        let redacted = redact_home(&home.join("Library/Application Support/com.wackcode.desktop.dev/v3"));
        assert!(redacted.starts_with("~/Library/"));

        let report = DiagnosticReport {
            schema: 1,
            app: AppMeta {
                version: "3.0.0".into(),
                build: "dev".into(),
                uptime_secs: 125,
                data_folder: redacted,
                generated_at_ms: 1_700_000_000_000,
            },
            system: SystemInfo::current().clone(),
            process: ProcessSampler::default().sample(),
            disk_io: disk_io_snapshot(),
            storage: None,
            ui: UiDiagnosticsSnapshot::default(),
        };
        let md = report.to_markdown();
        assert!(md.contains("# WackCode Diagnostic Report"));
        assert!(md.contains("Redacted local diagnostics"));
        let json = report.to_json_pretty().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["schema"], 1);
    }
}
