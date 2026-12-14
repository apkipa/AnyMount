use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use anymount_archive::{ArchivePool, ArchiveRegistry, UnpackNode};
use anymount_core::{
    BlobExecutor, CreateDisposition, FsNode, IoCtx, ReadIntoOut, VfsErrorKind, VfsPath, VfsPathRef,
    WriteOffset,
};
use anymount_op_cache::{BlockCacheNode, BlockCachePool, MetaCacheNode, MetaCacheState};
use anymount_op_zip::ZipFormat;
use anymount_source_memfs::MemFs;

fn block_on_sync_future<F: Future>(fut: F) -> F::Output {
    let mut cx = Context::from_waker(Waker::noop());
    let mut fut = Box::pin(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn deflate_raw(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, data, use_deflate) in entries {
        let lfh_offset = out.len() as u32;
        let (method, comp): (u16, Vec<u8>) = if use_deflate {
            (8, deflate_raw(data))
        } else {
            (0, data.to_vec())
        };
        let nb = name.as_bytes();
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(nb);
        out.extend_from_slice(&comp);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(nb);
    }
    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn block_cache_eliminates_repeated_deflate_and_invalidates_on_write() {
    let ctx = IoCtx::default();
    let mem = Arc::new(MemFs::new(801));

    let payload: Vec<u8> = (0..24 * 1024).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    let zip_bytes = build_zip(&[("big.bin", &payload, true)]);
    mem.state()
        .insert_file(VfsPath::parse_posix("/pack.zip").unwrap().as_ref(), zip_bytes)
        .unwrap();

    let reg = ArchiveRegistry::new().with_format(ZipFormat::new());
    let unpack = Arc::new(UnpackNode::from_registry(
        Arc::clone(&mem) as Arc<dyn FsNode>,
        &reg,
        ArchivePool::new(1024 * 1024, 0),
        802,
    ));
    let pool = BlockCachePool::try_new(1024 * 1024, 32 * 1024).unwrap();
    let cached = BlockCacheNode::new(unpack as Arc<dyn FsNode>, Arc::clone(&pool));

    let (_, plan) = block_on_sync_future(cached.open_read(
        &ctx,
        VfsPath::parse_posix("/pack.zip/big.bin").unwrap().as_ref(),
    ))
    .unwrap();

    let mut reconstructed = Vec::new();
    for chunk_idx in 0..6u64 {
        let mut dst = [0u8; 4096];
        let ReadIntoOut::Filled(n) =
            BlobExecutor::read_into(&plan, &ctx, chunk_idx * 4096, &mut dst).unwrap()
        else {
            panic!("expected synchronous Filled on Memory/Sync upstream!");
        };
        assert_eq!(n, 4096);
        reconstructed.extend_from_slice(&dst);
    }
    assert_eq!(reconstructed, payload);
    assert_eq!(pool.misses(), 1, "DEFLATE entry must only be fetched/inflated ONCE");
    assert_eq!(pool.hits(), 5, "remaining 5 reads must hit BlockCachePool");

    mem.state()
        .insert_file(VfsPath::parse_posix("/mut.txt").unwrap().as_ref(), b"v1_old".to_vec())
        .unwrap();
    let rw_pool = BlockCachePool::try_new(64 * 1024, 4096).unwrap();
    let rw_cached = BlockCacheNode::new(mem as Arc<dyn FsNode>, Arc::clone(&rw_pool));
    let p = VfsPath::parse_posix("/mut.txt").unwrap();

    let (_, p1) = rw_cached.open_read(&ctx, p.as_ref()).unwrap_ready().unwrap();
    assert_eq!(
        BlobExecutor::read_owned(&p1, &ctx, 0, 16).unwrap_ready().unwrap(),
        b"v1_old"
    );
    assert_eq!(rw_pool.misses(), 1);

    let (_, h) = rw_cached
        .open_mutable(&ctx, p.as_ref(), CreateDisposition::TruncateExisting, true)
        .unwrap_ready()
        .unwrap();
    h.write_slice(&ctx, WriteOffset::At(0), b"v2_new")
        .unwrap_ready()
        .unwrap();

    let (_, p2) = rw_cached.open_read(&ctx, p.as_ref()).unwrap_ready().unwrap();
    assert_eq!(
        BlobExecutor::read_owned(&p2, &ctx, 0, 16).unwrap_ready().unwrap(),
        b"v2_new"
    );
}

#[test]
fn meta_cache_warms_lookups_respects_ttl_and_invalidates_writes() {
    let ctx = IoCtx::default();
    let mem = Arc::new(MemFs::new(901));
    mem.state()
        .insert_file(VfsPath::parse_posix("/a.txt").unwrap().as_ref(), b"hello".to_vec())
        .unwrap();

    let state = MetaCacheState::new(Duration::from_secs(30), Some(Duration::from_secs(5)), 1024);
    let mc = MetaCacheNode::new(Arc::clone(&mem) as Arc<dyn FsNode>, Arc::clone(&state));

    let list1 = mc.list(&ctx, VfsPathRef::ROOT, None).unwrap_ready().unwrap();
    assert_eq!(list1.len(), 1);
    assert_eq!(state.misses(), 1);

    let meta_a = mc
        .lookup(&ctx, VfsPath::parse_posix("/a.txt").unwrap().as_ref())
        .unwrap_ready()
        .unwrap();
    assert_eq!(meta_a.canonical_name.as_ref(), "a.txt");
    assert_eq!(state.hits(), 1, "child lookup must be warmed by full list()");

    let list_lim = mc.list(&ctx, VfsPathRef::ROOT, Some(1)).unwrap_ready().unwrap();
    assert_eq!(list_lim.len(), 1);
    assert_eq!(state.hits(), 2);

    let missing_p = VfsPath::parse_posix("/nope.txt").unwrap();
    assert_eq!(
        mc.lookup(&ctx, missing_p.as_ref()).unwrap_ready().unwrap_err().kind(),
        VfsErrorKind::NotFound
    );
    let hits_before = state.hits();
    assert_eq!(
        mc.lookup(&ctx, missing_p.as_ref()).unwrap_ready().unwrap_err().kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(state.hits(), hits_before + 1, "negative NotFound must hit cache");

    let (_, h) = mc
        .open_mutable(&ctx, missing_p.as_ref(), CreateDisposition::CreateNew, true)
        .unwrap_ready()
        .unwrap();
    h.write_slice(&ctx, WriteOffset::At(0), b"created!")
        .unwrap_ready()
        .unwrap();

    let meta_new = mc.lookup(&ctx, missing_p.as_ref()).unwrap_ready().unwrap();
    assert_eq!(meta_new.blob_fingerprint().unwrap().size, Some(8));
    let list2 = mc.list(&ctx, VfsPathRef::ROOT, None).unwrap_ready().unwrap();
    assert_eq!(list2.len(), 2);
}
