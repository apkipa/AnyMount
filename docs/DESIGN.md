# AnyMount Architecture & Design Specification (RFC v0.4)

> **定位**：一个面向现代操作系统的**声明式、可组合、图编译优化驱动的虚拟文件系统（Composable Graph VFS）引擎**。  
> 多来源入口（本地路径 / 内存 / 网盘协议） → 任意 DAG 变换编排（Overlay / Combine / 过滤 / 封包解开 / 加解密 / 解压 / 显式缓存 / WASM 扩展） → 多协议出口挂载（WinFsp / Dokany / FUSE / WebDAV / NFSv3）。

---

## 1. 设计目标与核心原则

### 1.1 六大架构原则
1. **Read-Only First（默认只读优先）**
   * 绝大多数变换节点（解包、解压、解密、过滤、聚合）天然是只读视图。核心引擎围绕**纯只读、无副作用视图**构建，大幅降低算子开发门槛，并彻底解放多出口共享与图级编译优化。
   * 写入/删除（CRUD）作为显式的可选能力（Opt-in），绝大部分“可写挂载”需求通过 **`overlay`（多层叠加 + 可选 `upper` 可写层）** 兜底，不强迫封包或压缩算子实现脆弱的原地随机改写。
2. **统一 `FsNode` 连线 + 运行期互斥 `Blob / Tree` 载荷**
   * **图连线层统一**：全图主数据连线只传递一种统一端口 **`FsNode`**（不割裂 `Blob` / `Tree` 连线类型，也不搞不可靠的静态 `RootKind` 猜测与偷偷套壳）。所有算子支持单 `Blob` 直接变换 / 整 `Tree` 按 `match` 广播；卷出口挂载目录视图，若需将单文件暴露于卷根下，直接显式通过 `combine` 挂载到目标文件名即可。
   * **路径实体严格互斥**：挂载视图的任意具体路径下，载荷要么是 `Blob`（字节数据），要么是 `Tree`（目录容器），绝不同时兼任，避免 Reiser4 式双栖节点带来的锁死锁、双倍计费与 POSIX/Win32 契约破坏。
3. **控制面与数据面彻底分离 + 有状态资源托管**
   * **数据面**：不可变（Immutable）的 DAG 快照及其编译产物 `ExecutionPlan`，通过 `ArcSwap` 实现无锁原子热切换；每个已打开句柄绑定打开时的 `Arc<ExecutionPlan>`。
   * **控制面**：通过 **`StatefulRegistry`** 独立托管全部有状态资源（Source 连接池、`OverlayState`、`Unpack`/索引池、Sink 驱动盘符），支持跨热重载无缝复用与原子预算热调，彻底避免双份状态冲突与热重载丢状态。
4. **核心零隐式数据缓存（Cache-as-a-Node）**
   * 核心引擎不内置隐式文件内容缓存或常驻普通目录缓存，避免脏读、失效地狱以及与 OS Page Cache 的双重缓存浪费。
   * 通用数据缓存（`meta_cache`、`block_cache`、`seek_bridge`）全部作为**显式可插拔图节点**；仅对重建代价高昂的**节点内部衍生索引**（如 `unpack` TOC、`decompress` 增量 Checkpoint、跨 `CaseSensitive → CaseInsensitive` 折叠索引）提供受**节点内 `budget` + `idle_ttl` + 上游指纹校验**约束的宽限池（零脏读、不持有宿主文件锁）。
5. **执行模型多态（Sans-I/O 核函数 + 编译期按出口绑定）**
   * 纯计算核函数与 I/O 调度彻底解耦，**逻辑图（Logical DAG）在编译期按出口静态声明的 `SinkModel`（`SyncThreadPool` / `AsyncEventLoop`）绑定为物理执行图**（有状态节点经 `StatefulRegistry` 共享 `Arc<State>`），彻底消除运行期 I/O 模式分派与跨层耦合。
   * 数据面读操作由 `open_read` 展平为 80 字节不可变 **`BlobPlan`**（`BlobSource` 含 `Memory(Bytes)` 零拷贝切片），底层不透明随机读边界按本质二分为「纯同步直写（`SyncBlobReader`）」与「通用双模/异步屏障（`BlobReader`，支持 `read_owned -> Bytes` 与可选直写 `read_into`）」，不同 Sink 自动走最优路径（Dokany/WinFsp 同步直通 / 异步 `STATUS_PENDING`、WebDAV 全异步 / IOCP / `io_uring`、Linux 只读 FUSE Passthrough）。
6. **纯 Rust 轻量工具链 + 沙箱扩展（放弃重型 LLVM 依赖）**
   * 不引入 40~100 MB 的 C++ LLVM 依赖；内置算子链通过 **零拷贝 `BlobPlan` 展平 + L1 32 KiB 分块 `KernelChain` + Rust 原生 AOT SIMD** 即可跑出 12–70+ GiB/s 吞吐（详测见 `bench/KERNEL_FUSION_BENCH.md`）；
   * 运行期用户自定义热路径扩展保留为 **TODO（L2 `Wasmtime` / Cranelift 沙箱插件**，C / Rust / Zig 以 `-O3 -msimd128` 编成跨平台 `.wasm`，原生 128-bit SIMD + 完全内存安全沙箱，必要时可复用同一 Cranelift 后端做多节点 Wasm SIMD128 字节码融合）+ 可选 `subprocess_node`。

### 1.2 明确的 Non-Goals（v0.1 阶段不做）
* 不做跨重启持久化白化数据库（砍掉 `SidecarJournal` / WAL / `OciPrefix` —— `overlay` 收敛为 `whiteout = "none" | "memory"`；永久隐藏下层文件通过声明式 `filter` 节点实现）。
* 不做 `Overlay::LogicalRedirect`（下层目录重命名统一返回 `CrossDevice` / `EXDEV`）。
* 不在核心（`anymount-core`）引入 LLVM C++ 依赖，也不在每次读写热路径上运行脚本解释器（可选 crate `anymount-op-script` 仅在封包冷路径 TOC 解析时运行一次沙箱 Rhai 脚本，输出原生零拷贝 `BlobPlan`）。
* 不在 v0.1 耦合重型桌面 GUI（先以 TOML DSL + CLI + GUI-Ready 控制面契约跑通）。

---

## 2. 总体分层架构与 Workspace 布局

```mermaid
flowchart TB
    subgraph CP["控制面 (Control Plane / Supervisor)"]
        CFG["TOML DSL / 控制 API / 未来可视化 UI"]
        COMP["图校验器与编译器 (DAG 校验 · 能力格推导 · Radix Trie · 代数折叠)"]
        REG["StatefulRegistry (Source · OverlayState · 索引池跨热重载复用)"]
        LIFE["资源生命周期管理器 (Sink 装卸 · 自环检测 · Draining 守护)"]
        DIAG["诊断引擎 (EXPLAIN / TRACE / tracing reload)"]
    end

    subgraph DP["数据面 (Data Plane — Immutable ExecutionPlan Snapshot)"]
        direction LR
        SRC["叶子入口 (local · memfs · opendal)"]
        TREE["树与路由层 (Radix Trie · MaybeAsync · Combine · Overlay · Unpack)"]
        PROJ["命名空间投影层 (CaseFold · NameSanitizer · 懒 DirHandle)"]
        BLOB["展平数据面 (BlobPlan · BlobExecutor · 显式 Cache · Wasmtime)"]
        SRC --> TREE --> PROJ
        TREE --> BLOB
    end

    subgraph OUT["出口层 (OS Sinks — 元数据走 PROJ，数据读走 BLOB)"]
        WINFSP["WinFsp (Sync Direct + STATUS_PENDING) / Dokany"]
        FUSE["fuse3 / fuser (+ 只读 FUSE Passthrough)"]
        PROTO["WebDAV (Async + IOCP/io_uring) / NFSv3 (nfsserve)"]
    end

    CFG --> COMP
    COMP -- "ArcSwap 无锁原子热切换" --> DP
    REG -. "句柄/状态保活" .-> SRC & TREE
    LIFE -. "生命周期 & 取消门控" .-> OUT
    PROJ --> WINFSP & FUSE & PROTO
    BLOB --> WINFSP & FUSE & PROTO
    DIAG -. "只读探针" .-> COMP & DP
```

### 2.1 Rust Workspace 目录规划
采用 **Rust（Edition 2024）** 实现，核心 crate（`anymount-core`、`anymount-graph`、`anymount-ops`）严格启用 **`#![forbid(unsafe_code)]`**，不依赖宿主 `std::fs`；所有 OS FFI 与平台原生句柄严格隔离在 `anymount-sources` 与 `anymount-sinks` 边界内：

```text
AnyMount/
├── docs/
│   └── DESIGN.md                  # 本架构设计文档 (RFC v0.4)
├── crates/
│   ├── path-charset/              # path-charset（独立通用库，无 anymount- 依赖）：短路径/文件名集合的 0x5C 安全编码检测与解码（CrossEntropyDetector，仅依赖 encoding_rs + oem_cp）[forbid(unsafe)]
│   ├── dokan2-dl/                 # dokan2-dl（独立通用库，无 anymount- 依赖）：Windows Dokany 2.x（dokan2.dll）纯动态加载 FFI 绑定（libloading，非 Windows 编译为空桩）[FFI unsafe 边界]
│   ├── flate-seek/                # flate-seek（独立通用库，无 anymount- 依赖）：基于纯 Rust zlib-rs（libz-rs-sys）的安全 Sans-I/O 可定位 DEFLATE/Zlib 解压原语（Z_BLOCK zran 32 KiB 滑窗检查点 + 巨型单块 inflateCopy 兜底）[FFI unsafe 边界]
│   ├── core/                      # anymount-core：纯核心 IR（VfsPath、NodeKey、BlobPlan、FsNode、MaybeAsync、VfsError）[forbid(unsafe)]
│   ├── graph/                     # anymount-graph：开放式 NodeFactory/SinkFactory 注册表、DAG/独占约束校验、类型擦除 StatefulRegistry [forbid(unsafe)]
│   ├── sources/
│   │   ├── memfs/                 # anymount-source-memfs：纯内存可写文件系统 [forbid(unsafe)]
│   │   └── local/                 # anymount-source-local：Windows 原生 NT NtCreateFile + IOCP / Linux 纯安全 rustix openat2(NO_SYMLINKS|BENEATH) + pread/pwrite [唯一入口 unsafe 隔离边界（仅 Windows NT FFI）]
│   ├── ops/
│   │   ├── core/                  # anymount-ops：纯算子（combine、overlay、filter、sub_tree、sub_range、read_only、xor、name_sanitizer）[forbid(unsafe)]
│   │   ├── archive/               # anymount-archive：融合归档算子（UnpackNode）+ 可插拔格式驱动接口（ArchiveFormat / ArchiveRegistry / ArchiveTree / ArchivePool）[forbid(unsafe)]
│   │   ├── cache/                 # anymount-op-cache：基于 moka 的 W-TinyLFU block_cache 与 TTL meta_cache [forbid(unsafe)]
│   │   ├── zip/                   # anymount-op-zip：ZIP/ZIP64/SFX 格式驱动（ZipFormat，基于 rawzip + flate-seek(zlib-rs)）[forbid(unsafe)]
│   │   ├── sevenz/                # anymount-op-7z：7z 格式驱动（SevenzFormat，基于 sevenz-turbo Apache-2.0，LZMA2 多线程/Reset-Chunk 跳点/AES-256/固实缓存 + COPY 零拷贝）[forbid(unsafe)]
│   │   ├── rar/                   # anymount-op-rar：RAR 1.3–5/7 格式驱动（RarFormat，基于 rars Apache-2.0，固实批量缓存 + AES + 旧版编码检测 + Store 零拷贝）[forbid(unsafe)]
│   │   └── script/                # anymount-op-script：QuickBMS 模型冷路径沙箱脚本（Rhai）格式驱动（ScriptFormat）与 unpack_script 工厂，直接装配 UnpackNode 输出原生零拷贝 BlobPlan [forbid(unsafe)]
│   ├── sinks/
│   │   ├── webdav/                # anymount-sink-webdav：基于 dav-server + hyper 的异步流式 WebDAV 出口 [forbid(unsafe)]
│   │   ├── dokany/                # anymount-sink-dokany：Windows Dokany 2.x 出口（基于独立 crate dokan2-dl + sharded-slab 句柄表；跨平台校验编译）[出口回调 unsafe 边界]
│   │   └── fuse/                  # anymount-sink-fuse：Linux 异步 FUSE3 出口（fuse3::raw::Filesystem + NodeKey InodeTable + sharded-slab + 无特权 fusermount3）[forbid(unsafe)]
│   ├── cli/                       # anymount-cli：按 Cargo feature 按需装配的 CLI + adbd 风格后台 daemon + 内嵌 WebUI [forbid(unsafe)]
│   └── app/                       # anymount-app：Windows 无黑框桌面入口与托盘遥控薄壳（平级通过 HTTP 控制面调度 daemon，零引擎依赖）[Win32 托盘 unsafe 边界]
│   # 规划中独立 crate：sources/opendal、sinks/winfsp、sinks/nfs、ops/wasm、daemon
└── Cargo.toml                     # Workspace 根清单（glob members + [workspace.dependencies] + [workspace.lints]）
```

