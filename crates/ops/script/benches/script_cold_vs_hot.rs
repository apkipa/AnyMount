use std::hint::black_box;
use std::sync::Arc;
use std::time::Duration;

use anymount_archive::{ArchivePool, UnpackNode};
use anymount_core::{BlobExecutor, FsNode, IoCtx, ReadIntoOut, VfsPath, VfsPathRef};
use anymount_op_script::ScriptFormat;
use anymount_source_memfs::MemFs;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use rhai::{Blob, Engine, Scope};

const PAYLOAD_SIZE: usize = 32 * 1024; // 32 KiB (L1-resident)
const KEY_1: [u8; 4] = [0xDE, 0xAD, 0xBE, 0xEF];

/// Builds a tiny custom `.mypak` container with an XOR-obfuscated 32 KiB entry.
fn build_mypak(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(b"MPAK");
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ KEY_1[i & 3]);
    }
    out
}

fn bench_rhai_per_byte_vs_quickbms_native_hot_path(c: &mut Criterion) {
    let plain: Vec<u8> = (0..PAYLOAD_SIZE)
        .map(|i| ((i * 73 + 19) & 0xFF) as u8)
        .collect();
    let pak_bytes = build_mypak(&plain);

    // 1. Setup QuickBMS-model ScriptFormat + UnpackNode: Rhai runs ONCE on cold TOC, hot path is native BlobPlan!
    let mem = Arc::new(MemFs::new(1));
    mem.state()
        .insert_file(VfsPath::parse_posix("/demo.mypak").unwrap().as_ref(), pak_bytes)
        .unwrap();
    let script = r#"
        r.assert_magic("MPAK");
        let n = r.u32_le();
        emit_xor_slice("data.bin", 8, n, "DEADBEEF");
    "#;
    let format = Arc::new(ScriptFormat::try_new("script", ".mypak", script).unwrap());
    let node = UnpackNode::new(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        vec![Arc::clone(&format) as Arc<dyn anymount_archive::ArchiveFormat>],
        ArchivePool::new(4 * 1024 * 1024, 0),
        10,
    );
    let ctx = IoCtx::default();
    let (_, hot_plan) = futures_lite::future::block_on(
        node.open_read(&ctx, VfsPathRef::from_canonical("demo.mypak/data.bin").unwrap()),
    )
    .unwrap();

    // Verify native hot path produces exact plaintext
    let mut dst = vec![0u8; PAYLOAD_SIZE];
    assert!(matches!(
        BlobExecutor::read_into(&hot_plan, &ctx, 0, &mut dst).unwrap(),
        ReadIntoOut::Filled(PAYLOAD_SIZE)
    ));
    assert_eq!(dst, plain);

    // 2. Setup Rhai per-byte XOR loop over a 4 KiB and 32 KiB Blob (to measure real interpreter cliff!)
    let mut engine = Engine::new();
    engine.set_max_operations(0);
    let ast_per_byte = engine
        .compile(
            r#"
            let k0 = 0xDE; let k1 = 0xAD; let k2 = 0xBE; let k3 = 0xEF;
            let n = buf.len();
            let i = 0;
            while i < n {
                let m = i & 3;
                let k = if m == 0 { k0 } else if m == 1 { k1 } else if m == 2 { k2 } else { k3 };
                buf[i] = buf[i] ^ k;
                i += 1;
            }
            buf
        "#,
        )
        .unwrap();

    let mut group = c.benchmark_group("script_rhai_vs_native_hotpath");
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_millis(1500));

    // a) Native QuickBMS hot-path (BlobPlan + XorRepeatingKeyKernel, 32 KiB)
    group.throughput(Throughput::Bytes(PAYLOAD_SIZE as u64));
    group.bench_with_input(
        BenchmarkId::new("native_blobplan_xor", "32KiB"),
        &PAYLOAD_SIZE,
        |b, _| {
            b.iter(|| {
                let r = BlobExecutor::read_into(&hot_plan, &ctx, 0, black_box(&mut dst)).unwrap();
                black_box(r);
            });
        },
    );

    // b) Cold-path TOC execution (cache-bypassed fresh pool each iter, runs Rhai ONCE per archive!)
    group.throughput(Throughput::Elements(1));
    group.bench_function("cold_path_rhai_toc_parse_once", |b| {
        b.iter(|| {
            let fresh_node = UnpackNode::new(
                Arc::clone(&mem) as Arc<dyn FsNode>,
                vec![Arc::clone(&format) as Arc<dyn anymount_archive::ArchiveFormat>],
                ArchivePool::new(0, 0),
                11,
            );
            let list = futures_lite::future::block_on(
                fresh_node.list(&ctx, VfsPathRef::from_canonical("demo.mypak").unwrap(), None),
            )
            .unwrap();
            black_box(list);
        });
    });

    // c) Interpreted Rhai per-byte XOR loop on 4 KiB & 32 KiB (proves why hot-path needs native/Wasm!)
    for &(label, size) in &[("4KiB", 4 * 1024usize), ("32KiB", PAYLOAD_SIZE)] {
        group.throughput(Throughput::Bytes(size as u64));
        let seed_blob: Blob = plain[..size].to_vec();
        group.bench_with_input(
            BenchmarkId::new("rhai_interpreted_per_byte_xor", label),
            &size,
            |b, _| {
                b.iter(|| {
                    let mut scope = Scope::new();
                    scope.push("buf", seed_blob.clone());
                    let out: Blob = engine.eval_ast_with_scope(&mut scope, &ast_per_byte).unwrap();
                    black_box(out);
                });
            },
        );
    }

    group.finish();
}

criterion_group!(benches, bench_rhai_per_byte_vs_quickbms_native_hot_path);
criterion_main!(benches);
