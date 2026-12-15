//! Pure Win32 system tray UI loop (`Shell_NotifyIconW` + `CreatePopupMenu`), zero GUI framework.

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HMODULE, HWND, LPARAM, LRESULT,
    POINT, WPARAM,
};
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT,
    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, HICON, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW,
    SM_CXSMICON, SM_CYSMICON, SetForegroundWindow, SetMenuDefaultItem, SetWindowLongPtrW,
    TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx,
    TranslateMessage, WM_APP, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
    WM_RBUTTONUP, WNDCLASSW,
};

use crate::client::{DaemonHttpClient, DaemonSnapshot, ProbeStatus};
use crate::config::AppConfig;
use crate::win_proc::{
    ensure_daemon_running, format_port_conflict, shell_open, show_error_dialog,
    spawn_and_wait_daemon, to_wide_nul,
};

const TRAY_UID: u32 = 1;
const ICON_RES_ONLINE: u16 = 1;
const ICON_RES_OFFLINE: u16 = 2;
/// `NIN_KEYSELECT = NIN_SELECT | NINF_KEY (0x1)` from Win32 `shellapi.h`.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_STATUS_UPDATED: u32 = WM_APP + 2;
const WM_SHOW_ERROR: u32 = WM_APP + 3;
const WM_REQUEST_QUIT: u32 = WM_APP + 4;

const CMD_OPEN_WEBUI: u32 = 1001;
const CMD_START_DAEMON: u32 = 1002;
const CMD_STOP_DAEMON: u32 = 1003;
const CMD_STOP_ALL: u32 = 1004;
const CMD_STOP_AND_EXIT: u32 = 1005;
const CMD_EXIT_TRAY_ONLY: u32 = 1006;
const CMD_MOUNT_BASE: u32 = 2000;

const POLL_INTERVAL: Duration = Duration::from_millis(2500);

struct SharedState {
    cfg: AppConfig,
    client: DaemonHttpClient,
    snapshot: Mutex<DaemonSnapshot>,
    pending_error: Mutex<Option<String>>,
    nudge: (Mutex<u64>, Condvar),
    stopping: AtomicBool,
}

impl SharedState {
    fn nudge_poll(&self) {
        let (lock, cv) = &self.nudge;
        let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        cv.notify_all();
    }

    fn post_error(&self, hwnd: usize, msg: String) {
        {
            let mut slot = self.pending_error.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(msg);
        }
        // SAFETY: hwnd stays valid until WM_DESTROY finishes; posting custom app message is thread-safe.
        unsafe {
            PostMessageW(hwnd as HWND, WM_SHOW_ERROR, 0, 0);
        }
    }
}

struct WindowCtx {
    shared: Arc<SharedState>,
    taskbar_created_msg: u32,
    icon_online: HICON,
    icon_offline: HICON,
    menu_open: bool,
}

struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Valid handle returned by CreateMutexW.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct ComGuard(bool);

impl ComGuard {
    fn init_sta() -> Self {
        // SAFETY: Initializes single-threaded apartment COM on the UI thread for ShellExecuteExW.
        let hr = unsafe {
            CoInitializeEx(
                null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        Self(hr >= 0)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Paired with successful CoInitializeEx on the same thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub fn run(cfg: AppConfig) {
    let _com_guard = ComGuard::init_sta();
    let mutex_w = to_wide_nul(&cfg.mutex_name());
    // SAFETY: Valid NUL-terminated UTF-16 mutex name.
    let mutex_handle = unsafe { CreateMutexW(null(), 0, mutex_w.as_ptr()) };
    if !mutex_handle.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(mutex_handle);
        }
        // Second double-click on anymount-app.exe: bring up WebUI instead of spawning a duplicate tray icon.
        if cfg.open_on_start {
            shell_open(&cfg.webui_url());
        }
        return;
    }
    let _instance_guard = SingleInstanceGuard(mutex_handle);

    let client = DaemonHttpClient::new(cfg.addr);
    let shared = Arc::new(SharedState {
        cfg: cfg.clone(),
        client,
        snapshot: Mutex::new(DaemonSnapshot::default()),
        pending_error: Mutex::new(None),
        nudge: (Mutex::new(0), Condvar::new()),
        stopping: AtomicBool::new(false),
    });

    // SAFETY: Standard Win32 window registration & invisible top-level window creation.
    // Note: Do NOT use HWND_MESSAGE; message-only windows do not receive TaskbarCreated broadcasts.
    let hinstance = unsafe { GetModuleHandleW(null()) };

    // Load DPI-appropriate multi-resolution online/offline icons embedded via build.rs.
    let icon_online = load_embedded_icon(hinstance, ICON_RES_ONLINE);
    let icon_offline = load_embedded_icon(hinstance, ICON_RES_OFFLINE);
    let class_name = to_wide_nul("AnyMountAppWindowClass");
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: icon_online,
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name.as_ptr(),
    };
    unsafe {
        RegisterClassW(&wc);
    }

    let taskbar_msg_name = to_wide_nul("TaskbarCreated");
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            to_wide_nul("AnyMount").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        destroy_icons(icon_online, icon_offline);
        show_error_dialog("AnyMount", "Failed to initialize Windows tray host window.");
        return;
    }