---

## 3. 核心对象模型与 Rust 接口规范

> 本章全部核心类型、Trait 与不变式均由仓库内 **`crates/core`**（`anymount-core`，Rust Edition 2024、`#![forbid(unsafe_code)]`、零 `std::fs` / Tokio 依赖）实装并通过 `cargo test` 编译与单测验证；全工作区 19 个 crate 中有 14 个继承 `[workspace.lints]` `unsafe_code = "forbid"`，仅 `crates/sources/local`（Windows NT FFI，`unix_io` 子模块仍严格 `forbid(unsafe_code)`）、`crates/dokan2-dl`（`dokan2.dll` 动态加载 FFI）、`crates/flate-seek`（`libz-rs-sys` FFI）、`crates/sinks/dokany`（Dokan C 回调桥接）与 `crates/app`（Win32 托盘启动器）五处 OS/FFI 边界显式隔离 `unsafe`。

### 3.1 强类型规范路径（`VfsPathRef<'a>` 与 `VfsPath`）
核心引擎内部**禁止传递裸 `&str` 或 `std::path::Path`**；Trait 参数统一接收零分配借用视图 `VfsPathRef<'a>`，并按**路径段（segment-wise）**实现 `Ord`（彻底修复直接对字符串派生的 `'-'(45) < '/'(47)` 前缀树排序 Bug）：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VfsPathRef<'a>(&'a str); // "" 表示根 "/"；非根形如 "game/data/a.bin"

impl<'a> VfsPathRef<'a> {
    pub const ROOT: Self = Self("");
    pub fn is_root(self) -> bool;
    pub fn as_str(self) -> &'a str;
    pub fn parent(self) -> Option<Self>;                            // 零堆分配
    pub fn file_name(self) -> Option<&'a str>;
    pub fn segments(self) -> impl Iterator<Item = &'a str>;
    pub fn ancestors_top_down(self) -> impl Iterator<Item = Self>;  // 零堆分配，专供 Overlay 祖先拦截！
    pub fn join(self, rel: VfsPathRef<'_>) -> VfsPath;              // 单次分配不可失败规范拼接
    pub fn to_owned_path(self) -> VfsPath;
}

impl Ord for VfsPathRef<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.segments().cmp(other.segments()) // 保证 "a/b" < "a-dir"
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VfsPath { inner: Arc<str> }

impl VfsPath {
    pub fn parse_posix(raw: &str) -> VfsResult<Self>; // 仅 `/` 分隔，无损保留单段名中的 `\`
    pub fn parse_win32(raw: &str) -> VfsResult<Self>; // `\` 与 `/` 均为分隔符
    pub fn join_segment(&self, segment: &str) -> VfsResult<Self>;
    pub fn as_ref(&self) -> VfsPathRef<'_>;
}
```

### 3.2 域隔离派生 `NodeKey(u64)` 与精简单源 `NodeMeta`

**解决 DAG 分叉撞车与 Page Cache 投毒**：放弃易碰撞的覆写式高 32 位 `branch_id`，改用全 64 位非交换雪崩混洗键（`NodeKey::from_non_root` / `derive` 恒避开 `0` 与 `1`，源节点根键约定为 `NodeKey::ROOT = 1`；但 `ROOT_INO = 1` 不强制固化到所有中间算子，算子可自由 `.derive(scope_tag)` 保持域隔离，仅在 FUSE Sink 出口边界将顶层挂载根锚定为 `FUSE_ROOT_ID = 1`）——每经过 DAG 分叉、挂载前缀、变换算子（如 `xor`）或归档展开边界，必须混入稳定编译期 `scope_tag`，确保 `/raw/a.bin`（密文）与 `/game/a.bin`（明文）拥有**完全不同的 `NodeKey`、FUSE Inode 与 WebDAV `ETag`**（`local` 入口内部则从 `(st_dev, st_ino)` 或 Windows `FILE_ID_128` 混洗生成初始 `NodeKey`）。

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeKey(pub u64);

impl NodeKey {
    pub const ROOT: Self = Self(1);
    pub const ROOT_SEED: Self = Self(0xA17B_C3D4_E5F6_1357);
    pub const fn as_u64(self) -> u64;
    pub fn derive(self, scope_tag: u64) -> Self;        // 非交换 64 位雪崩混洗，恒避开 0 与 1
    pub fn derive_pair(self, lo: u64, hi: u64) -> Self; // 供 local 混洗 (st_dev, st_ino) / FILE_ID_128
}

/// 非零纳秒 niche 优化：保证 size_of::<Option<Timestamp>>() == size_of::<Timestamp>() == 16（杜绝 24B 膨胀）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timestamp { secs: i64, nanos_plus_one: std::num::NonZeroU32 }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timestamps {
    pub created: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
    pub changed: Option<Timestamp>, // POSIX ctime / NTFS ChangeTime
}

/// 单一事实来源：由 NodeMeta::blob_fingerprint() 零成本按需拼出（直接复用 NodeMeta.key，零重复 file_id）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobFingerprint {
    pub key: NodeKey,
    pub size: Option<u64>,
    pub modified: Option<Timestamp>,
    pub changed: Option<Timestamp>,
    pub transform_hash: u64,        // 混入 XOR key / sub_range 等算子参数哈希，热改参数立刻失效旧 TOC/ETag！
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlobMeta {
    pub size: Option<u64>,          // None 仅当流式/未知长度源
    pub transform_hash: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind { Blob(BlobMeta), Tree }

#[derive(Debug, Clone)]
pub struct NodeMeta {
    pub key: NodeKey,
    pub canonical_name: Arc<str>,   // 无损保留原始精确大小写
    pub kind: NodeKind,
    pub timestamps: Timestamps,
    pub readonly_attr: bool,        // 文件自身只读属性位（如 NTFS FILE_ATTRIBUTE_READONLY，卷级读写性统一由 Capabilities::mutability 表达）
}
```

**按出口分化的 64 位 Inode 策略**：
* **Windows Dokany / WebDAV 出口**（无 `FORGET` 回调）：打开文件通过无锁分片句柄表（`sharded_slab::Slab<DokanFileContext>`，原始 key 直存 `DOKAN_FILE_INFO.context`，零 `0`-sentinel）定位，`nFileIndex` / `ETag` 直接使用 `meta.key.as_u64()`（零内存占用、永不泄漏、无二次折叠损益）。
* **Linux FUSE3 出口**：直连 `fuse3::raw::Filesystem`，内置由同步 `parking_lot::RwLock`（绝不跨 `.await`）保护的 `InodeTable`，非根 inode 直接取 `NodeKey::from_non_root(meta.key.as_u64())`（保证 `readdir` `d_ino == lookup/stat` `st_ino`），顶层挂载根固定 `ROOT_INO = 1`；每条 `InodeEntry` 独立持有完整 `VfsPath`（父目录 `forget` 不影响活跃子 inode）、处理外部同名替换与 file↔dir 类型翻转（摘除旧 `ino` 分配新 `ino`），并通过 `active_mutables` + 懒记录 `last_meta` 完整支持 Linux 内核 `fstat(unlinked_fd)`（带 `fh = None`）；句柄表同样采用无锁 `sharded_slab::Slab<OpenHandle>`（含带分页快照缓存的 `OpenHandle::Dir`）与带精确 `Drop` 边界回滚的懒 `ReaddirPlusStream`。
* **NFSv3 出口（v0.2）**：见 §6.3（有界 LRU 无状态 64 字节句柄表，基于稳定 `NodeKey` 避免热重载误报 `ESTALE`）。

### 3.3 精简能力格（`Capabilities`）

只保留有真实下游消费者的两维静态能力（均具完备聚合态）；单文件大小由 `BlobMeta.size: Option<u64>`（及便捷方法 `NodeMeta::blob_size()`）直接表达：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutability    { ReadOnly, Partial, Writable }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseSemantics { CaseSensitive, Mixed, CaseInsensitive }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub mutability: Mutability,
    pub case_semantics: CaseSemantics,
}
```

### 3.4 三级字节原语与私有封装 `BlobPlan`

**不可变随机读执行计划 `BlobPlan`**：
* **`BlobPlan`**（私有字段封装、不可变、廉价 `Clone`）：3 态正交 `BlobSource`（`Leaf` / `Extents` / `Transform`）+ 外层统一 `LogicalRange` + `KernelChain`（消除冗余 Trait 与非法缓冲组合）；
* 仅在实际接入非可定位单向流源（如未建索引 `.gz` / 实时流式编码）时按需引入独立流通道，v0.1 核心不保留零生产者的空壳包装（`open_read` 直接返回 `(NodeMeta, BlobPlan)`）。

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadSpan { pub offset: u64, pub len: u64 }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeLen {
    Exact(u64),
    /// 可变全文件直通：避免并发追加写或外部写入后，已有读者被旧长度永久截断！
    LiveToEof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalRange { pub base_offset: u64, pub len: RangeLen }

/// Level 1: 严格逐字节独立原地核函数（输出 byte[i] 仅依赖 byte[i] 与 logical_offset + i）
/// 由 KernelChain 统一维护每核的 `offset_bias: u64` 并在多核大块读取时按 32 KiB L1 分块执行，
/// 核心层对具体算法完全中立（详测见 bench/KERNEL_FUSION_BENCH.md）。
pub trait InPlaceKernel: Send + Sync {
    fn apply(&self, logical_offset: u64, buf: &mut [u8]);
    fn name(&self) -> &'static str;
}

/// Level 2: 通用 Sans-I/O Gather-Scatter 变换（直接统一 Seekable Zstd/LZ4/AES-CBC、
/// BGRA↔RGBA/大小端、Planar↔Interleaved、多文件通道交织、binary_patch 与 2D/3D GPU 纹理 Swizzle！）
/// 算子作者（含 WASM 插件）零 async/I/O 样板；BlobExecutor 自动执行相邻/重叠区间合并与去重、窗口限流与 OOM 护栏。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatherRead {
    pub upstream_idx: usize,
    pub span: ReadSpan,
}

pub trait GatherTransform: Send + Sync {
    fn logical_size(&self) -> u64;
    fn max_gather_bytes(&self) -> usize;
    fn plan_gather(&self, offset: u64, len: usize, out: &mut Vec<GatherRead>) -> VfsResult<()>;
    fn execute(&self, offset: u64, fetched: &[&[u8]], dst: &mut [u8]) -> VfsResult<usize>;
}

/// 连续无冗余片段表项（按顺序紧凑拼接，单块 `Arc<[ExtentEntry]>` 堆分配 + O(log N) 二分定位，支持分片/拼头/稀疏零洞）
#[derive(Clone)]
pub struct ExtentSegment { pub len: u64, pub source: Option<BlobPlan> }

/// 纯同步直写不透明读源：永远写入调用方借用的 `&mut [u8]`（0 堆分配、0 拷贝、天然杜绝向异步内核泄露借用指针）
/// 统一承载：SyncLocal（已校验原生 NT 句柄 + NtReadFile/pread64）、MemFs 等纯同步存储源
pub trait SyncBlobReader: Send + Sync {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<usize>;
}

/// 通用双模不透明随机读屏障：既承载异步存储源（AsyncLocal/IOCP/S3/HTTP），也承载不可穿透代数折叠的有状态/缓存算子屏障
/// （BlockCache、FlateStream、7z、RAR）；可选覆写 `read_into` 解锁同步命中/同步上游直写快路径
pub trait BlobReader: Send + Sync {
    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>>;
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> {
        ReadIntoOut::from_maybe_async(self.read_owned(ctx, offset, dst.len()), dst)
    }
}

#[derive(Clone)]
enum BlobSource {
    Memory(Bytes),
    Sync(Arc<dyn SyncBlobReader>),
    Async(Arc<dyn BlobReader>),
    Extents(ExtentTable),          // 单块 Arc<[ExtentEntry]> (16 B)
    Transform(Arc<TransformPlan>), // 单指针 Arc (8 B，0 拖累)
}

/// 私有字段封装：80 字节，O(1) 零分配克隆；构造/subrange/with_kernel 守住不变式
#[derive(Clone)]
pub struct BlobPlan {
    source: BlobSource,   // 40 B（含 Memory(Bytes) 零拷贝切片）
    range: LogicalRange,  // 24 B
    kernels: KernelChain, // 16 B: Option<Arc<[BoundKernel]>> + 32 KiB L1 分块
}

/// 同步出口专用的无废分支返回：要么已原地填满调用方 `&mut [u8]`，要么自动升格为异步 Future
pub enum ReadIntoOut {
    Filled(usize),
    Pending(BoxFuture<'static, VfsResult<Bytes>>),
}
```

