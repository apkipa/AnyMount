#![cfg(all(
    target_os = "linux",
    feature = "fuse",
    feature = "webdav",
    feature = "zip",
    feature = "sevenz",
    feature = "rar",
    feature = "cache",
    feature = "script"
))]

use std::fs::{self, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_core::CancelToken;
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};
use anymount_sink_fuse::{FuseConfig, FuseSink};
use anymount_sink_webdav::{WebDavConfig, WebDavSink};
use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rars::{ArchiveVersion, Builder as RarBuilder};
use sevenz_turbo::{ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod, SourceReader};
use tokio::net::TcpStream;

static FUSE_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let seq = FUSE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from("/tmp").join(format!(
            "anymount_fuse_e2e_{tag}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create /tmp test dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn build_7z_solid(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    let mut writer = ArchiveWriter::new(&mut cursor).unwrap();
    writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::LZMA2)]);
    writer.set_encrypt_header(false);
    let sz_entries: Vec<ArchiveEntry> = entries
        .iter()
        .map(|(name, _)| ArchiveEntry::new_file(name))
        .collect();
    let sources: Vec<_> = entries
        .iter()
        .map(|(_, data)| SourceReader::new(Cursor::new(data.to_vec())))
        .collect();
    writer.push_archive_entries(sz_entries, sources).unwrap();
    writer.finish().unwrap();
    cursor.into_inner()
}

fn build_rar5_solid(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut b = RarBuilder::new(ArchiveVersion::Rar50)
        .store(false)
        .solid(true);
    for &(name, data) in entries {
        b.add_bytes(name.as_bytes().to_vec(), data.to_vec(), None, None)
            .unwrap();
    }
    b.to_bytes().unwrap()
}

fn build_mypak(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"MPAK");
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    let header_size: usize = 8 + entries.iter().map(|(n, _)| 2 + n.len() + 8).sum::<usize>();
    let mut offset = header_size as u32;
    for &(name, data) in entries {
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        offset += data.len() as u32;
    }
    for &(_, data) in entries {
        out.extend_from_slice(data);
    }
    out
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

