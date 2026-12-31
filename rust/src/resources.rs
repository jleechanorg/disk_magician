//! Host resource observations and CPU/memory admission thresholds.
use serde_json::{json, Value};
#[cfg(target_os = "linux")]
use std::fs;
use std::io;
use std::time::{Duration, Instant};

pub const CPU_HEAVY_BLOCK_BELOW: f64 = 10.0;
pub const CPU_HEAVY_ROOM_BELOW: f64 = 25.0;
pub const MAX_HEAVY_JOBS_ALL_ROOM: u32 = 2;
pub const MAX_TEST_SUITES_ALL_ROOM: u32 = 1;

#[derive(Clone, Copy, Debug)]
struct Ticks {
    busy: u64,
    total: u64,
}

#[allow(deprecated)]
fn cpu_ticks() -> io::Result<Ticks> {
    #[cfg(target_os = "linux")]
    {
        let text = fs::read_to_string("/proc/stat")?;
        let line = text
            .lines()
            .find(|l| l.starts_with("cpu "))
            .ok_or_else(|| io::Error::other("no cpu aggregate row"))?;
        // user nice system idle iowait irq softirq steal
        let nums: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .take(8)
            .map(|v| v.parse::<u64>().unwrap_or(0))
            .collect();
        if nums.len() < 4 {
            return Err(io::Error::other("short cpu row"));
        }
        let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
        let total: u64 = nums.iter().sum();
        Ok(Ticks {
            busy: total.saturating_sub(idle),
            total,
        })
    }
    #[cfg(target_os = "macos")]
    {
        use std::mem::MaybeUninit;
        unsafe {
            let host = libc::mach_host_self();
            let mut info = MaybeUninit::<libc::host_cpu_load_info>::zeroed();
            let mut count: libc::mach_msg_type_number_t =
                (std::mem::size_of::<libc::host_cpu_load_info>()
                    / std::mem::size_of::<libc::integer_t>()) as _;
            let kr = libc::host_statistics(
                host,
                libc::HOST_CPU_LOAD_INFO,
                info.as_mut_ptr() as libc::host_info_t,
                &mut count,
            );
            if kr != 0 {
                return Err(io::Error::other(format!(
                    "host_statistics cpu failed: {kr}"
                )));
            }
            let load = info.assume_init();
            let cpu = load.cpu_ticks;
            let idle = cpu[libc::CPU_STATE_IDLE as usize] as u64;
            let busy = cpu[libc::CPU_STATE_USER as usize] as u64
                + cpu[libc::CPU_STATE_SYSTEM as usize] as u64
                + cpu[libc::CPU_STATE_NICE as usize] as u64;
            Ok(Ticks {
                busy,
                total: busy + idle,
            })
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(io::Error::other("unsupported platform"))
    }
}

/// Measure idle percentage over an interval. Never uses load average.
pub fn cpu_idle_percent(interval: Duration) -> io::Result<f64> {
    let a = cpu_ticks()?;
    let wait = interval.max(Duration::from_secs(1));
    std::thread::sleep(wait);
    let b = cpu_ticks()?;
    let total = b.total.saturating_sub(a.total);
    if total == 0 {
        return Err(io::Error::other("cpu ticks did not advance"));
    }
    let busy = b.busy.saturating_sub(a.busy);
    Ok((total.saturating_sub(busy)) as f64 * 100.0 / total as f64)
}

#[cfg(target_os = "linux")]
fn linux_meminfo(field: &str) -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    text.lines().find_map(|line| {
        let (k, rest) = line.split_once(':')?;
        if k != field {
            return None;
        }
        rest.split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
            .map(|kib| kib * 1024)
    })
}

#[cfg(target_os = "linux")]
fn linux_cgroup_memory() -> Option<Value> {
    let max_text = fs::read_to_string("/sys/fs/cgroup/memory.max").ok()?;
    let max = max_text.trim();
    if max == "max" {
        return None;
    }
    let limit = max.parse::<u64>().ok()?;
    let current = fs::read_to_string("/sys/fs/cgroup/memory.current")
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(json!({"limit_bytes": limit, "current_bytes": current}))
}

