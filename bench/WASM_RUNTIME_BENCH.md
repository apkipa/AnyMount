# AnyMount L2 WASM Runtime Benchmark (`wasmtime` vs `wasmi` vs Native)

> **Purpose**: Empirically compare L2 sandboxed WASM execution backends (`wasmtime` 51 Cranelift JIT vs `wasmi` 2.0.6 interpreter), compilation flags (`scalar` vs `+simd128,+bulk-memory`), and runaway-execution guards (`fuel` vs `epoch` interruption) on dense floating-point DSP transcoding (CRIWARE HCA -> 16-bit PCM WAV via [`plugins/hca-wav`](../plugins/hca-wav/src/lib.rs)).

---

## 1. Reproducible Harness (`wasm_runtime_eval`)

Benchmark source: [`crates/ops/wasm/benches/wasm_runtime_eval.rs`](../crates/ops/wasm/benches/wasm_runtime_eval.rs)  
Payload: synthesized 48 kHz stereo looped HCA (`2.66 MiB` -> `16.00 MiB` 16-bit PCM WAV, zero external game files required), executed end-to-end through `WasmNode` + `BlobExecutor::read_owned` (256 KiB sequential chunks + 7 mid-file 64 KiB random seeks with IMDCT preroll).

```bash
# Default backend: wasmtime Cranelift JIT + on-demand 25 ms epoch interruption
cargo bench -p anymount-op-wasm --bench wasm_runtime_eval

# Optional lightweight backend: wasmi pure-Rust interpreter + fuel metering
cargo bench -p anymount-op-wasm --no-default-features --features "graph,backend-wasmi" --bench wasm_runtime_eval
```

### Measured Results (`wasm_runtime_eval`, Windows x86-64, Release)

| Configuration | `.wasm` Size | Cold `Module::compile` | Full 16 MiB Seq Decode | Throughput | Avg 64 KiB Random Seek |
|---|---:|---:|---:|---:|---:|
| Native Rust `cridecoder` (AVX2/SSE2) | — | 0.0 ms | 33.5–47.9 ms | **334–478 MB/s** | — |
| **`wasmtime` + `+simd128,+bulk-memory` (Epoch)** | 118,743 B | 107.6 ms | **94.2 ms** | **169.9 MB/s** | **410 µs** |
| `wasmtime` + `scalar` (Epoch) | 103,905 B | 115.3 ms | 120.9 ms | 132.4 MB/s | 493 µs |
| `wasmi` + `scalar` (Fuel) | 103,905 B | 1.3 ms | 932.8 ms | 17.2 MB/s | 6,280 µs |
| `wasmi` + `+simd128,+bulk-memory` (Fuel) | 118,743 B | 1.6 ms | 1,426.6 ms | 11.2 MB/s | 8,088 µs |

---

## 2. Raw Engine Isolation & Live Real-Asset Measurements (`sample_bgm.hca`)

Tested on a ~98 s 44.1 kHz stereo CRIWARE HCA sample track (`sample_bgm.hca`, ~2.74 MiB -> ~16.5 MiB WAV) to separate pure engine overhead, `fuel` vs `epoch`, and end-to-end WebDAV HTTP streaming:

### A. Bare Engine Decode (Zero VFS/HTTP Overhead, 256 KiB Chunks)

| Engine & Flags | Cold Compile | Decode Time | Throughput | Fuel Used | vs Native AVX2 |
|---|---:|---:|---:|---:|---:|
| Native `cridecoder` (x86-64 AVX2/SSE2) | 0.0 ms | **50.6 ms** | **325.7 MB/s** | — | 100% |
| `wasmtime` + `+simd128` (`fuel=false`) | 93.1 ms | **68.1 ms** | **241.7 MB/s** | — | **74%** |
| `wasmtime` + `+simd128` (`fuel=true`) | 119.5 ms | 94.7 ms | 174.0 MB/s | 3.12B | 53% |
| `wasmtime` + `scalar` (`fuel=false`) | 74.8 ms | 106.8 ms | 154.3 MB/s | — | 47% |
| `wasmtime` + `scalar` (`fuel=true`) | 125.1 ms | 126.7 ms | 130.0 MB/s | 4.15B | 40% |
| `wasmi` + `scalar` (`fuel=true`) | 0.9 ms | 1,024.0 ms | 16.1 MB/s | 7.00B | 4.9% |
| `wasmi` + `+simd128` (`fuel=true`) | 0.7 ms | 1,622.4 ms | 10.2 MB/s | 6.01B | 3.1% |

### B. Live End-to-End WebDAV Streaming (`local -> unpack(cri_acb) -> wasm(hca_wav) -> webdav`)

Fetching `http://127.0.0.1:.../sample_bgm.acb/sample_bgm.wav` (~16.5 MiB) with `curl.exe` over 64 KiB WebDAV chunks:
- **`wasmi` (scalar, Fuel)**: `1,110–1,160 ms` (**14.2–14.8 MB/s**)
- **`wasmtime` (`+simd128`, Epoch)**: **`112–130 ms` (`126.3–146.4 MB/s`, ~10× end-to-end speedup, ~850× real-time audio)**

---

## 3. Architectural Conclusions

1. **`wasmtime` + `+simd128` reaches 74% of hand-written native AVX2** (`241.7` vs `325.7 MB/s`) even though `cridecoder` has no explicit `wasm32` SIMD intrinsics—LLVM auto-vectorization + Cranelift JIT lowers `v128` ops directly to host SSE/AVX instructions.
2. **Never use `+simd128` under `wasmi`**: even though dynamic instruction count drops (`7.00B -> 6.01B`), software-emulated 128-bit `v128` interpreter slots make `wasmi` **~35–37% slower** (`17.2 -> 11.2 MB/s`). Keep scalar builds when targeting `--features wasm-wasmi`.
3. **Epoch interruption beats instruction-counting fuel under `wasmtime`**: `consume_fuel(true)` costs **~28% throughput** on dense DSP loops (`241.7 -> 174.0 MB/s`). Using a single shared `Condvar`-parked epoch ticker (0% idle CPU, 25 ms active tick) with `epoch_deadline_callback` preserves near-full JIT throughput while enforcing both timeouts and `CancelToken` preemption inside pure-CPU infinite loops within 25 ms.
4. **Chunk-size safety under `wasmi`**: dense HCA decoding burns ~405M–462M instructions per MiB, so `backend_wasmi` caps internal `read_range` chunks to `256 KiB` to avoid tripping the default `500M` per-call fuel budget on large host reads.
5. **External plugin loading**: prebuilt `.wasm` binaries are intentionally **not** checked into Git; plugins are loaded at runtime from `<exe_dir>/plugins/*.wasm`, `<home>/plugins/*.wasm`, or `plugin_file`.
