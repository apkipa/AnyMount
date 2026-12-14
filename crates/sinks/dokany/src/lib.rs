#![allow(unsafe_code)]

//! Windows Dokany 2.x (`dokan2.dll`, LGPLv3 dynamic link) mount sink for AnyMount.
//!
//! - Uses `SinkExecModel::SyncThreadPool`: `ReadFile` writes straight into Dokany's output buffer
//!   via `BlobExecutor::read_into` (0 heap allocs / 0 intermediate copies on sync local pipelines),
//!   transparently driving async futures on the worker thread when hitting async upstreams.
//! - Supports full NT `* ? < > "` wildcard semantics via `DokanIsNameInExpression` and O(1)
//!   `lookup()` short-circuiting for exact non-wildcard directory queries.
//! - Uses Dokany 2-phase deletion (`DeleteFile`/`DeleteDirectory` pre-check + `Cleanup` delete
//!   when `DeletePending != 0`) and `catch_unwind` FFI guards on every callback.

#[cfg(windows)]
pub(crate) mod ffi;

#[derive(Debug, Clone)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(default, deny_unknown_fields))]
pub struct DokanyConfig {
    /// `"auto"`, drive letter (`"M:"` / `"M:\\"`), or empty NTFS directory path.
    pub mountpoint: String,
    pub volume_label: String,
    /// Default `true`: mounts into the current user session without requiring Administrator UAC.
    pub current_session: bool,
    /// Optional forced read-only mount (auto-enabled whenever `root` is `Mutability::ReadOnly`).
    pub write_protect: bool,
    pub single_thread: bool,
    pub timeout_ms: u32,
}

impl Default for DokanyConfig {
    fn default() -> Self {
        Self {
            mountpoint: "auto".to_string(),
            volume_label: "AnyMount".to_string(),
            current_session: true,
            write_protect: false,
            single_thread: false,
            timeout_ms: 15_000,
        }
    }
}

#[cfg(feature = "graph")]
impl DokanyConfig {
    pub fn from_table(
        sink_id: &str,
        params: &anymount_graph::toml::Table,
    ) -> Result<Self, anymount_graph::GraphError> {
        anymount_graph::deserialize_params(sink_id, params)
    }
}

#[cfg(windows)]
mod win_runtime {
    use super::DokanyConfig;
    use super::ffi::{
        self, DOKAN_DRIVE_LETTER_ERROR, DOKAN_FILE_INFO, DOKAN_HANDLE, DOKAN_MINIMUM_VERSION,
        DOKAN_MOUNT_POINT_ERROR, DOKAN_OPERATIONS, DOKAN_OPTION_CASE_SENSITIVE,
        DOKAN_OPTION_CURRENT_SESSION, DOKAN_OPTION_MOUNT_MANAGER, DOKAN_OPTION_WRITE_PROTECT,
        DOKAN_OPTIONS, DOKAN_SUCCESS, DokanApi, PDOKAN_IO_SECURITY_CONTEXT, PFillFindData,
        dokan_error_name,
    };

    use std::ffi::c_void;
    use std::fmt;
    use std::future::Future;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use anymount_core::{
        BasicAttrPatch, BlobExecutor, BlobPlan, CancelToken, CancelledFuture, CaseSemantics,
        CreateDisposition, DeleteKind, FsNode, IoCtx, MaybeAsync, Mutability, MutableBlobHandle,
        NodeMeta, ReadIntoOut, Timestamp, VfsError, VfsErrorKind, VfsPath, VfsResult, WriteOffset,
    };
    use futures_lite::future;
    use parking_lot::{Condvar, Mutex};
    use sharded_slab::{Entry, Slab};
    use tracing::{debug, info, warn};
    use widestring::{U16CStr, U16CString};
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DELETE_ON_CLOSE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
        FILE_OPEN_IF, FILE_OVERWRITE, FILE_OVERWRITE_IF, FILE_SUPERSEDE,
    };
    use windows_sys::Win32::Foundation::{
        FILETIME, GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, NTSTATUS, STATUS_ACCESS_DENIED,
        STATUS_CANCELLED, STATUS_DELETE_PENDING, STATUS_DEVICE_NOT_READY,
        STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL, STATUS_FILE_CORRUPT_ERROR,
        STATUS_FILE_IS_A_DIRECTORY, STATUS_INSUFFICIENT_RESOURCES, STATUS_IO_TIMEOUT,
        STATUS_MEDIA_WRITE_PROTECTED, STATUS_NAME_TOO_LONG, STATUS_NOT_A_DIRECTORY,
        STATUS_NOT_IMPLEMENTED, STATUS_NOT_SAME_DEVICE, STATUS_NOT_SUPPORTED,
        STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND,
        STATUS_OBJECT_PATH_NOT_FOUND, STATUS_SHARING_VIOLATION, STATUS_SUCCESS,
        STATUS_UNEXPECTED_IO_ERROR,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_READ_DATA, FILE_WRITE_DATA,
        GetLogicalDrives, WIN32_FIND_DATAW,
    };
    use windows_sys::Win32::System::SystemServices::{
        FILE_CASE_PRESERVED_NAMES, FILE_CASE_SENSITIVE_SEARCH, FILE_PERSISTENT_ACLS,
        FILE_READ_ONLY_VOLUME, FILE_UNICODE_ON_DISK,
    };
    use windows_sys::core::BOOL;

    const DEFAULT_FALLBACK_FREE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
    const DEFAULT_FALLBACK_TOTAL_BYTES: u64 = 32 * 1024 * 1024 * 1024;
    const MOUNT_READY_TIMEOUT: Duration = Duration::from_secs(5);

    /// Process-wide lock serializing `"auto"` drive-letter probe + mount so concurrent
    /// `DokanySink::start` calls in the same process never race on the same letter.
    static AUTO_MOUNT_LOCK: Mutex<()> = Mutex::new(());

    #[derive(Debug, Clone)]
    enum MountLifecycle {
        Pending,
        Mounted(String),
        Unmounted,
    }

    /// Lock-free sharded handle table (`sharded_slab::Slab<DokanFileContext>`) with default config.
    ///
    /// Why we store raw `sharded_slab` keys directly in `DOKAN_FILE_INFO.context` (including `0`,
    /// without `+1` / `RESERVED_BITS` / a null sentinel):
    /// 1. Dokan treats `DOKAN_FILE_INFO.context` (`ULONG64`) as an opaque user-defined integer;
    ///    the driver itself attaches no special meaning to `0`.
    /// 2. Every successful return path of `cb_zw_create_file` binds a live slab key via
    ///    [`attach_handle`] (returning `STATUS_INSUFFICIENT_RESOURCES` if the slab is full).
    /// 3. Unlike Dokan's C `mirror.c` sample, `cb_cleanup` only releases inner VFS handles inside
    ///    `DokanFileContext` and does NOT zero `dokan_file_info.context`, so post-cleanup paging
    ///    I/O still resolves its slab entry cleanly.
    /// 4. Volume-level callbacks (`GetVolumeInformation`, `GetDiskFreeSpace`, `Mounted`,
    ///    `Unmounted`) never touch the handle slab.
    /// 5. `cb_close_file` calls non-blocking [`Slab::remove`] without zeroing `context`; because
    ///    `sharded_slab` advances the slot's generation on removal, any duplicate or stale close
    ///    on the same key is rejected in O(1) without needing `0` as a sentinel, while in-flight
    ///    `Entry` guards keep their slot alive until dropped (zero UAF).
    /// 6. No global `AtomicUsize` count is maintained on the hot path (avoiding cross-core cache
    ///    line bouncing); orphaned entries are counted and dropped exclusively inside `unmount()`
    ///    after `DokanCloseHandle` has joined all Dokan worker threads.
struct DokanyRuntimeState {
    api: &'static DokanApi,
    root: Arc<dyn FsNode>,
    cancel: CancelToken,
    closed_signal: CancelToken,
    volume_label: String,
    volume_serial: u32,
    read_only: bool,
    case_sensitive: bool,
    mount_point_w: U16CString,
    options: DOKAN_OPTIONS,
    operations: DOKAN_OPERATIONS,
    handles: Slab<DokanFileContext>,
    reclaimed_handles: AtomicUsize,
    lifecycle: Mutex<MountLifecycle>,
    lifecycle_cv: Condvar,
}

// SAFETY: DokanyRuntimeState is pinned in heap memory until DokanCloseHandle completes;
// all fields accessed across Dokan worker threads are immutable or internally synchronized.
unsafe impl Send for DokanyRuntimeState {}
unsafe impl Sync for DokanyRuntimeState {}

#[derive(Clone)]
enum OpenData {
    None,
    Read(BlobPlan),
    Mutable(Arc<dyn MutableBlobHandle>),
}

struct DokanFileContext {
    path: Mutex<VfsPath>,
    is_dir: bool,
    data: Mutex<OpenData>,
}

impl DokanFileContext {
    fn new(path: VfsPath, is_dir: bool, data: OpenData) -> Self {
        Self {
            path: Mutex::new(path),
            is_dir,
            data: Mutex::new(data),
        }
    }

    fn current_path(&self) -> VfsPath {
        self.path.lock().clone()
    }

    fn open_data_cloned(&self) -> OpenData {
        self.data.lock().clone()
    }

