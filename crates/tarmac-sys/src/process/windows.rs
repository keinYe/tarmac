//! Windows process table: a Toolhelp32 snapshot, `NtQueryInformationProcess` for command lines
//! and the target's PEB for working directories. Pending verification on a real Windows machine:
//! this file is only written against the windows-sys declarations, never compiled on the
//! author's host.
#![allow(unsafe_code)]

use super::win_rules::{
    RawProcess, filetime_to_unix_ms, normalize_details, normalize_snapshot, parse_command_line,
    unicode_string_in, utf16_le,
};
use super::{ProcessDetails, ProcessEntry};
use std::ffi::c_void;
use std::io;
use std::mem::{size_of, size_of_val, zeroed};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::ptr;
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_FILES, FILETIME, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, IsWow64Process, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, PROCESS_VM_READ,
    QueryFullProcessImageNameW, TerminateProcess,
};

// The PEB offsets below are the 64-bit layout.
const _: () = assert!(size_of::<usize>() == 8);
const PEB_PROCESS_PARAMETERS: usize = 0x20;
/// RTL_USER_PROCESS_PARAMETERS.CurrentDirectory.DosPath, a UNICODE_STRING.
const PARAMS_CURRENT_DIR: usize = 0x38;
const MAX_LONG_PATH: usize = 32768;

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value and closed exactly once.
        unsafe { CloseHandle(self.0) };
    }
}

fn open(pid: u32, access: u32) -> Option<Handle> {
    // SAFETY: OpenProcess takes no pointers; failure returns null.
    let handle = unsafe { OpenProcess(access, 0, pid) };
    (!handle.is_null()).then_some(Handle(handle))
}

