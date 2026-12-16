#![cfg(all(feature = "daemon", feature = "webdav"))]

use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let base = if cfg!(windows) {
            std::env::temp_dir()
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!(
            "anymount_daemon_e2e_{tag}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Ensures the spawned test daemon is always cleanly killed even if an assertion fails.
struct DaemonKillGuard {
    exe: String,
    addr: SocketAddr,
    home: PathBuf,
}

impl Drop for DaemonKillGuard {
    fn drop(&mut self) {
        let _ = Command::new(&self.exe)
            .args(["--addr", &self.addr.to_string(), "kill-server"])
            .env("ANYMOUNT_HOME", &self.home)
            .output();
    }
}

fn pick_free_addr() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    l.local_addr().unwrap()
}

fn toml_escaped_path(p: &std::path::Path) -> String {
    p.to_string_lossy().replace('\\', "\\\\")
}

async fn http_req(
    addr: SocketAddr,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> (StatusCode, String, Vec<u8>) {
    let stream = TcpStream::connect(addr)
        .await
        .expect("connect to localhost HTTP server");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io).await.expect("HTTP/1.1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder().method(method).uri(path);
    let has_host = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("host"));
    if !has_host {
        builder = builder.header(header::HOST, addr.to_string());
    }
    for &(k, v) in headers {
        builder = builder.header(k, v);
    }
    let payload = body.map(Bytes::copy_from_slice).unwrap_or_default();
    let req = builder.body(Full::new(payload)).unwrap();
    let resp = sender.send_request(req).await.expect("send HTTP request");
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, content_type, bytes)
}

