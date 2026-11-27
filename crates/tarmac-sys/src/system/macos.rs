//! macOS counters: host_processor_info, host_statistics64, sysctl. Pending verification on a real
//! Mac: this file is only written against the libc declarations, never compiled on the author's
//! host.
#![allow(unsafe_code)]
// libc marks the Mach host calls deprecated in favor of the mach2 crate, which is not a dependency.
#![allow(deprecated)]

use super::{CpuTimes, NetCounters, sum_physical};
use crate::Error;
use libc::{c_int, c_void};
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr;

fn unavailable(what: &'static str) -> Error {
    Error::Unavailable(what)
}

/// Per-processor ticks summed like libuv's `uv_cpu_info`: user + nice + system + idle, in ticks
/// times `1000 / ticks_per_second`. Per-processor 32-bit counters wrap far later than the host
/// aggregate would.
pub(super) fn cpu() -> Result<CpuTimes, Error> {
    let mut count: libc::natural_t = 0;
    let mut info: libc::processor_info_array_t = ptr::null_mut();
    let mut length: libc::mach_msg_type_number_t = 0;
    // SAFETY: all three outputs are live; on success the kernel hands over an array freed below.
    let status = unsafe {
        libc::host_processor_info(
            libc::mach_host_self(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut count,
            &mut info,
            &mut length,
        )
    };
    if status != libc::KERN_SUCCESS || info.is_null() {
        return Err(unavailable("host_processor_info"));
    }
    let states = libc::CPU_STATE_MAX as usize;
    let cores = (count as usize).min(length as usize / states);
    // SAFETY: the array holds `length` integers, of which `cores * states` are read.
    let ticks = unsafe { std::slice::from_raw_parts(info, cores * states) };
    let multiplier = 1000 / crate::unix::clock_ticks().max(1);
    let mut times = CpuTimes {
        cores: 0,
        idle: 0,
        total: 0,
    };
    for core in ticks.chunks_exact(states) {
        let tick = |state: c_int| u64::from(core[state as usize] as u32) * multiplier;
        let idle = tick(libc::CPU_STATE_IDLE);
        times.cores += 1;
        times.idle += idle;
        times.total += tick(libc::CPU_STATE_USER)
            + tick(libc::CPU_STATE_NICE)
            + tick(libc::CPU_STATE_SYSTEM)
            + idle;
    }
    // SAFETY: the array was allocated by the kernel in this task for `length` integers.
    unsafe {
        libc::vm_deallocate(
            libc::mach_task_self(),
            info as libc::vm_address_t,
            length as usize * size_of::<libc::integer_t>(),
        );
    }
    if times.cores == 0 {
        return Err(unavailable("host_processor_info"));
    }
    Ok(times)
}

fn sysctl_u64(mib: &mut [c_int]) -> Option<u64> {
    let mut value: u64 = 0;
    let mut size = size_of::<u64>();
    // SAFETY: `value` is a live u64 and `size` holds its size.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            ptr::from_mut(&mut value).cast::<c_void>(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size == size_of::<u64>()).then_some(value)
}

/// Total memory, and free + inactive + speculative pages, which the system hands out on demand
/// (how Activity Monitor and v3's `vm_stat` reading count available memory).
pub(super) fn memory() -> Result<(u64, u64), Error> {
    let total = sysctl_u64(&mut [libc::CTL_HW, libc::HW_MEMSIZE])
        .ok_or_else(|| unavailable("hw.memsize"))?;
    // SAFETY: vm_statistics64 is a plain C struct; all-zero is a valid value.
    let mut vm: libc::vm_statistics64 = unsafe { zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `vm` is a live vm_statistics64 and `count` its size in integers.
    let status = unsafe {
        libc::host_statistics64(
            libc::mach_host_self(),
            libc::HOST_VM_INFO64,
            ptr::from_mut(&mut vm).cast::<libc::integer_t>(),
            &mut count,
        )
    };
    if status != libc::KERN_SUCCESS {
        return Err(unavailable("host_statistics64"));
    }
    // SAFETY: sysconf only reads a configuration value.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .map_err(|_| io::Error::last_os_error())?;
    let pages =
        u64::from(vm.free_count) + u64::from(vm.inactive_count) + u64::from(vm.speculative_count);
    Ok((total, (pages * page).min(total)))
}

/// 64-bit per-interface byte counters from `NET_RT_IFLIST2` (what `netstat -ibn` prints on its
/// `<Link#n>` rows).
pub(super) fn net() -> Option<NetCounters> {
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    let mut size = 0usize;
    // SAFETY: a null buffer asks only for the needed size.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            ptr::null_mut(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    // Room for interfaces added between the two calls.
    let mut buffer = vec![0u8; size + size / 4 + 1024];
    let mut size = buffer.len();
    // SAFETY: the buffer holds `size` writable bytes.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buffer.as_mut_ptr().cast::<c_void>(),
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let buffer = &buffer[..size.min(buffer.len())];
    let mut rows = Vec::new();
    let mut offset = 0;
    let header = size_of::<libc::if_msghdr2>();
    while offset + 4 <= buffer.len() {
        let length = usize::from(u16::from_ne_bytes([buffer[offset], buffer[offset + 1]]));
        if length == 0 || offset + length > buffer.len() {
            break;
        }
        let message = &buffer[offset..offset + length];
        offset += length;
        if i32::from(message[3]) != libc::RTM_IFINFO2
            || message.len() < header + size_of::<libc::sockaddr_dl>()
        {
            continue;
        }
        // SAFETY: `message` holds at least one if_msghdr2 and one sockaddr_dl; both are read
        // unaligned into local copies.
        let (info, link) = unsafe {
            (
                ptr::read_unaligned(message.as_ptr().cast::<libc::if_msghdr2>()),
                ptr::read_unaligned(message[header..].as_ptr().cast::<libc::sockaddr_dl>()),
            )
        };
        // The interface name is the first `sdl_nlen` bytes of sdl_data, which may run past the
        // declared 12-byte array into the rest of the message.
        let name_start = header + std::mem::offset_of!(libc::sockaddr_dl, sdl_data);
        let Some(name) = message.get(name_start..name_start + usize::from(link.sdl_nlen)) else {
            continue;
        };
        let name = String::from_utf8_lossy(name).into_owned();
        let data = info.ifm_data;
        rows.push((name, data.ifi_ibytes, data.ifi_obytes));
    }
    Some(sum_physical(
        rows.iter().map(|(name, rx, tx)| (name.as_str(), *rx, *tx)),
    ))
}

pub(super) fn utc_offset(seconds: u64) -> i32 {
    crate::unix::utc_offset_minutes(seconds)
}
