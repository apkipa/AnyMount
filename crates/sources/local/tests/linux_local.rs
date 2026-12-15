#![cfg(unix)]

use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use anymount_core::{
    BasicAttrPatch, BlobExecutor, CreateDisposition, DeleteKind, FsNode, IoCtx, SinkExecModel,
    Timestamp, VfsErrorKind, VfsPathRef, WriteOffset,
};
use anymount_source_local::{LocalConfig, LocalSource};

static COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "anymount-unix-local-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn p(s: &str) -> VfsPathRef<'_> {
    VfsPathRef::from_canonical(s).expect("valid canonical path")
}

#[test]
fn linux_openat2_blocks_symlinks_while_default_follows_symlinks() {
    futures_lite::future::block_on(async {
        let root = temp_dir("symlinks");
        let outside = temp_dir("outside");
        let secret_file = outside.join("secret.txt");
        std::fs::write(&secret_file, b"outside-secret").unwrap();
        symlink(&secret_file, root.join("link.txt")).unwrap();
        symlink(&outside, root.join("link_dir")).unwrap();
        std::fs::write(root.join("normal.txt"), b"inside-ok").unwrap();

        let ctx = IoCtx::default();

        // 1. Default (`block_symlinks = false`): single-syscall `openat` follows symlinks natively.
        let allow_src = LocalSource::bind(
            LocalConfig {
                root: root.clone(),
                scope_tag: 0x100,
                writable: false,
                block_symlinks: false,
            },
            SinkExecModel::SyncThreadPool,
        )
        .unwrap();
        let (_, plan) = allow_src.open_read(&ctx, p("link.txt")).await.unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&plan, &ctx, 0, 64).await.unwrap()[..],
            b"outside-secret"
        );
        let (_, plan2) = allow_src
            .open_read(&ctx, p("link_dir/secret.txt"))
            .await
            .unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&plan2, &ctx, 0, 64).await.unwrap()[..],
            b"outside-secret"
        );

        // 2. Hardened (`block_symlinks = true`): Linux `openat2(NO_SYMLINKS | BENEATH)` blocks
        //    BOTH final symlinks AND intermediate symlink directory components in 1 syscall!
        let block_src = LocalSource::bind(
            LocalConfig {
                root: root.clone(),
                scope_tag: 0x200,
                writable: false,
                block_symlinks: true,
            },
            SinkExecModel::AsyncEventLoop,
        )
        .unwrap();

        let err1 = block_src
            .open_read(&ctx, p("link.txt"))
            .await
            .expect_err("final symlink must be blocked");
        assert_eq!(err1.kind(), VfsErrorKind::PermissionDenied);

        let err2 = block_src
            .open_read(&ctx, p("link_dir/secret.txt"))
            .await
            .expect_err("intermediate symlink must be blocked");
        assert_eq!(err2.kind(), VfsErrorKind::PermissionDenied);

        // Normal file still works cleanly.
        let (_, ok_plan) = block_src.open_read(&ctx, p("normal.txt")).await.unwrap();
        assert_eq!(
            &BlobExecutor::read_owned(&ok_plan, &ctx, 0, 64).await.unwrap()[..],
            b"inside-ok"
        );

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    });
}

