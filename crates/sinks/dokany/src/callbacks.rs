//! Windows Dokany 2.x `DOKAN_OPERATIONS` C callbacks and Win32 metadata conversion helpers.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use anymount_core::{
    BasicAttrPatch, BlobExecutor, CancelToken, CreateDisposition, DeleteKind, IoCtx,
    MutableBlobHandle, NodeMeta, ReadIntoOut, Timestamp, VfsError, VfsErrorKind, VfsPath,
    VfsResult, WriteOffset,
};
use sharded_slab::Entry;
use tracing::{debug, warn};
use widestring::{U16CStr, U16CString};
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DELETE_ON_CLOSE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_OPEN_IF, FILE_OVERWRITE, FILE_OVERWRITE_IF, FILE_SUPERSEDE,
};
use windows_sys::Win32::Foundation::{
    FILETIME, GENERIC_ALL, GENERIC_READ, GENERIC_WRITE, NTSTATUS, STATUS_CANCELLED,
    STATUS_FILE_IS_A_DIRECTORY, STATUS_INSUFFICIENT_RESOURCES, STATUS_MEDIA_WRITE_PROTECTED,
    STATUS_NOT_A_DIRECTORY, STATUS_NOT_IMPLEMENTED, STATUS_OBJECT_NAME_COLLISION,
    STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_SUCCESS,
    STATUS_UNEXPECTED_IO_ERROR,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_READ_DATA, FILE_WRITE_DATA, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::SystemServices::{
    FILE_CASE_PRESERVED_NAMES, FILE_CASE_SENSITIVE_SEARCH, FILE_PERSISTENT_ACLS,
    FILE_READ_ONLY_VOLUME, FILE_UNICODE_ON_DISK,
};
use windows_sys::core::BOOL;

use dokan2_dl::{DOKAN_FILE_INFO, DOKAN_OPERATIONS, PDOKAN_IO_SECURITY_CONTEXT, PFillFindData};
use crate::runtime::{
    DEFAULT_FALLBACK_FREE_BYTES, DEFAULT_FALLBACK_TOTAL_BYTES, DokanFileContext,
    DokanyRuntimeState, MountLifecycle, OpenData, block_on_cancellable, drive_maybe_async,
    drive_vfs, map_vfs_err,
};

struct NtErr(NTSTATUS);

impl From<NTSTATUS> for NtErr {
    #[inline]
    fn from(st: NTSTATUS) -> Self {
        Self(st)
    }
}

impl From<VfsError> for NtErr {
    #[inline]
    fn from(err: VfsError) -> Self {
        Self(map_vfs_err(&err))
    }
}

type DokanResult<T = NTSTATUS> = Result<T, NtErr>;

pub(crate) fn dokan_operations() -> DOKAN_OPERATIONS {
    DOKAN_OPERATIONS {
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
    }
}

fn guard_dokan<F>(info: *mut DOKAN_FILE_INFO, f: F) -> NTSTATUS
where
    F: FnOnce(&DokanyRuntimeState) -> DokanResult<NTSTATUS>,
{
    match catch_unwind(AssertUnwindSafe(|| {
        let state = unsafe { state_from_info(info) }.ok_or(NtErr(STATUS_UNEXPECTED_IO_ERROR))?;
        f(state)
    })) {
        Ok(Ok(st)) | Ok(Err(NtErr(st))) => st,
        Err(_) => {
            warn!("panic caught at Dokany FFI boundary");
            STATUS_UNEXPECTED_IO_ERROR
        }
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
    (!ptr.is_null()).then(|| unsafe { &*ptr })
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
unsafe fn resolve_path(
    state: &DokanyRuntimeState,
    file_name: *const u16,
    info: *mut DOKAN_FILE_INFO,
) -> DokanResult<VfsPath> {
    if let Some(ctx) = unsafe { ctx_from_info(state, info) } {
        Ok(ctx.current_path())
    } else {
        Ok(unsafe { parse_dokan_path(file_name) }?)
    }
}

#[inline]
fn attach_handle(
    state: &DokanyRuntimeState,
    dokan_file_info: *mut DOKAN_FILE_INFO,
    ctx: DokanFileContext,
    is_dir: bool,
) -> DokanResult<()> {
    let Some(key) = state.handles.insert(ctx) else {
        warn!("Dokany handle slab exhausted (max concurrent threads or pages reached)");
        return Err(NtErr(STATUS_INSUFFICIENT_RESOURCES));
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
    cached_meta: Option<NodeMeta>,
) -> DokanResult<()> {
    let cached = if state.read_only { cached_meta } else { None };
    attach_handle(
        state,
        dokan_file_info,
        DokanFileContext::new(path, true, OpenData::None).with_cached_meta(cached),
        true,
    )
}

#[inline]
fn existing_open_status(create_disposition: u32) -> NTSTATUS {
    if matches!(
        create_disposition,
        FILE_OPEN_IF | FILE_OVERWRITE_IF | FILE_SUPERSEDE
    ) {
        STATUS_OBJECT_NAME_COLLISION
    } else {
        STATUS_SUCCESS
    }
}

fn finish_read_into(
    res: VfsResult<ReadIntoOut>,
    dst: &mut [u8],
    cancel: &CancelToken,
) -> DokanResult<usize> {
    match res? {
        ReadIntoOut::Filled(n) => Ok(n),
        ReadIntoOut::Pending(fut) => match block_on_cancellable(fut, cancel) {
            Some(Ok(bytes)) => {
                let copy_n = bytes.len().min(dst.len());
                dst[..copy_n].copy_from_slice(&bytes[..copy_n]);
                Ok(copy_n)
            }
            Some(Err(e)) => Err(e.into()),
            None => Err(STATUS_CANCELLED.into()),
        },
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

unsafe fn open_or_ensure_write_handle(
    state: &DokanyRuntimeState,
    file_name: *const u16,
    info: *mut DOKAN_FILE_INFO,
    io_ctx: &IoCtx,
) -> DokanResult<Arc<dyn MutableBlobHandle>> {
    if let Some(ctx) = unsafe { ctx_from_info(state, info) } {
        return Ok(ensure_write_handle(state, &ctx, io_ctx)?);
    }
    let path = unsafe { parse_dokan_path(file_name) }?;
    let (_, handle) = drive_vfs(
        state
            .root
            .open_mutable(io_ctx, path.as_ref(), CreateDisposition::OpenExisting, true),
        &state.cancel,
    )?;
    Ok(Arc::from(handle))
}

unsafe fn query_meta(
    state: &DokanyRuntimeState,
    file_name: *const u16,
    info: *mut DOKAN_FILE_INFO,
    io_ctx: &IoCtx,
) -> DokanResult<NodeMeta> {
    if let Some(ctx) = unsafe { ctx_from_info(state, info) } {
        if let Some(handle) = ctx.write_handle_cloned() {
            return Ok(drive_vfs(handle.current_meta(io_ctx), &state.cancel)?);
        }
        if state.read_only
            && let Some(ref meta) = ctx.cached_meta
        {
            return Ok(meta.clone());
        }
        let p = ctx.current_path();
        return Ok(drive_vfs(state.root.lookup(io_ctx, p.as_ref()), &state.cancel)?);
    }
    let path = unsafe { parse_dokan_path(file_name) }?;
    Ok(drive_vfs(state.root.lookup(io_ctx, path.as_ref()), &state.cancel)?)
}

fn apply_set_attrs(
    state: &DokanyRuntimeState,
    file_name: *const u16,
    info: *mut DOKAN_FILE_INFO,
    patch: BasicAttrPatch,
) -> DokanResult<NTSTATUS> {
    let io_ctx = IoCtx::new(state.cancel.clone());
    if let Some(ctx) = unsafe { ctx_from_info(state, info) } {
        if let Some(handle) = ctx.write_handle_cloned() {
            drive_vfs(handle.set_basic_attrs(&io_ctx, patch), &state.cancel)?;
            return Ok(STATUS_SUCCESS);
        }
        let p = ctx.current_path();
        drive_vfs(state.root.set_basic_attrs(&io_ctx, p.as_ref(), patch), &state.cancel)?;
        return Ok(STATUS_SUCCESS);
    }
    let path = unsafe { parse_dokan_path(file_name) }?;
    drive_vfs(state.root.set_basic_attrs(&io_ctx, path.as_ref(), patch), &state.cancel)?;
    Ok(STATUS_SUCCESS)
}

fn check_can_delete(
    state: &DokanyRuntimeState,
    file_name: *const u16,
    info: *mut DOKAN_FILE_INFO,
    kind: DeleteKind,
) -> DokanResult<NTSTATUS> {
    if state.read_only {
        return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
    }
    let path = unsafe { resolve_path(state, file_name, info) }?;
    let io_ctx = IoCtx::new(state.cancel.clone());
    // Pre-check only! Actual unlink runs in `cb_cleanup` when `delete_pending != 0`.
    drive_vfs(state.root.check_deletable(&io_ctx, path.as_ref(), kind), &state.cancel)?;
    Ok(STATUS_SUCCESS)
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
    // Reject NTFS Alternate Data Stream syntax (`file.txt:Zone.Identifier`, `file.txt::$DATA`):
    // Dokany does not advertise `FILE_NAMED_STREAMS`, and forwarding `:` into VFS lets `::$DATA`
    // alias files on NTFS and bypass path-based operators.
    if raw.contains(':') {
        return Err(VfsError::invalid_path(
            "NTFS alternate data streams (':') are not supported",
        ));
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

fn fill_find_data_from_meta(meta: &NodeMeta, vol_ro: bool) -> WIN32_FIND_DATAW {
    let mut fd: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    fd.dwFileAttributes = meta_to_win_attrs(meta, vol_ro);
    fd.ftCreationTime = ts_to_filetime(meta.timestamps.created.or(meta.timestamps.modified));
    fd.ftLastAccessTime = ts_to_filetime(meta.timestamps.accessed.or(meta.timestamps.modified));
    fd.ftLastWriteTime = ts_to_filetime(meta.timestamps.modified);
    let sz = meta.blob_size().unwrap_or(0);
    fd.nFileSizeHigh = (sz >> 32) as u32;
    fd.nFileSizeLow = (sz & 0xFFFF_FFFF) as u32;
    copy_utf16_str(
        fd.cFileName.as_mut_ptr(),
        fd.cFileName.len() as u32,
        meta.canonical_name.as_ref(),
    );
    fd
}

fn copy_utf16_str(dst: *mut u16, cap_chars: u32, s: &str) {
    if dst.is_null() || cap_chars == 0 {
        return;
    }
    let max_chars = (cap_chars as usize).saturating_sub(1);
    let mut i = 0usize;
    for unit in s.encode_utf16().take(max_chars) {
        unsafe {
            *dst.add(i) = unit;
        }
        i += 1;
    }
    unsafe {
        *dst.add(i) = 0;
    }
}

// ============================================================================
// Dokany 2.x FFI Callbacks
// ============================================================================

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
    guard_dokan(dokan_file_info, |state| {
        let path = unsafe { parse_dokan_path(file_name) }?;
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
                return Err(STATUS_FILE_IS_A_DIRECTORY.into());
            }
            if create_disposition == FILE_CREATE {
                return Err(STATUS_OBJECT_NAME_COLLISION.into());
            }
            attach_dir_handle(state, dokan_file_info, path, None)?;
            return Ok(existing_open_status(create_disposition));
        }

        // 2. Directory creation (`FILE_DIRECTORY_FILE` + `FILE_CREATE` / `FILE_OPEN_IF`).
        if want_dir && matches!(create_disposition, FILE_CREATE | FILE_OPEN_IF) {
            if state.read_only {
                if create_disposition == FILE_OPEN_IF
                    && let Ok(meta) = drive_vfs(state.root.lookup(&io_ctx, path.as_ref()), &state.cancel)
                {
                    if !meta.is_dir() {
                        return Err(STATUS_NOT_A_DIRECTORY.into());
                    }
                    attach_dir_handle(state, dokan_file_info, path, Some(meta))?;
                    return Ok(STATUS_OBJECT_NAME_COLLISION);
                }
                return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
            }
            match drive_vfs(state.root.create_dir(&io_ctx, path.as_ref()), &state.cancel) {
                Ok(_) => {
                    attach_dir_handle(state, dokan_file_info, path, None)?;
                    return Ok(STATUS_SUCCESS);
                }
                Err(e)
                    if e.kind() == VfsErrorKind::AlreadyExists
                        && create_disposition == FILE_OPEN_IF =>
                {
                    let meta = drive_vfs(state.root.lookup(&io_ctx, path.as_ref()), &state.cancel)?;
                    if !meta.is_dir() {
                        return Err(STATUS_NOT_A_DIRECTORY.into());
                    }
                    attach_dir_handle(state, dokan_file_info, path, None)?;
                    return Ok(STATUS_OBJECT_NAME_COLLISION);
                }
                Err(e) => return Err(e.into()),
            }
        }

        // 3a. Existing read-only file open fast path: call `open_read` directly in one VFS
        //     traversal instead of running both `lookup` and `open_read`.
        if create_disposition == FILE_OPEN
            && wants_read
            && !wants_write
            && !delete_on_close
            && !want_dir
        {
            match drive_vfs(state.root.open_read(&io_ctx, path.as_ref()), &state.cancel) {
                Ok((meta, plan)) => {
                    let cached_meta = state.read_only.then_some(meta);
                    attach_handle(
                        state,
                        dokan_file_info,
                        DokanFileContext::new(path, false, OpenData::Read(plan))
                            .with_cached_meta(cached_meta),
                        false,
                    )?;
                    return Ok(STATUS_SUCCESS);
                }
                Err(e) if e.kind() == VfsErrorKind::IsADirectory => {
                    if want_non_dir {
                        return Err(STATUS_FILE_IS_A_DIRECTORY.into());
                    }
                    // Fall through to step 3/4 so directory open attaches `dir_meta` cleanly.
                }
                Err(e) => return Err(e.into()),
            }
        }

        // 3. Probe existing node metadata to distinguish dir vs file and track `already_existed`.
        let existing = match drive_vfs(state.root.lookup(&io_ctx, path.as_ref()), &state.cancel) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == VfsErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };

        // 4. Existing directory open.
        if existing.as_ref().is_some_and(NodeMeta::is_dir) {
            if want_non_dir {
                return Err(STATUS_FILE_IS_A_DIRECTORY.into());
            }
            if create_disposition == FILE_CREATE {
                return Err(STATUS_OBJECT_NAME_COLLISION.into());
            }
            if delete_on_close {
                if state.read_only {
                    return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
                }
                drive_vfs(
                    state
                        .root
                        .check_deletable(&io_ctx, path.as_ref(), DeleteKind::DirOnly),
                    &state.cancel,
                )?;
            }
            attach_dir_handle(state, dokan_file_info, path, existing)?;
            return Ok(existing_open_status(create_disposition));
        }

        // 5. File open / create / overwrite.
        if want_dir {
            return Err(if existing.is_some() {
                STATUS_NOT_A_DIRECTORY
            } else {
                STATUS_OBJECT_NAME_NOT_FOUND
            }
            .into());
        }

        let already_existed = existing.is_some();
        let needs_create_or_truncate = matches!(
            create_disposition,
            FILE_CREATE | FILE_OVERWRITE | FILE_OVERWRITE_IF | FILE_SUPERSEDE
        ) || (create_disposition == FILE_OPEN_IF && !already_existed);

        if create_disposition == FILE_CREATE && already_existed {
            return Err(STATUS_OBJECT_NAME_COLLISION.into());
        }
        if matches!(create_disposition, FILE_OPEN | FILE_OVERWRITE) && !already_existed {
            return Err(STATUS_OBJECT_NAME_NOT_FOUND.into());
        }

        let needs_mutable = needs_create_or_truncate || wants_write;
        if (needs_mutable || delete_on_close) && state.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }

        if delete_on_close && already_existed {
            drive_vfs(
                state
                    .root
                    .check_deletable(&io_ctx, path.as_ref(), DeleteKind::FileOnly),
                &state.cancel,
            )?;
        }

        let (data, open_meta) = if needs_mutable {
            let disp = match create_disposition {
                FILE_CREATE => CreateDisposition::CreateNew,
                FILE_OPEN_IF => CreateDisposition::OpenOrCreate,
                FILE_OVERWRITE => CreateDisposition::TruncateExisting,
                FILE_OVERWRITE_IF | FILE_SUPERSEDE => CreateDisposition::CreateOrTruncate,
                _ => CreateDisposition::OpenExisting,
            };
            let (_, handle) = drive_vfs(
                state.root.open_mutable(&io_ctx, path.as_ref(), disp, true),
                &state.cancel,
            )?;
            (OpenData::Mutable(Arc::from(handle)), None)
        } else if wants_read {
            let (meta, plan) = drive_vfs(state.root.open_read(&io_ctx, path.as_ref()), &state.cancel)?;
            (OpenData::Read(plan), Some(meta))
        } else {
            // Attribute-only / DELETE / MoveFile open: skip opening data handle!
            (OpenData::None, None)
        };

        let cached_meta = if state.read_only {
            open_meta.or(existing)
        } else {
            None
        };
        attach_handle(
            state,
            dokan_file_info,
            DokanFileContext::new(path, false, data).with_cached_meta(cached_meta),
            false,
        )?;
        Ok(if already_existed {
            existing_open_status(create_disposition)
        } else {
            STATUS_SUCCESS
        })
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
            // keeping the slab entry intact until `cb_close_file` for post-cleanup paging I/O.
            ctx.release_handles();
            (ctx.current_path(), ctx.is_dir)
        } else if let Ok(p) = unsafe { parse_dokan_path(file_name) } {
            (p, unsafe { (*dokan_file_info).is_directory != 0 })
        } else {
            return;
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
        // Non-blocking deferred removal without zeroing `context` (generation counter rejects
        // duplicate `remove(key)` in O(1) even for valid slot key `0`).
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
    guard_dokan(dokan_file_info, |state| {
        if !read_length.is_null() {
            unsafe { *read_length = 0 };
        }
        if buffer_length == 0 {
            return Ok(STATUS_SUCCESS);
        }
        if buffer.is_null() || offset < 0 {
            return Err(STATUS_OBJECT_NAME_INVALID.into());
        }
        let dst =
            unsafe { std::slice::from_raw_parts_mut(buffer.cast::<u8>(), buffer_length as usize) };
        let io_ctx = IoCtx::new(state.cancel.clone());
        let off_u64 = offset as u64;
        let ctx_opt = unsafe { ctx_from_info(state, dokan_file_info) };
        let open_data = ctx_opt
            .as_ref()
            .map(|c| c.open_data_cloned())
            .unwrap_or(OpenData::None);

        let n = match open_data {
            OpenData::Mutable(handle) => {
                finish_read_into(handle.read_into(&io_ctx, off_u64, dst), dst, &state.cancel)?
            }
            OpenData::Read(plan) => finish_read_into(
                BlobExecutor::read_into(&plan, &io_ctx, off_u64, dst),
                dst,
                &state.cancel,
            )?,
            OpenData::None => {
                let path = match &ctx_opt {
                    Some(ctx) => ctx.current_path(),
                    None => unsafe { parse_dokan_path(file_name) }?,
                };
                let (_, plan) = drive_vfs(state.root.open_read(&io_ctx, path.as_ref()), &state.cancel)?;
                if let Some(ref ctx) = ctx_opt {
                    let mut g = ctx.data.lock();
                    if matches!(*g, OpenData::None) {
                        *g = OpenData::Read(plan.clone());
                    }
                }
                finish_read_into(
                    BlobExecutor::read_into(&plan, &io_ctx, off_u64, dst),
                    dst,
                    &state.cancel,
                )?
            }
        };
        if !read_length.is_null() {
            unsafe { *read_length = n as u32 };
        }
        Ok(STATUS_SUCCESS)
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
    guard_dokan(dokan_file_info, |state| {
        if !number_of_bytes_written.is_null() {
            unsafe { *number_of_bytes_written = 0 };
        }
        if state.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        if number_of_bytes_to_write == 0 {
            return Ok(STATUS_SUCCESS);
        }
        if buffer.is_null() {
            return Err(STATUS_OBJECT_NAME_INVALID.into());
        }
        let data = unsafe {
            std::slice::from_raw_parts(buffer.cast::<u8>(), number_of_bytes_to_write as usize)
        };
        let append = unsafe { (*dokan_file_info).write_to_end_of_file != 0 } || offset < 0;
        let write_off = if append {
            WriteOffset::Append
        } else {
            WriteOffset::At(offset as u64)
        };
        let io_ctx = IoCtx::new(state.cancel.clone());
        let handle = unsafe { open_or_ensure_write_handle(state, file_name, dokan_file_info, &io_ctx) }?;
        let n = drive_vfs(handle.write_slice(&io_ctx, write_off, data), &state.cancel)?;
        if !number_of_bytes_written.is_null() {
            unsafe { *number_of_bytes_written = n as u32 };
        }
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn cb_flush_file_buffers(
    _file_name: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        if let Some(ctx) = unsafe { ctx_from_info(state, dokan_file_info) }
            && let Some(handle) = ctx.write_handle_cloned()
        {
            let io_ctx = IoCtx::new(state.cancel.clone());
            drive_vfs(handle.flush(&io_ctx), &state.cancel)?;
        }
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn cb_get_file_information(
    file_name: *const u16,
    buffer: *mut BY_HANDLE_FILE_INFORMATION,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        if buffer.is_null() {
            return Err(STATUS_OBJECT_NAME_INVALID.into());
        }
        let io_ctx = IoCtx::new(state.cancel.clone());
        let meta = unsafe { query_meta(state, file_name, dokan_file_info, &io_ctx) }?;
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
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn cb_find_files(
    file_name: *const u16,
    fill_find_data: PFillFindData,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    static STAR_PATTERN: [u16; 2] = [b'*' as u16, 0];
    unsafe {
        cb_find_files_with_pattern(file_name, STAR_PATTERN.as_ptr(), fill_find_data, dokan_file_info)
    }
}

unsafe extern "system" fn cb_find_files_with_pattern(
    path_name: *const u16,
    search_pattern: *const u16,
    fill_find_data: PFillFindData,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        let dir_path = unsafe { resolve_path(state, path_name, dokan_file_info) }?;
        let pattern = unsafe { utf16_ptr_to_string(search_pattern) }?;
        // NTFS alternate data stream queries (`foo:bar`, `::$DATA`) never exist in VFS.
        if pattern.contains(':') {
            return Ok(STATUS_SUCCESS);
        }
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
                    let fd = fill_find_data_from_meta(&meta, state.read_only);
                    unsafe {
                        let _ = fill_find_data(&fd, dokan_file_info);
                    }
                    return Ok(STATUS_SUCCESS);
                }
                Err(e) if e.kind() == VfsErrorKind::NotFound => return Ok(STATUS_SUCCESS),
                Err(e) => return Err(e.into()),
            }
        }

        // 2. Wildcard / full enumeration: NT FsRtlIsNameInExpression via DokanIsNameInExpression.
        let entries = drive_vfs(state.root.list(&io_ctx, dir_path.as_ref(), None), &state.cancel)?;
        let pat_w = U16CString::from_str(if pattern.is_empty() { "*" } else { &pattern })
            .map_err(|_| NtErr(STATUS_OBJECT_NAME_INVALID))?;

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
            let fd = fill_find_data_from_meta(meta, state.read_only);
            if unsafe { fill_find_data(&fd, dokan_file_info) } != 0 {
                break;
            }
        }
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn cb_set_file_attributes(
    file_name: *const u16,
    file_attributes: u32,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        if state.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        if file_attributes == 0 {
            return Ok(STATUS_SUCCESS);
        }
        apply_set_attrs(
            state,
            file_name,
            dokan_file_info,
            BasicAttrPatch {
                readonly_attr: Some((file_attributes & FILE_ATTRIBUTE_READONLY) != 0),
                ..Default::default()
            },
        )
    })
}

unsafe extern "system" fn cb_set_file_time(
    file_name: *const u16,
    creation_time: *const FILETIME,
    last_access_time: *const FILETIME,
    last_write_time: *const FILETIME,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        if state.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        let patch = BasicAttrPatch {
            created: filetime_ptr_to_timestamp(creation_time),
            accessed: filetime_ptr_to_timestamp(last_access_time),
            modified: filetime_ptr_to_timestamp(last_write_time),
            readonly_attr: None,
        };
        if patch.created.is_none() && patch.accessed.is_none() && patch.modified.is_none() {
            return Ok(STATUS_SUCCESS);
        }
        apply_set_attrs(state, file_name, dokan_file_info, patch)
    })
}

unsafe extern "system" fn cb_delete_file(
    file_name: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        check_can_delete(state, file_name, dokan_file_info, DeleteKind::FileOnly)
    })
}

unsafe extern "system" fn cb_delete_directory(
    file_name: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        check_can_delete(state, file_name, dokan_file_info, DeleteKind::DirOnly)
    })
}

unsafe extern "system" fn cb_move_file(
    file_name: *const u16,
    new_file_name: *const u16,
    replace_if_existing: BOOL,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        if state.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        let ctx_opt = unsafe { ctx_from_info(state, dokan_file_info) };
        let from = match &ctx_opt {
            Some(ctx) => ctx.current_path(),
            None => unsafe { parse_dokan_path(file_name) }?,
        };
        let to = unsafe { parse_dokan_path(new_file_name) }?;
        let io_ctx = IoCtx::new(state.cancel.clone());
        drive_vfs(
            state
                .root
                .rename(&io_ctx, from.as_ref(), to.as_ref(), replace_if_existing != 0),
            &state.cancel,
        )?;
        if let Some(ref ctx) = ctx_opt {
            *ctx.path.lock() = to;
        }
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn cb_set_end_of_file(
    file_name: *const u16,
    byte_offset: i64,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        if state.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        if byte_offset < 0 {
            return Err(STATUS_OBJECT_NAME_INVALID.into());
        }
        let io_ctx = IoCtx::new(state.cancel.clone());
        let handle = unsafe { open_or_ensure_write_handle(state, file_name, dokan_file_info, &io_ctx) }?;
        drive_vfs(handle.set_len(&io_ctx, byte_offset as u64), &state.cancel)?;
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn cb_set_allocation_size(
    file_name: *const u16,
    alloc_size: i64,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        if state.read_only {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        if alloc_size < 0 {
            return Err(STATUS_OBJECT_NAME_INVALID.into());
        }
        if unsafe { ctx_from_info(state, dokan_file_info) }.is_none() {
            return Ok(STATUS_SUCCESS);
        }
        let io_ctx = IoCtx::new(state.cancel.clone());
        let cur_len = unsafe { query_meta(state, file_name, dokan_file_info, &io_ctx) }
            .ok()
            .and_then(|m| m.blob_size())
            .unwrap_or(0);
        if (alloc_size as u64) < cur_len {
            let handle =
                unsafe { open_or_ensure_write_handle(state, file_name, dokan_file_info, &io_ctx) }?;
            drive_vfs(handle.set_len(&io_ctx, alloc_size as u64), &state.cancel)?;
        }
        Ok(STATUS_SUCCESS)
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
    guard_dokan(dokan_file_info, |state| {
        let io_ctx = IoCtx::new(state.cancel.clone());
        let hint = drive_maybe_async(state.root.volume_space_hint(&io_ctx), &state.cancel).flatten();
        let (total, free, avail) = if state.read_only {
            (hint.map(|h| h.total_bytes).unwrap_or(DEFAULT_FALLBACK_TOTAL_BYTES), 0, 0)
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
            unsafe { *free_bytes_available = avail };
        }
        if !total_number_of_bytes.is_null() {
            unsafe { *total_number_of_bytes = total };
        }
        if !total_number_of_free_bytes.is_null() {
            unsafe { *total_number_of_free_bytes = free };
        }
        Ok(STATUS_SUCCESS)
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
    guard_dokan(dokan_file_info, |state| {
        copy_utf16_str(volume_name_buffer, volume_name_size, &state.volume_label);
        copy_utf16_str(file_system_name_buffer, file_system_name_size, "NTFS");
        if !volume_serial_number.is_null() {
            unsafe { *volume_serial_number = state.volume_serial };
        }
        if !maximum_component_length.is_null() {
            unsafe { *maximum_component_length = 255 };
        }
        if !file_system_flags.is_null() {
            let mut flags = FILE_CASE_PRESERVED_NAMES | FILE_UNICODE_ON_DISK | FILE_PERSISTENT_ACLS;
            if state.case_sensitive {
                flags |= FILE_CASE_SENSITIVE_SEARCH;
            }
            if state.read_only {
                flags |= FILE_READ_ONLY_VOLUME;
            }
            unsafe { *file_system_flags = flags };
        }
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn cb_mounted(
    mount_point: *const u16,
    dokan_file_info: *mut DOKAN_FILE_INFO,
) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        let mp = unsafe { utf16_ptr_to_string(mount_point) }.unwrap_or_default();
        let mut g = state.lifecycle.lock();
        if matches!(*g, MountLifecycle::Pending) {
            *g = MountLifecycle::Mounted(mp);
            state.lifecycle_cv.notify_all();
        }
        Ok(STATUS_SUCCESS)
    })
}

unsafe extern "system" fn cb_unmounted(dokan_file_info: *mut DOKAN_FILE_INFO) -> NTSTATUS {
    guard_dokan(dokan_file_info, |state| {
        {
            let mut g = state.lifecycle.lock();
            *g = MountLifecycle::Unmounted;
            state.lifecycle_cv.notify_all();
        }
        state.closed_signal.cancel();
        Ok(STATUS_SUCCESS)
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
