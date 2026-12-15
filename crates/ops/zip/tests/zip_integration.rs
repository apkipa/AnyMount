use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use anymount_archive::{ArchivePool, ArchiveRegistry, DuplicateEntryPolicy, UnpackNode};
use anymount_core::{
    BlobExecutor, CreateDisposition, DeleteKind, FsNode, IoCtx, VfsErrorKind, VfsPath, VfsPathRef,
    WriteOffset,
};
use anymount_encoding::{ArchiveCodepage, FilenameEncoding};
use anymount_op_zip::ZipFormat;
use anymount_ops::{CasePolicy, CombineNode, OverlayNode, OverlayState, WhiteoutMode, XorNode};
use anymount_source_memfs::MemFs;

fn block_on_sync_future<F: Future>(fut: F) -> F::Output {
    let mut cx = Context::from_waker(Waker::noop());
    let mut fut = Box::pin(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn deflate_raw(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

/// Builds a valid uncompressed (Store) or Deflate-compressed ZIP archive in memory.
fn build_zip(entries: &[(&str, &[u8], bool /* deflate */)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for &(name, data, use_deflate) in entries {
        let lfh_offset = out.len() as u32;
        let (method, comp): (u16, Vec<u8>) = if use_deflate {
            (8, deflate_raw(data))
        } else {
            (0, data.to_vec())
        };
        let name_bytes = name.as_bytes();

        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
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
        cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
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

#[test]
fn end_to_end_design_dag_unpack_xor_overlay_combine() {
    let ctx = IoCtx::default();
    let game_base = Arc::new(MemFs::new(10));
    let mod_upper = Arc::new(MemFs::new(20));

    let key = [0xDEu8, 0xAD, 0xBE, 0xEF];
    let plain_secret = b"TOP_SECRET_GAME_ASSET_DATA_1234567890";
    let cipher_secret: Vec<u8> = plain_secret
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ key[i % key.len()])
        .collect();
    let readme_plain = b"Welcome to AnyMount! This file is DEFLATE compressed inside game.pak.";

    let pak_bytes = build_zip(&[
        ("data/secret.bin", &cipher_secret, false),
        ("docs/readme.txt", readme_plain, true),
    ]);

    game_base
        .state()
        .insert_file(VfsPath::parse_posix("/game.pak").unwrap().as_ref(), pak_bytes)
        .unwrap();
    game_base
        .state()
        .insert_file(
            VfsPath::parse_posix("/legacy/old.txt").unwrap().as_ref(),
            b"from lower".to_vec(),
        )
        .unwrap();

    let toc_pool = ArchivePool::new(1024 * 1024, 0);
    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let unpacked = Arc::new(
        UnpackNode::from_registry(
            Arc::clone(&game_base) as Arc<dyn FsNode>,
            &reg,
            toc_pool,
            30,
        )
        .with_suffixes([".pak"])
        .with_duplicate_policy(DuplicateEntryPolicy::LastWins),
    );
    let decrypted = Arc::new(
        XorNode::try_new(
            unpacked,
            Arc::from(&key[..]),
            40,
            Some(Arc::from(".bin")),
            false,
        )
        .unwrap(),
    );
    let overlay_state = OverlayState::new();
    let game_writable = Arc::new(
        OverlayNode::try_new(
            vec![decrypted],
            Some(Arc::clone(&mod_upper) as Arc<dyn FsNode>),
            Arc::clone(&overlay_state),
            WhiteoutMode::Memory,
            CasePolicy::Shadow,
            50,
        )
        .unwrap(),
    );
    let combined = CombineNode::try_new(
        vec![
            (
                VfsPath::parse_posix("/game").unwrap(),
                game_writable as Arc<dyn FsNode>,
                60,
            ),
            (
                VfsPath::parse_posix("/raw").unwrap(),
                Arc::clone(&game_base) as Arc<dyn FsNode>,
                70,
            ),
        ],
        80,
    )
    .unwrap();

    let raw_pak = block_on_sync_future(
        combined.lookup(&ctx, VfsPath::parse_posix("/raw/game.pak").unwrap().as_ref()),
    )
    .unwrap();
    let game_pak = block_on_sync_future(
        combined.lookup(&ctx, VfsPath::parse_posix("/game/game.pak").unwrap().as_ref()),
    )
    .unwrap();
    assert!(raw_pak.is_blob());
    assert!(game_pak.is_dir());
    assert_ne!(raw_pak.key, game_pak.key);

    let secret_path = VfsPath::parse_posix("/game/game.pak/data/secret.bin").unwrap();
    let (secret_meta, secret_plan) =
        block_on_sync_future(combined.open_read(&ctx, secret_path.as_ref())).unwrap();
    let decrypted_bytes =
        block_on_sync_future(BlobExecutor::read_owned(&secret_plan, &ctx, 0, 1024)).unwrap();
    assert_eq!(&decrypted_bytes[..], plain_secret);

    let readme_path = VfsPath::parse_posix("/game/game.pak/docs/readme.txt").unwrap();
    let (_, readme_plan) =
        block_on_sync_future(combined.open_read(&ctx, readme_path.as_ref())).unwrap();
    let readme_bytes =
        block_on_sync_future(BlobExecutor::read_owned(&readme_plan, &ctx, 0, 1024)).unwrap();
    assert_eq!(&readme_bytes[..], readme_plain);

    let (_, handle) = block_on_sync_future(combined.open_mutable(
        &ctx,
        secret_path.as_ref(),
        CreateDisposition::OpenExisting,
        true,
    ))
    .unwrap();
    block_on_sync_future(handle.write_slice(&ctx, WriteOffset::Append, b"_MODDED")).unwrap();
    drop(handle);

    let after_meta = block_on_sync_future(combined.lookup(&ctx, secret_path.as_ref())).unwrap();
    assert_eq!(after_meta.key, secret_meta.key);
    let (_, modded_plan) =
        block_on_sync_future(combined.open_read(&ctx, secret_path.as_ref())).unwrap();
    let modded_bytes =
        block_on_sync_future(BlobExecutor::read_owned(&modded_plan, &ctx, 0, 1024)).unwrap();
    assert_eq!(&modded_bytes[..], b"TOP_SECRET_GAME_ASSET_DATA_1234567890_MODDED");

    let game_entries = block_on_sync_future(combined.list(
        &ctx,
        VfsPath::parse_posix("/game").unwrap().as_ref(),
        None,
    ))
    .unwrap();
    let names: Vec<String> = game_entries
        .into_iter()
        .map(|e| e.canonical_name.to_string())
        .collect();
    assert!(!names.iter().any(|n| n == ".anymount-stage"));

    let legacy_file = VfsPath::parse_posix("/game/legacy/old.txt").unwrap();
    let legacy_dir = VfsPath::parse_posix("/game/legacy").unwrap();
    block_on_sync_future(combined.delete(&ctx, legacy_file.as_ref(), DeleteKind::FileOnly))
        .unwrap();
    assert_eq!(
        block_on_sync_future(combined.lookup(&ctx, legacy_file.as_ref()))
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    block_on_sync_future(combined.delete(&ctx, legacy_dir.as_ref(), DeleteKind::DirOnly)).unwrap();
    block_on_sync_future(combined.create_dir(&ctx, legacy_dir.as_ref())).unwrap();
    assert_eq!(
        block_on_sync_future(combined.lookup(&ctx, legacy_file.as_ref()))
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );

    assert_eq!(
        block_on_sync_future(combined.delete(
            &ctx,
            VfsPath::parse_posix("/game").unwrap().as_ref(),
            DeleteKind::Any
        ))
        .unwrap_err()
        .kind(),
        VfsErrorKind::Busy
    );
}

#[test]
fn unpack_zip_rejects_zip_slip() {
    let ctx = IoCtx::default();
    let base = Arc::new(MemFs::new(1));
    let evil_zip = build_zip(&[("../../evil.txt", b"pwned", false)]);
    base.state()
        .insert_file(VfsPath::parse_posix("/bad.zip").unwrap().as_ref(), evil_zip)
        .unwrap();

    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let unpack = UnpackNode::from_registry(
        base as Arc<dyn FsNode>,
        &reg,
        ArchivePool::new(1024 * 1024, 0),
        99,
    );
    let err = block_on_sync_future(unpack.list(
        &ctx,
        VfsPath::parse_posix("/bad.zip").unwrap().as_ref(),
        None,
    ))
    .unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::CorruptArchive);

    let root_entries = block_on_sync_future(unpack.list(&ctx, VfsPathRef::ROOT, None)).unwrap();
    assert_eq!(root_entries.len(), 1);
    assert!(root_entries[0].is_dir());
}

struct RawZipEntrySpec<'a> {
    name: &'a [u8],
    flags: u16,
    extra: &'a [u8],
    data: &'a [u8],
    deflate: bool,
}

fn build_raw_zip(entries: &[RawZipEntrySpec<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for spec in entries {
        let RawZipEntrySpec {
            name,
            flags,
            extra,
            data,
            deflate,
        } = *spec;
        let local_offset = out.len() as u32;
        let (method, payload): (u16, Vec<u8>) = if deflate {
            (8, deflate_raw(data))
        } else {
            (0, data.to_vec())
        };
        let crc = rawzip::crc32(data);
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&payload);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&flags.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&local_offset.to_le_bytes());
        cd.extend_from_slice(name);
        cd.extend_from_slice(extra);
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

#[test]
fn unpack_zip_handles_cp932_0x5c_damemoji_0x7075_and_encoding_override() {
    let ctx = IoCtx::default();
    let base = Arc::new(MemFs::new(701));

    let cp932_cover = encoding_rs::SHIFT_JIS.encode("Pop Rabbits/表紙.png").0;
    let cp932_func = encoding_rs::SHIFT_JIS.encode("ソフトウェア/機能一覧.txt").0;
    assert!(cp932_cover.contains(&b'\\'));
    assert!(cp932_func.contains(&b'\\'));

    let jp_zip = build_raw_zip(&[
        RawZipEntrySpec {
            name: &cp932_cover,
            flags: 0,
            extra: &[],
            data: b"PNG_COVER_PAYLOAD",
            deflate: true,
        },
        RawZipEntrySpec {
            name: &cp932_func,
            flags: 0,
            extra: &[],
            data: b"FUNC_LIST_DATA",
            deflate: false,
        },
    ]);
    base.state()
        .insert_file(VfsPath::parse_posix("/jp.zip").unwrap().as_ref(), jp_zip)
        .unwrap();

    let gbk_raw = encoding_rs::GB18030.encode("目录/测试说明.txt").0;
    let mut good_7075 = Vec::new();
    let upath_str = "目录/精确Unicode路径.txt";
    let payload_len = (5 + upath_str.len()) as u16;
    good_7075.extend_from_slice(&0x7075u16.to_le_bytes());
    good_7075.extend_from_slice(&payload_len.to_le_bytes());
    good_7075.push(1u8);
    good_7075.extend_from_slice(&rawzip::crc32(&gbk_raw).to_le_bytes());
    good_7075.extend_from_slice(upath_str.as_bytes());

    let gbk_raw2 = encoding_rs::GB18030.encode("目录/校验失败回退.txt").0;
    let mut bad_7075 = Vec::new();
    let bad_upath = "目录/SHOULD_BE_IGNORED.txt";
    bad_7075.extend_from_slice(&0x7075u16.to_le_bytes());
    bad_7075.extend_from_slice(&((5 + bad_upath.len()) as u16).to_le_bytes());
    bad_7075.push(1u8);
    bad_7075.extend_from_slice(&(rawzip::crc32(&gbk_raw2) ^ 0xDEAD_BEEF).to_le_bytes());
    bad_7075.extend_from_slice(bad_upath.as_bytes());

    let mixed_zip = build_raw_zip(&[
        RawZipEntrySpec {
            name: &gbk_raw,
            flags: 0,
            extra: &good_7075,
            data: b"via_7075",
            deflate: false,
        },
        RawZipEntrySpec {
            name: &gbk_raw2,
            flags: 0,
            extra: &bad_7075,
            data: b"via_gbk_auto",
            deflate: false,
        },
    ]);
    base.state()
        .insert_file(VfsPath::parse_posix("/mixed.zip").unwrap().as_ref(), mixed_zip)
        .unwrap();

    let toc_pool = ArchivePool::new(4 * 1024 * 1024, 0);
    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let unpack = UnpackNode::from_registry(
        Arc::clone(&base) as Arc<dyn FsNode>,
        &reg,
        Arc::clone(&toc_pool),
        702,
    );

    let (_, cover_plan) = block_on_sync_future(unpack.open_read(
        &ctx,
        VfsPath::parse_posix("/jp.zip/Pop Rabbits/表紙.png")
            .unwrap()
            .as_ref(),
    ))
    .unwrap();
    assert_eq!(
        &block_on_sync_future(BlobExecutor::read_owned(&cover_plan, &ctx, 0, 64)).unwrap()[..],
        b"PNG_COVER_PAYLOAD"
    );
    let (_, func_plan) = block_on_sync_future(unpack.open_read(
        &ctx,
        VfsPath::parse_posix("/jp.zip/ソフトウェア/機能一覧.txt")
            .unwrap()
            .as_ref(),
    ))
    .unwrap();
    assert_eq!(
        &block_on_sync_future(BlobExecutor::read_owned(&func_plan, &ctx, 0, 64)).unwrap()[..],
        b"FUNC_LIST_DATA"
    );

    let dir_entries = block_on_sync_future(unpack.list(
        &ctx,
        VfsPath::parse_posix("/mixed.zip/目录").unwrap().as_ref(),
        None,
    ))
    .unwrap();
    let names: Vec<&str> = dir_entries.iter().map(|m| m.canonical_name.as_ref()).collect();
    assert_eq!(names, vec!["校验失败回退.txt", "精确Unicode路径.txt"]);

    let unpack_fixed_gbk =
        UnpackNode::from_registry(base as Arc<dyn FsNode>, &reg, toc_pool, 702)
            .with_encoding(FilenameEncoding::Fixed(ArchiveCodepage::Gbk));
    let fixed_entries = block_on_sync_future(unpack_fixed_gbk.list(
        &ctx,
        VfsPath::parse_posix("/mixed.zip/目录").unwrap().as_ref(),
        None,
    ))
    .unwrap();
    let fixed_names: Vec<&str> = fixed_entries
        .iter()
        .map(|m| m.canonical_name.as_ref())
        .collect();
    assert_eq!(fixed_names, vec!["校验失败回退.txt", "测试说明.txt"]);
}

#[test]
fn unpack_zip_reads_zip64_archives_via_rawzip() {
    use std::io::Write;

    let mut zip_buf = Vec::new();
    {
        let mut writer = rawzip::ZipArchiveWriter::new(&mut zip_buf);
        let (mut entry, config) = writer
            .new_file("z64/data.bin")
            .compression_method(rawzip::CompressionMethod::STORE)
            .start()
            .unwrap();
        let mut wrapped = config.wrap(&mut entry);
        wrapped.write_all(b"hello_from_rawzip_writer").unwrap();
        let (_, desc) = wrapped.finish().unwrap();
        entry.finish(desc).unwrap();
        writer.finish().unwrap();
    }

    let ctx = IoCtx::default();
    let base = Arc::new(MemFs::new(710));
    base.state()
        .insert_file(VfsPath::parse_posix("/big.zip").unwrap().as_ref(), zip_buf)
        .unwrap();

    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let unpack = UnpackNode::from_registry(
        base as Arc<dyn FsNode>,
        &reg,
        ArchivePool::new(1024 * 1024, 0),
        711,
    );
    let (_, plan) = block_on_sync_future(unpack.open_read(
        &ctx,
        VfsPath::parse_posix("/big.zip/z64/data.bin").unwrap().as_ref(),
    ))
    .unwrap();
    assert_eq!(
        &block_on_sync_future(BlobExecutor::read_owned(&plan, &ctx, 0, 64)).unwrap()[..],
        b"hello_from_rawzip_writer"
    );

    let mut sfx_zip = b"MZ_FAKE_SFX_PRELUDE_BYTES_0123456789".to_vec();
    sfx_zip.extend_from_slice(&build_zip(&[("sfx/hello.txt", b"sfx_payload_ok", true)]));
    let sfx_base = Arc::new(MemFs::new(712));
    sfx_base
        .state()
        .insert_file(VfsPath::parse_posix("/app.zip").unwrap().as_ref(), sfx_zip)
        .unwrap();
    let sfx_unpack = UnpackNode::from_registry(
        sfx_base as Arc<dyn FsNode>,
        &reg,
        ArchivePool::new(1024 * 1024, 0),
        713,
    );
    let (_, sfx_plan) = block_on_sync_future(sfx_unpack.open_read(
        &ctx,
        VfsPath::parse_posix("/app.zip/sfx/hello.txt").unwrap().as_ref(),
    ))
    .unwrap();
    assert_eq!(
        &block_on_sync_future(BlobExecutor::read_owned(&sfx_plan, &ctx, 0, 64)).unwrap()[..],
        b"sfx_payload_ok"
    );
}

#[test]
fn unpack_zip_deflate_reuses_live_stream_cursor_for_sequential_skip_and_rewind() {
    let payload: Vec<u8> = (0..192 * 1024).map(|i| ((i * 53 + 11) & 0xFF) as u8).collect();
    let zip_bytes = build_zip(&[("stream/big.bin", &payload, true)]);

    let ctx = IoCtx::default();
    let base = Arc::new(MemFs::new(720));
    base.state()
        .insert_file(VfsPath::parse_posix("/stream.zip").unwrap().as_ref(), zip_bytes)
        .unwrap();

    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let unpack = UnpackNode::from_registry(
        base as Arc<dyn FsNode>,
        &reg,
        ArchivePool::new(1024 * 1024, 0),
        721,
    );
    let (_, plan) = block_on_sync_future(unpack.open_read(
        &ctx,
        VfsPath::parse_posix("/stream.zip/stream/big.bin").unwrap().as_ref(),
    ))
    .unwrap();

    let mut reconstructed = Vec::new();
    let mut off = 0u64;
    while (off as usize) < payload.len() {
        let mut dst = vec![0u8; 32 * 1024];
        let anymount_core::ReadIntoOut::Filled(n) =
            BlobExecutor::read_into(&plan, &ctx, off, &mut dst).unwrap()
        else {
            panic!("pure sync upstream must inflate inline synchronously");
        };
        assert!(n > 0);
        reconstructed.extend_from_slice(&dst[..n]);
        off += n as u64;
    }
    assert_eq!(reconstructed, payload);

    let mid = block_on_sync_future(BlobExecutor::read_owned(&plan, &ctx, 60_000, 1024)).unwrap();
    assert_eq!(mid, &payload[60_000..61_024]);
    let jumped = block_on_sync_future(BlobExecutor::read_owned(&plan, &ctx, 130_000, 2048)).unwrap();
    assert_eq!(jumped, &payload[130_000..132_048]);
    let rewound = block_on_sync_future(BlobExecutor::read_owned(&plan, &ctx, 99, 512)).unwrap();
    assert_eq!(rewound, &payload[99..611]);

    // Also verify true Sans-I/O streaming over an async upstream (yielding Future, zero blocking pool).
    struct YieldOnce(bool);
    impl Future for YieldOnce {
        type Output = ();
        fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.0 {
                Poll::Ready(())
            } else {
                self.0 = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }
    struct AsyncBytesReader(anymount_core::Bytes);
    impl anymount_core::BlobReader for AsyncBytesReader {
        fn read_owned(
            &self,
            _ctx: &IoCtx,
            offset: u64,
            len: usize,
        ) -> anymount_core::MaybeAsync<anymount_core::VfsResult<anymount_core::Bytes>> {
            let data = self.0.clone();
            anymount_core::MaybeAsync::pending(async move {
                YieldOnce(false).await;
                let s = (offset as usize).min(data.len());
                let e = s.saturating_add(len).min(data.len());
                Ok(data.slice(s..e))
            })
        }
    }

    let compressed = deflate_raw(&payload);
    let comp_len = compressed.len() as u64;
    let async_plan = anymount_core::BlobPlan::from_reader(
        Arc::new(AsyncBytesReader(anymount_core::Bytes::from(compressed))),
        anymount_core::LogicalRange::exact(0, comp_len),
    );
    let flate_reader = Arc::new(anymount_archive::FlateStreamReader::new(
        async_plan,
        comp_len,
        anymount_archive::FlateKind::RawDeflate,
        payload.len() as u64,
    ));
    let flate_plan = anymount_core::BlobPlan::from_reader(
        flate_reader,
        anymount_core::LogicalRange::exact(0, payload.len() as u64),
    );

    let mut async_reconstructed = Vec::new();
    let mut aoff = 0u64;
    while (aoff as usize) < payload.len() {
        let ma = BlobExecutor::read_owned(&flate_plan, &ctx, aoff, 32 * 1024);
        let chunk = block_on_sync_future(ma).unwrap();
        assert!(!chunk.is_empty());
        async_reconstructed.extend_from_slice(&chunk);
        aoff += chunk.len() as u64;
    }
    assert_eq!(async_reconstructed, payload);
}
