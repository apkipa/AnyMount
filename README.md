# AnyMount

A declarative, composable, graph-compiled virtual filesystem (**Composable Graph VFS**) engine written in Rust (Edition 2024).

Compose arbitrary DAG pipelines from multiple storage sources, pure-Rust transform operators (archives, QuickBMS-model Rhai scripts, XOR, overlay, combine, filtering, filename sanitization, explicit caches), and mount the resulting views simultaneously through native OS & network sinks (**Windows Dokany 2.x**, **Linux FUSE3**, **Cross-Platform WebDAV**).

---

## Architecture Overview

```text
Sources                 Operators (Composable DAG)                    Sinks
───────                 ──────────────────────────                    ─────
local (NT/IOCP,         unpack (zip / 7z / rar, magic-first,          dokany (Windows 2.x,
       rustix/openat2)          recursive, shared ArchivePool)                dokan2.dll)
memfs (quota-aware) -> unpack_script (cold-path Rhai -> BlobPlan) -> fuse   (Linux FUSE3,
                        xor / sub_range / sub_tree / read_only                fuse3 raw API)
                        overlay (CoW + memory whiteout)               webdav (HTTP/1.1,
                        combine / filter / name_sanitizer                     dav-server)
                        block_cache (W-TinyLFU) / meta_cache (TTL)
```

### Key Design Properties
- **Unified `FsNode` Graph + Flattened `BlobPlan` Data Plane**: Reads flatten through operators into an immutable `BlobPlan` (zero-copy `LogicalRange` folding + L1-tiled `KernelChain` + Sans-I/O `GatherTransform`), executing synchronously with zero heap allocation on `SyncThreadPool` sinks (Dokany) and asynchronously via IOCP / non-blocking pools on `AsyncEventLoop` sinks (FUSE3, WebDAV).
- **Compile-Time Per-Sink Specialization + Shared `StatefulRegistry`**: A single logical DAG can mount to multiple sinks simultaneously (e.g., Windows Dokany + WebDAV, or Linux FUSE3 + WebDAV) while sharing one live `OverlayState`, `ArchivePool`, `BlockCachePool`, or `MemFsState`.
- **Pluggable Format Drivers (`ArchiveFormat`)**: `zip`, `7z`, `rar`, and `script` implement `ArchiveFormat` rather than wrapping separate `FsNode` layers—enabling magic-first dispatch, arbitrary recursive nesting (`outer.7z/inner.zip/deep.rar`), and shared memory budgets inside one `UnpackNode`.
- **Cold-Path Scripting, Native Hot Path**: `unpack_script` runs a sandboxed Rhai script **once** on TOC open (with QuickBMS-style `BinaryReader`, `MEMORY_FILE`, legacy CJK encoding detection, `max_ops`, and cancellation), emitting native zero-copy `BlobPlan`s for hot reads.
- **Minimal `unsafe` Footprint**: 14 of 16 workspace crates enforce `#![forbid(unsafe_code)]`; `unsafe` is strictly isolated to Windows NT FFI (`crates/sources/local/src/nt_io.rs`) and Dokany dynamic FFI (`crates/sinks/dokany`).

---

## Implemented Components (v0.1)