fn utf16_until_nul(units: &[u16]) -> String {
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

pub(super) fn snapshot() -> io::Result<Vec<ProcessEntry>> {
    // SAFETY: CreateToolhelp32Snapshot takes no pointers.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Handle(snapshot);
    // SAFETY: PROCESSENTRY32W is a plain C struct; all-zero is a valid value.
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    let mut raw = Vec::new();
    // SAFETY: `entry` is a live PROCESSENTRY32W whose dwSize is set.
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
    while more {
        raw.push(RawProcess {
            pid: entry.th32ProcessID,
            ppid: entry.th32ParentProcessID,
            name: utf16_until_nul(&entry.szExeFile),
            started_at: started_at(entry.th32ProcessID).unwrap_or(0),
        });
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
    }
    // SAFETY: GetLastError takes no arguments.
    let error = unsafe { GetLastError() };
    if error != ERROR_NO_MORE_FILES {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    Ok(normalize_snapshot(raw))
}

/// Part of a process's identity: parent links that point to a reused PID are dropped by it.
pub(super) fn started_at(pid: u32) -> Option<u64> {
    let handle = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut creation, mut exit, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: four live FILETIME outputs.
    let ok = unsafe { GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    filetime_to_unix_ms(
        (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime),
    )
}

fn image_path(handle: &Handle) -> Option<String> {
    let mut buffer = vec![0u16; MAX_LONG_PATH];
    let mut size = buffer.len() as u32;
    // SAFETY: the buffer holds `size` writable UTF-16 units.
    let ok = unsafe {
        QueryFullProcessImageNameW(handle.0, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut size)
    };
    (ok != 0).then(|| String::from_utf16_lossy(&buffer[..(size as usize).min(buffer.len())]))
}

/// Needs only limited query access (Windows 8.1 and later).
fn command_line(handle: &Handle) -> Option<Vec<String>> {
    let mut size = 0u32;
    // SAFETY: a null buffer of length 0 only reports the needed size.
    let _ = unsafe {
        NtQueryInformationProcess(
            handle.0,
            ProcessCommandLineInformation,
            ptr::null_mut(),
            0,
            &mut size,
        )
    };
    if !(16..=1 << 20).contains(&size) {
        return None;
    }
    // u64 storage keeps the UNICODE_STRING header 8-byte aligned.
    let mut words = vec![0u64; (size as usize).div_ceil(8)];
    // SAFETY: the buffer holds at least `size` writable bytes.
    let status = unsafe {
        NtQueryInformationProcess(
            handle.0,
            ProcessCommandLineInformation,
            words.as_mut_ptr().cast::<c_void>(),
            size,
            &mut size,
        )
    };
    if status < 0 {
        return None;
    }
    // The reply's text pointer points into the same allocation.
    let base = words.as_ptr() as u64;
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
    let text = utf16_until_nul(&unicode_string_in(&bytes, base)?);
    Some(parse_command_line(&text)).filter(|argv| !argv.is_empty())
}

fn read(handle: &Handle, address: usize, buffer: &mut [u8]) -> Option<()> {
    if address == 0 || buffer.is_empty() {
        return None;
    }
    let mut done = 0usize;
    // SAFETY: the local buffer holds `buffer.len()` writable bytes; the remote address is only
    // dereferenced by the kernel, which validates it against the target's address space.
    let ok = unsafe {
        ReadProcessMemory(
            handle.0,
            ptr::without_provenance(address),
            buffer.as_mut_ptr().cast::<c_void>(),
            buffer.len(),
            &mut done,
        )
    };
    (ok != 0 && done == buffer.len()).then_some(())
}

fn read_pointer(handle: &Handle, address: usize) -> Option<usize> {
    let mut raw = [0u8; 8];
    read(handle, address, &mut raw)?;
    Some(usize::from_le_bytes(raw)).filter(|&value| value != 0)
}

/// Reads the PEB of a same-user, 64-bit process. Other processes return `None`.
fn current_directory(pid: u32) -> Option<String> {
    let handle = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
    let mut wow64 = 0;
    // SAFETY: `wow64` is a live BOOL output.
    if unsafe { IsWow64Process(handle.0, &mut wow64) } == 0 || wow64 != 0 {
        return None;
    }
    // PROCESS_BASIC_INFORMATION: ExitStatus, PebBaseAddress, AffinityMask, BasePriority,
    // UniqueProcessId, InheritedFromUniqueProcessId; each occupies 8 bytes on x64.
    let mut basic = [0usize; 6];
    // SAFETY: the buffer holds `size_of_val(&basic)` writable bytes.
    let status = unsafe {
        NtQueryInformationProcess(
            handle.0,
            ProcessBasicInformation,
            basic.as_mut_ptr().cast::<c_void>(),
            size_of_val(&basic) as u32,
            ptr::null_mut(),
        )
    };
    if status < 0 {
        return None;
    }
    let params = read_pointer(&handle, basic[1].checked_add(PEB_PROCESS_PARAMETERS)?)?;
    let mut header = [0u8; 16];
    read(
        &handle,
        params.checked_add(PARAMS_CURRENT_DIR)?,
        &mut header,
    )?;
    let length = usize::from(u16::from_le_bytes([header[0], header[1]]));
    let address = usize::from_le_bytes(header[8..16].try_into().ok()?);
    if length == 0 || length % 2 != 0 || length > 2 * MAX_LONG_PATH {
        return None;
    }
    let mut raw = vec![0u8; length];
    read(&handle, address, &mut raw)?;
    Some(utf16_until_nul(&utf16_le(&raw)))
}

pub(super) fn details(pid: u32) -> ProcessDetails {
    let (argv, executable) = match open(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
        Some(handle) => (command_line(&handle), image_path(&handle)),
        None => (None, None),
    };
    normalize_details(argv, current_directory(pid), executable)
}

pub(super) fn foreground_still_active(_root_pid: u32, _pid: u32) -> bool {
    false
}

pub(super) fn open_files_matching(_pid: u32, _matches: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    Vec::new()
}

fn terminate_pid(pid: u32) {
    if pid <= 4 {
        return;
    }
    if let Some(handle) = open(pid, PROCESS_TERMINATE) {
        // SAFETY: `handle` is an owned PROCESS_TERMINATE handle.
        unsafe {
            TerminateProcess(handle.0, 1);
        }
    }
}

pub(super) fn kill_tree(pid: u32) {
    if pid <= 4 {
        return;
    }
    if let Ok(table) = super::ProcessTable::snapshot() {
        for descendant in table.descendants(pid).into_iter().rev() {
            terminate_pid(descendant.pid);
        }
        terminate_pid(pid);
        return;
    }
    let mut cmd = super::background_command("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

pub(super) fn hook_ancestor(_matches: impl Fn(&ProcessEntry) -> bool) -> Option<u32> {
    None
}

pub(super) fn spawn_detached(
    program: &Path,
    args: &[&str],
    cwd: &Path,
    env: &[(String, String)],
) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    command.spawn().map(|_| ())
}
