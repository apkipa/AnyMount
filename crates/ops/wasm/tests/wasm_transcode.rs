use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anymount_core::{
    BlobExecutor, BlobPlan, CancelToken, FsNode, IoCtx, NodeMeta, SinkExecModel, VfsErrorKind,
    VfsPath, VfsPathRef, node_attrs_from_pairs,
};
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};
use anymount_op_wasm::{
    OutputNaming, WasmModule, WasmNode, WasmNodeOptions, WasmPluginEntry, WasmPluginOrigin,
    WasmPluginRegistry, WasmPolicy, WasmProbePool, WasmSandboxLimits, inspect_wasm_file,
    load_wasm_file,
};
use anymount_source_memfs::{MemFs, MemFsState};
use cridecoder::hca::{HcaDecoder, HcaEncoder, HcaEncoderConfig};

/// Builds the external `plugins/hca-wav` crate once per test binary run (zero checked-in `.wasm`
/// binaries!) and returns `(wasm_path, compiled_module)`.
fn compiled_hca_wav_plugin() -> &'static (PathBuf, Arc<WasmModule>) {
    static BUILT: OnceLock<(PathBuf, Arc<WasmModule>)> = OnceLock::new();
    BUILT.get_or_init(|| {
        let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let plugin_dir = crate_dir
            .join("..")
            .join("..")
            .join("..")
            .join("plugins")
            .join("hca-wav");
        let manifest = plugin_dir.join("Cargo.toml");
        // Separate target-dir per backend feature so +simd128 and scalar builds never collide.
        let (target_subdir, rustflags) = if cfg!(feature = "backend-wasmtime") {
            ("target-simd128", "-C target-feature=+simd128,+bulk-memory")
        } else {
            ("target-scalar", "")
        };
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
        if !rustflags.is_empty() {
            cmd.env("RUSTFLAGS", rustflags);
        } else {
            cmd.env_remove("RUSTFLAGS");
        }
        let status = cmd
            .status()
            .expect("failed to invoke cargo to build plugins/hca-wav");
        assert!(
            status.success(),
            "building plugins/hca-wav failed (install target with: rustup target add wasm32-unknown-unknown)"
        );
        let wasm_path = target_dir
            .join("wasm32-unknown-unknown")
            .join("release")
            .join("anymount_plugin_hca_wav.wasm");
        let module = load_wasm_file("hca_wav", &wasm_path)
            .expect("compiled plugins/hca-wav wasm must load cleanly");
        (wasm_path, module)
    })
}

fn registry_with_hca_wav() -> GraphRegistry {
    let (wasm_path, module) = compiled_hca_wav_plugin();
    let mut plugins = WasmPluginRegistry::new();
    plugins.insert(WasmPluginEntry::from_compiled(
        "hca_wav",
        Arc::clone(module),
        WasmPluginOrigin::File(wasm_path.clone()),
    ));
    let mut reg = GraphRegistry::new();
    anymount_source_memfs::register(&mut reg);
    anymount_op_wasm::register_with_plugins_and_home(&mut reg, plugins.into_arc(), None);
    reg
}

fn append_custom_section(wasm: &mut Vec<u8>, name: &str, payload: &[u8]) {
    fn push_uleb(dst: &mut Vec<u8>, mut val: usize) {
        loop {
            let mut b = (val & 0x7f) as u8;
            val >>= 7;
            if val != 0 {
                b |= 0x80;
            }
            dst.push(b);
            if val == 0 {
                break;
            }
        }
    }
    let mut body = Vec::new();
    push_uleb(&mut body, name.len());
    body.extend_from_slice(name.as_bytes());
    body.extend_from_slice(payload);
    wasm.push(0x00); // custom section ID
    push_uleb(wasm, body.len());
    wasm.extend_from_slice(&body);
}

fn combine_cri_subkey(master_key: u64, subkey: u16) -> u64 {
    if subkey == 0 {
        return master_key;
    }
    let mult = ((subkey as u64) << 16) | ((!subkey).wrapping_add(2) as u64);
    master_key.wrapping_mul(mult)
}

fn p(s: &str) -> VfsPathRef<'_> {
    VfsPathRef::from_canonical(s).expect("valid canonical path")
}

/// Encodes a deterministic stereo 48 kHz sine wave into a real CRIWARE HCA bitstream
/// (optionally looping and/or encrypted with Cipher Type 56 `key`).
fn build_test_hca(sample_count: usize, looped: bool, key: Option<u64>) -> Vec<u8> {
    let sample_rate = 48_000u32;
    let channels = 2u32;
    let mut pcm = Vec::with_capacity(sample_count * channels as usize);
    for i in 0..sample_count {
        let t = i as f32 / sample_rate as f32;
        let l = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5;
        let r = (t * 660.0 * std::f32::consts::TAU).sin() * 0.5;
        pcm.push(l);
        pcm.push(r);
    }

    let mut cfg = HcaEncoderConfig::new(sample_rate, channels);
    if looped {
        cfg.loop_start = Some(1);
        cfg.loop_end = Some((sample_count / 1024).saturating_sub(1).max(2) as u32);
    }
    if let Some(k) = key {
        cfg = cfg.with_encryption(k);
    }
    let mut enc = HcaEncoder::new(cfg).expect("create HCA encoder");
    let mut out = Cursor::new(Vec::new());
    enc.encode(&pcm, &mut out).expect("encode test HCA");
    out.into_inner()
}

