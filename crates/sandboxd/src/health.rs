use std::sync::atomic::Ordering;

use harness_sandbox_proto::{self as proto, HealthReport};

use crate::runtime::Runtime;

pub fn report(rt: &Runtime) -> HealthReport {
    let (total, avail) = meminfo();
    let (ws_total, ws_free) = disk(&rt.workspace);
    HealthReport {
        protocol: proto::PROTOCOL_VERSION,
        daemon_version: env!("CARGO_PKG_VERSION").to_string(),
        hostname: crate::net::read_hostname(),
        kernel: read_trim("/proc/sys/kernel/osrelease"),
        uptime_s: rt.started.elapsed().as_secs(),
        load_avg: loadavg(),
        mem_total_kb: total,
        mem_available_kb: avail,
        workspace_total_bytes: ws_total,
        workspace_free_bytes: ws_free,
        running_execs: rt.running_execs.load(Ordering::SeqCst),
        open_ptys: rt.open_ptys.load(Ordering::SeqCst),
    }
}

fn read_trim(p: &str) -> String {
    std::fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn loadavg() -> [f64; 3] {
    let s = read_trim("/proc/loadavg");
    let mut it = s.split_whitespace().map(|v| v.parse().unwrap_or(0.0));
    [it.next().unwrap_or(0.0), it.next().unwrap_or(0.0), it.next().unwrap_or(0.0)]
}

/// (MemTotal, MemAvailable) in kB. Inside LXC, lxcfs presents the
/// container's own limits here.
fn meminfo() -> (u64, u64) {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo").unwrap_or_default())
}

pub fn parse_meminfo(s: &str) -> (u64, u64) {
    let get = |key: &str| {
        s.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|r| r.trim().trim_end_matches("kB").trim().parse().ok())
            .unwrap_or(0)
    };
    (get("MemTotal:"), get("MemAvailable:"))
}

#[cfg(unix)]
fn disk(p: &std::path::Path) -> (u64, u64) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else { return (0, 0) };
    // SAFETY: valid C string and out-pointer.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 {
            return (0, 0);
        }
        let f = s.f_frsize as u64;
        (s.f_blocks as u64 * f, s.f_bavail as u64 * f)
    }
}

#[cfg(not(unix))]
fn disk(_p: &std::path::Path) -> (u64, u64) {
    (0, 0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn meminfo() {
        let s = "MemTotal:        1048576 kB\nMemFree:  1 kB\nMemAvailable:     524288 kB\n";
        assert_eq!(super::parse_meminfo(s), (1048576, 524288));
        assert_eq!(super::parse_meminfo(""), (0, 0));
    }
}