    let ctx_box = Box::new(WindowCtx {
        shared: Arc::clone(&shared),
        taskbar_created_msg,
        icon_online,
        icon_offline,
        menu_open: false,
    });
    let ctx_ptr = Box::into_raw(ctx_box);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
    }

    // Bootstrap on the main thread BEFORE entering GetMessageW so:
    // 1. Windows keeps the AppStarting busy cursor active cleanly until the browser is launched
    //    (instead of dropping it at ~5ms while a background thread is still starting the daemon).
    // 2. Read-only GetExtendedTcpTable + HTTP-before-bootstrap keeps this path ~1ms warm / ~100ms cold.
    let initial_health = match client.probe() {
        ProbeStatus::Ready(h) => Some(h),
        ProbeStatus::PortInUseByOther { pid, detail } => {
            show_error_dialog("AnyMount", &format_port_conflict(cfg.addr, pid, &detail));
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DestroyWindow(hwnd);
            }
            let ctx = unsafe { Box::from_raw(ctx_ptr) };
            destroy_icons(ctx.icon_online, ctx.icon_offline);
            return;
        }
        ProbeStatus::NotRunning => {
            if cfg.autostart_daemon {
                match spawn_and_wait_daemon(&cfg, &client) {
                    Ok(h) => Some(h),
                    Err(e) => {
                        show_error_dialog("AnyMount", &e);
                        None
                    }
                }
            } else {
                None
            }
        }
    };

    if let Some(h) = initial_health {
        {
            let mut slot = shared.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            slot.online = true;
            slot.version = Some(h.version);
        }
        if cfg.open_on_start {
            // Launch browser synchronously (SEE_MASK_NOASYNC) BEFORE adding tray icon / entering
            // GetMessageW so Explorer's AppStarting cursor transitions seamlessly into the browser.
            shell_open(&cfg.webui_url());
        }
        add_tray_icon(
            hwnd,
            icon_online,
            &format!("AnyMount ({}) · Running", cfg.addr),
        );
    } else {
        add_tray_icon(
            hwnd,
            icon_offline,
            &format!("AnyMount ({}) · Daemon Stopped", cfg.addr),
        );
    }

    let hwnd_usize = hwnd as usize;

    // Lightweight background health/mount poller (runs an immediate first refresh in parallel
    // with the opening browser tab, then wakes every POLL_INTERVAL or on menu nudge).
    let poller = {
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            refresh_and_notify(&shared, hwnd_usize);
            let mut last_gen = 0u64;
            while !shared.stopping.load(Ordering::Relaxed) {
                let (lock, cv) = &shared.nudge;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let (guard, _) = cv
                    .wait_timeout_while(guard, POLL_INTERVAL, |g| {
                        *g == last_gen && !shared.stopping.load(Ordering::Relaxed)
                    })
                    .unwrap_or_else(|e| e.into_inner());
                last_gen = *guard;
                drop(guard);
                if shared.stopping.load(Ordering::Relaxed) {
                    break;
                }
                refresh_and_notify(&shared, hwnd_usize);
            }
        })
    };

    // Standard Win32 message loop (0% idle CPU).
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let res = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if res <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    shared.stopping.store(true, Ordering::Relaxed);
    shared.nudge_poll();
    let _ = poller.join();

    remove_tray_icon(hwnd);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        DestroyWindow(hwnd);
    }
    // SAFETY: Reclaim WindowCtx after window is destroyed and message loop has exited.
    let ctx = unsafe { Box::from_raw(ctx_ptr) };
    destroy_icons(ctx.icon_online, ctx.icon_offline);
}

