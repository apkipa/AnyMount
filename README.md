# AnyMount

A declarative, composable, graph-compiled virtual filesystem (**Composable Graph VFS**) engine written in Rust (Edition 2024), with an optional background daemon, desktop tray shell, and embedded visual graph WebUI.

Compose arbitrary DAG pipelines from storage sources and transform operators (fused archive unpacking, Unity & CRIWARE media demuxing, sandboxed WebAssembly transcoders, zero-copy virtual Matroska remuxing, QuickBMS-model Rhai scripts, XOR, overlay, combine, filtering, filename sanitization, explicit caches), and mount the resulting views simultaneously through native OS & network sinks (**Windows Dokany 2.x**, **Linux FUSE3**, **Cross-Platform WebDAV**).

---

## Architecture Overview

```text
Sources                 Operators (Composable DAG)                    Sinks
───────                 ──────────────────────────                    ─────
local (NT/IOCP,         unpack (zip / 7z / rar / unityfs /            dokany (Windows 2.x,
       rustix/openat2)          unity_assets / cri_afs2 / cri_acb /           dokan2.dll)
memfs (quota-aware) ->          cri_usm, recursive + Path Rules)   -> fuse   (Linux FUSE3,
                        unpack_script (cold-path Rhai -> BlobPlan)            fuse3 raw API)
                        wasm (Wasmtime JIT File->File plugins:        webdav (HTTP/1.1,
                              hca_wav, adx_wav, custom .wasm)                 dav-server)
                        mux_mkv (zero-copy virtual .mkv remuxer)
                        xor / sub_range / sub_tree / read_only
                        overlay (CoW + memory whiteout)
                        combine / filter / name_sanitizer
                        block_cache (W-TinyLFU) / meta_cache (TTL)
```

### Key Design Properties
- **Unified `FsNode` Graph + Flattened `BlobPlan` Data Plane**: Reads flatten through operators into an immutable `BlobPlan` (zero-copy `LogicalRange` folding + L1-tiled `KernelChain` + Sans-I/O `GatherTransform`), executing synchronously with zero heap allocation on `SyncThreadPool` sinks (Dokany) and asynchronously via IOCP / non-blocking pools on `AsyncEventLoop` sinks (FUSE3, WebDAV).
- **Compile-Time Per-Sink Specialization + Shared `StatefulRegistry`**: A single logical DAG can mount to multiple sinks simultaneously (e.g., Windows Dokany + WebDAV, or Linux FUSE3 + WebDAV) while sharing one live `OverlayState`, `ArchivePool`, `BlockCachePool`, `WasmProbePool`, `MkvIndexPool`, or `MemFsState` across hot reloads.
- **Pluggable Format Drivers (`ArchiveFormat`) & Metadata Pass-Through**: `zip`, `7z`, `rar`, `unityfs`, `unity_assets`, `cri_afs2`, `cri_acb`, `cri_usm`, and `script` implement `ArchiveFormat` inside one fused `UnpackNode`—supporting magic-first dispatch, arbitrary recursive nesting, password pools, shared memory budgets, and `NodeMeta::attrs` propagation (e.g., `cri.subkey`, `video.width`/`height`/`fps`).
- **Cascading Path Rules (`[[nodes.<id>.rules]]`)**: `unpack`, `xor`, `wasm`, and `mux_mkv` share a unified `PathRuleSet` glob/regex override engine so heavy operations (magic header probing, nested recursion, per-path keys, content-based MKV detection) stay tightly scoped without breaking lazy whole-drive mounts.
- **External Sandboxed WASM Plugins (`wasm`)**: Standalone `.wasm` modules (loaded from adjacent `plugins/` or `<home>/plugins/`) self-describe via an `"anymount.descriptor"` custom section (zero-JIT discovery + dynamic UI params) and execute in Wasmtime/Cranelift with SIMD, affinity-pooled random access, `get_attr`, and bounded host KV caching (`kv_get`/`kv_cas`).
- **Minimal `unsafe` Footprint**: 17 of 23 workspace crates enforce `#![forbid(unsafe_code)]` via `[workspace.lints.rust]`; `unsafe` is strictly isolated to OS/FFI boundaries (`local` Windows NT I/O, `dokan2-dl` + `dokany` FFI, `flate-seek` zlib FFI, and CLI/app startup).

---

## Implemented Components