#[test]
fn hca_wav_wasm_decodes_real_hca_with_random_seeks_smpl_rules_collisions_and_keep_original() {
    futures_lite::future::block_on(async {
        let bgm_hca = build_test_hca(12_000, true, None);
        let vo_hca = build_test_hca(8_000, true, None);

        // Reference WAV decoded natively by cridecoder for bit-exact verification!
        let mut ref_dec = HcaDecoder::from_reader(Cursor::new(bgm_hca.clone())).unwrap();
        let mut ref_wav = Vec::new();
        ref_dec.decode_to_wav(&mut ref_wav).unwrap();

        let reg = registry_with_hca_wav();

        let toml = r#"
[nodes.mem]
type = "memfs"

[nodes.wav]
type = "wasm"
input = "mem"
plugin = "hca_wav"
[nodes.wav.params]
emit_smpl = true

[[nodes.wav.rules]]
match = "**/VO_*.hca"
[nodes.wav.rules.params]
emit_smpl = false

[[nodes.wav.rules]]
match = "/raw/**"
enabled = false
"#;
        let graph = LogicalGraph::from_toml_str(toml, &reg).expect("parse wasm TOML");
        let state = StatefulRegistry::new();
        let node = graph
            .compile_node("wav", SinkExecModel::SyncThreadPool, &reg, &state)
            .expect("compile wasm node");

        let mem_state: Arc<MemFsState> = state.get_or_init_arc("mem", || unreachable!());
        mem_state
            .insert_file(p("Sounds/BGM_01.hca"), bgm_hca.clone())
            .unwrap();
        mem_state
            .insert_file(p("Sounds/VO_01.hca"), vo_hca.clone())
            .unwrap();
        mem_state
            .insert_file(p("Sounds/COL.hca"), bgm_hca.clone())
            .unwrap();
        mem_state
            .insert_file(p("Sounds/COL.wav"), b"REAL_EXISTING_WAV".to_vec())
            .unwrap();
        mem_state
            .insert_file(p("raw/stay.hca"), bgm_hca.clone())
            .unwrap();
        mem_state
            .insert_file(p("Sounds/not_hca.hca"), b"NOT_AN_HCA_FILE_12345".to_vec())
            .unwrap();

        let ctx = IoCtx::default();

        // 1. Directory list transforms BGM_01.hca -> BGM_01.wav, VO_01.hca -> VO_01.wav,
        //    resolves collision COL.hca -> COL.hca.wav alongside real COL.wav,
        //    and leaves invalid not_hca.hca untouched!
        let sounds = node.list(&ctx, p("Sounds"), None).await.unwrap();
        let mut names: Vec<String> = sounds
            .iter()
            .map(|m| m.canonical_name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["BGM_01.wav", "COL.hca.wav", "COL.wav", "VO_01.wav", "not_hca.hca"]
        );

        // 2. Direct O(1) lookup matches list() exactly and hides original .hca when keep_original=false
        assert_eq!(
            node.lookup(&ctx, p("Sounds/BGM_01.hca"))
                .await
                .unwrap_err()
                .kind(),
            VfsErrorKind::NotFound
        );
        let bgm_meta = node.lookup(&ctx, p("Sounds/BGM_01.wav")).await.unwrap();
        assert_eq!(bgm_meta.blob_size(), Some(ref_wav.len() as u64));

        // 3. Full sequential read matches cridecoder reference WAV (header + PCM + 68B smpl chunk)!
        let (_, bgm_plan) = node.open_read(&ctx, p("Sounds/BGM_01.wav")).await.unwrap();
        let full_got = BlobExecutor::read_owned(&bgm_plan, &ctx, 0, ref_wav.len())
            .await
            .unwrap();
        assert_eq!(full_got.len(), ref_wav.len());
        assert_eq!(&full_got[..44], &ref_wav[..44], "RIFF/WAVE header must match");
        assert_eq!(
            &full_got[44..ref_wav.len() - 68],
            &ref_wav[44..ref_wav.len() - 68],
            "decoded 16-bit PCM samples must be bit-exact"
        );
        assert_eq!(&full_got[ref_wav.len() - 68..ref_wav.len() - 64], b"smpl");

        // 4. Random mid-file seeks (spanning block boundaries & preroll!) match full sequential output!
        for &(off, len) in &[
            (0usize, 100usize),
            (44, 5000),
            (13_333, 7_777),
            (ref_wav.len() - 200, 200),
            (25_001, 4_099),
        ] {
            let slice = BlobExecutor::read_owned(&bgm_plan, &ctx, off as u64, len)
                .await
                .unwrap();
            assert_eq!(
                &slice[..],
                &full_got[off..off + len],
                "random seek mismatch at off={off}, len={len}"
            );
        }

        // 5. Per-path rule `**/VO_*.hca` sets `emit_smpl = false` -> exactly 68 bytes shorter, no `smpl`!
        let mut vo_ref_dec = HcaDecoder::from_reader(Cursor::new(vo_hca)).unwrap();
        let mut vo_ref_wav = Vec::new();
        vo_ref_dec.decode_to_wav(&mut vo_ref_wav).unwrap();
        let vo_meta = node.lookup(&ctx, p("Sounds/VO_01.wav")).await.unwrap();
        assert_eq!(vo_meta.blob_size(), Some((vo_ref_wav.len() - 68) as u64));

        // 6. Collision fallback: real COL.wav stays intact, transcoded COL.hca.wav is readable!
        let (_, real_col) = node.open_read(&ctx, p("Sounds/COL.wav")).await.unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&real_col, &ctx, 0, 64).await.unwrap()[..],
            b"REAL_EXISTING_WAV"
        );
        let (virt_col_meta, virt_col) = node
            .open_read(&ctx, p("Sounds/COL.hca.wav"))
            .await
            .unwrap();
        assert_eq!(virt_col_meta.blob_size(), Some(ref_wav.len() as u64));
        let col_hdr = BlobExecutor::read_owned(&virt_col, &ctx, 0, 12)
            .await
            .unwrap();
        assert_eq!(&col_hdr[..4], b"RIFF");
        assert_eq!(&col_hdr[8..12], b"WAVE");

        // 7. `/raw/**` has `enabled = false` -> stays original `.hca` passthrough!
        let raw_list = node.list(&ctx, p("raw"), None).await.unwrap();
        assert_eq!(raw_list.len(), 1);
        assert_eq!(raw_list[0].canonical_name.as_ref(), "stay.hca");
        assert_eq!(raw_list[0].blob_size(), Some(bgm_hca.len() as u64));

        // 8. Mixed-case suffix (`MixedCase.Hca`) on CaseSensitive upstream with `!match_case`
        //    must be listed as `MixedCase.wav` AND resolve via `lookup`/`open_read`!
        mem_state
            .insert_file(p("Sounds/MixedCase.Hca"), bgm_hca.clone())
            .unwrap();
        let sounds_after = node.list(&ctx, p("Sounds"), None).await.unwrap();
        assert!(
            sounds_after
                .iter()
                .any(|m| m.canonical_name.as_ref() == "MixedCase.wav"),
            "list() must project MixedCase.Hca as MixedCase.wav"
        );
        let mixed_meta = node.lookup(&ctx, p("Sounds/MixedCase.wav")).await.unwrap();
        assert_eq!(mixed_meta.blob_size(), Some(ref_wav.len() as u64));
        let (_, mixed_plan) = node.open_read(&ctx, p("Sounds/MixedCase.wav")).await.unwrap();
        let mixed_hdr = BlobExecutor::read_owned(&mixed_plan, &ctx, 0, 12)
            .await
            .unwrap();
        assert_eq!(&mixed_hdr[..4], b"RIFF");
        assert_eq!(&mixed_hdr[8..12], b"WAVE");
    });
}