#[tokio::test]
async fn e2e_adbd_daemon_cli_hot_reload_webui_and_security_guard() {
    let exe = env!("CARGO_BIN_EXE_anymount").to_string();
    let tmp = TempDirGuard::new("full");
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(data_dir.join("hello.txt"), b"Hello from AnyMount Daemon!").unwrap();
    let large_payload: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 251) as u8).collect();
    fs::write(data_dir.join("big.bin"), &large_payload).unwrap();

    // 1. Offline CLI checks: --version, --help, info, init, ls --node (sinkless graph!)
    let ver = Command::new(&exe).arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).contains("anymount"));

    let help = Command::new(&exe).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_txt = String::from_utf8_lossy(&help.stdout);
    assert!(help_txt.contains("ANYMOUNT_HOME"));
    assert!(help_txt.contains("kill-server"));

    let info_out = Command::new(&exe)
        .arg("info")
        .env("ANYMOUNT_HOME", &home)
        .output()
        .unwrap();
    assert!(info_out.status.success());
    let info_txt = String::from_utf8_lossy(&info_out.stdout);
    assert!(info_txt.contains("mode: explicit"));
    assert!(info_txt.contains("webdav"));

    let sinkless_toml = tmp.path().join("sinkless.toml");
    fs::write(
        &sinkless_toml,
        format!(
            "version = 1\n[nodes.src]\ntype = \"local\"\npath = \"{}\"\n",
            toml_escaped_path(&data_dir)
        ),
    )
    .unwrap();
    let ls_node = Command::new(&exe)
        .args([
            "ls",
            sinkless_toml.to_str().unwrap(),
            "/",
            "--node",
            "src",
        ])
        .output()
        .unwrap();
    assert!(
        ls_node.status.success(),
        "ls --node failed: {}",
        String::from_utf8_lossy(&ls_node.stderr)
    );
    assert!(String::from_utf8_lossy(&ls_node.stdout).contains("hello.txt"));

    for tpl in ["basic", "archive", "overlay"] {
        let init_toml = tmp.path().join(format!("starter_{tpl}.toml"));
        let init_out = Command::new(&exe)
            .args(["init", init_toml.to_str().unwrap(), "-t", tpl])
            .output()
            .unwrap();
        assert!(init_out.status.success(), "init -t {tpl} failed");
        let val_out = Command::new(&exe)
            .args(["validate", init_toml.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(
            val_out.status.success(),
            "starter template '{tpl}' failed validate: {}",
            String::from_utf8_lossy(&val_out.stderr)
        );
    }

    // 2. adbd-style default daemon auto-bootstrap via `anymount run <toml> --save --name demo`!
    let daemon_addr = pick_free_addr();
    let _kill_guard = DaemonKillGuard {
        exe: exe.clone(),
        addr: daemon_addr,
        home: home.clone(),
    };

    let graph_toml_v1 = format!(
        r#"version = 1
autostart = false

[nodes.src]
type = "local"
path = "{}"
writable = false

[sinks.dav_keep]
type = "webdav"
root = "src"
listen = "127.0.0.1:0"
"#,
        toml_escaped_path(&data_dir)
    );
    let graph_file = tmp.path().join("demo.toml");
    fs::write(&graph_file, &graph_toml_v1).unwrap();

    let run_out = Command::new(&exe)
        .args([
            "--addr",
            &daemon_addr.to_string(),
            "run",
            graph_file.to_str().unwrap(),
            "--name",
            "demo",
            "--save",
        ])
        .env("ANYMOUNT_HOME", &home)
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "anymount run (daemon mode) failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert!(
        home.join("graphs").join("demo.toml").is_file(),
        "--save must persist graph into <home>/graphs/demo.toml"
    );

    // 3. Verify `anymount ps` reports daemon + active WebDAV sink
    let ps_out = Command::new(&exe)
        .args(["--addr", &daemon_addr.to_string(), "ps"])
        .env("ANYMOUNT_HOME", &home)
        .output()
        .unwrap();
    assert!(ps_out.status.success());
    let ps_txt = String::from_utf8_lossy(&ps_out.stdout);
    assert!(ps_txt.contains("demo"));
    assert!(ps_txt.contains("dav_keep[running]"));

    // 4. Verify WebUI GET / returns minified HTML (both plain fallback and zero-copy gzip)
    #[cfg(feature = "webui")]
    {
        let (st, ct, body) = http_req(daemon_addr, Method::GET, "/", &[], None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(ct.contains("text/html"));
        let html = String::from_utf8_lossy(&body);
        assert!(html.starts_with("<!doctype html><html"));
        assert!(html.contains("AnyMount Console"));

        let (st_gz, _, gz_body) = http_req(
            daemon_addr,
            Method::GET,
            "/",
            &[("Accept-Encoding", "gzip")],
            None,
        )
        .await;
        assert_eq!(st_gz, StatusCode::OK);
        assert!(gz_body.starts_with(&[0x1f, 0x8b]), "gzip response must start with gzip magic");
        assert!(gz_body.len() < body.len() / 2);
    }

    // 5. Verify localhost security guard blocks foreign Host and cross-site POST
    let (st_host, _, _) = http_req(
        daemon_addr,
        Method::GET,
        "/api/v1/health",
        &[("Host", "evil.example:17890")],
        None,
    )
    .await;
    assert_eq!(st_host, StatusCode::FORBIDDEN);

    let (st_csrf, _, _) = http_req(
        daemon_addr,
        Method::POST,
        "/api/v1/shutdown",
        &[("Sec-Fetch-Site", "cross-site")],
        None,
    )
    .await;
    assert_eq!(st_csrf, StatusCode::FORBIDDEN);

    // 6. Query /api/v1/graphs and verify live WebDAV endpoint serves hello.txt
    let (st, _, body) = http_req(daemon_addr, Method::GET, "/api/v1/graphs", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let graphs_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let dav_keep_ep_before = graphs_json[0]["sinks"][0]["endpoint"]
        .as_str()
        .expect("dav_keep endpoint")
        .to_string();
    let dav_addr: SocketAddr = dav_keep_ep_before
        .strip_prefix("http://")
        .unwrap()
        .parse()
        .unwrap();
    let (st_dav, _, dav_bytes) = http_req(dav_addr, Method::GET, "/hello.txt", &[], None).await;
    assert_eq!(st_dav, StatusCode::OK);
    assert_eq!(dav_bytes, b"Hello from AnyMount Daemon!");

    // 7. Live VFS browse, slice preview, and full chunked streaming download (>64 KiB)
    let (st_ls, _, ls_body) = http_req(
        daemon_addr,
        Method::GET,
        "/api/v1/graphs/demo/ls?node=src&path=/",
        &[],
        None,
    )
    .await;
    assert_eq!(st_ls, StatusCode::OK);
    let ls_json: serde_json::Value = serde_json::from_slice(&ls_body).unwrap();
    assert_eq!(ls_json["node"], "src");
    assert_eq!(ls_json["writable"], false);
    assert!(String::from_utf8_lossy(&ls_body).contains("hello.txt"));

    let (st_rd, _, rd_body) = http_req(
        daemon_addr,
        Method::GET,
        "/api/v1/graphs/demo/read?node=src&path=/hello.txt&offset=0&len=64",
        &[],
        None,
    )
    .await;
    assert_eq!(st_rd, StatusCode::OK);
    assert_eq!(rd_body, b"Hello from AnyMount Daemon!");

    // Full streaming download must NOT truncate at 64 KiB!
    let (st_dl, _, dl_body) = http_req(
        daemon_addr,
        Method::GET,
        "/api/v1/graphs/demo/read?node=src&path=/big.bin&download=1",
        &[],
        None,
    )
    .await;
    assert_eq!(st_dl, StatusCode::OK);
    assert_eq!(dl_body.len(), large_payload.len());
    assert_eq!(dl_body, large_payload);

    // 7b. Layout-only save updates [ui.positions] WITHOUT restarting running sinks
    let (st_lay, _, _) = http_req(
        daemon_addr,
        Method::POST,
        "/api/v1/graphs/demo/layout",
        &[("Content-Type", "application/json")],
        Some(br#"{"positions":{"src":{"x":120,"y":80},"sink:dav_keep":{"x":420,"y":80}}}"#),
    )
    .await;
    assert_eq!(st_lay, StatusCode::OK);
    let saved_demo = fs::read_to_string(home.join("graphs").join("demo.toml")).unwrap();
    assert!(saved_demo.contains("[ui.positions]"));

    // 7c. Writable overlay graph: verify exclusive_input (`upper`) rejects direct writes while
    //     `merged` allows mkdir, upload, cross-VFS copy, rename, and recursive delete!
    let ov_toml = format!(
        r#"version = 1
[nodes.base]
type = "local"
path = "{}"
writable = false

[nodes.upper]
type = "memfs"
quota = "16 MiB"

[nodes.merged]
type = "overlay"
layers = ["base"]
upper = "upper"
whiteout = "memory"
"#,
        toml_escaped_path(&data_dir)
    );
    let save_ov_body = serde_json::json!({ "toml": ov_toml, "start": false, "reload": false });
    let (st_ov, _, _) = http_req(
        daemon_addr,
        Method::PUT,
        "/api/v1/graphs/ov",
        &[("Content-Type", "application/json")],
        Some(save_ov_body.to_string().as_bytes()),
    )
    .await;
    assert_eq!(st_ov, StatusCode::OK);

    // `upper` is an exclusive input of `merged` -> read-only in Commander & rejects writes!
    let (st_up_ls, _, up_ls_body) = http_req(
        daemon_addr,
        Method::GET,
        "/api/v1/graphs/ov/ls?node=upper&path=/",
        &[],
        None,
    )
    .await;
    assert_eq!(st_up_ls, StatusCode::OK);
    let up_json: serde_json::Value = serde_json::from_slice(&up_ls_body).unwrap();
    assert_eq!(up_json["writable"], false);
    assert_eq!(up_json["exclusive_owner"], "merged");

    let (st_up_wr, _, _) = http_req(
        daemon_addr,
        Method::POST,
        "/api/v1/graphs/ov/mkdir",
        &[("Content-Type", "application/json")],
        Some(br#"{"node":"upper","path":"/illegal"}"#),
    )
    .await;
    assert_eq!(
        st_up_wr,
        StatusCode::BAD_REQUEST,
        "direct write to exclusive_input node must be rejected"
    );

    // `merged` is writable -> mkdir, upload, cross-VFS copy from demo/src, rename, delete!
    let (st_mk, _, _) = http_req(
        daemon_addr,
        Method::POST,
        "/api/v1/graphs/ov/mkdir",
        &[("Content-Type", "application/json")],
        Some(br#"{"node":"merged","path":"/sub"}"#),
    )
    .await;
    assert_eq!(st_mk, StatusCode::OK);

    let (st_ul, _, _) = http_req(
        daemon_addr,
        Method::PUT,
        "/api/v1/graphs/ov/upload?node=merged&path=/sub/note.txt",
        &[],
        Some(b"uploaded via commander"),
    )
    .await;
    assert_eq!(st_ul, StatusCode::OK);

    let (st_cp, _, cp_body) = http_req(
        daemon_addr,
        Method::POST,
        "/api/v1/vfs/copy",
        &[("Content-Type", "application/json")],
        Some(
            br#"{"src_graph":"demo","src_node":"src","src_paths":["/hello.txt"],"dst_graph":"ov","dst_node":"merged","dst_dir":"/sub","overwrite":true}"#,
        ),
    )
    .await;
    assert_eq!(st_cp, StatusCode::OK);
    let cp_json: serde_json::Value = serde_json::from_slice(&cp_body).unwrap();
    assert_eq!(cp_json["files_copied"], 1);

    let (st_rn, _, _) = http_req(
        daemon_addr,
        Method::POST,
        "/api/v1/graphs/ov/rename",
        &[("Content-Type", "application/json")],
        Some(br#"{"node":"merged","from":"/sub/note.txt","to":"/sub/note2.txt","replace":false}"#),
    )
    .await;
    assert_eq!(st_rn, StatusCode::OK);

    let (st_del, _, _) = http_req(
        daemon_addr,
        Method::POST,
        "/api/v1/graphs/ov/delete",
        &[("Content-Type", "application/json")],
        Some(br#"{"node":"merged","path":"/sub","recursive":true}"#),
    )
    .await;
    assert_eq!(st_del, StatusCode::OK);

    // 8. Diff hot-reload: add a second sink `dav_extra` while keeping `dav_keep` identical;
    //    `dav_keep` MUST keep its exact same ephemeral port (proving zero-downtime preservation!).
    let graph_toml_v2 = format!(
        r#"{graph_toml_v1}
[sinks.dav_extra]
type = "webdav"
root = "src"
listen = "127.0.0.1:0"
"#
    );
    fs::write(home.join("graphs").join("demo.toml"), &graph_toml_v2).unwrap();

    let reload_out = Command::new(&exe)
        .args(["--addr", &daemon_addr.to_string(), "reload", "demo"])
        .env("ANYMOUNT_HOME", &home)
        .output()
        .unwrap();
    assert!(
        reload_out.status.success(),
        "anymount reload failed: {}",
        String::from_utf8_lossy(&reload_out.stderr)
    );

    let (st2, _, body2) = http_req(daemon_addr, Method::GET, "/api/v1/graphs", &[], None).await;
    assert_eq!(st2, StatusCode::OK);
    let graphs_after: serde_json::Value = serde_json::from_slice(&body2).unwrap();
    let sinks_after = graphs_after[0]["sinks"].as_array().unwrap();
    assert_eq!(sinks_after.len(), 2);
    let dav_keep_ep_after = sinks_after
        .iter()
        .find(|s| s["id"] == "dav_keep")
        .unwrap()["endpoint"]
        .as_str()
        .unwrap();
    assert_eq!(
        dav_keep_ep_after, dav_keep_ep_before,
        "unchanged sink dav_keep must NOT restart during Diff hot-reload!"
    );

    // 9. Stop a single sink (`dav_extra`) while `dav_keep` stays mounted, then verify
    //    a subsequent reload does NOT resurrect the manually stopped sink!
    let stop_one = Command::new(&exe)
        .args([
            "--addr",
            &daemon_addr.to_string(),
            "stop",
            "demo",
            "--sink",
            "dav_extra",
        ])
        .env("ANYMOUNT_HOME", &home)
        .output()
        .unwrap();
    assert!(stop_one.status.success());

    let reload_after_stop = Command::new(&exe)
        .args(["--addr", &daemon_addr.to_string(), "reload", "demo"])
        .env("ANYMOUNT_HOME", &home)
        .output()
        .unwrap();
    assert!(reload_after_stop.status.success());

    let (_, _, g_post) = http_req(daemon_addr, Method::GET, "/api/v1/graphs/demo", &[], None).await;
    let demo_post: serde_json::Value = serde_json::from_slice(&g_post).unwrap();
    let dav_extra_status = demo_post["summary"]["sinks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "dav_extra")
        .unwrap()["status"]
        .as_str()
        .unwrap();
    assert_eq!(
        dav_extra_status, "stopped",
        "reload must NOT resurrect a manually stopped sink!"
    );

    let (st_dav2, _, dav_bytes2) = http_req(dav_addr, Method::GET, "/hello.txt", &[], None).await;
    assert_eq!(st_dav2, StatusCode::OK);
    assert_eq!(dav_bytes2, b"Hello from AnyMount Daemon!");

    // 9b. Self-contained Subgraph + Filter (glob + regex) + Scoped Layout + Subgraph Diff Hot-Reload
    fs::write(data_dir.join("secret_01.txt"), b"top secret").unwrap();
    fs::write(data_dir.join("notes.md"), b"# notes").unwrap();

    let sg_toml_v1 = format!(
        r#"version = 1

[subgraphs.clean_txt]
inputs = ["raw"]
output = "flt"

[subgraphs.clean_txt.params.skip_re]
target = "flt.exclude_regex"
default = ["^secret_\\d+\\.txt$"]

[subgraphs.clean_txt.nodes.flt]
type = "filter"
input = "$raw"
include_globs = ["*.txt"]

[nodes.src]
type = "local"
path = "{}"
writable = false

[nodes.filtered]
type = "subgraph"
subgraph = "clean_txt"
inputs = {{ raw = "src" }}

[sinks.dav_sg]
type = "webdav"
root = "filtered"
listen = "127.0.0.1:0"
"#,
        toml_escaped_path(&data_dir)
    );
    let save_sg_body = serde_json::json!({ "toml": sg_toml_v1, "start": true, "reload": false });
    let (st_sg, _, sg_save_bytes) = http_req(
        daemon_addr,
        Method::PUT,
        "/api/v1/graphs/sg_demo",
        &[("Content-Type", "application/json")],
        Some(save_sg_body.to_string().as_bytes()),
    )
    .await;
    assert_eq!(
        st_sg,
        StatusCode::OK,
        "saving subgraph graph failed: {}",
        String::from_utf8_lossy(&sg_save_bytes)
    );

    // Inspect GET /api/v1/graphs/sg_demo: `doc.subgraphs.clean_txt` must round-trip cleanly
    let (st_sg_get, _, sg_get_bytes) =
        http_req(daemon_addr, Method::GET, "/api/v1/graphs/sg_demo", &[], None).await;
    assert_eq!(st_sg_get, StatusCode::OK);
    let sg_detail: serde_json::Value = serde_json::from_slice(&sg_get_bytes).unwrap();
    assert_eq!(sg_detail["doc"]["subgraphs"]["clean_txt"]["output"], "flt");
    let dav_sg_ep_v1 = sg_detail["summary"]["sinks"][0]["endpoint"]
        .as_str()
        .expect("dav_sg endpoint")
        .to_string();

    // Browse the subgraph instance node directly: only `hello.txt` passes glob + regex
    let (st_sg_ls, _, sg_ls_bytes) = http_req(
        daemon_addr,
        Method::GET,
        "/api/v1/graphs/sg_demo/ls?node=filtered&path=/",
        &[],
        None,
    )
    .await;
    assert_eq!(st_sg_ls, StatusCode::OK);
    let sg_ls_json: serde_json::Value = serde_json::from_slice(&sg_ls_bytes).unwrap();
    let names_v1: Vec<&str> = sg_ls_json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(names_v1, vec!["hello.txt"]);

    // Scoped subgraph layout save must persist `[subgraphs.clean_txt.ui.positions]` without restarting `dav_sg`
    let (st_sg_lay, _, _) = http_req(
        daemon_addr,
        Method::POST,
        "/api/v1/graphs/sg_demo/layout",
        &[("Content-Type", "application/json")],
        Some(br#"{"subgraph":"clean_txt","positions":{"flt":{"x":340,"y":160}}}"#),
    )
    .await;
    assert_eq!(st_sg_lay, StatusCode::OK);
    let sg_disk = fs::read_to_string(home.join("graphs").join("sg_demo.toml")).unwrap();
    assert!(sg_disk.contains("[subgraphs.clean_txt.ui.positions]"));

    let (_, _, sg_after_lay) =
        http_req(daemon_addr, Method::GET, "/api/v1/graphs/sg_demo", &[], None).await;
    let sg_after_lay_json: serde_json::Value = serde_json::from_slice(&sg_after_lay).unwrap();
    assert_eq!(
        sg_after_lay_json["summary"]["sinks"][0]["endpoint"]
            .as_str()
            .unwrap(),
        dav_sg_ep_v1,
        "scoped subgraph layout save must NOT restart running sinks"
    );

    // Edit inside `[subgraphs.clean_txt]` (include *.md too) and hot-reload:
    // Diff reload MUST detect the expanded subgraph change and expose `notes.md` on `dav_sg`!
    let sg_toml_v2 = sg_toml_v1.replace("include_globs = [\"*.txt\"]", "include_globs = [\"*.txt\", \"*.md\"]");
    let reload_sg_body = serde_json::json!({ "toml": sg_toml_v2, "start": false, "reload": true });
    let (st_sg_rel, _, _) = http_req(
        daemon_addr,
        Method::PUT,
        "/api/v1/graphs/sg_demo",
        &[("Content-Type", "application/json")],
        Some(reload_sg_body.to_string().as_bytes()),
    )
    .await;
    assert_eq!(st_sg_rel, StatusCode::OK);

    let (_, _, sg_v2_detail_bytes) =
        http_req(daemon_addr, Method::GET, "/api/v1/graphs/sg_demo", &[], None).await;
    let sg_v2_detail: serde_json::Value = serde_json::from_slice(&sg_v2_detail_bytes).unwrap();
    let dav_sg_ep_v2 = sg_v2_detail["summary"]["sinks"][0]["endpoint"]
        .as_str()
        .unwrap();
    let dav_sg_addr_v2: SocketAddr = dav_sg_ep_v2.strip_prefix("http://").unwrap().parse().unwrap();
    let (st_md, _, md_bytes) = http_req(dav_sg_addr_v2, Method::GET, "/notes.md", &[], None).await;
    assert_eq!(st_md, StatusCode::OK);
    assert_eq!(md_bytes, b"# notes");

    // Invalid regex in filter must fail upfront validation cleanly
    let bad_regex_toml = sg_toml_v1.replace("^secret_\\\\d+\\\\.txt$", "[unclosed");
    let val_bad_body = serde_json::json!({ "toml": bad_regex_toml });
    let (st_val_bad, _, val_bad_bytes) = http_req(
        daemon_addr,
        Method::POST,
        "/api/v1/validate",
        &[("Content-Type", "application/json")],
        Some(val_bad_body.to_string().as_bytes()),
    )
    .await;
    assert_eq!(st_val_bad, StatusCode::OK);
    let val_bad_json: serde_json::Value = serde_json::from_slice(&val_bad_bytes).unwrap();
    assert_eq!(val_bad_json["ok"], false);

    // 9.5 Script preset management (`/api/v1/scripts` GET/PUT/DELETE + live `/api/v1/schema` update)
    #[cfg(feature = "script")]
    {
        let (st_sc, _, sc_bytes) =
            http_req(daemon_addr, Method::GET, "/api/v1/scripts", &[], None).await;
        assert_eq!(st_sc, StatusCode::OK);
        let sc_json: serde_json::Value = serde_json::from_slice(&sc_bytes).unwrap();
        assert!(sc_json["api_reference"].as_str().unwrap().contains("open_sibling"));
        let presets = sc_json["presets"].as_array().unwrap();
        assert!(presets.iter().any(|p| p["id"] == "cri_afs2" && p["origin"] == "builtin"));
        assert!(presets.iter().any(|p| p["id"] == "cri_acb" && p["origin"] == "builtin"));

        // Save a custom user preset via PUT /api/v1/scripts/my_custom
        let custom_src = r#"//! @id my_custom
//! @name Custom Demo Pack
//! @suffix .cpak
//! @magic "CPAK"
//! @description Test user preset
r.assert_magic("CPAK");
emit_slice("payload.bin", 4, archive_size - 4);
"#;
        let put_body = serde_json::json!({ "source": custom_src });
        let (st_put, _, put_bytes) = http_req(
            daemon_addr,
            Method::PUT,
            "/api/v1/scripts/my_custom",
            &[("Content-Type", "application/json")],
            Some(put_body.to_string().as_bytes()),
        )
        .await;
        assert_eq!(
            st_put,
            StatusCode::OK,
            "PUT /api/v1/scripts/my_custom failed: {}",
            String::from_utf8_lossy(&put_bytes)
        );
        assert!(home.join("scripts").join("my_custom.rhai").is_file());

        // Live /api/v1/schema must immediately expose `my_custom` as opt-in archive format!
        let (st_sch, _, sch_bytes) =
            http_req(daemon_addr, Method::GET, "/api/v1/schema", &[], None).await;
        assert_eq!(st_sch, StatusCode::OK);
        let sch_json: serde_json::Value = serde_json::from_slice(&sch_bytes).unwrap();
        let afs = sch_json["archive_formats"].as_array().unwrap();
        assert!(
            afs.iter()
                .any(|f| f["id"] == "my_custom" && f["default_enabled"] == false),
            "saved user script preset must appear immediately in /api/v1/schema archive_formats"
        );

        // Delete user preset -> file removed and disappears from /api/v1/schema
        let (st_del, _, _) = http_req(
            daemon_addr,
            Method::DELETE,
            "/api/v1/scripts/my_custom",
            &[],
            None,
        )
        .await;
        assert_eq!(st_del, StatusCode::OK);
        assert!(!home.join("scripts").join("my_custom.rhai").exists());
    }

    // 10. Clean `kill-server` stops the daemon completely
    let kill_out = Command::new(&exe)
        .args(["--addr", &daemon_addr.to_string(), "kill-server"])
        .env("ANYMOUNT_HOME", &home)
        .output()
        .unwrap();
    assert!(kill_out.status.success());
    assert!(
        TcpStream::connect(daemon_addr).await.is_err(),
        "daemon port must be closed after kill-server"
    );
}
