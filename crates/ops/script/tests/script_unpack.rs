use std::io::Write;
use std::sync::Arc;

use anymount_archive::{ArchivePool, ArchiveRegistry, UnpackNode};
use anymount_core::{
    BlobExecutor, CancelToken, FsNode, IoCtx, SinkExecModel, VfsErrorKind, VfsPath, VfsPathRef,
};
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};
use anymount_op_script::{DuplicateEntryPolicy, ScriptFormat};
use anymount_ops::XorNode;
use anymount_source_memfs::{MemFs, MemFsState};
use flate2::Compression;
use flate2::write::{DeflateEncoder, ZlibEncoder};

fn raw_deflate(data: &[u8]) -> Vec<u8> {
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn xor_data(data: &[u8], key: &[u8]) -> Vec<u8> {
    data.iter()
        .enumerate()
        .map(|(i, &b)| b ^ key[i % key.len()])
        .collect()
}

/// Builds a realistic proprietary `PAK1` archive featuring:
/// - Header: `"PAK1"` + `toc_offset: u32 LE` + `toc_zsize: u32 LE`
/// - Payloads: raw slice, XOR-encrypted slice, XOR-wrapped raw-DEFLATE, ZLIB, CP932 0x5C entry,
///   and a 2-part chunked payload for `emit_extents`.
/// - Encrypted + ZLIB-compressed TOC at EOF (decoded in Rhai via `mem_reader`!).
fn build_proprietary_pak1() -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"PAK1");
    buf.extend_from_slice(&0u32.to_le_bytes()); // placeholder toc_offset
    buf.extend_from_slice(&0u32.to_le_bytes()); // placeholder toc_zsize

    // 1. Plain raw slice
    let raw_off = buf.len() as u32;
    let raw_payload = b"HELLO_FROM_ZERO_COPY_SCRIPT_SLICE";
    buf.extend_from_slice(raw_payload);

    // 2. XOR-encrypted raw slice (double-XORed: outer script key DEADBEEF + downstream XorNode 01020304)
    let xor_off = buf.len() as u32;
    let xor_plain = b"SCRIPT_XOR_FOLDED_WITH_DOWNSTREAM_NODE!";
    let xor_step1 = xor_data(xor_plain, &[0x01, 0x02, 0x03, 0x04]);
    let xor_cipher = xor_data(&xor_step1, &[0xDE, 0xAD, 0xBE, 0xEF]);
    buf.extend_from_slice(&xor_cipher);

    // 3. Raw DEFLATE compressed THEN XOR-encrypted with CAFE (proves plan_slice().xor_hex().deflate())
    let xdef_off = buf.len() as u32;
    let xdef_plain = b"COMPRESSED_THEN_XORED_COMPOSABLE_PLAN_".repeat(16);
    let xdef_cipher = xor_data(&raw_deflate(&xdef_plain), &[0xCA, 0xFE]);
    buf.extend_from_slice(&xdef_cipher);

    // 4. ZLIB compressed
    let zlib_off = buf.len() as u32;
    let zlib_plain = b"NATIVE_ZLIB_RS_SIMD_DECOMPRESSED_ENTRY_".repeat(12);
    let zlib_comp = zlib_compress(&zlib_plain);
    buf.extend_from_slice(&zlib_comp);

    // 5. CP932 0x5C dame-moji filename entry (`Pop Rabbits/表紙.png`, `表` = 0x95 0x5C!)
    let jp_off = buf.len() as u32;
    let jp_payload = b"CP932_SCRIPT_COVER_OK";
    buf.extend_from_slice(jp_payload);

    // 6. Multi-chunk extent parts: part A (raw) + sparse 8 zero bytes + part B (zlib)
    let ext_a_off = buf.len() as u32;
    let ext_a = b"EXTENT_HEAD_";
    buf.extend_from_slice(ext_a);
    buf.extend_from_slice(b"PADDING_GARBAGE_BETWEEN_CHUNKS");
    let ext_b_off = buf.len() as u32;
    let ext_b_plain = b"_EXTENT_TAIL_ZLIB";
    let ext_b_comp = zlib_compress(ext_b_plain);
    buf.extend_from_slice(&ext_b_comp);

    // Build binary TOC (to be ZLIB-compressed + XOR-encrypted with A55A -> QuickBMS MEMORY_FILE!)
    // Record layout:
    //   name_len: u16 LE | name_bytes (legacy/UTF-8) | kind: u8 | off: u32 LE | zsize: u32 LE | size: u32 LE
    // kind: 0 = raw, 1 = xor(DEADBEEF), 2 = xor(CAFE)+deflate, 3 = zlib
    let mut toc_plain = Vec::new();
    let records: &[(&[u8], u8, u32, u32, u32)] = &[
        (b"data/raw.txt", 0, raw_off, raw_payload.len() as u32, raw_payload.len() as u32),
        (b"data/secret.bin", 1, xor_off, xor_cipher.len() as u32, xor_plain.len() as u32),
        (b"docs/xdef.txt", 2, xdef_off, xdef_cipher.len() as u32, xdef_plain.len() as u32),
        (b"assets/zlib.txt", 3, zlib_off, zlib_comp.len() as u32, zlib_plain.len() as u32),
        (b"Pop Rabbits/\x95\\\x8e\x86.png", 0, jp_off, jp_payload.len() as u32, jp_payload.len() as u32),
    ];
    toc_plain.extend_from_slice(&(records.len() as u32).to_le_bytes());
    for &(name, kind, off, zsize, size) in records {
        toc_plain.extend_from_slice(&(name.len() as u16).to_le_bytes());
        toc_plain.extend_from_slice(name);
        toc_plain.push(kind);
        toc_plain.extend_from_slice(&off.to_le_bytes());
        toc_plain.extend_from_slice(&zsize.to_le_bytes());
        toc_plain.extend_from_slice(&size.to_le_bytes());
    }
    // Also append chunk metadata for stitched extent file:
    toc_plain.extend_from_slice(&ext_a_off.to_le_bytes());
    toc_plain.extend_from_slice(&(ext_a.len() as u32).to_le_bytes());
    toc_plain.extend_from_slice(&ext_b_off.to_le_bytes());
    toc_plain.extend_from_slice(&(ext_b_comp.len() as u32).to_le_bytes());
    toc_plain.extend_from_slice(&(ext_b_plain.len() as u32).to_le_bytes());

    let toc_enc = xor_data(&zlib_compress(&toc_plain), &[0xA5, 0x5A]);
    let toc_offset = buf.len() as u32;
    let toc_zsize = toc_enc.len() as u32;
    buf.extend_from_slice(&toc_enc);

    // Patch header offsets
    buf[4..8].copy_from_slice(&toc_offset.to_le_bytes());
    buf[8..12].copy_from_slice(&toc_zsize.to_le_bytes());
    buf
}