**统一 `BlobExecutor` 与强制不变式**：
1. **统一相位补偿与 L1 分块原地执行**：`BlobPlan::subrange(sub)` 在合并 `range` 的同时，对 `kernels` 全体施加 `offset_bias += sub.base_offset`（对 XOR / AES-CTR / ChaCha20 / 未来 Wasm 核一律通用，无需在核心硬编码具体算子 IR）；多核串联且单次读取大于 `32 KiB` 时按 L1d 分块依次流过各核（实测 `bench/KERNEL_FUSION_BENCH.md` 证明移除 256B LUT 降级后吞吐提升 2.8–3.0×，实机 Dokany 64 KiB 距理想手写 SIMD 单循环仅差 3.2%）；
2. **双入口零包装执行（彻底消除 `ReadTarget`/`ReadOut`/`WriteBuf`）**：
   * 同步出口（WinFsp / Dokany / 同步 FUSE）调用 `BlobExecutor::read_into(&plan, &ctx, offset, &mut dst) -> VfsResult<ReadIntoOut>`：全本地同步链路 0 堆分配、0 拷贝原地解密并填满 `dst` 返回 `Filled(n)`；一旦碰到异步叶子（如 S3 或混拼 `Extents`），无缝升格为 `Pending(fut)`；
   * 异步出口（WebDAV / NFSv3 / 异步 FUSE）调用 `BlobExecutor::read_owned(&plan, &ctx, offset, len) -> MaybeAsync<VfsResult<Bytes>>`：空核链命中 `Memory`/`BlockCache`/`DecodedEntryCache` 时零拷贝切片直交传输层；带 `KernelChain` 时对独占 `Bytes` 走 `try_into_mut()` 原地执行，对共享缓冲自动 CoW；
   * 流式拷贝统一走 `BlobExecutor::copy_to_mutable(&plan, dst_handle, &ctx)`（供 `overlay` Copy-Up 与 WebDAV `COPY` 共享，自动按 64 KiB 分块并响应 `CancelToken`）；
   * **禁止对 `RangeLen::LiveToEof` 用打开快照长度截断读取**，始终读到实时 EOF（Linux 6.9+ FUSE Passthrough 留待 v0.2 真实接通 `FUSE_DEV_IOC_BACKING_OPEN` 时再由叶子按需暴露 FD，不在核心提前保留零消费者标记）。

### 3.5 `MaybeAsync<T>`、纯净 `IoCtx` 与核心 Trait

```rust
/// 隐藏内部 Done 态，本地快路径 0 堆分配，实现 Future + Unpin
pub struct MaybeAsync<T> { /* Ready(T) | Pending(BoxFuture<'static, T>) | Done */ }
impl<T> MaybeAsync<T> {
    pub fn ready(val: T) -> Self;
    pub fn pending<F: Future<Output = T> + Send + 'static>(fut: F) -> Self;
    pub fn try_into_ready(self) -> Result<T, BoxFuture<'static, T>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOffset { At(u64), Append }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteKind  { Any, FileOnly, DirOnly }

#[derive(Debug, Clone, Copy, Default)]
pub struct BasicAttrPatch {
    pub created: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
    pub readonly_attr: Option<bool>,
}

/// 纯净的跨层请求上下文（仅 8 字节指针大小；零源驱动/I/O 模型/冗余 TraceSink 泄漏；日志追踪走 tracing！）
#[derive(Debug, Clone, Default)]
pub struct IoCtx {
    pub cancel: CancelToken,
}

/// 出口向图编译器声明的静态线程模型（供编译期绑定 SyncLocal / AsyncLocal，零运行期分支）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SinkExecModel {
    SyncThreadPool,  // WinFsp / Dokany / fuser
    AsyncEventLoop,  // WebDAV / NFSv3 / fuse3
}

/// 8 字节装箱错误，防止 MaybeAsync<VfsResult<T>> 栈帧膨胀
#[derive(Debug)]
pub struct VfsError(Box<VfsErrorInner>);

pub trait FsNode: Send + Sync {
    fn capabilities(&self) -> Capabilities;
    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>>;
    fn list(&self, ctx: &IoCtx, path: VfsPathRef<'_>, limit: Option<usize>) -> MaybeAsync<VfsResult<Vec<NodeMeta>>>;
    fn open_read(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>>;
    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>>;

    // 写入扩展方法统一收拢在单 Trait 上，默认返回 Err(VfsError::read_only(...))；
    // 调用方如需挂载期/构图期提前判定只读性，直接检查 capabilities().mutability。
    fn open_mutable(
        &self, _ctx: &IoCtx, _path: VfsPathRef<'_>,
        _disposition: CreateDisposition, _read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>> { /* 默认返 ReadOnly */ }
    fn create_dir(&self, _ctx: &IoCtx, _path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> { /* 默认返 ReadOnly */ }
    fn check_deletable(&self, _ctx: &IoCtx, _path: VfsPathRef<'_>, _kind: DeleteKind) -> MaybeAsync<VfsResult<()>> { /* 默认返 ReadOnly */ }
    fn delete(&self, _ctx: &IoCtx, _path: VfsPathRef<'_>, _kind: DeleteKind) -> MaybeAsync<VfsResult<()>> { /* 默认返 ReadOnly */ }
    fn rename(&self, _ctx: &IoCtx, _from: VfsPathRef<'_>, _to: VfsPathRef<'_>, _replace_if_exists: bool) -> MaybeAsync<VfsResult<()>> { /* 默认返 ReadOnly */ }
    fn set_basic_attrs(&self, _ctx: &IoCtx, _path: VfsPathRef<'_>, _patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>> { /* 默认返 ReadOnly */ }
}

/// 句柄级操作绑定已打开 OS 句柄，彻底避免 POSIX unlink/rename 后按路径操作误改错文件！
/// Sync/Async 双向零拷贝：SyncMutableHandle 覆写 read_into/write_slice 直连借用缓冲；
/// AsyncMutableHandle 实现 read_owned/write_owned 直连拥有 `Bytes`（默认桥接无递归循环）。
pub trait MutableBlobHandle: Send + Sync {
    fn read_into(&self, ctx: &IoCtx, offset: u64, dst: &mut [u8]) -> VfsResult<ReadIntoOut> { /* 默认桥接 read_owned */ }
    fn read_owned(&self, ctx: &IoCtx, offset: u64, len: usize) -> MaybeAsync<VfsResult<Bytes>>;
    fn write_slice(&self, ctx: &IoCtx, offset: WriteOffset, data: &[u8]) -> MaybeAsync<VfsResult<usize>> {
        self.write_owned(ctx, offset, Bytes::copy_from_slice(data))
    }
    fn write_owned(&self, ctx: &IoCtx, offset: WriteOffset, data: Bytes) -> MaybeAsync<VfsResult<usize>>;
    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>>;
    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>>;
    fn current_meta(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>>;
    fn set_basic_attrs(&self, ctx: &IoCtx, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>>;
}
```

> **DX 说明**：不采用会导致 Rust `E0119` 一致性冲突的 `SyncFsNode` blanket impl；纯同步叶子节点直接返回 `MaybeAsync::ready(...)`，节点级 `TRACE` 计时包装留待 v0.2 控制面观测增强。

---

## 4. 节点全景清单与核心算子契约

### 4.0 节点全景清单（Node Catalog）

> **统一连线模型**：全图主数据连线均为 **`FsNode`**；任意节点天然支持多下游扇出（`Fork`）。

#### ① 入口节点（Sources：`0 → FsNode`）
| 节点类型 | 读写性 | 核心职责与特性 | 目标版本 |
| :--- | :--- | :--- | :--- |
| `local` | `Writable` | 宿主本地路径源（目录即 `Tree`，单文件即 `Blob`）；v0.1 提供 Windows 原生 NT 同步 / IOCP Proactor 与 Linux `rustix` `openat2`/`pread`/`pwrite`/`fstatvfs`（`io_uring` 与只读 FUSE Passthrough 归入 v0.2） | v0.1 |
| `memfs` | `Writable` | 纯内存文件系统（支持可选 `quota` 字节配额、`OutOfSpace` 限流与真实 `volume_space_hint`；空构造即空树，配 `read_only` 可作只读空根）；零拷贝切片，卸载即焚 | v0.1 |
| `opendal` | 按后端 | 聚合 S3 / WebDAV / SFTP / HTTP / 主流网盘，原生 Async Stream | v0.2 |

#### ② 结构与路由算子（Structure Operators：`FsNode(×N) → FsNode`）
| 节点类型 | 输入端口 | 读写性影响 | 核心职责 | 目标版本 |
| :--- | :--- | :--- | :--- | :--- |
| `combine` | `KeyedMap<Path, FsNode>` | `ReadOnly / Partial / Writable` | 按路径前缀拼接多路输入（可挂 `Tree` 作目录或单 `Blob` 作文件），支持嵌套遮盖与混合读写委派 | v0.1 |
| `overlay` | `layers: Variadic<FsNode>` + 可选 `upper: FsNode` | 无 `upper` 为 `ReadOnly`；有 `upper` 为 `Writable` | **统一多层只读合并与多层 CoW Overlay**（`whiteout = "none" \| "memory"`，彻底砍掉 `SidecarJournal`/WAL） | v0.1 |
| `sub_tree` | `FsNode` | 继承上游 | 截取上游指定子路径（目录或单文件）作为新根 | v0.1 |
| `read_only` | `FsNode` | 强制 `ReadOnly` | 显式剥离写入能力 | v0.1 |
| `filter` | `FsNode` | 继承上游 | v0.1 按 `exclude_names`（`globset` 通配符）、`exclude_suffixes`、`ignore_os_junk` 与 `case_sensitive` 过滤目录项（正则/大小/类型过滤归入 v0.2） | v0.1 |
| `path_rewrite` | `FsNode` | 降为 `ReadOnly` | 仅限**可逆双射/前缀映射**的虚拟路径重命名与目录重排（保证 O(1) 反向 `lookup`） | v0.2 |
| `name_sanitizer` | `FsNode` | 降为 `ReadOnly` | 跨平台非法字符清洗（`windows` / `posix_strict`）与可选大小写冲突消歧（`disambiguate_case`，统一原 `case_fold` 语义）：支持全角可读替换 + 保留扩展名 `~<4hex>` 确定性消歧（干净路径命中与负查询均 $O(1)$ 零 `list()`），以及严格双射 `percent` 模式（全路径 $O(1)$ 无状态反演） | v0.1 |

#### ③ 维度变换算子（Container Operators：`FsNode → FsNode`）
| 节点类型 | 行为（`FsNode` 树内归档投影） | 读写性影响 | 核心职责 | 目标版本 |
| :--- | :--- | :--- | :--- | :--- |
| `unpack` | 单一融合归档算子（`anymount-archive::UnpackNode`）：按 `detect = "suffix" \| "magic"` 惰性将匹配归档投影为子 `Tree`，支持 `recursive = true` 任意顺序递归解包 | 降为 `ReadOnly` | **可插拔格式驱动层（`ArchiveFormat` / `ArchiveRegistry`，驱动不是 `FsNode`）**，单个算子统一分发已注册格式并共享一份 `ArchivePool`（`toc_budget` + `decode_budget`）与统一解码内存上限 `memory_limit`（默认 `1 GiB`），支持魔数优先识别（改名 `.pak` / 错后缀仍正确分发）与跨格式任意嵌套（如 `outer.7z/inner.zip/deep.rar`）：<br/>• `zip`（`anymount-op-zip`：`rawzip` + 共享 Sans-I/O `FlateStreamReader`/`DeflateSeekIndex`，ZIP/ZIP64/SFX、`0x7075` + Bit 11 + `0x5C` 安全编码检测、Store 零拷贝 `subrange`）；<br/>• `7z`（`anymount-op-7z`：`sevenz-turbo` Apache-2.0，纯 Rust 许可后端 + 多线程 LZMA2 解码 + Reset-Chunk 零字典跳点 + AES-256/固实块缓存 + `COPY` 零拷贝）；<br/>• `rar`（`anymount-op-rar`：`rars` Apache-2.0，RAR 1.3–5/7、固实批量缓存 + `ReadCancellation` 实时取消 + AES + 旧版编码检测 + Store 零拷贝）。每个格式驱动保持独立可选 Cargo feature 裁剪。 | v0.1 |
| `unpack_script` | `anymount-op-script` 图工厂直接用 `ScriptFormat: ArchiveFormat` 装配 `UnpackNode`，按 `suffix` 惰性投影任意私有二进制封包为子 `Tree` | 降为 `ReadOnly` | **QuickBMS 模型冷路径沙箱脚本解包器（Rhai）**：复用 `anymount-archive` 的路径安全校验（Zip Slip / Windows 盘符前缀拒收）、`BlobPlanReadSeek`、`FlateStreamReader`/`DeflateSeekIndex`、树构建与 `ArchivePool`；仅首次展开时于 `blocking::unblock` 执行一次脚本，内置 `BinaryReader`、`mem_reader`（`MEMORY_FILE`）、`xor_bytes`/`inflate_bytes`/`zlib_bytes`/`crc32`、`detect_encoding`/`decode_bytes`，输出原生零拷贝 **`BlobPlan`**，受 `max_ops` 与 `CancelToken` 双重沙箱护栏约束 | v0.1 |
| `pack` | 输入 `Tree` → 输出单个虚拟 `Blob`（如 `.tar` / `.iso`） | 降为 `ReadOnly` | 反向实时虚拟打包 | v0.3 |

