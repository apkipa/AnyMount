#![cfg(all(feature = "webdav", feature = "zip", feature = "sevenz", feature = "rar"))]

use std::io::Cursor;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_archive::ArchiveRegistry;
use anymount_core::{BlobExecutor, CancelToken, IoCtx, VfsPathRef};
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};
use anymount_sink_webdav::{WebDavConfig, WebDavSink};
use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rars::{ArchiveVersion, Builder as RarBuilder};
use sevenz_rust2::encoder_options::AesEncoderOptions;
use sevenz_rust2::{
    ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod, Password, SourceReader,
};
use tokio::net::TcpStream;

static ARCH_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let base = if cfg!(windows) {
            std::env::temp_dir()
        } else {
            PathBuf::from("/tmp")
        };
        let seq = ARCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!(
            "anymount_arch_e2e_{tag}_{}_{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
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

fn build_zip_store(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, raw) in entries {
        let lfh_offset = out.len() as u32;
        let nb = name.as_bytes();
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(raw);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(raw.len() as u32).to_le_bytes());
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

fn build_7z(entries: &[(&str, &[u8])], password: Option<&str>) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    let mut w = ArchiveWriter::new(&mut cursor).unwrap();
    if let Some(pass) = password {
        w.set_content_methods(vec![
            AesEncoderOptions::new(Password::from(pass)).into(),
            EncoderConfiguration::new(EncoderMethod::LZMA2),
        ]);
        w.set_encrypt_header(true);
    } else {
        w.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::LZMA2)]);
        w.set_encrypt_header(false);
    }
    let meta_entries: Vec<_> = entries
        .iter()
        .map(|(name, _)| ArchiveEntry::new_file(name))
        .collect();
    let sources: Vec<_> = entries
        .iter()
        .map(|(_, data)| SourceReader::new(Cursor::new(data.to_vec())))
        .collect();
    w.push_archive_entries(meta_entries, sources).unwrap();
    w.finish().unwrap();
    cursor.into_inner()
}

fn build_rar5(entries: &[(&str, &[u8])], password: Option<&[u8]>) -> Vec<u8> {
    let mut b = RarBuilder::new(ArchiveVersion::Rar50)
        .store(false)
        .solid(true);
    if let Some(pass) = password {
        b = b.password(Some(pass.to_vec())).header_encryption(true);
    }
    for &(name, data) in entries {
        b.add_bytes(name.as_bytes().to_vec(), data.to_vec(), None, None)
            .unwrap();
    }
    b.to_bytes().unwrap()
}

fn full_factories() -> GraphRegistry {
    let mut factories = GraphRegistry::new();
    anymount_source_local::register(&mut factories);
    let mut archives = ArchiveRegistry::new();
    anymount_op_zip::register_format(&mut archives);
    anymount_op_7z::register_format(&mut archives);
    anymount_op_rar::register_format(&mut archives);
    anymount_archive::register(&mut factories, archives);
    anymount_sink_webdav::register(&mut factories);
    factories
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> (StatusCode, Vec<u8>) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method("GET")
        .uri(path)
        .header("host", addr.to_string())
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let st = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    (st, body)
}