| Category | Type (`TOML`) | Crate | Notes |
| :--- | :--- | :--- | :--- |
| **Sources** | `local` | `anymount-source-local` | Windows native `ntdll!Nt*` + IOCP Proactor; Linux `rustix` `openat2(NO_SYMLINKS \| BENEATH)` + `pread`/`pwrite` + `fstatvfs` |
| | `memfs` | `anymount-source-memfs` | In-memory writable FS with optional `quota` enforcement (`OutOfSpace`) and real `volume_space_hint` |
| **Structure Ops** | `combine` | `anymount-ops` | Multi-prefix mount table with nested shadowing, virtual ancestors, and mountpoint protection (`Busy`) |
| | `overlay` | `anymount-ops` | Multi-layer read-only union or CoW overlay (`upper` + `whiteout = "memory" \| "none"`, `case_policy = "shadow" \| "passthrough"`) |
| | `sub_tree` | `anymount-ops` | Mount a sub-path as a new root |
| | `read_only` | `anymount-ops` | Strip write capabilities |
| | `filter` | `anymount-ops` | `globset` name exclusion, suffix exclusion, `ignore_os_junk` preset |
| | `name_sanitizer` | `anymount-ops` | Cross-platform illegal filename projection (`windows` / `posix_strict`), `fullwidth` (`~<4hex>` disambiguation) or O(1) bijective `percent`, optional `disambiguate_case` |
| **Container Ops** | `unpack` | `anymount-archive` + `zip`/`7z`/`rar` | Fused archive unpacker (`detect = "suffix" \| "magic"`, `recursive`, `encoding = "auto"` with `0x5C`-safe CJK detection, unified `memory_limit`, `toc_budget`, `decode_budget`) |
| | `unpack_script` | `anymount-op-script` | Sandboxed Rhai cold-path binary container unpacker (`script` / `script_file`, `max_ops`) |
| **Byte Ops** | `sub_range` | `anymount-ops` | Zero-copy header-strip / slice (`offset`, optional `len`) |
| | `xor` | `anymount-ops` | Repeating-key XOR (`key_hex`, optional `suffix`, SIMD fast path for 1/2/4/8B keys) |
| **Caches** | `block_cache` | `anymount-op-cache` | Bounded W-TinyLFU `moka` block cache with write-through invalidation |
| | `meta_cache` | `anymount-op-cache` | Bounded TTL `moka` metadata & listing cache with positive/negative expiry |
| **Sinks** | `dokany` | `anymount-sink-dokany` | Windows Dokany 2.x (`dokan2.dll` dynamically loaded via `libloading`, lock-free `sharded-slab` handles, `"auto"` drive letter or empty NTFS dir) |
| | `fuse` | `anymount-sink-fuse` | Linux async FUSE3 (`fuse3::raw::Filesystem`, `NodeKey` `InodeTable`, `sharded-slab` handles, paginated `DirSnapshot`, unprivileged `fusermount3`) |
| | `webdav` | `anymount-sink-webdav` | Cross-platform HTTP/1.1 WebDAV (`dav-server 0.12` + `hyper 1`, streaming GET/PUT, Range, ETag, COPY/MOVE, LOCK/UNLOCK) |

---

## Quick Start

### Build

Requires Rust toolchain with Edition 2024 support.

```bash
# Build with all default features (webdav, dokany, fuse, zip, sevenz, rar, cache, script)
cargo build --release -p anymount-cli

# Minimal build (e.g. WebDAV + ZIP only)
cargo build --release -p anymount-cli --no-default-features --features webdav,zip
```

Optional runtime prerequisites for native OS mounts:
- **Windows (`dokany`)**: Install [Dokany 2.x](https://github.com/dokan-dev/dokany) (`dokan2.dll` is loaded dynamically at runtime; no build-time SDK needed).
- **Linux (`fuse`)**: Ensure `/dev/fuse` and `fusermount3` (`fuse3` package) are available for unprivileged mounts.
- **WebDAV (`webdav`)**: Zero driver prerequisites on any OS.

### CLI Commands

```bash
# Validate syntax, DAG topology, and node/sink parameters without mounting
cargo run -p anymount-cli -- validate examples/repo_preview_webdav.toml

# Inspect compiled DAG topology, inferred capabilities, and per-sink execution models
cargo run -p anymount-cli -- explain examples/repo_preview_webdav.toml

# Driverless offline directory preview of a configured sink
cargo run -p anymount-cli -- ls examples/repo_preview_webdav.toml /

# Start configured sinks in the foreground (Ctrl+C / SIGTERM or external unmount exits cleanly)
cargo run -p anymount-cli -- run examples/memfs_webdav.toml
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
