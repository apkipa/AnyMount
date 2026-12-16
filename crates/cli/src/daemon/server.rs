use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anymount_core::{BlobExecutor, IoCtx, WriteOffset};
use bytes::Bytes;
use http::{HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::daemon::api::{
    ApiErrorDto, LogsResponseDto, ReloadGraphRequest, RenderTomlRequest, RenderTomlResponse,
    RunGraphRequest, SaveGraphRequest, SaveLayoutRequest, SaveScriptRequest, StartGraphRequest,
    StopGraphRequest, ValidateRequest, VfsCopyRequest, VfsDeleteRequest, VfsMkdirRequest,
    VfsRenameRequest,
};
use crate::daemon::codec::render_graph_doc_to_toml;
use crate::daemon::{DaemonEvent, DaemonState};

#[cfg(feature = "webui")]
const WEBUI_INDEX_HTML_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/webui_index.html.gz"));

const MAX_JSON_BODY_BYTES: usize = 4 * 1024 * 1024;
const STREAM_CHUNK_BYTES: usize = 256 * 1024;

type RespBody = BoxBody<Bytes, Infallible>;

/// Lightweight streaming HTTP body backed by an mpsc channel (used for SSE and chunked downloads).
struct ChannelBody {
    rx: mpsc::Receiver<Bytes>,
}

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

pub async fn serve(
    listener: TcpListener,
    state: Arc<DaemonState>,
    cancel: anymount_core::CancelToken,
) {
    info!(addr = %state.addr(), "AnyMount daemon HTTP/SSE control plane listening");
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            accept = listener.accept() => {
                let (stream, _peer) = match accept {
                    Ok(pair) => pair,
                    Err(e) => {
                        warn!(error = %e, "Daemon accept error");
                        continue;
                    }
                };
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| {
                        let st = Arc::clone(&state);
                        async move { Ok::<_, Infallible>(handle_request(req, st).await) }
                    });
                    if let Err(e) = http1::Builder::new().serve_connection(io, svc).await
                        && !e.is_incomplete_message()
                    {
                        warn!(error = %e, "Daemon HTTP connection error");
                    }
                });
            }
        }
    }
}

/// Zero-friction localhost guard:
/// - Rejects non-localhost `Host` headers (blocks DNS rebinding).
/// - For mutating methods (`POST`/`PUT`/`DELETE`), rejects cross-site browser requests via
///   `Sec-Fetch-Site` / `Origin` so external web pages cannot call the local control API,
///   while direct localhost WebUI tabs and CLI requests work seamlessly with zero login UI.
fn check_localhost_guard(req: &Request<Incoming>) -> Result<(), &'static str> {
    if let Some(host) = req.headers().get(header::HOST).and_then(|v| v.to_str().ok())
        && !is_localhost_authority(host)
    {
        return Err("forbidden Host header (localhost only)");
    }
    if matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    ) {
        if let Some(sfs) = req
            .headers()
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            && !matches!(sfs, "same-origin" | "none")
        {
            return Err("forbidden cross-site browser request");
        }
        if let Some(origin) = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            && !is_localhost_origin(origin)
        {
            return Err("forbidden Origin header");
        }
    }
    Ok(())
}

