use std::convert::Infallible;
use std::fmt;
use std::io::SeekFrom;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anymount_core::{
    BasicAttrPatch, BlobExecutor, BlobPlan, CancelToken, CreateDisposition, DeleteKind, FsNode,
    IoCtx, Mutability, MutableBlobHandle, NodeMeta, Timestamp, VfsError, VfsErrorKind, VfsPath,
    VfsResult, WriteOffset,
};
use bytes::{Buf, Bytes};
use dav_server::body::Body as DavBody;
use dav_server::davpath::DavPath;
use dav_server::fs::{
    DavDirEntry, DavFile, DavMetaData, FsError, FsFuture, FsResult, FsStream, GuardedFileSystem,
    OpenOptions, ReadDirMeta,
};
use dav_server::memls::MemLs;
use dav_server::{DavHandler, DavMethodSet};
use http::header::CONTENT_TYPE;
use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

const DAV_READ_BUF_SIZE: usize = 64 * 1024;
const INSTANCE_HEADER: &str = "x-anymount-instance";

#[derive(Debug, Clone)]
#[cfg_attr(feature = "graph", derive(serde::Deserialize))]
#[cfg_attr(feature = "graph", serde(default, deny_unknown_fields))]
pub struct WebDavConfig {
    pub listen: String,
    pub max_propfind_depth: u8,
    #[cfg_attr(feature = "graph", serde(skip))]
    pub instance_id: String,
}

impl Default for WebDavConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8080".to_string(),
            max_propfind_depth: 1,
            instance_id: "anymount-default".to_string(),
        }
    }
}

impl WebDavConfig {
    pub fn with_instance_id(mut self, instance_id: impl Into<String>) -> Self {
        self.instance_id = instance_id.into();
        self
    }

    #[cfg(feature = "graph")]
    pub fn from_table(
        sink_id: &str,
        params: &anymount_graph::toml::Table,
    ) -> Result<Self, anymount_graph::GraphError> {
        anymount_graph::deserialize_params(sink_id, params)
    }
}

/// Live WebDAV sink handle holding the bound local address and background server task.
#[derive(Debug)]
pub struct RunningWebDav {
    local_addr: SocketAddr,
    cancel: CancelToken,
    task: Option<JoinHandle<()>>,
}

impl RunningWebDav {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for RunningWebDav {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// RFC 4918 WebDAV HTTP/1.1 Sink powered by `dav-server 0.12` + `hyper 1.x`, declaring
/// `SinkExecModel::AsyncEventLoop` with true chunk-streaming GET/PUT, RFC 1123 Last-Modified,
/// ETag/If-None-Match, Range, COPY/MOVE, LOCK/UNLOCK (`MemLs`), and zero dependency on
/// `anymount-sources` or `anymount-ops`.
#[derive(Debug, Clone, Copy)]
pub struct WebDavSink;

impl WebDavSink {
    pub async fn start(
        root: Arc<dyn FsNode>,
        cfg: WebDavConfig,
        cancel: CancelToken,
    ) -> VfsResult<RunningWebDav> {
        let listener = TcpListener::bind(&cfg.listen).await.map_err(|e| {
            VfsError::with_source(
                VfsErrorKind::Io,
                format!("failed to bind WebDAV listener at {}", cfg.listen),
                e,
            )
        })?;
        let local_addr = listener.local_addr().map_err(|e| {
            VfsError::with_source(VfsErrorKind::Io, "failed to query local_addr", e)
        })?;

        let dav_fs = AnyMountDavFs {
            root: Arc::clone(&root),
        };
        let mut builder = DavHandler::<IoCtx>::builder()
            .filesystem(Box::new(dav_fs))
            .locksystem(MemLs::new())
            .allow_infinity_depth(false)
            .hide_symlinks(false)
            .read_buf_size(DAV_READ_BUF_SIZE);
        if root.capabilities().mutability == Mutability::ReadOnly {
            builder = builder.methods(DavMethodSet::WEBDAV_RO);
        }
        let dav = builder.build_handler();

        let state = Arc::new(WebDavServerState {
            root,
            dav,
            max_propfind_depth: cfg.max_propfind_depth,
            instance_id: cfg.instance_id,
            cancel: cancel.clone(),
        });

        let task = tokio::spawn(async move {
            loop {
                let accept_res = tokio::select! {
                    _ = state.cancel.cancelled() => {
                        debug!("WebDAV server draining on CancelToken");
                        break;
                    }
                    res = listener.accept() => res,
                };
                let (stream, peer) = match accept_res {
                    Ok(pair) => pair,
                    Err(e) => {
                        warn!(error = %e, "WebDAV accept error");
                        continue;
                    }
                };
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let cancel = st.cancel.clone();
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req| {
                        let st = Arc::clone(&st);
                        async move { Ok::<_, Infallible>(handle_request(st, req).await) }
                    });
                    let conn = http1::Builder::new().serve_connection(io, service);
                    tokio::pin!(conn);
                    tokio::select! {
                        res = &mut conn => {
                            if let Err(e) = res {
                                debug!(peer = %peer, error = %e, "WebDAV HTTP connection closed");
                            }
                        }
                        () = cancel.cancelled() => {
                            conn.as_mut().graceful_shutdown();
                            let _ = conn.await;
                        }
                    }
                });
            }
        });

