#![allow(unsafe_code)]

use std::cell::UnsafeCell;
use std::fmt;
use std::future::Future;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::pin::Pin;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};

use anymount_core::{
    BasicAttrPatch, BlobReader, Bytes, IoCtx, MaybeAsync, SyncBlobReader, Timestamp, Timestamps,
    VfsError, VfsErrorKind, VfsPathRef, VfsResult, VolumeSpace, WriteOffset,
};
use parking_lot::Mutex;
use windows_sys::Wdk::Foundation::{NtClose, OBJECT_ATTRIBUTES};
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_BASIC_INFORMATION, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_DISPOSITION_DELETE,
    FILE_DISPOSITION_INFORMATION, FILE_DISPOSITION_INFORMATION_EX,
    FILE_DISPOSITION_POSIX_SEMANTICS, FILE_ID_BOTH_DIR_INFORMATION, FILE_ID_INFORMATION,
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF, FILE_OVERWRITE, FILE_OVERWRITE_IF,
    FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS,
    FILE_STANDARD_INFORMATION, FileBasicInformation, FileDispositionInformation,
    FileDispositionInformationEx, FileEndOfFileInformation, FileFsFullSizeInformation,
    FileFsSizeInformation, FileIdBothDirectoryInformation, FileIdInformation,
    FileIoCompletionNotificationInformation, FileRenameInformation, FileRenameInformationEx,
    FileStandardInformation, NtCancelIoFileEx, NtCreateEvent, NtCreateFile, NtFlushBuffersFileEx,
    NtQueryDirectoryFileEx, NtQueryInformationFile, NtQueryVolumeInformationFile, NtReadFile,
    NtSetInformationFile, NtWriteFile,
};
use windows_sys::Wdk::System::SystemServices::{
    FILE_END_OF_FILE_INFORMATION, FILE_FS_FULL_SIZE_INFORMATION, FILE_FS_SIZE_INFORMATION,
    FILE_IO_COMPLETION_NOTIFICATION_INFORMATION, FILE_WRITE_TO_END_OF_FILE, SL_RESTART_SCAN,
};
use windows_sys::Wdk::System::Threading::NtWaitForSingleObject;
use windows_sys::Win32::Foundation::{
    HANDLE, INVALID_HANDLE_VALUE, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE,
    STATUS_ACCESS_DENIED, STATUS_CANCELLED, STATUS_CANNOT_DELETE, STATUS_DELETE_PENDING,
    STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL, STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_INVALID_INFO_CLASS, STATUS_INVALID_PARAMETER, STATUS_NO_MORE_FILES,
    STATUS_NOT_A_DIRECTORY, STATUS_NOT_SAME_DEVICE, STATUS_NOT_SUPPORTED,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND,
    STATUS_OBJECT_PATH_NOT_FOUND, STATUS_PENDING, STATUS_REPARSE_POINT_ENCOUNTERED,
    STATUS_SHARING_VIOLATION, STATUS_SUCCESS, STATUS_TIMEOUT, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_WRITE_ATTRIBUTES,
    FILE_WRITE_DATA, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatusEx, IO_STATUS_BLOCK, OVERLAPPED_ENTRY,
    PostQueuedCompletionStatus,
};
use windows_sys::Win32::System::Kernel::NotificationEvent;
use windows_sys::Win32::System::Threading::EVENT_ALL_ACCESS;
use windows_sys::Win32::System::WindowsProgramming::{
    FILE_SKIP_COMPLETION_PORT_ON_SUCCESS, FILE_SKIP_SET_EVENT_ON_HANDLE,
};

const FILE_WRITE_TO_END_OF_FILE_I64: i64 = FILE_WRITE_TO_END_OF_FILE as i32 as i64;
const SHARED_ACCESS: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const SHUTDOWN_COMPLETION_KEY: usize = usize::MAX;
const MAX_NT_CHUNK: usize = 16 * 1024 * 1024;
const DIR_ENUM_BUF_BYTES: usize = 64 * 1024;

#[inline]
pub(crate) fn nt_success(status: NTSTATUS) -> bool {
    status >= 0
}

pub(crate) fn map_ntstatus(status: NTSTATUS, ctx: &str) -> VfsError {
    let kind = match status {
        STATUS_OBJECT_NAME_NOT_FOUND => VfsErrorKind::NotFound,
        STATUS_OBJECT_PATH_NOT_FOUND => VfsErrorKind::ParentNotFound,
        STATUS_OBJECT_NAME_COLLISION => VfsErrorKind::AlreadyExists,
        STATUS_NOT_A_DIRECTORY => VfsErrorKind::NotADirectory,
        STATUS_FILE_IS_A_DIRECTORY => VfsErrorKind::IsADirectory,
        STATUS_DIRECTORY_NOT_EMPTY => VfsErrorKind::DirectoryNotEmpty,
        STATUS_DELETE_PENDING => VfsErrorKind::DeletePending,
        STATUS_ACCESS_DENIED | STATUS_REPARSE_POINT_ENCOUNTERED => VfsErrorKind::PermissionDenied,
        STATUS_SHARING_VIOLATION | STATUS_CANNOT_DELETE => VfsErrorKind::Busy,
        STATUS_NOT_SAME_DEVICE => VfsErrorKind::CrossDevice,
        STATUS_OBJECT_NAME_INVALID | STATUS_INVALID_PARAMETER => VfsErrorKind::InvalidPath,
        STATUS_DISK_FULL => VfsErrorKind::OutOfSpace,
        STATUS_CANCELLED => VfsErrorKind::Cancelled,
        STATUS_NOT_SUPPORTED | STATUS_INVALID_INFO_CLASS => VfsErrorKind::Unsupported,
        _ => VfsErrorKind::Io,
    };
    VfsError::new(kind, format!("{ctx} (NTSTATUS 0x{:08X})", status as u32))
}

/// Owned native NT `HANDLE` closed deterministically via `NtClose`.
pub(crate) struct OwnedNtHandle(HANDLE);

// SAFETY: Async NT file/directory handles opened without FILE_SYNCHRONOUS_IO_* and with
// FILE_SHARE_* are safe for concurrent offset-explicit I/O across threads.
unsafe impl Send for OwnedNtHandle {}
unsafe impl Sync for OwnedNtHandle {}

impl OwnedNtHandle {
    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedNtHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: Handle uniquely owned by OwnedNtHandle.
            unsafe {
                NtClose(self.0);
            }
        }
    }
}