#### ④ 字节内容算子（Blob Operators：`FsNode → FsNode`，单 `Blob` 直作用 / `Tree` 按 `match` 广播）
| 节点类型 | 对应原语 | 读模式 | 核心职责 | 目标版本 |
| :--- | :--- | :--- | :--- | :--- |
| `sub_range` | Level 0 `LogicalRange` | `RandomAccess` | 定长去头/截尾切片，零拷贝代数合并 | v0.1 |
| `xor` | Level 1 `InPlaceKernel` | `RandomAccess` | 重复密钥 XOR，1/2/4/8B 密钥按 64-bit 广播走 Rust AOT SIMD 快路径，跨 `sub_range` 由 `KernelChain` 自动维护 `offset_bias` | v0.1 |
| `cipher` | Level 1 / Level 2 | `RandomAccess` | `AES-CTR`/`ChaCha20`（原地核）与 `AES-CBC`/`AES-XTS`/`AES-GCM`（块编解码） | v0.2 |
| `decompress` | Level 2 / `BlobReader` / `SequentialStream` | 分块 / 增量 Checkpoint / 流式 | Seekable Zstd、LZ4、BGZF 分块随机读；单流 Gzip/Bzip2 支持边解压边建增量 Checkpoint 索引（`BlobReader`），禁用索引时退回 `SequentialStream` | v0.2 |
| `chunker` / `concat` | `BlobSource::Extents` | `RandomAccess` | 将多路单 `Blob` 或分片按连续片段表无缝拼成单个逻辑大文件 | v0.2 |
| `binary_patch` | `Extents` / `GatherTransform` | `RandomAccess` | 基于原文件 + 差分补丁实时合成打补丁后的文件视图 | v0.3 |
| `swizzle` / `interleave` | Level 2 `GatherTransform` | `RandomAccess` | GPU 纹理 Morton/Tegra 解交织、Planar↔Interleaved、多文件通道合并、大小端/`BGRA↔RGBA` 置换（极端全局转置可配合显式 `block_cache`） | v0.2 |

#### ⑤ 显式缓存与桥接算子（Explicit Cache & Bridge：`FsNode → FsNode`，默认不插入）
| 节点类型 | 核心职责 | 目标版本 |
| :--- | :--- | :--- |
| `meta_cache` | 基于 `moka` 的并发 TTL 目录与属性缓存（支持全量列表预热 `lookup`、按条目 `Expiry` 区分正向/`negative_ttl`、写穿失效，专治慢网盘/高频目录遍历） | v0.1 |
| `block_cache` | 基于 `moka` 的有界 W-TinyLFU 并发内存分块读取缓存（按 `(BlobFingerprint, block_idx)` 索引、按字节权重淘汰、写穿失效、经 `BlobExecutor` 统一驱动同步/异步上游 `BlobPlan`，消除 ZIP DEFLATE 反复重解压） | v0.1 |
| `seek_bridge` | 将 `SequentialStream` 按需/懒索引物化为 `RandomAccess`（**绝不在 `list()` 中触发全量解压**，按需在 `open_read` 时建立） | v0.2 |

#### ⑥ 用户自定义自由度（4 层渐进光谱，零内核侵入、零 LLVM 重依赖）
| 节点 / 扩展方式 | 层级 | 核心职责与执行方式 | 目标版本 |
| :--- | :--- | :--- | :--- |
| 开放 `NodeFactory` / `SinkFactory` | L0 Rust SDK | **`anymount-graph` 对所有源/算子/出口零编译依赖**，外部 Rust crate 经 `GraphRegistry::register_node/register_sink` 与类型擦除 `StatefulRegistry::get_or_init_arc::<T>` / `get_or_try_init_arc::<T, E>` 直接注册自定义 TOML `type`，与内置节点 100% 平权 | v0.1 |
| `unpack_script` | L1 冷路径脚本（QuickBMS 模型） | 零编译器、15 行内联/外置 Rhai 脚本解析任意私有二进制封包（含加密/压缩头 `MEMORY_FILE`、多段分片 `emit_extents`、多语种自动编码检测），输出原生 `BlobPlan` 保持热路径零拷贝/SIMD | v0.1 |
| `subgraph` | L1.5 宏节点 | 打包复用子图并保存为带参模板，构图期内联展开（0 开销） | v0.2 |
| `wasm_node` | L2 热路径沙箱插件 | **Wasmtime（Cranelift）**跨平台加载由 **C / Rust / Zig（`-O3 -msimd128`）**编译的 `.wasm`（支持本机有 `clang`/`zig` 时对 `.c`/`.zig` 源码一键自动编译热重载）；用于自定义高吞吐热路径加解密/解压/GPU 纹理反交织算子，跑原生 128-bit SIMD + 完全内存沙箱 | v0.3 |
| `subprocess_node` | L3 可选进程隔离 | 专供无法编译为 WASM 的原生闭源 C/C++ DLL（防 Segfault 拖垮主进程）、降权安全沙箱或外部语言进程（Job Object + 共享内存，冷路径同样可直接返回 `BlobPlan` 绕过热路径 IPC） | v0.3 |

#### ⑦ 出口挂载节点（Sinks：`FsNode → OS / Protocol`）
| 节点类型 | 目标平台 | 核心特点 | 目标版本 |
| :--- | :--- | :--- | :--- |
| `dokany` | Windows | LGPLv3 `libloading` 动态加载 `dokan2.dll`（独立可选 feature）；Sync Direct 零拷贝 `read_into` 快路径、无锁 `sharded-slab` 句柄表、精确单名 `lookup()` 短路、`DokanIsNameInExpression` 完整通配符、2 阶段删除、用户会话免 UAC 挂盘 | v0.1 |
| `fuse` | Linux | 纯 Rust `MIT` 异步 FUSE3 出口（直连 `fuse3::raw::Filesystem` + `NodeKey` `InodeTable` + 无锁 `sharded-slab` 句柄表 + 分页 `DirSnapshot` + 懒 `ReaddirPlusStream` 边界回滚 + 无特权 `fusermount3`，`#![forbid(unsafe_code)]`，独立可选 feature）；支持完整 CRUD、`rename2(RENAME_NOREPLACE)`、`statfs`、`unlink-while-open`（含 `fstat(unlinked_fd)`）与跨 Sink 即时一致性 | v0.1 |
| `webdav` | 全平台 | 免驱动 HTTP/WebDAV 服务（`dav-server 0.12` + `hyper 1`）；全异步流式 + IOCP/`blocking::unblock` + RFC 4918 `LOCK`/`COPY`/`Range`/`ETag` | v0.1 |
| `winfsp` | Windows | 高性能原生盘符/NTFS 目录挂载；独立可选开源 feature，支持 Sync Direct 快路径与安全门控 `STATUS_PENDING` | v0.2 |
| `nfs` | 全平台 | 免驱动本地 NFSv3 服务（`nfsserve`） | v0.2 |

---

### 4.1 `overlay`（多层合并 & CoW Overlay）完整契约
`overlay` 接收有序只读列表 `layers: Vec<Arc<dyn FsNode>>`（从高到低优先级）+ 可选可写节点 **`upper: Option<Arc<dyn FsNode>>`**（要求 `capabilities().mutability != Mutability::ReadOnly`，绝不硬编码 `std::fs`）。

1. **极简白化模式（彻底移除 `SidecarJournal`/WAL/`OciPrefix`）**：
   * `whiteout = "none"`（类似 Plan 9 / `rclone union` / MO2）：新增与 Copy-Up 修改永久落入 `upper`；删 `upper` 文件直接物理删；删纯 `lower` 只读文件返 `ReadOnly`（需永久隐藏下层文件则在图里用声明式 `filter` 节点）。
   * `whiteout = "memory"`（会话级白化，推荐默认）：支持运行期内完整删除与重建下层文件/目录，白化表、`OpaqueDir` 集合与 `origin_key`（Copy-Up Inode 保持表）保存在由控制面 `StatefulRegistry` 托管的纯内存 **`Arc<OverlayState>`** 中——跨图热重载保活不丢状态、**零双源崩溃分裂、零文件锁自死锁、`upper` 目录 100% 干净**！
2. **祖先遮蔽强制截断（防 File-over-Dir 与后代泄漏）**：
   * 每次 `lookup` / `list` / `open` 必须用 `path.ancestors_top_down()` 自顶向下逐级检查：一旦在某层或 `upper` 遇到任意祖先是 **`Blob`（普通文件）**、**`Whiteout`** 或 **`OpaqueDir`**，立刻截断、禁止继续穿透查询下层；
   * 对目录写入 `Whiteout` 或 `OpaqueDir` 时，原子清理该目录所有后代的白化/不透明记录。
3. **极简无死锁并发与安全 Copy-Up**：
   * **明确锁边界**：内存状态表（`whiteouts`、`opaque_dirs`、`origin_keys`）由一把**纳秒级 `RwLock`** 保护，读路径（`lookup`/`list`/`open_read`）只在查内存表时持读锁、**查完立即放锁，绝不持锁做任何 `upper`/`lower` I/O 或跨 `.await`**；写提交（`delete`/`create_dir`/`rename` 与 Copy-Up 最终提交）经一把写互斥锁串行化，保证 `upper` 命名空间变更与内存表更新严格一致；
   * **无锁数据拷贝 + Stage 2 写锁复核**：Copy-Up 耗时的“按 `BlobExecutor::copy_to_mutable` 同步/异步分块读 `lower` → 写入隐藏暂存区（`upper/.anymount-stage/<id>`，严格从 `list`/`lookup`/用户创建中屏蔽）→ `flush()`”阶段**完全不持锁**（v0.1 在错误路径即时 `upper.delete` 清理暂存文件，异步 Future 被外部直接 Drop 时的后台 RAII 清理守卫规划于 v0.2）；仅在最终微秒级提交阶段获取写锁并复核 3 件事：① 祖先路径未被白化或改为普通文件；② 目标未在暂存期间被并发删除（若是则删 `tmp` 返 `NotFound`）；③ 目标未已被其他线程抢先 Copy-Up（若是则删 `tmp` 打开已有 `upper` 文件），通过后再原子执行 `ensure_parents → rename(tmp, target) → 清理白化并记录 origin_key`；`TruncateExisting`/`CreateOrTruncate` 直接跳过读 `lower`；
   * `lower`-only 文件执行 `set_basic_attrs` 或 `rename` 时自动触发 Copy-Up（`rename` 后若 `whiteout = "memory"` 则写 `Whiteout(from)`，若 `whiteout = "none"` 则报 `CrossDevice`）；含 `lower` 内容的目录 `rename` 统一返回 `CrossDevice`（`EXDEV` / `STATUS_NOT_SAME_DEVICE`，由 OS 文件管理器平滑回退复制+删除）。
4. **大小写治理内聚于 `overlay` 边界（彻底堵住多 Sink 绕过漏洞）**：
   * 当 `upper.case_semantics == CaseInsensitive` 且任一 `lower` 为 `CaseSensitive` 时，**强制由 `overlay` 节点自身执行 `case_policy`（默认 `"shadow"`，同层内按 UTF-8 字节序确定性胜出，且白化键按与 `upper` 一致的折叠表规范化）**——无论下游挂了 WinFsp 还是 WebDAV，所有出口看到的视图与写入规则 100% 一致，绝不发生 NTFS 静默双写覆盖或删后诈尸！
   * 图校验器禁止两个 `overlay` 共用同一 `upper` 节点。

### 4.2 `unpack`（融合封包 / 归档展开算子与可插拔格式驱动层）契约
* **两层职责分离（算子 vs 格式驱动）**：图中的 `unpack` 是单一融合 `FsNode`（`anymount-archive::UnpackNode`），统一负责路径拆分、任意顺序递归嵌套、两阶段检测、共享内存池预算与 `NodeKey` 域隔离；具体归档格式（`zip` / `7z` / `rar` / `script`）仅实现 `ArchiveFormat`（`BlobPlan -> ArchiveToc`）并注册到 `ArchiveRegistry`，**不是 `FsNode`**，彻底避免把格式串联成多节点时产生的嵌套顺序死锁（如 `a.7z/b.zip` vs `a.zip/b.7z`）与重复 TOC 池。
* **两阶段检测 + 魔数优先分发**：
  * **发现阶段（`list` / 外层路由）**：默认 `detect = "suffix"`（零额外 I/O、零 `list()` 风暴，也不会误把 `.docx`/`.xlsx`/`.jar` 展开为目录）；针对无后缀封包目录提供显式 opt-in `detect = "magic"`（探测前 32 字节魔数）；
  * **分发阶段（进入候选封包后）**：始终**魔数优先、默认后缀兜底**——即便将 `.7z`/`.rar` 改名为 `.pak` 甚至错命名为 `.zip`，仍按真实魔数精确调度对应驱动；同时支持带自解压前导的 SFX ZIP 回退。