| Category | Type (`TOML`) | Crate / Plugin | Notes |
| :--- | :--- | :--- | :--- |
| **Sources** | `local` | `anymount-source-local` | Windows native `ntdll!Nt*` + IOCP Proactor; Linux `rustix` `openat2(NO_SYMLINKS \| BENEATH)` + `pread`/`pwrite` + `fstatvfs` |
| | `memfs` | `anymount-source-memfs` | In-memory writable FS with optional `quota` enforcement (`OutOfSpace`) and real `volume_space_hint` |
| **Structure Ops** | `combine` | `anymount-ops` | Multi-prefix mount table with nested shadowing, virtual ancestors, and mountpoint protection (`Busy`) |
| | `overlay` | `anymount-ops` | Multi-layer read-only union or CoW overlay (`upper` + `whiteout = "memory" \| "none"`, `case_policy = "shadow" \| "passthrough"`) |
| | `sub_tree` | `anymount-ops` | Mount a sub-path as a new root |
| | `read_only` | `anymount-ops` | Strip write capabilities |
| | `filter` | `anymount-ops` | `globset` name exclusion, suffix exclusion, `ignore_os_junk` preset |
| | `name_sanitizer` | `anymount-ops` | Cross-platform illegal filename projection (`windows` / `posix_strict`), `fullwidth` (`~<4hex>` disambiguation) or O(1) bijective `percent`, optional `disambiguate_case` |
| **Container Ops** | `unpack` | `anymount-archive` + format drivers | Fused archive unpacker (`detect = "suffix" \| "magic"`, `recursive`, `encoding = "auto"` with `0x5C`-safe CJK detection, password pools, `[[rules]]`, unified `ArchivePool`). Drivers: `zip`, `7z`, `rar`, `unityfs` (UnityFS `.bundle`/`.unity3d`), `unity_assets` (serialized assets + `Texture2D` `.bmp`/raw export), `cri_afs2` (`.awb`), `cri_acb` (`.acb` + sibling `.awb` + `cri.subkey`), `cri_usm` (Sofdec2 `.usm` zero-copy demuxer with VP9 key auto-recovery & `@SFA` audio decryption) |
| | `unpack_script` | `anymount-op-script` | Sandboxed Rhai cold-path binary container unpacker (`script` / `script_file`, `max_ops`) |
| **Media / Transcode** | `wasm` | `anymount-op-wasm` + `plugins/` | Sandboxed Wasmtime (optional `wasm-wasmi`) `File -> File` transcoder with `[[rules]]`, `WasmProbePool`, and external `.wasm` plugins: `hca_wav` (CRI HCA → WAV with analytical Type 56 key recovery & KV cache) and `adx_wav` (CRI ADX → WAV, bit-exact with `smpl` loops & Type 8/9 decryption) |
| | `mux_mkv` | `anymount-op-mkv` | Zero-copy virtual Matroska (`.mkv`) remuxer for `.ivf` (VP9/VP8/AV1) or `.h264` Annex-B + PCM `.wav` with seekable `SeekHead`/`Cues`, `layout = "collapse" \| "keep_tracks" \| "inside"`, `detect = "suffix" \| "content"`, and `[[rules]]` |
| **Byte Ops** | `sub_range` | `anymount-ops` | Zero-copy header-strip / slice (`offset`, optional `len`) |
| | `xor` | `anymount-ops` | Repeating-key XOR (`key_hex`, optional `suffix`, SIMD fast path for 1/2/4/8B keys, `[[rules]]`) |
| **Caches** | `block_cache` | `anymount-op-cache` | Bounded W-TinyLFU `moka` block cache with write-through invalidation |
| | `meta_cache` | `anymount-op-cache` | Bounded TTL `moka` metadata & listing cache with positive/negative expiry |
| **Sinks** | `dokany` | `anymount-sink-dokany` | Windows Dokany 2.x (`dokan2.dll` dynamically loaded via `libloading`, lock-free `sharded-slab` handles, `"auto"` drive letter or empty NTFS dir) |
| | `fuse` | `anymount-sink-fuse` | Linux async FUSE3 (`fuse3::raw::Filesystem`, `NodeKey` `InodeTable`, `sharded-slab` handles, paginated `DirSnapshot`, unprivileged `fusermount3`) |
| | `webdav` | `anymount-sink-webdav` | Cross-platform HTTP/1.1 WebDAV (`dav-server 0.12` + `hyper 1`, streaming GET/PUT, Range, ETag, COPY/MOVE, LOCK/UNLOCK) |
| **Control Plane / UI** | `anymount`, `anymount-app` | `anymount-cli`, `anymount-app`, `webui/` | Background daemon (`adbd`-style auto-bootstrap), hot-reload, live metrics/SSE logs, embedded Svelte 5 visual node-graph WebUI, and desktop tray launcher |

