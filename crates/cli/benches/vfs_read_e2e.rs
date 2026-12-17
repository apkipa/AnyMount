use std::fs;
use std::hint::black_box;
#[cfg(feature = "zip")]
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anymount_core::{
    BlobExecutor, BlobPlan, FsNode, InPlaceKernel, IoCtx, ReadIntoOut, SinkExecModel, VfsPathRef,
    XorRepeatingKeyKernel,
};
use anymount_source_local::{LocalConfig, LocalSource};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};

const FILE_SIZE: usize = 4 * 1024 * 1024; // 4 MiB test file (stays hot in OS Page Cache)
const READ_SIZES: &[(&str, usize)] = &[
    ("4KiB", 4 * 1024),
    ("32KiB", 32 * 1024),
    ("64KiB", 64 * 1024),
    ("1MiB", 1024 * 1024),
];
const KEY_1: [u8; 4] = [0xDE, 0xAD, 0xBE, 0xEF];
const KEY_2: [u8; 4] = [0x13, 0x37, 0xCA, 0xFE];
const ADD_DELTA: u8 = 7;
const ROT_BITS: u32 = 3;

#[cfg(any(
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
struct PageAlignedBuf {
    raw: Vec<u8>,
    offset: usize,
    len: usize,
}

#[cfg(any(
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
impl PageAlignedBuf {
    fn new(len: usize) -> Self {
        let raw = vec![0u8; len + 4096];
        let ptr = raw.as_ptr() as usize;
        let offset = (4096 - (ptr & 4095)) & 4095;
        Self { raw, offset, len }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.raw[self.offset..self.offset + self.len]
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let base = if cfg!(windows) {
            std::env::temp_dir()
        } else {
            PathBuf::from("/tmp")
        };
        let dir = base.join(format!("anymount_bench_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create bench temp dir");
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
struct AddByteKernel(u8);

impl InPlaceKernel for AddByteKernel {
    fn apply(&self, _logical_offset: u64, buf: &mut [u8]) {
        let d = self.0;
        for b in buf.iter_mut() {
            *b = b.wrapping_add(d);
        }
    }

    fn name(&self) -> &'static str {
        "add_byte_aot"
    }
}

#[derive(Debug)]
struct RotateLeftKernel(u32);

impl InPlaceKernel for RotateLeftKernel {
    fn apply(&self, _logical_offset: u64, buf: &mut [u8]) {
        let bits = self.0;
        for b in buf.iter_mut() {
            *b = b.rotate_left(bits);
        }
    }

    fn name(&self) -> &'static str {
        "rotate_left_aot"
    }
}

/// Bench-only historical reference for the removed 256-byte scalar LUT lowering.
#[derive(Debug)]
struct LegacyLut256Kernel([u8; 256]);

impl LegacyLut256Kernel {
    fn add_then_rot(delta: u8, rot: u32) -> Self {
        let mut lut = [0u8; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            *slot = (i as u8).wrapping_add(delta).rotate_left(rot);
        }
        Self(lut)
    }
}

impl InPlaceKernel for LegacyLut256Kernel {
    fn apply(&self, _logical_offset: u64, buf: &mut [u8]) {
        let lut = &self.0;
        for b in buf.iter_mut() {
            *b = lut[*b as usize];
        }
    }

    fn name(&self) -> &'static str {
        "legacy_lut_256"
    }
}

/// Ideal single-pass hand-fused SIMD kernel (theoretical ceiling of future Cranelift/Wasmtime JIT).
#[derive(Debug)]
struct IdealFused4OpKernel;

impl InPlaceKernel for IdealFused4OpKernel {
    fn apply(&self, logical_offset: u64, buf: &mut [u8]) {
        let start = (logical_offset & 3) as usize;
        let mut p1 = [0u8; 16];
        let mut p2 = [0u8; 16];
        for i in 0..16 {
            p1[i] = KEY_1[(start + i) & 3];
            p2[i] = KEY_2[(start + i) & 3];
        }
        let (chunks, rem) = buf.as_chunks_mut::<16>();
        for chunk in chunks {
            for i in 0..16 {
                let v = (chunk[i] ^ p1[i]).wrapping_add(ADD_DELTA);
                chunk[i] = v.rotate_left(ROT_BITS) ^ p2[i];
            }
        }
        for (i, b) in rem.iter_mut().enumerate() {
            let v = (*b ^ p1[i]).wrapping_add(ADD_DELTA);
            *b = v.rotate_left(ROT_BITS) ^ p2[i];
        }
    }