impl fmt::Debug for OwnedNtHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OwnedNtHandle")
            .field(&(self.0 as usize))
            .finish()
    }
}

struct TlsNtEvent(HANDLE);

impl Drop for TlsNtEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Thread-local NT event uniquely owned by TlsNtEvent.
            unsafe {
                NtClose(self.0);
            }
        }
    }
}

thread_local! {
    static TLS_NT_EVENT: TlsNtEvent = {
        let mut h: HANDLE = null_mut();
        // SAFETY: Anonymous manual-reset NotificationEvent via ntdll!NtCreateEvent.
        let st = unsafe { NtCreateEvent(&mut h, EVENT_ALL_ACCESS, null(), NotificationEvent, false) };
        assert!(nt_success(st) && !h.is_null(), "NtCreateEvent failed: 0x{:08X}", st as u32);
        TlsNtEvent(h)
    };
}

fn make_unicode_string(utf16: &[u16]) -> VfsResult<UNICODE_STRING> {
    let byte_len = utf16
        .len()
        .checked_mul(2)
        .and_then(|n| u16::try_from(n).ok())
        .ok_or_else(|| VfsError::new(VfsErrorKind::NameTooLong, "NT UNICODE_STRING length overflow"))?;
    Ok(UNICODE_STRING {
        Length: byte_len,
        MaximumLength: byte_len,
        Buffer: utf16.as_ptr() as *mut u16,
    })
}

fn make_object_attributes(
    root: HANDLE,
    name: &UNICODE_STRING,
    case_insensitive: bool,
    dont_reparse: bool,
) -> OBJECT_ATTRIBUTES {
    let mut attrs = 0u32;
    if case_insensitive {
        attrs |= OBJ_CASE_INSENSITIVE;
    }
    if dont_reparse {
        attrs |= OBJ_DONT_REPARSE;
    }
    OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: root,
        ObjectName: name,
        Attributes: attrs,
        SecurityDescriptor: null(),
        SecurityQualityOfService: null(),
    }
}

/// Converts a host path (`D:\foo\bar`, `D:/foo/bar`, `\\server\share\dir`, or `\??\...`)
/// into a native NT object namespace path (`\??\...`).
fn to_nt_root_utf16(path: &Path) -> Vec<u16> {
    let raw: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .map(|c| if c == b'/' as u16 { b'\\' as u16 } else { c })
        .collect();

    let starts_with = |prefix: &str| {
        let p: Vec<u16> = prefix.encode_utf16().collect();
        raw.len() >= p.len() && raw[..p.len()] == p[..]
    };

    if starts_with(r"\??\") {
        raw
    } else if starts_with(r"\\?\") {
        let mut out: Vec<u16> = r"\??\".encode_utf16().collect();
        out.extend_from_slice(&raw[4..]);
        out
    } else if starts_with(r"\\") {
        let mut out: Vec<u16> = r"\??\UNC\".encode_utf16().collect();
        out.extend_from_slice(&raw[2..]);
        out
    } else {
        let mut out: Vec<u16> = r"\??\".encode_utf16().collect();
        out.extend_from_slice(&raw);
        out
    }
}

/// Lexically normalizes `.` and `..` components on an absolute host path so native NT
/// `\??\...` object names (which do not perform Win32 path normalization) accept relative inputs
/// like `"."`, `"./data"`, or `"../sibling"` cleanly without following symlinks.
fn normalize_absolute_lexical(path: &Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                out.push(comp.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
        }
    }
    out
}

/// Opens the root directory or single-file mount root directly via `ntdll!NtCreateFile`
/// (zero `MAX_PATH` 260-char limit, zero `\\?\` Win32 quirks).
pub(crate) fn nt_open_root(path: &Path) -> VfsResult<Arc<OwnedNtHandle>> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| VfsError::with_source(VfsErrorKind::Io, "current_dir failed", e))?
            .join(path)
    };
    let normalized = normalize_absolute_lexical(&abs);
    let utf16 = to_nt_root_utf16(&normalized);
    let us = make_unicode_string(&utf16)?;
    let oa = make_object_attributes(null_mut(), &us, true, false);

    let mut handle: HANDLE = null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &oa,
            &mut iosb,
            null(),
            FILE_ATTRIBUTE_NORMAL,
            SHARED_ACCESS,
            FILE_OPEN,
            0,
            null(),
            0,
        )
    };
    if !nt_success(status) {
        return Err(map_ntstatus(status, "NtCreateFile(root) failed"));
    }
    Ok(Arc::new(OwnedNtHandle(handle)))
}

/// Converts a canonical non-root `VfsPathRef` (`/a/b/c.txt`) into a multi-segment NT relative
/// UTF-16 path (`a\b\c.txt`), rejecting embedded literal `\` and NTFS stream selectors `:`.
fn to_nt_relative_utf16(path: VfsPathRef<'_>) -> VfsResult<Vec<u16>> {
    let rel = path.as_str();
    let mut out = Vec::with_capacity(rel.len());
    for ch in rel.chars() {
        if ch == '\\' || ch == ':' {
            return Err(VfsError::invalid_path(
                "NT path segment cannot contain '\\' or ':'",
            ));
        }
        let mapped = if ch == '/' { '\\' } else { ch };
        let mut buf = [0u16; 2];
        out.extend_from_slice(mapped.encode_utf16(&mut buf));
    }
    Ok(out)
}

/// Re-opens an already-opened kernel file/directory object by handle (`RootDirectory = base`,
/// empty `ObjectName = L""`) with fresh `desired_access` and an isolated `FILE_OBJECT` cursor
/// (same mechanism as `kernelbase!ReOpenFile`, resilient to root renames).
pub(crate) fn nt_reopen_handle(
    base: &OwnedNtHandle,
    desired_access: u32,
    create_options: u32,
) -> VfsResult<Arc<OwnedNtHandle>> {
    let us = UNICODE_STRING {
        Length: 0,
        MaximumLength: 0,
        Buffer: null_mut(),
    };
    let oa = make_object_attributes(base.raw(), &us, true, false);
    let mut handle: HANDLE = null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            desired_access,
            &oa,
            &mut iosb,
            null(),
            FILE_ATTRIBUTE_NORMAL,
            SHARED_ACCESS,
            FILE_OPEN,
            create_options,
            null(),
            0,
        )
    };
    if !nt_success(status) {
        return Err(map_ntstatus(status, "NtCreateFile(reopen) failed"));
    }
    Ok(Arc::new(OwnedNtHandle(handle)))
}