#[test]
fn linux_local_async_and_sync_crud_unlink_while_open_rename_attrs_statvfs() {
    futures_lite::future::block_on(async {
        for model in [SinkExecModel::SyncThreadPool, SinkExecModel::AsyncEventLoop] {
            let root = temp_dir(&format!("crud-{model:?}"));
            let src = LocalSource::bind(
                LocalConfig {
                    root: root.clone(),
                    scope_tag: 0x300,
                    writable: true,
                    block_symlinks: true,
                },
                model,
            )
            .unwrap();
            let ctx = IoCtx::default();

            // volume_space_hint via fstatvfs
            let space = src
                .volume_space_hint(&ctx)
                .await
                .expect("fstatvfs space hint");
            assert!(space.total_bytes > 0);

            // mkdir + nested file write + append + truncate + fsync
            let dir_meta = src.create_dir(&ctx, p("sub")).await.unwrap();
            assert!(dir_meta.is_dir());

            let (_, h) = src
                .open_mutable(&ctx, p("sub/data.bin"), CreateDisposition::CreateNew, true)
                .await
                .unwrap();
            assert_eq!(h.write_owned(&ctx, WriteOffset::At(0), anymount_core::Bytes::from_static(b"hello")).await.unwrap(), 5);
            assert_eq!(h.write_owned(&ctx, WriteOffset::Append, anymount_core::Bytes::from_static(b"-world!")).await.unwrap(), 7);
            h.flush(&ctx).await.unwrap();
            assert_eq!(&h.read_owned(&ctx, 0, 32).await.unwrap()[..], b"hello-world!");
            h.set_len(&ctx, 11).await.unwrap();
            assert_eq!(&h.read_owned(&ctx, 0, 32).await.unwrap()[..], b"hello-world");

            // set_basic_attrs (futimens)
            let target_ts = Timestamp::new(1_700_000_123, 456_000_000);
            h.set_basic_attrs(
                &ctx,
                BasicAttrPatch {
                    created: None,
                    modified: Some(target_ts),
                    accessed: Some(target_ts),
                    readonly_attr: None,
                },
            )
            .await
            .unwrap();
            let meta_after = h.current_meta(&ctx).await.unwrap();
            assert_eq!(meta_after.timestamps.modified, Some(target_ts));
            assert_eq!(meta_after.blob_size(), Some(11));
            drop(h);

            let (_, read_plan) = src.open_read(&ctx, p("sub/data.bin")).await.unwrap();

            // POSIX unlink-while-open: delete while read_plan holds fd!
            src.check_deletable(&ctx, p("sub/data.bin"), DeleteKind::FileOnly)
                .await
                .unwrap();
            src.delete(&ctx, p("sub/data.bin"), DeleteKind::FileOnly)
                .await
                .unwrap();
            assert_eq!(
                &BlobExecutor::read_owned(&read_plan, &ctx, 0, 32).await.unwrap()[..],
                b"hello-world"
            );
            drop(read_plan);

            // Rename NOREPLACE vs REPLACE
            let (_, h1) = src
                .open_mutable(&ctx, p("a.txt"), CreateDisposition::CreateNew, false)
                .await
                .unwrap();
            h1.write_owned(&ctx, WriteOffset::At(0), anymount_core::Bytes::from_static(b"AAA")).await.unwrap();
            drop(h1);
            let (_, h2) = src
                .open_mutable(&ctx, p("b.txt"), CreateDisposition::CreateNew, false)
                .await
                .unwrap();
            h2.write_owned(&ctx, WriteOffset::At(0), anymount_core::Bytes::from_static(b"BBB")).await.unwrap();
            drop(h2);

            let err = src
                .rename(&ctx, p("a.txt"), p("b.txt"), false)
                .await
                .expect_err("rename without replace must fail with AlreadyExists");
            assert_eq!(err.kind(), VfsErrorKind::AlreadyExists);

            src.rename(&ctx, p("a.txt"), p("b.txt"), true).await.unwrap();
            let (_, p_b) = src.open_read(&ctx, p("b.txt")).await.unwrap();
            assert_eq!(&BlobExecutor::read_owned(&p_b, &ctx, 0, 16).await.unwrap()[..], b"AAA");

            // Remove empty dir & verify list
            src.check_deletable(&ctx, p("sub"), DeleteKind::DirOnly)
                .await
                .unwrap();
            src.delete(&ctx, p("sub"), DeleteKind::DirOnly).await.unwrap();
            let root_list = src.list(&ctx, VfsPathRef::ROOT, None).await.unwrap();
            let names: Vec<_> = root_list.iter().map(|m| m.canonical_name.as_ref()).collect();
            assert_eq!(names, vec!["b.txt"]);

            let _ = std::fs::remove_dir_all(&root);
        }
    });
}