    fn name(&self) -> &'static str {
        "ideal_fused_4op"
    }
}

/// Production refactored `KernelChain` (4 independent `InPlaceKernel`s with built-in 32 KiB L1 tiling).
fn attach_prod_4op(plan: &BlobPlan) -> BlobPlan {
    plan.with_kernel(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_1.as_slice())).unwrap(),
    ))
    .with_kernel(Arc::new(AddByteKernel(ADD_DELTA)))
    .with_kernel(Arc::new(RotateLeftKernel(ROT_BITS)))
    .with_kernel(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_2.as_slice())).unwrap(),
    ))
}

fn attach_legacy_lut_4op(plan: &BlobPlan) -> BlobPlan {
    plan.with_kernel(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_1.as_slice())).unwrap(),
    ))
    .with_kernel(Arc::new(LegacyLut256Kernel::add_then_rot(
        ADD_DELTA, ROT_BITS,
    )))
    .with_kernel(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(KEY_2.as_slice())).unwrap(),
    ))
}

#[cfg(feature = "zip")]
fn build_zip_deflate(name: &str, raw: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(raw).unwrap();
    let comp = enc.finish().unwrap();

    let mut out = Vec::new();
    let nb = name.as_bytes();
    out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(nb);
    out.extend_from_slice(&comp);

    let cd_offset = out.len() as u32;
    let mut cd = Vec::new();
    cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&8u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
    cd.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(nb);
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Benchmarks real OS Page Cache `SyncLocal` (`NtReadFile` on Windows, `pread` on Linux) + `BlobExecutor::read_into`.
fn bench_sync_local_read_into(c: &mut Criterion) {
    let temp = TempDirGuard::new("sync_local");
    let payload: Vec<u8> = (0..FILE_SIZE)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 3)) & 0xFF) as u8)
        .collect();
    fs::write(temp.0.join("data.bin"), &payload).unwrap();

    #[cfg(feature = "zip")]
    {
        let zip_bytes = build_zip_deflate("data.bin", &payload);
        fs::write(temp.0.join("packed.zip"), &zip_bytes).unwrap();
    }

    let local = Arc::new(
        LocalSource::bind(
            LocalConfig {
                root: temp.0.clone(),
                writable: false,
                block_symlinks: false,
                scope_tag: 1,
            },
            SinkExecModel::SyncThreadPool,
            #[cfg(windows)]
            None,
        )
        .unwrap(),
    );

    let ctx = IoCtx::default();
    let (_, raw_plan) = futures_lite::future::block_on(
        local.open_read(&ctx, VfsPathRef::from_canonical("data.bin").unwrap()),
    )
    .unwrap();
    let fused_plan = raw_plan.with_kernel(Arc::new(IdealFused4OpKernel));
    let prod_plan = attach_prod_4op(&raw_plan);
    let legacy_lut_plan = attach_legacy_lut_4op(&raw_plan);

    // Warm up OS Page Cache before timing!
    let mut dst = vec![0u8; 1024 * 1024];
    for chunk_off in (0..FILE_SIZE).step_by(dst.len()) {
        let _ = BlobExecutor::read_into(&raw_plan, &ctx, chunk_off as u64, &mut dst).unwrap();
    }

    // Verify all transformed plans match bit-for-bit on first 64 KiB
    let mut a = vec![0u8; 65536];
    let mut b_buf = vec![0u8; 65536];
    let mut c_buf = vec![0u8; 65536];
    assert!(matches!(
        BlobExecutor::read_into(&fused_plan, &ctx, 0, &mut a).unwrap(),
        ReadIntoOut::Filled(65536)
    ));
    assert!(matches!(
        BlobExecutor::read_into(&prod_plan, &ctx, 0, &mut b_buf).unwrap(),
        ReadIntoOut::Filled(65536)
    ));
    assert!(matches!(
        BlobExecutor::read_into(&legacy_lut_plan, &ctx, 0, &mut c_buf).unwrap(),
        ReadIntoOut::Filled(65536)
    ));
    assert_eq!(a, b_buf);
    assert_eq!(a, c_buf);

    #[cfg(feature = "zip")]
    let zip_plan = {
        let pool = anymount_archive::ArchivePool::new(16 * 1024 * 1024, 0);
        let unpack = anymount_archive::UnpackNode::new(
            Arc::clone(&local) as Arc<dyn FsNode>,
            vec![Arc::new(anymount_op_zip::ZipFormat::new())],
            pool,
            2,
        );
        let (_, p) = futures_lite::future::block_on(
            unpack.open_read(&ctx, VfsPathRef::from_canonical("packed.zip/data.bin").unwrap()),
        )
        .unwrap();
        p
    };

    let mut group = c.benchmark_group("vfs_sync_local_pagecache");
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_millis(1500));

    for &(label, size) in READ_SIZES {
        group.throughput(Throughput::Bytes(size as u64));
        let slice = &mut dst[..size];

        group.bench_with_input(BenchmarkId::new("0_raw_local", label), &size, |b, _| {
            b.iter(|| {
                let r = BlobExecutor::read_into(&raw_plan, &ctx, 0, black_box(slice)).unwrap();
                black_box(r);
            });
        });
        group.bench_with_input(
            BenchmarkId::new("1_ideal_jit_fused", label),
            &size,
            |b, _| {
                b.iter(|| {
                    let r = BlobExecutor::read_into(&fused_plan, &ctx, 0, black_box(slice)).unwrap();
                    black_box(r);
                });
            },
        );
        group.bench_with_input(
            BenchmarkId::new("2_prod_kernel_chain_l1_32k", label),
            &size,
            |b, _| {
                b.iter(|| {
                    let r = BlobExecutor::read_into(&prod_plan, &ctx, 0, black_box(slice)).unwrap();
                    black_box(r);
                });
            },
        );
        group.bench_with_input(
            BenchmarkId::new("3_legacy_lut_256_ref", label),
            &size,
            |b, _| {
                b.iter(|| {
                    let r =
                        BlobExecutor::read_into(&legacy_lut_plan, &ctx, 0, black_box(slice)).unwrap();
                    black_box(r);
                });
            },
        );

        #[cfg(feature = "zip")]
        if size <= 64 * 1024 {
            group.bench_with_input(
                BenchmarkId::new("4_zip_deflate_ref", label),
                &size,
                |b, _| {
                    b.iter(|| {
                        let r = BlobExecutor::read_into(&zip_plan, &ctx, 0, black_box(slice))
                            .unwrap();
                        black_box(r);
                    });
                },
            );
        }
    }
    group.finish();
}

