//! Minimal blocking HTTP/1.1 loopback client for the AnyMount daemon control plane.
//! Zero async runtime, zero hyper/reqwest dependency.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde_json::Value;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const IO_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonHealth {
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeStatus {
    NotRunning,
    Ready(DaemonHealth),
    PortInUseByOther { pid: Option<u32>, detail: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveMount {
    pub graph_name: String,
    pub kind: String,
    pub endpoint: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonSnapshot {
    pub online: bool,
    pub version: Option<String>,
    pub active_mounts: Vec<ActiveMount>,
}

#[derive(Debug)]
struct HttpResponse {
    is_anymount_daemon: bool,
    body: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct DaemonHttpClient {
    addr: SocketAddr,
}

impl DaemonHttpClient {
    pub const fn new(addr: SocketAddr) -> Self {
        Self { addr }
    }

    /// Three-state daemon probe:
    /// - On Windows loopback addresses, uses read-only `GetExtendedTcpTable` (< 0.3ms) so closed
    ///   ports never trigger Windows's ~2.2s loopback SYN retry timeout.
    /// - When a listener IS present, strictly verifies `X-AnyMount-Daemon: 1` and mandatory
    ///   `HealthResponse` fields to distinguish AnyMount from unrelated services on the same port.
    pub fn probe(&self) -> ProbeStatus {
        #[cfg(windows)]
        if self.addr.ip().is_loopback() {
            let Some(owner_pid) = crate::win_sys::find_listening_pid(self.addr) else {
                return ProbeStatus::NotRunning;
            };
            return match self.health_strict() {
                Ok(h) => ProbeStatus::Ready(h),
                Err(detail) => ProbeStatus::PortInUseByOther {
                    pid: Some(owner_pid),
                    detail,
                },
            };
        }

        match self.health_strict() {
            Ok(h) => ProbeStatus::Ready(h),
            Err(_) => ProbeStatus::NotRunning,
        }
    }

    pub fn health(&self) -> Option<DaemonHealth> {
        match self.probe() {
            ProbeStatus::Ready(h) => Some(h),
            ProbeStatus::NotRunning | ProbeStatus::PortInUseByOther { .. } => None,
        }
    }

    pub fn health_strict(&self) -> Result<DaemonHealth, String> {
        let resp = self.request("GET", "/api/v1/health")?;
        parse_health_strict(&resp)
    }

    pub fn snapshot(&self) -> DaemonSnapshot {
        let ProbeStatus::Ready(h) = self.probe() else {
            return DaemonSnapshot::default();
        };
        let active_mounts = self
            .request("GET", "/api/v1/graphs")
            .ok()
            .and_then(|resp| parse_active_mounts(&resp.body).ok())
            .unwrap_or_default();
        DaemonSnapshot {
            online: true,
            version: Some(h.version),
            active_mounts,
        }
    }

    pub fn stop_all(&self) -> Result<(), String> {
        self.request("POST", "/api/v1/stop-all").map(|_| ())
    }

    pub fn shutdown(&self) -> Result<(), String> {
        self.request("POST", "/api/v1/shutdown").map(|_| ())
    }

    fn request(&self, method: &str, path: &str) -> Result<HttpResponse, String> {
        let mut stream = TcpStream::connect_timeout(&self.addr, CONNECT_TIMEOUT)
            .map_err(|e| format!("failed to connect to {}: {e}", self.addr))?;
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            self.addr
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("HTTP write failed: {e}"))?;

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|e| format!("HTTP read failed: {e}"))?;

        parse_http_response(&raw)
    }
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "non-HTTP response (missing header terminator)".to_string())?;
    let header_str = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| "malformed HTTP response headers (non-UTF-8)".to_string())?;
    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("malformed HTTP status line: '{status_line}'"))?;

    let mut is_chunked = false;
    let mut is_anymount_daemon = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if key.eq_ignore_ascii_case("x-anymount-daemon") && val == "1" {
                is_anymount_daemon = true;
            }
        }
    }

    let raw_body = &raw[header_end + 4..];
    let body = if is_chunked {
        decode_chunked(raw_body)?
    } else {
        raw_body.to_vec()
    };

    if !(200..300).contains(&status_code) {
        let msg = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| String::from_utf8_lossy(&body).trim().to_string());
        return Err(if msg.is_empty() {
            format!("HTTP {status_code}")
        } else {
            format!("HTTP {status_code}: {msg}")
        });
    }
    Ok(HttpResponse {
        is_anymount_daemon,
        body,
    })
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = data
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "truncated HTTP chunked body".to_string())?;
        let size_str = std::str::from_utf8(&data[..line_end])
            .map_err(|_| "invalid HTTP chunk size".to_string())?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_len = usize::from_str_radix(size_str, 16)
            .map_err(|_| format!("invalid HTTP chunk length '{size_str}'"))?;
        data = &data[line_end + 2..];
        if chunk_len == 0 {
            break;
        }
        if data.len() < chunk_len + 2 {
            return Err("truncated HTTP chunk payload".to_string());
        }
        out.extend_from_slice(&data[..chunk_len]);
        data = &data[chunk_len + 2..];
    }
    Ok(out)
}

