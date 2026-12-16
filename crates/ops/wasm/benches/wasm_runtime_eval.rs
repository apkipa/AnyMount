//! Reproducible benchmark comparing native Rust `cridecoder` (x86-64 AVX2/SSE2) against
//! `anymount-op-wasm`'s active WASM backend (`backend-wasmtime` Cranelift JIT + Epoch or
//! optional `backend-wasmi` interpreter + Fuel) across scalar vs `+simd128,+bulk-memory` builds
//! of `plugins/hca-wav`.
//!
//! Run default (`wasmtime` Cranelift JIT + Epoch):
//! ```bash
//! cargo bench -p anymount-op-wasm --bench wasm_runtime_eval
//! ```
//! Run optional (`wasmi` interpreter + Fuel):
//! ```bash
//! cargo bench -p anymount-op-wasm --no-default-features --features "graph,backend-wasmi" --bench wasm_runtime_eval
//! ```

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use anymount_core::{BlobExecutor, FsNode, IoCtx, VfsPathRef};
use anymount_op_wasm::{
    ACTIVE_WASM_BACKEND, OutputNaming, WasmModule, WasmNode, WasmNodeOptions, WasmPolicy,
    WasmProbePool,
};
use anymount_source_memfs::MemFs;
use cridecoder::hca::{HcaDecoder, HcaEncoder, HcaEncoderConfig};

/// 4,194,304 stereo 48 kHz samples (~87.4 s audio -> ~16.0 MiB 16-bit PCM WAV).
const SAMPLE_COUNT: usize = 4_194_304;
const READ_CHUNK_SIZE: usize = 256 * 1024;
const SEEK_OFFSETS: &[u64] = &[0, 44, 65_536, 1_048_576, 4_194_304, 8_388_608, 12_582_912];

fn synthesize_hca() -> Vec<u8> {
    let sample_rate = 48_000u32;
    let channels = 2u32;
    let mut pcm = Vec::with_capacity(SAMPLE_COUNT * channels as usize);
    for i in 0..SAMPLE_COUNT {
        let t = i as f32 / sample_rate as f32;
        let l = (t * 440.0 * std::f32::consts::TAU).sin() * 0.45
            + (t * 880.0 * std::f32::consts::TAU).sin() * 0.15;
        let r = (t * 554.37 * std::f32::consts::TAU).sin() * 0.45
            + (t * 659.25 * std::f32::consts::TAU).sin() * 0.15;
        pcm.push(l);
        pcm.push(r);
    }
    let mut cfg = HcaEncoderConfig::new(sample_rate, channels);
    cfg.loop_start = Some(16);
    cfg.loop_end = Some((SAMPLE_COUNT / 1024).saturating_sub(2) as u32);
    let mut enc = HcaEncoder::new(cfg).expect("create HCA encoder");
    let mut out = Cursor::new(Vec::new());
    enc.encode(&pcm, &mut out).expect("encode synthetic HCA");
    out.into_inner()
}

fn build_plugin_variant(target_subdir: &str, rustflags: &str) -> Vec<u8> {
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let plugin_dir = crate_dir
        .join("..")
        .join("..")
        .join("..")
        .join("plugins")
        .join("hca-wav");
    let manifest = plugin_dir.join("Cargo.toml");
    let target_dir = plugin_dir.join("target").join(target_subdir);
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let mut cmd = Command::new(cargo);
    cmd.args([
        "build",
        "--release",
        "--target",
        "wasm32-unknown-unknown",
        "--manifest-path",
    ])
    .arg(&manifest)
    .arg("--target-dir")
    .arg(&target_dir);
    if rustflags.is_empty() {
        cmd.env_remove("RUSTFLAGS");
    } else {
        cmd.env("RUSTFLAGS", rustflags);
    }
    let status = cmd.status().expect("invoke cargo for plugins/hca-wav");
    assert!(
        status.success(),
        "building plugins/hca-wav failed (ensure `rustup target add wasm32-unknown-unknown`)"
    );
    let wasm_path = target_dir
        .join("wasm32-unknown-unknown")
        .join("release")
        .join("anymount_plugin_hca_wav.wasm");
    std::fs::read(&wasm_path).expect("read compiled hca_wav.wasm")
}