    fn write_handle_cloned(&self) -> Option<Arc<dyn MutableBlobHandle>> {
        match &*self.data.lock() {
            OpenData::Mutable(h) => Some(Arc::clone(h)),
            _ => None,
        }
    }

    fn release_handles(&self) {
        *self.data.lock() = OpenData::None;
    }
}

pub struct RunningDokany {
    mount_point: String,
    instance: DOKAN_HANDLE,
    state: Pin<Box<DokanyRuntimeState>>,
    unmounted: AtomicBool,
}

// SAFETY: `DOKAN_HANDLE` is thread-safe for `DokanCloseHandle` / `DokanWaitForFileSystemClosed`.
unsafe impl Send for RunningDokany {}
unsafe impl Sync for RunningDokany {}

impl fmt::Debug for RunningDokany {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunningDokany")
            .field("mount_point", &self.mount_point)
            .field("unmounted", &self.unmounted.load(Ordering::Relaxed))
            .field(
                "reclaimed_handles",
                &self.state.reclaimed_handles.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl RunningDokany {
    pub fn mount_point(&self) -> &str {
        &self.mount_point
    }

    /// Number of orphaned `DokanFileContext` entries reclaimed during [`Self::unmount`]
    /// (non-zero when external file handles remained open during unmount).
    pub fn reclaimed_handle_count(&self) -> usize {
        self.state.reclaimed_handles.load(Ordering::Acquire)
    }

    /// Returns `true` once the volume has unmounted (either via [`Self::unmount`] or externally,
    /// e.g. `dokanctl /u`).
    pub fn is_closed(&self) -> bool {
        self.state.closed_signal.is_cancelled()
    }

    /// Resolves when the volume unmounts (internally or via an external `dokanctl /u`).
    pub fn closed(&self) -> CancelledFuture {
        self.state.closed_signal.cancelled()
    }

    /// Gracefully cancels in-flight async operations, removes the mount point, drains Dokany's
    /// worker threads via `DokanCloseHandle`, and reclaims any orphaned file contexts/handles.
    pub fn unmount(&mut self) {
        if self.unmounted.swap(true, Ordering::AcqRel) {
            return;
        }
        self.state.cancel.cancel();
        if !self.instance.is_null() {
            let initial_mp = self.state.mount_point_w.to_string_lossy();
            // `DokanCloseHandle` itself calls `DokanRemoveMountPoint(instance->MountPoint)` and
            // waits `INFINITE` for all Dokan worker threads to drain. Only issue an extra
            // `DokanRemoveMountPoint` upfront when `cb_mounted` reported a redirected path that
            // differs from the initial `options.mount_point`.
            // SAFETY: `self.instance` is owned exclusively by `self` until nulled below.
            unsafe {
                if !self.mount_point.eq_ignore_ascii_case(&initial_mp)
                    && let Ok(mp_w) = U16CString::from_str(&self.mount_point)
                {
                    let _ = (self.state.api.remove_mount_point)(mp_w.as_ptr());
                }
                (self.state.api.close_handle)(self.instance);
            }
            self.instance = std::ptr::null_mut();
        }
        // SAFETY: `DokanCloseHandle` has joined all Dokan worker threads above, so we have
        // exclusive access to `self.state.handles` and moving/replacing the slab does not move
        // `DokanyRuntimeState` itself.
        let reclaimed = unsafe {
            let s_mut = Pin::get_unchecked_mut(self.state.as_mut());
            let count = s_mut.handles.unique_iter().count();
            let drained = std::mem::replace(&mut s_mut.handles, Slab::new());
            drop(drained);
            count
        };
        self.state
            .reclaimed_handles
            .store(reclaimed, Ordering::Release);
        if reclaimed > 0 {
            warn!(
                mount_point = %self.mount_point,
                reclaimed_handles = reclaimed,
                "reclaimed orphaned Dokany file contexts after unmount"
            );
        }
        {
            let mut g = self.state.lifecycle.lock();
            *g = MountLifecycle::Unmounted;
            self.state.lifecycle_cv.notify_all();
        }
        self.state.closed_signal.cancel();
        info!(mount_point = %self.mount_point, "Dokany sink unmounted");
    }
}

impl Drop for RunningDokany {
    fn drop(&mut self) {
        self.unmount();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DokanySink;

impl DokanySink {
    pub fn start(
        root: Arc<dyn FsNode>,
        cfg: DokanyConfig,
        cancel: CancelToken,
    ) -> VfsResult<RunningDokany> {
        let api = DokanApi::get().map_err(|msg| VfsError::new(VfsErrorKind::BackendUnavailable, msg))?;
        let dll_ver = unsafe { (api.version)() };
        let drv_ver = unsafe { (api.driver_version)() };
        if dll_ver < DOKAN_MINIMUM_VERSION as u32 {
            return Err(VfsError::new(
                VfsErrorKind::Unsupported,
                format!("unsupported dokan2.dll version {dll_ver} (need >= {DOKAN_MINIMUM_VERSION})"),
            ));
        }
        debug!(dll_ver, drv_ver, "loaded dokan2.dll dynamically");

        let trimmed = cfg.mountpoint.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            let (mut running, deadline) = {
                let _guard = AUTO_MOUNT_LOCK.lock();
                let candidates = free_drive_letter_candidates();
                if candidates.is_empty() {
                    return Err(VfsError::new(
                        VfsErrorKind::Busy,
                        "no free drive letter available for Dokany auto mountpoint",
                    ));
                }
                let mut mounted = None;
                let mut last_err = None;
                for mp in candidates {
                    match start_at_mountpoint(
                        api,
                        dll_ver,
                        Arc::clone(&root),
                        &cfg,
                        cancel.clone(),
                        mp,
                    ) {
                        Ok(pair) => {
                            mounted = Some(pair);
                            break;
                        }
                        Err((Some(DOKAN_DRIVE_LETTER_ERROR | DOKAN_MOUNT_POINT_ERROR), err)) => {
                            debug!(error = %err, "auto mountpoint busy; retrying next free drive letter");
                            last_err = Some(err);
                        }
                        Err((_, err)) => return Err(err),
                    }
                }
                match mounted {
                    Some(pair) => pair,
                    None => {
                        return Err(last_err.unwrap_or_else(|| {
                            VfsError::new(
                                VfsErrorKind::Busy,
                                "all free drive letters failed during Dokany auto mount",
                            )
                        }));
                    }
                }
            };
            wait_volume_ready(&mut running, deadline)?;
            return Ok(running);
        }

        let resolved_mp = normalize_explicit_mountpoint(trimmed)?;
        if !is_drive_letter_mount(&resolved_mp) {
            validate_directory_mountpoint(&resolved_mp)?;
        }
        let (mut running, deadline) =
            start_at_mountpoint(api, dll_ver, root, &cfg, cancel, resolved_mp)
                .map_err(|(_, e)| e)?;
        wait_volume_ready(&mut running, deadline)?;
        Ok(running)
    }
}

fn start_at_mountpoint(
    api: &'static DokanApi,
    dll_ver: u32,
    root: Arc<dyn FsNode>,
    cfg: &DokanyConfig,
    cancel: CancelToken,
    resolved_mp: String,
) -> Result<(RunningDokany, Instant), (Option<std::ffi::c_int>, VfsError)> {
    let is_drive_letter = is_drive_letter_mount(&resolved_mp);
    let mount_point_w = U16CString::from_str(&resolved_mp).map_err(|_| {
        (
            None,
            VfsError::invalid_path("mountpoint contains interior NUL character"),
        )
    })?;

    let caps = root.capabilities();
    let read_only = cfg.write_protect || caps.mutability == Mutability::ReadOnly;
    let case_sensitive = caps.case_semantics == CaseSemantics::CaseSensitive;

    let mut opt_flags = 0u32;
    if std::env::var_os("ANYMOUNT_DOKAN_DEBUG").is_some() {
        opt_flags |= ffi::DOKAN_OPTION_DEBUG | ffi::DOKAN_OPTION_STDERR;
    }
    if read_only {
        opt_flags |= DOKAN_OPTION_WRITE_PROTECT;
    }
    if case_sensitive {
        opt_flags |= DOKAN_OPTION_CASE_SENSITIVE;
    }
    if cfg.current_session && is_drive_letter {
        opt_flags |= DOKAN_OPTION_CURRENT_SESSION;
    } else {
        opt_flags |= DOKAN_OPTION_MOUNT_MANAGER;
    }

    let volume_serial = {
        let mut h: u32 = 0xA17B_1357;
        for b in cfg.volume_label.bytes().chain(resolved_mp.bytes()) {
            h = h.wrapping_mul(16_777_619) ^ (b as u32);
        }
        if h == 0 { 1 } else { h }
    };

    let operations = DOKAN_OPERATIONS {
        zw_create_file: Some(cb_zw_create_file),
        cleanup: Some(cb_cleanup),
        close_file: Some(cb_close_file),
        read_file: Some(cb_read_file),
        write_file: Some(cb_write_file),
        flush_file_buffers: Some(cb_flush_file_buffers),
        get_file_information: Some(cb_get_file_information),
        find_files: Some(cb_find_files),
        find_files_with_pattern: Some(cb_find_files_with_pattern),
        set_file_attributes: Some(cb_set_file_attributes),
        set_file_time: Some(cb_set_file_time),
        delete_file: Some(cb_delete_file),
        delete_directory: Some(cb_delete_directory),
        move_file: Some(cb_move_file),
        set_end_of_file: Some(cb_set_end_of_file),
        set_allocation_size: Some(cb_set_allocation_size),
        lock_file: Some(cb_lock_file),
        unlock_file: Some(cb_unlock_file),
        get_disk_free_space: Some(cb_get_disk_free_space),
        get_volume_information: Some(cb_get_volume_information),
        mounted: Some(cb_mounted),
        unmounted: Some(cb_unmounted),
        get_file_security: Some(cb_get_file_security),
        set_file_security: Some(cb_set_file_security),
        find_streams: None,
    };

    let mut state = Box::pin(DokanyRuntimeState {
        api,
        root,
        cancel,
        closed_signal: CancelToken::new(),
        volume_label: if cfg.volume_label.is_empty() {
            "AnyMount".to_string()
        } else {
            cfg.volume_label.clone()
        },
        volume_serial,
        read_only,
        case_sensitive,
        mount_point_w,
        options: DOKAN_OPTIONS {
            version: (dll_ver as u16).clamp(DOKAN_MINIMUM_VERSION, 231),
            single_thread: u8::from(cfg.single_thread),
            options: opt_flags,
            global_context: 0,
            mount_point: std::ptr::null(),
            unc_name: std::ptr::null(),
            timeout: cfg.timeout_ms,
            allocation_unit_size: 4096,
            sector_size: 4096,
            volume_security_descriptor_length: 0,
            volume_security_descriptor: [0u8; ffi::VOLUME_SECURITY_DESCRIPTOR_MAX_SIZE],
        },
        operations,
        handles: Slab::new(),
        reclaimed_handles: AtomicUsize::new(0),
        lifecycle: Mutex::new(MountLifecycle::Pending),
        lifecycle_cv: Condvar::new(),
    });

    // Pin-safe self-referential pointers: `state` is never moved until after `DokanCloseHandle`.
    let state_ptr: *const DokanyRuntimeState = &*state;
    let mp_ptr = state.mount_point_w.as_ptr();
    // SAFETY: Updating `options` inside pinned allocation before passing to DokanCreateFileSystem.
    unsafe {
        let s_mut = Pin::get_unchecked_mut(state.as_mut());
        s_mut.options.global_context = state_ptr as u64;
        s_mut.options.mount_point = mp_ptr;
    }

    let mut instance: DOKAN_HANDLE = std::ptr::null_mut();
    // SAFETY: `options` and `operations` live inside pinned `state` until `DokanCloseHandle`.
    let status = unsafe {
        (api.create_file_system)(&state.options, &state.operations, &mut instance)
    };
    if status != DOKAN_SUCCESS || instance.is_null() {
        return Err((
            Some(status),
            VfsError::new(
                VfsErrorKind::Io,
                format!(
                    "DokanCreateFileSystem('{resolved_mp}') failed: {} ({status})",
                    dokan_error_name(status)
                ),
            ),
        ));
    }

    // Wrap immediately in `RunningDokany` so ANY early return or panic cleanly unmounts and
    // drains `instance` via `DokanCloseHandle` before dropping `state`.
    let mut running = RunningDokany {
        mount_point: resolved_mp.clone(),
        instance,
        state,
        unmounted: AtomicBool::new(false),
    };

    let deadline = Instant::now() + MOUNT_READY_TIMEOUT;
    let outcome = {
        let mut g = running.state.lifecycle.lock();
        while matches!(*g, MountLifecycle::Pending) {
            if running.state.lifecycle_cv.wait_until(&mut g, deadline).timed_out() {
                break;
            }
        }
        g.clone()
    };

    match outcome {
        MountLifecycle::Mounted(actual) => {
            if !actual.is_empty() {
                running.mount_point = actual;
            }
            Ok((running, deadline))
        }
        MountLifecycle::Unmounted => {
            running.unmount();
            Err((
                None,
                VfsError::new(
                    VfsErrorKind::Io,
                    format!("Dokany volume '{resolved_mp}' unmounted before becoming ready"),
                ),
            ))
        }
        MountLifecycle::Pending => {
            warn!(
                mount_point = %resolved_mp,
                timeout_ms = MOUNT_READY_TIMEOUT.as_millis() as u64,
                "timed out waiting for Dokany Mounted callback; tearing down partial mount"
            );
            running.unmount();
            Err((
                None,
                VfsError::new(
                    VfsErrorKind::TimedOut,
                    format!(
                        "timed out waiting {}s for Dokany mount at '{resolved_mp}'",
                        MOUNT_READY_TIMEOUT.as_secs()
                    ),
                ),
            ))
        }
    }
}

/// Dokany 2.x can deliver `Mounted` before the kernel VPB / I/O dispatcher finishes binding
/// (especially on secondary/concurrent mounts, where early I/O hits `ERROR_INVALID_PARAMETER`
/// or `ERROR_INVALID_FUNCTION`). Probe root metadata O(1) until the mount serves requests.
fn wait_volume_ready(running: &mut RunningDokany, deadline: Instant) -> VfsResult<()> {
    let mp = running.mount_point.clone();
    loop {
        if running.is_closed() {
            running.unmount();
            return Err(VfsError::new(
                VfsErrorKind::Io,
                format!("Dokany volume '{mp}' closed before becoming ready for I/O"),
            ));
        }
        if std::fs::metadata(&mp).is_ok_and(|m| m.is_dir()) {
            info!(
                mount_point = %running.mount_point,
                read_only = running.state.read_only,
                "Dokany sink mounted and ready"
            );
            return Ok(());
        }
        if Instant::now() >= deadline {
            warn!(
                mount_point = %mp,
                "Dokany volume mounted callback fired but root metadata probe timed out; unmounting"
            );
            running.unmount();
            return Err(VfsError::new(
                VfsErrorKind::TimedOut,
                format!("timed out waiting for Dokany volume '{mp}' to accept I/O"),
            ));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn is_drive_letter_mount(mp: &str) -> bool {
    let bytes = mp.as_bytes();
    (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || (bytes.len() == 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/'))
}

fn free_drive_letter_candidates() -> Vec<String> {
    // SAFETY: Win32 GetLogicalDrives returns 26-bit mask of occupied drive letters.
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for letter in (b'D'..=b'Z').rev() {
        let bit = 1u32 << (letter - b'A');
        if (mask & bit) == 0 {
            out.push(format!("{}:\\", letter as char));
        }
    }
    out
}

fn normalize_explicit_mountpoint(trimmed: &str) -> VfsResult<String> {
    if trimmed.is_empty() {
        return Err(VfsError::invalid_path("Dokany mountpoint must not be empty"));
    }
    let b = trimmed.as_bytes();
    if b.len() == 1 && b[0].is_ascii_alphabetic() {
        return Ok(format!("{}:\\", (b[0] as char).to_ascii_uppercase()));
    }
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Ok(format!("{}:\\", (b[0] as char).to_ascii_uppercase()));
    }
    if b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
    {
        return Ok(format!("{}:\\", (b[0] as char).to_ascii_uppercase()));
    }
    Ok(trimmed.replace('/', "\\"))
}

fn validate_directory_mountpoint(path: &str) -> VfsResult<()> {
    let p = Path::new(path);
    let meta = std::fs::metadata(p).map_err(|e| {
        VfsError::new(
            VfsErrorKind::NotFound,
            format!("Dokany directory mountpoint '{path}' does not exist: {e}"),
        )
    })?;
    if !meta.is_dir() {
        return Err(VfsError::new(
            VfsErrorKind::NotADirectory,
            format!("Dokany mountpoint '{path}' is not a directory"),
        ));
    }
    let mut entries = std::fs::read_dir(p).map_err(|e| {
        VfsError::new(
            VfsErrorKind::Io,
            format!("failed to inspect Dokany directory mountpoint '{path}': {e}"),
        )
    })?;
    if entries.next().is_some() {
        return Err(VfsError::new(
            VfsErrorKind::DirectoryNotEmpty,
            format!("Dokany directory mountpoint '{path}' must be empty"),
        ));
    }
    Ok(())
}

/// Blocking driver for `MaybeAsync` backed by `futures_lite::future::{block_on, or}`:
/// - `Ready(v)` returns inline with 0 heap allocation / 0 lock (Sync Fast-Path!).
/// - `Pending(fut)` blocks the Dokany worker thread while racing against `cancel.cancelled()`.
fn drive_maybe_async<T>(ma: MaybeAsync<T>, cancel: &CancelToken) -> Option<T> {
    match ma.try_into_ready() {
        Ok(v) => Some(v),
        Err(fut) => block_on_cancellable(fut, cancel),
    }
}

fn block_on_cancellable<F: Future>(fut: F, cancel: &CancelToken) -> Option<F::Output> {
    let cancel_fut = cancel.cancelled();
    future::block_on(future::or(
        async move { Some(fut.await) },
        async move {
            cancel_fut.await;
            None
        },
    ))
}

fn drive_vfs<T>(ma: MaybeAsync<VfsResult<T>>, cancel: &CancelToken) -> VfsResult<T> {
    match drive_maybe_async(ma, cancel) {
        Some(res) => res,
        None => Err(VfsError::cancelled()),
    }
}

fn map_vfs_err(err: &VfsError) -> NTSTATUS {
    match err.kind() {
        VfsErrorKind::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        VfsErrorKind::ParentNotFound => STATUS_OBJECT_PATH_NOT_FOUND,
        VfsErrorKind::AlreadyExists => STATUS_OBJECT_NAME_COLLISION,
        VfsErrorKind::NotADirectory => STATUS_NOT_A_DIRECTORY,
        VfsErrorKind::IsADirectory => STATUS_FILE_IS_A_DIRECTORY,
        VfsErrorKind::DirectoryNotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        VfsErrorKind::Busy => STATUS_SHARING_VIOLATION,
        VfsErrorKind::DeletePending => STATUS_DELETE_PENDING,
        VfsErrorKind::ReadOnly => STATUS_MEDIA_WRITE_PROTECTED,
        VfsErrorKind::PermissionDenied => STATUS_ACCESS_DENIED,
        VfsErrorKind::CrossDevice => STATUS_NOT_SAME_DEVICE,
        VfsErrorKind::InvalidPath => STATUS_OBJECT_NAME_INVALID,
        VfsErrorKind::NameTooLong => STATUS_NAME_TOO_LONG,
        VfsErrorKind::OutOfSpace => STATUS_DISK_FULL,
        VfsErrorKind::Unsupported => STATUS_NOT_SUPPORTED,
        VfsErrorKind::CorruptArchive => STATUS_FILE_CORRUPT_ERROR,
        VfsErrorKind::Cancelled => STATUS_CANCELLED,
        VfsErrorKind::TimedOut => STATUS_IO_TIMEOUT,
        VfsErrorKind::BackendUnavailable => STATUS_DEVICE_NOT_READY,
        VfsErrorKind::Io => STATUS_UNEXPECTED_IO_ERROR,
    }
}

unsafe fn state_from_info<'a>(info: *mut DOKAN_FILE_INFO) -> Option<&'a DokanyRuntimeState> {
    if info.is_null() {
        return None;
    }
    let opts = unsafe { (*info).dokan_options };
    if opts.is_null() {
        return None;
    }
    let ptr = unsafe { (*opts).global_context } as *const DokanyRuntimeState;
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { &*ptr })
}

#[inline]
unsafe fn ctx_from_info<'a>(
    state: &'a DokanyRuntimeState,
    info: *mut DOKAN_FILE_INFO,
) -> Option<Entry<'a, DokanFileContext>> {
    if info.is_null() {
        return None;
    }
    let key = usize::try_from(unsafe { (*info).context }).ok()?;
    state.handles.get(key)
}

#[inline]
fn attach_handle(
    state: &DokanyRuntimeState,
    dokan_file_info: *mut DOKAN_FILE_INFO,
    ctx: DokanFileContext,
    is_dir: bool,
) -> Result<(), NTSTATUS> {
    let Some(key) = state.handles.insert(ctx) else {
        warn!("Dokany handle slab exhausted (max concurrent threads or pages reached)");
        return Err(STATUS_INSUFFICIENT_RESOURCES);
    };
    // SAFETY: `dokan_file_info` is valid for the duration of `cb_zw_create_file`.
    // Raw slab keys (including `0`) are stored directly; see `DokanyRuntimeState::handles` doc.
    unsafe {
        (*dokan_file_info).is_directory = u8::from(is_dir);
        (*dokan_file_info).context = key as u64;
    }
    Ok(())
}

#[inline]
fn attach_dir_handle(
    state: &DokanyRuntimeState,
    dokan_file_info: *mut DOKAN_FILE_INFO,
    path: VfsPath,
) -> Result<(), NTSTATUS> {
    attach_handle(
        state,
        dokan_file_info,
        DokanFileContext::new(path, true, OpenData::None),
        true,
    )
}

fn finish_read_into(
    res: VfsResult<ReadIntoOut>,
    dst: &mut [u8],
    cancel: &CancelToken,
) -> Result<usize, NTSTATUS> {
    match res {
        Ok(ReadIntoOut::Filled(n)) => Ok(n),
        Ok(ReadIntoOut::Pending(fut)) => match block_on_cancellable(fut, cancel) {
            Some(Ok(bytes)) => {
                let copy_n = bytes.len().min(dst.len());
                dst[..copy_n].copy_from_slice(&bytes[..copy_n]);
                Ok(copy_n)
            }
            Some(Err(e)) => Err(map_vfs_err(&e)),
            None => Err(STATUS_CANCELLED),
        },
        Err(e) => Err(map_vfs_err(&e)),
    }
}

fn apply_set_attrs(
    state: &DokanyRuntimeState,
    file_name: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
    patch: BasicAttrPatch,
) -> NTSTATUS {
    let io_ctx = IoCtx::new(state.cancel.clone());
    if let Some(ctx) = unsafe { ctx_from_info(state, dokan_file_info) } {
        if let Some(handle) = ctx.write_handle_cloned() {
            return match drive_vfs(handle.set_basic_attrs(&io_ctx, patch), &state.cancel) {
                Ok(()) => STATUS_SUCCESS,
                Err(e) => map_vfs_err(&e),
            };
        }
        let p = ctx.current_path();
        return match drive_vfs(
            state.root.set_basic_attrs(&io_ctx, p.as_ref(), patch),
            &state.cancel,
        ) {
            Ok(()) => STATUS_SUCCESS,
            Err(e) => map_vfs_err(&e),
        };
    }
    let path = match unsafe { parse_dokan_path(file_name) } {
        Ok(p) => p,
        Err(e) => return map_vfs_err(&e),
    };
    match drive_vfs(
        state.root.set_basic_attrs(&io_ctx, path.as_ref(), patch),
        &state.cancel,
    ) {
        Ok(()) => STATUS_SUCCESS,
        Err(e) => map_vfs_err(&e),
    }
}

fn check_can_delete(
    file_name: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
    kind: DeleteKind,
) -> NTSTATUS {
    let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
        return STATUS_UNEXPECTED_IO_ERROR;
    };
    if state.read_only {
        return STATUS_MEDIA_WRITE_PROTECTED;
    }
    let path = if let Some(ctx) = unsafe { ctx_from_info(state, dokan_file_info) } {
        ctx.current_path()
    } else {
        match unsafe { parse_dokan_path(file_name) } {
            Ok(p) => p,
            Err(e) => return map_vfs_err(&e),
        }
    };
    let io_ctx = IoCtx::new(state.cancel.clone());
    // Pre-check only! Actual unlink runs in `cb_cleanup` when `delete_pending != 0`.
    match drive_vfs(
        state.root.check_deletable(&io_ctx, path.as_ref(), kind),
        &state.cancel,
    ) {
        Ok(()) => STATUS_SUCCESS,
        Err(e) => map_vfs_err(&e),
    }
}

fn ensure_write_handle(
    state: &DokanyRuntimeState,
    ctx: &DokanFileContext,
    io_ctx: &IoCtx,
) -> VfsResult<Arc<dyn MutableBlobHandle>> {
    if let Some(h) = ctx.write_handle_cloned() {
        return Ok(h);
    }
    let p = ctx.current_path();
    let (_, h) = drive_vfs(
        state
            .root
            .open_mutable(io_ctx, p.as_ref(), CreateDisposition::OpenExisting, true),
        &state.cancel,
    )?;
    let arc: Arc<dyn MutableBlobHandle> = Arc::from(h);
    let mut guard = ctx.data.lock();
    if let OpenData::Mutable(existing) = &*guard {
        return Ok(Arc::clone(existing));
    }
    *guard = OpenData::Mutable(Arc::clone(&arc));
    Ok(arc)
}

unsafe fn utf16_ptr_to_string(ptr: *const u16) -> VfsResult<String> {
    if ptr.is_null() {
        return Ok(String::new());
    }
    // SAFETY: Dokan passes NUL-terminated UTF-16 C strings.
    let cstr = unsafe { U16CStr::from_ptr_str(ptr) };
    if cstr.len() > 32_768 {
        return Err(VfsError::new(
            VfsErrorKind::NameTooLong,
            "UTF-16 path exceeds 32768 code units",
        ));
    }
    cstr.to_string()
        .map_err(|_| VfsError::invalid_path("invalid UTF-16 sequence in Dokan path"))
}

unsafe fn parse_dokan_path(ptr: *const u16) -> VfsResult<VfsPath> {
    let raw = unsafe { utf16_ptr_to_string(ptr)? };
    if raw.is_empty() || raw == "\\" || raw == "/" {
        return Ok(VfsPath::root());
    }
    VfsPath::parse_win32(&raw)
}

fn ts_to_filetime(ts: Option<Timestamp>) -> FILETIME {
    // 2024-01-01T00:00:00Z fallback so Explorer never chokes on 0 FILETIME.
    let ticks = ts
        .unwrap_or_else(|| Timestamp::new(1_704_067_200, 0))
        .to_windows_filetime();
    FILETIME {
        dwLowDateTime: (ticks & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    }
}

fn filetime_ptr_to_timestamp(ptr: *const FILETIME) -> Option<Timestamp> {
    if ptr.is_null() {
        return None;
    }
    let ft = unsafe { *ptr };
    let raw: u64 = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    if raw == 0 || raw == u64::MAX || raw == (u64::MAX - 1) {
        return None;
    }
    Timestamp::from_windows_filetime(raw)
}

fn meta_to_win_attrs(meta: &NodeMeta, vol_ro: bool) -> u32 {
    let mut attrs = if meta.is_dir() {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    if meta.readonly_attr || (vol_ro && !meta.is_dir()) {
        attrs |= FILE_ATTRIBUTE_READONLY;
        attrs &= !FILE_ATTRIBUTE_NORMAL;
    }
    attrs
}

fn fill_find_data_from_meta(meta: &NodeMeta, name_override: Option<&str>, vol_ro: bool) -> WIN32_FIND_DATAW {
    let mut fd: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    fd.dwFileAttributes = meta_to_win_attrs(meta, vol_ro);
    fd.ftCreationTime = ts_to_filetime(meta.timestamps.created.or(meta.timestamps.modified));
    fd.ftLastAccessTime = ts_to_filetime(meta.timestamps.accessed.or(meta.timestamps.modified));
    fd.ftLastWriteTime = ts_to_filetime(meta.timestamps.modified);
    let sz = meta.blob_size().unwrap_or(0);
    fd.nFileSizeHigh = (sz >> 32) as u32;
    fd.nFileSizeLow = (sz & 0xFFFF_FFFF) as u32;
    let name = name_override.unwrap_or(meta.canonical_name.as_ref());
    let mut i = 0usize;
    for unit in name.encode_utf16() {
        if i + 1 >= fd.cFileName.len() {
            break;
        }
        fd.cFileName[i] = unit;
        i += 1;
    }
    fd.cFileName[i] = 0;
    fd
}

fn copy_utf16_str(dst: *mut u16, cap_chars: u32, s: &str) {
    if dst.is_null() || cap_chars == 0 {
        return;
    }
    let max_chars = (cap_chars as usize).saturating_sub(1);
    let mut i = 0usize;
    for unit in s.encode_utf16() {
        if i >= max_chars {
            break;
        }
        unsafe {
            *dst.add(i) = unit;
        }
        i += 1;
    }
    unsafe {
        *dst.add(i) = 0;
    }
}

fn guard_status<F: FnOnce() -> NTSTATUS>(f: F) -> NTSTATUS {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(st) => st,
        Err(_) => {
            warn!("panic caught at Dokany FFI boundary");
            STATUS_UNEXPECTED_IO_ERROR
        }
    }
}

unsafe extern "system" fn cb_zw_create_file(
    file_name: *const u16,
    _security_context: PDOKAN_IO_SECURITY_CONTEXT,
    desired_access: u32,
    _file_attributes: u32,
    _share_access: u32,
    create_disposition: u32,
    create_options: u32,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        let path = match unsafe { parse_dokan_path(file_name) } {
            Ok(p) => p,
            Err(e) => return map_vfs_err(&e),
        };
        let io_ctx = IoCtx::new(state.cancel.clone());
        let want_dir = (create_options & FILE_DIRECTORY_FILE) != 0;
        let want_non_dir = (create_options & FILE_NON_DIRECTORY_FILE) != 0;
        let delete_on_close = (create_options & FILE_DELETE_ON_CLOSE) != 0;
        let wants_write = (desired_access
            & (GENERIC_WRITE | GENERIC_ALL | FILE_WRITE_DATA | FILE_APPEND_DATA))
            != 0;
        let wants_read = (desired_access & (GENERIC_READ | GENERIC_ALL | FILE_READ_DATA)) != 0;

        // 1. Root directory fast-path.
        if path.is_root() {
            if want_non_dir {
                return STATUS_FILE_IS_A_DIRECTORY;
            }
            if create_disposition == FILE_CREATE {
                return STATUS_OBJECT_NAME_COLLISION;
            }
            if let Err(st) = attach_dir_handle(state, dokan_file_info, path) {
                return st;
            }
            return if matches!(
                create_disposition,
                FILE_OPEN_IF | FILE_OVERWRITE_IF | FILE_SUPERSEDE
            ) {
                STATUS_OBJECT_NAME_COLLISION
            } else {
                STATUS_SUCCESS
            };
        }

        // 2. Directory creation (`FILE_DIRECTORY_FILE` + `FILE_CREATE` / `FILE_OPEN_IF`).
        if want_dir && matches!(create_disposition, FILE_CREATE | FILE_OPEN_IF) {
            if state.read_only {
                if create_disposition == FILE_OPEN_IF
                    && let Ok(meta) = drive_vfs(state.root.lookup(&io_ctx, path.as_ref()), &state.cancel)
                {
                    if !meta.is_dir() {
                        return STATUS_NOT_A_DIRECTORY;
                    }
                    if let Err(st) = attach_dir_handle(state, dokan_file_info, path) {
                        return st;
                    }
                    return STATUS_OBJECT_NAME_COLLISION;
                }
                return STATUS_MEDIA_WRITE_PROTECTED;
            }
            match drive_vfs(state.root.create_dir(&io_ctx, path.as_ref()), &state.cancel) {
                Ok(_) => {
                    if let Err(st) = attach_dir_handle(state, dokan_file_info, path) {
                        return st;
                    }
                    return STATUS_SUCCESS;
                }
                Err(e) if e.kind() == VfsErrorKind::AlreadyExists && create_disposition == FILE_OPEN_IF => {
                    match drive_vfs(state.root.lookup(&io_ctx, path.as_ref()), &state.cancel) {
                        Ok(meta) if meta.is_dir() => {
                            if let Err(st) = attach_dir_handle(state, dokan_file_info, path) {
                                return st;
                            }
                            return STATUS_OBJECT_NAME_COLLISION;
                        }
                        Ok(_) => return STATUS_NOT_A_DIRECTORY,
                        Err(e2) => return map_vfs_err(&e2),
                    }
                }
                Err(e) => return map_vfs_err(&e),
            }
        }

        // 3. Probe existing node metadata to distinguish dir vs file and track `already_existed`.
        let existing = match drive_vfs(state.root.lookup(&io_ctx, path.as_ref()), &state.cancel) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == VfsErrorKind::NotFound => None,
            Err(e) => return map_vfs_err(&e),
        };

        // 4. Existing directory open.
        if let Some(ref meta) = existing
            && meta.is_dir()
        {
            if want_non_dir {
                return STATUS_FILE_IS_A_DIRECTORY;
            }
            if create_disposition == FILE_CREATE {
                return STATUS_OBJECT_NAME_COLLISION;
            }
            if delete_on_close {
                if state.read_only {
                    return STATUS_MEDIA_WRITE_PROTECTED;
                }
                if let Err(e) = drive_vfs(
                    state
                        .root
                        .check_deletable(&io_ctx, path.as_ref(), DeleteKind::DirOnly),
                    &state.cancel,
                ) {
                    return map_vfs_err(&e);
                }
            }
            if let Err(st) = attach_dir_handle(state, dokan_file_info, path) {
                return st;
            }
            return if matches!(
                create_disposition,
                FILE_OPEN_IF | FILE_OVERWRITE_IF | FILE_SUPERSEDE
            ) {
                STATUS_OBJECT_NAME_COLLISION
            } else {
                STATUS_SUCCESS
            };
        }

        // 5. File open / create / overwrite.
        if want_dir {
            return if existing.is_some() {
                STATUS_NOT_A_DIRECTORY
            } else {
                STATUS_OBJECT_NAME_NOT_FOUND
            };
        }

        let already_existed = existing.is_some();
        let needs_create_or_truncate = matches!(
            create_disposition,
            FILE_CREATE | FILE_OVERWRITE | FILE_OVERWRITE_IF | FILE_SUPERSEDE
        ) || (create_disposition == FILE_OPEN_IF && !already_existed);

        if create_disposition == FILE_CREATE && already_existed {
            return STATUS_OBJECT_NAME_COLLISION;
        }
        if matches!(create_disposition, FILE_OPEN | FILE_OVERWRITE) && !already_existed {
            return STATUS_OBJECT_NAME_NOT_FOUND;
        }

        let needs_mutable = needs_create_or_truncate || wants_write;
        if (needs_mutable || delete_on_close) && state.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }

        if delete_on_close
            && already_existed
            && let Err(e) = drive_vfs(
                state
                    .root
                    .check_deletable(&io_ctx, path.as_ref(), DeleteKind::FileOnly),
                &state.cancel,
            )
        {
            return map_vfs_err(&e);
        }

        let ctx = if needs_mutable {
            let disp = match create_disposition {
                FILE_OPEN => CreateDisposition::OpenExisting,
                FILE_CREATE => CreateDisposition::CreateNew,
                FILE_OPEN_IF => CreateDisposition::OpenOrCreate,
                FILE_OVERWRITE => CreateDisposition::TruncateExisting,
                FILE_OVERWRITE_IF | FILE_SUPERSEDE => CreateDisposition::CreateOrTruncate,
                _ => CreateDisposition::OpenExisting,
            };
            let (_, handle) = match drive_vfs(
                state.root.open_mutable(&io_ctx, path.as_ref(), disp, true),
                &state.cancel,
            ) {
                Ok(v) => v,
                Err(e) => return map_vfs_err(&e),
            };
            DokanFileContext::new(path, false, OpenData::Mutable(Arc::from(handle)))
        } else if wants_read {
            let (_, plan) = match drive_vfs(state.root.open_read(&io_ctx, path.as_ref()), &state.cancel) {
                Ok(v) => v,
                Err(e) => return map_vfs_err(&e),
            };
            DokanFileContext::new(path, false, OpenData::Read(plan))
        } else {
            // Attribute-only / DELETE / MoveFile open: skip opening data handle!
            DokanFileContext::new(path, false, OpenData::None)
        };

        if let Err(st) = attach_handle(state, dokan_file_info, ctx, false) {
            return st;
        }
        if already_existed
            && matches!(
                create_disposition,
                FILE_OPEN_IF | FILE_OVERWRITE_IF | FILE_SUPERSEDE
            )
        {
            STATUS_OBJECT_NAME_COLLISION
        } else {
            STATUS_SUCCESS
        }
    })
}