#[test]
fn hca_wav_resolves_sidecar_hcakey_and_invalidates_cache_and_supports_keep_original() {
    futures_lite::future::block_on(async {
        let key: u64 = 0x0139_5C51_0000_0000;
        let enc_hca = build_test_hca(6_000, false, Some(key));

        // Expected reference PCM decoded with the real key
        let mut ref_dec = HcaDecoder::from_reader(Cursor::new(enc_hca.clone())).unwrap();
        ref_dec.set_encryption_key(key, 0);
        let mut ref_wav = Vec::new();
        ref_dec.decode_to_wav(&mut ref_wav).unwrap();

        let mem = Arc::new(MemFs::new(0x4CA1));
        mem.state()
            .insert_file(p("enc/track.hca"), enc_hca.clone())
            .unwrap();

        let (_, hca_mod) = compiled_hca_wav_plugin();
        let hca_mod = Arc::clone(hca_mod);
        let base = WasmPolicy::new(true, Some(hca_mod), None, None, BTreeMap::new());
        let node = WasmNode::try_new(
            Arc::clone(&mem) as Arc<dyn FsNode>,
            base,
            Vec::new(),
            WasmNodeOptions {
                naming: OutputNaming::Replace,
                keep_original: true,
                match_case: false,
            },
            WasmProbePool::new(),
            0x4CA2,
        )
        .unwrap();

        let ctx = IoCtx::default();

        // 1. Before `.hcakey` exists: keep_original exposes BOTH `track.hca` AND `track.wav`
        let list1 = node.list(&ctx, p("enc"), None).await.unwrap();
        let mut names1: Vec<String> = list1.iter().map(|m| m.canonical_name.to_string()).collect();
        names1.sort();
        assert_eq!(names1, vec!["track.hca", "track.wav"]);
        let meta_before = node.lookup(&ctx, p("enc/track.wav")).await.unwrap();

        // 2. Drop sidecar `.hcakey` next to `track.hca` -> ProbeCache MUST invalidate and
        //    `transform_hash` MUST change, and decoded PCM MUST match reference!
        mem.state()
            .insert_file(
                p("enc/.hcakey"),
                format!("0x{key:016X}\n").into_bytes(),
            )
            .unwrap();
        let (meta_after, plan_after) = node.open_read(&ctx, p("enc/track.wav")).await.unwrap();
        assert_ne!(
            meta_before.blob_fingerprint().unwrap().transform_hash,
            meta_after.blob_fingerprint().unwrap().transform_hash,
            "adding sidecar .hcakey must perturb transform_hash for BlockCache/ETag invalidation"
        );
        let got_wav = BlobExecutor::read_owned(&plan_after, &ctx, 0, ref_wav.len())
            .await
            .unwrap();
        assert_eq!(&got_wav[..], &ref_wav[..]);

        // Original `.hca` is still directly readable side-by-side when keep_original=true!
        let (_, orig_plan) = node.open_read(&ctx, p("enc/track.hca")).await.unwrap();
        let orig_bytes = BlobExecutor::read_owned(&orig_plan, &ctx, 0, enc_hca.len())
            .await
            .unwrap();
        assert_eq!(&orig_bytes[..], &enc_hca[..]);
    });
}