#[cfg(any(
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
))]
mod mount_bench_fs {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use anymount_core::{Capabilities, MaybeAsync, Mutability, NodeMeta, VfsError, VfsResult};

    pub struct BenchMountFs {
        pub upstream: Arc<dyn FsNode>,
        pub read_hits: Arc<AtomicU64>,
    }

    #[cfg(windows)]
    struct CountingSyncLeaf {
        inner: BlobPlan,
        hits: Arc<AtomicU64>,
    }

    #[cfg(windows)]
    impl anymount_core::SyncBlobReader for CountingSyncLeaf {
        fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
            self.hits.fetch_add(1, Ordering::Relaxed);
            match BlobExecutor::read_into(&self.inner, ctx, offset, dst)? {
                ReadIntoOut::Filled(n) => Ok(n),
                ReadIntoOut::Pending(fut) => {
                    let bytes = futures_lite::future::block_on(fut)?;
                    let n = bytes.len().min(dst.len());
                    dst[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
            }
        }
    }

    #[cfg(unix)]
    struct CountingAsyncLeaf {
        inner: BlobPlan,
        hits: Arc<AtomicU64>,
    }

    #[cfg(unix)]
    impl anymount_core::BlobReader for CountingAsyncLeaf {
        fn read_owned(
            &self,
            ctx: &IoCtx,
            offset: u64,
            len: usize,
        ) -> MaybeAsync<VfsResult<anymount_core::Bytes>> {
            self.hits.fetch_add(1, Ordering::Relaxed);
            BlobExecutor::read_owned(&self.inner, ctx, offset, len)
        }
    }