#[tokio::test]
async fn e2e_cli_and_webdav_serving_fused_7z_rar_zip_archives() {
    let temp = TempDirGuard::new("7z_rar_zip");
    let data_dir = temp.path().join("archives");
    std::fs::create_dir_all(&data_dir).unwrap();

    // 1. Build AES-256 + LZMA2 solid .7z, encrypted solid RAR5, and plain .zip on disk
    let sz_payload = b"ENCRYPTED_7Z_SOLID_PAYLOAD_VIA_WEBDAV_AND_CLI!".repeat(16);
    std::fs::write(
        data_dir.join("vault.7z"),
        build_7z(&[("notes/hello.txt", &sz_payload)], Some("shared-pass")),
    )
    .unwrap();

    let rar_payload = b"ENCRYPTED_RAR5_SOLID_PAYLOAD_VIA_WEBDAV_AND_CLI!".repeat(16);
    std::fs::write(
        data_dir.join("media.rar"),
        build_rar5(&[("media/readme.txt", &rar_payload)], Some(b"shared-pass")),
    )
    .unwrap();

    let zip_payload = b"PLAIN_ZIP_PAYLOAD_IN_SAME_FUSED_UNPACK_NODE!".to_vec();
    std::fs::write(
        data_dir.join("docs.zip"),
        build_zip_store(&[("guide/index.txt", &zip_payload)]),
    )
    .unwrap();

    let toml_path = temp.path().join("archives.toml");
    let data_toml = data_dir.to_string_lossy().replace('\\', "/");
    let toml_cfg = format!(
        r#"
        version = 1

        [nodes.src]
        type = "local"
        path = "{data_toml}"
        writable = false

        [nodes.unpacked]
        type = "unpack"
        input = "src"
        password = "shared-pass"

        [sinks.dav]
        type = "webdav"
        root = "unpacked"
        listen = "127.0.0.1:0"
        "#
    );
    std::fs::write(&toml_path, &toml_cfg).unwrap();

    // 2. Verify CLI `validate` and `ls` inside `.7z`, `.rar`, and `.zip` via ONE fused `unpack` node!
    let bin = env!("CARGO_BIN_EXE_anymount");
    let out_val = Command::new(bin)
        .args(["validate", toml_path.to_str().unwrap()])
        .output()
        .expect("run anymount validate");
    assert!(
        out_val.status.success(),
        "validate failed: {}",
        String::from_utf8_lossy(&out_val.stderr)
    );

    let out_ls_7z = Command::new(bin)
        .args(["ls", toml_path.to_str().unwrap(), "/vault.7z/notes"])
        .output()
        .expect("run anymount ls 7z");
    assert!(out_ls_7z.status.success());
    assert!(String::from_utf8_lossy(&out_ls_7z.stdout).contains("hello.txt"));

    let out_ls_rar = Command::new(bin)
        .args(["ls", toml_path.to_str().unwrap(), "/media.rar/media"])
        .output()
        .expect("run anymount ls rar");
    assert!(out_ls_rar.status.success());
    assert!(String::from_utf8_lossy(&out_ls_rar.stdout).contains("readme.txt"));

    let out_ls_zip = Command::new(bin)
        .args(["ls", toml_path.to_str().unwrap(), "/docs.zip/guide"])
        .output()
        .expect("run anymount ls zip");
    assert!(out_ls_zip.status.success());
    assert!(String::from_utf8_lossy(&out_ls_zip.stdout).contains("index.txt"));

    // 3. Serve live over WebDAV and verify byte-exact GET of all 3 formats from ONE fused node!
    let factories = full_factories();
    let graph = LogicalGraph::from_toml_str(&toml_cfg, &factories).unwrap();
    let state = StatefulRegistry::new();
    let (spec, root) = graph.compile_sink("dav", &factories, &state).unwrap();
    let cfg = WebDavConfig::from_table("dav", &spec.params)
        .unwrap()
        .with_instance_id("arch-e2e");
    let cancel = CancelToken::new();
    let server = WebDavSink::start(root, cfg, cancel.child()).await.unwrap();
    let addr = server.local_addr();

    let (st1, body1) = http_get(addr, "/vault.7z/notes/hello.txt").await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(body1, sz_payload);

    let (st2, body2) = http_get(addr, "/media.rar/media/readme.txt").await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(body2, rar_payload);

    let (st3, body3) = http_get(addr, "/docs.zip/guide/index.txt").await;
    assert_eq!(st3, StatusCode::OK);
    assert_eq!(body3, zip_payload);

    server.shutdown().await;
}