* **归档路径安全**：统一由 `ArchiveTreeBuilder` 清洗 `\` 与多余 `/`，严拒 `..`、`\0` 与 Windows 盘符前缀（如 `C:`，防 Zip Slip）；自动合成隐式中间目录 `Tree`；归档内重名条目按 `duplicate_entry = "last_wins" | "first_wins" | "error"` 处理（默认 `last_wins`）。
* **节点内共享衍生索引预算与鲜度校验**：
  * 单个 `unpack` 节点内建跨格式共享纯内存 `ArchivePool`（`toc_budget` + `decode_budget`，不持有宿主 OS 句柄）；按 `(BlobFingerprint, options_tag)` 缓存 TOC，源变或算子参数变立刻重建；
  * 同理，`decompress` 增量 Checkpoint 索引（`checkpoint_budget`）亦为节点内参数；`local` 源不做空闲句柄缓存（仅对**在途打开句柄**按 `Weak<OsFileIdentity>` 去重，彻底避免 Windows `DELETE_PENDING` 僵尸锁）。

### 4.3 `combine`（多子树挂载表）契约
* **嵌套前缀与遮盖**：按最长前缀匹配路由（v0.1 采用按路径长度降序排列的挂载表线性匹配，v0.2 折叠编译为静态 Radix Trie）；`list("/game")` 必须将子挂载点（如 `/game/mods`）合并进枚举并遮蔽原分支同名项；自动合成只读虚拟祖先目录。
* **保护挂载点不被误删**：对任何挂载点自身及其祖先路径执行 `delete` / `rename` / `check_deletable` 一律返回 **`VfsErrorKind::Busy`**（绝不透传给父分支把挂载点父目录删塌！）；禁止覆盖虚拟祖先建文件。
* **混合读写与容量**：按路径委派写方法（只读分支走 `FsNode` 默认返回 `ReadOnly`）；跨分支 `rename` 返回 `CrossDevice`；多可写分支下的 `volume_space_hint` 显式配置（`space_source`）规划于 v0.2（v0.1 默认返回 `None` 交由出口使用兜底卷容量）。

### 4.4 符号链接语义与防自环契约
* **本地挂载默认直通 OS 原生语义（`block_symlinks = false`）**：本机个人挂盘场景下，跨盘 `mklink /J` / Mod 管理器 / Scoop / pnpm / OneDrive 重解析点都是合法常用能力；直接将整条多段相对路径交由 `NtCreateFile(RootDirectory = root_handle)` 一次性原生解析（**1 次系统调用**，无 `MAX_PATH` 限制），绝不搞低效的逐段打开；
* **对外共享可选禁重解析（`block_symlinks = true`）**：当本地目录通过 WebDAV / NFS 暴露给不可信外部客户端时，开启 `block_symlinks = true`——Windows 直接在单次 `NtCreateFile` 的 `OBJECT_ATTRIBUTES` 上加 **`OBJ_DONT_REPARSE`**（Linux 用 `openat2(RESOLVE_NO_SYMLINKS)`），仍是 **1 次系统调用**，任何中间或末尾符号链接 / Junction 均原子中止返回 `PermissionDenied`；
* **数据面防自环**：数据面回调严禁对不可信路径调用 `canonicalize()`；`opendal` 发出的 HTTP/WebDAV 请求自动附加 `X-AnyMount-Instance: <daemon_uuid>`，`sinks.webdav` 收到匹配 UUID 直接返回 **`508 Loop Detected`**。

---

## 5. 执行模型多态与两级优化路线

### 5.1 路径级 Execution Lowering 矩阵

| 组合路径（出口 ← 算子 ← 入口） | 最优执行路径 | 关键保障与边界 |
| :--- | :--- | :--- |
| **`WinFsp` ← `XOR / Unpack` ← `local (NT)`** | **Sync Direct Fast-Path**：`BlobExecutor` 同步读入 WinFsp IRP 缓冲区 + 原地执行 Rust SIMD 核函数 | **0 `Box::pin`、0 线程切换、0 中间拷贝、不经 Tokio** |
| **`WinFsp` ← `XOR` ← `opendal (Async)`** | **WinFsp 内部透明调度**（不向用户暴露 `io_mode` 等泄漏配置）：在分发器内部按单次请求的 `BlobPlan` 叶子类型动态决策（本地 `Direct` 走同步直返 `STATUS_SUCCESS`；慢速远程 `AsyncRemote` 走 `STATUS_PENDING` + 卸载 `Draining` 归零等待，或借助 `winfsp-rs` 异步安全上下文）。<br/>*防线程池饥饿*：`Open`/`GetFileInfo` 等同步元数据回调受**按源并发信号量（严格 `< DispatcherThreads / 2`）+ 短超时**限制，保证慢网盘绝不冻死同一盘符下的本地分支！ | **本地直通与远程异步共存，不卡死本地分支且对用户零配置负担** |
| **`WebDAV(Async)` ← `XOR` ← `opendal`** | **End-to-End Async Stream**：Tokio 全程流式透传，chunk 原地跑 `InPlaceKernel` 直接写出 | **0 `spawn_blocking`、高并发低内存** |
| **`WebDAV(Async)` ← `XOR` ← `local`** | **Completion Proactor（Windows IOCP / Linux `io_uring`）** + 本地阻塞元数据（`lookup`/`list`）卸载至专用阻塞池，绝不阻塞 Tokio Reactor | 真异步文件 I/O，Reactor 零卡顿 |
| **`Linux FUSE` ← `Combine` ← `local`**（只读整文件零变换） | **内核 `FUSE Passthrough`（Linux 6.9+）**：仅对 `Mutability::ReadOnly` 分支以 `O_RDONLY` 注册 `FUSE_DEV_IOC_BACKING_OPEN`，纳入 `Draining` 引用计数 | 读写与 `mmap` 绕过用户态，且与 `overlay` Copy-Up 绝不冲突 |

### 5.2 编译期按出口绑定与 `anymount-sources` 本地驱动安全契约
* **编译期静态绑定，零运行期透传**：图编译器将逻辑图（`LogicalGraph`）按每个出口声明的 `SinkExecModel` 特化编译为物理执行图，彻底解除 `anymount-sinks` 与 `anymount-sources` 的依赖，并保持 `IoCtx` 零驱动泄漏：
  * **`SinkExecModel::SyncThreadPool`（WinFsp / Dokany / 同步 FUSE）→ `SyncLocal`**：元数据与读写均在当前工作线程同步直跑。Windows 全链路直调原生 **`ntdll!Nt*`**（彻底脱离 Win32 `CreateFileW` / `OVERLAPPED` / `std::fs`）：打开句柄不带 `FILE_SYNCHRONOUS_IO_*` 且不绑 IOCP，用 `NtReadFile`/`NtWriteFile`（直传 `ByteOffset: *const i64`，原子追加用 `FILE_WRITE_TO_END_OF_FILE = -1`）+ TLS `NtCreateEvent` 既绕开 `FO_SYNCHRONOUS_IO` 内核串行锁，又免去 IOCP 切换与缓冲拷贝；Linux 用纯安全 `rustix` `pread`/`pwrite`；慢盘（如 SMB / 休眠 HDD）防饿死同一盘符其它分支由出口按源并发信号量兜底，编译器不做黑盒硬件猜测；
  * **`SinkExecModel::AsyncEventLoop`（WebDAV / NFSv3 / 异步 FUSE）→ `AsyncLocal`**：鉴于 NT 内核 `NtCreateFile` / `NtQueryInformationFile` / `NtSetInformationFile` / `NtFlushBuffersFileEx` 本质同步，元数据与目录枚举卸载至专属阻塞池；数据面通过 `NtReadFile`/`NtWriteFile` 直接将堆上 `Arc<InFlightNtOp>` 作为 `ApcContext` 投递至共享 `IocpReactor`（经 `NtSetInformationFile(FileIoCompletionNotificationInformation)` 开启 `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`，若失败如 Wine/部分重定向驱动不支持则安全退回普通完成包；完成时直读 `IO_STATUS_BLOCK` 的原生 `NTSTATUS` 与 `Information`，零 `OVERLAPPED` / `GetOverlappedResult`；纯 `std::task::Waker` 驱动，零 Tokio 依赖）或 Linux `io_uring + RWF_NOWAIT`（受容器 `seccomp` 禁用时静默退回专属 `pread` 阻塞池）；
  * 若多出口共享同一有状态节点（`overlay` / `unpack` TOC / `block_cache` / `memfs`），仅实例化极薄的物理外壳并经 **`StatefulRegistry`** 共享同一份 `Arc<State>`。
* **原生 NT 单次相对路径打开、批量列举与 POSIX Unlink/Rename**：
  * Windows `LocalSource` 持有根句柄，将整条多段相对路径 `L"a\\b\\c.txt"` 直接传给 `NtCreateFile(OBJECT_ATTRIBUTES.RootDirectory = root_handle)`，**1 次系统调用直达目标**（支持 32,767 UTF-16 字符、零 `MAX_PATH` 限制；开启 `block_symlinks = true` 时附加 `OBJ_DONT_REPARSE` 仍为 1 次系统调用；根重开通过空 `ObjectName` 原地重开同一内核对象）；统一带 `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`，句柄绑定到 `BlobPlan` 生命周期，关闭即 `NtClose`，内部经 `Weak<OsFileIdentity>` 对同文件高并发打开去重防句柄耗尽、绝不留僵尸锁；
  * 目录列举直调 `NtQueryDirectoryFileEx(FileIdBothDirectoryInformation)` 以 64 KiB 批次一次性取回名称、大小、四时间戳、属性与 `FileId`（0 次逐文件 `stat`）；删除与重命名直调 `NtSetInformationFile(FileDispositionInformationEx / FileRenameInformationEx)` 启用 Win10+ NTFS `FILE_DISPOSITION_POSIX_SEMANTICS` / `FILE_RENAME_POSIX_SEMANTICS`（实现真 `unlink-while-open` 且无 `DELETE_PENDING` 僵尸锁，非 NTFS 卷自动回退旧信息类）。
* **Proactor `Future` Drop 内存安全硬约束**：
  * `AsyncLocal` 所有在途 IOCP / `io_uring` 读写必须封装为堆上 `Arc<InFlightNtOp>`（打包持有 owned `Vec<u8>` + 固定地址 `IO_STATUS_BLOCK` + `Arc<OwnedNtHandle/OwnedFd>`），提交前以 `Arc::into_raw` 移交内核所有权（作为 `ApcContext`）；`Future::drop` 仅标记取消并尽力 `NtCancelIoFileEx`/`IORING_OP_ASYNC_CANCEL`，**绝不提前释放缓冲或关闭句柄**，直至完成端口收回完成包后才 `Arc::from_raw` 安全释放；
  * `SyncLocal` 在快路径（<10 ms）零取消开销；仅当 `NtWaitForSingleObject(event, -10ms)` 返回 `STATUS_TIMEOUT` 时才检查 `ctx.cancel` 并调用 `NtCancelIoFileEx`，且必须等 `NtWaitForSingleObject(event, NULL)` 排空完成信号后才允许栈上 `IO_STATUS_BLOCK` 与 `dst` 退出作用域。

### 5.3 两级优化路线（纯 Rust AOT + L1 分块；JIT / Wasmtime 保留为 TODO）
* **Stage 1：图编译器与 L1 分块零拷贝数据面（v0.1 – v0.2）**
  1. **静态路径路由编译**：将 `combine` + `sub_tree` + 固定前缀 `filter` / 可逆前缀 `path_rewrite` 折叠为扁平 **Radix Trie**（通用 glob/size 过滤仍按需下推但保留动态判定）；
  2. **零拷贝视图切片 + L1 分块原地核链**：多层 `LogicalRange` 合并为单次物理偏移读；`KernelChain` 以算法中立的 `(Arc<dyn InPlaceKernel>, offset_bias)` 列表原地执行，大块按 `32 KiB` L1d 分块避免 DRAM 多趟搬运（双平台实测见 `bench/KERNEL_FUSION_BENCH.md`：比原 256B LUT 折叠快 2.8–3.0×，实机 Dokany 64 KiB 距理想手写 SIMD 单循环仅差 3.2%）。
  3. **异步数据面 `Bytes` 零拷贝与池化演进（v0.1 已落地 `Bytes`，对象池留待 v0.2）**：`BlobReader::read_owned` / `BlobExecutor::read_owned` / `MutableBlobHandle::{read_owned, write_owned}` 与 `BlockCachePool`/`DecodedEntryCache` 已全面升级为 `bytes::Bytes`（空核链命中 `Memory` / `BlockCache` 实测吞吐提升 1.8×–34.4×、载荷分配归零，`BlockCache` miss 侧自动解绑超额尾块与共享父切片防 RSS 虚高，WebDAV `read_bytes`/`write_bytes` 与 `copy_to_mutable` 双向零拷贝）；v0.2 按需评估对冷读/解密缓冲引入 `Bytes::from_owner` 池化回收进一步压低高并发分配抖动。
  4. **`memfs` 分块稀疏存储与内存策略（TODO / v0.2）**：将 `MemFileData` 从单块连续 `Vec<u8>` 演进为「小文件内联（`Inline`）+ 固定页分块稀疏表（`Paged`，类 Linux `tmpfs`）」，消除大文件倍增扩容拷贝、`truncate` 不释放 `capacity` 及稀疏空洞占满内存问题，并精确计量 `MemQuota`；基于按页独立分配提供两个**正交可选开关**（均默认关闭）：`no_paging`（强依赖 `quota`，Windows `VirtualLock` / Linux `mlock` 防换出）与 `zeroize`（截断/释放前显式擦除，供敏感临时文件/凭据场景按需开启）。
  5. **OS 页缓存与内存压力协同（TODO / v0.2）**：只读挂载点（`Mutability::ReadOnly`）为 Linux FUSE3 提供可选内核 Page Cache 开关（`FOPEN_KEEP_CACHE` + 非零 `attr_ttl`）消除双缓存；用户态 `block_cache` / `ArchivePool` 接入 OS 低内存事件（Windows `CreateMemoryResourceNotification` / Linux PSI `/proc/pressure/memory`），低内存时主动淘汰冷块并配合 `mimalloc` purge 归还物理页。
  6. **纯 Sans-I/O 流式算子归位、独立通用 crate 抽离（TODO / v0.2）与 7z 后端演进**：
     * **多算法纯 Sans-I/O 可随机定位压缩流独立 crate 演进（TODO / v0.2）**：v0.1 已落地独立无命名空间 crate `flate-seek`（`Z_BLOCK` `zran` 32 KiB 滑窗检查点 + 巨型单块 `inflateCopy` 兜底），并在 `anymount-archive` 的 `FlateStreamReader` 中接入跨句柄共享 `DeflateSeekIndex`（纳入 `decode_budget`）与前沿单飞合流；待 v0.2 补齐多算法统一 `SansIoCodec`（Gzip / Zstd Seekable Frame / LZ4 / BZip2，`feed(&[u8])` + `step(dst) -> Done | NeedInput`）后统一对接 `BlobExecutor`；未来待 Rust 稳定双向 `Coroutine` 后可进一步降低复杂 Sans-I/O 状态机手写成本；
     * **跨平台文件名清洗投影算法独立 crate（可选 TODO / 暂缓抽离）**：`crates/ops/core/src/name_sanitizer.rs` 中的 `fullwidth` / `percent` 非法字符映射、Windows 保留设备名转义与保留扩展名 `~<4hex>` 碰撞消歧规则本身与 VFS 无关，待外部复用需求明确或扩展精确 `NtfsUpCase` 折叠表后再评估抽离；
     * **`anymount-app` 跨平台补齐与极致体积优化（TODO）**：
       - **Linux 桌面支持**：在 `crates/app` 补齐 Unix 守护进程拉起与 `xdg-open` 启动器、`.desktop` 模板，并按需以纯 Rust `ksni 0.3`（`zbus` 零 `libdbus`/GTK 依赖）提供 StatusNotifierItem 托盘（检测到无托盘宿主如原生 GNOME/无头环境时自动降级为打开 WebUI 后退出）；
       - **极致体积优化**：当前 `crates/app` 为免引入第二套构建链先以 Rust `std` + `windows-sys` + `serde_json` 实现（零 `anymount-*` 引擎与 `tokio`/`hyper` 依赖）；后续若追求几十 KB 级极致体积，可评估移除 `std` unwinding/格式化与 `serde_json` 开销（如 `panic = "abort"` + `build-std` / `#![no_std]` 裸 Win32 入口，或纯 C/WinHTTP 薄壳）；
     * 7z 后端采用 `sevenz-turbo`（Apache-2.0，关闭默认 `aws-lc-crypto` / LGPL `bzip2-turbo` 与 `util`，启用 `native-crypto` + `bzip2-permissive` + `mzstd` + `ppmd` + `deflate(zlib-rs)` + `lz4` + `nt-time`，纯 Rust 构建零 C 编译器，底层由 `lzma-turbo` 集成 7-Zip `x86_64`/`aarch64` 手写汇编解码循环；已源码排除 `zesven 3.2.0` 因流式/异步整块进内存且未实装 AES 加密；v0.1 已落地基于 `SolidStreamPool` 的 7z 固实块级 / RAR 固实整包级单一活流游标、可配置 `solid_order_grace_ms`（默认 3 ms）并发重叠读有序交接、4 MiB 内整件 eager 缓存，以及基于 `PositionalLzma2Folder` / `PositionalLzma2Scanner` 的零字典 LZMA2 Reset-Chunk 稀疏跳点定位）；
     * **自研纯 Rust 7z 库替换 `sevenz-turbo`（TODO）**：`sevenz-turbo` 存在多处结构性瓶颈——① 解析 7z 头时 `NamesReader` 逐 2 字节 `read_exact` 读 UTF-16LE 并为每条记录独立分配公开字段 `ArchiveEntry::name: String`（百万文件归档冷解析产生百万次堆分配与 ~150 MiB 临时内存）；② `BlockDecoder` 仅暴露推模式回调且强借用完整 `Archive`，迫使上层用挂起 OS 线程 + `sync_channel` 倒转成 `Read`（拖住 `Archive` 结构体与底层 `BlobPlan` 句柄），且 `Block::streams` 私有导致外部无法自接 4 流 `BCJ2`；③ `mzstd` 历史缓冲按 `2×window` 线性增长并倍增扩容（单流 168–256 MiB）。后续计划自研独立纯 Rust 7z 归档库：整块切片 UTF-16LE→UTF-8 直写连续 Arena、紧凑扁平 block/coder 元数据、原生拉模式 / Sans-I/O 解码链（零后台线程、按次传源空闲零句柄、固定 `1×window` 环形缓冲）以彻底替换 `sevenz-turbo`。
     * **7z / RAR Reset 边界跳点与活流池架构优化（TODO）**：
       - **RAR 固实分组 Reset 边界切分**：利用 RAR4/RAR5 单文件头的 `FHD_SOLID`（`is_solid()`）重置标志，在非 `FHD_SOLID` 成员处将固实包切分为多个独立固实段（如 `-s<N>m` 分组），避免访问靠后成员时从整包第 0 项重解；
       - **7z 非 LZMA2 块内 Reset / 多 Frame 跳点**：在已有纯 LZMA2 Reset-Chunk 稀疏跳点（`PositionalLzma2Folder`）基础上，针对多帧 Zstd / Zstd Seekable Format 等块内独立帧边界支持零字典跳点定位；
       - **单 run LZMA2 / 过滤流内部硬切 dictionary checkpoint（远期评估）**：对单线程 `-mmt1` 压制的单 run LZMA2 或带 `BCJ`/加密过滤器的巨型固实块，若需在无 Reset 边界流内随机跳转，需保存完整字典（16–64 MiB/点）及解码器状态；鉴于单点开销极大，待确有大固实单 run 随机定位刚需再结合预算与状态序列化评估；
       - **活流池脱离 `ArchiveToc` 收归 `UnpackNode` 节点内 `ArchivePool` 统一有界预算**：让 `ArchiveToc` 回归纯静态零句柄元数据索引，消除每归档 TOC 各自保活 8 条未计账流导致的跨归档内存放大（结合拉模式解码器与 `rars` 后台线程评估一并治理）。
     * **`unpack` 可选落盘溢出层（spill-to-disk，TODO / v0.2）**：针对超大固实 7z/RAR 存在反复乱序跨文件随机读或直接运行包内程序的场景，可在 `unpack` 内部为 `ArchivePool::decoded` 增加可选 `spill_dir` + `spill_budget`（默认关闭），内存 `decode_budget` 满后将顺路解出的兄弟文件溢出至临时盘并在卸载/退出时自动清理（注意独立外挂于 `unpack` 下游的物化/磁盘缓存节点看不到固实块顺路兄弟文件，仅适用于单文件反复随机 seek 或远端慢源缓存）。
     * **ZIP 加密解密（ZipCrypto / WinZip AES，TODO）**：`anymount-op-7z` 与 `anymount-op-rar` 已接入共享 `PasswordList` + `PasswordProbeCache`（含加密头与仅加密数据两阶段按需探测、正/负缓存及 `CancelToken`）；`anymount-op-zip`（`rawzip`）当前仅处理未加密 ZIP，后续补齐 ZipCrypto 与 WinZip AES-128/256（基于 2 字节 PVV + HMAC-SHA1 快速校验）并直接复用同一套 `probe_password_pool`。
     * **`unpack` `detect = "magic"` 大目录并发探测与指纹缓存（TODO / v0.2）**：UnityFS `DirectoryInfo.flags & 0x4` 已通过 `ArchiveEntryMeta::format_hint` 直接传递 `"unity_assets"`，使 `.bundle/CAB-*` 在默认 `detect = "suffix"` 下零读头、零 `.resS` 解压即可自动展开；针对外层本身完全无后缀（如部分主机/手游哈希命名 `StreamingAssets`）的大目录 `DetectMode::Magic` 扫描，后续改为有界并发（16–32）头探测并在 `ArchivePool` 中按 `(BlobFingerprint, formats_tag)` 缓存正/负探测结果；另按需为 `xor` 评估基于文件头魔数的 `only_if_magic` / `skip_if_magic` 条件匹配。
     * **Unity `Texture2D` 可选 `.png` 输出（TODO / v0.2）**：`anymount-op-unity` 已默认落地零 `ls` 解码的按需流式 `.bmp` 投影（自动按源格式区分 8-bit 灰阶 / 24-bit BGR / 32-bit V4 BGRA，支持 BC1–BC7、ASTC、ETC/EAC、PVRTC、Crunch 与 Switch Tegra Deswizzle）；后续若增加 `.png` 输出模式，需提供是否启用压缩 PNG 的可选开关（默认无压缩 STORE-PNG 保持 `ls` $O(1)$ 确定性大小与 3–6 ms 编码，开启压缩 PNG 时走 `fdeflate`/fast 压缩配合缓存）。