        Ok(RunningWebDav {
            local_addr,
            cancel,
            task: Some(task),
        })
    }
}

struct WebDavServerState {
    root: Arc<dyn FsNode>,
    dav: DavHandler<IoCtx>,
    max_propfind_depth: u8,
    instance_id: String,
    cancel: CancelToken,
}

fn text_resp(status: StatusCode, body: &'static str) -> Response<DavBody> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(DavBody::from(body))
        .expect("valid response")
}

fn xml_error_resp(status: StatusCode, xml: &'static str) -> Response<DavBody> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(DavBody::from(xml))
        .expect("valid response")
}

async fn handle_request(
    state: Arc<WebDavServerState>,
    req: Request<Incoming>,
) -> Response<DavBody> {
    // 1. Protocol-level self-loop guard (`docs/DESIGN.md §4.4`)
    if let Some(inst) = req.headers().get(INSTANCE_HEADER)
        && inst.to_str().ok() == Some(state.instance_id.as_str())
    {
        return text_resp(StatusCode::LOOP_DETECTED, "AnyMount WebDAV loop detected");
    }

    // 2. Enforce configured `max_propfind_depth` (RFC 4918 §9.1: 403 + propfind-finite-depth)
    if req.method().as_str() == "PROPFIND" {
        let depth_hdr = req
            .headers()
            .get("depth")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("1")
            .trim();
        let too_deep = match depth_hdr {
            "0" => false,
            "1" => state.max_propfind_depth < 1,
            _ => true,
        };
        if too_deep {
            return xml_error_resp(
                StatusCode::FORBIDDEN,
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:error xmlns:D=\"DAV:\"><D:propfind-finite-depth/></D:error>",
            );
        }
    }

    let ctx = IoCtx::new(state.cancel.clone());

    // 3. Protect active `combine` mountpoints & virtual ancestors BEFORE `dav-server`
    //    attempts recursive collection deletion on `DELETE`!
    if req.method().as_str() == "DELETE"
        && state.root.capabilities().mutability != Mutability::ReadOnly
        && let Ok(dav_path) = DavPath::new(req.uri().path())
        && let Ok(vfs_path) = dav_path_to_vfs(&dav_path)
        && let Err(err) = state
            .root
            .check_deletable(&ctx, vfs_path.as_ref(), DeleteKind::Any)
            .await
        && err.kind() == VfsErrorKind::Busy
    {
        return text_resp(StatusCode::CONFLICT, "cannot delete active mountpoint or ancestor");
    }

    state.dav.handle_guarded(req, String::new(), ctx).await
}

// ---------------------------------------------------------------------------
// `dav-server` `GuardedFileSystem<IoCtx>` adapter over `Arc<dyn FsNode>`
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AnyMountDavFs {
    root: Arc<dyn FsNode>,
}

fn dav_path_to_vfs(path: &DavPath) -> FsResult<VfsPath> {
    let s = std::str::from_utf8(path.as_bytes()).map_err(|_| FsError::Forbidden)?;
    VfsPath::parse_posix(s).map_err(|_| FsError::Forbidden)
}

