use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll};

use anymount_archive::{ArchivePool, ArchiveRegistry, DuplicateEntryPolicy, UnpackNode};
use anymount_core::{
    BlobExecutor, CreateDisposition, DeleteKind, FsNode, IoCtx, VfsErrorKind, VfsPath, VfsPathRef,
    WriteOffset,
};
use futures_lite::future::block_on;
use path_charset::{Charset, CharsetPolicy};
use anymount_op_zip::ZipFormat;
use anymount_ops::{CasePolicy, CombineNode, OverlayNode, OverlayState, WhiteoutMode, XorNode};
use anymount_source_memfs::MemFs;

fn make_flate_plan(
    comp_plan: anymount_core::BlobPlan,
    comp_len: u64,
    payload_len: u64,
    seek_index: Option<Arc<anymount_archive::DeflateSeekIndex>>,
) -> anymount_core::BlobPlan {
    let reader = Arc::new(
        anymount_archive::FlateStreamReader::new(
            comp_plan,
            comp_len,
            anymount_archive::FlateKind::RawDeflate,
            payload_len,
        )
        .with_seek_index(seek_index),
    );
    anymount_core::BlobPlan::from_reader(reader, anymount_core::LogicalRange::exact(0, payload_len))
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

    let raw_pak = block_on(
        combined.lookup(&ctx, VfsPath::parse_posix("/raw/game.pak").unwrap().as_ref()),
    )
    .unwrap();
    let game_pak = block_on(
        combined.lookup(&ctx, VfsPath::parse_posix("/game/game.pak").unwrap().as_ref()),
    )
    .unwrap();
    assert!(raw_pak.is_blob());
    assert!(game_pak.is_dir());
    assert_ne!(raw_pak.key, game_pak.key);

    let secret_path = VfsPath::parse_posix("/game/game.pak/data/secret.bin").unwrap();
    let (secret_meta, secret_plan) =
        block_on(combined.open_read(&ctx, secret_path.as_ref())).unwrap();
    let decrypted_bytes =
        block_on(BlobExecutor::read_owned(&secret_plan, &ctx, 0, 1024)).unwrap();
    assert_eq!(&decrypted_bytes[..], plain_secret);

    let readme_path = VfsPath::parse_posix("/game/game.pak/docs/readme.txt").unwrap();
    let (_, readme_plan) =
        block_on(combined.open_read(&ctx, readme_path.as_ref())).unwrap();
    let readme_bytes =
        block_on(BlobExecutor::read_owned(&readme_plan, &ctx, 0, 1024)).unwrap();
    assert_eq!(&readme_bytes[..], readme_plain);

    let (_, handle) = block_on(combined.open_mutable(
        &ctx,
        secret_path.as_ref(),
        CreateDisposition::OpenExisting,
        true,
    ))
    .unwrap();
    block_on(handle.write_slice(&ctx, WriteOffset::Append, b"_MODDED")).unwrap();
    drop(handle);

    let after_meta = block_on(combined.lookup(&ctx, secret_path.as_ref())).unwrap();
    assert_eq!(after_meta.key, secret_meta.key);
    let (_, modded_plan) =
        block_on(combined.open_read(&ctx, secret_path.as_ref())).unwrap();
    let modded_bytes =
        block_on(BlobExecutor::read_owned(&modded_plan, &ctx, 0, 1024)).unwrap();
    assert_eq!(&modded_bytes[..], b"TOP_SECRET_GAME_ASSET_DATA_1234567890_MODDED");

    let game_entries = block_on(combined.list(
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
    block_on(combined.delete(&ctx, legacy_file.as_ref(), DeleteKind::FileOnly))
        .unwrap();
    assert_eq!(
        block_on(combined.lookup(&ctx, legacy_file.as_ref()))
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );
    block_on(combined.delete(&ctx, legacy_dir.as_ref(), DeleteKind::DirOnly)).unwrap();
    block_on(combined.create_dir(&ctx, legacy_dir.as_ref())).unwrap();
    assert_eq!(
        block_on(combined.lookup(&ctx, legacy_file.as_ref()))
            .unwrap_err()
            .kind(),
        VfsErrorKind::NotFound
    );

    assert_eq!(
        block_on(combined.delete(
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
    let err = block_on(unpack.list(
        &ctx,
        VfsPath::parse_posix("/bad.zip").unwrap().as_ref(),
        None,
    ))
    .unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::CorruptArchive);

    let root_entries = block_on(unpack.list(&ctx, VfsPathRef::ROOT, None)).unwrap();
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

    let (_, cover_plan) = block_on(unpack.open_read(
        &ctx,
        VfsPath::parse_posix("/jp.zip/Pop Rabbits/表紙.png")
            .unwrap()
            .as_ref(),
    ))
    .unwrap();
    assert_eq!(
        &block_on(BlobExecutor::read_owned(&cover_plan, &ctx, 0, 64)).unwrap()[..],
        b"PNG_COVER_PAYLOAD"
    );
    let (_, func_plan) = block_on(unpack.open_read(
        &ctx,
        VfsPath::parse_posix("/jp.zip/ソフトウェア/機能一覧.txt")
            .unwrap()
            .as_ref(),
    ))
    .unwrap();
    assert_eq!(
        &block_on(BlobExecutor::read_owned(&func_plan, &ctx, 0, 64)).unwrap()[..],
        b"FUNC_LIST_DATA"
    );

    let dir_entries = block_on(unpack.list(
        &ctx,
        VfsPath::parse_posix("/mixed.zip/目录").unwrap().as_ref(),
        None,
    ))
    .unwrap();
    let names: Vec<&str> = dir_entries.iter().map(|m| m.canonical_name.as_ref()).collect();
    assert_eq!(names, vec!["校验失败回退.txt", "精确Unicode路径.txt"]);

    let unpack_fixed_gbk =
        UnpackNode::from_registry(base as Arc<dyn FsNode>, &reg, toc_pool, 702)
            .with_encoding(CharsetPolicy::Fixed(Charset::Gbk));
    let fixed_entries = block_on(unpack_fixed_gbk.list(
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
    let (_, plan) = block_on(unpack.open_read(
        &ctx,
        VfsPath::parse_posix("/big.zip/z64/data.bin").unwrap().as_ref(),
    ))
    .unwrap();
    assert_eq!(
        &block_on(BlobExecutor::read_owned(&plan, &ctx, 0, 64)).unwrap()[..],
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
    let (_, sfx_plan) = block_on(sfx_unpack.open_read(
        &ctx,
        VfsPath::parse_posix("/app.zip/sfx/hello.txt").unwrap().as_ref(),
    ))
    .unwrap();
    assert_eq!(
        &block_on(BlobExecutor::read_owned(&sfx_plan, &ctx, 0, 64)).unwrap()[..],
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
    let (_, plan) = block_on(unpack.open_read(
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

    let mid = block_on(BlobExecutor::read_owned(&plan, &ctx, 60_000, 1024)).unwrap();
    assert_eq!(mid, &payload[60_000..61_024]);
    let jumped = block_on(BlobExecutor::read_owned(&plan, &ctx, 130_000, 2048)).unwrap();
    assert_eq!(jumped, &payload[130_000..132_048]);
    let rewound = block_on(BlobExecutor::read_owned(&plan, &ctx, 99, 512)).unwrap();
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
    let flate_plan = make_flate_plan(async_plan, comp_len, payload.len() as u64, None);

    let mut async_reconstructed = Vec::new();
    let mut aoff = 0u64;
    while (aoff as usize) < payload.len() {
        let ma = BlobExecutor::read_owned(&flate_plan, &ctx, aoff, 32 * 1024);
        let chunk = block_on(ma).unwrap();
        assert!(!chunk.is_empty());
        async_reconstructed.extend_from_slice(&chunk);
        aoff += chunk.len() as u64;
    }
    assert_eq!(async_reconstructed, payload);
}

#[test]
fn deflate_seek_index_shares_checkpoints_across_handles_and_coalesces_concurrent_tail_reads() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    struct CountingSyncBytes {
        data: Vec<u8>,
        bytes_read: AtomicU64,
        delay_per_read: Duration,
    }
    impl anymount_core::SyncBlobReader for CountingSyncBytes {
        fn read_at(
            &self,
            _ctx: &IoCtx,
            offset: u64,
            dst: &mut [u8],
        ) -> anymount_core::VfsResult<usize> {
            if !self.delay_per_read.is_zero() {
                std::thread::sleep(self.delay_per_read);
            }
            let s = (offset as usize).min(self.data.len());
            let n = dst.len().min(self.data.len() - s);
            dst[..n].copy_from_slice(&self.data[s..s + n]);
            self.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
            Ok(n)
        }
    }

    // Build a 1.5 MiB patterned payload with pseudo-random + compressible spans.
    let mut payload = Vec::with_capacity(1_536 * 1024);
    let mut rng = 0xCAFE_BABE_1234_5678u64;
    for i in 0..(1_536 * 1024) {
        if i % 256 < 64 {
            payload.push(((i / 13) ^ (i % 29)) as u8);
        } else {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            payload.push((rng >> 56) as u8);
        }
    }
    let compressed = deflate_raw(&payload);
    let comp_len = compressed.len() as u64;
    let payload_len = payload.len() as u64;

    // 1. Concurrent frontier singleflight across 4 separate handles jumping straight to EOF.
    let counter = Arc::new(CountingSyncBytes {
        data: compressed.clone(),
        bytes_read: AtomicU64::new(0),
        delay_per_read: Duration::from_millis(2),
    });
    let comp_plan = anymount_core::BlobPlan::from_sync_reader(
        Arc::clone(&counter) as Arc<dyn anymount_core::SyncBlobReader>,
        anymount_core::LogicalRange::exact(0, comp_len),
    );
    let shared_index = anymount_archive::DeflateSeekIndex::new(128 * 1024, 32);
    let tail_off = payload_len - 4096;

    let mut threads = Vec::new();
    for _ in 0..4 {
        let plan = comp_plan.clone();
        let idx = Arc::clone(&shared_index);
        threads.push(std::thread::spawn(move || {
            let fp = make_flate_plan(plan, comp_len, payload_len, Some(idx));
            let mut out = vec![0u8; 4096];
            match BlobExecutor::read_into(&fp, &IoCtx::default(), tail_off, &mut out).unwrap() {
                anymount_core::ReadIntoOut::Filled(n) => {
                    out.truncate(n);
                    out
                }
                anymount_core::ReadIntoOut::Pending(fut) => block_on(fut).unwrap().to_vec(),
            }
        }));
    }
    for t in threads {
        let got = t.join().unwrap();
        assert_eq!(got, &payload[tail_off as usize..]);
    }
    let total_comp_read = counter.bytes_read.load(Ordering::Relaxed);
    assert!(
        shared_index.checkpoint_count() >= 6,
        "expected checkpoints to be populated, got {}",
        shared_index.checkpoint_count()
    );
    // Without singleflight, 4 handles reading tail simultaneously would read ~4x `comp_len`.
    // With singleflight, 1 leader scans 1x and 3 followers jump to the final checkpoint (< 1.8x total).
    assert!(
        total_comp_read < comp_len * 2,
        "expected frontier singleflight to coalesce reads (< {}), got {}",
        comp_len * 2,
        total_comp_read
    );

    // 2. Subsequent random backward & forward seeks on a brand-new handle only read a small window.
    let before_random = counter.bytes_read.load(Ordering::Relaxed);
    let fresh_plan = make_flate_plan(comp_plan, comp_len, payload_len, Some(Arc::clone(&shared_index)));
    for &probe_off in &[payload_len - 8192, 900 * 1024, 300 * 1024, payload_len - 2048] {
        let got = block_on(BlobExecutor::read_owned(
            &fresh_plan,
            &IoCtx::default(),
            probe_off,
            2048,
        ))
        .unwrap();
        assert_eq!(got.as_ref(), &payload[probe_off as usize..probe_off as usize + 2048]);
    }
    let random_read_bytes = counter.bytes_read.load(Ordering::Relaxed) - before_random;
    assert!(
        random_read_bytes < comp_len,
        "4 random seeks should read far less than 1 full stream ({comp_len}), got {random_read_bytes}"
    );
}

#[test]
fn deflate_seek_index_falls_back_to_inflate_copy_on_single_giant_block() {
    fn encode_single_fixed_block(data: &[u8]) -> Vec<u8> {
        fn push_lsb(bits: &mut Vec<u8>, val: u32, count: u8) {
            for i in 0..count {
                bits.push(((val >> i) & 1) as u8);
            }
        }
        fn push_msb(bits: &mut Vec<u8>, val: u32, count: u8) {
            for i in (0..count).rev() {
                bits.push(((val >> i) & 1) as u8);
            }
        }
        let mut bits = Vec::with_capacity(data.len() * 9 + 16);
        push_lsb(&mut bits, 0b011, 3); // BFINAL=1, BTYPE=01 (Fixed Huffman)
        for &b in data {
            if b <= 143 {
                push_msb(&mut bits, 0x30 + b as u32, 8);
            } else {
                push_msb(&mut bits, 0x190 + (b as u32 - 144), 9);
            }
        }
        push_msb(&mut bits, 0, 7); // End-of-block 256
        let mut bytes = vec![0u8; bits.len().div_ceil(8)];
        for (i, bit) in bits.into_iter().enumerate() {
            bytes[i / 8] |= bit << (i % 8);
        }
        bytes
    }

    let payload: Vec<u8> = (0..(512 * 1024))
        .map(|i| ((i * 73 + 19) ^ (i >> 5)) as u8)
        .collect();
    let compressed = encode_single_fixed_block(&payload);
    let comp_len = compressed.len() as u64;
    let payload_len = payload.len() as u64;

    let comp_plan = anymount_core::BlobPlan::from_memory(anymount_core::Bytes::from(compressed));
    let seek_index = anymount_archive::DeflateSeekIndex::new(64 * 1024, 32);
    let flate_plan = make_flate_plan(comp_plan, comp_len, payload_len, Some(Arc::clone(&seek_index)));

    // Jump to tail -> forces `inflateCopy` StateCopy checkpoints since there are 0 block boundaries.
    let tail_off = payload_len - 4096;
    let tail = block_on(BlobExecutor::read_owned(
        &flate_plan,
        &IoCtx::default(),
        tail_off,
        4096,
    ))
    .unwrap();
    assert_eq!(tail.as_ref(), &payload[tail_off as usize..]);
    assert!(
        seek_index.checkpoint_count() >= 3,
        "expected inflateCopy fallback checkpoints, got {}",
        seek_index.checkpoint_count()
    );
    assert!(
        seek_index.has_state_copy_checkpoint(),
        "giant single block should use StateCopy fallback"
    );

    // Backward seek into middle must restore from StateCopy checkpoint accurately.
    for &probe in &[320 * 1024u64, 180 * 1024, 410 * 1024] {
        let got = block_on(BlobExecutor::read_owned(
            &flate_plan,
            &IoCtx::default(),
            probe,
            3000,
        ))
        .unwrap();
        assert_eq!(got.as_ref(), &payload[probe as usize..probe as usize + 3000]);
    }
}

#[test]
fn zip_unpack_populates_shared_seek_index_in_archive_pool_for_large_deflate_entry() {
    // Entry > 4 MiB (MIN_CHECKPOINT_STRIDE) triggers automatic shared seek index; <= 4 MiB skips it.
    let small_payload = vec![0xABu8; 3 * 1024 * 1024];
    let mut payload = vec![0u8; 4_500 * 1024];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8;
    }
    let zip_bytes = build_zip(&[
        ("small.bin", &small_payload, true),
        ("big.bin", &payload, true),
    ]);

    let base = Arc::new(MemFs::new(777));
    let ctx = IoCtx::default();
    let zip_path = VfsPath::parse_posix("big.zip").unwrap();
    base.state()
        .insert_file(zip_path.as_ref(), zip_bytes)
        .unwrap();

    let pool = ArchivePool::new(4 * 1024 * 1024, 32 * 1024 * 1024);
    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let unpack = UnpackNode::from_registry(base as Arc<dyn FsNode>, &reg, Arc::clone(&pool), 808);

    // 3 MiB entry (<= 4 MiB stride) must NOT allocate an empty seek index in `ArchivePool`.
    let (_, small_plan) =
        block_on(unpack.open_read(&ctx, VfsPath::parse_posix("big.zip/small.bin").unwrap().as_ref()))
            .unwrap();
    let tail_small =
        block_on(BlobExecutor::read_owned(&small_plan, &ctx, 3 * 1024 * 1024 - 64, 64)).unwrap();
    assert_eq!(tail_small.as_ref(), &small_payload[3 * 1024 * 1024 - 64..]);
    assert_eq!(pool.decoded().usage().0, 0, "entry <= 4 MiB should not allocate empty seek index");

    let entry_path = VfsPath::parse_posix("big.zip/big.bin").unwrap();

    // Handle 1 reads tail -> builds shared checkpoint index in `ArchivePool`.
    let (meta1, plan1) = block_on(unpack.open_read(&ctx, entry_path.as_ref())).unwrap();
    assert_eq!(meta1.blob_size(), Some(payload.len() as u64));
    let tail_off = payload.len() as u64 - 4096;
    let tail1 =
        block_on(BlobExecutor::read_owned(&plan1, &ctx, tail_off, 4096)).unwrap();
    assert_eq!(tail1.as_ref(), &payload[tail_off as usize..]);

    let (entries, used_bytes) = pool.decoded().usage();
    assert_eq!(entries, 1, "seek index should be tracked in decoded pool");
    assert!(used_bytes >= 32 * 1024, "seek index weight should reflect checkpoint memory, got {used_bytes}");

    // Handle 2 opens the same entry independently and hits the shared seek checkpoint immediately.
    let (_, plan2) = block_on(unpack.open_read(&ctx, entry_path.as_ref())).unwrap();
    let tail2 =
        block_on(BlobExecutor::read_owned(&plan2, &ctx, tail_off, 4096)).unwrap();
    assert_eq!(tail2.as_ref(), &payload[tail_off as usize..]);
    assert!(
        pool.decoded().seek_hits() >= 1,
        "second handle should hit shared seek checkpoint"
    );
}

#[test]
fn deflate_seek_async_follower_cancels_promptly_while_leader_runs() {
    use std::sync::Barrier;

    struct BlockingFirstRead {
        data: Vec<u8>,
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }
    impl anymount_core::SyncBlobReader for BlockingFirstRead {
        fn read_at(
            &self,
            _ctx: &IoCtx,
            offset: u64,
            dst: &mut [u8],
        ) -> anymount_core::VfsResult<usize> {
            if offset == 0 {
                self.entered.wait();
                self.release.wait();
            }
            let s = (offset as usize).min(self.data.len());
            let n = dst.len().min(self.data.len() - s);
            dst[..n].copy_from_slice(&self.data[s..s + n]);
            Ok(n)
        }
    }

    let payload: Vec<u8> = (0..(512 * 1024)).map(|i| (i * 37) as u8).collect();
    let compressed = deflate_raw(&payload);
    let comp_len = compressed.len() as u64;
    let payload_len = payload.len() as u64;

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let upstream = Arc::new(BlockingFirstRead {
        data: compressed,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let comp_plan = anymount_core::BlobPlan::from_sync_reader(
        upstream as Arc<dyn anymount_core::SyncBlobReader>,
        anymount_core::LogicalRange::exact(0, comp_len),
    );
    let seek_index = anymount_archive::DeflateSeekIndex::new(64 * 1024, 16);

    let leader_plan = make_flate_plan(
        comp_plan.clone(),
        comp_len,
        payload_len,
        Some(Arc::clone(&seek_index)),
    );
    let tail_off = payload_len - 1024;
    let leader = std::thread::spawn(move || {
        let mut buf = vec![0u8; 1024];
        let _ = BlobExecutor::read_into(&leader_plan, &IoCtx::default(), tail_off, &mut buf);
    });

    // Wait until leader has claimed frontier leadership and blocked inside its upstream read.
    entered.wait();

    // Follower calls async `read_owned` -> returns Pending (waiting on frontier) without blocking.
    let follower_plan = make_flate_plan(comp_plan, comp_len, payload_len, Some(seek_index));
    let cancel = anymount_core::CancelToken::new();
    let follower_ctx = IoCtx::new(cancel.clone());
    let mut fut = BlobExecutor::read_owned(&follower_plan, &follower_ctx, tail_off, 1024);
    assert!(!fut.is_ready(), "follower should suspend asynchronously while leader runs");

    // Cancel follower -> must resolve immediately to `Cancelled` even while leader is still blocked!
    cancel.cancel();
    let err = block_on(&mut fut).unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::Cancelled);

    // Unblock leader and join cleanly.
    release.wait();
    leader.join().unwrap();
}

#[test]
fn unpack_inherits_case_insensitive_upstream_and_resolves_nested_archives() {
    use anymount_core::{BlobPlan, Capabilities, CaseSemantics, MaybeAsync, NodeMeta, VfsResult};

    #[derive(Debug)]
    struct CaseInsensitiveMemWrapper {
        inner: Arc<MemFs>,
    }

    impl FsNode for CaseInsensitiveMemWrapper {
        fn capabilities(&self) -> Capabilities {
            let mut caps = self.inner.capabilities();
            caps.case_semantics = CaseSemantics::CaseInsensitive;
            caps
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
            self.inner.open_read(ctx, path)
        }

        fn volume_space_hint(
            &self,
            ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            self.inner.volume_space_hint(ctx)
        }
    }

    let inner_zip = build_zip(&[("Mesh/Ship.obj", b"SHIP_MESH_DATA", false)]);
    let outer_zip = build_zip(&[
        ("Movie.Theora.dll", b"THEORA_DLL", false),
        ("res/Default/set.ini", b"[cfg]\nmode=1\n", false),
        ("Model.zip", &inner_zip, false),
        ("Readme.txt", b"UPPER_README", false),
        ("readme.txt", b"LOWER_README", false),
    ]);

    let mem = Arc::new(MemFs::new(720));
    mem.state()
        .insert_file(VfsPath::parse_posix("/outer.zip").unwrap().as_ref(), outer_zip)
        .unwrap();

    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let ctx = IoCtx::default();

    // 1. CaseSensitive upstream (MemFs directly): archive interior stays strictly case-sensitive.
    let cs_unpack = UnpackNode::from_registry(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        &reg,
        ArchivePool::new(4 * 1024 * 1024, 1024 * 1024),
        721,
    );
    assert_eq!(
        cs_unpack.capabilities().case_semantics,
        CaseSemantics::CaseSensitive
    );
    let err = block_on(
        cs_unpack.lookup(&ctx, VfsPath::parse_posix("/outer.zip/Movie.Theora.DLL").unwrap().as_ref()),
    )
    .unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::NotFound);

    // 2. CaseInsensitive upstream (Windows local semantics): UnpackNode inherits CaseInsensitive
    //    and honors it inside ArchiveTree & recursive nested archives.
    let ci_upstream: Arc<dyn FsNode> = Arc::new(CaseInsensitiveMemWrapper { inner: mem });
    let ci_unpack = UnpackNode::from_registry(
        ci_upstream,
        &reg,
        ArchivePool::new(4 * 1024 * 1024, 1024 * 1024),
        722,
    );
    assert_eq!(
        ci_unpack.capabilities().case_semantics,
        CaseSemantics::CaseInsensitive
    );

    block_on(async {
        // Exact vs case-mismatched file lookup share canonical_name & NodeKey.
        let exact_dll = ci_unpack
            .lookup(&ctx, VfsPath::parse_posix("/outer.zip/Movie.Theora.dll").unwrap().as_ref())
            .await
            .unwrap();
        let wrong_dll = ci_unpack
            .lookup(&ctx, VfsPath::parse_posix("/outer.zip/Movie.Theora.DLL").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(wrong_dll.canonical_name.as_ref(), "Movie.Theora.dll");
        assert_eq!(wrong_dll.key, exact_dll.key);

        let (open_meta, plan) = ci_unpack
            .open_read(&ctx, VfsPath::parse_posix("/outer.zip/MOVIE.THEORA.DLL").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(open_meta.key, exact_dll.key);
        let bytes = BlobExecutor::read_owned(&plan, &ctx, 0, 64).await.unwrap();
        assert_eq!(&bytes[..], b"THEORA_DLL");

        // Directory lookup & list with mismatched case return canonical names & keys without panic.
        let exact_dir = ci_unpack
            .lookup(&ctx, VfsPath::parse_posix("/outer.zip/res/Default").unwrap().as_ref())
            .await
            .unwrap();
        let wrong_dir = ci_unpack
            .lookup(&ctx, VfsPath::parse_posix("/outer.zip/RES/DEFAULT").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(wrong_dir.canonical_name.as_ref(), "Default");
        assert_eq!(wrong_dir.key, exact_dir.key);

        let listed = ci_unpack
            .list(&ctx, VfsPath::parse_posix("/outer.zip/RES/default").unwrap().as_ref(), None)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].canonical_name.as_ref(), "set.ini");

        let exact_ini = ci_unpack
            .lookup(&ctx, VfsPath::parse_posix("/outer.zip/res/Default/set.ini").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(listed[0].key, exact_ini.key);

        // Recursive nested archive lookup/list/open with mismatched case on both archive & inner path.
        let exact_nested = ci_unpack
            .lookup(
                &ctx,
                VfsPath::parse_posix("/outer.zip/Model.zip/Mesh/Ship.obj").unwrap().as_ref(),
            )
            .await
            .unwrap();
        let (nested_meta, nested_plan) = ci_unpack
            .open_read(
                &ctx,
                VfsPath::parse_posix("/outer.zip/model.zip/mesh/SHIP.OBJ").unwrap().as_ref(),
            )
            .await
            .unwrap();
        assert_eq!(nested_meta.canonical_name.as_ref(), "Ship.obj");
        assert_eq!(nested_meta.key, exact_nested.key);
        let nested_bytes = BlobExecutor::read_owned(&nested_plan, &ctx, 0, 64).await.unwrap();
        assert_eq!(&nested_bytes[..], b"SHIP_MESH_DATA");

        let nested_root_list = ci_unpack
            .list(&ctx, VfsPath::parse_posix("/outer.zip/MODEL.ZIP").unwrap().as_ref(), None)
            .await
            .unwrap();
        assert_eq!(nested_root_list.len(), 1);
        assert_eq!(nested_root_list[0].canonical_name.as_ref(), "Mesh");

        // Case-colliding siblings inside a Linux archive: exact hits each, mismatched is deterministic.
        let (_, upper_plan) = ci_unpack
            .open_read(&ctx, VfsPath::parse_posix("/outer.zip/Readme.txt").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&upper_plan, &ctx, 0, 64).await.unwrap()[..],
            b"UPPER_README"
        );
        let (_, lower_plan) = ci_unpack
            .open_read(&ctx, VfsPath::parse_posix("/outer.zip/readme.txt").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&lower_plan, &ctx, 0, 64).await.unwrap()[..],
            b"LOWER_README"
        );
        let (folded_meta, folded_plan) = ci_unpack
            .open_read(&ctx, VfsPath::parse_posix("/outer.zip/README.TXT").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(folded_meta.canonical_name.as_ref(), "Readme.txt");
        assert_eq!(
            &BlobExecutor::read_owned(&folded_plan, &ctx, 0, 64).await.unwrap()[..],
            b"UPPER_README"
        );
    });
}

#[test]
fn unpack_hot_toc_lookup_and_list_skip_upstream_open_read() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anymount_core::{BlobPlan, Capabilities, MaybeAsync, NodeMeta, VfsResult};

    #[derive(Debug)]
    struct CountingUpstream {
        inner: Arc<MemFs>,
        lookup_calls: Arc<AtomicUsize>,
        open_read_calls: Arc<AtomicUsize>,
    }

    impl FsNode for CountingUpstream {
        fn capabilities(&self) -> Capabilities {
            self.inner.capabilities()
        }
        fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            self.lookup_calls.fetch_add(1, Ordering::SeqCst);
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
            self.open_read_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.open_read(ctx, path)
        }
        fn volume_space_hint(
            &self,
            ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            self.inner.volume_space_hint(ctx)
        }
    }

    let zip_bytes = build_zip(&[
        ("dir/a.txt", b"AAA", false),
        ("dir/b.txt", b"BBB", false),
    ]);
    let mem = Arc::new(MemFs::new(730));
    mem.state()
        .insert_file(VfsPath::parse_posix("/pack.zip").unwrap().as_ref(), zip_bytes)
        .unwrap();

    let lookup_calls = Arc::new(AtomicUsize::new(0));
    let open_read_calls = Arc::new(AtomicUsize::new(0));
    let upstream: Arc<dyn FsNode> = Arc::new(CountingUpstream {
        inner: mem,
        lookup_calls: Arc::clone(&lookup_calls),
        open_read_calls: Arc::clone(&open_read_calls),
    });

    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let pool = ArchivePool::new(4 * 1024 * 1024, 1024 * 1024);
    let unpack = UnpackNode::from_registry(upstream, &reg, Arc::clone(&pool), 731);
    let ctx = IoCtx::default();

    block_on(async {
        // 1. Cold lookup inside archive misses TOC once and opens upstream once to parse TOC.
        let m1 = unpack
            .lookup(&ctx, VfsPath::parse_posix("/pack.zip/dir/a.txt").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(m1.canonical_name.as_ref(), "a.txt");
        assert_eq!(open_read_calls.load(Ordering::SeqCst), 1);
        assert_eq!(pool.toc_misses(), 1);

        // 2. Subsequent lookups and lists against the hot TOC must NOT call upstream.open_read!
        let m2 = unpack
            .lookup(&ctx, VfsPath::parse_posix("/pack.zip/dir/b.txt").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(m2.canonical_name.as_ref(), "b.txt");
        let entries = unpack
            .list(&ctx, VfsPath::parse_posix("/pack.zip/dir").unwrap().as_ref(), None)
            .await
            .unwrap();
        assert_eq!(entries.len(), 2);
        let root_entries = unpack
            .list(&ctx, VfsPath::parse_posix("/pack.zip").unwrap().as_ref(), None)
            .await
            .unwrap();
        assert_eq!(root_entries.len(), 1);

        assert_eq!(
            open_read_calls.load(Ordering::SeqCst),
            1,
            "hot TOC lookup/list must validate via upstream.lookup without calling open_read"
        );
        assert_eq!(pool.toc_misses(), 1);
        assert_eq!(pool.toc_hits(), 3);
        assert!(lookup_calls.load(Ordering::SeqCst) >= 4);

        // 3. Actual file open_read inside the archive still opens upstream once for the BlobPlan.
        let (_, plan) = unpack
            .open_read(&ctx, VfsPath::parse_posix("/pack.zip/dir/a.txt").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(open_read_calls.load(Ordering::SeqCst), 2);
        let data = BlobExecutor::read_owned(&plan, &ctx, 0, 16).await.unwrap();
        assert_eq!(&data[..], b"AAA");
    });
}

#[test]
fn unpack_passes_through_real_dir_matching_archive_suffix_and_handles_missing_archive_open() {
    let inner_zip = build_zip(&[("song.txt", b"NESTED_ZIP_OK", false)]);
    let mem = Arc::new(MemFs::new(740));
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/backup.zip/readme.txt").unwrap().as_ref(),
            b"REAL_DIR_FILE".to_vec(),
        )
        .unwrap();
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/backup.zip/inner.zip").unwrap().as_ref(),
            inner_zip,
        )
        .unwrap();

    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let unpack = UnpackNode::from_registry(
        mem as Arc<dyn FsNode>,
        &reg,
        ArchivePool::new(4 * 1024 * 1024, 1024 * 1024),
        741,
    );
    let ctx = IoCtx::default();

    block_on(async {
        // Real directory named `backup.zip` must remain browsable and readable!
        let dir_meta = unpack
            .lookup(&ctx, VfsPath::parse_posix("/backup.zip").unwrap().as_ref())
            .await
            .unwrap();
        assert!(dir_meta.is_dir());

        let entries = unpack
            .list(&ctx, VfsPath::parse_posix("/backup.zip").unwrap().as_ref(), None)
            .await
            .unwrap();
        let mut names: Vec<(&str, bool)> = entries
            .iter()
            .map(|m| (m.canonical_name.as_ref(), m.is_dir()))
            .collect();
        names.sort_unstable();
        assert_eq!(names, vec![("inner.zip", true), ("readme.txt", false)]);

        let (_, plain_plan) = unpack
            .open_read(&ctx, VfsPath::parse_posix("/backup.zip/readme.txt").unwrap().as_ref())
            .await
            .unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&plain_plan, &ctx, 0, 32).await.unwrap()[..],
            b"REAL_DIR_FILE"
        );

        // A real archive inside the real directory named `backup.zip` still unpacks!
        let (_, nested_plan) = unpack
            .open_read(
                &ctx,
                VfsPath::parse_posix("/backup.zip/inner.zip/song.txt").unwrap().as_ref(),
            )
            .await
            .unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&nested_plan, &ctx, 0, 32).await.unwrap()[..],
            b"NESTED_ZIP_OK"
        );

        // Opening a non-existent `.zip` path must return `NotFound`, NOT `IsADirectory`!
        assert_eq!(
            unpack
                .open_read(&ctx, VfsPath::parse_posix("/missing.zip").unwrap().as_ref())
                .await
                .unwrap_err()
                .kind(),
            VfsErrorKind::NotFound
        );
    });
}