/// Single-syscall native NT open relative to `root_handle` (`RootDirectory = root_handle`,
/// `ObjectName = L"a\\b\\c.txt"`, up to 32,767 UTF-16 chars, zero `MAX_PATH` limit).
/// When `block_symlinks` is true, sets `OBJ_DONT_REPARSE` so any intermediate or final
/// symlink/junction atomically fails with `STATUS_REPARSE_POINT_ENCOUNTERED` in 1 syscall!
#[allow(clippy::too_many_arguments)]
pub(crate) fn nt_open_path(
    root_handle: &Arc<OwnedNtHandle>,
    path: VfsPathRef<'_>,
    desired_access: u32,
    disposition: u32,
    create_options: u32,
    file_attributes: u32,
    block_symlinks: bool,
) -> VfsResult<Arc<OwnedNtHandle>> {
    if path.is_root() {
        return nt_reopen_handle(root_handle, desired_access, create_options);
    }
    let utf16 = to_nt_relative_utf16(path)?;
    let us = make_unicode_string(&utf16)?;
    let oa = make_object_attributes(root_handle.raw(), &us, true, block_symlinks);

    let mut handle: HANDLE = null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            desired_access,
            &oa,
            &mut iosb,
            null(),
            file_attributes,
            SHARED_ACCESS,
            disposition,
            create_options,
            null(),
            0,
        )
    };
    if !nt_success(status) {
        if disposition == FILE_OPEN && status == STATUS_OBJECT_PATH_NOT_FOUND {
            return Err(VfsError::not_found(format!("path not found: {path}")));
        }
        return Err(map_ntstatus(status, "NtCreateFile(relative) failed"));
    }
    Ok(Arc::new(OwnedNtHandle(handle)))
}

pub(crate) fn nt_query_basic_info(handle: &OwnedNtHandle) -> VfsResult<FILE_BASIC_INFORMATION> {
    let mut info: FILE_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtQueryInformationFile(
            handle.raw(),
            &mut iosb,
            (&mut info as *mut FILE_BASIC_INFORMATION).cast(),
            std::mem::size_of::<FILE_BASIC_INFORMATION>() as u32,
            FileBasicInformation,
        )
    };
    if !nt_success(status) {
        return Err(map_ntstatus(status, "NtQueryInformationFile(Basic) failed"));
    }
    Ok(info)
}

pub(crate) fn nt_query_standard_info(
    handle: &OwnedNtHandle,
) -> VfsResult<FILE_STANDARD_INFORMATION> {
    let mut info: FILE_STANDARD_INFORMATION = unsafe { std::mem::zeroed() };
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtQueryInformationFile(
            handle.raw(),
            &mut iosb,
            (&mut info as *mut FILE_STANDARD_INFORMATION).cast(),
            std::mem::size_of::<FILE_STANDARD_INFORMATION>() as u32,
            FileStandardInformation,
        )
    };
    if !nt_success(status) {
        return Err(map_ntstatus(
            status,
            "NtQueryInformationFile(Standard) failed",
        ));
    }
    Ok(info)
}

/// Queries native 128-bit `FILE_ID_INFORMATION` `(volume_serial, id_lo, id_hi)` via `NtQueryInformationFile`.
pub(crate) fn nt_query_file_id_128(handle: &OwnedNtHandle) -> VfsResult<(u64, u64, u64)> {
    let mut info: FILE_ID_INFORMATION = unsafe { std::mem::zeroed() };
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtQueryInformationFile(
            handle.raw(),
            &mut iosb,
            (&mut info as *mut FILE_ID_INFORMATION).cast(),
            std::mem::size_of::<FILE_ID_INFORMATION>() as u32,
            FileIdInformation,
        )
    };
    if !nt_success(status) {
        return Err(map_ntstatus(status, "NtQueryInformationFile(FileId) failed"));
    }
    let id = info.FileId.Identifier;
    let lo = u64::from_le_bytes(id[0..8].try_into().expect("8 bytes"));
    let hi = u64::from_le_bytes(id[8..16].try_into().expect("8 bytes"));
    Ok((info.VolumeSerialNumber, lo, hi))
}

pub(crate) fn nt_set_end_of_file(handle: &OwnedNtHandle, new_len: u64) -> VfsResult<()> {
    let eof = i64::try_from(new_len)
        .map_err(|_| VfsError::new(VfsErrorKind::OutOfSpace, "new_len exceeds i64::MAX"))?;
    let info = FILE_END_OF_FILE_INFORMATION { EndOfFile: eof };
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtSetInformationFile(
            handle.raw(),
            &mut iosb,
            (&info as *const FILE_END_OF_FILE_INFORMATION).cast(),
            std::mem::size_of::<FILE_END_OF_FILE_INFORMATION>() as u32,
            FileEndOfFileInformation,
        )
    };
    if !nt_success(status) {
        return Err(map_ntstatus(
            status,
            "NtSetInformationFile(EndOfFile) failed",
        ));
    }
    Ok(())
}

pub(crate) fn nt_flush_buffers(handle: &OwnedNtHandle) -> VfsResult<()> {
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe { NtFlushBuffersFileEx(handle.raw(), 0, null(), 0, &mut iosb) };
    if !nt_success(status) {
        return Err(map_ntstatus(status, "NtFlushBuffersFileEx failed"));
    }
    Ok(())
}