fn map_vfs_err(err: VfsError) -> FsError {
    match err.kind() {
        VfsErrorKind::NotFound | VfsErrorKind::DeletePending => FsError::NotFound,
        VfsErrorKind::ParentNotFound => FsError::NotFound,
        VfsErrorKind::AlreadyExists | VfsErrorKind::DirectoryNotEmpty => FsError::Exists,
        VfsErrorKind::ReadOnly
        | VfsErrorKind::PermissionDenied
        | VfsErrorKind::NotADirectory
        | VfsErrorKind::IsADirectory
        | VfsErrorKind::InvalidPath
        | VfsErrorKind::Busy => FsError::Forbidden,
        VfsErrorKind::CrossDevice => FsError::IsRemote,
        VfsErrorKind::NameTooLong => FsError::PathTooLong,
        VfsErrorKind::OutOfSpace => FsError::InsufficientStorage,
        VfsErrorKind::Unsupported => FsError::NotImplemented,
        VfsErrorKind::Cancelled
        | VfsErrorKind::TimedOut
        | VfsErrorKind::BackendUnavailable
        | VfsErrorKind::CorruptArchive
        | VfsErrorKind::Io => FsError::GeneralFailure,
    }
}

#[derive(Debug, Clone)]
struct AnyMountMeta(NodeMeta);

impl DavMetaData for AnyMountMeta {
    fn len(&self) -> u64 {
        self.0.blob_size().unwrap_or(0)
    }

    fn modified(&self) -> FsResult<SystemTime> {
        Ok(self
            .0
            .timestamps
            .modified
            .or(self.0.timestamps.changed)
            .or(self.0.timestamps.created)
            .map(Timestamp::to_system_time)
            .unwrap_or(UNIX_EPOCH))
    }

    fn is_dir(&self) -> bool {
        self.0.is_dir()
    }

    fn is_symlink(&self) -> bool {
        false
    }

    fn etag(&self) -> Option<String> {
        match self.0.blob_fingerprint() {
            Some(fp) => {
                let size = fp.size.unwrap_or(0);
                let mtime = fp.modified.map(|t| t.secs()).unwrap_or(0);
                Some(format!(
                    "{:x}-{:x}-{:x}-{:x}",
                    self.0.key.as_u64(),
                    size,
                    mtime,
                    fp.transform_hash
                ))
            }
            None => Some(format!("dir-{:x}", self.0.key.as_u64())),
        }
    }

    fn accessed(&self) -> FsResult<SystemTime> {
        self.0
            .timestamps
            .accessed
            .map(Timestamp::to_system_time)
            .ok_or(FsError::NotImplemented)
    }

    fn created(&self) -> FsResult<SystemTime> {
        self.0
            .timestamps
            .created
            .map(Timestamp::to_system_time)
            .ok_or(FsError::NotImplemented)
    }

    fn status_changed(&self) -> FsResult<SystemTime> {
        self.0
            .timestamps
            .changed
            .map(Timestamp::to_system_time)
            .ok_or(FsError::NotImplemented)
    }
}

struct AnyMountDirEntry(NodeMeta);

impl DavDirEntry for AnyMountDirEntry {
    fn name(&self) -> Vec<u8> {
        self.0.canonical_name.as_bytes().to_vec()
    }

    fn metadata(&'_ self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        let meta: Box<dyn DavMetaData> = Box::new(AnyMountMeta(self.0.clone()));
        Box::pin(async move { Ok(meta) })
    }
}

enum DavFileMode {
    ReadPlan(BlobPlan),
    Mutable {
        handle: Box<dyn MutableBlobHandle>,
        append: bool,
    },
}

struct AnyMountDavFile {
    ctx: IoCtx,
    meta: NodeMeta,
    cursor: u64,
    mode: DavFileMode,
}

impl fmt::Debug for AnyMountDavFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnyMountDavFile")
            .field("cursor", &self.cursor)
            .field("key", &self.meta.key)
            .finish()
    }
}