* **Stage 2（TODO / v0.3）：运行期脚本生态扩展、用户自定义热路径与安全 JIT 融合**
  1. **L1 `subgraph` 宏节点**：子图打包复用，构图期完全内联，0 开销；
  2. **冷路径脚本与 `.bms` 生态可选后端（TODO，与现有 Rhai `anymount-op-script` 解耦并存/可选替换）**：
     * **Lua 5.4（`mlua` `vendored`）**：内置 `string.unpack`、8-bit 原始字节串、原生 64 位整数、`set_hook` 指令取消与 `set_memory_limit` 分配器级内存硬上限，兼顾游戏 Mod 社区普及度与大 TOC 循环性能；
     * **QuickBMS `.bms` 兼容（分层可选）**：(a) 纯 Rust 内置 `.bms` 声明式子集解释器直出零拷贝 `BlobPlan`（零 GPL 污染）；(b) 借助 `subprocess_node` + `materialize` 缓存调用外部 `quickbms` 可执行文件，隔离崩溃与 GPLv2 传染同时完整兼容 600+ 冷门算法。
  3. **L2 `wasm` 算子（已落地：默认 `Wasmtime` Cranelift JIT + `+simd128` + 按需 Epoch 中断；`wasmi` 保留为可选轻量 `backend-wasmi` / `wasm-wasmi` feature，纯外部插件加载零内置二进制）**：通过引擎无关的标准 C-ABI 线性内存插件协议（`anymount_wasm_v1`），从 `<home>/plugins/*.wasm`、`<exe_dir>/plugins/*.wasm` 或 `plugin_file` 动态发现加载 **C / Rust / Zig / AssemblyScript（`-O3 -msimd128`）** 编出的跨平台 `.wasm`；官方参考插件 `plugins/hca-wav` 在 `wasmtime` + `+simd128` 下可达近原生 74% 吞吐（~242 MB/s，vs `wasmi` 解释器 ~16 MB/s），零插件/配置迁移成本：
     * 解决用户自定义热路径算法掉入脚本解释器 **~36,000× 性能悬崖**（实测 Rhai 逐字节 731 KiB/s vs 原生 25.19 GiB/s）的真正痛点；
     * **可选轻量随 `.exe` 发布的内置前端（待定 TODO）**：① `wat` crate（纯 Rust ~200 KB，原生完整 `i64` + `simd128`）；② 受限字节公式 DSL + `wasm-encoder`（纯 Rust ~100–200 KB，可将逐字节核自动向量化为 `v128` SIMD128 主循环，同时复用为多节点小表达式单循环融合引擎，零额外裸 `unsafe` 可执行页）；③ 可选动态库加载 `Blosc/minicc`（TinyCC `wasm32` 分支，~几百 KB / LGPL-2.1，免工具链编译标量 C，当前不含 SIMD128）。
  4. **可选 `subprocess_node`**：专供闭源原生 C/C++ DLL 或外部工具（如 `quickbms`）防崩、降权沙箱（Windows Restricted Token + Job Object `KILL_ON_JOB_CLOSE` / Linux `PR_SET_PDEATHSIG` + seccomp）或外部语言进程。

---

## 6. 跨平台语义投影与 OS 出口边界契约

### 6.1 大小写冲突与非法文件名治理
* 核心无损保留原始 `canonical_name`（**绝不把折叠后的字符串向下传给上游 `lookup`**，仅用于生成折叠键）；v0.1 采用 Unicode `to_lowercase()` 折叠（`NtfsUpCase` 精确表与按目录有界折叠缓存规划于 v0.2）。
* **冲突消解与清洗策略（`name_sanitizer` 统一原 `case_fold` 语义）**：
  * `mode = "fullwidth"`（默认，**强制 `ReadOnly`**）：将目标平台非法字符（`windows`：`<>:"\|?*`、控制字符、末尾 `.`/` `、保留设备名如 `CON.txt`/`NUL.png`；`posix_strict`：控制字符）替换为全角可读字符；两遍确定性投影保证干净条目优先保留原名，冲突项或超长段（`max_segment_len`，默认 `255`）在扩展名前插入确定性 16 位哈希 `~<4hex>` 并最多线性探测 `65,536` 次防碰撞；未开启 `disambiguate_case` 时干净路径命中与负查询均 $O(1)$ 零 `list()`；
  * `mode = "percent"`（严格双射，未开 `disambiguate_case` 时全路径 $O(1)$ 无状态反演、零目录扫描、零冲突）；
  * `Shadow`（可写 `overlay` 强制默认）：按确定性顺序仅暴露胜出项，并在 `overlay` 层统一生效；`Passthrough` 透传底层大小写语义。