#[tokio::test]
async fn e2e_fused_unpack_magic_dispatch_arbitrary_nesting_and_extensionless_magic_mode() {
    let temp = TempDirGuard::new("fused_features");
    let suffix_dir = temp.path().join("suffix_mode");
    let magic_dir = temp.path().join("magic_mode");
    std::fs::create_dir_all(&suffix_dir).unwrap();
    std::fs::create_dir_all(&magic_dir).unwrap();

    // 1. Magic-first dispatch:
    //    - `.pak` files containing real 7z, RAR5, and ZIP payloads
    //    - `misnamed_7z.zip`: a 7z archive deliberately misnamed `.zip`!
    std::fs::write(
        suffix_dir.join("disguised_7z.pak"),
        build_7z(&[("a.txt", b"7Z_INSIDE_PAK")], None),
    )
    .unwrap();
    std::fs::write(
        suffix_dir.join("disguised_rar.pak"),
        build_rar5(&[("b.txt", b"RAR_INSIDE_PAK")], None),
    )
    .unwrap();
    std::fs::write(
        suffix_dir.join("disguised_zip.pak"),
        build_zip_store(&[("c.txt", b"ZIP_INSIDE_PAK")]),
    )
    .unwrap();
    std::fs::write(
        suffix_dir.join("misnamed_7z.zip"),
        build_7z(&[("truth.txt", b"REALLY_7Z_DESPITE_ZIP_EXT")], None),
    )
    .unwrap();

    // 2. Arbitrary-order recursive nesting inside ONE fused UnpackNode:
    //    Direction A: outer.7z -> inner.zip -> deep.rar -> nested/hello.txt
    //    Direction B: reverse.zip -> mid.7z -> world.txt
    let deep_rar = build_rar5(&[("nested/hello.txt", b"7Z_ZIP_RAR_TRIPLE_NESTED!")], None);
    let inner_zip = build_zip_store(&[("deep.rar", &deep_rar)]);
    let outer_7z = build_7z(&[("inner.zip", &inner_zip)], None);
    std::fs::write(suffix_dir.join("outer.7z"), &outer_7z).unwrap();

    let mid_7z = build_7z(&[("world.txt", b"ZIP_7Z_REVERSE_NESTED!")], None);
    let reverse_zip = build_zip_store(&[("mid.7z", &mid_7z)]);
    std::fs::write(suffix_dir.join("reverse.zip"), &reverse_zip).unwrap();

    // 3. Extensionless archives for `detect = "magic"` mode:
    std::fs::write(
        magic_dir.join("mystery_7z"),
        build_7z(&[("x.txt", b"EXTENSIONLESS_7Z")], None),
    )
    .unwrap();
    std::fs::write(
        magic_dir.join("mystery_rar"),
        build_rar5(&[("y.txt", b"EXTENSIONLESS_RAR")], None),
    )
    .unwrap();
    std::fs::write(
        magic_dir.join("mystery_zip"),
        build_zip_store(&[("z.txt", b"EXTENSIONLESS_ZIP")]),
    )
    .unwrap();
    std::fs::write(magic_dir.join("plain_notes"), b"JUST_PLAIN_TEXT").unwrap();

    let suffix_toml = suffix_dir.to_string_lossy().replace('\\', "/");
    let magic_toml = magic_dir.to_string_lossy().replace('\\', "/");
    let toml_cfg = format!(
        r#"
        version = 1

        [nodes.src_suffix]
        type = "local"
        path = "{suffix_toml}"
        writable = false

        [nodes.u_suffix]
        type = "unpack"
        input = "src_suffix"
        suffixes = [".zip", ".7z", ".rar", ".pak"]
        recursive = true

        [nodes.src_magic]
        type = "local"
        path = "{magic_toml}"
        writable = false

        [nodes.u_magic]
        type = "unpack"
        input = "src_magic"
        detect = "magic"
        recursive = true

        [sinks.dav_suffix]
        type = "webdav"
        root = "u_suffix"
        listen = "127.0.0.1:0"

        [sinks.dav_magic]
        type = "webdav"
        root = "u_magic"
        listen = "127.0.0.1:0"
        "#
    );

    let factories = full_factories();
    let graph = LogicalGraph::from_toml_str(&toml_cfg, &factories).unwrap();
    let state = StatefulRegistry::new();
    let ctx = IoCtx::default();

    // Verify suffix-mode node directly via FsNode + BlobExecutor
    let (_, u_suffix) = graph.compile_sink("dav_suffix", &factories, &state).unwrap();

    let cases: &[(&str, &[u8])] = &[
        ("disguised_7z.pak/a.txt", b"7Z_INSIDE_PAK"),
        ("disguised_rar.pak/b.txt", b"RAR_INSIDE_PAK"),
        ("disguised_zip.pak/c.txt", b"ZIP_INSIDE_PAK"),
        ("misnamed_7z.zip/truth.txt", b"REALLY_7Z_DESPITE_ZIP_EXT"),
        ("outer.7z/inner.zip/deep.rar/nested/hello.txt", b"7Z_ZIP_RAR_TRIPLE_NESTED!"),
        ("reverse.zip/mid.7z/world.txt", b"ZIP_7Z_REVERSE_NESTED!"),
    ];
    for &(path, expected) in cases {
        let (_, plan) = u_suffix
            .open_read(&ctx, VfsPathRef::from_canonical(path).unwrap())
            .await
            .unwrap_or_else(|e| panic!("open_read('{path}') failed: {e}"));
        let bytes = BlobExecutor::read_owned(&plan, &ctx, 0, expected.len() + 16)
            .await
            .unwrap();
        assert_eq!(bytes.as_slice(), expected, "mismatch for {path}");
    }

    // Verify nested archives are projected as Tree at intermediate levels
    let outer_entries = u_suffix
        .list(&ctx, VfsPathRef::from_canonical("outer.7z").unwrap(), None)
        .await
        .unwrap();
    assert_eq!(outer_entries.len(), 1);
    assert_eq!(outer_entries[0].canonical_name.as_ref(), "inner.zip");
    assert!(outer_entries[0].is_dir(), "nested inner.zip must be projected as Tree");

    let inner_meta = u_suffix
        .lookup(
            &ctx,
            VfsPathRef::from_canonical("outer.7z/inner.zip/deep.rar").unwrap(),
        )
        .await
        .unwrap();
    assert!(inner_meta.is_dir(), "nested deep.rar must be projected as Tree");

    // Verify `detect = "magic"` mode on extensionless archives
    let (_, u_magic) = graph.compile_sink("dav_magic", &factories, &state).unwrap();
    let root_items = u_magic.list(&ctx, VfsPathRef::ROOT, None).await.unwrap();
    let mut by_name: std::collections::HashMap<String, bool> = root_items
        .into_iter()
        .map(|m| (m.canonical_name.to_string(), m.is_dir()))
        .collect();
    assert_eq!(by_name.remove("mystery_7z"), Some(true));
    assert_eq!(by_name.remove("mystery_rar"), Some(true));
    assert_eq!(by_name.remove("mystery_zip"), Some(true));
    assert_eq!(by_name.remove("plain_notes"), Some(false));

    for &(path, expected) in &[
        ("mystery_7z/x.txt", b"EXTENSIONLESS_7Z".as_slice()),
        ("mystery_rar/y.txt", b"EXTENSIONLESS_RAR".as_slice()),
        ("mystery_zip/z.txt", b"EXTENSIONLESS_ZIP".as_slice()),
        ("plain_notes", b"JUST_PLAIN_TEXT".as_slice()),
    ] {
        let (_, plan) = u_magic
            .open_read(&ctx, VfsPathRef::from_canonical(path).unwrap())
            .await
            .unwrap_or_else(|e| panic!("magic open_read('{path}') failed: {e}"));
        let bytes = BlobExecutor::read_owned(&plan, &ctx, 0, expected.len() + 16)
            .await
            .unwrap();
        assert_eq!(bytes.as_slice(), expected, "magic mismatch for {path}");
    }
}