impl DavFile for AnyMountDavFile {
    fn metadata(&'_ mut self) -> FsFuture<'_, Box<dyn DavMetaData>> {
        Box::pin(async move {
            if let DavFileMode::Mutable { handle, .. } = &self.mode {
                let fresh = handle
                    .current_meta(&self.ctx)
                    .await
                    .map_err(map_vfs_err)?;
                self.meta = fresh;
            }
            Ok(Box::new(AnyMountMeta(self.meta.clone())) as Box<dyn DavMetaData>)
        })
    }

    fn write_buf(&'_ mut self, mut buf: Box<dyn Buf + Send>) -> FsFuture<'_, ()> {
        Box::pin(async move {
            let DavFileMode::Mutable { handle, append } = &self.mode else {
                return Err(FsError::Forbidden);
            };
            while buf.has_remaining() {
                let chunk = buf.chunk();
                if chunk.is_empty() {
                    break;
                }
                let data = chunk.to_vec();
                let len = data.len();
                let off = if *append {
                    WriteOffset::Append
                } else {
                    WriteOffset::At(self.cursor)
                };
                let written = handle
                    .write_owned(&self.ctx, off, data)
                    .await
                    .map_err(map_vfs_err)?;
                buf.advance(len);
                self.cursor = self.cursor.saturating_add(written as u64);
            }
            Ok(())
        })
    }

    fn write_bytes(&'_ mut self, buf: Bytes) -> FsFuture<'_, ()> {
        Box::pin(async move {
            let DavFileMode::Mutable { handle, append } = &self.mode else {
                return Err(FsError::Forbidden);
            };
            if buf.is_empty() {
                return Ok(());
            }
            let off = if *append {
                WriteOffset::Append
            } else {
                WriteOffset::At(self.cursor)
            };
            let written = handle
                .write_owned(&self.ctx, off, buf.to_vec())
                .await
                .map_err(map_vfs_err)?;
            self.cursor = self.cursor.saturating_add(written as u64);
            Ok(())
        })
    }

    fn read_bytes(&'_ mut self, count: usize) -> FsFuture<'_, Bytes> {
        Box::pin(async move {
            if count == 0 {
                return Ok(Bytes::new());
            }
            let chunk = match &mut self.mode {
                DavFileMode::ReadPlan(plan) => {
                    BlobExecutor::read_owned(plan, &self.ctx, self.cursor, count)
                        .await
                        .map_err(map_vfs_err)?
                }
                DavFileMode::Mutable { handle, .. } => handle
                    .read_owned(&self.ctx, self.cursor, count)
                    .await
                    .map_err(map_vfs_err)?,
            };
            self.cursor = self.cursor.saturating_add(chunk.len() as u64);
            Ok(Bytes::from(chunk))
        })
    }

    fn seek(&'_ mut self, pos: SeekFrom) -> FsFuture<'_, u64> {
        Box::pin(async move {
            let cur_len = match &self.mode {
                DavFileMode::Mutable { handle, .. } => {
                    let fresh = handle.current_meta(&self.ctx).await.map_err(map_vfs_err)?;
                    self.meta = fresh;
                    self.meta.blob_size().unwrap_or(0)
                }
                DavFileMode::ReadPlan(_) => self.meta.blob_size().unwrap_or(0),
            };
            let next: i128 = match pos {
                SeekFrom::Start(n) => n as i128,
                SeekFrom::Current(d) => (self.cursor as i128) + (d as i128),
                SeekFrom::End(d) => (cur_len as i128) + (d as i128),
            };
            if next < 0 {
                return Err(FsError::GeneralFailure);
            }
            self.cursor = u64::try_from(next).map_err(|_| FsError::GeneralFailure)?;
            Ok(self.cursor)
        })
    }

    fn flush(&'_ mut self) -> FsFuture<'_, ()> {
        Box::pin(async move {
            if let DavFileMode::Mutable { handle, .. } = &self.mode {
                handle.flush(&self.ctx).await.map_err(map_vfs_err)?;
            }
            Ok(())
        })
    }
}

impl GuardedFileSystem<IoCtx> for AnyMountDavFs {
    fn open<'a>(
        &'a self,
        path: &'a DavPath,
        options: OpenOptions,
        ctx: &'a IoCtx,
    ) -> FsFuture<'a, Box<dyn DavFile>> {
        Box::pin(async move {
            let vfs_path = dav_path_to_vfs(path)?;
            let needs_write = options.write
                || options.append
                || options.create
                || options.create_new
                || options.truncate;

            if needs_write {
                let disp = if options.create_new {
                    CreateDisposition::CreateNew
                } else if options.create && options.truncate {
                    CreateDisposition::CreateOrTruncate
                } else if options.create {
                    CreateDisposition::OpenOrCreate
                } else if options.truncate {
                    CreateDisposition::TruncateExisting
                } else {
                    CreateDisposition::OpenExisting
                };
                let (meta, handle) = self
                    .root
                    .open_mutable(ctx, vfs_path.as_ref(), disp, options.read)
                    .await
                    .map_err(map_vfs_err)?;
                let cursor = if options.append {
                    meta.blob_size().unwrap_or(0)
                } else {
                    0
                };
                return Ok(Box::new(AnyMountDavFile {
                    ctx: ctx.clone(),
                    meta,
                    cursor,
                    mode: DavFileMode::Mutable {
                        handle,
                        append: options.append,
                    },
                }) as Box<dyn DavFile>);
            }

            let (meta, plan) = self
                .root
                .open_read(ctx, vfs_path.as_ref())
                .await
                .map_err(map_vfs_err)?;
            Ok(Box::new(AnyMountDavFile {
                ctx: ctx.clone(),
                meta,
                cursor: 0,
                mode: DavFileMode::ReadPlan(plan),
            }) as Box<dyn DavFile>)
        })
    }

    fn read_dir<'a>(
        &'a self,
        path: &'a DavPath,
        _meta: ReadDirMeta,
        ctx: &'a IoCtx,
    ) -> FsFuture<'a, FsStream<Box<dyn DavDirEntry>>> {
        Box::pin(async move {
            let vfs_path = dav_path_to_vfs(path)?;
            let entries = self
                .root
                .list(ctx, vfs_path.as_ref(), None)
                .await
                .map_err(map_vfs_err)?;
            let stream = futures_lite::stream::iter(
                entries
                    .into_iter()
                    .map(|m| Ok(Box::new(AnyMountDirEntry(m)) as Box<dyn DavDirEntry>)),
            );
            Ok(Box::pin(stream) as FsStream<Box<dyn DavDirEntry>>)
        })
    }

    fn metadata<'a>(
        &'a self,
        path: &'a DavPath,
        ctx: &'a IoCtx,
    ) -> FsFuture<'a, Box<dyn DavMetaData>> {
        Box::pin(async move {
            let vfs_path = dav_path_to_vfs(path)?;
            let meta = self
                .root
                .lookup(ctx, vfs_path.as_ref())
                .await
                .map_err(map_vfs_err)?;
            Ok(Box::new(AnyMountMeta(meta)) as Box<dyn DavMetaData>)
        })
    }