### 6.2 Windows vs Linux 目录 Listing 统一契约
```rust
/// 统一简洁目录列举：一次批量返回完整 Vec<NodeMeta>（无 Minimal/Full 双态样板）。
/// `limit`: 仅用于 check_deletable(Some(1)) 等早停场景；严禁向下穿透 filter / overlay，避免过滤后误判空目录！
fn list(&self, ctx: &IoCtx, path: VfsPathRef<'_>, limit: Option<usize>) -> MaybeAsync<VfsResult<Vec<NodeMeta>>>;
```
* **为何不设 `EntryProjection` / `ListFilterHint`**：Windows `NtQueryDirectoryFileEx(FileIdBothDirectoryInformation)`、WinFsp `ReadDirectory`、WebDAV `PROPFIND` 与内存/归档节点单次批量即可直接产出完整 `NodeMeta`；将 `Minimal/Full` 与 `Prefix` 塞进核心 Trait 会让每个中间算子多出双重分支样板却几乎不省 I/O。
* **精确单名短路与完整通配符支持（保留在 Windows 出口层）**：Windows `ReadDirectory` 的 `Pattern` 不含通配符（`* ? < > "`）时直接走 O(1) `lookup`；**含通配符时由 Windows 出口 `DirHandle` 执行完整 NT `FsRtlIsNameInExpression` 语义（完整保留 `* ? < > "` 通配符支持）**，并严格区分首次无匹配返回 `STATUS_NO_SUCH_FILE` vs 遍历结束返回 `STATUS_NO_MORE_FILES`。
* **懒构建临时 `DirHandle`（彻底消除 `OpenDir` 内存浪费与 `SL_RESTART_SCAN` 死循环）**：
  * `OpenDir` 不构建快照（`cd`/监控句柄零内存占用）；
  * 首次 `ReadDirectory` 时懒构建并按出口大小写语义排序，**收到 `Marker == NULL`（`SL_RESTART_SCAN`）立刻重建**；
  * 非根目录强制将 `.` 与 `..` 排在所有正常条目之前（修复 ASCII `'!' < '.'` 排序错位！），句柄 `CloseDir` 立即 `drop`。

### 6.3 各出口平台必过契约
* **Dokany / WinFsp（Windows）**：
  * **卷容量**：只读卷上报 `FILE_READ_ONLY_VOLUME` + `free = 0`；可写 / `Partial` 卷透传 `volume_space_hint`（`memfs` 若未配额则上报非零默认可用空间，防 Explorer 拒绝粘贴）；
  * **安全描述符**：v0.1 Dokany 的 `GetFileSecurity` 返回 `STATUS_NOT_IMPLEMENTED`，交由 Dokany 2.x 内置 `DefaultGetFileSecurity` 自动生成当前用户与认证用户 SDDL；v0.2 计划支持自定义最小权限 SDDL（当前用户 SID + `SYSTEM` + `Administrators`）与可选 `WinFsp` 出口；
  * **2 阶段删除与句柄表安全**：Dokany 2.x 在 `DeleteFile`/`DeleteDirectory` 执行预检（`check_deletable`），真正删除在 `Cleanup`（`delete_pending != 0`）释放句柄后执行；`MoveFile` 同步更新 `DokanFileContext` 路径；所有句柄由无锁 `sharded_slab::Slab<DokanFileContext>` 托管（原始 key 直存 `context`），`CloseFile` 走非阻塞 `Slab::remove`，卸载时 `DokanCloseHandle` 排空所有工作线程并回收残留句柄；
  * **挂载点体验**：支持 `"X:"`、`"auto"`（进程锁串行探测可用盘符）、空 NTFS 目录挂载与 `volume_label`；`FILETIME` 双向转换做饱和钳制；
  * **慢 I/O 看门狗续期（TODO / v0.2）**：在 `dokan2-dl` 动态绑定 `DokanResetTimeout(ms, DokanFileInfo)`，在 `anymount-sink-dokany` 的耗时回调（如大文件冷解压、慢远程后端 `ReadFile`）期间定期“喂狗”续期，避免合法慢操作撞上 `DOKAN_OPTIONS.timeout`（默认 `15_000 ms`）被内核驱动误判假死而自动卸载，同时在驱动超时/取消时尽快联动取消在途 VFS 读取。
* **Linux FUSE3（`fuse3::raw::Filesystem`）**：非阻塞 `InodeTable` 以 `NodeKey` 为主索引（顶层挂载根固定 `ROOT_INO = 1`），`rename` 原子更新自身及后代路径；无锁 `sharded_slab::Slab<OpenHandle>` 统一管理文件与目录句柄（`OpenHandle::Dir` 缓存分页 `DirSnapshot` 保证大目录分页枚举 $O(1)$ 次 `list()`）；懒 `ReaddirPlusStream` 在 `Drop` 时精确回滚溢出边界项的 `nlookup`；默认 `attr_ttl_ms = 0` 保证跨 Sink 即时一致性；`FUSE_NOTIFY_INVAL_*` 缓存失效通知规划于 v0.2 热重载阶段。
* **WebDAV（`dav-server`）**：`PROPFIND` 上限 `Depth: 1`；`ETag` 源自 `(NodeKey, BlobFingerprint)`；`RandomAccess + KnownO1` 支持 `Accept-Ranges: bytes`，`UnknownExpensive` 走 `Transfer-Encoding: chunked`；`MKCOL` 撞名返 `405`，缺父目录返 `409`。
* **NFSv3（`nfsserve`）**：有界 LRU 64 字节句柄表基于稳定 `NodeKey`（热重载不误杀未改分支的句柄！），淘汰返 `NFS3ERR_STALE`；`cookieverf` 绑定目录快照版本。

---

## 7. 统一错误模型、控制面、基建与 GUI 契约

### 7.1 四端错误码完整映射表
所有错误均装箱为 8 字节 `VfsError`（统一经 `tracing` 关联节点上下文）：

| `VfsErrorKind` | Dokany / WinFsp (`NTSTATUS`) | Linux FUSE3 (`errno`) | WebDAV (`HTTP`) | NFSv3 (`nfsstat3`, v0.2) |
| :--- | :--- | :--- | :--- | :--- |
| `NotFound` | `STATUS_OBJECT_NAME_NOT_FOUND` | `ENOENT` | `404 Not Found` | `NFS3ERR_NOENT` |
| `ParentNotFound` | `STATUS_OBJECT_PATH_NOT_FOUND` | `ENOENT` | `404 / 409` | `NFS3ERR_NOENT` |
| `AlreadyExists` | `STATUS_OBJECT_NAME_COLLISION` | `EEXIST` | `405 (MKCOL) / 412` | `NFS3ERR_EXIST` |
| `NotADirectory` | `STATUS_NOT_A_DIRECTORY` | `ENOTDIR` | `403 Forbidden` | `NFS3ERR_NOTDIR` |
| `IsADirectory` | `STATUS_FILE_IS_A_DIRECTORY` | `EISDIR` | `403 / 405` | `NFS3ERR_ISDIR` |
| `DirectoryNotEmpty` | `STATUS_DIRECTORY_NOT_EMPTY` | `ENOTEMPTY` | `405 / 409` | `NFS3ERR_NOTEMPTY` |
| `Busy` | `STATUS_SHARING_VIOLATION` | `EBUSY` | `403 / 409 (DELETE)` | `NFS3ERR_ACCES` |
| `DeletePending` | `STATUS_DELETE_PENDING` | `EBUSY` | `404 Not Found` | `NFS3ERR_NOENT` |
| `ReadOnly` | `STATUS_MEDIA_WRITE_PROTECTED` | `EROFS` | `403 Forbidden` | `NFS3ERR_ROFS` |
| `PermissionDenied` | `STATUS_ACCESS_DENIED` | `EACCES` | `403 Forbidden` | `NFS3ERR_ACCES` |
| `CrossDevice` | `STATUS_NOT_SAME_DEVICE` | `EXDEV` | `502 Bad Gateway` | `NFS3ERR_XDEV` |
| `InvalidPath` | `STATUS_OBJECT_NAME_INVALID` | `EINVAL` | `403 Forbidden` | `NFS3ERR_INVAL` |
| `NameTooLong` | `STATUS_NAME_TOO_LONG` | `ENAMETOOLONG` | `414 URI Too Long` | `NFS3ERR_NAMETOOLONG` |
| `OutOfSpace` | `STATUS_DISK_FULL` | `ENOSPC` | `507 Insufficient Storage` | `NFS3ERR_NOSPC` |
| `CorruptArchive` | `STATUS_FILE_CORRUPT_ERROR` | `EIO` | `500 Internal Error` | `NFS3ERR_IO` |
| `Cancelled` | `STATUS_CANCELLED` | `EINTR` | `500 / Close` | `NFS3ERR_IO` |
| `TimedOut` | `STATUS_IO_TIMEOUT` | `ETIMEDOUT` | `500 / 504` | `NFS3ERR_JUKEBOX` |
| `BackendUnavailable` | `STATUS_DEVICE_NOT_READY` | `EIO` | `500 / 503` | `NFS3ERR_JUKEBOX` |
| `Unsupported` | `STATUS_NOT_SUPPORTED` | `EOPNOTSUPP` | `501 Not Implemented` | `NFS3ERR_NOTSUPP` |
| `Io` | `STATUS_UNEXPECTED_IO_ERROR` | `EIO` | `500 Internal Error` | `NFS3ERR_IO` |

### 7.2 控制面四阶段热重载事务与 `StatefulRegistry`
1. **Parse & Validate**：DAG 无环校验、能力格校验、`overlay` `upper` 独占校验、静态挂载路径环路检测（基于 `QueryDosDeviceW` / 父目录设备 ID，不依赖未挂载盘符的 `canonicalize()`）；
2. **Compile & State Handoff**：经 **`StatefulRegistry`** 按稳定 `(node_id, state_identity)` 复用未变更的 `Source`、`Arc<OverlayState>`（保留 `MemoryWhiteout` 与锁协调器）及索引/缓存池（热调参数通过原子量原地更新）；
3. **Diff & Apply**：
   * Sink 端点配置未变 → `ArcSwap::store` **零停机热切换**（在途 `FileContext` 绑定旧 `Arc<ExecutionPlan>` 安全收敛；FUSE 下发 `NOTIFY_INVAL`，WinFsp 下发目录变更通知）；
   * Sink 端点或 `overlay.upper` 变更 → 进入 `Draining`（拒绝新请求、触发该 Sink 根 `CancelToken`：在同步大循环内通过 `is_cancelled()` 中止，在异步 Sink / `block_on` 外层边界通过 `select! { fut, cancel.cancelled() }` 触发 Rust 原生 Future Drop 瞬间掐断下游异步任务、等待在途 I/O / FUSE Passthrough 引用归零）→ 安全卸载 → 按需重挂；
4. **Zero-Impact Rollback**：任意前置步骤失败，旧图与所有盘符零影响。

### 7.3 工程基建、CLI/Daemon 运行模型与 GUI 契约
* **日志与可观测性**：`tracing` + `tracing-subscriber`（`RUST_LOG` 环境过滤）；v0.1 已实装 `anymount validate` / `anymount explain` / `anymount ls`（无驱动离线预览）/ `anymount run`（全平台信号捕获 `Ctrl+C`/`SIGTERM`/Windows 控制台关闭事件 + 启动失败自动回滚 + 外部卸载感知自动退出）；所有 C FFI 回调强制 `catch_unwind`；`anymount trace` / `anymount status` / `tracing_subscriber::reload` 归入 v0.2。
* **双模式演进**：v0.1 为前台 `anymount run graph.toml`；v0.2 演进为 `anymount run --watch`（保存自动热重载）与 `anymount daemon`（后台常驻，CLI 经 Windows Named Pipe 用户 ACL / Linux Unix Socket `0600` 通信；未来 Web UI HTTP/WS 强制 Bearer Token + `Origin` 白名单）。
* **GUI-Ready 契约**：统一 `[nodes.*]` 命名空间与人类可读单位（`"64MB"`/`"30s"`）；`[ui]` 布局段与图语义彻底分离；`NodeDescriptor` 自描述反射（`Single`/`Variadic`/`KeyedMap` 动态端口 + JSON Schema）与草稿态诊断（Draft + QuickFix）归入 v0.3。

---

## 8. 声明式图配置原型（TOML DSL 示例）

> 以下为 v0.1 实装可校验配置示例（可直接运行 `anymount validate` / `anymount explain`，仓库 `examples/` 目录下提供多套开箱即用示例）。

