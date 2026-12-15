//! Windows Dokany 2.x Sink (`anymount-sink-dokany`).
//!
//! Dynamically loads `dokan2.dll` at runtime via [`dokan2_dl`] (zero compile-time `.lib`/SDK
//! requirement), declares `SinkExecModel::SyncThreadPool`, and runs pure-sync `BlobPlan`s
//! inline directly into Dokany's kernel buffer with zero async task/Future allocation.
//!
//! Full read/write support: `ZwCreateFile` (including directory creation & `FILE_DELETE_ON_CLOSE`),
//! `ReadFile`, `WriteFile` (random + atomic `WriteToEndOfFile` append), `FlushFileBuffers`,
//! `SetEndOfFile`, `SetAllocationSize`, `SetFileAttributes`, `SetFileTime`, `DeleteFile` /
//! `DeleteDirectory` + `Cleanup` (`DeletePending`), `MoveFile`, `FindFilesWithPattern` (O(1)
//! exact-name short-circuit + full NT `DokanIsNameInExpression`), `GetDiskFreeSpace`, and safe
//! unmount/handle reclamation.

#[cfg(windows)]
mod callbacks;
#[cfg(windows)]
mod runtime;

/// Configuration for a Windows Dokany 2.x mount Sink.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(default, deny_unknown_fields))]
pub struct DokanyConfig {
    /// `"auto"`, drive letter (`"M:"` / `"M:\\"`), or empty NTFS directory path.
    pub mountpoint: String,
    pub volume_label: String,
    /// Default `false`: registers the drive via Windows Mount Manager (`DOKAN_OPTION_MOUNT_MANAGER`,
    /// no UAC required on Dokany 2.x; enables `GetFinalPathNameByHandleW` and full shell integration).
    /// Set `true` to restrict a drive-letter mount to the current logon session only
    /// (`DOKAN_OPTION_CURRENT_SESSION`, mutually exclusive with Mount Manager).
    pub current_session: bool,
    /// Optional forced read-only mount (auto-enabled whenever `root` is `Mutability::ReadOnly`).
    pub write_protect: bool,
    pub single_thread: bool,
    /// Enable Dokany's built-in debug output (`DOKAN_OPTION_DEBUG | DOKAN_OPTION_STDERR`).
    /// Can also be forced on via the `ANYMOUNT_DOKAN_DEBUG` environment variable.
    pub debug: bool,
    /// Per-IRP kernel watchdog timeout in milliseconds (`DOKAN_OPTIONS.timeout`, default `15_000`).
    ///
    /// TODO(v0.2): Bind `DokanResetTimeout` in `dokan2-dl` and periodically extend active slow
    /// I/O callbacks (e.g. cold large-archive decompression / slow remote reads) so legitimate
    /// long reads are not forcefully auto-unmounted by the Dokan kernel watchdog.
    pub timeout_ms: u32,
}

impl Default for DokanyConfig {
    fn default() -> Self {
        Self {
            mountpoint: "auto".to_string(),
            volume_label: "AnyMount".to_string(),
            current_session: false,
            write_protect: false,
            single_thread: false,
            debug: false,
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
pub use runtime::{DokanySink, RunningDokany};

#[cfg(feature = "graph")]
/// Register the `"dokany"` sink factory into `registry`.
pub fn register(registry: &mut anymount_graph::GraphRegistry) {
    use anymount_graph::{ParamDescriptor, SinkDescriptor};

    registry
        .register_typed_sink(
            "dokany",
            anymount_core::SinkExecModel::SyncThreadPool,
            |sink_id, p: DokanyConfig| {
                if p.mountpoint.trim().is_empty() {
                    return Err(anymount_graph::GraphError::invalid_param(
                        sink_id,
                        "dokany.mountpoint must not be empty",
                    ));
                }
                Ok(())
            },
        )
        .describe_sink(
            SinkDescriptor::new(
                "dokany",
                "Windows Drive (Dokany)",
                anymount_core::SinkExecModel::SyncThreadPool,
                "Mount a VFS as a native Windows drive letter or folder.",
            )
            .platform_only("windows")
            .params(vec![
                ParamDescriptor::string("mountpoint", "Drive / Mount path")
                    .default_str("auto")
                    .placeholder("auto or M:")
                    .description("'auto', drive letter (e.g. M:), or empty NTFS directory."),
                ParamDescriptor::string("volume_label", "Volume label")
                    .default_str("AnyMount")
                    .placeholder("AnyMount"),
                ParamDescriptor::boolean(
                    "current_session",
                    "Current session only",
                    false,
                )
                .description(
                    "Isolate a drive-letter mount to the current user session (disables Windows Mount Manager).",
                ),
                ParamDescriptor::boolean("write_protect", "Force read-only", false),
                ParamDescriptor::boolean("single_thread", "Single-threaded", false),
                ParamDescriptor::boolean("debug", "Dokany debug log", false)
                    .description("Enable DOKAN_OPTION_DEBUG + DOKAN_OPTION_STDERR trace output."),
                ParamDescriptor::integer("timeout_ms", "I/O timeout (ms)")
                    .default_int(15_000)
                    .placeholder("15000"),
            ]),
        );
}

#[cfg(all(test, feature = "graph"))]
mod tests {
    use super::*;

    #[test]
    fn dokany_config_defaults_to_mount_manager_and_parses_debug_flag() {
        let def = DokanyConfig::default();
        assert!(!def.current_session);
        assert!(!def.debug);

        let tbl: anymount_graph::toml::Table = anymount_graph::toml::from_str(
            r#"
            mountpoint = "M:"
            current_session = true
            debug = true
            "#,
        )
        .unwrap();
        let parsed = DokanyConfig::from_table("drv", &tbl).unwrap();
        assert_eq!(parsed.mountpoint, "M:");
        assert!(parsed.current_session);
        assert!(parsed.debug);
    }
}