    fn symlink_metadata<'a>(
        &'a self,
        path: &'a DavPath,
        ctx: &'a IoCtx,
    ) -> FsFuture<'a, Box<dyn DavMetaData>> {
        self.metadata(path, ctx)
    }

    fn create_dir<'a>(&'a self, path: &'a DavPath, ctx: &'a IoCtx) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let vfs_path = dav_path_to_vfs(path)?;
            self.root
                .create_dir(ctx, vfs_path.as_ref())
                .await
                .map(|_| ())
                .map_err(map_vfs_err)
        })
    }

    fn remove_dir<'a>(&'a self, path: &'a DavPath, ctx: &'a IoCtx) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let vfs_path = dav_path_to_vfs(path)?;
            self.root
                .delete(ctx, vfs_path.as_ref(), DeleteKind::DirOnly)
                .await
                .map_err(map_vfs_err)
        })
    }

    fn remove_file<'a>(&'a self, path: &'a DavPath, ctx: &'a IoCtx) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let vfs_path = dav_path_to_vfs(path)?;
            self.root
                .delete(ctx, vfs_path.as_ref(), DeleteKind::FileOnly)
                .await
                .map_err(map_vfs_err)
        })
    }

    fn rename<'a>(
        &'a self,
        from: &'a DavPath,
        to: &'a DavPath,
        ctx: &'a IoCtx,
    ) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let from_vfs = dav_path_to_vfs(from)?;
            let to_vfs = dav_path_to_vfs(to)?;
            self.root
                .rename(ctx, from_vfs.as_ref(), to_vfs.as_ref(), true)
                .await
                .map_err(map_vfs_err)
        })
    }

    fn copy<'a>(
        &'a self,
        from: &'a DavPath,
        to: &'a DavPath,
        ctx: &'a IoCtx,
    ) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let from_vfs = dav_path_to_vfs(from)?;
            let to_vfs = dav_path_to_vfs(to)?;
            let (_, plan) = self
                .root
                .open_read(ctx, from_vfs.as_ref())
                .await
                .map_err(map_vfs_err)?;
            let (_, dst_handle) = self
                .root
                .open_mutable(ctx, to_vfs.as_ref(), CreateDisposition::CreateOrTruncate, false)
                .await
                .map_err(map_vfs_err)?;

            BlobExecutor::copy_to_mutable(&plan, dst_handle.as_ref(), ctx)
                .await
                .map_err(map_vfs_err)?;
            dst_handle.flush(ctx).await.map_err(map_vfs_err)
        })
    }

    fn set_accessed<'a>(
        &'a self,
        path: &'a DavPath,
        tm: SystemTime,
        ctx: &IoCtx,
    ) -> FsFuture<'a, ()> {
        let ctx = ctx.clone();
        Box::pin(async move {
            let vfs_path = dav_path_to_vfs(path)?;
            self.root
                .set_basic_attrs(
                    &ctx,
                    vfs_path.as_ref(),
                    BasicAttrPatch {
                        accessed: Some(Timestamp::from_system_time(tm)),
                        ..Default::default()
                    },
                )
                .await
                .map_err(map_vfs_err)
        })
    }

    fn set_modified<'a>(
        &'a self,
        path: &'a DavPath,
        tm: SystemTime,
        ctx: &'a IoCtx,
    ) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let vfs_path = dav_path_to_vfs(path)?;
            self.root
                .set_basic_attrs(
                    ctx,
                    vfs_path.as_ref(),
                    BasicAttrPatch {
                        modified: Some(Timestamp::from_system_time(tm)),
                        ..Default::default()
                    },
                )
                .await
                .map_err(map_vfs_err)
        })
    }

    fn set_created<'a>(
        &'a self,
        path: &'a DavPath,
        tm: SystemTime,
        ctx: &'a IoCtx,
    ) -> FsFuture<'a, ()> {
        Box::pin(async move {
            let vfs_path = dav_path_to_vfs(path)?;
            self.root
                .set_basic_attrs(
                    ctx,
                    vfs_path.as_ref(),
                    BasicAttrPatch {
                        created: Some(Timestamp::from_system_time(tm)),
                        ..Default::default()
                    },
                )
                .await
                .map_err(map_vfs_err)
        })
    }

    fn get_quota<'a>(&'a self, ctx: &'a IoCtx) -> FsFuture<'a, (u64, Option<u64>)> {
        Box::pin(async move {
            let Some(space) = self.root.volume_space_hint(ctx).await else {
                return Err(FsError::NotImplemented);
            };
            let used = space.total_bytes.saturating_sub(space.available_bytes);
            Ok((used, Some(space.total_bytes)))
        })
    }
}

#[cfg(feature = "graph")]
mod graph_binding {
    use super::*;
    use anymount_core::SinkExecModel;
    use anymount_graph::{GraphError, GraphRegistry, SinkFactory, toml};

    #[derive(Debug)]
    struct WebDavSinkFactory;

    impl SinkFactory for WebDavSinkFactory {
        fn kind(&self) -> &str {
            "webdav"
        }

        fn exec_model(&self) -> SinkExecModel {
            SinkExecModel::AsyncEventLoop
        }

        fn validate(&self, sink_id: &str, params: &toml::Table) -> Result<(), GraphError> {
            let _ = WebDavConfig::from_table(sink_id, params)?;
            Ok(())
        }
    }

    /// Register the `"webdav"` sink factory into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry.register_sink(WebDavSinkFactory);
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
