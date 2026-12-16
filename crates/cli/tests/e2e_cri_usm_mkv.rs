#![cfg(all(feature = "cri", feature = "mkv", any(feature = "wasm", feature = "wasm-wasmi")))]

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_core::{BlobExecutor, FsNode, IoCtx, SinkExecModel, VfsPathRef};
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};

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
        let dir = base.join(format!("anymount_cri_mkv_{tag}_{}_{seq}", std::process::id()));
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

fn push_usm_chunk(out: &mut Vec<u8>, magic: &[u8; 4], chno: u8, data_type: u8, payload: &[u8]) {
    let pad = (4 - (payload.len() % 4)) % 4;
    let chunk_size = (24 + payload.len() + pad) as u32;
    out.extend_from_slice(magic);
    out.extend_from_slice(&chunk_size.to_be_bytes());
    out.push(0);
    out.push(0x18);
    out.extend_from_slice(&(pad as u16).to_be_bytes());
    out.push(chno);
    out.extend_from_slice(&[0, 0]);
    out.push(data_type);
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&3000u32.to_be_bytes());
    out.extend_from_slice(&[0u8; 8]);
    out.extend_from_slice(payload);
    out.resize(out.len() + pad, 0);
}

fn build_synthetic_ivf(width: u16, height: u16, frames: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"DKIF");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(b"VP90");
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&30u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&frames.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for i in 0..frames {
        let mut frame = vec![if i % 30 == 0 { 0x80 } else { 0x84 }; 160];
        frame[1] = (i & 0xFF) as u8;
        out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        out.extend_from_slice(&u64::from(i).to_le_bytes());
        out.extend_from_slice(&frame);
    }
    out
}

fn build_synthetic_adx(frames: u32) -> Vec<u8> {
    let channels = 2u8;
    let block_size = 18u8;
    let sample_rate = 48_000u32;
    let total_samples = frames * 32;
    let copyright_off: u16 = 0x20;
    let data_offset = usize::from(copyright_off) + 4;
    let mut out = vec![0u8; data_offset];
    out[0..2].copy_from_slice(&[0x80, 0x00]);
    out[2..4].copy_from_slice(&copyright_off.to_be_bytes());
    out[4] = 3;
    out[5] = block_size;
    out[6] = 4;
    out[7] = channels;
    out[8..12].copy_from_slice(&sample_rate.to_be_bytes());
    out[12..16].copy_from_slice(&total_samples.to_be_bytes());
    out[16..18].copy_from_slice(&500u16.to_be_bytes());
    out[18] = 3;
    out[19] = 0;
    let cpos = usize::from(copyright_off) - 2;
    out[cpos..cpos + 6].copy_from_slice(b"(c)CRI");
    for f in 0..frames {
        for ch in 0..channels {
            let scale: u16 = 100 + ((f + u32::from(ch) * 5) % 40) as u16;
            out.extend_from_slice(&scale.to_be_bytes());
            for j in 0..16u8 {
                let hi = (((f + u32::from(j)) % 5) as u8).wrapping_sub(2) & 0x0F;
                let lo = (((f + u32::from(j) * 2) % 5) as u8).wrapping_sub(2) & 0x0F;
                out.push((hi << 4) | lo);
            }
        }
    }
    out
}

