#![cfg(all(feature = "webdav", feature = "zip", feature = "script"))]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_core::CancelToken;
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};
use anymount_sink_webdav::{WebDavConfig, WebDavSink};
use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

static E2E_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let base = if cfg!(windows) {
            std::env::temp_dir()
        } else {
            PathBuf::from("/tmp")
        };
        let seq = E2E_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("anymount_e2e_{tag}_{}_{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create e2e temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn deflate_raw(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, data, use_deflate) in entries {
        let lfh_offset = out.len() as u32;
        let (method, comp): (u16, Vec<u8>) = if use_deflate {
            (8, deflate_raw(data))
        } else {
            (0, data.to_vec())
        };
        let nb = name.as_bytes();
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(&comp);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(nb);
    }
    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

async fn send_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, http::HeaderMap, Vec<u8>) {
    let stream = TcpStream::connect(addr).await.expect("connect WebDAV TCP");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .expect("http1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string());
    for &(k, v) in headers {
        builder = builder.header(k, v);
    }
    let req = builder
        .body(Full::new(Bytes::from(body)))
        .expect("build request");
    let resp = sender.send_request(req).await.expect("send HTTP request");
    let status = resp.status();
    let hdrs = resp.headers().clone();
    let collected = resp.into_body().collect().await.expect("collect body");
    (status, hdrs, collected.to_bytes().to_vec())
}

#[tokio::test]
async fn full_e2e_toml_graph_ntfs_iocp_webdav_and_cli() {
    let temp = TempDirGuard::new("webdav_cli");
    let base_dir = temp.path().join("game_base");
    let upper_dir = temp.path().join("mod_upper");
    std::fs::create_dir_all(base_dir.join("legacy")).unwrap();
    std::fs::create_dir_all(&upper_dir).unwrap();

    let key = [0xDEu8, 0xAD, 0xBE, 0xEF];
    let secret_plain = b"ANYMOUNT_E2E_DECRYPTED_SECRET_PAYLOAD_0123456789";
    let secret_cipher: Vec<u8> = secret_plain
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ key[i % key.len()])
        .collect();
    let readme_plain = b"Deflate compressed README served live over WebDAV + Win32 IOCP!";

    let pak_bytes = build_zip(&[
        ("data/secret.bin", &secret_cipher, false),
        ("docs/readme.txt", readme_plain, true),
    ]);
    std::fs::write(base_dir.join("game.pak"), &pak_bytes).unwrap();
    std::fs::write(base_dir.join("legacy").join("old.txt"), b"legacy_lower").unwrap();

    // Also drop a proprietary binary `.mypak` to exercise QuickBMS-model `unpack_script` E2E!
    let custom_msg = b"CUSTOM_SCRIPT_UNPACKED_LIVE_OVER_WEBDAV!";
    let mut custom_pak = b"MYPK".to_vec();
    custom_pak.extend_from_slice(&(custom_msg.len() as u32).to_le_bytes());
    custom_pak.extend_from_slice(custom_msg);
    std::fs::write(base_dir.join("custom.mypak"), &custom_pak).unwrap();

    let base_toml_path = base_dir.to_string_lossy().replace('\\', "/");
    let upper_toml_path = upper_dir.to_string_lossy().replace('\\', "/");

    let graph_toml = format!(
        r#"
version = 1

[nodes.game_base]
type = "local"
path = "{base_toml_path}"
writable = false
block_symlinks = false

[nodes.mod_upper]
type = "local"
path = "{upper_toml_path}"
writable = true

[nodes.unpacked_pak]
type = "unpack"
formats = ["zip"]
input = "game_base"
suffixes = [".pak"]
match_case = false
toc_budget = "16MB"

[nodes.unpacked_custom]
type = "unpack_script"
input = "unpacked_pak"
suffix = ".mypak"
script = '''
r.assert_magic("MYPK");
let n = r.u32_le();
emit_slice("story/banner.txt", 8, n);
'''

[nodes.decrypted]
type = "xor"
input = "unpacked_custom"
key_hex = "DEADBEEF"
suffix = ".bin"
match_case = false

[nodes.game_writable]
type = "overlay"
layers = ["decrypted"]
upper = "mod_upper"
whiteout = "memory"
case_policy = "shadow"

[nodes.combined_root]
type = "combine"
[nodes.combined_root.mounts]
"/game" = "game_writable"
"/raw"  = "game_base"

[sinks.local_dav]
type = "webdav"
root = "combined_root"
listen = "127.0.0.1:0"
max_propfind_depth = 1

[ui.nodes.unpacked_pak]
pos = [320, 120]
"#
    );

    let cfg_file = temp.path().join("graph.toml");
    std::fs::write(&cfg_file, &graph_toml).unwrap();

    // 1. Test real compiled `anymount` CLI (`validate`, `explain`, `ls`)!
    let exe = env!("CARGO_BIN_EXE_anymount");
    let val_out = Command::new(exe)
        .args(["validate", cfg_file.to_str().unwrap()])
        .output()
        .expect("run anymount validate");
    assert!(
        val_out.status.success(),
        "validate failed: {}",
        String::from_utf8_lossy(&val_out.stderr)
    );
    assert!(String::from_utf8_lossy(&val_out.stdout).contains("7 nodes, 1 sinks validated"));

    let exp_out = Command::new(exe)
        .args(["explain", cfg_file.to_str().unwrap()])
        .output()
        .expect("run anymount explain");
    assert!(exp_out.status.success());
    let exp_str = String::from_utf8_lossy(&exp_out.stdout);
    assert!(exp_str.contains("local_dav"));
    assert!(exp_str.contains("AsyncEventLoop"));
    assert!(exp_str.contains("unpack_script"));

    let ls_out = Command::new(exe)
        .args(["ls", cfg_file.to_str().unwrap(), "/game/game.pak/data"])
        .output()
        .expect("run anymount ls");
    assert!(
        ls_out.status.success(),
        "ls failed: {}",
        String::from_utf8_lossy(&ls_out.stderr)
    );
    assert!(String::from_utf8_lossy(&ls_out.stdout).contains("secret.bin"));

    // 2. Boot live WebDAV HTTP/1.1 Server over compiled AsyncLocal (Win32 IOCP + BlockingPool)!
    let mut factories = GraphRegistry::new();
    anymount_source_local::register(&mut factories);
    anymount_source_memfs::register(&mut factories);
    anymount_ops::register(&mut factories);
    let mut archives = anymount_archive::ArchiveRegistry::new();
    anymount_op_zip::register_format(&mut archives);
    anymount_archive::register(&mut factories, archives);
    anymount_op_script::register(&mut factories);
    anymount_sink_webdav::register(&mut factories);

    let graph = LogicalGraph::from_toml_str(&graph_toml, &factories).unwrap();
    let registry = StatefulRegistry::new();
    let (sink_spec, root_node) = graph
        .compile_sink("local_dav", &factories, &registry)
        .unwrap();
    let cancel = CancelToken::new();
    let instance_id = "e2e-instance-uuid".to_string();
    let dav_cfg = WebDavConfig::from_table("local_dav", &sink_spec.params)
        .unwrap()
        .with_instance_id(instance_id.clone());
    let server = WebDavSink::start(root_node, dav_cfg, cancel.child())
        .await
        .unwrap();
    let addr = server.local_addr();

    // 2a. OPTIONS (`dav-server` advertises RFC 4918 DAV 1, 2, 3)
    let (st, hdrs, _) = send_http(addr, "OPTIONS", "/", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::OK);
    let dav_hdr = hdrs.get("dav").unwrap().to_str().unwrap();
    assert!(dav_hdr.contains('1') && dav_hdr.contains('2'), "dav={dav_hdr}");

    // 2b. PROPFIND Depth: 1 + Depth: infinity rejected
    let (st, _, xml_bytes) =
        send_http(addr, "PROPFIND", "/game/game.pak/data", &[("Depth", "1")], Vec::new()).await;
    assert_eq!(st, StatusCode::MULTI_STATUS);
    let xml = String::from_utf8(xml_bytes).unwrap();
    assert!(xml.contains("/game/game.pak/data/secret.bin"));
    assert!(xml.contains("<D:getetag>"));

    let (st_inf, _, _) =
        send_http(addr, "PROPFIND", "/", &[("Depth", "infinity")], Vec::new()).await;
    assert_eq!(st_inf, StatusCode::FORBIDDEN);

    // 2c. GET full decrypted Store file + ETag + Last-Modified + 304 Not Modified + 206 Partial Content Range!
    let (st, hdrs, body) =
        send_http(addr, "GET", "/game/game.pak/data/secret.bin", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, secret_plain);
    assert_eq!(hdrs.get("accept-ranges").unwrap(), "bytes");
    assert!(hdrs.contains_key("last-modified"), "dav-server must emit RFC 1123 Last-Modified");
    let etag = hdrs.get("etag").unwrap().to_str().unwrap().to_string();

    let (st_304, _, body_304) = send_http(
        addr,
        "GET",
        "/game/game.pak/data/secret.bin",
        &[("If-None-Match", &etag)],
        Vec::new(),
    )
    .await;
    assert_eq!(st_304, StatusCode::NOT_MODIFIED);
    assert!(body_304.is_empty());

    let (st_206, hdrs_206, body_206) = send_http(
        addr,
        "GET",
        "/game/game.pak/data/secret.bin",
        &[("Range", "bytes=9-21")],
        Vec::new(),
    )
    .await;
    assert_eq!(st_206, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body_206, &secret_plain[9..=21]);
    assert!(
        hdrs_206
            .get("content-range")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("bytes 9-21/")
    );

    // 2d. GET Deflate-compressed file inside ZIP via GatherTransform!
    let (st, _, readme_body) =
        send_http(addr, "GET", "/game/game.pak/docs/readme.txt", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(readme_body, readme_plain);

    // 2d2. GET custom binary `.mypak` unpacked via QuickBMS-model `unpack_script` over IOCP + WebDAV!
    let (st, _, script_body) =
        send_http(addr, "GET", "/game/custom.mypak/story/banner.txt", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(script_body, custom_msg);

    // 2e. DAG Fork: GET /raw/game.pak returns untouched raw ZIP bytes!
    let (st, _, raw_body) = send_http(addr, "GET", "/raw/game.pak", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(raw_body, pak_bytes);

    // 2f. PUT override into overlay upper (persisted on real NTFS via IOCP!)
    let override_bytes = b"MOD_OVERRIDE_WRITTEN_OVER_WEBDAV".to_vec();
    let (st, _, _) = send_http(
        addr,
        "PUT",
        "/game/game.pak/data/secret.bin",
        &[],
        override_bytes.clone(),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, _, read_back) =
        send_http(addr, "GET", "/game/game.pak/data/secret.bin", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(read_back, override_bytes);
    // Confirm written directly into `mod_upper` on real disk!
    assert_eq!(
        std::fs::read(upper_dir.join("game.pak").join("data").join("secret.bin")).unwrap(),
        override_bytes
    );

    // 2g. MKCOL (201, 405 AlreadyExists, 409 ParentNotFound) + MOVE + DELETE whiteout + Busy mountpoint!
    let (st, _, _) = send_http(addr, "MKCOL", "/game/newdir", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, _, _) = send_http(addr, "MKCOL", "/game/newdir", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::METHOD_NOT_ALLOWED);
    let (st, _, _) = send_http(addr, "MKCOL", "/game/no_parent/sub", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::CONFLICT);

    let (st, _, _) = send_http(
        addr,
        "MOVE",
        "/game/newdir",
        &[("Destination", "http://localhost/game/moved_dir")],
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, _) = send_http(addr, "DELETE", "/game/legacy/old.txt", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, _, _) = send_http(addr, "GET", "/game/legacy/old.txt", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Mountpoint protection: DELETE /game -> 409 Conflict (Busy)!
    let (st, _, _) = send_http(addr, "DELETE", "/game", &[], Vec::new()).await;
    assert_eq!(st, StatusCode::CONFLICT);

    // 2h. RFC 4918 COPY + LOCK/UNLOCK via `dav-server` + `MemLs`!
    let (st_copy, _, _) = send_http(
        addr,
        "COPY",
        "/game/game.pak/data/secret.bin",
        &[("Destination", "http://localhost/game/copied_secret.bin")],
        Vec::new(),
    )
    .await;
    assert_eq!(st_copy, StatusCode::CREATED);
    let (st_get_copy, _, copy_body) =
        send_http(addr, "GET", "/game/copied_secret.bin", &[], Vec::new()).await;
    assert_eq!(st_get_copy, StatusCode::OK);
    assert_eq!(copy_body, override_bytes);

    let lock_xml = br#"<?xml version="1.0" encoding="utf-8"?><D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>"#;
    let (st_lock, lock_hdrs, _) = send_http(
        addr,
        "LOCK",
        "/game/copied_secret.bin",
        &[("Content-Type", "application/xml")],
        lock_xml.to_vec(),
    )
    .await;
    assert_eq!(st_lock, StatusCode::OK);
    let lock_token = lock_hdrs
        .get("lock-token")
        .expect("LOCK must return Lock-Token header")
        .to_str()
        .unwrap()
        .to_string();
    let (st_unlock, _, _) = send_http(
        addr,
        "UNLOCK",
        "/game/copied_secret.bin",
        &[("Lock-Token", &lock_token)],
        Vec::new(),
    )
    .await;
    assert_eq!(st_unlock, StatusCode::NO_CONTENT);

    // 2i. Self-loop detection: matching X-AnyMount-Instance -> 508 Loop Detected!
    let (st, _, _) = send_http(
        addr,
        "GET",
        "/",
        &[("X-AnyMount-Instance", &instance_id)],
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::LOOP_DETECTED);

    // Clean graceful shutdown!
    server.shutdown().await;
}
