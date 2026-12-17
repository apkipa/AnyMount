use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anymount_core::{
    BlobExecutor, BlobPlan, Capabilities, CaseSemantics, FsNode, IoCtx, MaybeAsync, Mutability,
    NodeMeta, SinkExecModel, VfsErrorKind, VfsPathRef, VfsResult,
};
use anymount_graph::{GraphRegistry, LogicalGraph, StatefulRegistry};
use anymount_ops::{NameSanitizerConfig, NameSanitizerNode, SanitizeMode, SanitizeProfile};
use anymount_source_memfs::MemFs;

fn p(s: &str) -> VfsPathRef<'_> {
    VfsPathRef::from_canonical(s).expect("valid canonical path")
}

/// Spy wrapper counting upstream `list()` calls to prove O(1) fast paths and O(1) negative lookups.
struct CountingNode {
    inner: Arc<dyn FsNode>,
    list_calls: AtomicUsize,
}

impl CountingNode {
    fn new(inner: Arc<dyn FsNode>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            list_calls: AtomicUsize::new(0),
        })
    }

    fn lists(&self) -> usize {
        self.list_calls.load(Ordering::Relaxed)
    }

    fn reset(&self) {
        self.list_calls.store(0, Ordering::Relaxed);
    }
}

impl FsNode for CountingNode {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
        self.inner.lookup(ctx, path)
    }

    fn list(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
        limit: Option<usize>,
    ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
        self.list_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.list(ctx, path, limit)
    }

    fn open_read(
        &self,
        ctx: &IoCtx,
        path: VfsPathRef<'_>,
    ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
        self.inner.open_read(ctx, path)
    }

    fn volume_space_hint(
        &self,
        ctx: &IoCtx,
    ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
        self.inner.volume_space_hint(ctx)
    }
}

async fn read_all(node: &dyn FsNode, ctx: &IoCtx, path: &str) -> Vec<u8> {
    let (_, plan) = node.open_read(ctx, p(path)).await.expect("open_read");
    BlobExecutor::read_owned(&plan, ctx, 0, 1024 * 1024)
        .await
        .expect("read_owned")
        .to_vec()
}