#[test]
fn wasm_sandbox_enforces_execution_limit_and_cancellation() {
    futures_lite::future::block_on(async {
        // Minimal valid WAT plugin whose `anymount_probe` loops forever -> must trap cleanly
        // via epoch timeout (wasmtime) or fuel exhaustion (wasmi), and abort on CancelToken!
        let loop_wat = r#"
        (module
            (memory (export "memory") 1)
            (func (export "anymount_abi_version") (result i32) i32.const 1)
            (func (export "anymount_alloc") (param i32) (result i32) i32.const 1024)
            (func (export "anymount_dealloc") (param i32 i32))
            (func (export "anymount_probe") (param i32 i32) (result i64)
                (loop $inf (br $inf))
                i64.const 0
            )
            (func (export "anymount_read_range") (param i64 i32 i32 i32 i32) (result i32)
                i32.const 0
            )
        )"#;
        let mut wasm_bytes = wat::parse_str(loop_wat).expect("compile WAT");
        append_custom_section(
            &mut wasm_bytes,
            "anymount.descriptor",
            br#"{"abi_version":1,"id":"inf_loop","name":"Inf Loop Test","input_exts":[".bin"],"output_ext":".out"}"#,
        );
        let limits = WasmSandboxLimits {
            probe_timeout: Duration::from_millis(120),
            read_timeout: Duration::from_millis(120),
            probe_fuel: 100_000,
            read_fuel: 100_000,
        };
        let module = WasmModule::compile_with_limits("inf_loop", &wasm_bytes, limits)
            .expect("load WAT module");

        let mem = Arc::new(MemFs::new(0xFA11));
        mem.state()
            .insert_file(p("a.bin"), b"payload".to_vec())
            .unwrap();
        let base = WasmPolicy::new(
            true,
            Some(module),
            Some(vec![".bin".to_string()]),
            Some(".out".to_string()),
            BTreeMap::new(),
        );
        let node = WasmNode::try_new(
            mem,
            base,
            Vec::new(),
            WasmNodeOptions::default(),
            WasmProbePool::new(),
            0xFA12,
        )
        .unwrap();

        // 1. Pre-cancelled IoCtx returns Cancelled immediately
        let cancel = CancelToken::new();
        cancel.cancel();
        let err_cancel = node
            .lookup(&IoCtx::new(cancel), VfsPath::parse_posix("/a.out").unwrap().as_ref())
            .await
            .unwrap_err();
        assert_eq!(err_cancel.kind(), VfsErrorKind::Cancelled);

        // 2. Uncancelled infinite loop traps cleanly on timeout / fuel limit (does NOT hang!)
        let err_limit = node
            .lookup(&IoCtx::default(), p("a.out"))
            .await
            .unwrap_err();
        assert_eq!(err_limit.kind(), VfsErrorKind::Io);

        // 3. Mid-execution CancelToken interrupts a running infinite loop under epoch interruption!
        #[cfg(feature = "backend-wasmtime")]
        {
            let slow_limits = WasmSandboxLimits {
                probe_timeout: Duration::from_secs(10),
                read_timeout: Duration::from_secs(10),
                ..WasmSandboxLimits::default()
            };
            let slow_mod = WasmModule::compile_with_limits("inf_cancel", &wasm_bytes, slow_limits)
                .expect("compile slow module");
            let mem2 = Arc::new(MemFs::new(0xFA21));
            mem2.state()
                .insert_file(p("b.bin"), b"payload".to_vec())
                .unwrap();
            let node2 = WasmNode::try_new(
                mem2,
                WasmPolicy::new(
                    true,
                    Some(slow_mod),
                    Some(vec![".bin".to_string()]),
                    Some(".out".to_string()),
                    BTreeMap::new(),
                ),
                Vec::new(),
                WasmNodeOptions::default(),
                WasmProbePool::new(),
                0xFA22,
            )
            .unwrap();

            let tok = CancelToken::new();
            let tok_bg = tok.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                tok_bg.cancel();
            });
            let err_mid = node2
                .lookup(&IoCtx::new(tok), p("b.out"))
                .await
                .unwrap_err();
            assert_eq!(err_mid.kind(), VfsErrorKind::Cancelled);
        }
    });
}