fn is_localhost_authority(authority: &str) -> bool {
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

fn is_localhost_origin(origin: &str) -> bool {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .unwrap_or("");
    let authority = rest.split('/').next().unwrap_or("");
    is_localhost_authority(authority)
}

async fn handle_request(req: Request<Incoming>, state: Arc<DaemonState>) -> Response<RespBody> {
    if let Err(msg) = check_localhost_guard(&req) {
        return json_error(StatusCode::FORBIDDEN, msg);
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();

    // WebUI entry & raw SVG favicon (served directly from assets/icon.svg without URI encoding)
    if method == Method::GET && path == "/favicon.svg" {
        const FAVICON_SVG: &[u8] = include_bytes!("../../../../assets/icon.svg");
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/svg+xml")
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(full_body(Bytes::from_static(FAVICON_SVG)))
            .unwrap();
    }
    if method == Method::GET && (path == "/" || path == "/index.html") {
        let accepts_gzip = req
            .headers()
            .get(header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').any(|enc| enc.trim().starts_with("gzip")));
        return serve_webui(&state, accepts_gzip);
    }

    // Core API routes
    match (method.clone(), path.as_str()) {
        (Method::GET, "/api/v1/health") => json_ok(&state.health().await),
        (Method::GET, "/api/v1/schema") => json_ok(&state.schema()),
        (Method::GET, "/api/v1/scripts") => json_ok(&state.list_scripts()),
        (Method::POST, "/api/v1/shutdown") => {
            info!("Shutdown requested via control API");
            state.trigger_shutdown();
            json_ok_flag()
        }
        (Method::GET, "/api/v1/graphs") => json_ok(&state.list_graphs().await),
        (Method::POST, "/api/v1/run") => match read_json::<RunGraphRequest>(req).await {
            Ok(body) => json_result(state.run_graph(body).await),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::POST, "/api/v1/stop-all") => {
            json_ok(&serde_json::json!({ "stopped": state.stop_all_graphs().await }))
        }
        (Method::POST, "/api/v1/validate") => match read_json::<ValidateRequest>(req).await {
            Ok(body) => json_ok(&state.validate_toml(&body.toml)),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::POST, "/api/v1/render-toml") => match read_json::<RenderTomlRequest>(req).await {
            Ok(body) => {
                json_result(render_graph_doc_to_toml(&body.doc).map(|toml| RenderTomlResponse { toml }))
            }
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::POST, "/api/v1/vfs/copy") => match read_json::<VfsCopyRequest>(req).await {
            Ok(body) => json_result(state.vfs_copy(body).await),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::GET, "/api/v1/logs") => {
            let params = parse_query(&query);
            let limit = params
                .get("limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(200)
                .min(1000);
            let entries = state.log_bus().recent(limit);
            json_ok(&LogsResponseDto { entries })
        }
        (Method::GET, "/api/v1/events") => serve_sse(state),
        _ => {
            if let Some(rest) = path.strip_prefix("/api/v1/graphs/") {
                handle_graph_route(method, rest, &query, req, state).await
            } else if let Some(rest) = path.strip_prefix("/api/v1/scripts/") {
                handle_script_route(method, rest, req, state).await
            } else {
                json_error(StatusCode::NOT_FOUND, "endpoint not found")
            }
        }
    }
}

async fn handle_script_route(
    method: Method,
    rest: &str,
    req: Request<Incoming>,
    state: Arc<DaemonState>,
) -> Response<RespBody> {
    if rest.contains('/') {
        return json_error(StatusCode::NOT_FOUND, "endpoint not found");
    }
    let id = percent_decode(rest, false);
    match method {
        Method::PUT => match read_json::<SaveScriptRequest>(req).await {
            Ok(body) => json_result(state.save_script(&id, body).await),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        Method::DELETE => json_ok_unit(state.delete_script(&id).await),
        _ => json_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
    }
}

async fn handle_graph_route(
    method: Method,
    rest: &str,
    query: &str,
    req: Request<Incoming>,
    state: Arc<DaemonState>,
) -> Response<RespBody> {
    let mut parts = rest.splitn(2, '/');
    let raw_name = parts.next().unwrap_or("");
    let name = percent_decode(raw_name, false);
    let sub = parts.next();

    match (method, sub) {
        (Method::GET, None) => match state.get_graph(&name).await {
            Ok(detail) => json_ok(&detail),
            Err(e) => json_error(StatusCode::NOT_FOUND, &e),
        },
        (Method::GET, Some("stats")) => match state.graph_stats(&name).await {
            Ok(stats) => json_ok(&stats),
            Err(e) => json_error(StatusCode::NOT_FOUND, &e),
        },
        (Method::PUT, None) => match read_json::<SaveGraphRequest>(req).await {
            Ok(body) => json_result(state.save_graph(&name, body).await),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::DELETE, None) => match state.delete_graph(&name).await {
            Ok(()) => json_ok_flag(),
            Err(e) => json_error(StatusCode::NOT_FOUND, &e),
        },
        (Method::POST, Some("layout")) => match read_json::<SaveLayoutRequest>(req).await {
            Ok(body) => json_ok_unit(
                state
                    .save_layout(&name, body.subgraph.as_deref(), body.positions)
                    .await,
            ),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::POST, Some("start")) => match read_json_or_default::<StartGraphRequest>(req).await {
            Ok(b) => json_result(state.start_graph(&name, &b.sinks).await),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::POST, Some("stop")) => match read_json_or_default::<StopGraphRequest>(req).await {
            Ok(b) => json_result(state.stop_graph(&name, b.sink.as_deref()).await),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::POST, Some("reload")) => match read_json_or_default::<ReloadGraphRequest>(req).await {
            Ok(b) => json_result(state.reload_graph(&name, b.toml).await),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::GET, Some("ls")) => {
            let params = parse_query(query);
            let node = params.get("node").map(String::as_str);
            let vfs_path = params.get("path").map(String::as_str).unwrap_or("/");
            json_result(state.list_dir(&name, node, vfs_path).await)
        }
        (Method::GET, Some("read")) => {
            let params = parse_query(query);
            let node = params.get("node").map(String::as_str);
            let vfs_path = params.get("path").map(String::as_str).unwrap_or("/");
            let download = params
                .get("download")
                .is_some_and(|v| v == "1" || v == "true");

            if download {
                match state.open_read_plan(&name, node, vfs_path).await {
                    Ok((meta, plan)) => {
                        let total_size = meta.blob_size();
                        let (tx, rx) = mpsc::channel::<Bytes>(8);
                        tokio::spawn(async move {
                            let ctx = IoCtx::default();
                            let mut offset = 0u64;
                            loop {
                                match BlobExecutor::read_owned(
                                    &plan,
                                    &ctx,
                                    offset,
                                    STREAM_CHUNK_BYTES,
                                )
                                .await
                                {
                                    Ok(chunk) if chunk.is_empty() => break,
                                    Ok(chunk) => {
                                        offset += chunk.len() as u64;
                                        if tx.send(chunk).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        warn!(error = %e, "Download stream interrupted");
                                        break;
                                    }
                                }
                            }
                        });
                        let fname = vfs_path.rsplit('/').next().unwrap_or("download.bin");
                        let safe_fname: String = fname
                            .chars()
                            .filter(|c| !matches!(c, '"' | '\\' | '\r' | '\n'))
                            .collect();
                        let mut builder = Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/octet-stream")
                            .header(header::CACHE_CONTROL, "no-store")
                            .header(
                                header::CONTENT_DISPOSITION,
                                format!("attachment; filename=\"{safe_fname}\""),
                            );
                        if let Some(sz) = total_size {
                            builder = builder
                                .header(header::CONTENT_LENGTH, sz.to_string())
                                .header("x-anymount-total-size", sz.to_string());
                        }
                        builder.body(ChannelBody { rx }.boxed()).unwrap()
                    }
                    Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                }
            } else {
                let offset = params
                    .get("offset")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                let len = params
                    .get("len")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(65536);
                match state
                    .read_file_slice(&name, node, vfs_path, offset, len)
                    .await
                {
                    Ok((bytes, total_size)) => {
                        let mut builder = Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/octet-stream")
                            .header(header::CACHE_CONTROL, "no-store");
                        if let Some(sz) = total_size {
                            builder = builder.header("x-anymount-total-size", sz.to_string());
                        }
                        builder.body(full_body(bytes)).unwrap()
                    }
                    Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
                }
            }
        }
        (Method::POST, Some("mkdir")) => match read_json::<VfsMkdirRequest>(req).await {
            Ok(b) => json_ok_unit(state.vfs_mkdir(&name, &b.node, &b.path).await),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::POST, Some("rename")) => match read_json::<VfsRenameRequest>(req).await {
            Ok(b) => json_ok_unit(
                state
                    .vfs_rename(&name, &b.node, &b.from, &b.to, b.replace)
                    .await,
            ),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::POST, Some("delete")) => match read_json::<VfsDeleteRequest>(req).await {
            Ok(b) => json_ok_unit(state.vfs_delete(&name, &b.node, &b.path, b.recursive).await),
            Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
        },
        (Method::PUT, Some("upload")) => {
            let params = parse_query(query);
            let Some(node) = params.get("node").map(String::as_str).filter(|s| !s.is_empty())
            else {
                return json_error(StatusCode::BAD_REQUEST, "missing 'node' query parameter");
            };
            let Some(vfs_path) = params
                .get("path")
                .map(String::as_str)
                .filter(|s| !s.is_empty())
            else {
                return json_error(StatusCode::BAD_REQUEST, "missing 'path' query parameter");
            };
            let handle = match state.vfs_open_upload(&name, node, vfs_path).await {
                Ok(h) => h,
                Err(e) => return json_error(StatusCode::BAD_REQUEST, &e),
            };
            let mut body = req.into_body();
            let ctx = IoCtx::default();
            let mut offset = 0u64;
            while let Some(frame_res) = body.frame().await {
                let frame = match frame_res {
                    Ok(f) => f,
                    Err(e) => {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            &format!("upload stream error: {e}"),
                        );
                    }
                };
                if let Ok(chunk) = frame.into_data()
                    && !chunk.is_empty()
                {
                    let n = chunk.len() as u64;
                    if let Err(e) = handle
                        .write_owned(&ctx, WriteOffset::At(offset), chunk)
                        .await
                    {
                        return json_error(StatusCode::BAD_REQUEST, &e.to_string());
                    }
                    offset += n;
                }
            }
            if let Err(e) = handle.flush(&ctx).await {
                return json_error(StatusCode::BAD_REQUEST, &e.to_string());
            }
            json_ok(&serde_json::json!({ "ok": true, "bytes_written": offset }))
        }
        _ => json_error(StatusCode::NOT_FOUND, "graph endpoint not found"),
    }
}

fn serve_webui(state: &DaemonState, accepts_gzip: bool) -> Response<RespBody> {
    if !state.webui_enabled() {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(full_body(Bytes::from_static(
                b"AnyMount WebUI is disabled (--no-webui).\n",
            )))
            .unwrap();
    }
    #[cfg(feature = "webui")]
    {
        if accepts_gzip {
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                .header(header::CONTENT_ENCODING, "gzip")
                .header(header::VARY, "Accept-Encoding")
                .header(header::CACHE_CONTROL, "no-cache")
                .body(full_body(Bytes::from_static(WEBUI_INDEX_HTML_GZ)))
                .unwrap();
        }
        use std::io::Read;
        let mut decoder = flate2::read::GzDecoder::new(WEBUI_INDEX_HTML_GZ);
        let mut html = Vec::with_capacity(WEBUI_INDEX_HTML_GZ.len() * 3);
        let _ = decoder.read_to_end(&mut html);
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::VARY, "Accept-Encoding")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(full_body(Bytes::from(html)))
            .unwrap()
    }
    #[cfg(not(feature = "webui"))]
    {
        let _ = accepts_gzip;
        Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(full_body(Bytes::from_static(
                b"AnyMount binary was compiled without the 'webui' feature.\n",
            )))
            .unwrap()
    }
}

fn serve_sse(state: Arc<DaemonState>) -> Response<RespBody> {
    let (tx, rx) = mpsc::channel::<Bytes>(64);
    let mut log_rx = state.log_bus().subscribe();
    let mut ev_rx = state.subscribe_events();

    tokio::spawn(async move {
        if tx
            .send(Bytes::from_static(b"event: connected\ndata: {}\n\n"))
            .await
            .is_err()
        {
            return;
        }
        let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(20));
        heartbeat.tick().await;
        loop {
            tokio::select! {
                res = log_rx.recv() => {
                    match res {
                        Ok(entry) => {
                            if let Ok(json) = serde_json::to_string(&entry) {
                                let frame = format!("event: log\ndata: {json}\n\n");
                                if tx.send(Bytes::from(frame)).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => break,
                    }
                }
                res = ev_rx.recv() => {
                    match res {
                        Ok(DaemonEvent::StateChanged)
                        | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if tx
                                .send(Bytes::from_static(b"event: state\ndata: {}\n\n"))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                _ = heartbeat.tick() => {
                    if tx.send(Bytes::from_static(b": ping\n\n")).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(ChannelBody { rx }.boxed())
        .unwrap()
}

fn full_body(bytes: Bytes) -> RespBody {
    Full::new(bytes).boxed()
}

fn json_ok<T: Serialize>(val: &T) -> Response<RespBody> {
    match serde_json::to_vec(val) {
        Ok(buf) => Response::builder()
            .status(StatusCode::OK)
            .header(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            )
            .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
            .header("x-anymount-daemon", HeaderValue::from_static("1"))
            .body(full_body(Bytes::from(buf)))
            .unwrap(),
        Err(e) => {
            error!(error = %e, "Failed to serialize API response");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "serialization error")
        }
    }
}

fn json_ok_flag() -> Response<RespBody> {
    json_ok(&serde_json::json!({ "ok": true }))
}

fn json_result<T: Serialize>(res: Result<T, String>) -> Response<RespBody> {
    match res {
        Ok(v) => json_ok(&v),
        Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
    }
}

fn json_ok_unit(res: Result<(), String>) -> Response<RespBody> {
    match res {
        Ok(()) => json_ok_flag(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, &e),
    }
}

fn json_error(status: StatusCode, msg: &str) -> Response<RespBody> {
    let payload = serde_json::to_vec(&ApiErrorDto {
        error: msg.to_string(),
    })
    .unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec());
    Response::builder()
        .status(status)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        )
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
        .body(full_body(Bytes::from(payload)))
        .unwrap()
}

async fn read_body_bytes(req: Request<Incoming>) -> Result<Bytes, String> {
    let collected = req
        .into_body()
        .collect()
        .await
        .map_err(|e| format!("failed to read request body: {e}"))?;
    let bytes = collected.to_bytes();
    if bytes.len() > MAX_JSON_BODY_BYTES {
        return Err(format!(
            "request body exceeds limit ({} bytes)",
            MAX_JSON_BODY_BYTES
        ));
    }
    Ok(bytes)
}

async fn read_json<T: DeserializeOwned>(req: Request<Incoming>) -> Result<T, String> {
    let bytes = read_body_bytes(req).await?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid JSON body: {e}"))
}

async fn read_json_or_default<T: DeserializeOwned + Default>(
    req: Request<Incoming>,
) -> Result<T, String> {
    let bytes = read_body_bytes(req).await?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid JSON body: {e}"))
}

fn parse_query(query: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k, true), percent_decode(v, true));
    }
    map
}

fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if plus_as_space && bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