const PAK1_SCRIPT: &str = r#"
r.assert_magic("PAK1");
let toc_off = r.u32_le();
let toc_zsize = r.u32_le();

// QuickBMS MEMORY_FILE pattern: decrypt + decompress TOC into in-memory BinaryReader!
r.seek(toc_off);
let toc_bytes = zlib_bytes(xor_bytes(r.bytes(toc_zsize), "A55A"));
let t = mem_reader(toc_bytes);

let count = t.u32_le();
let raw_records = [];
let non_ascii_names = [];

for i in 0..count {
    let nlen = t.u16_le();
    let nbytes = t.bytes(nlen);
    let kind = t.u8();
    let off = t.u32_le();
    let zsize = t.u32_le();
    let size = t.u32_le();
    raw_records.push([nbytes, kind, off, zsize, size]);
    non_ascii_names.push(nbytes);
}

// Auto-detect legacy filename encoding across the archive via AnyMount's CrossEntropyDetector!
let detected_cp = detect_encoding(non_ascii_names);

for rec in raw_records {
    let name = decode_bytes(rec[0], detected_cp);
    let kind = rec[1];
    let off = rec[2];
    let zsize = rec[3];
    let size = rec[4];
    if kind == 0 {
        emit_slice(name, off, size);
    } else if kind == 1 {
        emit_xor_slice(name, off, size, "DEADBEEF");
    } else if kind == 2 {
        emit(name, plan_slice(off, zsize).xor_hex("CAFE").deflate(size));
    } else if kind == 3 {
        emit_zlib(name, off, zsize, size);
    }
}