    impl FsNode for BenchMountFs {
        fn capabilities(&self) -> Capabilities {
            let mut c = self.upstream.capabilities();
            c.mutability = Mutability::ReadOnly;
            c
        }

        fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            if path.is_root() {
                return self.upstream.lookup(ctx, path);
            }
            let name = path.as_str();
            let tag: u64 = match name {
                "raw.bin" => 11,
                "fused.bin" => 12,
                "prod_l1.bin" => 13,
                "legacy_lut.bin" => 14,
                _ => return MaybeAsync::ready(Err(VfsError::not_found(name))),
            };
            let owned_name: Arc<str> = Arc::from(name);
            self.upstream
                .lookup(ctx, VfsPathRef::from_canonical("data.bin").unwrap())
                .map(move |res| {
                    res.map(|mut m| {
                        m.canonical_name = owned_name;
                        m.key = m.key.derive(tag);
                        m
                    })
                })
        }

        fn list(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
            _limit: Option<usize>,
        ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
            if !path.is_root() {
                return MaybeAsync::ready(Err(VfsError::not_found(path.as_str())));
            }
            self.upstream
                .lookup(ctx, VfsPathRef::from_canonical("data.bin").unwrap())
                .map(|res| {
                    res.map(|base| {
                        [
                            ("raw.bin", 11u64),
                            ("fused.bin", 12),
                            ("prod_l1.bin", 13),
                            ("legacy_lut.bin", 14),
                        ]
                        .into_iter()
                        .map(|(n, tag)| {
                            let mut m = base.clone();
                            m.canonical_name = Arc::from(n);
                            m.key = m.key.derive(tag);
                            m
                        })
                        .collect()
                    })
                })
        }

        fn open_read(
            &self,
            ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            let name = path.as_str().to_string();
            let tag: u64 = match name.as_str() {
                "raw.bin" => 11,
                "fused.bin" => 12,
                "prod_l1.bin" => 13,
                "legacy_lut.bin" => 14,
                _ => return MaybeAsync::ready(Err(VfsError::not_found(name))),
            };
            let hits = Arc::clone(&self.read_hits);
            self.upstream
                .open_read(ctx, VfsPathRef::from_canonical("data.bin").unwrap())
                .map(move |res| {
                    res.and_then(|(mut m, base)| {
                        m.canonical_name = Arc::from(name.as_str());
                        m.key = m.key.derive(tag);
                        let range = anymount_core::LogicalRange {
                            base_offset: 0,
                            len: base.range().len,
                        };
                        #[cfg(windows)]
                        let counted = BlobPlan::from_sync_reader(
                            Arc::new(CountingSyncLeaf { inner: base, hits }),
                            range,
                        );
                        #[cfg(unix)]
                        let counted = BlobPlan::from_reader(
                            Arc::new(CountingAsyncLeaf { inner: base, hits }),
                            range,
                        );
                        let plan = match name.as_str() {
                            "raw.bin" => counted,
                            "fused.bin" => counted.with_kernel(Arc::new(IdealFused4OpKernel)),
                            "prod_l1.bin" => attach_prod_4op(&counted),
                            "legacy_lut.bin" => attach_legacy_lut_4op(&counted),
                            _ => return Err(VfsError::not_found(name)),
                        };
                        Ok((m, plan))
                    })
                })
        }

        fn volume_space_hint(
            &self,
            ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            self.upstream
                .volume_space_hint(ctx)
                .map(|opt| opt.map(anymount_core::VolumeSpace::as_read_only))
        }
    }
}

