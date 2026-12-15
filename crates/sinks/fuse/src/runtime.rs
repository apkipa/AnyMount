//! Linux FUSE3 mount session lifecycle (`FuseSink`, `RunningFuse`).

use std::fmt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anymount_core::{CancelToken, CancelledFuture, FsNode, Mutability, VfsError, VfsErrorKind, VfsResult};
use fuse3::MountOptions;
use fuse3::raw::{MountHandle, Session};
use tracing::info;

use crate::FuseConfig;
use crate::fs::FuseRawFs;

fn current_uid_gid() -> (u32, u32) {
    std::fs::metadata("/proc/self")
        .map(|m| (m.uid(), m.gid()))
        .unwrap_or((0, 0))
}

pub struct RunningFuse {
    mountpoint: PathBuf,
    read_only: bool,
    cancel: CancelToken,
    closed_signal: CancelToken,
    handle: Option<MountHandle>,
}

impl fmt::Debug for RunningFuse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunningFuse")
            .field("mountpoint", &self.mountpoint)
            .field("mounted", &self.handle.is_some())
            .finish()
    }
}

impl RunningFuse {
    pub fn mount_point(&self) -> &Path {
        &self.mountpoint
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns `true` once the FUSE3 volume has been unmounted (internally or via external
    /// `fusermount3 -u`).
    pub fn is_closed(&self) -> bool {
        self.closed_signal.is_cancelled()
    }

    /// Resolves when the FUSE3 volume unmounts (internally or externally).
    pub fn closed(&self) -> CancelledFuture {
        self.closed_signal.cancelled()
    }

    /// Cancels in-flight VFS operations and cleanly unmounts the FUSE3 mountpoint.
    pub async fn unmount(mut self) -> VfsResult<()> {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            if self.closed_signal.is_cancelled() {
                // Already unmounted externally (`FUSE_DESTROY` / `ENODEV`); just drain the
                // exiting session task instead of invoking `fusermount3 -u` a second time.
                handle
                    .await
                    .map_err(|e| VfsError::new(VfsErrorKind::Io, format!("FUSE session error: {e}")))?;
            } else {
                handle.unmount().await.map_err(|e| {
                    VfsError::new(VfsErrorKind::Io, format!("FUSE unmount failed: {e}"))
                })?;
                self.closed_signal.cancel();
            }
            info!(mountpoint = %self.mountpoint.display(), "FUSE3 sink unmounted");
        } else {
            self.closed_signal.cancel();
        }
        Ok(())
    }
}

impl Drop for RunningFuse {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.closed_signal.cancel();
        // `MountHandle::drop` spawns an async unmount task automatically when dropped.
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FuseSink;

impl FuseSink {
    pub async fn start(
        root: Arc<dyn FsNode>,
        cfg: FuseConfig,
        cancel: CancelToken,
    ) -> VfsResult<RunningFuse> {
        let caps = root.capabilities();
        let read_only = cfg.read_only || caps.mutability == Mutability::ReadOnly;
        let (uid, gid) = current_uid_gid();

        let mut opts = MountOptions::default();
        opts.fs_name(&cfg.fs_name)
            .uid(uid)
            .gid(gid)
            .read_only(read_only)
            .allow_other(cfg.allow_other)
            .nonempty(cfg.nonempty);

        let closed_signal = CancelToken::new();
        let fs = FuseRawFs::new(
            root,
            cancel.clone(),
            closed_signal.clone(),
            read_only,
            uid,
            gid,
            Duration::from_millis(cfg.attr_ttl_ms),
        );

        let session = Session::new(opts);
        let handle = if cfg.unprivileged {
            session
                .mount_with_unprivileged(fs, &cfg.mountpoint)
                .await
        } else {
            session.mount(fs, &cfg.mountpoint).await
        }
        .map_err(|e| {
            VfsError::new(
                VfsErrorKind::BackendUnavailable,
                format!("FUSE3 mount at '{}' failed: {e}", cfg.mountpoint.display()),
            )
        })?;

        info!(
            mountpoint = %cfg.mountpoint.display(),
            read_only,
            unprivileged = cfg.unprivileged,
            "FUSE3 sink mounted"
        );

        Ok(RunningFuse {
            mountpoint: cfg.mountpoint,
            read_only,
            cancel,
            closed_signal,
            handle: Some(handle),
        })
    }
}