unsafe extern "system" fn cb_cleanup(
    file_name: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return;
        };
        let delete_pending = unsafe { (*dokan_file_info).delete_pending != 0 };

        let (path, is_dir) = if let Some(ctx) = unsafe { ctx_from_info(state, dokan_file_info) } {
            // Always release open OS/mutable handles BEFORE executing DeletePending, while
            // keeping the slab entry intact until `cb_close_file` so post-cleanup paging I/O
            // can still resolve its context cleanly.
            ctx.release_handles();
            (ctx.current_path(), ctx.is_dir)
        } else {
            let p = match unsafe { parse_dokan_path(file_name) } {
                Ok(p) => p,
                Err(_) => return,
            };
            (p, unsafe { (*dokan_file_info).is_directory != 0 })
        };

        if delete_pending && !state.read_only && !path.is_root() {
            let io_ctx = IoCtx::new(state.cancel.clone());
            let kind = if is_dir {
                DeleteKind::DirOnly
            } else {
                DeleteKind::FileOnly
            };
            if let Err(e) =
                drive_vfs(state.root.delete(&io_ctx, path.as_ref(), kind), &state.cancel)
            {
                debug!(path = %path, error = %e, "Dokany Cleanup delete failed");
            }
        }
    }));
}

unsafe extern "system" fn cb_close_file(
    _file_name: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return;
        };
        // Non-blocking deferred removal: never spins if an in-flight `Entry` exists, and does NOT
        // zero `context` (which could collide with valid slot key `0` on a duplicate close —
        // `sharded_slab`'s generation counter already rejects duplicate `remove(key)` in O(1)).
        if let Ok(key) = usize::try_from(unsafe { (*dokan_file_info).context }) {
            let _ = state.handles.remove(key);
        }
    }));
}