```toml
version = 1

# === 1. 节点图定义（入口与变换算子统一位于 [nodes.*]，与 GUI 画布 1:1 同构）===
[nodes.game_base]
type = "local"
path = "D:/Games/SampleGame"
writable = false
# block_symlinks = true            # 仅对外网 WebDAV/NFS 共享防越界时开启（默认 false 直通 OS 原生语义）

[nodes.mod_upper]
type = "local"
path = "D:/Games/SampleGame_ModOverrides"
writable = true                    # overlay.upper 必须具备写能力（也可换成 memfs）

[nodes.unpacked_pak]
type = "unpack"
formats = ["zip", "7z", "rar"]     # 省略默认启用全部已注册格式驱动（按魔数优先分发，支持任意顺序递归嵌套）
input = "game_base"
suffixes = [".zip", ".7z", ".rar", ".pak"]
detect = "suffix"                  # "suffix"（默认零 list I/O）| "magic"（无后缀封包魔数探测）
recursive = true                   # 单节点支持 outer.7z/inner.zip/deep.rar 任意嵌套
match_case = false                 # 同时匹配 .pak 与 .PAK
duplicate_entry = "last_wins"
encoding = "auto"                  # "auto" | "utf-8" | "cp932" | "gbk" | "big5" | "cp949" | "cp437" | "cp850" | ...
toc_budget = "256 MiB"             # 节点内共享 TOC 索引预算
decode_budget = "128 MiB"          # 固实归档解码块共享缓存预算
memory_limit = "1 GiB"             # 统一解码器内存/字典上限（7z/RAR5）

[nodes.pak_blocks]
type = "block_cache"               # 显式有界 W-TinyLFU 分块缓存（消除 DEFLATE 重复解压）
input = "unpacked_pak"
budget = "64MB"
block_size = "256KB"

[nodes.decrypted]
type = "xor"
input = "pak_blocks"
key_hex = "DEADBEEF"
suffix = ".bin"                    # 可选后缀过滤（省略则作用于全部文件）
match_case = false                 # 与上游 unpacked_pak 保持一致

[nodes.cleaned]
type = "filter"
input = "decrypted"
ignore_os_junk = true              # 过滤 .DS_Store / Thumbs.db / desktop.ini / ._ 前缀等

[nodes.game_writable]
type = "overlay"
layers = ["cleaned"]               # 支持 N 层只读叠加；不配 upper 即纯只读联合视图
upper = "mod_upper"
whiteout = "memory"                # "none" | "memory"（零 WAL / 零锁冲突 / upper 100% 干净）
case_policy = "shadow"             # 治理内聚于 overlay 自身，Dokany/FUSE/WebDAV 行为 100% 一致！

[nodes.safe_raw]
type = "name_sanitizer"            # 可选跨平台非法文件名清洗与大小写冲突消歧
input = "game_base"
profile = "windows"                # "windows" | "posix_strict"
mode = "fullwidth"                 # "fullwidth" | "percent"
disambiguate_case = false

[nodes.cached_meta]
type = "meta_cache"                # 显式 TTL 元数据缓存算子（核心默认零隐式缓存！）
input = "safe_raw"
ttl = "30s"

[nodes.combined_root]
type = "combine"                   # 自动推导 Mutability::Partial（/game 可写，其余只读）
[nodes.combined_root.mounts]
"/game" = "game_writable"
"/raw"  = "cached_meta"            # 分叉(Fork)：由域隔离 NodeKey 保证与 /game 绝不撞车

# === 2. 出口挂载插槽 (Sinks / Endpoints) ===
[sinks.win_drive]
type = "dokany"                    # Windows：LGPLv3 动态加载 dokan2.dll（跨平台可校验，Windows 运行）
root = "combined_root"
mountpoint = "auto"                # 支持 "X:" / "auto" / 空 NTFS 目录挂载
volume_label = "SampleGame VFS"
current_session = false            # 默认启用 Windows Mount Manager（Dokany 2.x 免 UAC）；设为 true 则仅当前会话可见
debug = false                      # 设为 true 开启 DOKAN_OPTION_DEBUG | DOKAN_OPTION_STDERR 调试输出

# [sinks.linux_fuse]
# type = "fuse"                    # Linux：纯 Rust fuse3 异步无特权挂载
# root = "combined_root"
# mountpoint = "/tmp/anymount-demo"
# unprivileged = true

[sinks.local_dav]
type = "webdav"
root = "combined_root"             # 逻辑图共享状态（StatefulRegistry），编译期按出口特化物理驱动
listen = "127.0.0.1:8080"
max_propfind_depth = 1

# === 3. 规划中（v0.2+）：远程存储源 & 画布布局 ===
# [nodes.cloud_assets]
# type = "opendal"                 # v0.2 规划
# scheme = "webdav"
# endpoint = "https://dav.example.com/assets"
#
# [ui.nodes.unpacked_pak]          # 引擎编译完全忽略，专供未来 GUI 无损读写
# pos = [320, 120]
```

---

## 9. 分阶段路线图（Roadmap）

| 阶段 | 目标里程碑 | 核心交付 |
| :--- | :--- | :--- |
| **v0.1（骨架 + 跨平台端到端 MVP）** | 跑通“配置 → 校验编译 → Windows/Linux 多出口实机挂载” | 19-crate 嵌套 Rust Workspace（14/19 `forbid(unsafe_code)` + `[workspace.dependencies]` + 3 个无 `anymount-` 命名空间的独立通用 crate：`path-charset`、`dokan2-dl`、`flate-seek` + `anymount-cli` 独立 feature 裁剪与默认可选 `mimalloc` 全局分配器）；实现精简无冗余 `anymount-core`（统一单 Trait `FsNode`、80B 零拷贝 `BlobPlan` 与 `SyncBlobReader`/`BlobReader` 不透明读屏障、全链路 `bytes::Bytes` 异步零拷贝切片与 `try_into_mut()` 原地核链、`tokio-util` `CancelToken`、`BlobExecutor`、`Timestamp` 跨平台时间换算、`VfsError`）、独立 `path-charset`（零 `anymount-core` 与归档协议依赖，仅 `encoding_rs`/`oem_cp`/`CrossEntropyDetector`）与开放控制反转 **`anymount-graph`**（`NodeFactory`/`SinkFactory` + 类型擦除 `StatefulRegistry`，零具体节点依赖）；入口：`local`（Windows 纯原生 NT 单次相对路径 + IOCP；Linux 纯安全 `rustix` `openat2(NO_SYMLINKS\|BENEATH)` + `pread`/`pwrite` + `fstatvfs`）、`memfs`；算子：`combine`、`read_only`、`filter`（`globset`）、`sub_tree`、`sub_range`、`xor`（含 Rust SIMD）、`name_sanitizer`（全角可读/双射 `percent` + 保留扩展名 `~<4hex>` 消歧与 `disambiguate_case`）、**融合归档算子 `anymount-archive`（`type = "unpack"`：两阶段 `suffix`/`magic` 检测 + 魔数优先分发 + 任意顺序递归嵌套 + 共享 `ArchivePool` + 流级活游标池 `SolidStreamPool`）**配可插拔格式驱动 `zip`（`rawzip` + Info-ZIP `0x7075` + 纯 Sans-I/O `flate-seek` `FlateStreamReader`/`DeflateSeekIndex` 支持直写 `read_into`、`Bytes` 零拷贝异步输入与 `zran`/`inflateCopy` 稀疏跳点）、`7z`（`sevenz-turbo` 多线程 LZMA2 + Reset-Chunk 跳点 + 整块单一流游标）、`rar`（`rars` 固实单一流 / 单成员流游标）与 `unpack_script`（QuickBMS 模型冷路径 Rhai 沙箱格式驱动）、`block_cache`（`moka` LRU，`Bytes` 零拷贝热命中 + miss 侧尾块缩容/父切片解绑防 RSS 虚高 + 直写 `read_into` + 直通 OS 页缓存旁路）、`meta_cache`（`moka` TTL）、`overlay`（`async-lock` + `none`/`memory`）；出口：**WebDAV（`dav-server 0.12` + `hyper 1`）** + **Windows Dokany 2.x**（基于独立 `dokan2-dl` 动态加载 `dokan2.dll`，默认 Mount Manager 实机盘符/目录挂载）+ **Linux FUSE3**（`fuse3 0.10` + Tokio + 无特权 `fusermount3`，WSL2/Linux 实机挂载）；`run` / `validate` / `ls` / `explain` CLI、`anymount-app` 桌面托盘薄壳与 `tracing` 基建。 |
| **v0.2（优化器 + 进阶存储/协议）** | 路由优化与远程生态完备 | 静态 Radix Trie 编译、`StatefulRegistry` + 4 阶段热重载事务（`ArcSwap` + `Draining`）；按需为高并发冷读/解密缓冲评估 `Bytes::from_owner` 对象池；`memfs` 升级为 `Inline` + 固定页分块稀疏存储及正交可选 `no_paging`（强绑 `quota`）/ `zeroize`；FUSE3 只读内核 Page Cache 开关与 `block_cache`/`ArchivePool` OS 内存压力监听联动 `mimalloc` purge；扩展多算法可随机定位压缩流（Zstd Seekable Frame / 单 run 7z LZMA2 硬切字典检查点）及按需评估抽离纯跨平台文件名清洗投影算法 crate、`unpack` 可选落盘溢出层（`spill_dir`）、`cipher`/`decompress`、`chunker`/`path_rewrite`、`subgraph`；非标媒体映射分层（无损换壳 `.dds`/`.ogg`、`anymount export` 离线导出 Sink、`Capabilities` 未知大小传播 + 通用 `materialize` 确定性物化缓存算子支持按需 `.png`）；可选 **WinFsp**（独立开源 feature + 门控 `STATUS_PENDING`）、Linux `io_uring` / FUSE 6.9+ 只读内核 Passthrough 绑定 / **OpenDAL** / **NFSv3 (`nfsserve`)** 与 `daemon` 本地 IPC。 |
| **v0.3（沙箱扩展 + JIT TODO + 可视化 UI）** | 运行期脚本/C/Rust/Zig 扩展、安全 JIT 与节点图前端 | 可选冷路径脚本后端（`mlua` Lua 5.4 `vendored`、QuickBMS `.bms` 声明式子集直译 + 外部 `quickbms` 子进程适配）；`anymount-wasm`（**Wasmtime / Cranelift JIT** 运行期加载 C/Rust/Zig/AssemblyScript `-msimd128` `.wasm`，通过 `"anymount.descriptor"` 自定义段实现零 JIT 发现与动态参数声明，暴露 `get_attr` / `kv_get` / `kv_cas` 通用宿主原语；**待办 TODO**：① 扩展可选 `list_siblings` 宿主能力以支持孤立极短 `<64` 帧 SE 语音的冷启动多文件联合池化密钥反推，② 偶数 `subkey`（`mult` 含高幂次因子 2）跨多文件联合消歧求唯一 56-bit `master_key`，③ 插件 KV 缓存可选持久化落盘至 `<home>/cache/` 跨重启保留，④ 评估 `mux_mkv` 是否抽象收敛为通用插件化 `mux` 节点（如 `format = "mkv" | ...`）以与 `unpack` 对称，⑤ 重新审视整张 VFS 图的用法与 `File -> Dir -> File`（拆轨 → 转码 → 封装）抽象：评估图级按路径分流/子流水线（scoped pipeline / route-and-merge）与复合 `File -> File` 容器重封装形态，避免在整盘挂载图上把所有异构格式与大目录无差别串成单条深链，⑥ 新增外部 WASM 插件实现 Unity/FMOD `FSB5`（`.fsb`）→ `.ogg`（FSB5 Vorbis 补全码本头无损重封 Ogg 页）/ `.wav`（PCM / FADPCM / IMA-ADPCM 解码）转换，⑦ 将 `wasm` 节点升级为与 `unpack` 对称的单节点多插件融合分发（`plugins = ["hca_wav", "adx_wav", ...]` 按 `input_exts` 路由，消除链式串联 `wasm` → `wasm_2`），并评估 `anymount_probe()` 按文件动态返回 `output_ext`，⑧ 评估将控制面 `FsNode`（及按需评估 `BlobReader::read_owned`）从 `MaybeAsync` 简化为带借用生命周期的 `BoxFuture<'a, T>`，配合 Dokany `Waker::noop()` 同步快进 `poll`，消除 `OverlayResume` / `UnpackNode` 双份状态机与 `'static` 路径克隆样板（数据面保持 `SyncBlobReader` / `ReadIntoOut` 零拷贝同步快路径），并一并评估 `open_read` 是否演进为支持“文件或目录统一打开”的 `OpenReadOut { Blob(NodeMeta, BlobPlan), Tree(NodeMeta) }`（配 `blob_only` 提示兼顾 `FilterNode` 白名单拦截），⑨ 剥离 `RarToc`（`rars::Archive` 持有 `BlobPlanReadSeek`）与 `SevenzToc`（`PositionalBlockIndex` 持有 `BlobPlanReadAt`）中长驻在 `ArchivePool` 内的 `BlobPlan` / OS 句柄引用，使 `ArchivePool` 恢复严格的零 OS 句柄滞留，避免 Windows 挂载期间删除/替换原归档触发 `DELETE_PENDING`；待定轻量内置前端：`wat` / 字节公式 DSL+`wasm-encoder` 自动 `v128` 向量化 / 可选动态库 `Blosc/minicc`）、`pack`、`binary_patch`、可选 `subprocess_node`；控制面 HTTP/WS API（`NodeDescriptor` 反射 + Draft 诊断 + QuickFix），对接 ComfyUI 风格节点图前端。 |
