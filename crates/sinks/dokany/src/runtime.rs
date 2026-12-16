//! Windows Dokany 2.x mount lifecycle, pinned runtime state, handle slab, and `MaybeAsync` driver.

use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anymount_core::{
    BlobPlan, CancelToken, CancelledFuture, CaseSemantics, FsNode, MaybeAsync, Mutability,
    MutableBlobHandle, NodeMeta, VfsError, VfsErrorKind, VfsPath, VfsResult,
};
use futures_lite::future;
use parking_lot::{Condvar, Mutex};
use sharded_slab::Slab;
use tracing::{debug, info, warn};
use widestring::U16CString;
use windows_sys::Win32::Foundation::{
    NTSTATUS, STATUS_ACCESS_DENIED, STATUS_CANCELLED, STATUS_DELETE_PENDING,
    STATUS_DEVICE_NOT_READY, STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL,
    STATUS_FILE_CORRUPT_ERROR, STATUS_FILE_IS_A_DIRECTORY, STATUS_IO_TIMEOUT,
    STATUS_MEDIA_WRITE_PROTECTED, STATUS_NAME_TOO_LONG, STATUS_NOT_A_DIRECTORY,
    STATUS_NOT_SAME_DEVICE, STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION,
    STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
    STATUS_SHARING_VIOLATION, STATUS_UNEXPECTED_IO_ERROR,
};
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;

use crate::DokanyConfig;
use crate::callbacks::dokan_operations;
use dokan2_dl::{
    DOKAN_DRIVE_LETTER_ERROR, DOKAN_HANDLE, DOKAN_MINIMUM_VERSION, DOKAN_MOUNT_POINT_ERROR,
    DOKAN_OPERATIONS, DOKAN_OPTION_CASE_SENSITIVE, DOKAN_OPTION_CURRENT_SESSION,
    DOKAN_OPTION_DEBUG, DOKAN_OPTION_MOUNT_MANAGER, DOKAN_OPTION_STDERR,
    DOKAN_OPTION_WRITE_PROTECT, DOKAN_OPTIONS, DOKAN_SUCCESS, DokanApi,
    VOLUME_SECURITY_DESCRIPTOR_MAX_SIZE, dokan_error_name,
};

pub(crate) const DEFAULT_FALLBACK_FREE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub(crate) const DEFAULT_FALLBACK_TOTAL_BYTES: u64 = 32 * 1024 * 1024 * 1024;
const MOUNT_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Process-wide lock serializing `"auto"` drive-letter probe + mount so concurrent
/// `DokanySink::start` calls in the same process never race on the same letter.
static AUTO_MOUNT_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone)]
pub(crate) enum MountLifecycle {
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
///    `attach_handle` (returning `STATUS_INSUFFICIENT_RESOURCES` if the slab is full).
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
pub(crate) struct DokanyRuntimeState {
    pub(crate) api: &'static DokanApi,
    pub(crate) root: Arc<dyn FsNode>,
    pub(crate) cancel: CancelToken,
    pub(crate) closed_signal: CancelToken,
    pub(crate) volume_label: String,
    pub(crate) volume_serial: u32,
    pub(crate) read_only: bool,
    pub(crate) case_sensitive: bool,
    pub(crate) mount_point_w: U16CString,
    pub(crate) options: DOKAN_OPTIONS,
    pub(crate) operations: DOKAN_OPERATIONS,
    pub(crate) handles: Slab<DokanFileContext>,
    pub(crate) reclaimed_handles: AtomicUsize,
    pub(crate) lifecycle: Mutex<MountLifecycle>,
    pub(crate) lifecycle_cv: Condvar,
}

// SAFETY: DokanyRuntimeState is pinned in heap memory until DokanCloseHandle completes;
// all fields accessed across Dokan worker threads are immutable or internally synchronized.
unsafe impl Send for DokanyRuntimeState {}
unsafe impl Sync for DokanyRuntimeState {}

#[derive(Clone)]
pub(crate) enum OpenData {
    None,
    Read(BlobPlan),
    Mutable(Arc<dyn MutableBlobHandle>),
}

pub(crate) struct DokanFileContext {
    pub(crate) path: Mutex<VfsPath>,
    pub(crate) is_dir: bool,
    pub(crate) data: Mutex<OpenData>,
    /// Snapshot of [`NodeMeta`] captured during `cb_zw_create_file` on read-only mounts,
    /// eliminating a redundant second `FsNode::lookup` on immediate `cb_get_file_information`.
    pub(crate) cached_meta: Option<NodeMeta>,
}

impl DokanFileContext {
    pub(crate) fn new(path: VfsPath, is_dir: bool, data: OpenData) -> Self {
        Self {
            path: Mutex::new(path),
            is_dir,
            data: Mutex::new(data),
            cached_meta: None,
        }
    }

    pub(crate) fn with_cached_meta(mut self, meta: Option<NodeMeta>) -> Self {
        self.cached_meta = meta;
        self
    }

    pub(crate) fn current_path(&self) -> VfsPath {
        self.path.lock().clone()
    }

    pub(crate) fn open_data_cloned(&self) -> OpenData {
        self.data.lock().clone()
    }

    pub(crate) fn write_handle_cloned(&self) -> Option<Arc<dyn MutableBlobHandle>> {
        match &*self.data.lock() {
            OpenData::Mutable(h) => Some(Arc::clone(h)),
            _ => None,
        }
    }