/// Queries volume capacity and free space directly on an open NT handle via
/// `NtQueryVolumeInformationFile` (`FileFsFullSizeInformation`, with `FileFsSizeInformation`
/// fallback for filesystems that do not support quota-aware full-size queries).
pub(crate) fn nt_query_volume_space(handle: &OwnedNtHandle) -> Option<VolumeSpace> {
    unsafe fn query_vol<T>(handle: &OwnedNtHandle, class: i32) -> Option<T> {
        let mut info: T = unsafe { std::mem::zeroed() };
        let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        let status = unsafe {
            NtQueryVolumeInformationFile(
                handle.raw(),
                &mut iosb,
                (&mut info as *mut T).cast(),
                std::mem::size_of::<T>() as u32,
                class,
            )
        };
        nt_success(status).then_some(info)
    }

    let make_space = |total: i64, free: i64, avail: i64, sectors: u32, bps: u32| {
        let unit_bytes = u128::from(sectors) * u128::from(bps);
        (unit_bytes > 0).then(|| {
            let scale = |units: i64| {
                u128::from(units.max(0) as u64)
                    .saturating_mul(unit_bytes)
                    .min(u128::from(u64::MAX)) as u64
            };
            VolumeSpace {
                total_bytes: scale(total),
                free_bytes: scale(free),
                available_bytes: scale(avail),
            }
        })
    };

    if let Some(full) =
        unsafe { query_vol::<FILE_FS_FULL_SIZE_INFORMATION>(handle, FileFsFullSizeInformation) }
        && let Some(space) = make_space(
            full.TotalAllocationUnits,
            full.ActualAvailableAllocationUnits,
            full.CallerAvailableAllocationUnits,
            full.SectorsPerAllocationUnit,
            full.BytesPerSector,
        )
    {
        return Some(space);
    }

    let basic = unsafe { query_vol::<FILE_FS_SIZE_INFORMATION>(handle, FileFsSizeInformation) }?;
    make_space(
        basic.TotalAllocationUnits,
        basic.AvailableAllocationUnits,
        basic.AvailableAllocationUnits,
        basic.SectorsPerAllocationUnit,
        basic.BytesPerSector,
    )
}

pub(crate) fn nt_set_basic_attrs(handle: &OwnedNtHandle, patch: BasicAttrPatch) -> VfsResult<()> {
    let mut info: FILE_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    info.CreationTime = patch
        .created
        .map_or(0, Timestamp::to_windows_filetime_i64);
    info.LastWriteTime = patch
        .modified
        .map_or(0, Timestamp::to_windows_filetime_i64);
    info.LastAccessTime = patch
        .accessed
        .map_or(0, Timestamp::to_windows_filetime_i64);
    if let Some(ro) = patch.readonly_attr {
        let cur = nt_query_basic_info(handle)?;
        let mut attrs = cur.FileAttributes;
        if ro {
            attrs |= FILE_ATTRIBUTE_READONLY;
        } else {
            attrs &= !FILE_ATTRIBUTE_READONLY;
        }
        if attrs == 0 {
            attrs = FILE_ATTRIBUTE_NORMAL;
        }
        info.FileAttributes = attrs;
    }
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtSetInformationFile(
            handle.raw(),
            &mut iosb,
            (&info as *const FILE_BASIC_INFORMATION).cast(),
            std::mem::size_of::<FILE_BASIC_INFORMATION>() as u32,
            FileBasicInformation,
        )
    };
    if !nt_success(status) {
        return Err(map_ntstatus(status, "NtSetInformationFile(Basic) failed"));
    }
    Ok(())
}

/// Deletes an opened handle using Win10+ NTFS `FILE_DISPOSITION_POSIX_SEMANTICS` so open files
/// unlink immediately from the directory namespace (eliminating `DELETE_PENDING` zombies!),
/// falling back cleanly to legacy `FileDispositionInformation` on filesystems without POSIX delete.
pub(crate) fn nt_delete_posix(handle: &OwnedNtHandle) -> VfsResult<()> {
    let ex = FILE_DISPOSITION_INFORMATION_EX {
        Flags: FILE_DISPOSITION_DELETE | FILE_DISPOSITION_POSIX_SEMANTICS,
    };
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtSetInformationFile(
            handle.raw(),
            &mut iosb,
            (&ex as *const FILE_DISPOSITION_INFORMATION_EX).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFORMATION_EX>() as u32,
            FileDispositionInformationEx,
        )
    };
    if nt_success(status) {
        return Ok(());
    }
    if matches!(
        status,
        STATUS_INVALID_INFO_CLASS | STATUS_NOT_SUPPORTED | STATUS_INVALID_PARAMETER
    ) {
        let legacy = FILE_DISPOSITION_INFORMATION { DeleteFile: true };
        let mut iosb2: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        let st2 = unsafe {
            NtSetInformationFile(
                handle.raw(),
                &mut iosb2,
                (&legacy as *const FILE_DISPOSITION_INFORMATION).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFORMATION>() as u32,
                FileDispositionInformation,
            )
        };
        if !nt_success(st2) {
            return Err(map_ntstatus(
                st2,
                "NtSetInformationFile(Disposition) failed",
            ));
        }
        return Ok(());
    }
    Err(map_ntstatus(
        status,
        "NtSetInformationFile(DispositionEx) failed",
    ))
}

/// Atomic `renameat` via `NtSetInformationFile(FileRenameInformationEx)` with `RootDirectory`
/// and `FILE_RENAME_POSIX_SEMANTICS` (falling back to `FileRenameInformation` on non-NTFS volumes).
pub(crate) fn nt_rename_posix(
    src_handle: &OwnedNtHandle,
    dst_parent: &OwnedNtHandle,
    dst_name: &str,
    replace_if_exists: bool,
) -> VfsResult<()> {
    let utf16: Vec<u16> = dst_name.encode_utf16().collect();
    let name_bytes = utf16
        .len()
        .checked_mul(2)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| VfsError::new(VfsErrorKind::NameTooLong, "rename target name too long"))?;

    let header_offset = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
    let total_size = header_offset + name_bytes as usize;
    // Align buffer to 8 bytes for FILE_RENAME_INFORMATION.
    let mut storage = vec![0u64; total_size.div_ceil(8)];

    let mut flags = FILE_RENAME_POSIX_SEMANTICS;
    if replace_if_exists {
        flags |= FILE_RENAME_REPLACE_IF_EXISTS;
    }

    // SAFETY: `storage` is 8-byte aligned and sized >= header_offset + name_bytes.
    unsafe {
        let info_ptr = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        (*info_ptr).Anonymous.Flags = flags;
        (*info_ptr).RootDirectory = dst_parent.raw();
        (*info_ptr).FileNameLength = name_bytes;
        let name_dst = storage.as_mut_ptr().cast::<u8>().add(header_offset).cast::<u16>();
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), name_dst, utf16.len());
    }

    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let status = unsafe {
        NtSetInformationFile(
            src_handle.raw(),
            &mut iosb,
            storage.as_ptr().cast(),
            total_size as u32,
            FileRenameInformationEx,
        )
    };
    if nt_success(status) {
        return Ok(());
    }
    if matches!(
        status,
        STATUS_INVALID_INFO_CLASS | STATUS_NOT_SUPPORTED | STATUS_INVALID_PARAMETER
    ) {
        unsafe {
            let info_ptr = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
            (*info_ptr).Anonymous.Flags = 0;
            (*info_ptr).Anonymous.ReplaceIfExists = replace_if_exists;
        }
        let mut iosb2: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        let st2 = unsafe {
            NtSetInformationFile(
                src_handle.raw(),
                &mut iosb2,
                storage.as_ptr().cast(),
                total_size as u32,
                FileRenameInformation,
            )
        };
        if !nt_success(st2) {
            return Err(map_ntstatus(st2, "NtSetInformationFile(Rename) failed"));
        }
        return Ok(());
    }
    Err(map_ntstatus(status, "NtSetInformationFile(RenameEx) failed"))
}

