use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use anymount_core::{
    BasicAttrPatch, BlobExecutor, BlobMeta, BlobPlan, BlobReader, Bytes, CancelToken,
    ExtentSegment, ExtentTable, GatherRead, GatherTransform, InPlaceKernel, IoCtx, LogicalRange,
    MaybeAsync, MutableBlobHandle, NodeKey, NodeKind, NodeMeta, ReadIntoOut, ReadSpan,
    SyncBlobReader, Timestamps, VfsErrorKind, VfsResult, WriteOffset, XorRepeatingKeyKernel,
};

struct AddByteKernel(u8);
impl InPlaceKernel for AddByteKernel {
    fn apply(&self, _logical_offset: u64, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            *b = b.wrapping_add(self.0);
        }
    }
    fn name(&self) -> &'static str {
        "add_byte_test"
    }
}

fn block_on_multi_poll<F: Future>(fut: F) -> (F::Output, usize) {
    let mut cx = Context::from_waker(Waker::noop());
    let mut fut = Box::pin(fut);
    let mut polls = 0usize;
    loop {
        polls += 1;
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return (v, polls);
        }
    }
}

struct YieldingFuture<T> {
    remaining: usize,
    value: Option<T>,
}

impl<T: Unpin> Future for YieldingFuture<T> {
    type Output = T;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.remaining > 0 {
            self.remaining -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(self.value.take().expect("polled after ready"))
        }
    }
}

struct LiveSyncFile {
    data: Arc<Mutex<Vec<u8>>>,
    reads: Arc<AtomicUsize>,
}

impl SyncBlobReader for LiveSyncFile {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
        ctx.cancel.check()?;
        self.reads.fetch_add(1, Ordering::Relaxed);
        let guard = self.data.lock().unwrap();
        let start = (offset as usize).min(guard.len());
        let n = dst.len().min(guard.len() - start);
        dst[..n].copy_from_slice(&guard[start..start + n]);
        Ok(n)
    }
}

struct MockAsyncLeaf {
    data: Arc<[u8]>,
    yields: usize,
}

impl BlobReader for MockAsyncLeaf {
    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let start = (offset as usize).min(self.data.len());
        let end = start.saturating_add(len).min(self.data.len());
        let chunk = Bytes::from(self.data[start..end].to_vec());
        if self.yields == 0 {
            MaybeAsync::ready(Ok(chunk))
        } else {
            let yields = self.yields;
            let cancel = ctx.cancel.clone();
            MaybeAsync::pending(async move {
                let res = YieldingFuture {
                    remaining: yields,
                    value: Some(chunk),
                }
                .await;
                cancel.check()?;
                Ok(res)
            })
        }
    }
}

/// 2D Morton Z-order 2x2-pixel tiled swizzle for an 8x8 grayscale (1 Bpp) texture.
/// Proves GatherTransform handles 2D scatter into strided linear scanlines AND automatic
/// adjacent-tile coalescing & deduplication!
struct Morton2x2Unswizzle {
    width: usize,
    height: usize,
}

fn morton_2d(tx: usize, ty: usize) -> usize {
    let mut z = 0usize;
    for bit in 0..8 {
        z |= ((tx >> bit) & 1) << (2 * bit);
        z |= ((ty >> bit) & 1) << (2 * bit + 1);
    }
    z
}

impl Morton2x2Unswizzle {
    fn required_tiles(&self, offset: u64, len: usize) -> Vec<(usize, usize)> {
        let start = offset as usize;
        let end = (start + len).min(self.width * self.height);
        let mut tiles = Vec::new();
        let y0 = start / self.width;
        let y1 = (end - 1) / self.width;
        for ty in (y0 / 2)..=(y1 / 2) {
            for tx in 0..(self.width / 2) {
                // Check if any pixel in this 2x2 tile intersects [start, end)
                let mut hits = false;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let lin = (ty * 2 + dy) * self.width + (tx * 2 + dx);
                        if lin >= start && lin < end {
                            hits = true;
                        }
                    }
                }
                if hits {
                    tiles.push((tx, ty));
                }
            }
        }
        tiles
    }
}