unsafe extern "system" fn cb_read_file(
    file_name: *const u16,
    buffer: *mut c_void,
    buffer_length: u32,
    read_length: *mut u32,
    offset: i64,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        if !read_length.is_null() {
            unsafe {
                *read_length = 0;
            }
        }
        if buffer_length == 0 {
            return STATUS_SUCCESS;
        }
        if buffer.is_null() || offset < 0 {
            return STATUS_OBJECT_NAME_INVALID;
        }
        let dst = unsafe { std::slice::from_raw_parts_mut(buffer.cast::<u8>(), buffer_length as usize) };
        let io_ctx = IoCtx::new(state.cancel.clone());
        let off_u64 = offset as u64;
        let ctx_opt = unsafe { ctx_from_info(state, dokan_file_info) };

        // Single lock lookup for both mutable and read-only handles (no mutex held across I/O).
        let open_data = ctx_opt
            .as_ref()
            .map(|c| c.open_data_cloned())
            .unwrap_or(OpenData::None);

        let n = match open_data {
            OpenData::Mutable(handle) => {
                match finish_read_into(handle.read_into(&io_ctx, off_u64, dst), dst, &state.cancel)
                {
                    Ok(n) => n,
                    Err(st) => return st,
                }
            }
            OpenData::Read(plan) => match finish_read_into(
                BlobExecutor::read_into(&plan, &io_ctx, off_u64, dst),
                dst,
                &state.cancel,
            ) {
                Ok(n) => n,
                Err(st) => return st,
            },
            OpenData::None => {
                let path = if let Some(ref ctx) = ctx_opt {
                    ctx.current_path()
                } else {
                    match unsafe { parse_dokan_path(file_name) } {
                        Ok(p) => p,
                        Err(e) => return map_vfs_err(&e),
                    }
                };
                let plan = match drive_vfs(state.root.open_read(&io_ctx, path.as_ref()), &state.cancel) {
                    Ok((_, p)) => {
                        if let Some(ref ctx) = ctx_opt {
                            let mut g = ctx.data.lock();
                            if matches!(*g, OpenData::None) {
                                *g = OpenData::Read(p.clone());
                            }
                        }
                        p
                    }
                    Err(e) => return map_vfs_err(&e),
                };
                match finish_read_into(
                    BlobExecutor::read_into(&plan, &io_ctx, off_u64, dst),
                    dst,
                    &state.cancel,
                ) {
                    Ok(n) => n,
                    Err(st) => return st,
                }
            }
        };
        if !read_length.is_null() {
            unsafe {
                *read_length = n as u32;
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_write_file(
    file_name: *const u16,
    buffer: *const c_void,
    number_of_bytes_to_write: u32,
    number_of_bytes_written: *mut u32,
    offset: i64,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        if !number_of_bytes_written.is_null() {
            unsafe {
                *number_of_bytes_written = 0;
            }
        }
        if state.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if number_of_bytes_to_write == 0 {
            return STATUS_SUCCESS;
        }
        if buffer.is_null() {
            return STATUS_OBJECT_NAME_INVALID;
        }
        let data =
            unsafe { std::slice::from_raw_parts(buffer.cast::<u8>(), number_of_bytes_to_write as usize) };
        let append = unsafe { (*dokan_file_info).write_to_end_of_file != 0 } || offset < 0;
        let write_off = if append {
            WriteOffset::Append
        } else {
            WriteOffset::At(offset as u64)
        };
        let io_ctx = IoCtx::new(state.cancel.clone());

        if let Some(ctx) = unsafe { ctx_from_info(state, dokan_file_info) } {
            let handle = match ensure_write_handle(state, &ctx, &io_ctx) {
                Ok(h) => h,
                Err(e) => return map_vfs_err(&e),
            };
            match drive_vfs(handle.write_slice(&io_ctx, write_off, data), &state.cancel) {
                Ok(n) => {
                    if !number_of_bytes_written.is_null() {
                        unsafe {
                            *number_of_bytes_written = n as u32;
                        }
                    }
                    return STATUS_SUCCESS;
                }
                Err(e) => return map_vfs_err(&e),
            }
        }

        let path = match unsafe { parse_dokan_path(file_name) } {
            Ok(p) => p,
            Err(e) => return map_vfs_err(&e),
        };
        let (_, handle) = match drive_vfs(
            state
                .root
                .open_mutable(&io_ctx, path.as_ref(), CreateDisposition::OpenExisting, true),
            &state.cancel,
        ) {
            Ok(v) => v,
            Err(e) => return map_vfs_err(&e),
        };
        match drive_vfs(handle.write_slice(&io_ctx, write_off, data), &state.cancel) {
            Ok(n) => {
                if !number_of_bytes_written.is_null() {
                    unsafe {
                        *number_of_bytes_written = n as u32;
                    }
                }
                STATUS_SUCCESS
            }
            Err(e) => map_vfs_err(&e),
        }
    })
}

unsafe extern "system" fn cb_flush_file_buffers(
    _file_name: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        if let Some(ctx) = unsafe { ctx_from_info(state, dokan_file_info) }
            && let Some(handle) = ctx.write_handle_cloned()
        {
            let io_ctx = IoCtx::new(state.cancel.clone());
            return match drive_vfs(handle.flush(&io_ctx), &state.cancel) {
                Ok(()) => STATUS_SUCCESS,
                Err(e) => map_vfs_err(&e),
            };
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_get_file_information(
    file_name: *const u16,
    buffer: *mut BY_HANDLE_FILE_INFORMATION,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        if buffer.is_null() {
            return STATUS_OBJECT_NAME_INVALID;
        }
        let io_ctx = IoCtx::new(state.cancel.clone());
        let meta = if let Some(ctx) = unsafe { ctx_from_info(state, dokan_file_info) } {
            if let Some(handle) = ctx.write_handle_cloned() {
                match drive_vfs(handle.current_meta(&io_ctx), &state.cancel) {
                    Ok(m) => m,
                    Err(e) => return map_vfs_err(&e),
                }
            } else {
                let p = ctx.current_path();
                match drive_vfs(state.root.lookup(&io_ctx, p.as_ref()), &state.cancel) {
                    Ok(m) => m,
                    Err(e) => return map_vfs_err(&e),
                }
            }
        } else {
            let path = match unsafe { parse_dokan_path(file_name) } {
                Ok(p) => p,
                Err(e) => return map_vfs_err(&e),
            };
            match drive_vfs(state.root.lookup(&io_ctx, path.as_ref()), &state.cancel) {
                Ok(m) => m,
                Err(e) => return map_vfs_err(&e),
            }
        };

        let sz = meta.blob_size().unwrap_or(0);
        let idx = meta.key.as_u64();
        unsafe {
            *buffer = BY_HANDLE_FILE_INFORMATION {
                dwFileAttributes: meta_to_win_attrs(&meta, state.read_only),
                ftCreationTime: ts_to_filetime(meta.timestamps.created.or(meta.timestamps.modified)),
                ftLastAccessTime: ts_to_filetime(
                    meta.timestamps.accessed.or(meta.timestamps.modified),
                ),
                ftLastWriteTime: ts_to_filetime(meta.timestamps.modified),
                dwVolumeSerialNumber: state.volume_serial,
                nFileSizeHigh: (sz >> 32) as u32,
                nFileSizeLow: (sz & 0xFFFF_FFFF) as u32,
                nNumberOfLinks: 1,
                nFileIndexHigh: (idx >> 32) as u32,
                nFileIndexLow: (idx & 0xFFFF_FFFF) as u32,
            };
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_find_files(
    file_name: *const u16,
    fill_find_data: PFillFindData,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    static STAR_PATTERN: [u16; 2] = [b'*' as u16, 0];
    unsafe { cb_find_files_with_pattern(file_name, STAR_PATTERN.as_ptr(), fill_find_data, dokan_file_info) }
}

unsafe extern "system" fn cb_find_files_with_pattern(
    path_name: *const u16,
    search_pattern: *const u16,
    fill_find_data: PFillFindData,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        let dir_path = if let Some(ctx) = unsafe { ctx_from_info(state, dokan_file_info) } {
            ctx.current_path()
        } else {
            match unsafe { parse_dokan_path(path_name) } {
                Ok(p) => p,
                Err(e) => return map_vfs_err(&e),
            }
        };
        let pattern = match unsafe { utf16_ptr_to_string(search_pattern) } {
            Ok(s) => s,
            Err(e) => return map_vfs_err(&e),
        };
        let io_ctx = IoCtx::new(state.cancel.clone());
        let ignore_case: BOOL = i32::from(!state.case_sensitive);

        // 1. Exact single-name O(1) lookup() short-circuit (no NT wildcards `* ? < > "`).
        let has_wildcard = pattern.is_empty()
            || pattern
                .chars()
                .any(|c| matches!(c, '*' | '?' | '<' | '>' | '"'));
        if !has_wildcard
            && pattern != "."
            && pattern != ".."
            && let Ok(child_path) = dir_path.join_segment(&pattern)
        {
            match drive_vfs(state.root.lookup(&io_ctx, child_path.as_ref()), &state.cancel) {
                Ok(meta) => {
                    let fd = fill_find_data_from_meta(&meta, None, state.read_only);
                    unsafe {
                        let _ = fill_find_data(&fd, dokan_file_info);
                    }
                    return STATUS_SUCCESS;
                }
                Err(e) if e.kind() == VfsErrorKind::NotFound => return STATUS_SUCCESS,
                Err(e) => return map_vfs_err(&e),
            }
        }

        // 2. Wildcard / full enumeration: full NT FsRtlIsNameInExpression via DokanIsNameInExpression!
        let entries = match drive_vfs(state.root.list(&io_ctx, dir_path.as_ref(), None), &state.cancel) {
            Ok(v) => v,
            Err(e) => return map_vfs_err(&e),
        };

        let pat_w = U16CString::from_str(if pattern.is_empty() { "*" } else { &pattern })
            .map_err(|_| VfsError::invalid_path("invalid pattern"));
        let Ok(pat_w) = pat_w else {
            return STATUS_OBJECT_NAME_INVALID;
        };

        for meta in &entries {
            let Ok(name_w) = U16CString::from_str(meta.canonical_name.as_ref()) else {
                continue;
            };
            let matched = unsafe {
                (state.api.is_name_in_expression)(pat_w.as_ptr(), name_w.as_ptr(), ignore_case) != 0
            };
            if !matched {
                continue;
            }
            let fd = fill_find_data_from_meta(meta, None, state.read_only);
            let stop = unsafe { fill_find_data(&fd, dokan_file_info) };
            if stop != 0 {
                break;
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_set_file_attributes(
    file_name: *const u16,
    file_attributes: u32,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        if state.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if file_attributes == 0 {
            return STATUS_SUCCESS;
        }
        let patch = BasicAttrPatch {
            readonly_attr: Some((file_attributes & FILE_ATTRIBUTE_READONLY) != 0),
            ..Default::default()
        };
        apply_set_attrs(state, file_name, dokan_file_info, patch)
    })
}

unsafe extern "system" fn cb_set_file_time(
    file_name: *const u16,
    creation_time: *const FILETIME,
    last_access_time: *const FILETIME,
    last_write_time: *const FILETIME,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        if state.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let patch = BasicAttrPatch {
            created: filetime_ptr_to_timestamp(creation_time),
            accessed: filetime_ptr_to_timestamp(last_access_time),
            modified: filetime_ptr_to_timestamp(last_write_time),
            readonly_attr: None,
        };
        if patch.created.is_none() && patch.accessed.is_none() && patch.modified.is_none() {
            return STATUS_SUCCESS;
        }
        apply_set_attrs(state, file_name, dokan_file_info, patch)
    })
}

unsafe extern "system" fn cb_delete_file(
    file_name: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| check_can_delete(file_name, dokan_file_info, DeleteKind::FileOnly))
}

unsafe extern "system" fn cb_delete_directory(
    file_name: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| check_can_delete(file_name, dokan_file_info, DeleteKind::DirOnly))
}

unsafe extern "system" fn cb_move_file(
    file_name: *const u16,
    new_file_name: *const u16,
    replace_if_existing: BOOL,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        if state.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        let ctx_opt = unsafe { ctx_from_info(state, dokan_file_info) };
        let from = if let Some(ref ctx) = ctx_opt {
            ctx.current_path()
        } else {
            match unsafe { parse_dokan_path(file_name) } {
                Ok(p) => p,
                Err(e) => return map_vfs_err(&e),
            }
        };
        let to = match unsafe { parse_dokan_path(new_file_name) } {
            Ok(p) => p,
            Err(e) => return map_vfs_err(&e),
        };
        let io_ctx = IoCtx::new(state.cancel.clone());
        match drive_vfs(
            state
                .root
                .rename(&io_ctx, from.as_ref(), to.as_ref(), replace_if_existing != 0),
            &state.cancel,
        ) {
            Ok(()) => {
                if let Some(ref ctx) = ctx_opt {
                    *ctx.path.lock() = to;
                }
                STATUS_SUCCESS
            }
            Err(e) => map_vfs_err(&e),
        }
    })
}