fn parse_health_strict(resp: &HttpResponse) -> Result<DaemonHealth, String> {
    if !resp.is_anymount_daemon {
        return Err("missing X-AnyMount-Daemon identity header".to_string());
    }
    let val: Value =
        serde_json::from_slice(&resp.body).map_err(|e| format!("invalid health JSON: {e}"))?;
    let version = val
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'version' field in health payload".to_string())?
        .to_string();
    // Verify AnyMount-specific schema fields to reject unrelated services on the same port.
    val.get("pid")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing 'pid' field in health payload".to_string())?;
    val.get("home_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'home_dir' field in health payload".to_string())?;
    val.get("node_kinds")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing 'node_kinds' field in health payload".to_string())?;
    val.get("active_sink_count")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing 'active_sink_count' field".to_string())?;
    val.get("graph_count")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing 'graph_count' field".to_string())?;
    Ok(DaemonHealth { version })
}

fn parse_active_mounts(body: &[u8]) -> Result<Vec<ActiveMount>, String> {
    let val: Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid graphs JSON: {e}"))?;
    let Some(graphs) = val.as_array() else {
        return Ok(Vec::new());
    };
    let mut mounts = Vec::new();
    for g in graphs {
        let Some(graph_name) = g.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(sinks) = g.get("sinks").and_then(Value::as_array) else {
            continue;
        };
        for s in sinks {
            if s.get("status").and_then(Value::as_str) != Some("running") {
                continue;
            }
            let kind = s
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let endpoint = s
                .get("endpoint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !endpoint.is_empty() {
                mounts.push(ActiveMount {
                    graph_name: graph_name.to_string(),
                    kind,
                    endpoint,
                });
            }
        }
    }
    Ok(mounts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_plain_and_chunked_http_responses() {
        let plain = b"HTTP/1.1 200 OK\r\nX-AnyMount-Daemon: 1\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
        let parsed = parse_http_response(plain).unwrap();
        assert!(parsed.is_anymount_daemon);
        assert_eq!(parsed.body, b"{\"ok\":true}");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let parsed_c = parse_http_response(chunked).unwrap();
        assert!(!parsed_c.is_anymount_daemon);
        assert_eq!(parsed_c.body, b"hello world");

        let err = b"HTTP/1.1 500 Internal Server Error\r\n\r\n{\"error\":\"boom\"}";
        assert!(parse_http_response(err).unwrap_err().contains("boom"));
    }

    #[test]
    fn strict_health_rejects_foreign_services_and_accepts_anymount() {
        let foreign = HttpResponse {
            is_anymount_daemon: false,
            body: br#"{}"#.to_vec(),
        };
        assert!(parse_health_strict(&foreign).is_err());

        let missing_fields = HttpResponse {
            is_anymount_daemon: true,
            body: br#"{"version":"0.1.0"}"#.to_vec(),
        };
        assert!(parse_health_strict(&missing_fields).is_err());

        let valid = HttpResponse {
            is_anymount_daemon: true,
            body: br#"{"version":"0.1.0","pid":4242,"home_dir":"C:\\am","node_kinds":["local"],"graph_count":2,"active_sink_count":1}"#.to_vec(),
        };
        let h = parse_health_strict(&valid).unwrap();
        assert_eq!(h.version, "0.1.0");

        let graphs_json = br#"[
            {
                "name": "games",
                "sinks": [
                    {"id": "drive", "kind": "dokany", "status": "running", "endpoint": "M:\\"},
                    {"id": "dav", "kind": "webdav", "status": "stopped", "endpoint": "http://127.0.0.1:4918/"}
                ]
            }
        ]"#;
        let mounts = parse_active_mounts(graphs_json).unwrap();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].graph_name, "games");
        assert_eq!(mounts[0].endpoint, "M:\\");
        assert_eq!(mounts[0].kind, "dokany");
    }

    #[cfg(windows)]
    #[test]
    fn probe_distinguishes_foreign_http_listener_on_same_port() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            }
        });

        let client = DaemonHttpClient::new(addr);
        match client.probe() {
            ProbeStatus::PortInUseByOther { pid, detail } => {
                assert_eq!(pid, Some(std::process::id()));
                assert!(detail.contains("X-AnyMount-Daemon"));
            }
            other => panic!("expected PortInUseByOther, got {other:?}"),
        }
        let _ = handle.join();
    }
}
