//! Linux pure-Rust async FUSE3 Sink (`anymount-sink-fuse`) powered by `fuse3` (`/dev/fuse` +
//! `fusermount3`, zero `libfuse3` C headers or `pkg-config` needed).
//!
//! Declares `SinkExecModel::AsyncEventLoop`, maintains a lock-free `sharded_slab::Slab` for open
//! file/directory handles and an `RwLock`-backed `InodeTable` whose lock is NEVER held across
//! `.await` points, supports both read-only and read-write mounts (including `readdirplus`,
//! `unlink-while-open`, `rename2(RENAME_NOREPLACE)`, and `statfs`), and cleanly unmounts on drop
//! or explicit `RunningFuse::unmount()`.

use std::path::PathBuf;

#[cfg(target_os = "linux")]
mod fs;
#[cfg(target_os = "linux")]
mod inode;
#[cfg(target_os = "linux")]
mod runtime;

#[cfg(feature = "graph")]
fn default_fs_name() -> String {
    "anymount".to_string()
}

#[cfg(feature = "graph")]
fn default_true() -> bool {
    true
}

/// Configuration for a Linux FUSE3 mount Sink (`type = "fuse"`).
#[derive(Debug, Clone)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(deny_unknown_fields))]
pub struct FuseConfig {
    /// Target mount directory path on Linux (must exist; auto-created by caller if desired).
    pub mountpoint: PathBuf,
    /// Displayed filesystem source name (`fsname=...`).
    #[cfg_attr(feature = "graph", serde(default = "default_fs_name"))]
    pub fs_name: String,
    /// Optional forced read-only mount (auto-enabled whenever `root` is `Mutability::ReadOnly`).
    #[cfg_attr(feature = "graph", serde(default))]
    pub read_only: bool,
    /// Pass `allow_other` mount option (requires `user_allow_other` in `/etc/fuse.conf` for non-root).
    #[cfg_attr(feature = "graph", serde(default))]
    pub allow_other: bool,
    /// Default `true`: mounts without root privileges via `fusermount3`.
    #[cfg_attr(feature = "graph", serde(default = "default_true"))]
    pub unprivileged: bool,
    /// Allow mounting over a non-empty directory.
    #[cfg_attr(feature = "graph", serde(default))]
    pub nonempty: bool,
    /// Kernel entry/attribute cache TTL in milliseconds (default `0` for immediate cross-sink coherence).
    #[cfg_attr(feature = "graph", serde(default))]
    pub attr_ttl_ms: u64,
}

impl Default for FuseConfig {
    fn default() -> Self {
        Self {
            mountpoint: PathBuf::from("/mnt/anymount"),
            fs_name: "anymount".to_string(),
            read_only: false,
            allow_other: false,
            unprivileged: true,
            nonempty: false,
            attr_ttl_ms: 0,
        }
    }
}

#[cfg(feature = "graph")]
impl FuseConfig {
    pub fn from_table(
        sink_id: &str,
        params: &anymount_graph::toml::Table,
    ) -> Result<Self, anymount_graph::GraphError> {
        anymount_graph::deserialize_params(sink_id, params)
    }
}

#[cfg(target_os = "linux")]
pub use runtime::{FuseSink, RunningFuse};

#[cfg(feature = "graph")]
/// Register the `"fuse"` sink factory into `registry`.
pub fn register(registry: &mut anymount_graph::GraphRegistry) {
    use anymount_graph::{ParamDescriptor, SinkDescriptor};

    registry
        .register_typed_sink(
            "fuse",
            anymount_core::SinkExecModel::AsyncEventLoop,
            |sink_id, p: FuseConfig| {
                if p.mountpoint.as_os_str().is_empty() {
                    return Err(anymount_graph::GraphError::invalid_param(
                        sink_id,
                        "fuse.mountpoint must not be empty",
                    ));
                }
                Ok(())
            },
        )
        .describe_sink(
            SinkDescriptor::new(
                "fuse",
                "Linux Mount (FUSE3)",
                anymount_core::SinkExecModel::AsyncEventLoop,
                "Mount a VFS to a local Linux directory via FUSE3.",
            )
            .platform_only("linux")
            .params(vec![
                ParamDescriptor::string("mountpoint", "Mount directory")
                    .required()
                    .placeholder("/mnt/anymount"),
                ParamDescriptor::string("fs_name", "Filesystem name")
                    .default_str("anymount")
                    .placeholder("anymount"),
                ParamDescriptor::boolean("read_only", "Force read-only", false),
                ParamDescriptor::boolean("unprivileged", "Unprivileged (fusermount3)", true),
                ParamDescriptor::boolean("allow_other", "Allow other users", false),
                ParamDescriptor::boolean("nonempty", "Allow non-empty directory", false),
                ParamDescriptor::integer("attr_ttl_ms", "Attribute cache TTL (ms)")
                    .default_int(0)
                    .placeholder("0"),
            ]),
        );
}