/// Measure native memory condition. `pressure` is "normal", "warn" or "critical".
pub fn memory_pressure() -> io::Result<Value> {
    #[cfg(target_os = "macos")]
    {
        let (level, free_pct) = macos_pressure()?;
        Ok(json!({
            "pressure": level,
            "free_percent": free_pct,
            "platform": "macos",
        }))
    }
    #[cfg(target_os = "linux")]
    {
        let total =
            linux_meminfo("MemTotal").ok_or_else(|| io::Error::other("MemTotal missing"))?;
        let available = linux_meminfo("MemAvailable").unwrap_or(0);
        let swap_total = linux_meminfo("SwapTotal").unwrap_or(0);
        let swap_free = linux_meminfo("SwapFree").unwrap_or(0);
        let pct_free = if total == 0 {
            0.0
        } else {
            available as f64 * 100.0 / total as f64
        };
        // Linux "pressure stalls": swapped-in activity and very low available.
        let swap_used = swap_total.saturating_sub(swap_free);
        let level = if available < total / 20 || (swap_total > 0 && swap_used * 10 > swap_total * 9)
        {
            "critical"
        } else if available < total / 10 {
            "warn"
        } else {
            "normal"
        };
        let mut value = json!({
            "pressure": level,
            "free_percent": pct_free,
            "available_bytes": available,
            "total_bytes": total,
            "platform": "linux",
        });
        if let Some(cgroup) = linux_cgroup_memory() {
            value["cgroup_memory"] = cgroup;
        }
        Ok(value)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(io::Error::other("unsupported platform"))
    }
}

#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn macos_pressure() -> io::Result<(&'static str, f64)> {
    // sysctl kern.memorystatus_vm_pressure_level: 1 normal, 2 warning, 4 critical.
    let level = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.memorystatus_vm_pressure_level"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u32>().ok());
    let pressure = match level {
        Some(1) => "normal",
        Some(2) => "warn",
        Some(4) => "critical",
        _ => "unknown",
    };
    let free_pct = {
        use std::mem::MaybeUninit;
        unsafe {
            let host = libc::mach_host_self();
            let mut info = MaybeUninit::<libc::vm_statistics64>::zeroed();
            let mut count = libc::HOST_VM_INFO64_COUNT;
            let kr = libc::host_statistics64(
                host,
                libc::HOST_VM_INFO64,
                info.as_mut_ptr() as libc::host_info64_t,
                &mut count,
            );
            if kr != 0 {
                0.0
            } else {
                let vm = info.assume_init();
                let page = libc::sysconf(libc::_SC_PAGESIZE) as u64;
                let free = (vm.free_count as u64 + vm.speculative_count as u64) * page;
                let total = (vm.free_count as u64
                    + vm.speculative_count as u64
                    + vm.active_count as u64
                    + vm.inactive_count as u64
                    + vm.wire_count as u64
                    + vm.compressor_page_count as u64)
                    * page;
                if total == 0 {
                    0.0
                } else {
                    free as f64 * 100.0 / total as f64
                }
            }
        }
    };
    if pressure == "unknown" && free_pct > 0.0 {
        // Unavailable native pressure state fails closed as warn.
        return Ok(("warn", free_pct));
    }
    Ok((pressure, free_pct))
}

pub fn heavy_kind(kind: &str, intent: &str, command: &[String]) -> bool {
    if kind == "maintenance" {
        return true;
    }
    if matches!(intent, "heavy" | "test" | "scan") {
        return true;
    }
    if matches!(kind, "test" | "scan") {
        return true;
    }
    let _ = command;
    false
}

#[derive(Clone, Debug)]
pub struct Request {
    pub heavy: bool,
    pub test_suite: bool,
    pub memory_bytes: u64,
}

pub fn test_suite(kind: &str, intent: &str) -> bool {
    kind == "test" || intent == "test"
}

/// Pure admission decision for CPU/memory given measured idle, pressure, and
/// already-committed counts. Returns allowed and parallelism.
pub fn cpu_decision(
    idle: f64,
    cpus: f64,
    heavy_committed: u32,
    suites_committed: u32,
    req: &Request,
) -> (bool, u32) {
    if !req.heavy {
        return (true, 1);
    }
    if idle < CPU_HEAVY_BLOCK_BELOW {
        return (false, 0);
    }
    if idle < CPU_HEAVY_ROOM_BELOW {
        if heavy_committed >= MAX_HEAVY_JOBS_ALL_ROOM {
            return (false, 0);
        }
        if req.test_suite && suites_committed >= MAX_TEST_SUITES_ALL_ROOM {
            return (false, 0);
        }
        return (true, 1);
    }
    // At 25% or above use measured idle capacity and existing commitments.
    let cpus = cpus.max(1.0);
    let capacity = (cpus * idle / 100.0).floor().max(1.0) as u32;
    // Parallelism allowance is bounded by measured free cores and by 4 workers.
    let parallel = capacity.clamp(1, 4);
    let used = heavy_committed.saturating_add(1);
    if used > capacity {
        return (false, 0);
    }
    if req.test_suite && suites_committed >= MAX_TEST_SUITES_ALL_ROOM {
        return (false, 0);
    }
    (true, parallel)
}