pub(crate) struct NtDirEntryInfo {
    pub(crate) name: Arc<str>,
    pub(crate) size: u64,
    pub(crate) file_id: u64,
    pub(crate) is_dir: bool,
    pub(crate) readonly_attr: bool,
    pub(crate) timestamps: Timestamps,
}

/// Bulk directory enumeration via `ntdll!NtQueryDirectoryFileEx(FileIdBothDirectoryInformation)`
/// returning Name + Size + 4 Timestamps + Attributes + FileId in 64KB chunks (0 per-file `stat` calls!).
pub(crate) fn nt_list_directory(
    dir_handle: &OwnedNtHandle,
    ctx: &IoCtx,
    limit: Option<usize>,
) -> VfsResult<Vec<NtDirEntryInfo>> {
    let cap = limit.unwrap_or(usize::MAX);
    if cap == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    // 8-byte aligned 64KB bulk output buffer for FILE_ID_BOTH_DIR_INFORMATION.
    let mut buf = vec![0u64; DIR_ENUM_BUF_BYTES / 8];
    let mut first = true;

    loop {
        ctx.cancel.check()?;
        let query_flags = if first { SL_RESTART_SCAN } else { 0 };
        first = false;

        let status = TLS_NT_EVENT.with(|ev| {
            let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
            let st = unsafe {
                NtQueryDirectoryFileEx(
                    dir_handle.raw(),
                    ev.0,
                    None,
                    null(),
                    &mut iosb,
                    buf.as_mut_ptr().cast(),
                    DIR_ENUM_BUF_BYTES as u32,
                    FileIdBothDirectoryInformation,
                    query_flags,
                    null(),
                )
            };
            if st == STATUS_PENDING {
                wait_nt_event_with_cancel(dir_handle.raw(), ev.0, &iosb, ctx)?;
                // SAFETY: Event signaled -> kernel finished writing `iosb`.
                Ok(unsafe { iosb.Anonymous.Status })
            } else {
                Ok(st)
            }
        })?;

        if status == STATUS_NO_MORE_FILES {
            break;
        }
        if !nt_success(status) {
            return Err(map_ntstatus(status, "NtQueryDirectoryFileEx failed"));
        }

        let base_ptr = buf.as_ptr().cast::<u8>();
        let mut offset = 0usize;
        loop {
            // SAFETY: NT guarantees every entry offset is 8-byte aligned within `buf`.
            let entry = unsafe { &*(base_ptr.add(offset).cast::<FILE_ID_BOTH_DIR_INFORMATION>()) };
            let name_u16_len = (entry.FileNameLength as usize) / 2;
            let name_slice = unsafe { std::slice::from_raw_parts(entry.FileName.as_ptr(), name_u16_len) };
            if let Ok(name_str) = String::from_utf16(name_slice)
                && name_str != "."
                && name_str != ".."
            {
                out.push(NtDirEntryInfo {
                    name: Arc::from(name_str),
                    size: entry.EndOfFile.max(0) as u64,
                    file_id: entry.FileId as u64,
                    is_dir: (entry.FileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0,
                    readonly_attr: (entry.FileAttributes & FILE_ATTRIBUTE_READONLY) != 0,
                    timestamps: Timestamps {
                        created: Timestamp::from_windows_filetime_i64(entry.CreationTime),
                        modified: Timestamp::from_windows_filetime_i64(entry.LastWriteTime),
                        accessed: Timestamp::from_windows_filetime_i64(entry.LastAccessTime),
                        changed: Timestamp::from_windows_filetime_i64(entry.ChangeTime),
                    },
                });
                if out.len() >= cap {
                    return Ok(out);
                }
            }
            if entry.NextEntryOffset == 0 {
                break;
            }
            offset += entry.NextEntryOffset as usize;
        }
    }
    Ok(out)
}

fn wait_nt_event_with_cancel(
    handle: HANDLE,
    event: HANDLE,
    iosb: &IO_STATUS_BLOCK,
    ctx: &IoCtx,
) -> VfsResult<()> {
    // Relative timeout: negative value in 100ns units (-10ms = -100_000).
    let mut timeout_10ms: i64 = -100_000;
    loop {
        let st = unsafe { NtWaitForSingleObject(event, false, &mut timeout_10ms) };
        if st == STATUS_SUCCESS {
            return Ok(());
        }
        if st == STATUS_TIMEOUT {
            if ctx.cancel.is_cancelled() {
                let mut cancel_iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
                // SAFETY: Always drain `NtWaitForSingleObject(..., NULL)` after `NtCancelIoFileEx`
                // so the kernel never writes to freed stack `iosb` or `buf`!
                unsafe {
                    NtCancelIoFileEx(handle, iosb, &mut cancel_iosb);
                    NtWaitForSingleObject(event, false, null_mut());
                }
                return Ok(());
            }
            continue;
        }
        let mut cancel_iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        unsafe {
            NtCancelIoFileEx(handle, iosb, &mut cancel_iosb);
            NtWaitForSingleObject(event, false, null_mut());
        }
        return Err(map_ntstatus(st, "NtWaitForSingleObject failed"));
    }
}

/// Pure native NT synchronous lock-free `read_at` / `write_at` leaf (`NtReadFile` / `NtWriteFile`
/// with TLS `NtCreateEvent`, NOT bound to IOCP, bypassing `FO_SYNCHRONOUS_IO`).
#[derive(Debug, Clone)]
pub(crate) struct NtSyncLeaf {
    handle: Arc<OwnedNtHandle>,
}

impl NtSyncLeaf {
    pub(crate) fn new(handle: Arc<OwnedNtHandle>) -> Self {
        Self { handle }
    }

    pub(crate) fn handle(&self) -> &Arc<OwnedNtHandle> {
        &self.handle
    }

    pub(crate) fn write_sync(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: &[u8],
    ) -> VfsResult<usize> {
        ctx.cancel.check()?;
        if data.is_empty() {
            return Ok(0);
        }
        let mut total = 0usize;
        let mut cur_off = offset;
        while total < data.len() {
            ctx.cancel.check()?;
            let chunk_len = (data.len() - total).min(MAX_NT_CHUNK);
            let slice = &data[total..total + chunk_len];
            let byte_offset: i64 = match cur_off {
                WriteOffset::At(off) => i64::try_from(off).map_err(|_| {
                    VfsError::new(VfsErrorKind::OutOfSpace, "write offset exceeds i64::MAX")
                })?,
                WriteOffset::Append => FILE_WRITE_TO_END_OF_FILE_I64,
            };
            let written = TLS_NT_EVENT.with(|ev| {
                let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
                let st = unsafe {
                    NtWriteFile(
                        self.handle.raw(),
                        ev.0,
                        None,
                        null(),
                        &mut iosb,
                        slice.as_ptr().cast(),
                        chunk_len as u32,
                        &byte_offset,
                        null(),
                    )
                };
                if st == STATUS_PENDING {
                    wait_nt_event_with_cancel(self.handle.raw(), ev.0, &iosb, ctx)?;
                    let final_st = unsafe { iosb.Anonymous.Status };
                    if nt_success(final_st) {
                        Ok(iosb.Information)
                    } else {
                        Err(map_ntstatus(final_st, "NtWriteFile(async-wait) failed"))
                    }
                } else if nt_success(st) {
                    Ok(iosb.Information)
                } else {
                    Err(map_ntstatus(st, "NtWriteFile failed"))
                }
            })?;
            total += written;
            if written == 0 {
                break;
            }
            if let WriteOffset::At(off) = cur_off {
                cur_off = WriteOffset::At(off + written as u64);
            }
        }
        Ok(total)
    }
}

impl SyncBlobReader for NtSyncLeaf {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        ctx.cancel.check()?;
        if dst.is_empty() {
            return Ok(0);
        }
        let mut total = 0usize;
        while total < dst.len() {
            ctx.cancel.check()?;
            let chunk_len = (dst.len() - total).min(MAX_NT_CHUNK);
            let slice = &mut dst[total..total + chunk_len];
            let byte_offset = i64::try_from(offset.saturating_add(total as u64)).unwrap_or(i64::MAX);
            let n = TLS_NT_EVENT.with(|ev| {
                let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
                let st = unsafe {
                    NtReadFile(
                        self.handle.raw(),
                        ev.0,
                        None,
                        null(),
                        &mut iosb,
                        slice.as_mut_ptr().cast(),
                        chunk_len as u32,
                        &byte_offset,
                        null(),
                    )
                };
                if st == STATUS_END_OF_FILE {
                    Ok(0)
                } else if st == STATUS_PENDING {
                    wait_nt_event_with_cancel(self.handle.raw(), ev.0, &iosb, ctx)?;
                    let final_st = unsafe { iosb.Anonymous.Status };
                    if final_st == STATUS_END_OF_FILE {
                        Ok(0)
                    } else if nt_success(final_st) {
                        Ok(iosb.Information)
                    } else {
                        Err(map_ntstatus(final_st, "NtReadFile(async-wait) failed"))
                    }
                } else if nt_success(st) {
                    Ok(iosb.Information)
                } else {
                    Err(map_ntstatus(st, "NtReadFile failed"))
                }
            })?;
            total += n;
            if n < chunk_len {
                break;
            }
        }
        Ok(total)
    }
}