#[test]
fn fullwidth_sanitizes_windows_illegal_chars_reserved_names_trailing_and_collisions() {
    futures_lite::future::block_on(async {
        let mem = Arc::new(MemFs::new(0x10));
        let st = mem.state();
        // Clean file
        st.insert_file(p("clean_file.txt"), b"clean").unwrap();
        // Illegal Windows chars including `:` `?` `*` `\` and control char `\x07`
        st.insert_file(p("dir:1/sub?2/a*b\\c\x07.log"), b"nested-dirty")
            .unwrap();
        // Trailing dot & space
        st.insert_file(p("notes."), b"dot").unwrap();
        st.insert_file(p("notes "), b"space").unwrap();
        // DOS reserved names (bare, with extension, with spaces before dot)
        st.insert_file(p("CON"), b"con-bare").unwrap();
        st.insert_file(p("nul.txt"), b"nul-ext").unwrap();
        st.insert_file(p("com1 .dat"), b"com1-space").unwrap();
        // Collision between genuine fullwidth `a：b.txt` and dirty `a:b.txt`
        st.insert_file(p("a：b.txt"), b"original-fullwidth").unwrap();
        st.insert_file(p("a:b.txt"), b"dirty-colon").unwrap();

        let spy = CountingNode::new(mem);
        let san = NameSanitizerNode::new(
            Arc::clone(&spy) as Arc<dyn FsNode>,
            NameSanitizerConfig {
                profile: SanitizeProfile::Windows,
                mode: SanitizeMode::Fullwidth,
                disambiguate_case: false,
                max_segment_len: 255,
            },
            0x9001,
        );
        let ctx = IoCtx::default();

        // 1. O(1) fast path for clean hit AND clean negative lookup (ZERO upstream list() calls!).
        spy.reset();
        assert_eq!(read_all(&san, &ctx, "clean_file.txt").await, b"clean");
        let miss = san.lookup(&ctx, p("desktop.ini")).await.unwrap_err();
        assert_eq!(miss.kind(), VfsErrorKind::NotFound);
        let miss2 = san.lookup(&ctx, p("my_missing_file.dll")).await.unwrap_err();
        assert_eq!(miss2.kind(), VfsErrorKind::NotFound);
        assert_eq!(
            spy.lists(),
            0,
            "clean hits and clean negative lookups must NEVER call upstream.list()"
        );

        // 2. Unsanitized dirty paths are hidden (never leaked as aliases).
        assert_eq!(
            san.lookup(&ctx, p("CON")).await.unwrap_err().kind(),
            VfsErrorKind::NotFound
        );
        assert_eq!(
            san.lookup(&ctx, p("a:b.txt")).await.unwrap_err().kind(),
            VfsErrorKind::NotFound
        );

        // 3. List root & verify deterministic sanitized names and extension-preserving disambiguation.
        let root_items = san.list(&ctx, VfsPathRef::ROOT, None).await.unwrap();
        let names: Vec<String> = root_items
            .iter()
            .map(|m| m.canonical_name.to_string())
            .collect();
        assert!(names.contains(&"clean_file.txt".to_string()));
        assert!(names.contains(&"dir：1".to_string()));
        assert!(names.contains(&"notes．".to_string()));
        assert!(names.contains(&"notes␠".to_string()));
        assert!(names.contains(&"CON＿".to_string()));
        assert!(names.contains(&"nul＿.txt".to_string()));
        assert!(names.contains(&"com1 ＿.dat".to_string()));
        // Original `a：b.txt` keeps its exact name; dirty `a:b.txt` gets `a：b~<4hex>.txt`!
        assert!(names.contains(&"a：b.txt".to_string()));
        let disamb = names
            .iter()
            .find(|n| n.starts_with("a：b~") && n.ends_with(".txt"))
            .expect("dirty colon file should be disambiguated with preserved .txt extension");

        // 4. Verify reading every sanitized / disambiguated / nested file returns exact bytes!
        assert_eq!(read_all(&san, &ctx, "a：b.txt").await, b"original-fullwidth");
        assert_eq!(read_all(&san, &ctx, disamb).await, b"dirty-colon");
        assert_eq!(read_all(&san, &ctx, "CON＿").await, b"con-bare");
        assert_eq!(read_all(&san, &ctx, "nul＿.txt").await, b"nul-ext");
        assert_eq!(read_all(&san, &ctx, "com1 ＿.dat").await, b"com1-space");
        assert_eq!(read_all(&san, &ctx, "notes．").await, b"dot");
        assert_eq!(read_all(&san, &ctx, "notes␠").await, b"space");
        assert_eq!(
            read_all(&san, &ctx, "dir：1/sub？2/a＊b＼c\u{2407}.log").await,
            b"nested-dirty"
        );
    });
}

