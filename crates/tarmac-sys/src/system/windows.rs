//! Windows counters: GetSystemTimes, GlobalMemoryStatusEx, GetIfTable2 and the time zone bias.
//! Pending verification on a real Windows machine: this file is only written against the
//! windows-sys declarations, never compiled on the author's host.
#![allow(unsafe_code)]

use super::win_net::{FLAG_FILTER_INTERFACE, FLAG_HARDWARE_INTERFACE, NetInterface, sum};
use super::{CpuTimes, NetCounters};
use crate::Error;
use std::mem::{size_of, zeroed};
use std::ptr;
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2,
};
use windows_sys::Win32::System::SystemInformation::{
    GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};
use windows_sys::Win32::System::Threading::GetSystemTimes;
use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

const TIME_ZONE_ID_STANDARD: u32 = 1;
const TIME_ZONE_ID_DAYLIGHT: u32 = 2;

fn milliseconds(time: FILETIME) -> u64 {
    ((u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)) / 10_000
}

pub(super) fn cpu() -> Result<CpuTimes, Error> {
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut idle, mut kernel, mut user) = (zero, zero, zero);
    // SAFETY: three live FILETIME outputs.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: SYSTEM_INFO is a plain C struct; all-zero is a valid value.
    let mut info: SYSTEM_INFO = unsafe { zeroed() };
    // SAFETY: `info` is a live SYSTEM_INFO output.
    unsafe { GetSystemInfo(&mut info) };
    // Kernel time includes idle time; both sum over all processors.
    Ok(CpuTimes {
        cores: info.dwNumberOfProcessors.max(1),
        idle: milliseconds(idle),
        total: milliseconds(kernel).saturating_add(milliseconds(user)),
    })
}

pub(super) fn memory() -> Result<(u64, u64), Error> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is a live MEMORYSTATUSEX whose dwLength is set.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((status.ullTotalPhys, status.ullAvailPhys))
}

pub(super) fn net() -> Option<NetCounters> {
    let mut table: *mut MIB_IF_TABLE2 = ptr::null_mut();
    // SAFETY: `table` is a live output pointer; on success it owns a table freed below.
    if unsafe { GetIfTable2(&mut table) } != 0 {
        return None;
    }
    if table.is_null() {
        return Some(NetCounters::default());
    }
    // SAFETY: GetIfTable2 succeeded, so `table` points to NumEntries rows that stay valid until
    // FreeMibTable.
    let items: Vec<NetInterface> = unsafe {
        // The rows extend past the declared one-element array, so the pointer comes from the
        // field's raw address rather than a reference to it.
        let first = (&raw const (*table).Table).cast::<MIB_IF_ROW2>();
        let rows = std::slice::from_raw_parts(first, (*table).NumEntries as usize);
        rows.iter()
            .map(|row| {
                let flags = row.InterfaceAndOperStatusFlags._bitfield;
                NetInterface {
                    hardware: flags & FLAG_HARDWARE_INTERFACE != 0,
                    filter: flags & FLAG_FILTER_INTERFACE != 0,
                    kind: row.Type,
                    alias: text(&row.Alias),
                    description: text(&row.Description),
                    in_octets: row.InOctets,
                    out_octets: row.OutOctets,
                }
            })
            .collect()
    };
    // SAFETY: the table came from GetIfTable2 and is freed exactly once.
    unsafe { FreeMibTable(table.cast()) };
    Some(sum(items))
}

fn text(units: &[u16]) -> String {
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

pub(super) fn utc_offset(_seconds: u64) -> i32 {
    // SAFETY: TIME_ZONE_INFORMATION is a plain C struct; all-zero is a valid value.
    let mut zone: TIME_ZONE_INFORMATION = unsafe { zeroed() };
    // SAFETY: `zone` is a live TIME_ZONE_INFORMATION output.
    let id = unsafe { GetTimeZoneInformation(&mut zone) };
    // Bias is minutes west of UTC.
    let bias = match id {
        TIME_ZONE_ID_STANDARD => zone.Bias + zone.StandardBias,
        TIME_ZONE_ID_DAYLIGHT => zone.Bias + zone.DaylightBias,
        _ => zone.Bias,
    };
    -bias
}