/// Shared daemon-level Windows IOCP Proactor driven directly by `NtReadFile` / `NtWriteFile`
/// (`IO_STATUS_BLOCK` + `ApcContext`, zero Win32 `OVERLAPPED` wrapper, pure `std::task::Waker`).
pub struct IocpReactor {
    port: Arc<OwnedNtHandle>,
    poller: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for IocpReactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IocpReactor")
            .field("port", &self.port)
            .finish()
    }
}

impl IocpReactor {
    pub fn new() -> VfsResult<Arc<Self>> {
        let port_raw = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, null_mut(), 0, 1) };
        if port_raw.is_null() {
            return Err(VfsError::new(
                VfsErrorKind::Io,
                "CreateIoCompletionPort failed",
            ));
        }
        let port = Arc::new(OwnedNtHandle(port_raw));
        let port_bg = Arc::clone(&port);

        let poller = thread::Builder::new()
            .name("anymount-nt-iocp".into())
            .spawn(move || iocp_poll_loop(port_bg))
            .map_err(|e| {
                VfsError::with_source(VfsErrorKind::Io, "failed to spawn IOCP thread", e)
            })?;

        Ok(Arc::new(Self {
            port,
            poller: Mutex::new(Some(poller)),
        }))
    }

    /// Associates an async NT handle once with this IOCP port and sets
    /// `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS` directly via `NtSetInformationFile`.
    pub(crate) fn bind_handle(&self, handle: &OwnedNtHandle) -> VfsResult<bool> {
        let res = unsafe { CreateIoCompletionPort(handle.raw(), self.port.raw(), 0, 0) };
        if res.is_null() {
            return Err(VfsError::new(
                VfsErrorKind::Io,
                "CreateIoCompletionPort bind failed",
            ));
        }
        let info = FILE_IO_COMPLETION_NOTIFICATION_INFORMATION {
            Flags: FILE_SKIP_COMPLETION_PORT_ON_SUCCESS | FILE_SKIP_SET_EVENT_ON_HANDLE,
        };
        let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        let st = unsafe {
            NtSetInformationFile(
                handle.raw(),
                &mut iosb,
                (&info as *const FILE_IO_COMPLETION_NOTIFICATION_INFORMATION).cast(),
                std::mem::size_of::<FILE_IO_COMPLETION_NOTIFICATION_INFORMATION>() as u32,
                FileIoCompletionNotificationInformation,
            )
        };
        Ok(nt_success(st))
    }
}