#[test]
fn disambiguate_case_folds_and_eliminates_case_collisions_without_alias_leaks() {
    futures_lite::future::block_on(async {
        let mem = Arc::new(MemFs::new(0x20));
        mem.state().insert_file(p("Readme.md"), b"UPPER").unwrap();
        mem.state().insert_file(p("readme.md"), b"lower").unwrap();
        mem.state().insert_file(p("README.MD"), b"ALLCAPS").unwrap();

        let san = NameSanitizerNode::new(
            mem,
            NameSanitizerConfig {
                profile: SanitizeProfile::Windows,
                mode: SanitizeMode::Fullwidth,
                disambiguate_case: true,
                max_segment_len: 255,
            },
            0x9002,
        );
        assert_eq!(san.capabilities().case_semantics, CaseSemantics::CaseInsensitive);
        assert_eq!(san.capabilities().mutability, Mutability::ReadOnly);

        let ctx = IoCtx::default();
        let items = san.list(&ctx, VfsPathRef::ROOT, None).await.unwrap();
        assert_eq!(items.len(), 3);

        // UTF-8 byte order: "README.MD" < "Readme.md" < "readme.md", so "README.MD" wins bare slot!
        let names: Vec<String> = items.iter().map(|m| m.canonical_name.to_string()).collect();
        assert!(names.contains(&"README.MD".to_string()));
        let lower_disamb = names
            .iter()
            .find(|n| n.starts_with("readme~") && n.ends_with(".md"))
            .expect("readme.md disambiguated");
        let mixed_disamb = names
            .iter()
            .find(|n| n.starts_with("Readme~") && n.ends_with(".md"))
            .expect("Readme.md disambiguated");

        // Case-insensitive lookup for "readme.md" resolves to winner "README.MD" (no alias leak!).
        let m = san.lookup(&ctx, p("readme.md")).await.unwrap();
        assert_eq!(m.canonical_name.as_ref(), "README.MD");
        assert_eq!(read_all(&san, &ctx, "readme.md").await, b"ALLCAPS");
        assert_eq!(read_all(&san, &ctx, mixed_disamb).await, b"UPPER");
        assert_eq!(read_all(&san, &ctx, lower_disamb).await, b"lower");
    });
}

#[test]
fn percent_mode_is_strict_bijection_with_zero_directory_scans() {
    futures_lite::future::block_on(async {
        let mem = Arc::new(MemFs::new(0x30));
        mem.state()
            .insert_file(p("a:b%c?/CON.txt"), b"percent-payload")
            .unwrap();
        mem.state().insert_file(p("100% pure.txt"), b"literal-pct").unwrap();

        let spy = CountingNode::new(mem);
        let san = NameSanitizerNode::new(
            Arc::clone(&spy) as Arc<dyn FsNode>,
            NameSanitizerConfig {
                profile: SanitizeProfile::Windows,
                mode: SanitizeMode::Percent,
                disambiguate_case: false,
                max_segment_len: 255,
            },
            0x9003,
        );
        let ctx = IoCtx::default();

        // Direct O(1) lookup + open_read on dirty percent-encoded path with ZERO list() calls!
        spy.reset();
        assert_eq!(
            read_all(&san, &ctx, "a%3Ab%25c%3F/%43ON.txt").await,
            b"percent-payload"
        );
        assert_eq!(read_all(&san, &ctx, "100%25 pure.txt").await, b"literal-pct");
        // Non-canonical encoding (`%20` in middle of filename) is rejected so no alias exists!
        assert_eq!(
            san.lookup(&ctx, p("100%25%20pure.txt"))
                .await
                .unwrap_err()
                .kind(),
            VfsErrorKind::NotFound
        );
        assert_eq!(
            spy.lists(),
            0,
            "bijective percent mode must never call upstream.list() during lookup/open_read"
        );
    });
}

#[test]
fn overlong_segment_is_truncated_with_extension_preserved() {
    futures_lite::future::block_on(async {
        let mem = Arc::new(MemFs::new(0x40));
        let long_name = format!("{}.json", "x".repeat(80));
        mem.state().insert_file(p(&long_name), b"{}").unwrap();

        let san = NameSanitizerNode::new(
            mem,
            NameSanitizerConfig {
                profile: SanitizeProfile::Windows,
                mode: SanitizeMode::Fullwidth,
                disambiguate_case: false,
                max_segment_len: 32,
            },
            0x9004,
        );
        let ctx = IoCtx::default();
        let items = san.list(&ctx, VfsPathRef::ROOT, None).await.unwrap();
        assert_eq!(items.len(), 1);
        let disp = items[0].canonical_name.as_ref();
        assert!(disp.len() <= 32, "len={} > 32: {disp}", disp.len());
        assert!(disp.ends_with(".json"), "extension not preserved: {disp}");
        assert_eq!(read_all(&san, &ctx, disp).await, b"{}");
    });
}