/// Real live Windows Dokany 2.x mounted drive read benchmark (`FILE_FLAG_NO_BUFFERING`).
#[cfg(all(windows, feature = "dokany"))]
fn bench_live_dokany_mount(c: &mut Criterion) {
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use anymount_core::CancelToken;
    use anymount_sink_dokany::{DokanyConfig, DokanySink};
    use mount_bench_fs::BenchMountFs;

    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;

    let temp = TempDirGuard::new("dokany_bench");
    let payload: Vec<u8> = (0..FILE_SIZE)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 3)) & 0xFF) as u8)
        .collect();
    fs::write(temp.0.join("data.bin"), &payload).unwrap();

    let local = Arc::new(
        LocalSource::bind(
            LocalConfig {
                root: temp.0.clone(),
                writable: false,
                block_symlinks: false,
                scope_tag: 10,
            },
            SinkExecModel::SyncThreadPool,
            None,
        )
        .unwrap(),
    );
    let read_hits = Arc::new(AtomicU64::new(0));
    let root: Arc<dyn FsNode> = Arc::new(BenchMountFs {
        upstream: local,
        read_hits: Arc::clone(&read_hits),
    });

    let cancel = CancelToken::new();
    let cfg = DokanyConfig {
        mountpoint: "auto".to_string(),
        volume_label: "AnyMountBench".to_string(),
        write_protect: true,
        ..DokanyConfig::default()
    };
    let mut drive = DokanySink::start(root, cfg, cancel.child()).expect("mount Dokany bench drive");
    let mp = PathBuf::from(drive.mount_point());

    let mut aligned = PageAlignedBuf::new(1024 * 1024);
    let variants = [
        ("0_raw_dokany", "raw.bin"),
        ("1_ideal_jit_fused", "fused.bin"),
        ("2_prod_kernel_chain_l1_32k", "prod_l1.bin"),
        ("3_legacy_lut_256_ref", "legacy_lut.bin"),
    ];

    let mut files: Vec<(&str, File)> = variants
        .iter()
        .map(|&(name, fname)| {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_NO_BUFFERING)
                .open(mp.join(fname))
                .expect("open Dokany file with FILE_FLAG_NO_BUFFERING");
            (name, f)
        })
        .collect();

    let before = read_hits.load(Ordering::Relaxed);
    files[0].1.seek(SeekFrom::Start(0)).unwrap();
    files[0].1.read_exact(&mut aligned.as_mut_slice()[..4096]).unwrap();
    files[0].1.seek(SeekFrom::Start(0)).unwrap();
    files[0].1.read_exact(&mut aligned.as_mut_slice()[..4096]).unwrap();
    let after = read_hits.load(Ordering::Relaxed);
    assert!(
        after >= before + 2,
        "expected unbuffered Dokany reads to hit user-space (delta={})",
        after - before
    );

    let mut group = c.benchmark_group("live_dokany_unbuffered_read");
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_millis(1500));

    for &(label, size) in READ_SIZES {
        group.throughput(Throughput::Bytes(size as u64));
        let buf = &mut aligned.as_mut_slice()[..size];
        for (vname, file) in &mut files {
            group.bench_with_input(BenchmarkId::new(*vname, label), &size, |b, _| {
                b.iter(|| {
                    file.seek(SeekFrom::Start(0)).unwrap();
                    file.read_exact(black_box(buf)).unwrap();
                });
            });
        }
    }
    group.finish();

    drop(files);
    cancel.cancel();
    drive.unmount();
}

