//! Cumulative CPU, memory and physical network counters of this machine (the `system` request).
//! Field names and units match v3's `SystemSample`, so the caller maps them one to one.

use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as imp;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

#[cfg(any(windows, test))]
mod win_net;

/// Received and transmitted bytes, summed over physical interfaces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetCounters {
    pub rx: u64,
    pub tx: u64,
}

/// One sample. Counters are cumulative; the caller derives rates from two samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemSample {
    /// Milliseconds since the Unix epoch.
    pub at: u64,
    /// Minutes east of UTC of the local time zone (v3: `-Date#getTimezoneOffset()`).
    pub utc_offset: i32,
    /// Logical processors.
    pub cores: u32,
    /// Idle CPU time over all processors, in milliseconds.
    pub cpu_idle: u64,
    /// Total CPU time over all processors, in milliseconds.
    pub cpu_total: u64,
    /// Bytes.
    pub mem_total: u64,
    /// Bytes the system can hand out without swapping.
    pub mem_available: u64,
    /// `None` when the counters could not be read.
    pub net: Option<NetCounters>,
}

/// CPU time sums of all processors in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CpuTimes {
    pub cores: u32,
    pub idle: u64,
    pub total: u64,
}

/// Samples this machine. CPU and memory are required; the network degrades to `None`.
pub fn sample_system() -> Result<SystemSample, crate::Error> {
    let cpu = imp::cpu()?;
    let (mem_total, mem_available) = imp::memory()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let at = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
    Ok(SystemSample {
        at,
        utc_offset: imp::utc_offset(now.as_secs()),
        cores: cpu.cores,
        cpu_idle: cpu.idle,
        cpu_total: cpu.total,
        mem_total,
        mem_available,
        net: imp::net(),
    })
}

/// Loopback, containers, bridges and tunnels carry traffic that a physical interface also
/// counts (Linux and macOS interface names).
#[cfg(any(unix, test))]
fn physical(name: &str) -> bool {
    const VIRTUAL: [&str; 30] = [
        "lo",
        "veth",
        "docker",
        "br-",
        "virbr",
        "vnet",
        "vmnet",
        "vmenet",
        "tun",
        "tap",
        "utun",
        "wg",
        "tailscale",
        "zt",
        "cni",
        "flannel",
        "cali",
        "cilium",
        "kube",
        "lxc",
        "lxd",
        "podman",
        "gif",
        "stf",
        "bridge",
        "awdl",
        "llw",
        "anpi",
        "ipsec",
        "feth",
    ];
    let access_point = name
        .strip_prefix("ap")
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    !access_point && !VIRTUAL.iter().any(|prefix| name.starts_with(prefix))
}

/// Sums per-interface `(name, rx, tx)` counters of physical interfaces.
#[cfg(any(unix, test))]
fn sum_physical<'a>(rows: impl IntoIterator<Item = (&'a str, u64, u64)>) -> NetCounters {
    rows.into_iter().filter(|(name, _, _)| physical(name)).fold(
        NetCounters::default(),
        |total, (_, rx, tx)| NetCounters {
            rx: total.rx.saturating_add(rx),
            tx: total.tx.saturating_add(tx),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_interface_names_are_excluded() {
        for name in [
            "lo", "lo0", "veth1", "docker0", "br-1a2b", "virbr0", "tun0", "utun2", "wg0", "awdl0",
            "bridge0", "ap1",
        ] {
            assert!(!physical(name), "{name}");
        }
        for name in ["eth0", "enp3s0", "wlp2s0", "wlan0", "en0", "en1", "apple0"] {
            assert!(physical(name), "{name}");
        }
    }

    #[test]
    fn macos_link_rows_sum_physical_interfaces_only() {
        // The <Link#n> rows of `netstat -ibn` from v3's fixture: lo0, en0, en1, utun3.
        let rows = [
            ("lo0", 900_000, 900_000),
            ("en0", 300_000, 100_000),
            ("en1", 4000, 1000),
            ("utun3", 300_000, 100_000),
        ];
        assert_eq!(
            sum_physical(rows),
            NetCounters {
                rx: 304_000,
                tx: 101_000
            }
        );
    }

    #[test]
    fn this_machine_reports_sane_counters() {
        let sample = sample_system().unwrap();
        assert!(sample.cores > 0);
        assert!(sample.cpu_total >= sample.cpu_idle && sample.cpu_total > 0);
        assert!(
            sample.mem_total > 0
                && sample.mem_available > 0
                && sample.mem_available <= sample.mem_total
        );
        assert!((-14 * 60..=14 * 60).contains(&sample.utc_offset));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        assert!(u128::from(sample.at) <= now && now - u128::from(sample.at) < 60_000);
        if !cfg!(windows) {
            assert!(
                sample.net.is_some(),
                "POSIX always reports network counters"
            );
        }
        let later = sample_system().unwrap();
        assert!(
            later.cpu_total >= sample.cpu_total,
            "counters are cumulative"
        );
    }
}