// Stitched multi-chunk extent file with sparse zero hole (QuickBMS append + sparse)!
let ea_off = t.u32_le();
let ea_len = t.u32_le();
let eb_off = t.u32_le();
let eb_zsize = t.u32_le();
let eb_size = t.u32_le();
emit_extents("chunks/stitched.dat", [
    plan_slice(ea_off, ea_len),
    plan_sparse(8),
    plan_zlib(eb_off, eb_zsize, eb_size),
]);

// Synthesized in-memory manifest file!
emit_memory("meta/info.txt", ("cp=" + detected_cp + ",name=" + archive_name).to_blob());
"#;

#[test]
fn unpacks_proprietary_pak1_with_memory_file_cp932_composable_plans_and_extents() {
    let ctx = IoCtx::default();
    let mem = Arc::new(MemFs::new(100));
    mem.state()
        .insert_file(
            VfsPath::parse_posix("/game.mypak").unwrap().as_ref(),
            build_proprietary_pak1(),
        )
        .unwrap();

    let toc_pool = ArchivePool::new(4 * 1024 * 1024, 0);
    let reg = ArchiveRegistry::new().with_format(
        ScriptFormat::try_new("script", ".mypak", PAK1_SCRIPT).expect("compile PAK1 script"),
    );
    let script_node = Arc::new(
        UnpackNode::from_registry(Arc::clone(&mem) as Arc<dyn FsNode>, &reg, toc_pool, 101)
            .with_duplicate_policy(DuplicateEntryPolicy::LastWins),
    );

    // Chain a downstream XorNode for `.bin` files to prove algebraic kernel folding with script-emitted XOR!
    let final_node = XorNode::try_new(
        script_node,
        Arc::from(&[0x01u8, 0x02, 0x03, 0x04][..]),
        102,
        Some(Arc::from(".bin")),
        false,
    )
    .unwrap();

    // 1. Root listing stays lazy and presents `game.mypak` as a directory
    let root_items = futures_lite::future::block_on(final_node.list(&ctx, VfsPathRef::ROOT, None))
        .unwrap();
    assert_eq!(root_items.len(), 1);
    assert!(root_items[0].is_dir());

    // 2. Zero-copy raw slice
    let (_, raw_plan) = futures_lite::future::block_on(
        final_node.open_read(&ctx, VfsPath::parse_posix("/game.mypak/data/raw.txt").unwrap().as_ref()),
    )
    .unwrap();
    assert_eq!(raw_plan.kernel_count(), 0);
    assert_eq!(
        &futures_lite::future::block_on(BlobExecutor::read_owned(&raw_plan, &ctx, 0, 128)).unwrap()[..],
        b"HELLO_FROM_ZERO_COPY_SCRIPT_SLICE"
    );

    // 3. Script XOR + downstream XorNode compose cleanly in-place via KernelChain!
    let (_, xor_plan) = futures_lite::future::block_on(
        final_node.open_read(&ctx, VfsPath::parse_posix("/game.mypak/data/secret.bin").unwrap().as_ref()),
    )
    .unwrap();
    assert_eq!(xor_plan.kernel_count(), 2);
    assert_eq!(
        &futures_lite::future::block_on(BlobExecutor::read_owned(&xor_plan, &ctx, 0, 128)).unwrap()[..],
        b"SCRIPT_XOR_FOLDED_WITH_DOWNSTREAM_NODE!"
    );

    // 4. Composable plan_slice().xor_hex().deflate()
    let (_, xdef_plan) = futures_lite::future::block_on(
        final_node.open_read(&ctx, VfsPath::parse_posix("/game.mypak/docs/xdef.txt").unwrap().as_ref()),
    )
    .unwrap();
    assert_eq!(
        futures_lite::future::block_on(BlobExecutor::read_owned(&xdef_plan, &ctx, 0, 4096)).unwrap(),
        b"COMPRESSED_THEN_XORED_COMPOSABLE_PLAN_".repeat(16)
    );

    // 5. Native ZLIB
    let (_, zlib_plan) = futures_lite::future::block_on(
        final_node.open_read(&ctx, VfsPath::parse_posix("/game.mypak/assets/zlib.txt").unwrap().as_ref()),
    )
    .unwrap();
    assert_eq!(
        futures_lite::future::block_on(BlobExecutor::read_owned(&zlib_plan, &ctx, 0, 4096)).unwrap(),
        b"NATIVE_ZLIB_RS_SIMD_DECOMPRESSED_ENTRY_".repeat(12)
    );

    // 6. CP932 0x5C dame-moji filename auto-detected via CrossEntropyDetector!
    let (_, jp_plan) = futures_lite::future::block_on(final_node.open_read(
        &ctx,
        VfsPath::parse_posix("/game.mypak/Pop Rabbits/表紙.png")
            .unwrap()
            .as_ref(),
    ))
    .unwrap();
    assert_eq!(
        &futures_lite::future::block_on(BlobExecutor::read_owned(&jp_plan, &ctx, 0, 64)).unwrap()[..],
        b"CP932_SCRIPT_COVER_OK"
    );

    // 7. Multi-chunk extent file (raw + 8 zero sparse bytes + zlib!) with random-access seek!
    let (_, ext_plan) = futures_lite::future::block_on(final_node.open_read(
        &ctx,
        VfsPath::parse_posix("/game.mypak/chunks/stitched.dat")
            .unwrap()
            .as_ref(),
    ))
    .unwrap();
    let mut expected_ext = Vec::new();
    expected_ext.extend_from_slice(b"EXTENT_HEAD_");
    expected_ext.extend_from_slice(&[0u8; 8]);
    expected_ext.extend_from_slice(b"_EXTENT_TAIL_ZLIB");
    assert_eq!(
        futures_lite::future::block_on(BlobExecutor::read_owned(&ext_plan, &ctx, 0, 256)).unwrap(),
        expected_ext
    );
    // Random-access read spanning sparse hole into ZLIB tail:
    assert_eq!(
        futures_lite::future::block_on(BlobExecutor::read_owned(&ext_plan, &ctx, 16, 12)).unwrap(),
        &expected_ext[16..28]
    );

    // 8. Synthesized MEMORY_FILE entry
    let (_, mem_plan) = futures_lite::future::block_on(
        final_node.open_read(&ctx, VfsPath::parse_posix("/game.mypak/meta/info.txt").unwrap().as_ref()),
    )
    .unwrap();
    let info_bytes =
        futures_lite::future::block_on(BlobExecutor::read_owned(&mem_plan, &ctx, 0, 128)).unwrap();
    assert_eq!(std::str::from_utf8(&info_bytes).unwrap(), "cp=cp932,name=game.mypak");
}

