//! Pure `windows-sys` low-level helpers shared by `anymount-app` and `anymount-cli`:
//! - Read-only kernel TCP listener lookup (`GetExtendedTcpTable`, < 0.3ms, bypasses Windows's
//!   ~2.2s closed-port loopback SYN retry delay).
//! - Detached no-window process spawning with `bInheritHandles = FALSE` and
//!   `STARTF_FORCEOFFFEEDBACK`.

use std::ffi::OsStr;
use std::net::{IpAddr, SocketAddr};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, GetLastError, NO_ERROR,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID,
    MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW, DETACHED_PROCESS,
    PROCESS_INFORMATION, STARTF_FORCEOFFFEEDBACK, STARTUPINFOW,
};

/// Returns `Some(owning_pid)` if a local socket is listening on `addr` (or wildcard `0.0.0.0`/`::`
/// on the same port), or `None` without touching sockets.
pub fn find_listening_pid(addr: SocketAddr) -> Option<u32> {
    let af = match addr.ip() {
        IpAddr::V4(_) => AF_INET as u32,
        IpAddr::V6(_) => AF_INET6 as u32,
    };
    let buf = query_tcp_table(af)?;
    let byte_len = buf.len() * 4;
    let base = buf.as_ptr() as *const u8;
    if byte_len < std::mem::size_of::<u32>() {
        return None;
    }
    // SAFETY: `buf` has at least 4 bytes and was filled by GetExtendedTcpTable.
    let count = unsafe { std::ptr::read_unaligned(base.cast::<u32>()) } as usize;

    match addr.ip() {
        IpAddr::V4(v4) => {
            let target = u32::from_ne_bytes(v4.octets());
            let table_off = std::mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table);
            let row_size = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
            let max_rows = byte_len.saturating_sub(table_off) / row_size;
            for i in 0..count.min(max_rows) {
                // SAFETY: Index is strictly bounded by `max_rows`.
                let row = unsafe {
                    std::ptr::read_unaligned(
                        base.add(table_off + i * row_size)
                            .cast::<MIB_TCPROW_OWNER_PID>(),
                    )
                };
                if u16::from_be(row.dwLocalPort as u16) == addr.port()
                    && (row.dwLocalAddr == target || row.dwLocalAddr == 0)
                {
                    return Some(row.dwOwningPid);
                }
            }
        }
        IpAddr::V6(v6) => {
            let target = v6.octets();
            let any_v6 = [0u8; 16];
            let table_off = std::mem::offset_of!(MIB_TCP6TABLE_OWNER_PID, table);
            let row_size = std::mem::size_of::<MIB_TCP6ROW_OWNER_PID>();
            let max_rows = byte_len.saturating_sub(table_off) / row_size;
            for i in 0..count.min(max_rows) {
                // SAFETY: Index is strictly bounded by `max_rows`.
                let row = unsafe {
                    std::ptr::read_unaligned(
                        base.add(table_off + i * row_size)
                            .cast::<MIB_TCP6ROW_OWNER_PID>(),
                    )
                };
                if u16::from_be(row.dwLocalPort as u16) == addr.port()
                    && (row.ucLocalAddr == target || row.ucLocalAddr == any_v6)
                {
                    return Some(row.dwOwningPid);
                }
            }
        }
    }
    None
}

fn query_tcp_table(af: u32) -> Option<Vec<u32>> {
    let mut bytes_needed: u32 = 0;
    // SAFETY: Sizing query with null buffer per MSDN GetExtendedTcpTable contract.
    let mut rc = unsafe {
        GetExtendedTcpTable(
            null_mut(),
            &mut bytes_needed,
            0,
            af,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if rc != ERROR_INSUFFICIENT_BUFFER && rc != NO_ERROR {
        return None;
    }
    for _ in 0..3 {
        let len_u32 = (bytes_needed as usize).div_ceil(4).max(16);
        let mut buf: Vec<u32> = vec![0u32; len_u32];
        let mut size = (buf.len() * 4) as u32;
        // SAFETY: `buf` is 4-byte aligned and `size` matches its exact byte capacity.
        rc = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr().cast(),
                &mut size,
                0,
                af,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if rc == NO_ERROR {
            return Some(buf);
        }
        if rc != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
        bytes_needed = size;
    }
    None
}

/// Spawns `exe` detached with no console window, `bInheritHandles = FALSE` (so pipe handles from
/// parent shells/tests are never inherited), and `STARTF_FORCEOFFFEEDBACK` (so headless daemons
/// never trigger Windows's `AppStarting` busy cursor).
pub fn spawn_detached(exe: &Path, args: &[String]) -> Result<(), String> {
    let mut cmdline = quote_win32_arg(&exe.to_string_lossy());
    for a in args {
        cmdline.push(' ');
        cmdline.push_str(&quote_win32_arg(a));
    }
    let mut cmdline_w: Vec<u16> = OsStr::new(&cmdline).encode_wide().chain([0]).collect();
    let app_w: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_FORCEOFFFEEDBACK;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
    // SAFETY: Valid NUL-terminated UTF-16 buffers, bInheritHandles = FALSE, handles closed immediately.
    let ok = unsafe {
        CreateProcessW(
            app_w.as_ptr(),
            cmdline_w.as_mut_ptr(),
            null(),
            null(),
            0,
            flags,
            null(),
            null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        return Err(format!(
            "failed to spawn detached {} (Win32 error {code})",
            exe.display()
        ));
    }
    unsafe {
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
        if !pi.hProcess.is_null() {
            CloseHandle(pi.hProcess);
        }
    }
    Ok(())
}

fn quote_win32_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"')) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    #[test]
    fn read_only_tcp_table_detects_listening_and_closed_ports_instantly() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let addr = listener.local_addr().unwrap();

        assert_eq!(find_listening_pid(addr), Some(std::process::id()));

        drop(listener);
        let t0 = Instant::now();
        let after = find_listening_pid(addr);
        let elapsed = t0.elapsed();
        assert_eq!(after, None);
        assert!(
            elapsed < Duration::from_millis(100),
            "read-only listener probe should be sub-millisecond, got {elapsed:?}"
        );
    }
}