    pub(crate) fn release_handles(&self) {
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

    pub fn is_read_only(&self) -> bool {
        self.state.read_only
    }

    pub fn is_case_sensitive(&self) -> bool {
        self.state.case_sensitive
    }

    pub fn volume_label(&self) -> &str {
        &self.state.volume_label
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
            drop(std::mem::replace(&mut s_mut.handles, Slab::new()));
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
        let (mut running, deadline) = if trimmed.eq_ignore_ascii_case("auto") {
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
                match start_at_mountpoint(api, dll_ver, Arc::clone(&root), &cfg, cancel.clone(), mp)
                {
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
            mounted.ok_or_else(|| {
                last_err.unwrap_or_else(|| {
                    VfsError::new(
                        VfsErrorKind::Busy,
                        "all free drive letters failed during Dokany auto mount",
                    )
                })
            })?
        } else {
            let resolved_mp = normalize_explicit_mountpoint(trimmed)?;
            if !is_drive_letter_mount(&resolved_mp) {
                validate_directory_mountpoint(&resolved_mp)?;
            }
            start_at_mountpoint(api, dll_ver, root, &cfg, cancel, resolved_mp).map_err(|(_, e)| e)?
        };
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
    let debug = cfg.debug || std::env::var_os("ANYMOUNT_DOKAN_DEBUG").is_some();
    let mount_manager = !(cfg.current_session && is_drive_letter);

    let mut opt_flags = 0u32;
    if debug {
        opt_flags |= DOKAN_OPTION_DEBUG | DOKAN_OPTION_STDERR;
    }
    if read_only {
        opt_flags |= DOKAN_OPTION_WRITE_PROTECT;
    }
    if case_sensitive {
        opt_flags |= DOKAN_OPTION_CASE_SENSITIVE;
    }
    if mount_manager {
        opt_flags |= DOKAN_OPTION_MOUNT_MANAGER;
    } else {
        opt_flags |= DOKAN_OPTION_CURRENT_SESSION;
    }

    let volume_serial = {
        let mut h: u32 = 0xA17B_1357;
        for b in cfg.volume_label.bytes().chain(resolved_mp.bytes()) {
            h = h.wrapping_mul(16_777_619) ^ (b as u32);
        }
        if h == 0 { 1 } else { h }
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
            volume_security_descriptor: [0u8; VOLUME_SECURITY_DESCRIPTOR_MAX_SIZE],
        },
        operations: dokan_operations(),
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

/// Dokany 2.x can deliver `Mounted` before the kernel VPB / I/O dispatcher finishes binding.
/// Probe root metadata O(1) until the mount serves requests.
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
            let flags = running.state.options.options;
            info!(
                mount_point = %running.mount_point,
                read_only = running.state.read_only,
                mount_manager = (flags & DOKAN_OPTION_MOUNT_MANAGER) != 0,
                debug = (flags & DOKAN_OPTION_DEBUG) != 0,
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
    let b = mp.as_bytes();
    matches!(b, [c, b':'] | [c, b':', b'\\' | b'/'] if c.is_ascii_alphabetic())
}

fn free_drive_letter_candidates() -> Vec<String> {
    // SAFETY: Win32 GetLogicalDrives returns 26-bit mask of occupied drive letters.
    let mask = unsafe { GetLogicalDrives() };
    (b'D'..=b'Z')
        .rev()
        .filter(|&letter| (mask & (1u32 << (letter - b'A'))) == 0)
        .map(|letter| format!("{}:\\", letter as char))
        .collect()
}

fn normalize_explicit_mountpoint(trimmed: &str) -> VfsResult<String> {
    if trimmed.is_empty() {
        return Err(VfsError::invalid_path("Dokany mountpoint must not be empty"));
    }
    let b = trimmed.as_bytes();
    if let [c] | [c, b':'] | [c, b':', b'\\' | b'/'] = b
        && c.is_ascii_alphabetic()
    {
        return Ok(format!("{}:\\", (*c as char).to_ascii_uppercase()));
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

/// Blocking driver for `MaybeAsync`:
/// - `Ready(v)` returns inline with 0 heap allocation / 0 lock (Sync Fast-Path).
/// - `Pending(fut)` blocks the Dokany worker thread while racing against `cancel.cancelled()`.
pub(crate) fn drive_maybe_async<T>(ma: MaybeAsync<T>, cancel: &CancelToken) -> Option<T> {
    match ma.try_into_ready() {
        Ok(v) => Some(v),
        Err(fut) => block_on_cancellable(fut, cancel),
    }
}

pub(crate) fn block_on_cancellable<F: Future>(fut: F, cancel: &CancelToken) -> Option<F::Output> {
    let cancel_fut = cancel.cancelled();
    future::block_on(future::or(
        async move { Some(fut.await) },
        async move {
            cancel_fut.await;
            None
        },
    ))
}

pub(crate) fn drive_vfs<T>(ma: MaybeAsync<VfsResult<T>>, cancel: &CancelToken) -> VfsResult<T> {
    drive_maybe_async(ma, cancel).unwrap_or_else(|| Err(VfsError::cancelled()))
}

pub(crate) fn map_vfs_err(err: &VfsError) -> NTSTATUS {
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

#[cfg(test)]
mod tests {
    use super::*;
    use anymount_core::{IoCtx, LogicalRange, RangeLen, SyncBlobReader};

    struct DropCountingLeaf {
        drops: Arc<AtomicUsize>,
    }

    impl SyncBlobReader for DropCountingLeaf {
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
            let plan = BlobPlan::from_sync_reader(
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