impl Drop for IocpReactor {
    fn drop(&mut self) {
        unsafe {
            PostQueuedCompletionStatus(self.port.raw(), 0, SHUTDOWN_COMPLETION_KEY, null());
        }
        if let Some(handle) = self.poller.lock().take() {
            let _ = handle.join();
        }
    }
}

/// Buffer pinned inside [`InFlightNtOp`] until the NT kernel finishes IOCP I/O.
enum NtIoBuf {
    Read(Vec<u8>),
    Write(Bytes),
}

impl NtIoBuf {
    fn take_read_vec(&mut self) -> Vec<u8> {
        match std::mem::replace(self, Self::Write(Bytes::new())) {
            Self::Read(v) => v,
            Self::Write(_) => Vec::new(),
        }
    }

    fn as_ptr(&self) -> *const u8 {
        match self {
            Self::Read(v) => v.as_ptr(),
            Self::Write(b) => b.as_ptr(),
        }
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        match self {
            Self::Read(v) => v.as_mut_ptr(),
            Self::Write(_) => unreachable!("as_mut_ptr called on write buffer"),
        }
    }
}

/// Kernel-owned in-flight native NT IOCP operation.
/// Passed via `ApcContext` (`Arc::into_raw`); freed strictly AFTER the IOCP completion packet returns!
struct InFlightNtOp {
    iosb: UnsafeCell<IO_STATUS_BLOCK>,
    handle: Arc<OwnedNtHandle>,
    buf: UnsafeCell<NtIoBuf>,
    state: Mutex<OpState>,
}

struct OpState {
    completed: bool,
    cancelled: bool,
    result: Option<Result<usize, NTSTATUS>>,
    waker: Option<Waker>,
}

// SAFETY: `iosb` and `buf` are exclusively owned by the NT kernel from NtReadFile/NtWriteFile
// submission until iocp_poll_loop sets `completed = true` under `state`.
unsafe impl Send for InFlightNtOp {}
unsafe impl Sync for InFlightNtOp {}

fn iocp_poll_loop(port: Arc<OwnedNtHandle>) {
    let mut entries: [OVERLAPPED_ENTRY; 32] = unsafe { std::mem::zeroed() };
    loop {
        let mut removed: u32 = 0;
        let ok = unsafe {
            GetQueuedCompletionStatusEx(
                port.raw(),
                entries.as_mut_ptr(),
                entries.len() as u32,
                &mut removed,
                u32::MAX,
                0,
            )
        };
        if ok == 0 {
            break;
        }
        for entry in &entries[..removed as usize] {
            if entry.lpCompletionKey == SHUTDOWN_COMPLETION_KEY {
                return;
            }
            if entry.lpOverlapped.is_null() {
                continue;
            }
            // SAFETY: `NtReadFile`/`NtWriteFile` passed `Arc::into_raw` as `ApcContext`, which
            // IOCP returns directly in `entry.lpOverlapped`!
            let op: Arc<InFlightNtOp> =
                unsafe { Arc::from_raw(entry.lpOverlapped.cast::<InFlightNtOp>()) };

            // Read native NTSTATUS and byte count directly from `op.iosb` (0 GetOverlappedResult)!
            let (status, info) = unsafe {
                let iosb = &*op.iosb.get();
                (iosb.Anonymous.Status, iosb.Information)
            };
            let outcome = if status == STATUS_END_OF_FILE {
                Ok(0)
            } else if nt_success(status) {
                Ok(info)
            } else {
                Err(status)
            };

            let waker = {
                let mut st = op.state.lock();
                st.completed = true;
                st.result = Some(outcome);
                st.waker.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        }
    }
}

struct IocpPendingOp {
    op: Arc<InFlightNtOp>,
    done: bool,
}

impl IocpPendingOp {
    fn new(op: Arc<InFlightNtOp>) -> Self {
        Self { op, done: false }
    }

    fn poll_outcome(&mut self, cx: &mut Context<'_>) -> Poll<Result<usize, NTSTATUS>> {
        let mut st = self.op.state.lock();
        if !st.completed {
            st.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let outcome = st.result.take().expect("completed op missing result");
        drop(st);
        self.done = true;
        Poll::Ready(outcome)
    }
}

impl Drop for IocpPendingOp {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let should_cancel = {
            let mut st = self.op.state.lock();
            if st.completed {
                false
            } else {
                st.cancelled = true;
                st.waker = None;
                true
            }
        };
        if should_cancel {
            let mut cancel_iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
            unsafe {
                NtCancelIoFileEx(self.op.handle.raw(), self.op.iosb.get(), &mut cancel_iosb);
            }
        }
    }
}

struct NtIocpReadFuture(IocpPendingOp);

impl Unpin for NtIocpReadFuture {}

impl Future for NtIocpReadFuture {
    type Output = VfsResult<Bytes>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Poll::Ready(outcome) = self.0.poll_outcome(cx) else {
            return Poll::Pending;
        };
        match outcome {
            Ok(n) => {
                // SAFETY: Kernel released `buf` before marking `completed = true`.
                let mut vec = unsafe { (*self.0.op.buf.get()).take_read_vec() };
                vec.truncate(n);
                Poll::Ready(Ok(Bytes::from(vec)))
            }
            Err(status) => Poll::Ready(Err(map_ntstatus(status, "NtReadFile IOCP failed"))),
        }
    }
}

struct NtIocpWriteFuture(IocpPendingOp);

impl Unpin for NtIocpWriteFuture {}

