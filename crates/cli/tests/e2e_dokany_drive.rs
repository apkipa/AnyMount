#![cfg(all(
    windows,
    feature = "dokany",
    feature = "webdav",
    feature = "zip",
    feature = "cache",
    feature = "script"
))]

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_core::CancelToken;
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};
use anymount_sink_dokany::{DokanyConfig, DokanySink};
use anymount_sink_webdav::{WebDavConfig, WebDavSink};
use http_body_util::{BodyExt, Empty};
use hyper::Request;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "anymount_dokany_e2e_{tag}_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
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

fn deflate_raw(data: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, raw, deflate) in entries {
        let lfh_offset = out.len() as u32;
        let (method, payload): (u16, Vec<u8>) = if deflate {
            (8, deflate_raw(raw))
        } else {
            (0, raw.to_vec())
        };
        let nb = name.as_bytes();
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(&payload);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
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

fn xor_bytes(data: &[u8], key: &[u8]) -> Vec<u8> {
    data.iter()
        .enumerate()
        .map(|(i, &b)| b ^ key[i % key.len()])
        .collect()
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> (u16, Vec<u8>) {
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
        .body(Empty::<bytes::Bytes>::new())
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status().as_u16();
    let body = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, body)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_dokany_drive_e2e_zip_xor_overlay_wildcards_and_dual_webdav_coherence() {
    let temp = TempDirGuard::new("full");
    let base_dir = temp.path().join("base");
    let upper_dir = temp.path().join("upper");
    fs::create_dir_all(base_dir.join("legacy")).unwrap();
    fs::create_dir_all(&upper_dir).unwrap();

    let key = [0xDE, 0xAD, 0xBE, 0xEF];
    let secret_plain = b"DOKANY_ZERO_COPY_DECRYPTED_SECRET_PAYLOAD_0123456789";
    let secret_cipher = xor_bytes(secret_plain, &key);
    let deflate_plain = b"DEFLATED_AND_XORED_INSIDE_ZIP_ARCHIVE_VIA_DOKAN2".repeat(12);
    let deflate_cipher = xor_bytes(&deflate_plain, &key);

    let pak_bytes = build_zip(&[
        ("data/secret.bin", &secret_cipher, false),
        ("data/level.bin", &deflate_cipher, true),
        ("readme.txt", b"plain readme inside pak", false),
    ]);
    fs::write(base_dir.join("game.pak"), &pak_bytes).unwrap();
    fs::write(base_dir.join("legacy").join("old.txt"), b"legacy_lower").unwrap();

    // Real CP932 0x5C dame-moji ZIP (`Pop Rabbits/表紙.png`, where `表` = 0x95 0x5C!)
    let mut jp_zip = Vec::new();
    {
        let raw_name: &[u8] = b"Pop Rabbits/\x95\\\x8e\x86.png"; // "Pop Rabbits/表紙.png" in CP932!
        let payload = deflate_raw(b"CP932_DAME_MOJI_COVER_OK");
        let crc = 0u32;
        jp_zip.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        jp_zip.extend_from_slice(&20u16.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes()); // Bit 11 = 0 (legacy!)
        jp_zip.extend_from_slice(&8u16.to_le_bytes()); // DEFLATE
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&crc.to_le_bytes());
        jp_zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        jp_zip.extend_from_slice(&(24u32).to_le_bytes());
        jp_zip.extend_from_slice(&(raw_name.len() as u16).to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(raw_name);
        jp_zip.extend_from_slice(&payload);

        let cd_off = jp_zip.len() as u32;
        jp_zip.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        jp_zip.extend_from_slice(&20u16.to_le_bytes());
        jp_zip.extend_from_slice(&20u16.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&8u16.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&crc.to_le_bytes());
        jp_zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        jp_zip.extend_from_slice(&(24u32).to_le_bytes());
        jp_zip.extend_from_slice(&(raw_name.len() as u16).to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&0u32.to_le_bytes());
        jp_zip.extend_from_slice(&0u32.to_le_bytes());
        jp_zip.extend_from_slice(raw_name);
        let cd_sz = (jp_zip.len() as u32) - cd_off;

        jp_zip.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
        jp_zip.extend_from_slice(&1u16.to_le_bytes());
        jp_zip.extend_from_slice(&1u16.to_le_bytes());
        jp_zip.extend_from_slice(&cd_sz.to_le_bytes());
        jp_zip.extend_from_slice(&cd_off.to_le_bytes());
        jp_zip.extend_from_slice(&0u16.to_le_bytes());
    }
    fs::write(base_dir.join("jp.pak"), &jp_zip).unwrap();

    // Proprietary `.mypak` binary container for QuickBMS-model `unpack_script` live Windows drive E2E!
    let mypak_payload = b"LIVE_DOKANY_DRIVE_SCRIPT_UNPACK_ZERO_COPY!";
    let mypak_cipher = xor_bytes(mypak_payload, &key);
    let mut mypak_bytes = b"QPAK".to_vec();
    mypak_bytes.extend_from_slice(&(mypak_cipher.len() as u32).to_le_bytes());
    mypak_bytes.extend_from_slice(&mypak_cipher);
    fs::write(base_dir.join("custom.mypak"), &mypak_bytes).unwrap();

    let base_toml = base_dir.to_string_lossy().replace('\\', "/");
    let upper_toml = upper_dir.to_string_lossy().replace('\\', "/");

    let graph_toml = format!(
        r#"
version = 1

[nodes.game_base]
type = "local"
path = "{base_toml}"
writable = false

[nodes.mod_upper]
type = "local"
path = "{upper_toml}"
writable = true

[nodes.unpacked_pak]
type = "unpack"
formats = ["zip"]
input = "game_base"
suffixes = [".pak"]
match_case = false
encoding = "auto"

[nodes.unpacked_custom]
type = "unpack_script"
input = "unpacked_pak"
suffix = ".mypak"
script = '''
r.assert_magic("QPAK");
let len = r.u32_le();
emit_slice("assets/hero.bin", 8, len);
'''

[nodes.cached_blocks]
type = "block_cache"
input = "unpacked_custom"
budget = "16MB"
block_size = "64KB"

[nodes.decrypted]
type = "xor"
input = "cached_blocks"
key_hex = "DEADBEEF"
suffix = ".bin"
match_case = false

[nodes.game_writable]
type = "overlay"
layers = ["decrypted"]
upper = "mod_upper"
whiteout = "memory"
case_policy = "shadow"

[nodes.cached_meta]
type = "meta_cache"
input = "game_writable"
ttl = "5s"

[nodes.combined_root]
type = "combine"
[nodes.combined_root.mounts]
"/game" = "cached_meta"
"/raw"  = "game_base"

[sinks.win_drive]
type = "dokany"
root = "combined_root"
mountpoint = "auto"
volume_label = "AnyMountE2E"

[sinks.local_dav]
type = "webdav"
root = "combined_root"
listen = "127.0.0.1:0"
"#
    );

    let mut factories = GraphRegistry::new();
    anymount_source_local::register(&mut factories);
    anymount_source_memfs::register(&mut factories);
    anymount_ops::register(&mut factories);
    anymount_op_cache::register(&mut factories);
    let mut archives = anymount_archive::ArchiveRegistry::new();
    anymount_op_zip::register_format(&mut archives);
    anymount_archive::register(&mut factories, archives);
    anymount_op_script::register(&mut factories);
    anymount_sink_dokany::register(&mut factories);
    anymount_sink_webdav::register(&mut factories);

    let graph = LogicalGraph::from_toml_str(&graph_toml, &factories).unwrap();
    let registry = StatefulRegistry::new();
    let cancel = CancelToken::new();

    // 1. Mount REAL Windows drive letter via Dokany 2.x (SyncLocal + NtSyncLeaf)
    //    AND simultaneously boot live WebDAV server (AsyncLocal + NtIocpLeaf) sharing OverlayState!
    let (dok_spec, dok_root) = graph
        .compile_sink("win_drive", &factories, &registry)
        .unwrap();
    let dok_cfg = DokanyConfig::from_table("win_drive", &dok_spec.params).unwrap();
    let mut drive = DokanySink::start(dok_root, dok_cfg, cancel.child())
        .expect("mount Dokany drive via dokan2.dll");

    let (dav_spec, dav_root) = graph
        .compile_sink("local_dav", &factories, &registry)
        .unwrap();
    let dav_cfg = WebDavConfig::from_table("local_dav", &dav_spec.params)
        .unwrap()
        .with_instance_id("dokany-e2e");
    let dav = WebDavSink::start(dav_root, dav_cfg, cancel.child())
        .await
        .unwrap();

    let mp = PathBuf::from(drive.mount_point());

    // 2. Real Win32 filesystem reads through the mounted drive letter!
    //    a) Transparently unpacked & XOR-decrypted STORE + DEFLATE files
    let read_secret = fs::read(mp.join("game").join("game.pak").join("data").join("secret.bin"))
        .expect("read decrypted STORE file from Dokany drive");
    assert_eq!(read_secret, secret_plain);

    //    b) Random-access Seek + Read mid-file on DEFLATE+XOR file!
    let mut f_def = File::open(mp.join("game").join("game.pak").join("data").join("level.bin"))
        .expect("open decrypted DEFLATE file");
    f_def.seek(SeekFrom::Start(17)).unwrap();
    let mut mid = [0u8; 32];
    f_def.read_exact(&mut mid).unwrap();
    assert_eq!(&mid, &deflate_plain[17..49]);
    drop(f_def);

    //    c) Non-matching suffix `.txt` stays plaintext; `/raw/game.pak` is raw untouched ZIP;
    //       CP932 `0x5C` dame-moji ZIP (`Pop Rabbits/表紙.png`) opens cleanly on real Windows drive!
    assert_eq!(
        fs::read(mp.join("game").join("game.pak").join("readme.txt")).unwrap(),
        b"plain readme inside pak"
    );
    assert_eq!(
        fs::read(mp.join("game").join("jp.pak").join("Pop Rabbits").join("表紙.png")).unwrap(),
        b"CP932_DAME_MOJI_COVER_OK"
    );
    //    c2) QuickBMS-model `unpack_script` `.mypak` + downstream `xor` on BOTH Dokany drive AND WebDAV!
    assert_eq!(
        fs::read(
            mp.join("game")
                .join("custom.mypak")
                .join("assets")
                .join("hero.bin")
        )
        .unwrap(),
        mypak_payload
    );
    let (st_sc, sc_body) = http_get(dav.local_addr(), "/game/custom.mypak/assets/hero.bin").await;
    assert_eq!(st_sc, 200);
    assert_eq!(sc_body, mypak_payload);
    assert_eq!(fs::read(mp.join("raw").join("game.pak")).unwrap(), pak_bytes);

    // 3. Real Windows `*` wildcard matching (`FindFilesWithPattern` -> `DokanIsNameInExpression`)
    //    AND exact single-name lookup shortcut!
    let dir_out = Command::new("cmd")
        .args([
            "/C",
            "dir",
            "/B",
            &format!("{}game\\game.pak\\data\\*.bin", drive.mount_point()),
        ])
        .output()
        .expect("run cmd dir *.bin on Dokany drive");
    assert!(
        dir_out.status.success(),
        "cmd dir *.bin failed: {}",
        String::from_utf8_lossy(&dir_out.stderr)
    );
    let listing = String::from_utf8_lossy(&dir_out.stdout);
    assert!(listing.contains("secret.bin"), "listing={listing}");
    assert!(listing.contains("level.bin"), "listing={listing}");

    // 4. Write, Append, Truncate, Mkdir, Rename, and 2-Phase Delete + Copy-Up on `/game`!
    let new_file = mp.join("game").join("created_on_drive.txt");
    fs::write(&new_file, b"hello ").unwrap();
    let mut af = OpenOptions::new().append(true).open(&new_file).unwrap();
    af.write_all(b"dokany!").unwrap();
    drop(af);
    assert_eq!(fs::read(&new_file).unwrap(), b"hello dokany!");

    // Verify dual-sink coherence: WebDAV immediately sees the file written via Dokany drive!
    let (st, dav_body) = http_get(dav.local_addr(), "/game/created_on_drive.txt").await;
    assert_eq!(st, 200);
    assert_eq!(dav_body, b"hello dokany!");

    // Mkdir + Rename + Truncate
    let sub = mp.join("game").join("mods");
    fs::create_dir(&sub).unwrap();
    let moved = sub.join("renamed.txt");
    fs::rename(&new_file, &moved).unwrap();
    assert!(!new_file.exists());
    assert_eq!(fs::read(&moved).unwrap(), b"hello dokany!");

    // Copy-Up modify of lower file (`legacy/old.txt`) leaves `base_dir` untouched & writes to `upper_dir`!
    let legacy_on_drive = mp.join("game").join("legacy").join("old.txt");
    assert_eq!(fs::read(&legacy_on_drive).unwrap(), b"legacy_lower");
    let mut lf = OpenOptions::new().write(true).open(&legacy_on_drive).unwrap();
    lf.seek(SeekFrom::Start(7)).unwrap();
    lf.write_all(b"UPPER").unwrap();
    drop(lf);
    assert_eq!(fs::read(&legacy_on_drive).unwrap(), b"legacy_UPPER");
    assert_eq!(fs::read(base_dir.join("legacy").join("old.txt")).unwrap(), b"legacy_lower");
    assert_eq!(fs::read(upper_dir.join("legacy").join("old.txt")).unwrap(), b"legacy_UPPER");

    // 2-Phase Delete (`DeleteFile` pre-check + `Cleanup` delete) -> memory whiteout hides lower file!
    fs::remove_file(&legacy_on_drive).unwrap();
    assert!(!legacy_on_drive.exists());
    // WebDAV immediately sees 404 via shared OverlayState!
    let (st_gone, _) = http_get(dav.local_addr(), "/game/legacy/old.txt").await;
    assert_eq!(st_gone, 404);
    // Original lower file on disk is STILL untouched!
    assert_eq!(fs::read(base_dir.join("legacy").join("old.txt")).unwrap(), b"legacy_lower");

    // Read-only `/raw` branch must reject writes!
    assert!(fs::write(mp.join("raw").join("forbidden.txt"), b"nope").is_err());

    // 5. Clean unmount + shutdown!
    cancel.cancel();
    drive.unmount();
    assert!(drive.is_closed());
    dav.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_dokany_concurrent_auto_mounts_and_unmount_with_open_handle_reclaims_all_resources() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use anymount_core::{
        BlobExecutor, BlobPlan, Capabilities, CreateDisposition, FsNode, IoCtx, LogicalRange,
        MaybeAsync, NodeMeta, ReadIntoOut, SyncBlobReader, VfsPathRef, VfsResult, WriteOffset,
    };
    use anymount_sink_dokany::DokanyConfig;
    use anymount_source_memfs::MemFs;

    struct LiveTrackingLeaf {
        inner: BlobPlan,
        live_count: Arc<AtomicUsize>,
    }

    impl LiveTrackingLeaf {
        fn new(inner: BlobPlan, live_count: Arc<AtomicUsize>) -> Self {
            live_count.fetch_add(1, Ordering::AcqRel);
            Self { inner, live_count }
        }
    }

    impl SyncBlobReader for LiveTrackingLeaf {
        fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
            match BlobExecutor::read_into(&self.inner, ctx, offset, dst)? {
                ReadIntoOut::Filled(n) => Ok(n),
                ReadIntoOut::Pending(fut) => {
                    let bytes = futures_lite::future::block_on(fut)?;
                    let n = bytes.len().min(dst.len());
                    dst[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
            }
        }
    }

    impl Drop for LiveTrackingLeaf {
        fn drop(&mut self) {
            self.live_count.fetch_sub(1, Ordering::AcqRel);
        }
    }

    struct TrackingNode {
        inner: Arc<dyn FsNode>,
        live_count: Arc<AtomicUsize>,
    }

    impl FsNode for TrackingNode {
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
            self.inner.list(ctx, path, limit)
        }

        fn open_read(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            let live = Arc::clone(&self.live_count);
            self.inner.open_read(ctx, path).map(move |res| {
                res.map(|(meta, plan)| {
                    let range = LogicalRange {
                        base_offset: 0,
                        len: plan.range().len,
                    };
                    let tracked = BlobPlan::from_sync_reader(
                        Arc::new(LiveTrackingLeaf::new(plan, live)),
                        range,
                    );
                    (meta, tracked)
                })
            })
        }

        fn volume_space_hint(
            &self,
            ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            self.inner.volume_space_hint(ctx)
        }
    }

    let mem1 = Arc::new(MemFs::new(101));
    {
        let ctx = IoCtx::default();
        let (_, h) = mem1
            .open_mutable(
                &ctx,
                VfsPathRef::from_canonical("tracked.bin").unwrap(),
                CreateDisposition::CreateNew,
                true,
            )
            .await
            .unwrap();
        h.write_slice(&ctx, WriteOffset::At(0), b"DOKANY_ZERO_LEAK_PAYLOAD")
            .await
            .unwrap();
    }
    let mem2 = Arc::new(MemFs::new(102));
    {
        let ctx = IoCtx::default();
        let (_, h) = mem2
            .open_mutable(
                &ctx,
                VfsPathRef::from_canonical("second.txt").unwrap(),
                CreateDisposition::CreateNew,
                true,
            )
            .await
            .unwrap();
        h.write_slice(&ctx, WriteOffset::At(0), b"SECOND_AUTO_DRIVE_OK")
            .await
            .unwrap();
    }

    let live_blobs1 = Arc::new(AtomicUsize::new(0));
    let live_blobs2 = Arc::new(AtomicUsize::new(0));
    let root1: Arc<dyn FsNode> = Arc::new(TrackingNode {
        inner: mem1,
        live_count: Arc::clone(&live_blobs1),
    });
    let root2: Arc<dyn FsNode> = Arc::new(TrackingNode {
        inner: mem2,
        live_count: Arc::clone(&live_blobs2),
    });

    let cancel = CancelToken::new();
    let c1 = cancel.child();
    let c2 = cancel.child();

    // 1. Concurrent `"auto"` mounts must serialize/retry cleanly and assign distinct drive letters.
    let h1 = std::thread::spawn(move || {
        DokanySink::start(
            root1,
            DokanyConfig {
                mountpoint: "auto".to_string(),
                volume_label: "AutoOne".to_string(),
                write_protect: true,
                ..DokanyConfig::default()
            },
            c1,
        )
    });
    let h2 = std::thread::spawn(move || {
        DokanySink::start(
            root2,
            DokanyConfig {
                mountpoint: "auto".to_string(),
                volume_label: "AutoTwo".to_string(),
                write_protect: true,
                ..DokanyConfig::default()
            },
            c2,
        )
    });

    let mut drive1 = h1.join().unwrap().expect("first concurrent auto mount");
    let mut drive2 = h2.join().unwrap().expect("second concurrent auto mount");
    let mp1 = drive1.mount_point().to_string();
    let mp2 = drive2.mount_point().to_string();
    assert_ne!(mp1, mp2, "concurrent auto mounts must receive distinct drive letters");

    assert_eq!(
        fs::read(Path::new(&mp2).join("second.txt")).unwrap(),
        b"SECOND_AUTO_DRIVE_OK"
    );

    // 2. Keep a real Win32 file handle OPEN while unmounting `drive1`!
    //    `unmount()` must drain cleanly and reclaim every tracked `BlobPlan` (0 leaks).
    let mut open_handle = File::open(Path::new(&mp1).join("tracked.bin")).unwrap();
    let mut buf = [0u8; 24];
    open_handle.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"DOKANY_ZERO_LEAK_PAYLOAD");
    assert!(
        live_blobs1.load(Ordering::Acquire) >= 1,
        "expected active tracked blob while handle is open"
    );

    let closed_fut = drive1.closed();
    let drive1 = tokio::task::spawn_blocking(move || {
        drive1.unmount();
        drive1
    })
    .await
    .unwrap();
    closed_fut.await;

    assert!(drive1.is_closed());
    assert!(
        drive1.reclaimed_handle_count() >= 1,
        "expected unmount to reclaim the still-open file handle from the slab"
    );
    assert_eq!(
        live_blobs1.load(Ordering::Acquire),
        0,
        "all BlobPlan leaves must be dropped after unmount even when external handle stayed open"
    );
    drop(open_handle);
    drop(drive1);

    // 3. Cleanly unmount second drive too; note Windows Explorer/Defender may hold background
    //    directory handles on a fresh drive, so `reclaimed_handle_count()` may be > 0, while
    //    `live_blobs2` MUST drop to 0 (zero leaked resources).
    let drive2 = tokio::task::spawn_blocking(move || {
        drive2.unmount();
        drive2
    })
    .await
    .unwrap();
    assert!(drive2.is_closed());
    assert_eq!(
        live_blobs2.load(Ordering::Acquire),
        0,
        "all BlobPlan leaves on drive2 must be dropped after unmount"
    );
    drop(drive2);

    // Neither mountpoint should remain stale after unmount.
    assert!(!Path::new(&mp1).exists());
    assert!(!Path::new(&mp2).exists());
}