#[test]
fn full_pipeline_cri_usm_adx_wav_mux_mkv_and_cli_schema() {
    // 1. Verify CLI binary exposes both `adx_wav` and `hca_wav` plugins, `cri_usm` format, and `mux_mkv` node!
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_anymount"));
    let out_wasm = Command::new(&exe)
        .args(["schema", "wasm"])
        .output()
        .expect("run anymount schema wasm");
    assert!(out_wasm.status.success());
    let stdout_wasm = String::from_utf8_lossy(&out_wasm.stdout);
    assert!(
        stdout_wasm.contains("plugin=hca_wav") && stdout_wasm.contains("plugin=adx_wav"),
        "both hca_wav and adx_wav must be auto-staged beside anymount.exe; got:\n{stdout_wasm}"
    );

    let out_mkv = Command::new(&exe)
        .args(["schema", "mux_mkv"])
        .output()
        .expect("run anymount schema mux_mkv");
    assert!(out_mkv.status.success());
    let stdout_mkv = String::from_utf8_lossy(&out_mkv.stdout);
    assert!(
        stdout_mkv.contains("layout") && stdout_mkv.contains("collapse | keep_tracks | inside"),
        "mux_mkv schema must list layout options; got:\n{stdout_mkv}"
    );

    // 2. Build a real interleaved `.usm` (VP9 IVF + CRI ADX stereo) on disk
    let tmp = TempDirGuard::new("full_pipeline");
    let ivf = build_synthetic_ivf(1280, 720, 40);
    let adx = build_synthetic_adx(60); // 1920 samples @ 48 kHz
    let mut usm = Vec::new();
    push_usm_chunk(&mut usm, b"CRID", 0, 1, b"CRID");
    push_usm_chunk(&mut usm, b"@SFV", 0, 0, &ivf[..ivf.len() / 2]);
    push_usm_chunk(&mut usm, b"@SFA", 0, 0, &adx[..adx.len() / 2]);
    push_usm_chunk(&mut usm, b"@SFV", 0, 0, &ivf[ivf.len() / 2..]);
    push_usm_chunk(&mut usm, b"@SFA", 0, 0, &adx[adx.len() / 2..]);
    std::fs::write(tmp.path().join("ending.usm"), &usm).unwrap();

    // 3. Compile declarative TOML graph: local -> unpack(cri_usm) -> wasm(adx_wav) -> mux_mkv
    let plugins_dir = exe.parent().unwrap().join("plugins");
    let (preg, errs) = anymount_op_wasm::WasmPluginRegistry::load_from_dir(&plugins_dir);
    assert!(errs.is_empty(), "plugin load errors: {errs:?}");

    let mut reg = GraphRegistry::new();
    anymount_source_local::register(&mut reg);
    let mut archives = anymount_archive::ArchiveRegistry::new();
    anymount_op_cri::register_formats(&mut archives);
    anymount_archive::register(&mut reg, archives);
    anymount_op_wasm::register_with_plugins_and_home(&mut reg, preg.into_arc(), None);
    anymount_op_mkv::register(&mut reg);

    let toml = format!(
        r#"
[nodes.src]
type = "local"
path = '{}'

[nodes.usm]
type = "unpack"
input = "src"
formats = ["cri_usm"]

[nodes.adx]
type = "wasm"
input = "usm"
plugin = "adx_wav"

[nodes.mkv]
type = "mux_mkv"
input = "adx"
layout = "collapse"
"#,
        tmp.path().display()
    );

    let graph = LogicalGraph::from_toml_str(&toml, &reg).expect("parse 4-stage USM->MKV graph");
    let state = StatefulRegistry::new();
    let root: Arc<dyn FsNode> = graph
        .compile_node("mkv", SinkExecModel::SyncThreadPool, &reg, &state)
        .expect("compile 4-stage USM->MKV graph");

    futures_lite::future::block_on(async {
        let ctx = IoCtx::default();
        let entries = root.list(&ctx, VfsPathRef::ROOT, None).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].canonical_name.as_ref(), "ending.mkv");

        let (meta, plan) = root
            .open_read(&ctx, VfsPathRef::from_canonical("ending.mkv").unwrap())
            .await
            .unwrap();
        let size = meta.blob_size().unwrap() as usize;
        assert!(size > 5000);
        let mkv = BlobExecutor::read_owned(&plan, &ctx, 0, size).await.unwrap();
        assert_eq!(&mkv[0..4], &[0x1A, 0x45, 0xDF, 0xA3]);
        assert!(mkv.windows(5).any(|w| w == b"V_VP9"));
        assert!(mkv.windows(13).any(|w| w == b"A_PCM/INT/LIT"));
        assert!(mkv.windows(4).any(|w| w == [0x1C, 0x53, 0xBB, 0x6B]));
    });
}
