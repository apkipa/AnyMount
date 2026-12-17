use std::convert::Infallible;
use std::fmt;
use std::io::SeekFrom;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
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
use dav_server::{DavHandler, DavMethodSet, DavOptionHide};
use http::header::{CONTENT_TYPE, USER_AGENT};
use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tracing::{debug, error, warn};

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

/// Point-in-time runtime counters for a live WebDAV sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebDavStatsSnapshot {
    pub requests: u64,
    pub errors: u64,
    pub active_requests: usize,
    pub readonly: bool,
}

#[derive(Debug)]
struct WebDavStats {
    requests: AtomicU64,
    errors: AtomicU64,
    active_requests: AtomicUsize,
    readonly: bool,
}

impl WebDavStats {
    fn new(readonly: bool) -> Arc<Self> {
        Arc::new(Self {
            requests: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            active_requests: AtomicUsize::new(0),
            readonly,
        })
    }

    fn snapshot(&self) -> WebDavStatsSnapshot {
        WebDavStatsSnapshot {
            requests: self.requests.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            active_requests: self.active_requests.load(Ordering::Relaxed),
            readonly: self.readonly,
        }
    }
}

struct InFlightGuard(Arc<WebDavStats>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.active_requests.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Live WebDAV sink handle holding the bound local address and background server task.
#[derive(Debug)]
pub struct RunningWebDav {
    local_addr: SocketAddr,
    stats: Arc<WebDavStats>,
    cancel: CancelToken,
    task: Option<JoinHandle<()>>,
}

impl RunningWebDav {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn stats(&self) -> WebDavStatsSnapshot {
        self.stats.snapshot()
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
        let is_readonly = root.capabilities().mutability == Mutability::ReadOnly;
        let mut builder = DavHandler::<IoCtx>::builder()
            .filesystem(Box::new(dav_fs))
            .allow_infinity_depth(false)
            .hide_symlinks(false)
            .hide_dot_prefix(DavOptionHide::Never)
            .autoindex(true)
            .read_buf_size(DAV_READ_BUF_SIZE)
            .methods(if is_readonly {
                DavMethodSet::WEBDAV_RO
            } else {
                DavMethodSet::WEBDAV_RW
            });
        if !is_readonly {
            builder = builder.locksystem(MemLs::new());
        }
        let dav = builder.build_handler();

        let stats = WebDavStats::new(is_readonly);
        let state = Arc::new(WebDavServerState {
            root,
            dav,
            max_propfind_depth: cfg.max_propfind_depth,
            instance_id: cfg.instance_id,
            readonly: is_readonly,
            stats: Arc::clone(&stats),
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
            stats,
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
    readonly: bool,
    stats: Arc<WebDavStats>,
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
    state.stats.requests.fetch_add(1, Ordering::Relaxed);
    state.stats.active_requests.fetch_add(1, Ordering::Relaxed);
    let _in_flight = InFlightGuard(Arc::clone(&state.stats));

    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let user_agent = req
        .headers()
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string();

    let resp = dispatch_request(&state, req).await;
    let status = resp.status();
    if status.is_server_error() {
        state.stats.errors.fetch_add(1, Ordering::Relaxed);
        error!(
            method = %method,
            path = %path,
            status = status.as_u16(),
            readonly = state.readonly,
            user_agent = %user_agent,
            "WebDAV request failed"
        );
    } else if status.is_client_error()
        && status != StatusCode::NOT_FOUND
        && status != StatusCode::PRECONDITION_FAILED
    {
        state.stats.errors.fetch_add(1, Ordering::Relaxed);
        warn!(
            method = %method,
            path = %path,
            status = status.as_u16(),
            readonly = state.readonly,
            user_agent = %user_agent,
            "WebDAV request rejected"
        );
    } else {
        debug!(
            method = %method,
            path = %path,
            status = status.as_u16(),
            "WebDAV request"
        );
    }
    resp
}

async fn dispatch_request(
    state: &WebDavServerState,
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
        && !state.readonly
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
                let len = buf.chunk().len();
                if len == 0 {
                    break;
                }
                let data = buf.copy_to_bytes(len);
                let off = if *append {
                    WriteOffset::Append
                } else {
                    WriteOffset::At(self.cursor)
                };
                let written = handle
                    .write_owned(&self.ctx, off, data)
                    .await
                    .map_err(map_vfs_err)?;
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
                .write_owned(&self.ctx, off, buf)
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
            Ok(chunk)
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
/// Register the `"webdav"` sink factory into `registry`.
pub fn register(registry: &mut anymount_graph::GraphRegistry) {
    use anymount_graph::{ParamDescriptor, SinkDescriptor};

    registry
        .register_typed_sink(
            "webdav",
            anymount_core::SinkExecModel::AsyncEventLoop,
            |_, _: WebDavConfig| Ok(()),
        )
        .describe_sink(
            SinkDescriptor::new(
                "webdav",
                "WebDAV Server",
                anymount_core::SinkExecModel::AsyncEventLoop,
                "Mount a VFS over local HTTP/WebDAV (works on every OS).",
            )
            .params(vec![
                ParamDescriptor::string("listen", "Listen address")
                    .default_str("127.0.0.1:8080")
                    .placeholder("127.0.0.1:0")
                    .description("Bind address; use :0 for an automatic free port."),
                ParamDescriptor::integer("max_propfind_depth", "Max PROPFIND depth")
                    .default_int(1)
                    .placeholder("1")
                    .description("Maximum RFC 4918 PROPFIND traversal depth (0 or 1)."),
            ]),
        );
}

#[cfg(test)]
mod tests {
    use super::*;
    use anymount_core::{Capabilities, MaybeAsync, VfsPathRef};
    use anymount_source_memfs::MemFs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    struct ReadOnlyWrap(Arc<dyn FsNode>);

    impl FsNode for ReadOnlyWrap {
        fn capabilities(&self) -> Capabilities {
            let mut caps = self.0.capabilities();
            caps.mutability = Mutability::ReadOnly;
            caps
        }

        fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            self.0.lookup(ctx, path)
        }

        fn list(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            limit: Option<usize>,
        ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
            self.0.list(ctx, path, limit)
        }

        fn open_read(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            self.0.open_read(ctx, path)
        }

        fn volume_space_hint(
            &self,
            ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            self.0
                .volume_space_hint(ctx)
                .map(|opt| opt.map(anymount_core::VolumeSpace::as_read_only))
        }
    }

    async fn raw_http(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, String, String) {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.expect("write req");
        if !body.is_empty() {
            stream.write_all(body).await.expect("write body");
        }
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.expect("read resp");
        let text = String::from_utf8_lossy(&resp);
        let (head, resp_body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .expect("HTTP status code");
        (status, head.to_string(), resp_body.to_string())
    }

    #[tokio::test]
    async fn rw_mount_serves_root_get_head_options_propfind_and_proppatch() {
        let mem = MemFs::new(1);
        mem.state()
            .insert_file(VfsPathRef::from_canonical("hello.txt").unwrap(), b"hi")
            .unwrap();
        mem.state()
            .insert_file(VfsPathRef::from_canonical(".env").unwrap(), b"A=1")
            .unwrap();

        let cancel = CancelToken::new();
        let cfg = WebDavConfig {
            listen: "127.0.0.1:0".to_string(),
            ..Default::default()
        };
        let srv = WebDavSink::start(Arc::new(mem), cfg, cancel.child())
            .await
            .unwrap();
        let addr = srv.local_addr();

        // Regression: previously GET / and HEAD / returned 405 on RW roots because
        // dav-server's handle_autoindex defaulted `self.allow == None` to false.
        let (st, _, body) = raw_http(addr, "GET", "/", &[], b"").await;
        assert_eq!(st, 200, "GET / on RW mount must not return 405");
        assert!(body.contains("hello.txt"), "body={body}");
        assert!(body.contains(".env"), "dotfiles should be visible: {body}");

        let (st, _, _) = raw_http(addr, "HEAD", "/", &[], b"").await;
        assert_eq!(st, 200, "HEAD / on RW mount must not return 405");

        let (st, head, _) = raw_http(addr, "OPTIONS", "/", &[], b"").await;
        assert_eq!(st, 200);
        assert!(head.to_ascii_lowercase().contains("dav:"));

        let (st, _, body) = raw_http(addr, "PROPFIND", "/", &[("Depth", "1")], b"").await;
        assert_eq!(st, 207);
        assert!(body.contains("hello.txt"), "propfind={body}");

        // Windows WebClient PROPPATCH (Win32LastModifiedTime) must return 207, not 501.
        let proppatch_xml = br#"<?xml version="1.0" encoding="utf-8"?>
<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:">
  <D:set><D:prop>
    <Z:Win32LastModifiedTime>Wed, 15 Dec 2026 00:00:00 GMT</Z:Win32LastModifiedTime>
  </D:prop></D:set>
</D:propertyupdate>"#;
        let (st, _, _) = raw_http(
            addr,
            "PROPPATCH",
            "/hello.txt",
            &[("Content-Type", "application/xml")],
            proppatch_xml,
        )
        .await;
        assert_eq!(st, 207, "PROPPATCH should be handled via dav-server proppatch feature");

        srv.shutdown().await;
    }

    #[tokio::test]
    async fn ro_mount_serves_root_get_head_and_rejects_put_with_405() {
        let mem = MemFs::new(2);
        mem.state()
            .insert_file(VfsPathRef::from_canonical("readme.txt").unwrap(), b"ro")
            .unwrap();
        let ro_root: Arc<dyn FsNode> = Arc::new(ReadOnlyWrap(Arc::new(mem)));

        let cancel = CancelToken::new();
        let cfg = WebDavConfig {
            listen: "127.0.0.1:0".to_string(),
            ..Default::default()
        };
        let srv = WebDavSink::start(ro_root, cfg, cancel.child())
            .await
            .unwrap();
        let addr = srv.local_addr();

        let (st, _, body) = raw_http(addr, "GET", "/", &[], b"").await;
        assert_eq!(st, 200);
        assert!(body.contains("readme.txt"));

        let (st, _, _) = raw_http(addr, "HEAD", "/", &[], b"").await;
        assert_eq!(st, 200);

        let (st, _, _) = raw_http(addr, "PROPFIND", "/", &[("Depth", "1")], b"").await;
        assert_eq!(st, 207);

        let (st, _, _) = raw_http(addr, "PUT", "/new.txt", &[], b"blocked").await;
        assert_eq!(st, 405);

        srv.shutdown().await;
    }
}