#[test]
fn graph_dsl_compiles_inline_unpack_script_and_enforces_sandbox() {
    let mut factories = GraphRegistry::new();
    anymount_source_memfs::register(&mut factories);
    anymount_op_script::register(&mut factories);

    let toml = r#"
version = 1

[nodes.src]
type = "memfs"

[nodes.unpacked]
type = "unpack_script"
input = "src"
suffix = ".binpak"
max_ops = 5000
script = """
r.assert_magic("MINI");
let n = r.u32_le();
emit_slice("hello.txt", 8, n);
"""
"#;
    let graph = LogicalGraph::from_toml_str(toml, &factories).expect("valid TOML script graph");
    let state = StatefulRegistry::new();
    let root = graph
        .compile_node("unpacked", SinkExecModel::SyncThreadPool, &factories, &state)
        .unwrap();

    // Populate MemFs through its shared MemFsState in StatefulRegistry!
    let mem_state: Arc<MemFsState> = state.get_or_init_arc("src", || {
        panic!("MemFsState should already be registered in StatefulRegistry")
    });
    let mut pak = b"MINI".to_vec();
    pak.extend_from_slice(&5u32.to_le_bytes());
    pak.extend_from_slice(b"WORLD");
    mem_state
        .insert_file(VfsPath::parse_posix("/a.binpak").unwrap().as_ref(), pak)
        .unwrap();
    mem_state
        .insert_file(
            VfsPath::parse_posix("/plain.txt").unwrap().as_ref(),
            b"passthrough".to_vec(),
        )
        .unwrap();

    let ctx = IoCtx::default();
    let (_, plan) = futures_lite::future::block_on(
        root.open_read(&ctx, VfsPath::parse_posix("/a.binpak/hello.txt").unwrap().as_ref()),
    )
    .unwrap();
    assert_eq!(
        &futures_lite::future::block_on(BlobExecutor::read_owned(&plan, &ctx, 0, 32)).unwrap()[..],
        b"WORLD"
    );

    // Passthrough files must derive their NodeKey with UnpackNode's scope_tag!
    let raw_mem = MemFs::from_state(Arc::clone(&mem_state));
    let raw_meta = futures_lite::future::block_on(
        raw_mem.lookup(&ctx, VfsPath::parse_posix("/plain.txt").unwrap().as_ref()),
    )
    .unwrap();
    let pass_meta = futures_lite::future::block_on(
        root.lookup(&ctx, VfsPath::parse_posix("/plain.txt").unwrap().as_ref()),
    )
    .unwrap();
    assert_ne!(
        raw_meta.key, pass_meta.key,
        "unpack_script passthrough lookup must derive scope_tag"
    );

    let make_script_node = |src: &str, max_ops: Option<u64>, tag: u64| {
        let mut fmt = ScriptFormat::try_new("script", ".binpak", src).unwrap();
        if let Some(limit) = max_ops {
            fmt = fmt.with_max_ops(limit);
        }
        UnpackNode::new(
            Arc::new(MemFs::from_state(Arc::clone(&mem_state))) as Arc<dyn FsNode>,
            vec![Arc::new(fmt)],
            ArchivePool::new(64 * 1024, 0),
            tag,
        )
    };

    // Sandbox test 1: Zip Slip rejection
    let zip_slip_node = make_script_node(r#"emit_slice("../../evil.txt", 0, 4);"#, None, 201);
    let err = futures_lite::future::block_on(
        zip_slip_node.list(&ctx, VfsPath::parse_posix("/a.binpak").unwrap().as_ref(), None),
    )
    .unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::CorruptArchive);

    // Sandbox test 2: Out-of-bounds slice rejection
    let oob_node = make_script_node(r#"emit_slice("oob.bin", 99999, 10);"#, None, 202);
    let err = futures_lite::future::block_on(
        oob_node.list(&ctx, VfsPath::parse_posix("/a.binpak").unwrap().as_ref(), None),
    )
    .unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::CorruptArchive);

    // Sandbox test 3: Infinite loop halted cleanly by max_ops!
    let inf_node = make_script_node(r#"loop { }"#, Some(2_000), 203);
    let err = futures_lite::future::block_on(
        inf_node.list(&ctx, VfsPath::parse_posix("/a.binpak").unwrap().as_ref(), None),
    )
    .unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::CorruptArchive);

    // Sandbox test 4: Pre-cancelled IoCtx returns Cancelled immediately!
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancelled_ctx = IoCtx::new(cancel);
    let err = futures_lite::future::block_on(
        inf_node.list(
            &cancelled_ctx,
            VfsPath::parse_posix("/a.binpak").unwrap().as_ref(),
            None,
        ),
    )
    .unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::Cancelled);
}
