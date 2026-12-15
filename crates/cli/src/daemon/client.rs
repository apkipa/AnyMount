use std::net::SocketAddr;
#[cfg(not(windows))]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Method, Request, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::TcpStream;

use crate::daemon::api::{
    ApiErrorDto, GraphSummaryDto, HealthResponse, LogsResponseDto, ReloadGraphRequest,
    RunGraphRequest, StopGraphRequest,
};
use crate::daemon::log_bus::LogEntry;
use crate::home::HomeDir;

#[cfg(windows)]
#[allow(unsafe_code)]
#[path = "../../../app/src/win_sys.rs"]
mod win_sys;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(800);
const SPAWN_READY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct DaemonClient {
    addr: SocketAddr,
}

impl DaemonClient {
    pub fn new(addr: SocketAddr) -> Self {
        Self { addr }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Probes `GET /api/v1/health`; returns `None` if no daemon is listening.
    /// On Windows loopback addresses, first checks the read-only kernel TCP listener table
    /// (< 0.3ms) to avoid Windows's ~2.2s closed-port loopback SYN retry delay.
    pub async fn health(&self) -> Option<HealthResponse> {
        #[cfg(windows)]
        if self.addr.ip().is_loopback() && win_sys::find_listening_pid(self.addr).is_none() {
            return None;
        }
        let fut = self.request_health_strict();
        tokio::time::timeout(CONNECT_TIMEOUT, fut)
            .await
            .ok()
            .and_then(Result::ok)
    }

    async fn request_health_strict(&self) -> Result<HealthResponse, String> {
        let mut sender = self.connect_http1().await?;

        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/health")
            .header(header::HOST, self.addr.to_string())
            .body(Full::new(Bytes::new()))
            .map_err(|e| e.to_string())?;
        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| format!("daemon health RPC failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let is_anymount = resp
            .headers()
            .get("x-anymount-daemon")
            .and_then(|v| v.to_str().ok())
            == Some("1");
        if !is_anymount {
            return Err("missing X-AnyMount-Daemon identity header".to_string());
        }
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| format!("failed to read health response: {e}"))?
            .to_bytes();
        serde_json::from_slice(&bytes)
            .map_err(|e| format!("failed to decode health JSON: {e}"))
    }

    /// `adbd`-style auto-bootstrap: ensures a local daemon is listening on `self.addr`.
    /// Spawns a detached background daemon when absent, waits for readiness, and handles
    /// version drift safely (auto-restarting only when 0 sinks are active).
    pub async fn ensure_running(
        &self,
        home: &HomeDir,
        log_level: &str,
        no_webui: bool,
    ) -> Result<HealthResponse, String> {
        #[cfg(windows)]
        if self.addr.ip().is_loopback() {
            let Some(owner_pid) = win_sys::find_listening_pid(self.addr) else {
                return self.spawn_and_wait(home, log_level, no_webui).await;
            };
            return match tokio::time::timeout(CONNECT_TIMEOUT, self.request_health_strict()).await {
                Ok(Ok(h)) => self.handle_existing_health(h, home, log_level, no_webui).await,
                Ok(Err(detail)) => Err(format!(
                    "port {} is already in use by another process (PID {owner_pid}), not AnyMount ({detail}); use --addr or ANYMOUNT_ADDR to choose another port",
                    self.addr
                )),
                Err(_) => Err(format!(
                    "port {} is already in use by another process (PID {owner_pid}) that did not answer AnyMount health check; use --addr or ANYMOUNT_ADDR to choose another port",
                    self.addr
                )),
            };
        }

        if let Some(h) = self.health().await {
            return self.handle_existing_health(h, home, log_level, no_webui).await;
        }

        self.spawn_and_wait(home, log_level, no_webui).await
    }

    async fn handle_existing_health(
        &self,
        h: HealthResponse,
        home: &HomeDir,
        log_level: &str,
        no_webui: bool,
    ) -> Result<HealthResponse, String> {
        let my_ver = env!("CARGO_PKG_VERSION");
        if h.version != my_ver {
            if h.active_sink_count == 0 {
                let _ = self.shutdown().await;
                self.wait_stopped(Duration::from_secs(3)).await;
                return self.spawn_and_wait(home, log_level, no_webui).await;
            }
            eprintln!(
                "warning: daemon version ({}) differs from CLI ({}) with {} active sink(s); run 'anymount kill-server' when safe to upgrade",
                h.version, my_ver, h.active_sink_count
            );
        }
        Ok(h)
    }

    async fn spawn_and_wait(
        &self,
        home: &HomeDir,
        log_level: &str,
        no_webui: bool,
    ) -> Result<HealthResponse, String> {
        spawn_detached_daemon(self.addr, home, log_level, no_webui)?;

        let deadline = Instant::now() + SPAWN_READY_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(h) = self.health().await {
                return Ok(h);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(format!(
            "timed out waiting for AnyMount daemon on {} (check logs at {})",
            self.addr,
            home.daemon_log_path().display()
        ))
    }

    async fn wait_stopped(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.health().await.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        let _: serde_json::Value = self
            .request_json::<(), _>(Method::POST, "/api/v1/shutdown", None)
            .await?;
        self.wait_stopped(Duration::from_secs(5)).await;
        Ok(())
    }

    pub async fn list_graphs(&self) -> Result<Vec<GraphSummaryDto>, String> {
        self.request_json::<(), _>(Method::GET, "/api/v1/graphs", None)
            .await
    }

    pub async fn run_graph(&self, req: &RunGraphRequest) -> Result<GraphSummaryDto, String> {
        self.request_json(Method::POST, "/api/v1/run", Some(req))
            .await
    }

    pub async fn stop_graph(
        &self,
        name: &str,
        sink: Option<String>,
    ) -> Result<GraphSummaryDto, String> {
        let path = format!("/api/v1/graphs/{}/stop", percent_encode(name));
        let req = StopGraphRequest { sink };
        self.request_json(Method::POST, &path, Some(&req)).await
    }

    pub async fn stop_all(&self) -> Result<usize, String> {
        let v: serde_json::Value = self
            .request_json::<(), _>(Method::POST, "/api/v1/stop-all", None)
            .await?;
        Ok(v.get("stopped").and_then(|x| x.as_u64()).unwrap_or(0) as usize)
    }

    pub async fn reload_graph(
        &self,
        name: &str,
        new_toml: Option<String>,
    ) -> Result<GraphSummaryDto, String> {
        let path = format!("/api/v1/graphs/{}/reload", percent_encode(name));
        let req = ReloadGraphRequest { toml: new_toml };
        self.request_json(Method::POST, &path, Some(&req)).await
    }

    pub async fn recent_logs(&self, limit: usize) -> Result<Vec<LogEntry>, String> {
        let path = format!("/api/v1/logs?limit={limit}");
        let resp: LogsResponseDto = self.request_json::<(), _>(Method::GET, &path, None).await?;
        Ok(resp.entries)
    }

    async fn connect_http1(&self) -> Result<http1::SendRequest<Full<Bytes>>, String> {
        let stream = TcpStream::connect(self.addr)
            .await
            .map_err(|e| format!("cannot connect to AnyMount daemon on {}: {e}", self.addr))?;
        let (sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| format!("HTTP handshake failed: {e}"))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }

    /// Streams live `event: log` SSE entries from `/api/v1/events` until Ctrl+C or disconnect.
    pub async fn follow_logs(&self, mut on_entry: impl FnMut(LogEntry)) -> Result<(), String> {
        let mut sender = self.connect_http1().await?;

        let req = Request::builder()
            .method(Method::GET)
            .uri("/api/v1/events")
            .header(header::HOST, self.addr.to_string())
            .header(header::ACCEPT, "text/event-stream")
            .body(Full::new(Bytes::new()))
            .map_err(|e| e.to_string())?;
        let mut resp = sender
            .send_request(req)
            .await
            .map_err(|e| format!("SSE request failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("SSE returned HTTP {}", resp.status()));
        }

        let mut buf = String::new();
        let mut cur_event = String::new();
        loop {
            let frame_opt = tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
                f = resp.body_mut().frame() => f,
            };
            let Some(frame_res) = frame_opt else {
                return Ok(());
            };
            let frame = frame_res.map_err(|e| format!("SSE stream error: {e}"))?;
            if let Some(chunk) = frame.data_ref() {
                buf.push_str(&String::from_utf8_lossy(chunk));
                while let Some(nl) = buf.find('\n') {
                    let line = buf[..nl].trim_end_matches('\r').to_string();
                    buf.drain(..=nl);
                    if line.is_empty() {
                        cur_event.clear();
                    } else if let Some(ev) = line.strip_prefix("event:") {
                        cur_event = ev.trim().to_string();
                    } else if let Some(data) = line.strip_prefix("data:")
                        && cur_event == "log"
                        && let Ok(entry) = serde_json::from_str::<LogEntry>(data.trim())
                    {
                        on_entry(entry);
                    }
                }
            }
        }
    }

    async fn request_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Req>,
    ) -> Result<Resp, String> {
        let mut sender = self.connect_http1().await?;

        let payload = match body {
            Some(b) => Bytes::from(serde_json::to_vec(b).map_err(|e| e.to_string())?),
            None => Bytes::new(),
        };
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, self.addr.to_string());
        if !payload.is_empty() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let req = builder
            .body(Full::new(payload))
            .map_err(|e| e.to_string())?;

        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| format!("daemon RPC failed: {e}"))?;
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| format!("failed to read daemon response: {e}"))?
            .to_bytes();

        if !status.is_success() {
            if let Ok(err) = serde_json::from_slice::<ApiErrorDto>(&bytes) {
                return Err(err.error);
            }
            return Err(format!(
                "daemon returned HTTP {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&bytes)
            ));
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| format!("failed to decode daemon JSON response: {e}"))
    }
}

fn spawn_detached_daemon(
    addr: SocketAddr,
    home: &HomeDir,
    log_level: &str,
    no_webui: bool,
) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("failed to resolve current executable: {e}"))?;
    let mut args: Vec<String> = vec![
        "--addr".to_string(),
        addr.to_string(),
        "--home".to_string(),
        home.root.to_string_lossy().into_owned(),
        "--log-level".to_string(),
        log_level.to_string(),
        "daemon".to_string(),
        "--foreground".to_string(),
        "--detached".to_string(),
    ];
    if no_webui {
        args.push("--no-webui".to_string());
    }

    #[cfg(windows)]
    {
        win_sys::spawn_detached(&exe, &args)
    }

    #[cfg(not(windows))]
    {
        let mut cmd = Command::new(&exe);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()
            .map_err(|e| format!("failed to spawn background AnyMount daemon: {e}"))?;
        Ok(())
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