#[test]
fn hca_wav_probes_candidate_key_pool_via_keytest_and_handles_uppercase_ext() {
    futures_lite::future::block_on(async {
        let right_key: u64 = 0x0011_2233_4455_6677;
        let enc_hca = build_test_hca(10_000, false, Some(right_key));

        let mut ref_dec = HcaDecoder::from_reader(Cursor::new(enc_hca.clone())).unwrap();
        ref_dec.set_encryption_key(right_key, 0);
        let mut ref_wav = Vec::new();
        ref_dec.decode_to_wav(&mut ref_wav).unwrap();

        // Exercise external `plugin_file` loading directly (without pre-registering in registry!)
        let (wasm_path, _) = compiled_hca_wav_plugin();
        let mut reg = GraphRegistry::new();
        anymount_source_memfs::register(&mut reg);
        anymount_op_wasm::register(&mut reg);

        let toml = format!(
            r#"
[nodes.mem]
type = "memfs"

[nodes.wav]
type = "wasm"
input = "mem"
plugin_file = '{}'
[nodes.wav.params]
keys = [
  "0xDEADBEEFCAFEBABE",
  "0x0011223344556677",
  "0x123456789ABCDEF0",
]
"#,
            wasm_path.display()
        );
        let graph = LogicalGraph::from_toml_str(&toml, &reg).expect("parse wasm TOML");
        let state = StatefulRegistry::new();
        let node = graph
            .compile_node("wav", SinkExecModel::SyncThreadPool, &reg, &state)
            .expect("compile wasm node");

        let mem_state: Arc<MemFsState> = state.get_or_init_arc("mem", || unreachable!());
        // Uppercase `.HCA` extension on a case-sensitive upstream (`MemFs`)!
        mem_state
            .insert_file(p("BGM_UPPER.HCA"), enc_hca.clone())
            .unwrap();

        let ctx = IoCtx::default();
        let (meta, plan) = node.open_read(&ctx, p("BGM_UPPER.wav")).await.unwrap();
        assert_eq!(meta.canonical_name.as_ref(), "BGM_UPPER.wav");
        assert_eq!(meta.blob_size(), Some(ref_wav.len() as u64));

        let got = BlobExecutor::read_owned(&plan, &ctx, 0, ref_wav.len())
            .await
            .unwrap();
        assert_eq!(&got[..], &ref_wav[..], "KeyTest candidate pool must select the right key");
    });
}

#[test]
fn wasm_custom_section_descriptor_discovery_is_zero_jit_and_exposes_plugin_params() {
    let (wasm_path, _) = compiled_hca_wav_plugin();

    // 1. Pure custom-section inspection without compiling/executing WASM
    let desc = inspect_wasm_file("hca_wav", wasm_path).expect("inspect custom section descriptor");
    assert_eq!(desc.id, "hca_wav");
    assert_eq!(desc.input_exts, vec![".hca"]);
    assert_eq!(desc.output_ext, ".wav");
    let param_keys: Vec<&str> = desc.params.iter().map(|p| p.key.as_str()).collect();
    assert_eq!(
        param_keys,
        vec!["auto_recover", "emit_smpl", "key", "keys", "subkey"]
    );

    // 2. Lazy plugin registration exposes WasmPluginInfo in GraphRegistry::schema()
    let mut plugins = WasmPluginRegistry::new();
    plugins.insert(WasmPluginEntry::from_file_descriptor(
        "hca_wav",
        desc,
        wasm_path.clone(),
    ));
    let mut reg = GraphRegistry::new();
    anymount_source_memfs::register(&mut reg);
    anymount_op_wasm::register_with_plugins_and_home(&mut reg, plugins.into_arc(), None);

    let schema = reg.schema();
    let info = schema
        .wasm_plugins
        .iter()
        .find(|p| p.id == "hca_wav")
        .expect("hca_wav must appear in RegistrySchema.wasm_plugins");
    assert_eq!(info.params.len(), 5);

    // 3. Invalid param type is rejected during graph validation before execution
    let bad_toml = r#"
[nodes.mem]
type = "memfs"

[nodes.wav]
type = "wasm"
input = "mem"
plugin = "hca_wav"
[nodes.wav.params]
auto_recover = "not-a-boolean"
"#;
    let err = LogicalGraph::from_toml_str(bad_toml, &reg)
        .expect_err("non-boolean auto_recover must fail validation");
    assert!(
        err.to_string().contains("auto_recover"),
        "unexpected error message: {err}"
    );
}

/// Lightweight test decorator injecting per-file `NodeMeta::attrs` (simulating `cri_afs2`/`cri_acb`).
struct AttrInjectNode {
    inner: Arc<dyn FsNode>,
    file_attrs: BTreeMap<String, Vec<(String, String)>>,
}

impl AttrInjectNode {
    fn decorate(&self, mut meta: NodeMeta) -> NodeMeta {
        if let Some(pairs) = self.file_attrs.get(meta.canonical_name.as_ref()) {
            let borrowed: Vec<(&str, &str)> = pairs
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            meta = meta.with_attrs(node_attrs_from_pairs(borrowed));
        }
        meta
    }
}

impl FsNode for AttrInjectNode {
    fn capabilities(&self) -> anymount_core::Capabilities {
        self.inner.capabilities()
    }

