use super::{CpuTimes, NetCounters, sum_physical};
use crate::Error;
use std::fs;

/// Per-processor `cpuN user nice system idle iowait irq ...` lines of `/proc/stat`, summed the
/// way libuv's `uv_cpu_info` (Node's `os.cpus()`) does: user + nice + system + idle + irq, in
/// clock ticks times `1000 / ticks_per_second` (integer division, as libuv).
pub(crate) fn parse_proc_stat_cpu(text: &str, ticks_per_second: u64) -> Option<CpuTimes> {
    let multiplier = 1000 / ticks_per_second.max(1);
    let mut times = CpuTimes {
        cores: 0,
        idle: 0,
        total: 0,
    };
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next() else { continue };
        if !name
            .strip_prefix("cpu")
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let values: Vec<u64> = fields
            .take(6)
            .map_while(|value| value.parse().ok())
            .collect();
        let [user, nice, system, idle, _iowait, irq] = values[..] else {
            continue;
        };
        times.cores += 1;
        times.idle = times.idle.saturating_add(idle.saturating_mul(multiplier));
        let total = user
            .saturating_add(nice)
            .saturating_add(system)
            .saturating_add(idle)
            .saturating_add(irq);
        times.total = times.total.saturating_add(total.saturating_mul(multiplier));
    }
    (times.cores > 0).then_some(times)
}

/// `MemTotal` and `MemAvailable` of `/proc/meminfo` in bytes; kernels without `MemAvailable`
/// report `MemFree`, as libuv falls back to.
pub(crate) fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let field = |label: &str| {
        text.lines().find_map(|line| {
            let value = line.strip_prefix(label)?.strip_prefix(':')?.trim();
            let kib: u64 = value
                .strip_suffix("kB")
                .unwrap_or(value)
                .trim()
                .parse()
                .ok()?;
            kib.checked_mul(1024)
        })
    };
    let total = field("MemTotal").filter(|&total| total > 0)?;
    let available = field("MemAvailable").or_else(|| field("MemFree"))?;
    Some((total, available.min(total)))
}

/// `/proc/net/dev`: `name: rx_bytes rx_packets ... (8 receive fields) tx_bytes ...`.
pub(crate) fn parse_proc_net_dev(text: &str) -> NetCounters {
    sum_physical(text.lines().filter_map(|line| {
        let (name, rest) = line.split_once(':')?;
        let name = name.trim();
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if name.is_empty() || fields.len() < 9 {
            return None;
        }
        Some((name, fields[0].parse().ok()?, fields[8].parse().ok()?))
    }))
}

pub(super) fn cpu() -> Result<CpuTimes, Error> {
    parse_proc_stat_cpu(
        &fs::read_to_string("/proc/stat")?,
        crate::unix::clock_ticks(),
    )
    .ok_or(Error::Unavailable("/proc/stat CPU time"))
}

pub(super) fn memory() -> Result<(u64, u64), Error> {
    parse_meminfo(&fs::read_to_string("/proc/meminfo")?).ok_or(Error::Unavailable("/proc/meminfo"))
}

pub(super) fn net() -> Option<NetCounters> {
    Some(parse_proc_net_dev(
        &fs::read_to_string("/proc/net/dev").ok()?,
    ))
}

pub(super) fn utc_offset(seconds: u64) -> i32 {
    crate::unix::utc_offset_minutes(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_net_dev_sums_physical_interfaces_only() {
        let text = "Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 9000 10 0 0 0 0 0 0 9000 10 0 0 0 0 0 0
  eth0: 1000 5 0 0 0 0 0 0 200 3 0 0 0 0 0 0
wlp2s0: 500 5 0 0 0 0 0 0 50 3 0 0 0 0 0 0
docker0: 7000 5 0 0 0 0 0 0 7000 3 0 0 0 0 0 0
vethab12: 7000 5 0 0 0 0 0 0 7000 3 0 0 0 0 0 0
tailscale0: 7000 5 0 0 0 0 0 0 7000 3 0 0 0 0 0 0
";
        assert_eq!(parse_proc_net_dev(text), NetCounters { rx: 1500, tx: 250 });
        assert_eq!(parse_proc_net_dev(""), NetCounters::default());
        assert_eq!(
            parse_proc_net_dev("eth0: 1 2 3\neth1: x 0 0 0 0 0 0 0 5 0\n"),
            NetCounters::default(),
            "short or non-numeric rows"
        );
        // 64-bit counters keep full precision.
        let big = format!("eth0: {} 0 0 0 0 0 0 0 1 0\n", u64::MAX - 1);
        assert_eq!(parse_proc_net_dev(&big).rx, u64::MAX - 1);
    }

    #[test]
    fn proc_stat_cpu_lines_sum_like_os_cpus() {
        let text = "cpu  50 0 30 900 7 1 2 0 0 0\ncpu0 10 1 5 100 3 1 9 9 0 0\ncpu1 20 0 10 200 4 0 0 0 0 0\nintr 1 2\nbtime 1700000000\n";
        let times = parse_proc_stat_cpu(text, 100).unwrap();
        assert_eq!(times.cores, 2, "the aggregate cpu line is not a core");
        assert_eq!(times.idle, (100 + 200) * 10);
        assert_eq!(
            times.total,
            (10 + 1 + 5 + 100 + 1 + 20 + 10 + 200) * 10,
            "iowait, softirq and steal are left out"
        );
        assert_eq!(parse_proc_stat_cpu("cpu  1 2 3 4\n", 100), None);
        assert_eq!(parse_proc_stat_cpu("cpu0 1 2 x 4 5 6\n", 100), None);
    }

    #[test]
    fn meminfo_reports_bytes_and_falls_back_to_mem_free() {
        let text = "MemTotal:       16000000 kB\nMemFree:         1000000 kB\nMemAvailable:    8000000 kB\n";
        assert_eq!(
            parse_meminfo(text),
            Some((16_000_000 * 1024, 8_000_000 * 1024))
        );
        assert_eq!(
            parse_meminfo("MemTotal: 2048 kB\nMemFree: 1024 kB\n"),
            Some((2048 * 1024, 1024 * 1024))
        );
        assert_eq!(parse_meminfo("MemFree: 1024 kB\n"), None);
        assert_eq!(parse_meminfo("MemTotalX: 1 kB\nMemTotal: x kB\n"), None);
    }
}