/// Real live Linux FUSE3 mounted filesystem read benchmark (`O_DIRECT`, pure async leaf).
#[cfg(all(target_os = "linux", feature = "fuse"))]
fn bench_live_fuse_mount(c: &mut Criterion) {
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use anymount_core::CancelToken;
    use anymount_sink_fuse::{FuseConfig, FuseSink};
    use mount_bench_fs::BenchMountFs;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let temp = TempDirGuard::new("fuse_bench");
    let data_dir = temp.0.join("data");
    let mnt_dir = temp.0.join("mnt");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&mnt_dir).unwrap();

    let payload: Vec<u8> = (0..FILE_SIZE)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 3)) & 0xFF) as u8)
        .collect();
    fs::write(data_dir.join("data.bin"), &payload).unwrap();

    let local = Arc::new(
        LocalSource::bind(
            LocalConfig {
                root: data_dir,
                writable: false,
                block_symlinks: false,
                scope_tag: 20,
            },
            SinkExecModel::AsyncEventLoop,
        )
        .unwrap(),
    );
    let read_hits = Arc::new(AtomicU64::new(0));
    let root: Arc<dyn FsNode> = Arc::new(BenchMountFs {
        upstream: local,
        read_hits: Arc::clone(&read_hits),
    });

    let cancel = CancelToken::new();
    let cfg = FuseConfig {
        mountpoint: mnt_dir.clone(),
        fs_name: "anymount_bench".to_string(),
        read_only: true,
        allow_other: false,
        unprivileged: true,
        nonempty: false,
        attr_ttl_ms: 0,
    };
    let fuse = rt
        .block_on(FuseSink::start(root, cfg, cancel.child()))
        .expect("mount live FUSE3 bench");

    let mut aligned = PageAlignedBuf::new(1024 * 1024);
    let variants = [
        ("0_raw_fuse3", "raw.bin"),
        ("1_ideal_jit_fused", "fused.bin"),
        ("2_prod_kernel_chain_l1_32k", "prod_l1.bin"),
        ("3_legacy_lut_256_ref", "legacy_lut.bin"),
    ];

    #[cfg(target_arch = "x86_64")]
    const LINUX_O_DIRECT: i32 = 0o40000;
    #[cfg(target_arch = "aarch64")]
    const LINUX_O_DIRECT: i32 = 0o200000;

    let mut files: Vec<(&str, File)> = variants
        .iter()
        .map(|&(name, fname)| {
            let f = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(LINUX_O_DIRECT)
                .open(mnt_dir.join(fname))
                .expect("open FUSE3 file with O_DIRECT");
            (name, f)
        })
        .collect();

    let before = read_hits.load(Ordering::Relaxed);
    files[0].1.seek(SeekFrom::Start(0)).unwrap();
    files[0].1.read_exact(&mut aligned.as_mut_slice()[..4096]).unwrap();
    files[0].1.seek(SeekFrom::Start(0)).unwrap();
    files[0].1.read_exact(&mut aligned.as_mut_slice()[..4096]).unwrap();
    let after = read_hits.load(Ordering::Relaxed);
    assert!(
        after >= before + 2,
        "expected O_DIRECT FUSE3 reads to hit user-space (delta={})",
        after - before
    );

    let mut group = c.benchmark_group("live_fuse3_direct_read");
    group.warm_up_time(Duration::from_millis(400));
    group.measurement_time(Duration::from_millis(1500));

    for &(label, size) in READ_SIZES {
        group.throughput(Throughput::Bytes(size as u64));
        let buf = &mut aligned.as_mut_slice()[..size];
        for (vname, file) in &mut files {
            group.bench_with_input(BenchmarkId::new(*vname, label), &size, |b, _| {
                b.iter(|| {
                    file.seek(SeekFrom::Start(0)).unwrap();
                    file.read_exact(black_box(buf)).unwrap();
                });
            });
        }
    }
    group.finish();

    drop(files);
    cancel.cancel();
    rt.block_on(fuse.unmount()).expect("unmount FUSE3 bench");
}

#[cfg(all(windows, feature = "dokany"))]
criterion_group!(benches, bench_sync_local_read_into, bench_live_dokany_mount);

#[cfg(all(target_os = "linux", feature = "fuse"))]
criterion_group!(benches, bench_sync_local_read_into, bench_live_fuse_mount);

#[cfg(not(any(
    all(windows, feature = "dokany"),
    all(target_os = "linux", feature = "fuse")
)))]
criterion_group!(benches, bench_sync_local_read_into);

criterion_main!(benches);