---

## Quick Start

### Build

Requires a Rust toolchain with Edition 2024 support. To auto-build and stage the bundled external WASM plugins (`hca_wav.wasm`, `adx_wav.wasm`) next to the binary, add the `wasm32-unknown-unknown` target once (`rustup target add wasm32-unknown-unknown`).

```bash
# Build CLI + desktop tray app with all default features
# (daemon, webui, webdav, dokany, fuse, zip, sevenz, rar, cache, script, unity, cri, mkv, wasm, mimalloc)
cargo build --release -p anymount-cli -p anymount-app

# Minimal CLI build (e.g. WebDAV + ZIP only, no WebUI/daemon/WASM)
cargo build --release -p anymount-cli --no-default-features --features webdav,zip
```

Optional runtime prerequisites for native OS mounts:
- **Windows (`dokany`)**: Install [Dokany 2.x](https://github.com/dokan-dev/dokany) (`dokan2.dll` is loaded dynamically at runtime; no build-time SDK needed).
- **Linux (`fuse`)**: Ensure `/dev/fuse` and `fusermount3` (`fuse3` package) are available for unprivileged mounts.
- **WebDAV (`webdav`)**: Zero driver prerequisites on any OS.

### CLI Commands

```bash
# Validate syntax, DAG topology, and node/sink parameters without mounting
anymount validate examples/repo_preview_webdav.toml

# Inspect registered nodes/sinks, format options, or discovered WASM plugins
anymount schema
anymount schema unpack
anymount schema wasm

# Inspect compiled DAG topology, inferred capabilities, and per-sink execution models
anymount explain examples/repo_preview_webdav.toml

# Driverless offline directory preview of a configured sink or node
anymount ls examples/repo_preview_webdav.toml /

# Run a graph in the background daemon (or pass -f / --foreground for blocking foreground mode)
anymount run examples/memfs_webdav.toml -f

# Manage background daemon graphs and open the embedded visual WebUI
anymount ps -a
anymount reload my-graph
anymount ui
```

### Runnable Examples

All configs in [`examples/`](examples/) pass `anymount validate` and `anymount explain` directly from the repository root:

- [`examples/memfs_webdav.toml`](examples/memfs_webdav.toml) — Zero-prerequisite writable `memfs` (with quota) served over WebDAV.
- [`examples/repo_preview_webdav.toml`](examples/repo_preview_webdav.toml) — Read-only local directory preview with OS-junk filtering, Windows filename sanitization, TTL metadata caching, and WebDAV.
- [`examples/archive_overlay_windows.toml`](examples/archive_overlay_windows.toml) — Archive unpacking (`zip` / `7z` / `rar`) + `block_cache` + `xor` + CoW `overlay` + `combine` dual-mounted to Windows Dokany + WebDAV.
- [`examples/archive_overlay_linux.toml`](examples/archive_overlay_linux.toml) — Archive unpacking + `block_cache` + CoW `overlay` + `combine` dual-mounted to Linux FUSE3 + WebDAV.
- [`examples/script_unpack_demo.toml`](examples/script_unpack_demo.toml) — QuickBMS-model inline Rhai `unpack_script` container parser emitting native zero-copy `BlobPlan`s.

---

## Testing & Benchmarks

```bash
# Strict lint check across the entire workspace
cargo clippy --workspace --all-targets -- -D warnings

# Run all unit, integration, and live sink E2E tests
# (Windows runs live Dokany + WebDAV E2E when dokan2.dll is installed;
#  Linux runs live FUSE3 + WebDAV E2E when /dev/fuse + fusermount3 are available)
cargo test --workspace --all-targets
```

Detailed design specification, scripting guide, and benchmark measurements:
- Architecture & RFC Specification: [`docs/DESIGN.md`](docs/DESIGN.md)
- `unpack_script` (Rhai) Scripting Reference: [`docs/SCRIPTING.md`](docs/SCRIPTING.md)
- Kernel Pipeline & Live OS Mount Benchmark Report: [`bench/KERNEL_FUSION_BENCH.md`](bench/KERNEL_FUSION_BENCH.md)

---

## License

Dual-licensed under **MIT** or **Apache-2.0** (see `Cargo.toml`). Dokany 2.x (`dokan2.dll`, LGPLv3) is loaded dynamically at runtime via `libloading` and is gated behind the optional `dokany` Cargo feature.
