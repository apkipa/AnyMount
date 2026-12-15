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
                ParamDescriptor::boolean("current_session", "Current user session (no UAC)", true),
                ParamDescriptor::boolean("write_protect", "Force read-only", false),
                ParamDescriptor::boolean("single_thread", "Single-threaded", false),
                ParamDescriptor::integer("timeout_ms", "I/O timeout (ms)")
                    .default_int(15_000)
                    .placeholder("15000"),
            ]),
        );
}
