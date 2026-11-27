//! Small POSIX helpers shared by several modules.
#![allow(unsafe_code)]

use std::sync::OnceLock;

pub(crate) fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// `sysconf(_SC_CLK_TCK)`, or 100 when it cannot be read.
pub(crate) fn clock_ticks() -> u64 {
    static TICKS: OnceLock<u64> = OnceLock::new();
    *TICKS.get_or_init(|| {
        // SAFETY: sysconf only reads a configuration value.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        u64::try_from(ticks)
            .ok()
            .filter(|&ticks| ticks > 0)
            .unwrap_or(100)
    })
}

/// Minutes east of UTC of the local time zone at `seconds` since the Unix epoch.
pub(crate) fn utc_offset_minutes(seconds: u64) -> i32 {
    let Ok(time) = libc::time_t::try_from(seconds) else {
        return 0;
    };
    // SAFETY: an all-zero `tm` is a valid value of this plain C struct.
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers refer to live, properly aligned values for the duration of the call.
    let converted = unsafe { libc::localtime_r(&time, &mut local) };
    if converted.is_null() {
        return 0;
    }
    i32::try_from(local.tm_gmtoff / 60).unwrap_or(0)
}