fn refresh_and_notify(shared: &SharedState, hwnd_usize: usize) {
    let snap = shared.client.snapshot();
    let changed = {
        let mut slot = shared.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        if *slot != snap {
            *slot = snap;
            true
        } else {
            false
        }
    };
    if changed && !shared.stopping.load(Ordering::Relaxed) {
        unsafe {
            PostMessageW(hwnd_usize as HWND, WM_STATUS_UPDATED, 0, 0);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowCtx;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: `ctx` is owned by `run` on this same UI thread and outlives all messages.
    let ctx = unsafe { &mut *ptr };

    if ctx.taskbar_created_msg != 0 && msg == ctx.taskbar_created_msg {
        let snap = ctx
            .shared
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (icon, tip) = icon_and_tip(ctx, &snap);
        add_tray_icon(hwnd, icon, &tip);
        return 0;
    }

    match msg {
        WM_TRAY_CALLBACK => {
            // Under NOTIFYICON_VERSION_4, LOWORD(lparam) carries the notification event code.
            let event = (lparam as u32) & 0xFFFF;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT | NIN_KEYSELECT => {
                    open_webui_or_start(ctx, hwnd as usize);
                }
                WM_RBUTTONUP | WM_CONTEXTMENU if !ctx.menu_open => {
                    ctx.menu_open = true;
                    show_context_menu(ctx, hwnd);
                    ctx.menu_open = false;
                }
                _ => {}
            }
            0
        }
        WM_STATUS_UPDATED => {
            let snap = ctx
                .shared
                .snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let (icon, tip) = icon_and_tip(ctx, &snap);
            modify_tray_icon(hwnd, icon, &tip);
            0
        }
        WM_SHOW_ERROR => {
            let err = ctx
                .shared
                .pending_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(text) = err {
                show_error_dialog("AnyMount", &text);
            }
            0
        }
        WM_REQUEST_QUIT => {
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn open_webui_or_start(ctx: &WindowCtx, hwnd_usize: usize) {
    let online = ctx
        .shared
        .snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .online;
    if online {
        shell_open(&ctx.shared.cfg.webui_url());
        return;
    }
    let shared = Arc::clone(&ctx.shared);
    thread::spawn(move || {
        if let Err(e) = ensure_daemon_running(&shared.cfg, &shared.client) {
            shared.post_error(hwnd_usize, e);
            return;
        }
        shell_open(&shared.cfg.webui_url());
        refresh_and_notify(&shared, hwnd_usize);
    });
}

fn show_context_menu(ctx: &WindowCtx, hwnd: HWND) {
    ctx.shared.nudge_poll();
    let snap = ctx
        .shared
        .snapshot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();

    // SAFETY: Standard Win32 popup menu construction & cleanup on UI thread.
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }

    let status_label = if snap.online {
        let ver = snap.version.as_deref().unwrap_or("");
        if ver.is_empty() {
            "AnyMount · Running".to_string()
        } else {
            format!("AnyMount v{ver} · Running")
        }
    } else {
        "AnyMount · Daemon Stopped".to_string()
    };

    // Fixed, invariant top-level menu structure: items never appear, disappear, or rename
    // themselves across state changes; unavailable actions are grayed out in place, and
    // variable-length mounts live inside the `Active Mounts` submenu.
    append_menu_item(menu, MF_STRING | MF_GRAYED, 0, &status_label);
    append_separator(menu);

    append_menu_item(menu, MF_STRING, CMD_OPEN_WEBUI, "Open WebUI");
    unsafe {
        SetMenuDefaultItem(menu, CMD_OPEN_WEBUI, 0);
    }

    let mount_count = if snap.online {
        snap.active_mounts.len()
    } else {
        0
    };
    let mounts_label = format!("Active Mounts ({mount_count})");
    if mount_count > 0 {
        let submenu = unsafe { CreatePopupMenu() };
        if !submenu.is_null() {
            for (idx, m) in snap.active_mounts.iter().enumerate() {
                let label = format!("{}  ({} · {})", m.endpoint, m.graph_name, m.kind);
                append_menu_item(submenu, MF_STRING, CMD_MOUNT_BASE + idx as u32, &label);
            }
            append_separator(submenu);
            append_menu_item(submenu, MF_STRING, CMD_STOP_ALL, "Unmount All");
            // Ownership of `submenu` transfers to `menu`; `DestroyMenu(menu)` destroys both.
            let label_w = to_wide_nul(&mounts_label);
            unsafe {
                AppendMenuW(menu, MF_POPUP, submenu as usize, label_w.as_ptr());
            }
        } else {
            append_menu_item(menu, MF_STRING | MF_GRAYED, 0, &mounts_label);
        }
    } else {
        append_menu_item(menu, MF_STRING | MF_GRAYED, 0, &mounts_label);
    }

    let start_flags = if snap.online {
        MF_STRING | MF_GRAYED
    } else {
        MF_STRING
    };
    let stop_flags = if snap.online {
        MF_STRING
    } else {
        MF_STRING | MF_GRAYED
    };

    append_separator(menu);
    append_menu_item(menu, start_flags, CMD_START_DAEMON, "Start Daemon");
    append_menu_item(menu, stop_flags, CMD_STOP_DAEMON, "Stop Daemon");

    append_separator(menu);
    append_menu_item(menu, stop_flags, CMD_STOP_AND_EXIT, "Stop Daemon && Quit");
    append_menu_item(menu, MF_STRING, CMD_EXIT_TRAY_ONLY, "Close Tray");

    let mut pt = POINT { x: 0, y: 0 };
    let cmd = unsafe {
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let selected = TrackPopupMenuEx(
            menu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            hwnd,
            null(),
        );
        // Required per MSDN so subsequent menu dismissals behave reliably.
        PostMessageW(hwnd, 0, 0, 0);
        DestroyMenu(menu);
        selected as u32
    };

    let hwnd_usize = hwnd as usize;
    match cmd {
        0 => {}
        CMD_OPEN_WEBUI => open_webui_or_start(ctx, hwnd_usize),
        CMD_START_DAEMON => {
            let shared = Arc::clone(&ctx.shared);
            thread::spawn(move || {
                if let Err(e) = ensure_daemon_running(&shared.cfg, &shared.client) {
                    shared.post_error(hwnd_usize, e);
                }
                refresh_and_notify(&shared, hwnd_usize);
            });
        }
        CMD_STOP_DAEMON => {
            let shared = Arc::clone(&ctx.shared);
            thread::spawn(move || {
                if let Err(e) = shared.client.shutdown() {
                    shared.post_error(hwnd_usize, e);
                    refresh_and_notify(&shared, hwnd_usize);
                    return;
                }
                let deadline = Instant::now() + Duration::from_secs(4);
                while Instant::now() < deadline && shared.client.health().is_some() {
                    thread::sleep(Duration::from_millis(60));
                }
                refresh_and_notify(&shared, hwnd_usize);
            });
        }
        CMD_STOP_ALL => {
            let shared = Arc::clone(&ctx.shared);
            thread::spawn(move || {
                if let Err(e) = shared.client.stop_all() {
                    shared.post_error(hwnd_usize, e);
                }
                refresh_and_notify(&shared, hwnd_usize);
            });
        }
        CMD_STOP_AND_EXIT => {
            let shared = Arc::clone(&ctx.shared);
            thread::spawn(move || {
                if let Err(e) = shared.client.shutdown() {
                    shared.post_error(hwnd_usize, e);
                    refresh_and_notify(&shared, hwnd_usize);
                    return;
                }
                let deadline = Instant::now() + Duration::from_secs(4);
                while Instant::now() < deadline && shared.client.health().is_some() {
                    thread::sleep(Duration::from_millis(60));
                }
                unsafe {
                    PostMessageW(hwnd_usize as HWND, WM_REQUEST_QUIT, 0, 0);
                }
            });
        }
        CMD_EXIT_TRAY_ONLY => unsafe {
            PostQuitMessage(0);
        },
        other if other >= CMD_MOUNT_BASE => {
            let idx = (other - CMD_MOUNT_BASE) as usize;
            if let Some(m) = snap.active_mounts.get(idx) {
                shell_open(&m.endpoint);
            }
        }
        _ => {}
    }
}

fn append_menu_item(menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU, flags: u32, id: u32, text: &str) {
    let w = to_wide_nul(text);
    // SAFETY: Valid menu handle and NUL-terminated UTF-16 label.
    unsafe {
        AppendMenuW(menu, flags, id as usize, w.as_ptr());
    }
}

fn append_separator(menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU) {
    // SAFETY: Valid menu handle.
    unsafe {
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
    }
}

fn icon_and_tip(ctx: &WindowCtx, snap: &DaemonSnapshot) -> (HICON, String) {
    if snap.online {
        let tip = match snap.active_mounts.len() {
            0 => format!("AnyMount ({}) · Idle", ctx.shared.cfg.addr),
            1 => format!("AnyMount ({}) · 1 active mount", ctx.shared.cfg.addr),
            n => format!("AnyMount ({}) · {n} active mounts", ctx.shared.cfg.addr),
        };
        (ctx.icon_online, tip)
    } else {
        (
            ctx.icon_offline,
            format!("AnyMount ({}) · Daemon Stopped", ctx.shared.cfg.addr),
        )
    }
}

fn build_nid(hwnd: HWND, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;
    nid.hIcon = icon;
    let wide = to_wide_nul(tip);
    let max_len = nid.szTip.len().saturating_sub(1);
    let copy_len = wide.len().saturating_sub(1).min(max_len);
    nid.szTip[..copy_len].copy_from_slice(&wide[..copy_len]);
    nid.szTip[copy_len] = 0;
    nid
}

fn add_tray_icon(hwnd: HWND, icon: HICON, tip: &str) {
    let mut nid = build_nid(hwnd, icon, tip);
    // SAFETY: `nid.cbSize` is initialized accurately for NOTIFYICONDATAW.
    unsafe {
        Shell_NotifyIconW(NIM_ADD, &nid);
        nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        Shell_NotifyIconW(NIM_SETVERSION, &nid);
    }
}

fn modify_tray_icon(hwnd: HWND, icon: HICON, tip: &str) {
    let nid = build_nid(hwnd, icon, tip);
    // SAFETY: `nid.cbSize` is initialized accurately for NOTIFYICONDATAW.
    unsafe {
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    // SAFETY: Valid HWND and tray UID.
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn destroy_icons(a: HICON, b: HICON) {
    unsafe {
        if !a.is_null() {
            DestroyIcon(a);
        }
        if !b.is_null() {
            DestroyIcon(b);
        }
    }
}

/// Loads an integer-ID icon embedded in this executable's Win32 PE resources at the
/// current DPI's small-icon metric (`SM_CXSMICON` x `SM_CYSMICON`).
fn load_embedded_icon(hinstance: HMODULE, res_id: u16) -> HICON {
    // SAFETY: `MAKEINTRESOURCEW(res_id)` is encoded as a low-word integer pointer; `hinstance`
    // comes from `GetModuleHandleW(NULL)`.
    unsafe {
        let cx = GetSystemMetrics(SM_CXSMICON).max(16);
        let cy = GetSystemMetrics(SM_CYSMICON).max(16);
        LoadImageW(
            hinstance,
            res_id as usize as *const u16,
            IMAGE_ICON,
            cx,
            cy,
            LR_DEFAULTCOLOR,
        ) as HICON
    }
}