unsafe extern "system" fn cb_set_end_of_file(
    file_name: *const u16,
    byte_offset: i64,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        if state.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if byte_offset < 0 {
            return STATUS_OBJECT_NAME_INVALID;
        }
        let new_len = byte_offset as u64;
        let io_ctx = IoCtx::new(state.cancel.clone());

        if let Some(ctx) = unsafe { ctx_from_info(state, dokan_file_info) } {
            let handle = match ensure_write_handle(state, &ctx, &io_ctx) {
                Ok(h) => h,
                Err(e) => return map_vfs_err(&e),
            };
            return match drive_vfs(handle.set_len(&io_ctx, new_len), &state.cancel) {
                Ok(()) => STATUS_SUCCESS,
                Err(e) => map_vfs_err(&e),
            };
        }

        let path = match unsafe { parse_dokan_path(file_name) } {
            Ok(p) => p,
            Err(e) => return map_vfs_err(&e),
        };
        let (_, handle) = match drive_vfs(
            state
                .root
                .open_mutable(&io_ctx, path.as_ref(), CreateDisposition::OpenExisting, true),
            &state.cancel,
        ) {
            Ok(v) => v,
            Err(e) => return map_vfs_err(&e),
        };
        match drive_vfs(handle.set_len(&io_ctx, new_len), &state.cancel) {
            Ok(()) => STATUS_SUCCESS,
            Err(e) => map_vfs_err(&e),
        }
    })
}