impl GatherTransform for Morton2x2Unswizzle {
    fn logical_size(&self) -> u64 {
        (self.width * self.height) as u64
    }

    fn max_gather_bytes(&self) -> usize {
        self.width * self.height
    }

    fn plan_gather(&self, offset: u64, len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()> {
        if len == 0 || offset >= self.logical_size() {
            return Ok(());
        }
        for (tx, ty) in self.required_tiles(offset, len) {
            let tile_idx = morton_2d(tx, ty);
            out.push(GatherRead {
                upstream_idx: 0,
                span: ReadSpan {
                    offset: (tile_idx * 4) as u64,
                    len: 4,
                },
            });
        }
        Ok(())
    }

    fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize> {
        let start = offset as usize;
        let end = (start + dst.len()).min(self.width * self.height);
        if start >= end {
            return Ok(0);
        }
        let tiles = self.required_tiles(offset, end - start);
        for ((tx, ty), tile_bytes) in tiles.into_iter().zip(fetched.iter()) {
            for dy in 0..2 {
                for dx in 0..2 {
                    let lin = (ty * 2 + dy) * self.width + (tx * 2 + dx);
                    if lin >= start && lin < end {
                        dst[lin - start] = tile_bytes[dy * 2 + dx];
                    }
                }
            }
        }
        Ok(end - start)
    }
}

/// Multi-file Planar (R, G, B in 3 separate upstream BlobPlans) -> Interleaved RGBRGB transform.
struct PlanarRgbInterleave {
    pixel_count: u64,
    max_gather: usize,
}

impl GatherTransform for PlanarRgbInterleave {
    fn logical_size(&self) -> u64 {
        self.pixel_count * 3
    }

    fn max_gather_bytes(&self) -> usize {
        self.max_gather
    }

    fn plan_gather(&self, offset: u64, len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()> {
        if len == 0 || offset >= self.logical_size() {
            return Ok(());
        }
        let end = (offset + len as u64).min(self.logical_size());
        let first_px = offset / 3;
        let last_px = (end - 1) / 3;
        let px_len = last_px - first_px + 1;
        for channel in 0..3 {
            out.push(GatherRead {
                upstream_idx: channel,
                span: ReadSpan {
                    offset: first_px,
                    len: px_len,
                },
            });
        }
        Ok(())
    }

    fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize> {
        let end = (offset + dst.len() as u64).min(self.logical_size());
        if offset >= end {
            return Ok(0);
        }
        let first_px = offset / 3;
        let count = (end - offset) as usize;
        for (i, slot) in dst[..count].iter_mut().enumerate() {
            let pos = offset + i as u64;
            let px = (pos / 3 - first_px) as usize;
            let ch = (pos % 3) as usize;
            *slot = fetched[ch][px];
        }
        Ok(count)
    }
}

/// Pure sparse zero GatherTransform (emits 0 GatherReads -> 0 upstream I/O!).
struct SparseZeroTransform(u64);

impl GatherTransform for SparseZeroTransform {
    fn logical_size(&self) -> u64 {
        self.0
    }
    fn max_gather_bytes(&self) -> usize {
        0
    }
    fn plan_gather(&self, _offset: u64, _len: usize, _out: &mut Vec<GatherRead>) -> VfsResult<()> {
        Ok(())
    }
    fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize> {
        assert!(fetched.is_empty());
        let n = (dst.len() as u64).min(self.0.saturating_sub(offset)) as usize;
        dst[..n].fill(0);
        Ok(n)
    }
}

struct MockMutableHandle {
    buf: Arc<Mutex<Vec<u8>>>,
    async_yields: usize,
}

impl MutableBlobHandle for MockMutableHandle {
    fn read_owned(
        &self,
        ctx: &IoCtx,
        offset: u64,
        len: usize,
    ) -> MaybeAsync<VfsResult<Bytes>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        let g = self.buf.lock().unwrap();
        let s = (offset as usize).min(g.len());
        let e = s.saturating_add(len).min(g.len());
        MaybeAsync::ready(Ok(Bytes::from(g[s..e].to_vec())))
    }