impl Future for NtIocpWriteFuture {
    type Output = VfsResult<usize>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Poll::Ready(outcome) = self.0.poll_outcome(cx) else {
            return Poll::Pending;
        };
        match outcome {
            Ok(n) => Poll::Ready(Ok(n)),
            Err(status) => Poll::Ready(Err(map_ntstatus(status, "NtWriteFile IOCP failed"))),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct NtIocpLeaf {
    handle: Arc<OwnedNtHandle>,
    skip_on_success: bool,
}

impl NtIocpLeaf {
    pub(crate) fn new(handle: Arc<OwnedNtHandle>, reactor: &IocpReactor) -> VfsResult<Self> {
        let skip_on_success = reactor.bind_handle(&handle)?;
        Ok(Self {
            handle,
            skip_on_success,
        })
    }

    pub(crate) fn handle(&self) -> &Arc<OwnedNtHandle> {
        &self.handle
    }

    pub(crate) fn write_async(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: Bytes,
    ) -> MaybeAsync<VfsResult<usize>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if data.is_empty() {
            return MaybeAsync::ready(Ok(0));
        }
        let write_len = data.len().min(MAX_NT_CHUNK);
        let byte_offset: i64 = match offset {
            WriteOffset::At(off) => match i64::try_from(off) {
                Ok(v) => v,
                Err(_) => {
                    return MaybeAsync::ready(Err(VfsError::new(
                        VfsErrorKind::OutOfSpace,
                        "write offset exceeds i64::MAX",
                    )));
                }
            },
            WriteOffset::Append => FILE_WRITE_TO_END_OF_FILE_I64,
        };

        let op = Arc::new(InFlightNtOp {
            iosb: UnsafeCell::new(unsafe { std::mem::zeroed() }),
            handle: Arc::clone(&self.handle),
            buf: UnsafeCell::new(NtIoBuf::Write(data)),
            state: Mutex::new(OpState {
                completed: false,
                cancelled: false,
                result: None,
                waker: None,
            }),
        });

        let kernel_ref = Arc::into_raw(Arc::clone(&op));
        let status = unsafe {
            let ptr = (*op.buf.get()).as_ptr();
            NtWriteFile(
                self.handle.raw(),
                null_mut(),
                None,
                kernel_ref.cast(),
                op.iosb.get(),
                ptr.cast(),
                write_len as u32,
                &byte_offset,
                null(),
            )
        };

        if status == STATUS_PENDING {
            return MaybeAsync::pending(NtIocpWriteFuture(IocpPendingOp::new(op)));
        }
        if nt_success(status) {
            if self.skip_on_success {
                let written = unsafe { (*op.iosb.get()).Information };
                unsafe {
                    drop(Arc::from_raw(kernel_ref));
                }
                return MaybeAsync::ready(Ok(written));
            }
            return MaybeAsync::pending(NtIocpWriteFuture(IocpPendingOp::new(op)));
        }

        unsafe {
            drop(Arc::from_raw(kernel_ref));
        }
        MaybeAsync::ready(Err(map_ntstatus(status, "NtWriteFile IOCP submit failed")))
    }
}

impl BlobReader for NtIocpLeaf {
    #[inline]
    fn is_os_page_cached(&self) -> bool {
        true
    }

    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if len == 0 {
            return MaybeAsync::ready(Ok(Bytes::new()));
        }
        let read_len = len.min(MAX_NT_CHUNK);
        let byte_offset = i64::try_from(offset).unwrap_or(i64::MAX);

        let op = Arc::new(InFlightNtOp {
            iosb: UnsafeCell::new(unsafe { std::mem::zeroed() }),
            handle: Arc::clone(&self.handle),
            buf: UnsafeCell::new(NtIoBuf::Read(vec![0u8; read_len])),
            state: Mutex::new(OpState {
                completed: false,
                cancelled: false,
                result: None,
                waker: None,
            }),
        });

        let kernel_ref = Arc::into_raw(Arc::clone(&op));
        let status = unsafe {
            let ptr = (*op.buf.get()).as_mut_ptr();
            NtReadFile(
                self.handle.raw(),
                null_mut(),
                None,
                kernel_ref.cast(),
                op.iosb.get(),
                ptr.cast(),
                read_len as u32,
                &byte_offset,
                null(),
            )
        };

        if status == STATUS_PENDING {
            return MaybeAsync::pending(NtIocpReadFuture(IocpPendingOp::new(op)));
        }
        if status == STATUS_END_OF_FILE {
            unsafe {
                drop(Arc::from_raw(kernel_ref));
            }
            return MaybeAsync::ready(Ok(Bytes::new()));
        }
        if nt_success(status) {
            if self.skip_on_success {
                let got = unsafe { (*op.iosb.get()).Information };
                unsafe {
                    drop(Arc::from_raw(kernel_ref));
                }
                let mut vec = unsafe { (*op.buf.get()).take_read_vec() };
                vec.truncate(got);
                return MaybeAsync::ready(Ok(Bytes::from(vec)));
            }
            return MaybeAsync::pending(NtIocpReadFuture(IocpPendingOp::new(op)));
        }

        unsafe {
            drop(Arc::from_raw(kernel_ref));
        }
        MaybeAsync::ready(Err(map_ntstatus(status, "NtReadFile IOCP submit failed")))
    }
}

pub(crate) fn nt_access_for_open(read: bool, write: bool) -> u32 {
    let mut a = FILE_READ_ATTRIBUTES;
    if read {
        a |= FILE_READ_DATA;
    }
    if write {
        a |= FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES;
    }
    a
}

pub(crate) fn nt_access_for_delete() -> u32 {
    DELETE | FILE_READ_ATTRIBUTES
}

pub(crate) fn nt_access_for_mkdir() -> u32 {
    FILE_LIST_DIRECTORY | FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY | FILE_READ_ATTRIBUTES
}

pub(crate) fn nt_disposition_from_create(d: anymount_core::CreateDisposition) -> u32 {
    match d {
        anymount_core::CreateDisposition::OpenExisting => FILE_OPEN,
        anymount_core::CreateDisposition::CreateNew => FILE_CREATE,
        anymount_core::CreateDisposition::OpenOrCreate => FILE_OPEN_IF,
        anymount_core::CreateDisposition::TruncateExisting => FILE_OVERWRITE,
        anymount_core::CreateDisposition::CreateOrTruncate => FILE_OVERWRITE_IF,
    }
}

pub(crate) const NT_OPT_DIR: u32 = FILE_DIRECTORY_FILE;
pub(crate) const NT_OPT_NON_DIR: u32 = FILE_NON_DIRECTORY_FILE;
pub(crate) const NT_OPEN_EXISTING: u32 = FILE_OPEN;
pub(crate) const NT_CREATE_NEW: u32 = FILE_CREATE;
pub(crate) const NT_ACCESS_LIST: u32 = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES;
pub(crate) const NT_ACCESS_ATTR_READ: u32 = FILE_READ_ATTRIBUTES;
pub(crate) const NT_ACCESS_ATTR_WRITE: u32 = FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES;
pub(crate) const NT_ATTR_NORMAL: u32 = FILE_ATTRIBUTE_NORMAL;
pub(crate) const NT_ATTR_DIR: u32 = FILE_ATTRIBUTE_DIRECTORY;
pub(crate) const NT_ATTR_READONLY: u32 = FILE_ATTRIBUTE_READONLY;