unsafe extern "system" fn cb_set_allocation_size(
    file_name: *const u16,
    alloc_size: i64,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        if state.read_only {
            return STATUS_MEDIA_WRITE_PROTECTED;
        }
        if alloc_size < 0 {
            return STATUS_OBJECT_NAME_INVALID;
        }
        let target = alloc_size as u64;
        let io_ctx = IoCtx::new(state.cancel.clone());
        let cur_len = if let Some(ctx) = unsafe { ctx_from_info(state, dokan_file_info) } {
            if let Some(h) = ctx.write_handle_cloned() {
                drive_vfs(h.current_meta(&io_ctx), &state.cancel)
                    .map(|m| m.blob_size().unwrap_or(0))
                    .unwrap_or(0)
            } else {
                let p = ctx.current_path();
                drive_vfs(state.root.lookup(&io_ctx, p.as_ref()), &state.cancel)
                    .map(|m| m.blob_size().unwrap_or(0))
                    .unwrap_or(0)
            }
        } else {
            return STATUS_SUCCESS;
        };
        if target < cur_len {
            return unsafe { cb_set_end_of_file(file_name, alloc_size, dokan_file_info) };
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_lock_file(
    _file_name: *const u16,
    _byte_offset: i64,
    _length: i64,
    _dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    STATUS_SUCCESS
}

unsafe extern "system" fn cb_unlock_file(
    _file_name: *const u16,
    _byte_offset: i64,
    _length: i64,
    _dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    STATUS_SUCCESS
}

unsafe extern "system" fn cb_get_disk_free_space(
    free_bytes_available: *mut u64,
    total_number_of_bytes: *mut u64,
    total_number_of_free_bytes: *mut u64,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        let io_ctx = IoCtx::new(state.cancel.clone());
        let hint = drive_maybe_async(state.root.volume_space_hint(&io_ctx), &state.cancel).flatten();
        let (total, free, avail) = if state.read_only {
            let total = hint.map(|h| h.total_bytes).unwrap_or(DEFAULT_FALLBACK_TOTAL_BYTES);
            (total, 0, 0)
        } else if let Some(h) = hint {
            (h.total_bytes, h.free_bytes, h.available_bytes)
        } else {
            (
                DEFAULT_FALLBACK_TOTAL_BYTES,
                DEFAULT_FALLBACK_FREE_BYTES,
                DEFAULT_FALLBACK_FREE_BYTES,
            )
        };
        if !free_bytes_available.is_null() {
            unsafe {
                *free_bytes_available = avail;
            }
        }
        if !total_number_of_bytes.is_null() {
            unsafe {
                *total_number_of_bytes = total;
            }
        }
        if !total_number_of_free_bytes.is_null() {
            unsafe {
                *total_number_of_free_bytes = free;
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_get_volume_information(
    volume_name_buffer: *mut u16,
    volume_name_size: u32,
    volume_serial_number: *mut u32,
    maximum_component_length: *mut u32,
    file_system_flags: *mut u32,
    file_system_name_buffer: *mut u16,
    file_system_name_size: u32,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        let Some(state) = (unsafe { state_from_info(dokan_file_info) }) else {
            return STATUS_UNEXPECTED_IO_ERROR;
        };
        copy_utf16_str(volume_name_buffer, volume_name_size, &state.volume_label);
        copy_utf16_str(file_system_name_buffer, file_system_name_size, "NTFS");
        if !volume_serial_number.is_null() {
            unsafe {
                *volume_serial_number = state.volume_serial;
            }
        }
        if !maximum_component_length.is_null() {
            unsafe {
                *maximum_component_length = 255;
            }
        }
        if !file_system_flags.is_null() {
            let mut flags = FILE_CASE_PRESERVED_NAMES | FILE_UNICODE_ON_DISK | FILE_PERSISTENT_ACLS;
            if state.case_sensitive {
                flags |= FILE_CASE_SENSITIVE_SEARCH;
            }
            if state.read_only {
                flags |= FILE_READ_ONLY_VOLUME;
            }
            unsafe {
                *file_system_flags = flags;
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_mounted(
    mount_point: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_status(|| {
        if let Some(state) = unsafe { state_from_info(dokan_file_info) } {
            let mp = unsafe { utf16_ptr_to_string(mount_point) }.unwrap_or_default();
            let mut g = state.lifecycle.lock();
            if matches!(*g, MountLifecycle::Pending) {
                *g = MountLifecycle::Mounted(mp);
                state.lifecycle_cv.notify_all();
            }
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_unmounted(dokan_file_info: *mut DOKAN_FILE_INFO) -> NTSTATUS {
    guard_status(|| {
        if let Some(state) = unsafe { state_from_info(dokan_file_info) } {
            {
                let mut g = state.lifecycle.lock();
                *g = MountLifecycle::Unmounted;
                state.lifecycle_cv.notify_all();
            }
            state.closed_signal.cancel();
        }
        STATUS_SUCCESS
    })
}

unsafe extern "system" fn cb_get_file_security(
    _file_name: *const u16,
    _security_information: *mut u32,
    _security_descriptor: *mut c_void,
    _buffer_length: u32,
    _length_needed: *mut u32,
    _dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    // Delegate to Dokany's built-in DefaultGetFileSecurity (current user + authenticated user SDDL).
    STATUS_NOT_IMPLEMENTED
}

unsafe extern "system" fn cb_set_file_security(
    _file_name: *const u16,
    _security_information: *mut u32,
    _security_descriptor: *mut c_void,
    _buffer_length: u32,
    _dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    STATUS_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use anymount_core::{LogicalRange, RangeLen, SyncBlobLeaf};

    struct DropCountingLeaf {
        drops: Arc<AtomicUsize>,
    }

    impl SyncBlobLeaf for DropCountingLeaf {
        fn read_at(&self, _ctx: &IoCtx, _offset: u64, _dst: &mut [u8]) -> VfsResult<usize> {
            Ok(0)
        }
    }

    impl Drop for DropCountingLeaf {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn handle_slab_reclaims_orphaned_contexts_and_guards_double_close() {
        let mut slab: Slab<DokanFileContext> = Slab::new();
        let drops = Arc::new(AtomicUsize::new(0));

        let make_ctx = |name: &str| {
            let leaf = Arc::new(DropCountingLeaf {
                drops: Arc::clone(&drops),
            });
            let plan = BlobPlan::from_sync_leaf(
                leaf,
                LogicalRange {
                    base_offset: 0,
                    len: RangeLen::Exact(64),
                },
            );
            DokanFileContext::new(VfsPath::parse_posix(name).unwrap(), false, OpenData::Read(plan))
        };

        // Note: key `0` is a legitimate first slab key (not a null sentinel).
        let id1 = slab.insert(make_ctx("a.bin")).expect("insert a");
        let id2 = slab.insert(make_ctx("b.bin")).expect("insert b");
        let id3 = slab.insert(make_ctx("c.bin")).expect("insert c");
        assert_ne!(id2, id1);
        assert_ne!(id3, id2);
        assert_eq!(slab.unique_iter().count(), 3);
        assert!(slab.get(999_999).is_none());

        // Normal CloseFile removes id1 and drops its BlobPlan immediately.
        assert!(slab.remove(id1));
        assert_eq!(drops.load(Ordering::Acquire), 1);

        // Duplicate CloseFile on the SAME key (even without zeroing `context`) is rejected by
        // `sharded_slab`'s generation counter (zero double-free / zero UB).
        assert!(!slab.remove(id1));
        assert!(slab.get(id1).is_none());

        // Simulate late concurrent callback holding `Entry` while CloseFile removes id2:
        // slot stays alive until the in-flight `Entry` drops (zero UAF), and `remove` never spins.
        let inflight = slab.get(id2).expect("id2 present");
        assert!(slab.remove(id2));
        assert_eq!(drops.load(Ordering::Acquire), 1);
        drop(inflight);
        assert_eq!(drops.load(Ordering::Acquire), 2);

        // Simulate force-unmount leaving id3 orphaned: replacing & dropping slab reclaims it.
        assert_eq!(slab.unique_iter().count(), 1);
        let drained = std::mem::replace(&mut slab, Slab::new());
        drop(drained);
        assert_eq!(slab.unique_iter().count(), 0);
        assert_eq!(drops.load(Ordering::Acquire), 3);
    }

    #[test]
    fn validate_directory_mountpoint_rejects_missing_file_and_nonempty_dir() {
        let base = std::env::temp_dir().join(format!(
            "anymount_dokany_mp_validate_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let missing = base.join("does_not_exist");
        assert_eq!(
            validate_directory_mountpoint(&missing.to_string_lossy())
                .unwrap_err()
                .kind(),
            VfsErrorKind::NotFound
        );

        let file_p = base.join("regular.txt");
        std::fs::write(&file_p, b"hi").unwrap();
        assert_eq!(
            validate_directory_mountpoint(&file_p.to_string_lossy())
                .unwrap_err()
                .kind(),
            VfsErrorKind::NotADirectory
        );

        let nonempty = base.join("nonempty");
        std::fs::create_dir_all(&nonempty).unwrap();
        std::fs::write(nonempty.join("child.txt"), b"x").unwrap();
        assert_eq!(
            validate_directory_mountpoint(&nonempty.to_string_lossy())
                .unwrap_err()
                .kind(),
            VfsErrorKind::DirectoryNotEmpty
        );

        let empty = base.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        validate_directory_mountpoint(&empty.to_string_lossy()).unwrap();

        let _ = std::fs::remove_dir_all(&base);
    }
}
} // mod win_runtime

#[cfg(windows)]
pub use win_runtime::{DokanySink, RunningDokany};

#[cfg(feature = "graph")]
mod graph_binding {
    use super::*;
    use anymount_core::SinkExecModel;
    use anymount_graph::{GraphError, GraphRegistry, SinkFactory, toml};

    #[derive(Debug)]
    struct DokanySinkFactory;

    impl SinkFactory for DokanySinkFactory {
        fn kind(&self) -> &str {
            "dokany"
        }

        fn exec_model(&self) -> SinkExecModel {
            SinkExecModel::SyncThreadPool
        }

        fn validate(&self, sink_id: &str, params: &toml::Table) -> Result<(), GraphError> {
            let p = DokanyConfig::from_table(sink_id, params)?;
            if p.mountpoint.trim().is_empty() {
                return Err(GraphError::InvalidParam {
                    id: sink_id.to_string(),
                    detail: "dokany.mountpoint must not be empty".to_string(),
                });
            }
            Ok(())
        }
    }

    /// Register the `"dokany"` sink factory into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry.register_sink(DokanySinkFactory);
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