pub fn memory_decision(
    pressure: &str,
    mem_available: Option<u64>,
    req: &Request,
) -> (bool, &'static str) {
    if !req.heavy {
        return (true, "light");
    }
    if pressure == "critical" {
        return (false, "memory_pressure_critical");
    }
    if req.memory_bytes > 0 {
        if let Some(avail) = mem_available {
            if req.memory_bytes > avail {
                return (false, "memory_commitment_exceeds_available");
            }
        }
    }
    (true, "ok")
}

pub fn tick_interval() -> Duration {
    Duration::from_millis(200)
}

pub fn monotonic() -> Instant {
    Instant::now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::disk_remaining;

    fn req(heavy: bool, suite: bool, memory: u64) -> Request {
        Request {
            heavy,
            test_suite: suite,
            memory_bytes: memory,
        }
    }

    #[test]
    fn cpu_boundaries_below_at_above_10_and_25() {
        // 10% boundary: below blocks, at/above allows under the room rule.
        assert_eq!(cpu_decision(9.99, 8.0, 0, 0, &req(true, false, 0)).0, false);
        assert!(cpu_decision(10.0, 8.0, 0, 0, &req(true, false, 0)).0);
        assert!(cpu_decision(24.99, 8.0, 1, 0, &req(true, false, 0)).0);
        // Room band 10-25 allows at most two heavy and one test suite.
        assert!(!cpu_decision(15.0, 8.0, 2, 0, &req(true, false, 0)).0);
        assert!(!cpu_decision(15.0, 8.0, 0, 1, &req(true, true, 0)).0);
        assert!(cpu_decision(15.0, 8.0, 0, 0, &req(true, true, 0)).0);
        // At/above 25% measured idle capacity governs.
        let (ok, parallel) = cpu_decision(25.0, 8.0, 0, 0, &req(true, false, 0));
        assert!(ok);
        assert!(parallel >= 1);
        // Light work always proceeds.
        assert!(cpu_decision(1.0, 8.0, 2, 1, &req(false, false, 0)).0);
    }

    #[test]
    fn memory_critical_defers_and_normal_allows() {
        assert!(memory_decision("critical", Some(100), &req(true, false, 0)).0 == false);
        assert!(memory_decision("normal", Some(100), &req(true, false, 50)).0);
        assert!(memory_decision("normal", Some(100), &req(true, false, 101)).0 == false);
        assert!(memory_decision("critical", Some(100), &req(false, false, 0)).0);
    }

    #[test]
    fn disk_remaining_equation_and_equality() {
        let gib = 1u64 << 30;
        // 64 free, 10 reserve, 28 remaining commitment (40 budget - 12 written).
        let remaining = disk_remaining(64 * gib, 10 * gib, 28 * gib);
        assert_eq!(remaining, 26 * gib);
        // Request at equality fits; 1 more is short by 1.
        assert!(26 * gib <= remaining);
        assert!(27 * gib > remaining);
        assert_eq!(disk_remaining(5 * gib, 10 * gib, 0), 0);
    }

    #[test]
    fn raw_cpu_counter_delta_measures_idle_over_interval() {
        let ticks = cpu_ticks().expect("cpu counters");
        assert!(ticks.total > 0);
        let idle = cpu_idle_percent(Duration::from_millis(50)).expect("idle percent");
        assert!((0.0..=100.0).contains(&idle), "idle={idle}");
    }

    #[test]
    fn memory_pressure_probe_reports_native_pressure_and_never_bare_free_alone() {
        let value = memory_pressure().expect("memory pressure");
        let pressure = value["pressure"].as_str().unwrap();
        assert!(
            matches!(pressure, "normal" | "warn" | "critical" | "unknown"),
            "{value}"
        );
        assert!(value["free_percent"].is_number(), "{value}");
        #[cfg(target_os = "linux")]
        assert!(value["available_bytes"].is_u64());
        #[cfg(target_os = "macos")]
        assert_eq!(value["platform"], "macos");
    }

    #[test]
    fn heavy_intent_and_maintenance_use_caller_intent_not_command_names() {
        assert!(heavy_kind("build", "heavy", &["x".into()]));
        assert!(!heavy_kind("build", "", &["cargo".into()]));
        assert!(heavy_kind("maintenance", "", &[]));
        assert!(test_suite("build", "test"));
    }
}
