//! Pure dynamic-loading FFI bindings for Windows Dokany 2.x (`dokan2.dll`, LGPLv3 dynamic link).
//!
//! Zero static linking and zero external build-time Dokan SDK headers required; symbols are
//! resolved lazily at runtime via `libloading`. On non-Windows targets this crate compiles as an
//! empty stub so cross-platform workspaces build cleanly.

#[cfg(windows)]
#[allow(unsafe_code, non_camel_case_types, non_snake_case)]
mod sys {
    use std::ffi::{c_int, c_void};
    use std::fmt;
    use std::sync::OnceLock;

    use libloading::{Library, Symbol};
    use windows_sys::Win32::Foundation::{FILETIME, NTSTATUS};
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, WIN32_FIND_DATAW};
    use windows_sys::core::BOOL;

    pub const DOKAN_MINIMUM_VERSION: u16 = 200;
    pub const VOLUME_SECURITY_DESCRIPTOR_MAX_SIZE: usize = 16 * 1024;

    // DokanMain / DokanCreateFileSystem result codes
    pub const DOKAN_SUCCESS: c_int = 0;
    pub const DOKAN_ERROR: c_int = -1;
    pub const DOKAN_DRIVE_LETTER_ERROR: c_int = -2;
    pub const DOKAN_DRIVER_INSTALL_ERROR: c_int = -3;
    pub const DOKAN_START_ERROR: c_int = -4;
    pub const DOKAN_MOUNT_ERROR: c_int = -5;
    pub const DOKAN_MOUNT_POINT_ERROR: c_int = -6;
    pub const DOKAN_VERSION_ERROR: c_int = -7;

    // DOKAN_OPTIONS.options bitflags (Dokany 2.x dokan.h)
    pub const DOKAN_OPTION_DEBUG: u32 = 1 << 0;
    pub const DOKAN_OPTION_STDERR: u32 = 1 << 1;
    pub const DOKAN_OPTION_ALT_STREAM: u32 = 1 << 2;
    pub const DOKAN_OPTION_WRITE_PROTECT: u32 = 1 << 3;
    pub const DOKAN_OPTION_NETWORK: u32 = 1 << 4;
    pub const DOKAN_OPTION_REMOVABLE: u32 = 1 << 5;
    pub const DOKAN_OPTION_MOUNT_MANAGER: u32 = 1 << 6;
    pub const DOKAN_OPTION_CURRENT_SESSION: u32 = 1 << 7;
    pub const DOKAN_OPTION_FILELOCK_USER_MODE: u32 = 1 << 8;
    pub const DOKAN_OPTION_CASE_SENSITIVE: u32 = 1 << 9;
    pub const DOKAN_OPTION_ENABLE_UNMOUNT_NETWORK_DRIVE: u32 = 1 << 10;
    pub const DOKAN_OPTION_DISPATCH_DRIVER_LOGS: u32 = 1 << 11;
    pub const DOKAN_OPTION_ALLOW_IPC_BATCHING: u32 = 1 << 12;

    pub type DOKAN_HANDLE = *mut c_void;
    pub type PDOKAN_IO_SECURITY_CONTEXT = *mut c_void;
    pub type PFillFindData =
        unsafe extern "system" fn(*const WIN32_FIND_DATAW, *mut DOKAN_FILE_INFO) -> c_int;
    pub type PFillFindStreamData =
        unsafe extern "system" fn(*const c_void, *mut c_void) -> BOOL;

    #[repr(C)]
    pub struct DOKAN_OPTIONS {
        pub version: u16,
        pub single_thread: u8,
        pub options: u32,
        pub global_context: u64,
        pub mount_point: *const u16,
        pub unc_name: *const u16,
        pub timeout: u32,
        pub allocation_unit_size: u32,
        pub sector_size: u32,
        pub volume_security_descriptor_length: u32,
        pub volume_security_descriptor: [u8; VOLUME_SECURITY_DESCRIPTOR_MAX_SIZE],
    }

    impl fmt::Debug for DOKAN_OPTIONS {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("DOKAN_OPTIONS")
                .field("version", &self.version)
                .field("single_thread", &self.single_thread)
                .field("options", &self.options)
                .field("global_context", &self.global_context)
                .field("timeout", &self.timeout)
                .field("allocation_unit_size", &self.allocation_unit_size)
                .field("sector_size", &self.sector_size)
                .field(
                    "volume_security_descriptor_length",
                    &self.volume_security_descriptor_length,
                )
                .finish_non_exhaustive()
        }
    }

    #[repr(C)]
    #[derive(Debug)]
    pub struct DOKAN_FILE_INFO {
        pub context: u64,
        pub dokan_context: u64,
        pub dokan_options: *const DOKAN_OPTIONS,
        pub processing_context: *mut c_void,
        pub process_id: u32,
        pub is_directory: u8,
        pub delete_pending: u8,
        pub paging_io: u8,
        pub synchronous_io: u8,
        pub nocache: u8,
        pub write_to_end_of_file: u8,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct DOKAN_OPERATIONS {
        pub zw_create_file: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                security_context: PDOKAN_IO_SECURITY_CONTEXT,
                desired_access: u32,
                file_attributes: u32,
                share_access: u32,
                create_disposition: u32,
                create_options: u32,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub cleanup: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ),
        >,
        pub close_file: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ),
        >,
        pub read_file: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                buffer: *mut c_void,
                buffer_length: u32,
                read_length: *mut u32,
                offset: i64,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub write_file: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                buffer: *const c_void,
                number_of_bytes_to_write: u32,
                number_of_bytes_written: *mut u32,
                offset: i64,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub flush_file_buffers: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub get_file_information: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                buffer: *mut BY_HANDLE_FILE_INFORMATION,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub find_files: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                fill_find_data: PFillFindData,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub find_files_with_pattern: Option<
            unsafe extern "system" fn(
                path_name: *const u16,
                search_pattern: *const u16,
                fill_find_data: PFillFindData,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub set_file_attributes: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                file_attributes: u32,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub set_file_time: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                creation_time: *const FILETIME,
                last_access_time: *const FILETIME,
                last_write_time: *const FILETIME,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub delete_file: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub delete_directory: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub move_file: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                new_file_name: *const u16,
                replace_if_existing: BOOL,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub set_end_of_file: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                byte_offset: i64,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub set_allocation_size: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                alloc_size: i64,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub lock_file: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                byte_offset: i64,
                length: i64,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub unlock_file: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                byte_offset: i64,
                length: i64,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub get_disk_free_space: Option<
            unsafe extern "system" fn(
                free_bytes_available: *mut u64,
                total_number_of_bytes: *mut u64,
                total_number_of_free_bytes: *mut u64,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub get_volume_information: Option<
            unsafe extern "system" fn(
                volume_name_buffer: *mut u16,
                volume_name_size: u32,
                volume_serial_number: *mut u32,
                maximum_component_length: *mut u32,
                file_system_flags: *mut u32,
                file_system_name_buffer: *mut u16,
                file_system_name_size: u32,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub mounted: Option<
            unsafe extern "system" fn(
                mount_point: *const u16,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub unmounted: Option<
            unsafe extern "system" fn(dokan_file_info: *mut DOKAN_FILE_INFO) -> NTSTATUS,
        >,
        pub get_file_security: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                security_information: *mut u32,
                security_descriptor: *mut c_void,
                buffer_length: u32,
                length_needed: *mut u32,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub set_file_security: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                security_information: *mut u32,
                security_descriptor: *mut c_void,
                buffer_length: u32,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
        pub find_streams: Option<
            unsafe extern "system" fn(
                file_name: *const u16,
                fill_find_stream_data: PFillFindStreamData,
                find_stream_context: *mut c_void,
                dokan_file_info: *mut DOKAN_FILE_INFO,
            ) -> NTSTATUS,
        >,
    }

    impl fmt::Debug for DOKAN_OPERATIONS {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("DOKAN_OPERATIONS").finish_non_exhaustive()
        }
    }

    pub type FnDokanInit = unsafe extern "system" fn();
    pub type FnDokanVersion = unsafe extern "system" fn() -> u32;
    pub type FnDokanDriverVersion = unsafe extern "system" fn() -> u32;
    pub type FnDokanCreateFileSystem = unsafe extern "system" fn(
        dokan_options: *const DOKAN_OPTIONS,
        dokan_operations: *const DOKAN_OPERATIONS,
        dokan_instance: *mut DOKAN_HANDLE,
    ) -> c_int;
    pub type FnDokanWaitForFileSystemClosed =
        unsafe extern "system" fn(dokan_instance: DOKAN_HANDLE, milliseconds: u32) -> u32;
    pub type FnDokanCloseHandle = unsafe extern "system" fn(dokan_instance: DOKAN_HANDLE);
    pub type FnDokanRemoveMountPoint = unsafe extern "system" fn(mount_point: *const u16) -> BOOL;
    pub type FnDokanIsNameInExpression = unsafe extern "system" fn(
        expression: *const u16,
        name: *const u16,
        ignore_case: BOOL,
    ) -> BOOL;

    /// Process-global dynamically loaded Dokany 2.x function table (`dokan2.dll`).
    pub struct DokanApi {
        _library: Library,
        pub init: FnDokanInit,
        pub version: FnDokanVersion,
        pub driver_version: FnDokanDriverVersion,
        pub create_file_system: FnDokanCreateFileSystem,
        pub wait_for_file_system_closed: FnDokanWaitForFileSystemClosed,
        pub close_handle: FnDokanCloseHandle,
        pub remove_mount_point: FnDokanRemoveMountPoint,
        pub is_name_in_expression: FnDokanIsNameInExpression,
    }

    impl fmt::Debug for DokanApi {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("DokanApi").finish_non_exhaustive()
        }
    }

    // SAFETY: All function pointers are process-global DLL exports from loaded dokan2.dll
    // kept alive by `_library` inside the `'static` `OnceLock`.
    unsafe impl Send for DokanApi {}
    unsafe impl Sync for DokanApi {}

    static DOKAN_API: OnceLock<Result<DokanApi, String>> = OnceLock::new();

    unsafe fn load_sym<T: Copy>(lib: &Library, name: &[u8]) -> Result<T, String> {
        // SAFETY: Caller specifies exact C export signature `T` matching dokan2.dll ABI.
        let sym: Symbol<'_, T> = unsafe { lib.get(name) }.map_err(|e| {
            format!(
                "dokan2.dll missing required export '{}': {e}",
                String::from_utf8_lossy(name).trim_end_matches('\0')
            )
        })?;
        Ok(*sym)
    }

    impl DokanApi {
        /// Dynamically loads `dokan2.dll` via `libloading` and initializes Dokan global state once.
        pub fn get() -> Result<&'static Self, String> {
            DOKAN_API
                .get_or_init(|| {
                    // SAFETY: Standard Windows dynamic load of dokan2.dll.
                    let lib = unsafe { Library::new("dokan2.dll") }.map_err(|e| {
                        format!(
                            "failed to load dokan2.dll (is Dokany 2.x installed on this system?): {e}"
                        )
                    })?;
                    // SAFETY: Exporting verified Dokany 2.x symbols from dokan2.dll.
                    let api = unsafe {
                        let init: FnDokanInit = load_sym(&lib, b"DokanInit\0")?;
                        let version: FnDokanVersion = load_sym(&lib, b"DokanVersion\0")?;
                        let driver_version: FnDokanDriverVersion =
                            load_sym(&lib, b"DokanDriverVersion\0")?;
                        let create_file_system: FnDokanCreateFileSystem =
                            load_sym(&lib, b"DokanCreateFileSystem\0")?;
                        let wait_for_file_system_closed: FnDokanWaitForFileSystemClosed =
                            load_sym(&lib, b"DokanWaitForFileSystemClosed\0")?;
                        let close_handle: FnDokanCloseHandle =
                            load_sym(&lib, b"DokanCloseHandle\0")?;
                        let remove_mount_point: FnDokanRemoveMountPoint =
                            load_sym(&lib, b"DokanRemoveMountPoint\0")?;
                        let is_name_in_expression: FnDokanIsNameInExpression =
                            load_sym(&lib, b"DokanIsNameInExpression\0")?;
                        Self {
                            _library: lib,
                            init,
                            version,
                            driver_version,
                            create_file_system,
                            wait_for_file_system_closed,
                            close_handle,
                            remove_mount_point,
                            is_name_in_expression,
                        }
                    };
                    // SAFETY: DokanInit() called once per process before any DokanCreateFileSystem.
                    unsafe {
                        (api.init)();
                    }
                    Ok(api)
                })
                .as_ref()
                .map_err(Clone::clone)
        }
    }

    /// Maps a Dokany 2.x status code returned by `DokanCreateFileSystem` / `DokanMain` to its
    /// symbolic C constant name.
    pub fn dokan_error_name(code: c_int) -> &'static str {
        match code {
            DOKAN_SUCCESS => "DOKAN_SUCCESS",
            DOKAN_ERROR => "DOKAN_ERROR",
            DOKAN_DRIVE_LETTER_ERROR => "DOKAN_DRIVE_LETTER_ERROR",
            DOKAN_DRIVER_INSTALL_ERROR => "DOKAN_DRIVER_INSTALL_ERROR",
            DOKAN_START_ERROR => "DOKAN_START_ERROR",
            DOKAN_MOUNT_ERROR => "DOKAN_MOUNT_ERROR",
            DOKAN_MOUNT_POINT_ERROR => "DOKAN_MOUNT_POINT_ERROR",
            DOKAN_VERSION_ERROR => "DOKAN_VERSION_ERROR",
            _ => "DOKAN_UNKNOWN_ERROR",
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn dokan2_abi_struct_layouts_match_dokan_h() {
            assert_eq!(
                std::mem::size_of::<DOKAN_OPTIONS>(),
                48 + VOLUME_SECURITY_DESCRIPTOR_MAX_SIZE
            );
            assert_eq!(std::mem::offset_of!(DOKAN_OPTIONS, single_thread), 2);
            assert_eq!(std::mem::offset_of!(DOKAN_OPTIONS, options), 4);
            assert_eq!(std::mem::offset_of!(DOKAN_OPTIONS, global_context), 8);
            assert_eq!(std::mem::offset_of!(DOKAN_OPTIONS, mount_point), 16);
            assert_eq!(
                std::mem::offset_of!(DOKAN_OPTIONS, volume_security_descriptor_length),
                44
            );
            assert_eq!(
                std::mem::offset_of!(DOKAN_OPTIONS, volume_security_descriptor),
                48
            );

            assert_eq!(std::mem::size_of::<DOKAN_FILE_INFO>(), 48);
            assert_eq!(std::mem::offset_of!(DOKAN_FILE_INFO, dokan_options), 16);
            assert_eq!(
                std::mem::offset_of!(DOKAN_FILE_INFO, processing_context),
                24
            );
            assert_eq!(std::mem::offset_of!(DOKAN_FILE_INFO, process_id), 32);
            assert_eq!(std::mem::offset_of!(DOKAN_FILE_INFO, is_directory), 36);
            assert_eq!(std::mem::offset_of!(DOKAN_FILE_INFO, delete_pending), 37);
            assert_eq!(
                std::mem::offset_of!(DOKAN_FILE_INFO, write_to_end_of_file),
                41
            );

            assert_eq!(
                std::mem::size_of::<DOKAN_OPERATIONS>(),
                25 * std::mem::size_of::<usize>()
            );
        }
    }
}

#[cfg(windows)]
pub use sys::*;
