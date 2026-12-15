//! Windows detached daemon bootstrapping and shell-open helpers.

use std::ffi::OsStr;
use std::net::SocketAddr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, PROCESS_INFORMATION, STARTF_FORCEOFFFEEDBACK, STARTUPINFOW,
};
use windows_sys::Win32::UI::Shell::{
    ASSOCF_NONE, ASSOCSTR_COMMAND, AssocQueryStringW, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
    ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW, SW_SHOWNORMAL};

use crate::client::{DaemonHealth, DaemonHttpClient, ProbeStatus};
use crate::config::AppConfig;
use crate::win_sys::spawn_detached;

const SPAWN_READY_TIMEOUT: Duration = Duration::from_secs(5);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(15);

pub fn to_wide_nul(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain([0]).collect()
}

pub fn show_error_dialog(title: &str, msg: &str) {
    let title_w = to_wide_nul(title);
    let msg_w = to_wide_nul(msg);
    // SAFETY: NUL-terminated UTF-16 buffers passed to Win32 MessageBoxW.
    unsafe {
        MessageBoxW(null_mut(), msg_w.as_ptr(), title_w.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

/// Opens an `http://` or `https://` URL directly via the user's registered default browser
/// (`AssocQueryStringW` + `CreateProcessW(..., STARTF_FORCEOFFFEEDBACK)`) so the browser relay
/// process never triggers a second `AppStarting` cursor flicker after `anymount-app.exe`.
/// Falls back cleanly to `ShellExecuteExW` for non-HTTP targets (e.g. drive letters) or exotic
/// protocol handlers.
pub fn shell_open(target: &str) {
    if is_safe_http_url(target) && open_http_via_default_browser(target) {
        return;
    }
    shell_execute_sync(target);
}

fn is_safe_http_url(s: &str) -> bool {
    (s.starts_with("http://") || s.starts_with("https://"))
        && !s.bytes().any(|b| b <= 0x20 || b == b'"' || b == 0x7F)
}

fn format_browser_command(template: &str, url: &str) -> String {
    if template.contains("%1") {
        template.replacen("%1", url, 1)
    } else if template.contains("%L") {
        template.replacen("%L", url, 1)
    } else if template.contains("%l") {
        template.replacen("%l", url, 1)
    } else {
        format!("{template} {url}")
    }
}

fn query_http_open_command() -> Option<String> {
    let assoc_w = to_wide_nul("http");
    let verb_w = to_wide_nul("open");
    let mut len: u32 = 0;
    // SAFETY: Standard two-step AssocQueryStringW buffer-size query.
    let hr = unsafe {
        AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_COMMAND,
            assoc_w.as_ptr(),
            verb_w.as_ptr(),
            null_mut(),
            &mut len,
        )
    };
    if hr < 0 || len <= 1 {
        return None;
    }
    let mut buf = vec![0u16; len as usize];
    let hr = unsafe {
        AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_COMMAND,
            assoc_w.as_ptr(),
            verb_w.as_ptr(),
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    if hr < 0 {
        return None;
    }
    let nul_pos = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let cmd = String::from_utf16_lossy(&buf[..nul_pos]).trim().to_string();
    if cmd.is_empty() { None } else { Some(cmd) }
}

fn open_http_via_default_browser(url: &str) -> bool {
    let Some(template) = query_http_open_command() else {
        return false;
    };
    let cmdline = format_browser_command(&template, url);
    let mut cmdline_w: Vec<u16> = OsStr::new(&cmdline).encode_wide().chain([0]).collect();

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_FORCEOFFFEEDBACK;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    // SAFETY: Valid NUL-terminated mutable UTF-16 command line; handles closed immediately.
    let ok = unsafe {
        CreateProcessW(
            null(),
            cmdline_w.as_mut_ptr(),
            null(),
            null(),
            0,
            0,
            null(),
            null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return false;
    }
    unsafe {
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
        if !pi.hProcess.is_null() {
            CloseHandle(pi.hProcess);
        }
    }
    true
}

fn shell_execute_sync(target: &str) {
    let verb_w = to_wide_nul("open");
    let target_w = to_wide_nul(target);
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOASYNC;
    sei.lpVerb = verb_w.as_ptr();
    sei.lpFile = target_w.as_ptr();
    sei.nShow = SW_SHOWNORMAL;
    // SAFETY: `sei.cbSize` is initialized and UTF-16 buffers stay alive across the call.
    unsafe {
        ShellExecuteExW(&mut sei);
    }
}

/// Formats a clear user-facing error when another non-AnyMount process holds the target port.
pub fn format_port_conflict(addr: SocketAddr, pid: Option<u32>, detail: &str) -> String {
    match pid {
        Some(p) => format!(
            "Port {addr} is already in use by another process (PID {p}), not AnyMount.\n\nDetails: {detail}\n\nPass --addr <HOST:PORT> or set ANYMOUNT_ADDR to use a different port."
        ),
        None => format!(
            "Port {addr} is already in use by a non-AnyMount service.\n\nDetails: {detail}\n\nPass --addr <HOST:PORT> or set ANYMOUNT_ADDR to use a different port."
        ),
    }
}

/// Spawns the detached peer AnyMount daemon and waits until it passes strict `/api/v1/health`
/// verification (using read-only listener checks so we never hit Windows's closed-port SYN delay).
///
/// Caller should have already checked `client.probe()` to avoid duplicate probes and detect
/// third-party port conflicts before spawning.
pub fn spawn_and_wait_daemon(
    cfg: &AppConfig,
    client: &DaemonHttpClient,
) -> Result<DaemonHealth, String> {
    let exe = resolve_anymount_exe()?;
    let mut args = vec!["--addr".to_string(), cfg.addr.to_string()];
    if let Some(home) = &cfg.home {
        args.push("--home".to_string());
        args.push(home.to_string_lossy().into_owned());
    }
    args.push("daemon".to_string());
    args.push("--foreground".to_string());
    args.push("--detached".to_string());

    spawn_detached(&exe, &args)?;

    let deadline = Instant::now() + SPAWN_READY_TIMEOUT;
    let mut last_conflict: Option<(Option<u32>, String)> = None;
    while Instant::now() < deadline {
        match client.probe() {
            ProbeStatus::Ready(h) => return Ok(h),
            ProbeStatus::NotRunning => {
                thread::sleep(READY_POLL_INTERVAL);
            }
            ProbeStatus::PortInUseByOther { pid, detail } => {
                last_conflict = Some((pid, detail));
                thread::sleep(READY_POLL_INTERVAL);
            }
        }
    }

    if let Some((pid, detail)) = last_conflict {
        return Err(format_port_conflict(cfg.addr, pid, &detail));
    }
    Err(format!(
        "Timed out waiting for AnyMount daemon on {}.\nMake sure anymount.exe is next to anymount-app.exe.",
        cfg.addr
    ))
}

/// Probes the daemon once; starts it if absent, or fails fast if another process occupies the port.
pub fn ensure_daemon_running(
    cfg: &AppConfig,
    client: &DaemonHttpClient,
) -> Result<DaemonHealth, String> {
    match client.probe() {
        ProbeStatus::Ready(h) => Ok(h),
        ProbeStatus::PortInUseByOther { pid, detail } => {
            Err(format_port_conflict(cfg.addr, pid, &detail))
        }
        ProbeStatus::NotRunning => spawn_and_wait_daemon(cfg, client),
    }
}

fn resolve_anymount_exe() -> Result<PathBuf, String> {
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        let sibling = dir.join("anymount.exe");
        if sibling.is_file() {
            return Ok(sibling);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("anymount.exe");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err("Could not locate anymount.exe next to anymount-app.exe or on PATH.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_browser_open_commands_cleanly() {
        assert_eq!(
            format_browser_command(
                r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --single-argument %1"#,
                "http://127.0.0.1:17890/"
            ),
            r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --single-argument http://127.0.0.1:17890/"#
        );
        assert_eq!(
            format_browser_command(
                r#""C:\Program Files\Mozilla Firefox\firefox.exe" -osint -url "%1""#,
                "http://127.0.0.1:17890/"
            ),
            r#""C:\Program Files\Mozilla Firefox\firefox.exe" -osint -url "http://127.0.0.1:17890/""#
        );
        assert!(is_safe_http_url("http://127.0.0.1:17890/"));
        assert!(!is_safe_http_url("M:\\"));
        assert!(!is_safe_http_url("http://127.0.0.1/\"bad"));
    }
}