    fn lookup(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> anymount_core::MaybeAsync<anymount_core::VfsResult<NodeMeta>> {
        let inner = Arc::clone(&self.inner);
        let file_attrs = self.file_attrs.clone();
        let path_owned = path.to_owned_path();
        let ctx = ctx.clone();
        anymount_core::MaybeAsync::pending(async move {
            let meta = inner.lookup(&ctx, path_owned.as_ref()).await?;
            let node = AttrInjectNode { inner, file_attrs };
            Ok(node.decorate(meta))
        })
    }

    fn list(
        &self,
        ctx: &IoCtx,
        dir: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> anymount_core::MaybeAsync<anymount_core::VfsResult<Vec<NodeMeta>>> {
        let inner = Arc::clone(&self.inner);
        let file_attrs = self.file_attrs.clone();
        let dir_owned = dir.to_owned_path();
        let ctx = ctx.clone();
        anymount_core::MaybeAsync::pending(async move {
            let entries = inner.list(&ctx, dir_owned.as_ref(), limit).await?;
            let node = AttrInjectNode { inner, file_attrs };
            Ok(entries.into_iter().map(|m| node.decorate(m)).collect())
        })
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> anymount_core::MaybeAsync<anymount_core::VfsResult<(NodeMeta, BlobPlan)>> {
        let inner = Arc::clone(&self.inner);
        let file_attrs = self.file_attrs.clone();
        let path_owned = path.to_owned_path();
        let ctx = ctx.clone();
        anymount_core::MaybeAsync::pending(async move {
            let (meta, plan) = inner.open_read(&ctx, path_owned.as_ref()).await?;
            let node = AttrInjectNode { inner, file_attrs };
            Ok((node.decorate(meta), plan))
        })
    }

    fn volume_space_hint(
        &self,
        ctx: &IoCtx,
    ) -> anymount_core::MaybeAsync<Option<anymount_core::VolumeSpace>> {
        self.inner.volume_space_hint(ctx)
    }
}

/// Generates broadband musical stereo PCM (time-varying harmonic chords + FM melody + percussive
/// noise bursts) so `HcaEncoder` produces realistic spectral/scale-factor entropy across frames.
fn build_test_music_hca(sample_count: usize, key: Option<u64>) -> Vec<u8> {
    let sample_rate = 48_000u32;
    let channels = 2u32;
    let mut pcm = Vec::with_capacity(sample_count * channels as usize);
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut lp_l = 0.0f32;
    let mut lp_r = 0.0f32;
    for i in 0..sample_count {
        let t = i as f32 / sample_rate as f32;
        let beat = ((t * 4.0) as usize) % 4;
        let base_f = [220.0f32, 261.63, 293.66, 329.63][beat];
        let env = (-(t * 4.0 % 1.0) * 3.0).exp();
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let n1 = ((rng >> 33) as i32 as f32) / (i32::MAX as f32) * 0.25;
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let n2 = ((rng >> 33) as i32 as f32) / (i32::MAX as f32) * 0.25;
        lp_l = lp_l * 0.72 + n1 * 0.28;
        lp_r = lp_r * 0.68 + n2 * 0.32;
        let mut l = lp_l * (0.4 + 0.6 * env);
        let mut r = lp_r * (0.4 + 0.6 * env);
        for h in 1..=7 {
            let hf = base_f * h as f32;
            let amp = 0.22 / (h as f32).sqrt();
            l += (t * hf * std::f32::consts::TAU + (t * 3.0).sin()).sin() * amp * (0.5 + 0.5 * env);
            r += (t * hf * 1.25 * std::f32::consts::TAU + (t * 2.5).cos()).sin() * amp * (0.5 + 0.5 * env);
        }
        pcm.push(l.clamp(-0.95, 0.95));
        pcm.push(r.clamp(-0.95, 0.95));
    }
    let mut cfg = HcaEncoderConfig::new(sample_rate, channels);
    if let Some(k) = key {
        cfg = cfg.with_encryption(k);
    }
    let mut enc = HcaEncoder::new(cfg).expect("create HCA encoder");
    let mut out = Cursor::new(Vec::new());
    enc.encode(&pcm, &mut out).expect("encode test music HCA");
    out.into_inner()
}

#[test]
fn hca_wav_auto_recovers_type56_with_subkey_attr_and_caches_master_key_across_tracks() {
    futures_lite::future::block_on(async {
        let master_key: u64 = 0x004A_91B3_C7D2_E5F1; // arbitrary 56-bit game master key
        let subkey_a: u16 = 0x35EF; // odd subkey (trailing_zeros == 1 -> 2 master key candidates)
        let subkey_b: u16 = 0x1235; // different subkey on a second track!

        let eff_a = combine_cri_subkey(master_key, subkey_a);
        let eff_b = combine_cri_subkey(master_key, subkey_b);

        // Long BGM track (~140 frames) for ciphertext-only auto-recovery
        let bgm_hca = build_test_music_hca(140 * 1024, Some(eff_a));
        // Tiny 6-frame SE track using a DIFFERENT subkey (same master key!)
        let se_hca = build_test_music_hca(6 * 1024, Some(eff_b));

        let mut ref_bgm_dec = HcaDecoder::from_reader(Cursor::new(bgm_hca.clone())).unwrap();
        ref_bgm_dec.set_encryption_key(master_key, u64::from(subkey_a));
        let mut ref_bgm_wav = Vec::new();
        ref_bgm_dec.decode_to_wav(&mut ref_bgm_wav).unwrap();

        let mut ref_se_dec = HcaDecoder::from_reader(Cursor::new(se_hca.clone())).unwrap();
        ref_se_dec.set_encryption_key(master_key, u64::from(subkey_b));
        let mut ref_se_wav = Vec::new();
        ref_se_dec.decode_to_wav(&mut ref_se_wav).unwrap();

        let mem = Arc::new(MemFs::new(0x5601));
        mem.state().insert_file(p("bgm_a.hca"), bgm_hca).unwrap();
        mem.state().insert_file(p("se_short.hca"), se_hca).unwrap();

        let mut file_attrs = BTreeMap::new();
        file_attrs.insert(
            "bgm_a.hca".to_string(),
            vec![("cri.subkey".to_string(), format!("0x{subkey_a:04x}"))],
        );
        file_attrs.insert(
            "se_short.hca".to_string(),
            vec![("cri.subkey".to_string(), format!("0x{subkey_b:04x}"))],
        );
        let upstream: Arc<dyn FsNode> = Arc::new(AttrInjectNode {
            inner: mem,
            file_attrs,
        });

        // Compile a fresh dedicated WasmModule instance so its PluginKvCache starts completely empty!
        let (wasm_path, _) = compiled_hca_wav_plugin();
        let fresh_mod = load_wasm_file("hca_wav", wasm_path).unwrap();

        let ctx = IoCtx::default();

        // 1. With `auto_recover = false` and no key: probe succeeds (instant `ls`),
        //    first read returns clean I/O error instead of corrupt noise!
        let mut no_rec_params = BTreeMap::new();
        no_rec_params.insert("auto_recover".to_string(), "false".to_string());
        let no_rec_node = WasmNode::try_new(
            Arc::clone(&upstream),
            WasmPolicy::new(true, Some(Arc::clone(&fresh_mod)), None, None, no_rec_params),
            Vec::new(),
            WasmNodeOptions::default(),
            WasmProbePool::new(),
            0x5602,
        )
        .unwrap();
        let (meta_nr, plan_nr) = no_rec_node.open_read(&ctx, p("bgm_a.wav")).await.unwrap();
        assert_eq!(meta_nr.blob_size(), Some(ref_bgm_wav.len() as u64));
        let err_nr = BlobExecutor::read_owned(&plan_nr, &ctx, 0, 4096)
            .await
            .expect_err("missing key with auto_recover=false must fail cleanly");
        assert_eq!(err_nr.kind(), VfsErrorKind::Io);

        // 2. With default `auto_recover = true` and ZERO keys configured:
        //    - Reading `bgm_a.wav` recovers `eff_a` from ciphertext, decodes bit-exact PCM,
        //      and derives + caches `master_key` candidates in the plugin KV cache!
        let auto_node = WasmNode::try_new(
            Arc::clone(&upstream),
            WasmPolicy::new(true, Some(fresh_mod), None, None, BTreeMap::new()),
            Vec::new(),
            WasmNodeOptions::default(),
            WasmProbePool::new(),
            0x5603,
        )
        .unwrap();
        let (_, bgm_plan) = auto_node.open_read(&ctx, p("bgm_a.wav")).await.unwrap();
        let got_bgm = BlobExecutor::read_owned(&bgm_plan, &ctx, 0, ref_bgm_wav.len())
            .await
            .expect("auto_recover must recover Type 56 key on bgm_a.wav");
        assert_eq!(
            &got_bgm[..],
            &ref_bgm_wav[..],
            "auto-recovered bgm_a.wav PCM must be bit-exact"
        );

        // 3. Reading `se_short.wav` (only 6 frames, different `cri.subkey = 0x1235`!) immediately
        //    decrypts via cached `master_keys` × `cri.subkey` without failing!
        let (_, se_plan) = auto_node.open_read(&ctx, p("se_short.wav")).await.unwrap();
        let got_se = BlobExecutor::read_owned(&se_plan, &ctx, 0, ref_se_wav.len())
            .await
            .expect("se_short.wav must decrypt immediately via cached master_keys × cri.subkey");
        assert_eq!(
            &got_se[..],
            &ref_se_wav[..],
            "cached-master-key se_short.wav PCM must be bit-exact"
        );
    });
}

fn compiled_adx_wav_plugin() -> &'static (PathBuf, Arc<WasmModule>) {
    static BUILT: OnceLock<(PathBuf, Arc<WasmModule>)> = OnceLock::new();
    BUILT.get_or_init(|| {
        let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let plugin_dir = crate_dir
            .join("..")
            .join("..")
            .join("..")
            .join("plugins")
            .join("adx-wav");
        let manifest = plugin_dir.join("Cargo.toml");
        let (target_subdir, rustflags) = if cfg!(feature = "backend-wasmtime") {
            ("target-simd128", "-C target-feature=+simd128,+bulk-memory")
        } else {
            ("target-scalar", "")
        };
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
        if !rustflags.is_empty() {
            cmd.env("RUSTFLAGS", rustflags);
        } else {
            cmd.env_remove("RUSTFLAGS");
        }
        let status = cmd
            .status()
            .expect("failed to invoke cargo to build plugins/adx-wav");
        assert!(status.success(), "building plugins/adx-wav failed");
        let wasm_path = target_dir
            .join("wasm32-unknown-unknown")
            .join("release")
            .join("anymount_plugin_adx_wav.wasm");
        let module = load_wasm_file("adx_wav", &wasm_path)
            .expect("compiled plugins/adx-wav wasm must load cleanly");
        (wasm_path, module)
    })
}

/// Builds a valid CRI ADX v4 stereo file with loop points (and optional Type 9 XOR encryption).
fn build_test_adx(frames: u32, loop_enabled: bool, xor_key: Option<(u16, u16, u16)>) -> Vec<u8> {
    let channels = 2u8;
    let block_size = 18u8;
    let sample_rate = 48_000u32;
    let total_samples = frames * 32;
    let copyright_off: u16 = 0x40;
    let data_offset = usize::from(copyright_off) + 4;
    let mut out = vec![0u8; data_offset];
    out[0..2].copy_from_slice(&[0x80, 0x00]);
    out[2..4].copy_from_slice(&copyright_off.to_be_bytes());
    out[4] = 3; // standard ADX
    out[5] = block_size;
    out[6] = 4; // 4-bit ADPCM
    out[7] = channels;
    out[8..12].copy_from_slice(&sample_rate.to_be_bytes());
    out[12..16].copy_from_slice(&total_samples.to_be_bytes());
    out[16..18].copy_from_slice(&500u16.to_be_bytes()); // highpass
    out[18] = 4; // version 4
    out[19] = if xor_key.is_some() { 9 } else { 0 };
    if loop_enabled {
        out[0x24..0x28].copy_from_slice(&1u32.to_be_bytes());
        out[0x28..0x2C].copy_from_slice(&32u32.to_be_bytes());
        out[0x30..0x34].copy_from_slice(&(total_samples - 32).to_be_bytes());
    }
    let cpos = usize::from(copyright_off) - 2;
    out[cpos..cpos + 6].copy_from_slice(b"(c)CRI");

    let mut lcg_state = xor_key.map(|(s, _, _)| u32::from(s) & 0x7FFF).unwrap_or(0);
    for f in 0..frames {
        for ch in 0..channels {
            let plain_scale: u16 = 120 + ((f as u16 + u16::from(ch) * 7) % 60);
            let stored_scale = if let Some((_, mult, add)) = xor_key {
                let mask = (lcg_state as u16) & 0x1FFF;
                lcg_state = (lcg_state * u32::from(mult) + u32::from(add)) & 0x7FFF;
                plain_scale ^ mask
            } else {
                plain_scale
            };
            out.extend_from_slice(&stored_scale.to_be_bytes());
            for j in 0..16u8 {
                let hi = (((f + u32::from(j) + u32::from(ch)) % 5) as u8).wrapping_sub(2) & 0x0F;
                let lo = (((f + u32::from(j) * 3) % 5) as u8).wrapping_sub(2) & 0x0F;
                out.push((hi << 4) | lo);
            }
        }
    }
    out
}

#[test]
fn adx_wav_wasm_decodes_adx_with_smpl_random_seeks_and_type9_key() {
    futures_lite::future::block_on(async {
        let (wasm_path, module) = compiled_adx_wav_plugin();
        let desc = inspect_wasm_file("adx_wav", wasm_path).expect("inspect adx_wav descriptor");
        assert_eq!(desc.id, "adx_wav");
        assert_eq!(desc.input_exts, vec![".adx"]);
        assert_eq!(desc.output_ext, ".wav");

        let plain_adx = build_test_adx(80, true, None);
        let xor_key = (0x1234u16, 0x4321u16, 0x5678u16);
        let enc_adx = build_test_adx(80, true, Some(xor_key));

        let mem = Arc::new(MemFs::new(0xAD01));
        mem.state().insert_file(p("bgm.adx"), plain_adx).unwrap();
        mem.state().insert_file(p("enc.adx"), enc_adx).unwrap();

        let node_plain = WasmNode::try_new(
            Arc::clone(&mem) as Arc<dyn FsNode>,
            WasmPolicy::new(true, Some(Arc::clone(module)), None, None, BTreeMap::new()),
            Vec::new(),
            WasmNodeOptions::default(),
            WasmProbePool::new(),
            0xAD02,
        )
        .unwrap();

        let ctx = IoCtx::default();
        let expected_len = 44 + 80 * 32 * 4 + 68;
        let (meta, plan) = node_plain.open_read(&ctx, p("bgm.wav")).await.unwrap();
        assert_eq!(meta.blob_size(), Some(expected_len as u64));

        let full = BlobExecutor::read_owned(&plan, &ctx, 0, expected_len)
            .await
            .unwrap();
        assert_eq!(&full[0..4], b"RIFF");
        assert_eq!(&full[8..12], b"WAVE");
        assert_eq!(&full[expected_len - 68..expected_len - 64], b"smpl");
        assert!(
            full[44..expected_len - 68].iter().any(|&b| b != 0),
            "decoded ADX PCM must be non-silent"
        );

        // Random seek well past the 32-frame warmup horizon matches sequential output!
        let seek_off = 44 + 60 * 32 * 4;
        let seek_slice = BlobExecutor::read_owned(&plan, &ctx, seek_off as u64, 512)
            .await
            .unwrap();
        assert_eq!(
            &seek_slice[..],
            &full[seek_off..seek_off + 512],
            "mid-file ADX seek after 32-frame warmup must match sequential decode"
        );

        // Type 9 encrypted ADX with matching key produces identical PCM to plaintext ADX!
        let mut enc_params = BTreeMap::new();
        enc_params.insert(
            "key".to_string(),
            format!("0x{:x},0x{:x},0x{:x}", xor_key.0, xor_key.1, xor_key.2),
        );
        let node_enc = WasmNode::try_new(
            mem as Arc<dyn FsNode>,
            WasmPolicy::new(true, Some(Arc::clone(module)), None, None, enc_params),
            Vec::new(),
            WasmNodeOptions::default(),
            WasmProbePool::new(),
            0xAD03,
        )
        .unwrap();
        let (_, enc_plan) = node_enc.open_read(&ctx, p("enc.wav")).await.unwrap();
        let enc_full = BlobExecutor::read_owned(&enc_plan, &ctx, 0, expected_len)
            .await
            .unwrap();
        assert_eq!(
            &enc_full[..],
            &full[..],
            "Type 9 decrypted ADX must match plaintext ADX bit-for-bit"
        );
        // Random seek on Type 9 encrypted ADX (tests O(log N) LCG affine jump!)
        let enc_seek = BlobExecutor::read_owned(&enc_plan, &ctx, seek_off as u64, 512)
            .await
            .unwrap();
        assert_eq!(
            &enc_seek[..],
            &full[seek_off..seek_off + 512],
            "Type 9 mid-file seek with O(log N) LCG jump must match sequential decode"
        );
    });
}