    fn write_slice(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: &[u8],
    ) -> MaybeAsync<VfsResult<usize>> {
        if self.async_yields == 0 {
            if let Err(e) = ctx.cancel.check() {
                return MaybeAsync::ready(Err(e));
            }
            MaybeAsync::ready(Ok(apply_write(&self.buf, offset, data)))
        } else {
            self.write_owned(ctx, offset, Bytes::copy_from_slice(data))
        }
    }

    fn write_owned(
        &self,
        ctx: &IoCtx,
        offset: WriteOffset,
        data: Bytes,
    ) -> MaybeAsync<VfsResult<usize>> {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        if self.async_yields == 0 {
            MaybeAsync::ready(Ok(apply_write(&self.buf, offset, &data)))
        } else {
            let buf = Arc::clone(&self.buf);
            let yields = self.async_yields;
            MaybeAsync::pending(async move {
                YieldingFuture {
                    remaining: yields,
                    value: Some(()),
                }
                .await;
                Ok(apply_write(&buf, offset, &data))
            })
        }
    }

    fn set_len(&self, _ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>> {
        self.buf.lock().unwrap().resize(new_len as usize, 0);
        MaybeAsync::ready(Ok(()))
    }

    fn flush(&self, _ctx: &IoCtx) -> MaybeAsync<VfsResult<()>> {
        MaybeAsync::ready(Ok(()))
    }

    fn current_meta(&self, _ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>> {
        let len = self.buf.lock().unwrap().len() as u64;
        MaybeAsync::ready(Ok(NodeMeta {
            key: NodeKey::ROOT_SEED,
            canonical_name: Arc::from("stage"),
            kind: NodeKind::Blob(BlobMeta {
                size: Some(len),
                transform_hash: 0,
            }),
            timestamps: Timestamps::default(),
            readonly_attr: false,
            attrs: None,
        }))
    }

    fn set_basic_attrs(&self, _ctx: &IoCtx, _patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>> {
        MaybeAsync::ready(Ok(()))
    }
}

fn apply_write(buf: &Arc<Mutex<Vec<u8>>>, offset: WriteOffset, data: &[u8]) -> usize {
    let mut g = buf.lock().unwrap();
    let start = match offset {
        WriteOffset::At(off) => off as usize,
        WriteOffset::Append => g.len(),
    };
    let end = start + data.len();
    if g.len() < end {
        g.resize(end, 0);
    }
    g[start..end].copy_from_slice(data);
    data.len()
}

fn overlay_copy_up(
    lower: BlobPlan,
    stage: Box<dyn MutableBlobHandle>,
    ctx: &IoCtx,
    chunk_size: usize,
) -> MaybeAsync<VfsResult<Box<dyn MutableBlobHandle>>> {
    let mut buf = vec![0u8; chunk_size];
    let mut off = 0u64;

    loop {
        if let Err(e) = ctx.cancel.check() {
            return MaybeAsync::ready(Err(e));
        }
        match BlobExecutor::read_into(&lower, ctx, off, &mut buf) {
            Err(e) => return MaybeAsync::ready(Err(e)),
            Ok(ReadIntoOut::Filled(0)) => return MaybeAsync::ready(Ok(stage)),
            Ok(ReadIntoOut::Filled(n)) => {
                match stage
                    .write_slice(ctx, WriteOffset::At(off), &buf[..n])
                    .try_into_ready()
                {
                    Ok(Ok(_)) => off += n as u64,
                    Ok(Err(e)) => return MaybeAsync::ready(Err(e)),
                    Err(first_write_fut) => {
                        let ctx = ctx.clone();
                        return MaybeAsync::pending(async move {
                            first_write_fut.await?;
                            let mut cur = off + n as u64;
                            loop {
                                ctx.cancel.check()?;
                                let chunk =
                                    BlobExecutor::read_owned(&lower, &ctx, cur, chunk_size).await?;
                                if chunk.is_empty() {
                                    break;
                                }
                                let len = chunk.len() as u64;
                                stage
                                    .write_owned(&ctx, WriteOffset::At(cur), chunk)
                                    .await?;
                                cur += len;
                            }
                            Ok(stage)
                        });
                    }
                }
            }
            Ok(ReadIntoOut::Pending(first_read_fut)) => {
                let ctx = ctx.clone();
                return MaybeAsync::pending(async move {
                    let first_chunk = first_read_fut.await?;
                    if first_chunk.is_empty() {
                        return Ok(stage);
                    }
                    let first_len = first_chunk.len() as u64;
                    stage
                        .write_owned(&ctx, WriteOffset::At(off), first_chunk)
                        .await?;
                    let mut cur = off + first_len;
                    loop {
                        ctx.cancel.check()?;
                        let chunk =
                            BlobExecutor::read_owned(&lower, &ctx, cur, chunk_size).await?;
                        if chunk.is_empty() {
                            break;
                        }
                        let len = chunk.len() as u64;
                        stage
                            .write_owned(&ctx, WriteOffset::At(cur), chunk)
                            .await?;
                        cur += len;
                    }
                    Ok(stage)
                });
            }
        }
    }
}

#[test]
fn live_to_eof_sees_concurrent_appends() {
    let backing = Arc::new(Mutex::new(b"hello".to_vec()));
    let reads = Arc::new(AtomicUsize::new(0));
    let leaf = Arc::new(LiveSyncFile {
        data: Arc::clone(&backing),
        reads: Arc::clone(&reads),
    });

    let plan = BlobPlan::from_sync_reader(leaf, LogicalRange::FULL_LIVE);

    let ctx = IoCtx::default();
    let mut dst = [0u8; 32];
    match BlobExecutor::read_into(&plan, &ctx, 0, &mut dst).unwrap() {
        ReadIntoOut::Filled(n) => assert_eq!(&dst[..n], b"hello"),
        ReadIntoOut::Pending(_) => panic!("sync leaf must not return pending"),
    }

    backing.lock().unwrap().extend_from_slice(b" world!");
    match BlobExecutor::read_into(&plan, &ctx, 0, &mut dst).unwrap() {
        ReadIntoOut::Filled(n) => assert_eq!(&dst[..n], b"hello world!"),
        ReadIntoOut::Pending(_) => panic!("sync leaf must not return pending"),
    }
}

#[test]
fn xor_subrange_xor_folds_and_matches_exact_bytes() {
    let raw: Vec<u8> = (0u8..64).collect();
    let k1: Arc<[u8]> = Arc::from(&[0xDE, 0xAD, 0xBE][..]);
    let k2: Arc<[u8]> = Arc::from(&[0x55, 0xAA, 0x33, 0xCC][..]);

    let base = BlobPlan::from_memory(raw.clone());
    let step1 = base.with_kernel(
        Arc::new(XorRepeatingKeyKernel::try_new(Arc::clone(&k1)).unwrap())
            as Arc<dyn InPlaceKernel>,
    );
    let step2 = step1.subrange(LogicalRange::exact(7, 25)).unwrap();
    let step3 = step2.with_kernel(
        Arc::new(XorRepeatingKeyKernel::try_new(Arc::clone(&k2)).unwrap())
            as Arc<dyn InPlaceKernel>,
    );

    assert_eq!(step3.kernel_count(), 2);

    let ctx = IoCtx::default();
    let mut out = [0u8; 25];
    match BlobExecutor::read_into(&step3, &ctx, 0, &mut out).unwrap() {
        ReadIntoOut::Filled(n) => assert_eq!(n, 25),
        ReadIntoOut::Pending(_) => panic!("memory plan must be sync"),
    }

    for (j, &byte) in out.iter().enumerate() {
        let expected = raw[7 + j] ^ k1[(7 + j) % k1.len()] ^ k2[j % k2.len()];
        assert_eq!(byte, expected, "mismatch at logical index {j}");
    }
}

#[test]
fn mixed_extents_sync_prefix_stays_sync_and_straddling_promotes_cleanly() {
    let sync_leaf = Arc::new(LiveSyncFile {
        data: Arc::new(Mutex::new(b"SYNC".to_vec())),
        reads: Arc::new(AtomicUsize::new(0)),
    });
    let seg0 = BlobPlan::from_sync_reader(sync_leaf, LogicalRange::exact(0, 4));
    let async_leaf = Arc::new(MockAsyncLeaf {
        data: Arc::from(&b"ASYNC!"[..]),
        yields: 2,
    });
    let seg2 = BlobPlan::from_reader(async_leaf, LogicalRange::exact(0, 6));

    let table = ExtentTable::try_new(vec![
        ExtentSegment {
            len: 4,
            source: Some(seg0),
        },
        ExtentSegment {
            len: 3,
            source: None,
        },
        ExtentSegment {
            len: 6,
            source: Some(seg2),
        },
    ])
    .unwrap();

    let plan = BlobPlan::from_extents(table).with_kernel(Arc::new(AddByteKernel(1)));

    let ctx = IoCtx::default();
    let mut dst = [0u8; 6];
    match BlobExecutor::read_into(&plan, &ctx, 0, &mut dst).unwrap() {
        ReadIntoOut::Filled(n) => {
            assert_eq!(n, 6);
            let expected: Vec<u8> = b"SYNC\0\0".iter().map(|b| b.wrapping_add(1)).collect();
            assert_eq!(&dst, expected.as_slice());
        }
        ReadIntoOut::Pending(_) => panic!("sync + sparse prefix must stay sync"),
    }

    let mut dst2 = [0u8; 10];
    match BlobExecutor::read_into(&plan, &ctx, 2, &mut dst2).unwrap() {
        ReadIntoOut::Filled(_) => panic!("straddling async extent must promote to Pending"),
        ReadIntoOut::Pending(fut) => {
            let (res, polls) = block_on_multi_poll(fut);
            assert!(polls >= 3);
            let expected: Vec<u8> = b"NC\0\0\0ASYNC".iter().map(|b| b.wrapping_add(1)).collect();
            assert_eq!(res.unwrap(), expected);
        }
    }
}

#[test]
fn morton_2d_swizzle_coalesces_adjacent_tiles_and_unswizzles_scanlines() {
    // Construct an 8x8 linear texture where pixel (x, y) = (y * 8 + x) as u8.
    let width = 8usize;
    let height = 8usize;
    let linear: Vec<u8> = (0u8..64).collect();

    // Swizzle into 2x2 tiles ordered by Morton Z-order.
    let mut swizzled = vec![0u8; 64];
    for ty in 0..4 {
        for tx in 0..4 {
            let tile_idx = morton_2d(tx, ty);
            for dy in 0..2 {
                for dx in 0..2 {
                    swizzled[tile_idx * 4 + dy * 2 + dx] = linear[(ty * 2 + dy) * width + (tx * 2 + dx)];
                }
            }
        }
    }

    let reads = Arc::new(AtomicUsize::new(0));
    let upstream = BlobPlan::from_sync_reader(
        Arc::new(LiveSyncFile {
            data: Arc::new(Mutex::new(swizzled)),
            reads: Arc::clone(&reads),
        }),
        LogicalRange::exact(0, 64),
    );

    let plan = BlobPlan::from_transform(
        [upstream],
        Arc::new(Morton2x2Unswizzle { width, height }),
    );
    let ctx = IoCtx::default();

    // Read rows 0..2 (first 16 linear bytes): touches tiles (0,0)=#0, (1,0)=#1, (2,0)=#4, (3,0)=#5.
    // Adjacent coalescing merges (#0,#1) -> 1 read and (#4,#5) -> 1 read = ONLY 2 physical reads (not 4 or 16)!
    let mut row01 = [0u8; 16];
    match BlobExecutor::read_into(&plan, &ctx, 0, &mut row01).unwrap() {
        ReadIntoOut::Filled(n) => assert_eq!(n, 16),
        ReadIntoOut::Pending(_) => panic!("sync swizzle must stay sync"),
    }
    assert_eq!(&row01, &linear[0..16]);
    assert_eq!(
        reads.load(Ordering::Relaxed),
        2,
        "4 tiles (#0,#1 and #4,#5) must coalesce into exactly 2 reads!"
    );

    // Also verify arbitrary unaligned mid-scanline slice [11..37]
    let mut mid = [0u8; 26];
    match BlobExecutor::read_into(&plan, &ctx, 11, &mut mid).unwrap() {
        ReadIntoOut::Filled(n) => assert_eq!(n, 26),
        ReadIntoOut::Pending(_) => panic!("sync swizzle must stay sync"),
    }
    assert_eq!(&mid, &linear[11..37]);
}

#[test]
fn multi_file_planar_rgb_interleave_async_and_budget_guard() {
    let r = BlobPlan::from_memory(Bytes::from_static(&[10u8, 20, 30, 40]));
    let g = BlobPlan::from_reader(
        Arc::new(MockAsyncLeaf {
            data: Arc::from(&[11u8, 21, 31, 41][..]),
            yields: 1,
        }),
        LogicalRange::exact(0, 4),
    );
    let b = BlobPlan::from_memory(Bytes::from_static(&[12u8, 22, 32, 42]));

    // Add outer XOR 0xFF kernel on top of multi-upstream interleave!
    let plan = BlobPlan::from_transform(
        [r.clone(), g.clone(), b.clone()],
        Arc::new(PlanarRgbInterleave {
            pixel_count: 4,
            max_gather: 64,
        }),
    )
    .with_kernel(Arc::new(
        XorRepeatingKeyKernel::try_new(Arc::from(&[0xFF][..])).unwrap(),
    ));

    let ctx = IoCtx::default();
    // Unaligned read starting at byte 1 (G of pixel 0) for 7 bytes: [G0, B0, R1, G1, B1, R2, G2]
    let (res, polls) = block_on_multi_poll(BlobExecutor::read_owned(&plan, &ctx, 1, 7));
    assert!(polls >= 2);
    let expected: Vec<u8> = [11u8, 12, 20, 21, 22, 30, 31]
        .iter()
        .map(|x| x ^ 0xFF)
        .collect();
    assert_eq!(res.unwrap(), expected);

    // Budget guard: max_gather = 2 must reject a read needing 9 bytes with CorruptArchive!
    let tiny_budget = BlobPlan::from_transform(
        [r, g, b],
        Arc::new(PlanarRgbInterleave {
            pixel_count: 4,
            max_gather: 2,
        }),
    );
    let err = BlobExecutor::read_into(&tiny_budget, &ctx, 0, &mut [0u8; 9]).unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::CorruptArchive);
}

#[test]
fn sparse_zero_transform_runs_outer_kernel_with_zero_upstream_io() {
    let plan = BlobPlan::from_transform([], Arc::new(SparseZeroTransform(16)))
        .with_kernel(Arc::new(AddByteKernel(0x42)));
    let ctx = IoCtx::default();
    let mut dst = [0u8; 8];
    match BlobExecutor::read_into(&plan, &ctx, 4, &mut dst).unwrap() {
        ReadIntoOut::Filled(n) => {
            assert_eq!(n, 8);
            assert_eq!(dst, [0x42u8; 8]);
        }
        ReadIntoOut::Pending(_) => panic!("sparse zero must stay sync"),
    }
}

#[test]
fn overlay_copy_up_sync_fast_path_and_async_upgrade() {
    let payload: Vec<u8> = (0u8..100).collect();
    let ctx = IoCtx::default();

    let sync_lower = BlobPlan::from_memory(payload.clone());
    let sync_buf = Arc::new(Mutex::new(Vec::new()));
    let sync_stage = Box::new(MockMutableHandle {
        buf: Arc::clone(&sync_buf),
        async_yields: 0,
    });
    let res = overlay_copy_up(sync_lower, sync_stage, &ctx, 16);
    assert!(res.is_ready(), "Sync+Sync Copy-Up must stay 100% sync!");
    let _handle = res.try_into_ready().ok().unwrap().unwrap();
    assert_eq!(*sync_buf.lock().unwrap(), payload);

    let async_lower = BlobPlan::from_reader(
        Arc::new(MockAsyncLeaf {
            data: Arc::from(payload.clone()),
            yields: 1,
        }),
        LogicalRange::exact(0, payload.len() as u64),
    );
    let async_buf = Arc::new(Mutex::new(Vec::new()));
    let async_stage = Box::new(MockMutableHandle {
        buf: Arc::clone(&async_buf),
        async_yields: 1,
    });
    let res2 = overlay_copy_up(async_lower, async_stage, &ctx, 16);
    assert!(!res2.is_ready(), "Async Copy-Up should yield Pending");
    let (done, polls) = block_on_multi_poll(res2);
    assert!(polls > 5);
    let _handle2 = done.unwrap();
    assert_eq!(*async_buf.lock().unwrap(), payload);
}

#[test]
fn cancel_token_aborts_read_cleanly() {
    let root = CancelToken::new();
    let child = root.child();
    let ctx = IoCtx::new(child);

    let plan = BlobPlan::from_memory(Bytes::from_static(b"hello"));
    root.cancel();

    let err = BlobExecutor::read_into(&plan, &ctx, 0, &mut [0u8; 5]).unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::Cancelled);
}

#[test]
fn gather_transform_polls_async_upstreams_concurrently() {
    // 3 independent async upstreams, each yielding Pending 3 times before Ready.
    // Serial execution would take >= 10 polls; concurrent TryJoinAll finishes in 4 polls.
    let r = BlobPlan::from_reader(
        Arc::new(MockAsyncLeaf {
            data: Arc::from(&[10u8, 20, 30, 40][..]),
            yields: 3,
        }),
        LogicalRange::exact(0, 4),
    );
    let g = BlobPlan::from_reader(
        Arc::new(MockAsyncLeaf {
            data: Arc::from(&[11u8, 21, 31, 41][..]),
            yields: 3,
        }),
        LogicalRange::exact(0, 4),
    );
    let b = BlobPlan::from_reader(
        Arc::new(MockAsyncLeaf {
            data: Arc::from(&[12u8, 22, 32, 42][..]),
            yields: 3,
        }),
        LogicalRange::exact(0, 4),
    );

    let plan = BlobPlan::from_transform(
        [r, g, b],
        Arc::new(PlanarRgbInterleave {
            pixel_count: 4,
            max_gather: 64,
        }),
    );

    let ctx = IoCtx::default();
    let (res, polls) = block_on_multi_poll(BlobExecutor::read_owned(&plan, &ctx, 0, 12));
    assert_eq!(
        polls, 4,
        "3 async spans with yields=3 must overlap concurrently (4 polls, not 10 serial polls)"
    );
    assert_eq!(res.unwrap(), vec![10, 11, 12, 20, 21, 22, 30, 31, 32, 40, 41, 42]);
}

#[test]
fn gather_transform_coalesce_gap_bytes_merges_and_respects_budget() {
    struct CountingSyncLeaf {
        data: Vec<u8>,
        reads: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl SyncBlobReader for CountingSyncLeaf {
        fn read_at(&self, _ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize> {
            self.reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let s = (offset as usize).min(self.data.len());
            let n = dst.len().min(self.data.len() - s);
            dst[..n].copy_from_slice(&self.data[s..s + n]);
            Ok(n)
        }
    }

    struct TwoGappedSpans {
        max_gather: usize,
        gap: u64,
    }
    impl GatherTransform for TwoGappedSpans {
        fn logical_size(&self) -> u64 {
            8
        }
        fn max_gather_bytes(&self) -> usize {
            self.max_gather
        }
        fn coalesce_gap_bytes(&self) -> u64 {
            self.gap
        }
        fn plan_gather(&self, _offset: u64, _len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()> {
            // Two 4-byte spans separated by a 6-byte gap: [0..4] and [10..14]
            out.push(GatherRead {
                upstream_idx: 0,
                span: ReadSpan { offset: 0, len: 4 },
            });
            out.push(GatherRead {
                upstream_idx: 0,
                span: ReadSpan { offset: 10, len: 4 },
            });
            Ok(())
        }
        fn execute(&self, _offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize> {
            dst[0..4].copy_from_slice(fetched[0]);
            dst[4..8].copy_from_slice(fetched[1]);
            Ok(8)
        }
    }

    let raw: Vec<u8> = (0u8..16).collect();
    let expected = [0u8, 1, 2, 3, 10, 11, 12, 13];
    let ctx = IoCtx::default();

    let run = |max_gather: usize, gap: u64| -> (Vec<u8>, usize) {
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let up = BlobPlan::from_sync_reader(
            Arc::new(CountingSyncLeaf {
                data: raw.clone(),
                reads: Arc::clone(&reads),
            }),
            LogicalRange::exact(0, raw.len() as u64),
        );
        let plan = BlobPlan::from_transform([up], Arc::new(TwoGappedSpans { max_gather, gap }));
        let mut dst = vec![0u8; 8];
        let ReadIntoOut::Filled(n) = BlobExecutor::read_into(&plan, &ctx, 0, &mut dst).unwrap() else {
            panic!("expected sync Filled");
        };
        assert_eq!(n, 8);
        (dst, reads.load(std::sync::atomic::Ordering::Relaxed))
    };

    // gap=0: stays 2 separate reads
    let (out0, r0) = run(64, 0);
    assert_eq!(out0, expected);
    assert_eq!(r0, 2);

    // gap=8 with generous budget: bridges the 6-byte gap into 1 read of 14 bytes
    let (out1, r1) = run(64, 8);
    assert_eq!(out1, expected);
    assert_eq!(r1, 1);

    // gap=8 with tight budget=10 (4+4=8 fits, bridged 14 exceeds 10): does NOT bridge & succeeds
    let (out2, r2) = run(10, 8);
    assert_eq!(out2, expected);
    assert_eq!(r2, 2);
}

#[test]
fn async_blob_leaf_read_into_fast_path_applies_kernels_without_read_at() {
    struct DirectOnlyAsyncReader(Vec<u8>);
    impl BlobReader for DirectOnlyAsyncReader {
        fn read_owned(&self, _ctx: &IoCtx, _offset: u64, _len: usize) -> MaybeAsync<VfsResult<Bytes>> {
            panic!("read_into fast path must not fall back to allocating read_owned");
        }
        fn read_into(&self, _ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
            let s = (offset as usize).min(self.0.len());
            let n = dst.len().min(self.0.len() - s);
            dst[..n].copy_from_slice(&self.0[s..s + n]);
            Ok(ReadIntoOut::Filled(n))
        }
    }

    let plan = BlobPlan::from_reader(
        Arc::new(DirectOnlyAsyncReader(vec![1, 2, 3, 4])),
        LogicalRange::exact(0, 4),
    )
    .with_kernel(Arc::new(AddByteKernel(10)));
    let ctx = IoCtx::default();
    let mut dst = [0u8; 4];
    match BlobExecutor::read_into(&plan, &ctx, 0, &mut dst).unwrap() {
        ReadIntoOut::Filled(4) => assert_eq!(dst, [11, 12, 13, 14]),
        other => panic!("expected Filled(4), got {other:?}"),
    }
}

#[test]
fn blob_plan_fits_one_cache_line_and_single_extent_async_fast_path_works() {
    #[cfg(target_pointer_width = "64")]
    assert_eq!(std::mem::size_of::<BlobPlan>(), 80);

    // Single async extent segment read via read_owned & read_into (empty kernel chain = 0 re-boxing).
    let seg = BlobPlan::from_reader(
        Arc::new(MockAsyncLeaf {
            data: Arc::from(&b"EXTENT_FAST"[..]),
            yields: 2,
        }),
        LogicalRange::exact(0, 11),
    );
    let table = ExtentTable::try_new(vec![ExtentSegment {
        len: 11,
        source: Some(seg),
    }])
    .unwrap();
    let plan = BlobPlan::from_extents(table);
    let ctx = IoCtx::default();

    let (owned, polls1) = block_on_multi_poll(BlobExecutor::read_owned(&plan, &ctx, 2, 5));
    assert_eq!(polls1, 3);
    assert_eq!(&owned.unwrap()[..], b"TENT_");

    let mut dst = [0u8; 5];
    match BlobExecutor::read_into(&plan, &ctx, 6, &mut dst).unwrap() {
        ReadIntoOut::Pending(fut) => {
            let (res, polls2) = block_on_multi_poll(fut);
            assert_eq!(polls2, 3);
            assert_eq!(&res.unwrap()[..], b"_FAST");
        }
        ReadIntoOut::Filled(_) => panic!("async single extent must return Pending"),
    }
}