fn bench_wasm_variant(label: &str, wasm_bytes: &[u8], hca: &[u8], ref_wav: &[u8]) {
    let tc = Instant::now();
    let module = WasmModule::compile("hca_wav", wasm_bytes).expect("compile wasm module");
    let compile_ms = tc.elapsed().as_secs_f64() * 1000.0;

    let mem = Arc::new(MemFs::new(0xB34C));
    mem.state()
        .insert_file(VfsPathRef::from_canonical("bench.hca").unwrap(), hca.to_vec())
        .unwrap();

    let node = WasmNode::try_new(
        mem as Arc<dyn FsNode>,
        WasmPolicy::new(true, Some(module), None, None, BTreeMap::new()),
        Vec::new(),
        WasmNodeOptions {
            naming: OutputNaming::Replace,
            keep_original: false,
            match_case: false,
        },
        WasmProbePool::new(),
        0xB34D,
    )
    .unwrap();

    let ctx = IoCtx::default();
    let wav_path = VfsPathRef::from_canonical("bench.wav").unwrap();
    let (meta, plan) = futures_lite::future::block_on(node.open_read(&ctx, wav_path)).unwrap();
    let wav_len = meta.blob_size().unwrap() as usize;
    assert_eq!(wav_len, ref_wav.len());

    // Sequential 256 KiB streaming decode (2 runs, report warm run 2)
    let mut out = vec![0u8; wav_len];
    let mut best_seq_ms = f64::INFINITY;
    for _ in 0..2 {
        let t0 = Instant::now();
        let mut off = 0usize;
        while off < wav_len {
            let want = (wav_len - off).min(READ_CHUNK_SIZE);
            let chunk = futures_lite::future::block_on(BlobExecutor::read_owned(
                &plan,
                &ctx,
                off as u64,
                want,
            ))
            .unwrap();
            out[off..off + chunk.len()].copy_from_slice(&chunk);
            off += chunk.len();
        }
        best_seq_ms = best_seq_ms.min(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let pcm_end = wav_len - 68;
    assert!(
        out[..pcm_end] == ref_wav[..pcm_end],
        "{label}: decoded RIFF/PCM mismatch"
    );

    // Random 64 KiB mid-file seeks
    let ts = Instant::now();
    for &off in SEEK_OFFSETS {
        let slice = futures_lite::future::block_on(BlobExecutor::read_owned(
            &plan,
            &ctx,
            off,
            64 * 1024,
        ))
        .unwrap();
        assert!(slice[..] == out[off as usize..off as usize + slice.len()]);
    }
    let avg_seek_us = ts.elapsed().as_secs_f64() * 1_000_000.0 / SEEK_OFFSETS.len() as f64;

    let mbps = (wav_len as f64 / (1024.0 * 1024.0)) / (best_seq_ms / 1000.0);
    println!(
        "{:<34} wasm={:>6} B | compile={:>5.1} ms | seq={:>6.1} ms ({:>6.1} MB/s) | 64K-seek={:>6.0} us",
        label,
        wasm_bytes.len(),
        compile_ms,
        best_seq_ms,
        mbps,
        avg_seek_us
    );
}

fn main() {
    println!("=== AnyMount WASM Runtime Benchmark (active backend: {ACTIVE_WASM_BACKEND}) ===");
    let hca = synthesize_hca();
    println!(
        "Synthetic 48 kHz stereo HCA: {:.2} MiB ({} B)",
        hca.len() as f64 / (1024.0 * 1024.0),
        hca.len()
    );

    // Native Rust cridecoder baseline (warm run 2)
    let mut ref_wav = Vec::with_capacity(SAMPLE_COUNT * 4 + 128);
    let mut best_native_ms = f64::INFINITY;
    for _ in 0..2 {
        ref_wav.clear();
        let t0 = Instant::now();
        let mut dec = HcaDecoder::from_reader(Cursor::new(&hca)).unwrap();
        dec.decode_to_wav(&mut ref_wav).unwrap();
        best_native_ms = best_native_ms.min(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let native_mbps = (ref_wav.len() as f64 / (1024.0 * 1024.0)) / (best_native_ms / 1000.0);
    println!(
        "{:<34} wasm={:>6}   | compile={:>5.1} ms | seq={:>6.1} ms ({:>6.1} MB/s) | len={} B",
        "native cridecoder (AVX2/SSE2)",
        "-",
        0.0,
        best_native_ms,
        native_mbps,
        ref_wav.len()
    );

    let w_scalar = build_plugin_variant("target-scalar", "");
    let w_simd = build_plugin_variant("target-simd128", "-C target-feature=+simd128,+bulk-memory");

    bench_wasm_variant(
        &format!("{ACTIVE_WASM_BACKEND} + scalar"),
        &w_scalar,
        &hca,
        &ref_wav,
    );
    bench_wasm_variant(
        &format!("{ACTIVE_WASM_BACKEND} + simd128"),
        &w_simd,
        &hca,
        &ref_wav,
    );
}