#[test]
fn toml_graph_compiles_name_sanitizer() {
    let mut reg = GraphRegistry::new();
    anymount_source_memfs::register(&mut reg);
    anymount_ops::register(&mut reg);

    let graph = LogicalGraph::from_toml_str(
        r#"
        [nodes.mem]
        type = "memfs"

        [nodes.safe]
        type = "name_sanitizer"
        input = "mem"
        profile = "windows"
        mode = "fullwidth"
        disambiguate_case = true
        max_segment_len = 255
        "#,
        &reg,
    )
    .expect("parse TOML");
    let state = StatefulRegistry::new();
    let node = graph
        .compile_node("safe", SinkExecModel::AsyncEventLoop, &reg, &state)
        .expect("compile name_sanitizer");
    assert_eq!(node.capabilities().mutability, Mutability::ReadOnly);
    assert_eq!(
        node.capabilities().case_semantics,
        CaseSemantics::CaseInsensitive
    );
}

#[test]
fn mixed_case_upstream_still_disambiguates_case_collisions() {
    #[derive(Debug)]
    struct CaseInsensitiveEmpty;

    impl FsNode for CaseInsensitiveEmpty {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                mutability: Mutability::ReadOnly,
                case_semantics: CaseSemantics::CaseInsensitive,
            }
        }

        fn lookup(&self, _ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            MaybeAsync::ready(Err(anymount_core::VfsError::not_found(path.as_str())))
        }

        fn list(
            &self,
            _ctx: &IoCtx,
            _path: VfsPathRef<'_>,
            _limit: Option<usize>,
        ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
            MaybeAsync::ready(Ok(Vec::new()))
        }

        fn open_read(
            &self,
            _ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            MaybeAsync::ready(Err(anymount_core::VfsError::not_found(path.as_str())))
        }

        fn volume_space_hint(
            &self,
            _ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            MaybeAsync::ready(None)
        }
    }

    futures_lite::future::block_on(async {
        let win_branch = Arc::new(CaseInsensitiveEmpty);
        let cs_branch = Arc::new(MemFs::new(0x51));
        cs_branch
            .state()
            .insert_file(p("Readme.md"), b"UPPER")
            .unwrap();
        cs_branch
            .state()
            .insert_file(p("readme.md"), b"LOWER")
            .unwrap();

        let combined = Arc::new(
            anymount_ops::CombineNode::try_new(
                vec![
                    (
                        anymount_core::VfsPath::parse_posix("/win").unwrap(),
                        win_branch as Arc<dyn FsNode>,
                        0x101,
                    ),
                    (
                        anymount_core::VfsPath::parse_posix("/mem").unwrap(),
                        cs_branch as Arc<dyn FsNode>,
                        0x102,
                    ),
                ],
                0x9005,
            )
            .unwrap(),
        );
        assert_eq!(combined.capabilities().case_semantics, CaseSemantics::Mixed);

        let san = NameSanitizerNode::new(
            combined,
            NameSanitizerConfig {
                profile: SanitizeProfile::Windows,
                mode: SanitizeMode::Fullwidth,
                disambiguate_case: true,
                max_segment_len: 255,
            },
            0x9006,
        );
        assert_eq!(
            san.capabilities().case_semantics,
            CaseSemantics::CaseInsensitive
        );

        let ctx = IoCtx::default();
        let items = san.list(&ctx, p("mem"), None).await.unwrap();
        let names: Vec<&str> = items.iter().map(|m| m.canonical_name.as_ref()).collect();
        assert_eq!(names.len(), 2);
        assert_ne!(
            names[0].to_lowercase(),
            names[1].to_lowercase(),
            "Mixed upstream must still disambiguate case-colliding entries: {names:?}"
        );
        let mut payloads: Vec<Vec<u8>> = Vec::new();
        for name in names {
            let full = format!("mem/{name}");
            payloads.push(read_all(&san, &ctx, &full).await);
        }
        payloads.sort();
        assert_eq!(payloads, vec![b"LOWER".to_vec(), b"UPPER".to_vec()]);
    });
}