async fn send_http(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string())
        .body(Full::new(Bytes::from(body)))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let data = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, data)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_linux_fuse3_and_webdav_e2e_zip_7z_rar_script_xor_overlay() {
    let temp = TempDirGuard::new("full");
    let base_dir = temp.path().join("base");
    let upper_dir = temp.path().join("upper");
    let mount_dir = temp.path().join("mnt");
    fs::create_dir_all(base_dir.join("legacy")).unwrap();
    fs::create_dir_all(&upper_dir).unwrap();
    fs::create_dir_all(&mount_dir).unwrap();

    let key = [0xDEu8, 0xAD, 0xBE, 0xEF];
    let secret_plain = b"LINUX_FUSE3_ZERO_COPY_XOR_SECRET_0123456789";
    let secret_cipher: Vec<u8> = secret_plain
        .iter()
        .enumerate()
        .map(|(i, &b)| b ^ key[i % key.len()])
        .collect();

    let zip_bytes = build_zip_store(&[("data/secret.bin", &secret_cipher)]);
    let sz_payload = b"HELLO_FROM_SOLID_LZMA2_7Z_OVER_LINUX_FUSE3!".repeat(25);
    let sz_bytes = build_7z_solid(&[
        ("docs/info.txt", &sz_payload),
        ("docs/second.txt", b"second-7z-file"),
    ]);
    let rar_payload = b"HELLO_FROM_SOLID_RAR5_OVER_LINUX_FUSE3!".repeat(25);
    let rar_bytes = build_rar5_solid(&[
        ("assets/banner.txt", &rar_payload),
        ("assets/tail.txt", b"tail-rar-file"),
    ]);
    let mypak_payload = b"RHAI_CUSTOM_CONTAINER_OVER_LINUX_FUSE3";
    let mypak_bytes = build_mypak(&[("scripts/hello.txt", mypak_payload)]);

    fs::write(base_dir.join("game.zip"), &zip_bytes).unwrap();
    fs::write(base_dir.join("bundle.7z"), &sz_bytes).unwrap();
    fs::write(base_dir.join("pack.rar"), &rar_bytes).unwrap();
    fs::write(base_dir.join("custom.mypak"), &mypak_bytes).unwrap();
    fs::write(base_dir.join("legacy/old.txt"), b"legacy-lower-file").unwrap();

    // Arbitrary-order nested archive: outer.7z -> inner.rar -> deep.txt
    let inner_rar = build_rar5_solid(&[("deep.txt", b"NESTED_7Z_TO_RAR5_OVER_FUSE3")]);
    let nested_7z = build_7z_solid(&[("nested/inner.rar", &inner_rar)]);
    fs::write(base_dir.join("outer.7z"), &nested_7z).unwrap();

    let toml_cfg = format!(
        r#"
        version = 1

        [nodes.base]
        type = "local"
        path = "{base}"
        writable = false
        block_symlinks = true

        [nodes.upper]
        type = "local"
        path = "{upper}"
        writable = true

        [nodes.unpacked]
        type = "unpack"
        input = "base"

        [nodes.u_script]
        type = "unpack_script"
        input = "unpacked"
        suffix = ".mypak"
        script = '''
            r.assert_magic("MPAK");
            let count = r.u32_le();
            for i in 0..count {{
                let nlen = r.u16_le();
                let name = decode_bytes(r.bytes(nlen), "utf-8");
                let off = r.u32_le();
                let sz = r.u32_le();
                emit_slice(name, off, sz);
            }}
        '''

        [nodes.decrypted]
        type = "xor"
        input = "u_script"
        key_hex = "DEADBEEF"
        suffix = ".bin"

        [nodes.cached]
        type = "block_cache"
        input = "decrypted"
        budget = "16MiB"
        block_size = "64KiB"

        [nodes.ov]
        type = "overlay"
        layers = ["cached"]
        upper = "upper"
        whiteout = "memory"

        [nodes.root]
        type = "combine"
        [nodes.root.mounts]
        "/game" = "ov"
        "/raw" = "base"

        [sinks.linux_fuse]
        type = "fuse"
        root = "root"
        mountpoint = "{mnt}"
        fs_name = "anymount_e2e"
        unprivileged = true
        attr_ttl_ms = 0

        [sinks.dav]
        type = "webdav"
        root = "root"
        listen = "127.0.0.1:0"
        "#,
        base = base_dir.display(),
        upper = upper_dir.display(),
        mnt = mount_dir.display(),
    );

    let mut factories = GraphRegistry::new();
    anymount_source_memfs::register(&mut factories);
    anymount_source_local::register(&mut factories);
    anymount_ops::register(&mut factories);
    anymount_op_cache::register(&mut factories);
    let mut archives = anymount_archive::ArchiveRegistry::new();
    anymount_op_zip::register_format(&mut archives);
    anymount_op_7z::register_format(&mut archives);
    anymount_op_rar::register_format(&mut archives);
    anymount_archive::register(&mut factories, archives);
    anymount_op_script::register(&mut factories);
    anymount_sink_fuse::register(&mut factories);
    anymount_sink_webdav::register(&mut factories);

    let graph = LogicalGraph::from_toml_str(&toml_cfg, &factories).expect("parse & validate TOML");
    let state = StatefulRegistry::new();
    let cancel = CancelToken::new();

    let (fuse_spec, fuse_root) = graph.compile_sink("linux_fuse", &factories, &state).unwrap();
    let fuse_cfg = FuseConfig::from_table("linux_fuse", &fuse_spec.params).unwrap();
    let fuse = FuseSink::start(fuse_root, fuse_cfg, cancel.child())
        .await
        .expect("mount live Linux FUSE3");

    let (dav_spec, dav_root) = graph.compile_sink("dav", &factories, &state).unwrap();
    let dav_cfg = WebDavConfig::from_table("dav", &dav_spec.params)
        .unwrap()
        .with_instance_id("fuse-e2e");
    let dav = WebDavSink::start(dav_root, dav_cfg, cancel.child())
        .await
        .expect("start live WebDAV");
    let dav_addr = dav.local_addr();

    let mnt = fuse.mount_point().to_path_buf();

    // Run blocking std::fs syscalls on a blocking thread so the Tokio FUSE3 session stays responsive!
    let mnt_for_read = mnt.clone();
    let expected_sz = sz_payload.clone();
    let expected_rar = rar_payload.clone();
    let upper_for_check = upper_dir.clone();
    tokio::task::spawn_blocking(move || {
        // 1. Read ZIP+XOR, 7z (LZMA2 solid), RAR5 (solid), and Rhai .mypak through REAL Linux FUSE3!
        assert_eq!(
            fs::read(mnt_for_read.join("game/game.zip/data/secret.bin")).unwrap(),
            secret_plain
        );
        assert_eq!(
            fs::read(mnt_for_read.join("game/bundle.7z/docs/info.txt")).unwrap(),
            expected_sz
        );
        assert_eq!(
            fs::read(mnt_for_read.join("game/bundle.7z/docs/second.txt")).unwrap(),
            b"second-7z-file"
        );
        assert_eq!(
            fs::read(mnt_for_read.join("game/pack.rar/assets/banner.txt")).unwrap(),
            expected_rar
        );
        assert_eq!(
            fs::read(mnt_for_read.join("game/pack.rar/assets/tail.txt")).unwrap(),
            b"tail-rar-file"
        );
        assert_eq!(
            fs::read(mnt_for_read.join("game/custom.mypak/scripts/hello.txt")).unwrap(),
            mypak_payload
        );
        assert_eq!(
            fs::read(mnt_for_read.join("game/outer.7z/nested/inner.rar/deep.txt")).unwrap(),
            b"NESTED_7Z_TO_RAR5_OVER_FUSE3"
        );

        // 2. Random mid-file seek+read on compressed RAR5 through Linux kernel VFS!
        let mut f = fs::File::open(mnt_for_read.join("game/pack.rar/assets/tail.txt")).unwrap();
        f.seek(SeekFrom::Start(5)).unwrap();
        let mut mid = [0u8; 3];
        f.read_exact(&mut mid).unwrap();
        assert_eq!(&mid, b"rar");
        drop(f);

        // 3. Real POSIX directory listing (`readdir`/`readdirplus`) inside 7z and RAR!
        let mut rar_entries: Vec<String> = fs::read_dir(mnt_for_read.join("game/pack.rar/assets"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        rar_entries.sort();
        assert_eq!(rar_entries, vec!["banner.txt", "tail.txt"]);

        // 4. Writable CoW Overlay through FUSE3: create file, append, truncate, mkdir, rename, whiteout!
        fs::create_dir(mnt_for_read.join("game/saves")).unwrap();
        let save_path = mnt_for_read.join("game/saves/slot1.sav");
        fs::write(&save_path, b"SAVE_V1").unwrap();
        {
            let mut app = OpenOptions::new().append(true).open(&save_path).unwrap();
            app.write_all(b"_APPENDED").unwrap();
        }
        assert_eq!(fs::read(&save_path).unwrap(), b"SAVE_V1_APPENDED");
        fs::rename(&save_path, mnt_for_read.join("game/saves/slot2.sav")).unwrap();
        assert!(!save_path.exists());
        assert_eq!(
            fs::read(mnt_for_read.join("game/saves/slot2.sav")).unwrap(),
            b"SAVE_V1_APPENDED"
        );
        assert_eq!(
            fs::read(upper_for_check.join("saves/slot2.sav")).unwrap(),
            b"SAVE_V1_APPENDED"
        );

        // Whiteout delete of lower-only file via FUSE3!
        fs::remove_file(mnt_for_read.join("game/legacy/old.txt")).unwrap();
        assert!(!mnt_for_read.join("game/legacy/old.txt").exists());
        // Lower file on disk must remain untouched!
        assert!(mnt_for_read.join("raw/legacy/old.txt").exists());
    })
    .await
    .expect("FUSE3 filesystem operations panicked");

    // 5. Dual-sink coherence: FUSE3 writes & whiteouts immediately visible over WebDAV!
    let (st_sav, body_sav) = send_http(dav_addr, "GET", "/game/saves/slot2.sav", Vec::new()).await;
    assert_eq!(st_sav, StatusCode::OK);
    assert_eq!(body_sav, b"SAVE_V1_APPENDED");

    let (st_old, _) = send_http(dav_addr, "GET", "/game/legacy/old.txt", Vec::new()).await;
    assert_eq!(st_old, StatusCode::NOT_FOUND);

    // 6. Reverse dual-sink coherence: PUT via WebDAV immediately readable via Linux FUSE3!
    let (st_put, _) = send_http(
        dav_addr,
        "PUT",
        "/game/saves/from_dav.txt",
        b"WRITTEN_BY_WEBDAV".to_vec(),
    )
    .await;
    assert_eq!(st_put, StatusCode::CREATED);

    let mnt_for_dav_check = mnt.clone();
    let dav_read = tokio::task::spawn_blocking(move || {
        fs::read(mnt_for_dav_check.join("game/saves/from_dav.txt")).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(dav_read, b"WRITTEN_BY_WEBDAV");

    // Clean unmount & shutdown!
    cancel.cancel();
    fuse.unmount().await.expect("clean FUSE3 unmount");
    dav.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_linux_fuse3_external_unmount_signals_closed_and_handles_dir_fstat() {
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;

    use anymount_core::{CreateDisposition, FsNode, IoCtx, VfsPath};
    use anymount_sink_fuse::FuseConfig;
    use anymount_source_memfs::MemFs;

    let tmp = TempDirGuard::new("ext_unmount");
    let mnt = tmp.path().join("mnt");
    fs::create_dir_all(&mnt).unwrap();

    let mem: Arc<dyn FsNode> = Arc::new(MemFs::new(0xF05E));
    let io = IoCtx::default();
    mem.create_dir(&io, VfsPath::parse_posix("/sub").unwrap().as_ref())
        .await
        .unwrap();
    {
        let (_meta, h) = mem
            .open_mutable(
                &io,
                VfsPath::parse_posix("/sub/hello.txt").unwrap().as_ref(),
                CreateDisposition::CreateOrTruncate,
                false,
            )
            .await
            .unwrap();
        h.write_slice(&io, anymount_core::WriteOffset::At(0), b"hello-fuse-slab")
            .await
            .unwrap();
    }

    let cancel = CancelToken::new();
    let cfg = FuseConfig {
        mountpoint: mnt.clone(),
        fs_name: "anymount_ext_test".to_string(),
        ..FuseConfig::default()
    };
    let fuse = match FuseSink::start(Arc::clone(&mem), cfg, cancel.child()).await {
        Ok(f) => f,
        Err(e) => {
            eprintln!("SKIPPING live FUSE3 external-unmount test ({e})");
            return;
        }
    };
    assert!(!fuse.is_closed());

    // Exercise simultaneous directory open (`opendir`/`releasedir`) + `fstat(dir_fd)` alongside
    // file open (`fh = 0` in the unified `sharded_slab::Slab<OpenHandle>`).
    let mnt_io = mnt.clone();
    tokio::task::spawn_blocking(move || {
        let dir_fd = fs::File::open(mnt_io.join("sub")).expect("open dir fd");
        let file_fd = fs::File::open(mnt_io.join("sub/hello.txt")).expect("open file fd");
        let dir_meta = dir_fd.metadata().expect("fstat dir fd");
        let file_meta = file_fd.metadata().expect("fstat file fd");
        assert!(dir_meta.is_dir(), "dir fd fstat must report directory");
        assert!(file_meta.is_file(), "file fd fstat must report regular file");
        assert_eq!(file_meta.len(), b"hello-fuse-slab".len() as u64);

        let mut buf = Vec::new();
        (&file_fd).read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"hello-fuse-slab");

        let names: Vec<String> = fs::read_dir(mnt_io.join("sub"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["hello.txt"]);
    })
    .await
    .unwrap();

    // Externally unmount via `fusermount3 -u` and verify `RunningFuse::closed()` fires promptly
    // and subsequent `fuse.unmount().await` succeeds cleanly without re-running `fusermount3 -u`.
    let closed_fut = fuse.closed();
    let mnt_unmount = mnt.clone();
    let status = tokio::task::spawn_blocking(move || {
        Command::new("fusermount3")
            .arg("-u")
            .arg(&mnt_unmount)
            .status()
            .expect("invoke fusermount3 -u")
    })
    .await
    .unwrap();
    assert!(status.success(), "external fusermount3 -u failed: {status}");

    tokio::time::timeout(Duration::from_secs(5), closed_fut)
        .await
        .expect("RunningFuse::closed() did not resolve after external fusermount3 -u");
    assert!(fuse.is_closed());

    fuse.unmount()
        .await
        .expect("unmount() after external fusermount3 -u must drain cleanly without error");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_linux_fuse3_paginated_readdir_caches_snapshot_and_readonly_unlink_while_open_fstat() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anymount_core::{
        BasicAttrPatch, BlobPlan, Capabilities, CreateDisposition, DeleteKind, FsNode, IoCtx,
        MaybeAsync, MutableBlobHandle, NodeMeta, VfsPath, VfsPathRef, VfsResult, VolumeSpace,
        WriteOffset,
    };
    use anymount_sink_fuse::FuseConfig;
    use anymount_source_memfs::MemFs;

    struct ListCountingNode {
        inner: Arc<MemFs>,
        big_dir_list_calls: Arc<AtomicUsize>,
    }

    impl FsNode for ListCountingNode {
        fn capabilities(&self) -> Capabilities {
            self.inner.capabilities()
        }

        fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            self.inner.lookup(ctx, path)
        }

        fn list(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            limit: Option<usize>,
        ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
            if path.as_str() == "big" {
                self.big_dir_list_calls.fetch_add(1, Ordering::Relaxed);
            }
            self.inner.list(ctx, path, limit)
        }

        fn open_read(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            self.inner.open_read(ctx, path)
        }

        fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
            self.inner.volume_space_hint(ctx)
        }

        fn open_mutable(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            disposition: CreateDisposition,
            read_access: bool,
        ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>> {
            self.inner.open_mutable(ctx, path, disposition, read_access)
        }

        fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            self.inner.create_dir(ctx, path)
        }

        fn check_deletable(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            kind: DeleteKind,
        ) -> MaybeAsync<VfsResult<()>> {
            self.inner.check_deletable(ctx, path, kind)
        }

        fn delete(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            kind: DeleteKind,
        ) -> MaybeAsync<VfsResult<()>> {
            self.inner.delete(ctx, path, kind)
        }

        fn rename(
            &self,
            ctx: &IoCtx,
            from: VfsPathRef<'_>,
            to: VfsPathRef<'_>,
            replace: bool,
        ) -> MaybeAsync<VfsResult<()>> {
            self.inner.rename(ctx, from, to, replace)
        }

        fn set_basic_attrs(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            patch: BasicAttrPatch,
        ) -> MaybeAsync<VfsResult<()>> {
            self.inner.set_basic_attrs(ctx, path, patch)
        }
    }

    let tmp = TempDirGuard::new("raw_features");
    let mnt = tmp.path().join("mnt");
    fs::create_dir_all(&mnt).unwrap();

    let mem = Arc::new(MemFs::new(0xF05F));
    let io = IoCtx::default();
    mem.create_dir(&io, VfsPath::parse_posix("/big").unwrap().as_ref())
        .await
        .unwrap();
    // 600 entries easily span multiple kernel `getdents64` / `readdirplus` pages.
    for i in 0..600usize {
        let p = VfsPath::parse_posix(&format!("/big/entry_{i:04}_with_long_name_for_paging.txt"))
            .unwrap();
        let (_m, h) = mem
            .open_mutable(&io, p.as_ref(), CreateDisposition::CreateOrTruncate, false)
            .await
            .unwrap();
        h.write_slice(&io, WriteOffset::At(0), b"x").await.unwrap();
    }
    mem.create_dir(&io, VfsPath::parse_posix("/dir_a").unwrap().as_ref())
        .await
        .unwrap();
    {
        let (_m, h) = mem
            .open_mutable(
                &io,
                VfsPath::parse_posix("/dir_a/child.txt").unwrap().as_ref(),
                CreateDisposition::CreateOrTruncate,
                false,
            )
            .await
            .unwrap();
        h.write_slice(&io, WriteOffset::At(0), b"moved-payload")
            .await
            .unwrap();
    }
    {
        let (_m, h) = mem
            .open_mutable(
                &io,
                VfsPath::parse_posix("/ro_unlink.txt").unwrap().as_ref(),
                CreateDisposition::CreateOrTruncate,
                false,
            )
            .await
            .unwrap();
        h.write_slice(&io, WriteOffset::At(0), b"read-only-unlinked-payload")
            .await
            .unwrap();
    }

    let big_list_calls = Arc::new(AtomicUsize::new(0));
    let root: Arc<dyn FsNode> = Arc::new(ListCountingNode {
        inner: Arc::clone(&mem),
        big_dir_list_calls: Arc::clone(&big_list_calls),
    });

    let cancel = CancelToken::new();
    let cfg = FuseConfig {
        mountpoint: mnt.clone(),
        fs_name: "anymount_raw_test".to_string(),
        attr_ttl_ms: 500,
        ..FuseConfig::default()
    };
    let fuse = match FuseSink::start(root, cfg, cancel.child()).await {
        Ok(f) => f,
        Err(e) => {
            eprintln!("SKIPPING live FUSE3 raw-features test ({e})");
            return;
        }
    };

    let mnt_io = mnt.clone();
    tokio::task::spawn_blocking(move || {
        use std::os::unix::fs::{DirEntryExt, MetadataExt};

        // 1. Multi-page directory enumeration must read all 600 entries using a single cached `list()`,
        //    and `d_ino` from directory entries must match `stat.st_ino` (NodeKey unified ID).
        let mut names = Vec::with_capacity(600);
        for (idx, ent) in fs::read_dir(mnt_io.join("big")).unwrap().enumerate() {
            let ent = ent.unwrap();
            if idx < 5 {
                let st = fs::metadata(ent.path()).unwrap();
                assert_eq!(
                    ent.ino(),
                    st.ino(),
                    "readdir d_ino must match stat st_ino for {:?}",
                    ent.file_name()
                );
            }
            names.push(ent.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        assert_eq!(names.len(), 600);
        assert_eq!(names[0], "entry_0000_with_long_name_for_paging.txt");
        assert_eq!(names[599], "entry_0599_with_long_name_for_paging.txt");

        // 2. Read-only `unlink-while-open`: `fstat(fd)` + `read(fd)` must succeed after unlink.
        let ro_path = mnt_io.join("ro_unlink.txt");
        let ro_fd = fs::File::open(&ro_path).expect("open read-only file");
        fs::remove_file(&ro_path).expect("unlink while open");
        assert!(!ro_path.exists());
        let st = ro_fd.metadata().expect("fstat on unlinked read-only fd");
        assert!(st.is_file());
        assert_eq!(st.len(), b"read-only-unlinked-payload".len() as u64);
        let mut buf = Vec::new();
        (&ro_fd).read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"read-only-unlinked-payload");
        drop(ro_fd);

        // 2b. Dual concurrent writable handles + close 2nd + unlink + write on 1st + `fstat(fd)`:
        //     proves `active_mutables: Vec<Weak<...>>` does not lose writer #1 when writer #2 closes.
        let rw_path = mnt_io.join("rw_unlink.txt");
        let mut rw_fd1 = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&rw_path)
            .expect("create writable file #1");
        let rw_fd2 = OpenOptions::new()
            .write(true)
            .open(&rw_path)
            .expect("open writable file #2");
        rw_fd1.write_all(b"abc").unwrap();
        drop(rw_fd2);
        fs::remove_file(&rw_path).expect("unlink writable file while writer #1 stays open");
        rw_fd1.write_all(b"defghij").unwrap();
        let rw_st = rw_fd1.metadata().expect("fstat on unlinked written fd #1");
        assert_eq!(rw_st.len(), 10);
        drop(rw_fd1);

        // 3. Directory rename updates cached descendant inodes cleanly.
        assert_eq!(
            fs::read(mnt_io.join("dir_a/child.txt")).unwrap(),
            b"moved-payload"
        );
        fs::rename(mnt_io.join("dir_a"), mnt_io.join("dir_b")).expect("rename dir_a -> dir_b");
        assert!(!mnt_io.join("dir_a").exists());
        assert_eq!(
            fs::read(mnt_io.join("dir_b/child.txt")).unwrap(),
            b"moved-payload"
        );
    })
    .await
    .unwrap();

    assert_eq!(
        big_list_calls.load(Ordering::Relaxed),
        1,
        "paginated readdir/readdirplus must reuse the cached DirSnapshot across pages"
    );

    cancel.cancel();
    fuse.unmount().await.expect("clean FUSE3 unmount");
}
