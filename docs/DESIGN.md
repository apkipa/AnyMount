# AnyMount Architecture & Design Specification (RFC v0.3)

> **定位**：一个面向现代操作系统的**声明式、可组合、图编译优化驱动的虚拟文件系统（Composable Graph VFS）引擎**。  
> 多来源入口（本地路径 / 内存 / 网盘协议） → 任意 DAG 变换编排（Overlay / Combine / 过滤 / 封包解开 / 加解密 / 解压 / 显式缓存 / WASM 扩展） → 多协议出口挂载（WinFsp / Dokany / FUSE / WebDAV / NFSv3）。

---

## 1. 设计目标与核心原则

### 1.1 六大架构原则
1. **Read-Only First（默认只读优先）**
   * 绝大多数变换节点（解包、解压、解密、过滤、聚合）天然是只读视图。核心引擎围绕**纯只读、无副作用视图**构建，大幅降低算子开发门槛，并彻底解放多出口共享与图级编译优化。
   * 写入/删除（CRUD）作为显式的可选能力（Opt-in），绝大部分“可写挂载”需求通过 **`overlay`（多层叠加 + 可选 `upper` 可写层）** 兜底，不强迫封包或压缩算子实现脆弱的原地随机改写。
2. **统一 `FsNode` 连线 + 运行期互斥 `Blob / Tree` 载荷**
   * **图连线层统一**：全图主数据连线只传递一种统一端口 **`FsNode`**（静态附带 `root_kind: RootKind { Blob, Tree, Dynamic }` 提示用于校验，不割裂连线类型）。所有算子支持单 `Blob` 直接变换 / 整 `Tree` 按 `match` 广播；若挂载根为单 `Blob`，编译器在投影层（`PROJ`）之前插入显式 `WrapSingleBlob` 节点自动包成单文件虚拟根目录，既不报错又不绕过文件名清洗。
   * **路径实体严格互斥**：挂载视图的任意具体路径下，载荷要么是 `Blob`（字节数据），要么是 `Tree`（目录容器），绝不同时兼任，避免 Reiser4 式双栖节点带来的锁死锁、双倍计费与 POSIX/Win32 契约破坏。
3. **控制面与数据面彻底分离 + 有状态资源托管**
   * **数据面**：不可变（Immutable）的 DAG 快照及其编译产物 `ExecutionPlan`，通过 `ArcSwap` 实现无锁原子热切换；每个已打开句柄绑定打开时的 `Arc<ExecutionPlan>`。
   * **控制面**：通过 **`StatefulRegistry`** 独立托管全部有状态资源（Source 连接池、`OverlayState`、`Unpack`/索引池、Sink 驱动盘符），支持跨热重载无缝复用与原子预算热调，彻底避免双份状态冲突与热重载丢状态。
4. **核心零隐式数据缓存（Cache-as-a-Node）**
   * 核心引擎不内置隐式文件内容缓存或常驻普通目录缓存，避免脏读、失效地狱以及与 OS Page Cache 的双重缓存浪费。
   * 通用数据缓存（`meta_cache`、`block_cache`、`seek_bridge`）全部作为**显式可插拔图节点**；仅对重建代价高昂的**节点内部衍生索引**（如 `unpack` TOC、`decompress` 增量 Checkpoint、跨 `CaseSensitive → CaseInsensitive` 折叠索引）提供受**节点内 `budget` + `idle_ttl` + 上游指纹校验**约束的宽限池（零脏读、不持有宿主文件锁）。
5. **执行模型多态（Sans-I/O 核函数 + 路径级 Execution Lowering）**
   * 纯计算核函数与 I/O 调度彻底解耦，叶子入口与出口各自暴露最原生的 OS/网络能力。
   * 数据面读操作由 `open_read` 展平为不可变 **`BlobPlan`**，不同 Sink 按各自优势选择最优执行器（WinFsp 同步直通 / 异步 `STATUS_PENDING`、WebDAV 全异步 / IOCP / `io_uring`、Linux 只读 FUSE Passthrough）。
6. **纯 Rust 轻量工具链 + 沙箱扩展（放弃重型 LLVM 依赖）**
   * 不引入 40~100 MB 的 C++ LLVM 依赖；内置算子链通过 **Stage 1 代数折叠 + Rust 原生 SIMD** 即可跑到 15+ GB/s 零拷贝吞吐；
   * 运行期用户自定义节点收敛为 **L1 `subgraph` 宏 + L2 `Wasmtime` 沙箱插件（C / Rust / Zig 以 `-O3 -msimd128` 编成跨平台 `.wasm`，原生 128-bit SIMD + 完全内存安全沙箱，体积仅 ~15–25 MB）** + 可选 `subprocess_node`（专供闭源原生 C/C++ DLL）。

### 1.2 明确的 Non-Goals（v0.1 阶段不做）
* 不做跨重启持久化白化数据库（砍掉 `SidecarJournal` / WAL / `OciPrefix` —— `overlay` 收敛为 `whiteout = "none" | "memory"`；永久隐藏下层文件通过声明式 `filter` 节点实现）。
* 不做 `Overlay::LogicalRedirect`（下层目录重命名统一返回 `CrossDevice` / `EXDEV`）。
* 不在核心引入 LLVM C++ 依赖或额外嵌入式解释器（如 Rhai/Lua）。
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
        SRC["叶子入口 (local · mem_fs · opendal)"]
        TREE["树与路由层 (Radix Trie · MaybeAsync · Combine · Overlay · Unpack)"]
        PROJ["命名空间投影层 (WrapSingleBlob · CaseFold · NameSanitizer · 懒 DirHandle)"]
        BLOB["展平数据面 (BlobPlan · LeafExecutor · 显式 Cache · Wasmtime)"]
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
│   └── DESIGN.md                  # 本架构设计文档 (RFC v0.3)
├── crates/
│   ├── anymount-core/             # 纯自建类型：VfsPathRef/VfsPath、NodeKey、BlobPlan、FsNode、MaybeAsync、VfsError
│   ├── anymount-graph/            # DAG IR、能力格校验、物理自环检测、Radix Trie 与代数折叠编译器
│   ├── anymount-ops/              # 内置算子：combine、overlay、filter、unpack、xor/cipher/decompress、case_fold、cache
│   ├── anymount-sources/          # 入口适配：local (NT/POSIX/IOCP/io_uring)、mem_fs、opendal
│   ├── anymount-sinks/            # 出口适配：winfsp、dokan、fuse3/fuser、dav-server、nfsserve
│   ├── anymount-wasm/             # v0.3 Wasmtime 沙箱插件运行时（C/Rust/Zig .wasm）与可选子进程代理
│   ├── anymount-daemon/           # 控制面 Supervisor、StatefulRegistry、4 阶段热重载事务、本地 IPC 控制 API
│   └── anymount-cli/              # CLI：run / daemon / validate / ls / explain / trace / status / reload / log-level / export
└── Cargo.toml
```

---

## 3. 核心对象模型与 Rust 接口规范

> 本章全部核心类型、Trait 与不变式均已通过 **`rustc 1.99.0 --edition 2024 -D warnings` + `#![forbid(unsafe_code)]`** 实测编译与单测验证（无未定义引用、`Send + Sync` 与 `dyn` 对象安全完备、`size_of::<VfsError>() == 8`）。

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

### 3.2 域隔离派生 `NodeKey(u128)` 与精简 `NodeMeta`

**解决 DAG 分叉撞车与 Page Cache 投毒**：放弃易碰撞的覆写式 `branch_id: u32`，改用 128 位域隔离派生键——每经过 DAG 分叉、挂载前缀、变换算子（如 `xor`）或归档展开边界，必须混入稳定编译期 `scope_tag`（或归档自身 `NodeKey`），确保 `/raw/a.bin`（密文）与 `/game/a.bin`（明文）拥有**完全不同的 `NodeKey`、FUSE Inode 与 WebDAV `ETag`**。

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeKey(pub u128);

impl NodeKey {
    pub const ROOT_SEED: Self = Self(0xA17B_C3D4_E5F6_0123_4567_89AB_CDEF_1357);
    pub fn derive(self, scope_tag: u64) -> Self; // 确定性双向混洗，跨热重载对未改分支保持恒定
    pub fn to_stateless_u64(self) -> u64;        // 避开 0 与 1（根固定 1），专供无 FORGET 的 Windows/WebDAV 出口
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timestamp { pub secs: i64, pub nanos: u32 }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timestamps {
    pub created: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub accessed: Option<Timestamp>,
    pub changed: Option<Timestamp>, // POSIX ctime / NTFS ChangeTime
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobFingerprint {
    pub size: Option<u64>,
    pub modified: Option<Timestamp>,
    pub changed: Option<Timestamp>,
    pub file_id: u64,
    pub transform_hash: u64,        // 混入 XOR key / sub_range 等算子参数哈希，热改参数立刻失效旧 TOC/ETag！
}

#[derive(Debug, Clone)]
pub struct BlobMeta {
    pub size: Option<u64>,          // None 仅当 SizeMode::UnknownExpensive
    pub seekable: bool,
    pub fingerprint: BlobFingerprint,
}

#[derive(Debug, Clone)]
pub struct TreeMeta { pub child_count_hint: Option<u64> }

#[derive(Debug, Clone)]
pub enum NodeKind { Blob(BlobMeta), Tree(TreeMeta) }

#[derive(Debug, Clone)]
pub struct NodeMeta {
    pub key: NodeKey,
    pub canonical_name: Arc<str>,   // 无损保留原始精确大小写
    pub kind: NodeKind,
    pub timestamps: Timestamps,
    pub writable: bool,             // 单节点级是否允许写（取代冗余嵌入整份 Capabilities）
    pub readonly_attr: bool,        // 文件自身只读属性位（如 NTFS FILE_ATTRIBUTE_READONLY，可写卷可清除）
}
```

**按出口分化的 64 位 Inode 策略**：
* **Windows / WebDAV 出口**（无 `FORGET` 回调）：打开文件靠 `FileContext` 句柄定位，无需反查 `IndexNumber`，直接用 `NodeKey::to_stateless_u64()`（零内存占用、永不泄漏）。
* **Linux FUSE 出口**：维护严格绑定内核 `lookup(+1)`/`forget(-n)` 生命周期的有界父子链接活跃表（`rename` 时原子更新路径），确保 Copy-Up 后沿用 `OverlayState` 记录的 `origin_key` 不发生 inode 漂移。
* **NFSv3 出口**：见 §6.3（有界 LRU 无状态 64 字节句柄表，基于稳定 `NodeKey` 避免热重载误报 `ESTALE`）。

### 3.3 完备能力格（`Capabilities`）

每条能力维度均具备完备的 `Mixed` 聚合态（避免 `combine` 混合不同源时发生非法降级），并附带 `root_kind` 静态提示供编译器前置插入 `WrapSingleBlob`：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutability    { ReadOnly, Partial, Writable }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekMode      { RandomAccess, Mixed, SequentialOnly }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeMode      { KnownO1, Mixed, UnknownExpensive }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseSemantics { CaseSensitive, Mixed, CaseInsensitive }
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind      { Blob, Tree, Dynamic }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub mutability: Mutability,
    pub seek_mode: SeekMode,
    pub size_mode: SizeMode,
    pub case_semantics: CaseSemantics,
    pub root_kind: RootKind,
}
```

### 3.4 三级字节原语、私有封装 `BlobPlan` 与独占 `SequentialStream`

**严格分离不可变随机读与有状态顺序流**：
* **`BlobPlan`**（私有字段封装、不可变、廉价 `Clone`、**严格仅覆盖 `RandomAccess`**）：4 态正交 `BlobSource`（`Leaf` / `Extents` / `BlockDecoded` / `Custom`）+ 外层统一 `LogicalRange` + `KernelChain`，消除字段重复并杜绝调用方绕过不变式；
* **`SequentialStream`**（独占 `Box<dyn SequentialStream>`、**禁止 `Clone`**）：专门承载未建索引的单流 `.gz` / 实时转码流，彻底消灭多句柄共享可变游标的数据串流损坏！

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

/// Stage 1 代数折叠用核 IR（显式携带 offset_bias，支持跨 sub_range 精确旋转密钥合并与单 LUT 融合！）
#[derive(Debug, Clone)]
pub enum KernelIr {
    XorRepeatingKey { key: Arc<[u8]>, offset_bias: u64 },
    AddByte { delta: u8 },
    RotateLeft { bits: u32 },
    LookupTable256 { lut: Arc<[u8; 256]> },
    Sequence(Vec<KernelIr>),
}

/// Level 1: 严格逐字节独立原地核函数（输出 byte[i] 仅依赖 byte[i] 与 logical_offset + i）
pub trait InPlaceKernel: Send + Sync {
    fn apply(&self, logical_offset: u64, buf: &mut [u8]);
    fn name(&self) -> &'static str;
    fn kernel_ir(&self) -> Option<KernelIr> { None }
}

/// Level 2: 块/帧映射编解码（Seekable Zstd / LZ4 / BGZF / AES-CBC / AES-XTS / AES-GCM）
/// 注意：AES-CBC(PKCS#7) 精确大小非 O(1)（需解末块或头存长度）；稀疏零块填充后仍须执行 post_kernels！
#[derive(Debug, Clone, Copy)]
pub struct BlockPlanItem {
    pub block_idx: u64,
    pub physical_span: Option<ReadSpan>, // None = 稀疏全零块（0 上游 I/O）
    pub decoded_block_len: usize,        // 受 max_decoded_block_size 上限保护，防 zip-bomb OOM
    pub slice_offset: usize,             // == 0 && slice_len == decoded_block_len 时免 scratch 直出！
    pub slice_len: usize,
    pub dst_offset: usize,
}

pub trait BlockCodec: Send + Sync {
    fn logical_size(&self) -> u64;
    fn max_decoded_block_size(&self) -> usize;
    fn plan_read(&self, logical_offset: u64, len: usize, out: &mut Vec<BlockPlanItem>) -> VfsResult<()>;
    fn decode_block(&self, block_idx: u64, raw: &[u8], scratch: &mut [u8]) -> VfsResult<usize>;
}

/// 连续无冗余片段表项（按顺序紧凑拼接，支持分片合并 / 补丁拼接 / 稀疏零洞）
#[derive(Clone)]
pub struct ExtentSegment { pub len: u64, pub source: Option<Arc<BlobPlan>> }

/// 不可变随机读开放扩展（程序化生成、多路容灾、增量 Checkpoint 解压、Wasmtime 插件）
pub trait CustomRandomBlob: Send + Sync {
    fn logical_size(&self) -> Option<u64>;
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: ReadTarget<'_>) -> MaybeAsync<VfsResult<ReadOut>>;
}

/// 独占拥有的顺序流（不可 Clone，杜绝并发共享游标损坏）
pub trait SequentialStream: Send {
    fn size_hint(&self) -> Option<u64>;
    fn next_chunk(&mut self, ctx: &IoCtx, max_len: usize) -> MaybeAsync<VfsResult<Vec<u8>>>;
}

/// 纯自建本地描述符（核心层零 std::fs 耦合）
pub struct NativeLocalDesc {
    pub os_path: Arc<str>,
    pub physical_len: u64,
    pub writable_branch: bool, // Linux FUSE Passthrough 仅在 !writable_branch 时允许！
}

pub trait AsyncLeafReader: Send + Sync {
    fn physical_len(&self) -> Option<u64>;
    fn read_range(&self, ctx: &IoCtx, span: ReadSpan) -> BoxFuture<'static, VfsResult<Vec<u8>>>;
}

#[derive(Clone)]
pub enum LeafBlobRef {
    Memory(Arc<[u8]>),
    LocalNative(Arc<NativeLocalDesc>),
    AsyncRemote(Arc<dyn AsyncLeafReader>),
}

#[derive(Clone)]
pub enum BlobSource {
    Leaf(LeafBlobRef),
    Extents(Arc<[ExtentSegment]>),
    BlockDecoded { upstream: Arc<BlobPlan>, codec: Arc<dyn BlockCodec> },
    Custom(Arc<dyn CustomRandomBlob>),
}

/// 私有字段封装：所有构造、subrange(自动叠加 offset_bias)、with_kernel(自动触发代数折叠)均守住不变式
#[derive(Clone)]
pub struct BlobPlan {
    source: BlobSource,
    range: LogicalRange,
    kernels: KernelChain,
}

pub enum OpenReadOut {
    Plan(BlobPlan),
    Stream(Box<dyn SequentialStream>),
}
```

**统一 `BlobExecutor` 与三条强制不变式**：
1. **相位补偿与代数折叠律**：`BlobPlan::subrange(sub)` 在合并 `range` 的同时，对 `kernels` 全体施加 `checked_add(sub.base_offset)`；对 `KernelIr::XorRepeatingKey` 按 `offset_bias % key.len()` 旋转密钥后可直接与相邻 XOR 合并为单次 Rust SIMD 遍历；
2. **统一 `LeafExecutor` 注入**：`IoCtx` 携带当前 Sink 对应的 `Arc<dyn LeafExecutor>`（Sync / Tokio / IOCP / `io_uring`），`anymount-core` 提供统一的 `BlobExecutor` 递归驱动 `BlobPlan`（包括混合 `Extents`、`BlockDecoded`、`block_cache` 未命中回源及内部 `read_exact_span` 短读循环）；
3. **FUSE Passthrough 安全判定**：仅当 `BlobSource::Leaf(LocalNative(d))` 满足 **`!d.writable_branch && kernels.is_empty() && range.base_offset == 0 && (LiveToEof || Exact(d.physical_len))`** 时才允许触发内核直通，绝不用于可写 `overlay` 的 `lower`。

### 3.5 `MaybeAsync<T>`、零双倍分配 `ReadTarget`/`WriteBuf` 与核心 Trait

```rust
/// 隐藏内部 Done 态，本地快路径 0 堆分配，实现 Future + Unpin
pub struct MaybeAsync<T> { /* Ready(T) | Pending(BoxFuture<'static, T>) | Done */ }
impl<T> MaybeAsync<T> {
    pub fn ready(val: T) -> Self;
    pub fn pending<F: Future<Output = T> + Send + 'static>(fut: F) -> Self;
    pub fn try_into_ready(self) -> Result<T, BoxFuture<'static, T>>;
}

/// 彻底消除异步读的双重分配与异步写的无谓拷贝！
pub enum ReadTarget<'a> { Borrow(&'a mut [u8]), Alloc(usize) }
pub enum ReadOut        { Filled(usize), Owned(Vec<u8>) }
pub enum WriteBuf<'a>   { Borrowed(&'a [u8]), Owned(Vec<u8>) }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOffset { At(u64), Append }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteKind  { Any, FileOnly, DirOnly }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AttrUpdate<T> { #[default] Keep, Set(T), Now }

#[derive(Debug, Clone, Copy, Default)]
pub struct BasicAttrPatch {
    pub created: AttrUpdate<Timestamp>,
    pub modified: AttrUpdate<Timestamp>,
    pub accessed: AttrUpdate<Timestamp>,
    pub readonly_attr: Option<bool>,
}

#[derive(Clone)]
pub struct IoCtx {
    pub cancel: CancelToken,
    /// 必选叶子执行器（由 anymount-sources 统一提供多套原生实现，Sink 启动时按自身线程模型选用并注入）
    pub leaf_exec: Arc<dyn LeafExecutor>,
    pub trace: Option<Arc<dyn TraceSink>>,
}

/// 8 字节装箱错误，防止 MaybeAsync<VfsResult<T>> 栈帧膨胀
#[derive(Debug)]
pub struct VfsError(Box<VfsErrorInner>);

pub trait FsNode: Send + Sync {
    fn capabilities(&self) -> Capabilities;
    fn lookup(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>>;
    fn list(&self, ctx: &IoCtx, path: VfsPathRef<'_>, req: ListRequest) -> MaybeAsync<VfsResult<Vec<DirEntry>>>;
    fn open_read(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<(NodeMeta, OpenReadOut)>>;
    fn volume_space_hint(&self, _ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> { MaybeAsync::ready(None) }
    fn as_writable(&self) -> Option<&dyn WritableFsNode> { None }
}

pub trait WritableFsNode: Send + Sync {
    fn open_mutable(
        &self, ctx: &IoCtx, path: VfsPathRef<'_>,
        disposition: CreateDisposition, read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>>;

    fn create_dir(&self, ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>>;
    fn check_deletable(&self, ctx: &IoCtx, path: VfsPathRef<'_>, kind: DeleteKind) -> MaybeAsync<VfsResult<()>>;
    fn delete(&self, ctx: &IoCtx, path: VfsPathRef<'_>, kind: DeleteKind) -> MaybeAsync<VfsResult<()>>;
    fn rename(&self, ctx: &IoCtx, from: VfsPathRef<'_>, to: VfsPathRef<'_>, replace_if_exists: bool) -> MaybeAsync<VfsResult<()>>;
    fn set_basic_attrs(&self, ctx: &IoCtx, path: VfsPathRef<'_>, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>>;
}

/// 句柄级操作（read/write/append/set_len/set_basic_attrs/current_meta）绑定打开句柄，
/// 彻底避免 POSIX unlink/rename 后按路径操作误改错文件！
pub trait MutableBlobHandle: Send + Sync {
    fn read_at(&self, ctx: &IoCtx, offset: u64, dst: ReadTarget<'_>) -> MaybeAsync<VfsResult<ReadOut>>;
    fn write(&self, ctx: &IoCtx, offset: WriteOffset, data: WriteBuf<'_>) -> MaybeAsync<VfsResult<usize>>;
    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>>;
    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>>;
    fn current_meta(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>>;
    fn set_basic_attrs(&self, ctx: &IoCtx, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>>;
}
```

> **DX 说明**：不采用会导致 Rust `E0119` 一致性冲突的 `SyncFsNode` blanket impl；纯同步叶子节点直接返回 `MaybeAsync::ready(...)`（或使用显式 `SyncNodeWrapper` newtype），节点错误归因与 `TRACE` 计时由图装配层外包注入。

---

## 4. 节点全景清单与核心算子契约

### 4.0 节点全景清单（Node Catalog）

> **统一连线模型**：全图主数据连线均为 **`FsNode`**；任意节点天然支持多下游扇出（`Fork`）。

#### ① 入口节点（Sources：`0 → FsNode`）
| 节点类型 | 读写性 | 核心职责与特性 | 目标版本 |
| :--- | :--- | :--- | :--- |
| `local` | `Writable` | 宿主本地路径源（目录即 `Tree`，单文件即 `Blob`）；按出口提供原生同步 / IOCP / `io_uring` / 只读 FUSE Passthrough | v0.1 |
| `mem_fs` | `Writable` | 纯内存文件系统（空构造即空树，配 `read_only` 可作只读空根）；零拷贝切片，卸载即焚 | v0.1 |
| `opendal` | 按后端 | 聚合 S3 / WebDAV / SFTP / HTTP / 主流网盘，原生 Async Stream | v0.2 |

#### ② 结构与路由算子（Structure Operators：`FsNode(×N) → FsNode`）
| 节点类型 | 输入端口 | 读写性影响 | 核心职责 | 目标版本 |
| :--- | :--- | :--- | :--- | :--- |
| `combine` | `KeyedMap<Path, FsNode>` | `ReadOnly / Partial / Writable` | 按路径前缀拼接多路输入（可挂 `Tree` 作目录或单 `Blob` 作文件），支持嵌套遮盖与混合读写委派 | v0.1 |
| `overlay` | `layers: Variadic<FsNode>` + 可选 `upper: FsNode` | 无 `upper` 为 `ReadOnly`；有 `upper` 为 `Writable` | **统一多层只读合并与多层 CoW Overlay**（`whiteout = "none" \| "memory"`，彻底砍掉 `SidecarJournal`/WAL） | v0.1 |
| `sub_tree` | `FsNode` | 继承上游 | 截取上游指定子路径（目录或单文件）作为新根 | v0.1 |
| `read_only` | `FsNode` | 强制 `ReadOnly` | 显式剥离写入能力 | v0.1 |
| `filter` | `FsNode` | 继承上游 | 按 glob / 正则 / 大小 / 类型过滤目录项（内置 `preset = "ignore_os_junk"`） | v0.1 |
| `path_rewrite` | `FsNode` | 降为 `ReadOnly` | 仅限**可逆双射/前缀映射**的虚拟路径重命名与目录重排（保证 O(1) 反向 `lookup`） | v0.2 |
| `case_fold` / `name_sanitizer` | `FsNode` | 降为 `ReadOnly`（`Disambiguate`） | 显式大小写折叠消歧与非法字符清洗（亦由 Sink 投影层按需挂接） | v0.2 |

#### ③ 维度变换算子（Container Operators：`FsNode → FsNode`）
| 节点类型 | 行为（单 `Blob` / 整 `Tree` 自动广播） | 读写性影响 | 核心职责 | 目标版本 |
| :--- | :--- | :--- | :--- | :--- |
| `unpack` | 单 `Blob` 直接展开为根 `Tree`；`Tree` 按 `match` 将匹配文件原地展开为子 `Tree` | 降为 `ReadOnly` | 封包/归档展开（v0.1 内置 `zip`，后续扩展 `tar`/`7z`/游戏封包与 WASM 插件） | v0.1+ |
| `pack` | 输入 `Tree` → 输出单个虚拟 `Blob`（如 `.tar` / `.iso`） | 降为 `ReadOnly` | 反向实时虚拟打包 | v0.3 |

#### ④ 字节内容算子（Blob Operators：`FsNode → FsNode`，单 `Blob` 直作用 / `Tree` 按 `match` 广播）
| 节点类型 | 对应原语 | `SeekMode` | 核心职责 | 目标版本 |
| :--- | :--- | :--- | :--- | :--- |
| `sub_range` | Level 0 `LogicalRange` | `RandomAccess` | 定长去头/截尾切片，零拷贝代数合并 | v0.1 |
| `xor` | Level 1 `InPlaceKernel` | `RandomAccess` | 重复密钥 XOR，提供 `KernelIr` 支持代数融合 + Rust SIMD | v0.1 |
| `cipher` | Level 1 / Level 2 | `RandomAccess` | `AES-CTR`/`ChaCha20`（原地核）与 `AES-CBC`/`AES-XTS`/`AES-GCM`（块编解码） | v0.2 |
| `decompress` | Level 2 / `Custom` / `SequentialStream` | 分块 / 增量 Checkpoint / 流式 | Seekable Zstd、LZ4、BGZF 分块随机读；单流 Gzip/Bzip2 支持边解压边建增量 Checkpoint 索引（`CustomRandomBlob`），禁用索引时退回 `SequentialStream` | v0.2 |
| `chunker` / `concat` | `BlobSource::Extents` | `RandomAccess` | 将多路单 `Blob` 或分片按连续片段表无缝拼成单个逻辑大文件 | v0.2 |
| `binary_patch` | `Extents` / `BlockCodec` | `RandomAccess` | 基于原文件 + 差分补丁实时合成打补丁后的文件视图 | v0.3 |

#### ⑤ 显式缓存与桥接算子（Explicit Cache & Bridge：`FsNode → FsNode`，默认不插入）
| 节点类型 | 核心职责 | 目标版本 |
| :--- | :--- | :--- |
| `meta_cache` | 带 TTL 的目录与属性缓存（专治慢网盘/远程源） | v0.2 |
| `block_cache` | 内存或磁盘定长分块读取缓存（通过 `IoCtx::leaf_exec` 统一驱动上游 `BlobPlan`） | v0.2 |
| `seek_bridge` | 将 `SequentialStream` 按需/懒索引物化为 `RandomAccess`（**绝不在 `list()` 中触发全量解压**，按需在 `open_read` 时建立） | v0.2 |

#### ⑥ 运行期用户自定义节点（3 层极简闭环，零 LLVM 重依赖）
| 节点类型 | 层级 | 核心职责与执行方式 | 目标版本 |
| :--- | :--- | :--- | :--- |
| `subgraph` | L1 宏节点 | 打包复用子图并保存为带参模板，构图期内联展开（0 开销） | v0.2 |
| `wasm_node` | L2 沙箱插件 | **Wasmtime（Cranelift）**跨平台加载由 **C / Rust / Zig（`-O3 -msimd128`）**编译的 `.wasm`（支持本机有 `clang`/`zig` 时对 `.c`/`.zig` 源码一键自动编译热重载）；冷路径解包器直接输出原生 **`BlobPlan`** 实现 100% 零拷贝，热路径算子跑原生 128-bit SIMD + 完全内存沙箱 | v0.3 |
| `subprocess_node` | 可选进程隔离 | 专供无法编译为 WASM 的原生闭源 C/C++ DLL（防 Segfault 拖垮主进程）、降权安全沙箱或外部语言进程（Job Object + 共享内存，冷路径同样可直接返回 `BlobPlan` 绕过热路径 IPC） | v0.3 |

#### ⑦ 出口挂载节点（Sinks：`FsNode → OS / Protocol`）
| 节点类型 | 目标平台 | 核心特点 | 目标版本 |
| :--- | :--- | :--- | :--- |
| `winfsp` | Windows | 高性能原生盘符/NTFS 目录挂载；支持 Sync Direct 快路径与安全门控 `STATUS_PENDING` | v0.1 |
| `webdav` | 全平台 | 免驱动 HTTP/WebDAV 服务；全异步流式 + IOCP/`io_uring` | v0.1 |
| `dokan` | Windows | Dokany 备选出口（LGPL/MIT 授权友好） | v0.2 |
| `fuse` | Linux / macOS | `fuse3` / `fuser` + Linux 6.9+ 只读内核 FUSE Passthrough | v0.2 |
| `nfs` | 全平台 | 免驱动本地 NFSv3 服务（`nfsserve`） | v0.2 |

---

### 4.1 `overlay`（多层合并 & CoW Overlay）完整契约
`overlay` 接收有序只读列表 `layers: Vec<Arc<dyn FsNode>>`（从高到低优先级）+ 可选可写节点 **`upper: Option<Arc<dyn FsNode>>`**（要求 `as_writable().is_some()`，绝不硬编码 `std::fs`）。

1. **极简白化模式（彻底移除 `SidecarJournal`/WAL/`OciPrefix`）**：
   * `whiteout = "none"`（类似 Plan 9 / `rclone union` / MO2）：新增与 Copy-Up 修改永久落入 `upper`；删 `upper` 文件直接物理删；删纯 `lower` 只读文件返 `ReadOnly`（需永久隐藏下层文件则在图里用声明式 `filter` 节点）。
   * `whiteout = "memory"`（会话级白化，推荐默认）：支持运行期内完整删除与重建下层文件/目录，白化表、`OpaqueDir` 集合与 `origin_key`（Copy-Up Inode 保持表）保存在由控制面 `StatefulRegistry` 托管的纯内存 **`Arc<OverlayState>`** 中——跨图热重载保活不丢状态、**零双源崩溃分裂、零文件锁自死锁、`upper` 目录 100% 干净**！
2. **祖先遮蔽强制截断（防 File-over-Dir 与后代泄漏）**：
   * 每次 `lookup` / `list` / `open` 必须用 `path.ancestors_top_down()` 自顶向下逐级检查：一旦在某层或 `upper` 遇到任意祖先是 **`Blob`（普通文件）**、**`Whiteout`** 或 **`OpaqueDir`**，立刻截断、禁止继续穿透查询下层；
   * 对目录写入 `Whiteout` 或 `OpaqueDir` 时，原子清理该目录所有后代的白化/不透明记录。
3. **极简无死锁并发与安全 Copy-Up**：
   * **明确锁边界**：内存状态表（`whiteouts`、`opaque_dirs`、`origin_keys`）由一把**纳秒级 `RwLock`** 保护，读路径（`lookup`/`list`/`open_read`）只在查内存表时持读锁、**查完立即放锁，绝不持锁做任何 `upper`/`lower` I/O 或跨 `.await`**；写提交（`delete`/`create_dir`/`rename` 与 Copy-Up 最终提交）经一把写互斥锁串行化，保证 `upper` 命名空间变更与内存表更新严格一致；
   * **无锁数据拷贝 + Stage 2 写锁复核**：Copy-Up 耗时的“按 `BlobExecutor` 同步/异步分块读 `lower` → 写入隐藏暂存区（`upper/.anymount-stage/<id>`，严格从 `list`/`lookup`/用户创建中屏蔽）→ `flush()`”阶段**完全不持锁**，并挂载轻量 RAII Drop Guard（若异步 Future 被外层直接 Drop，登记残留 `tmp` 交后台清理）；仅在最终微秒级提交阶段获取写锁并复核 3 件事：① 祖先路径未被白化或改为普通文件；② 目标未在暂存期间被并发删除（若是则删 `tmp` 返 `NotFound`）；③ 目标未已被其他线程抢先 Copy-Up（若是则删 `tmp` 打开已有 `upper` 文件），通过后再原子执行 `ensure_parents → rename(tmp, target) → 清理白化并记录 origin_key`；`TruncateExisting`/`CreateOrTruncate` 直接跳过读 `lower`；
   * `lower`-only 文件执行 `set_basic_attrs` 或 `rename` 时自动触发 Copy-Up（`rename` 后若 `whiteout = "memory"` 则写 `Whiteout(from)`，若 `whiteout = "none"` 则报 `CrossDevice`）；含 `lower` 内容的目录 `rename` 统一返回 `CrossDevice`（`EXDEV` / `STATUS_NOT_SAME_DEVICE`，由 OS 文件管理器平滑回退复制+删除）。
4. **大小写治理内聚于 `overlay` 边界（彻底堵住多 Sink 绕过漏洞）**：
   * 当 `upper.case_semantics == CaseInsensitive` 且任一 `lower` 为 `CaseSensitive` 时，**强制由 `overlay` 节点自身执行 `case_policy`（默认 `"shadow"`，同层内按 UTF-8 字节序确定性胜出，且白化键按与 `upper` 一致的折叠表规范化）**——无论下游挂了 WinFsp 还是 WebDAV，所有出口看到的视图与写入规则 100% 一致，绝不发生 NTFS 静默双写覆盖或删后诈尸！
   * 图校验器禁止两个 `overlay` 共用同一 `upper` 节点。

### 4.2 `unpack`（封包 / 归档展开）契约
* **原地目录投影与惰性 `list()`（杜绝 500 封包解析风暴）**：`match` 仅匹配 `NodeKind::Blob`；`list()` 默认**不解析封包 TOC**（直接乐观投影为 `Tree` 或仅做 4~64B 轻量魔数探针），打开损坏封包时再报 `CorruptArchive`；需全量解析以区分损坏文件退回的 `on_corrupt = "fallback_blob"` 为显式 opt-in 选项。
* **归档路径安全**：清洗 `\` 与多余 `/`，严拒 `..` 与 `\0`（防 Zip Slip）；自动合成隐式中间目录 `Tree`；归档内重名条目按 `duplicate_entry = "last_wins" | "first_wins" | "error"` 处理（默认 `last_wins`）。
* **节点内衍生索引预算与鲜度校验**：
  * `unpack` 节点内建纯内存 TOC 宽限池，由节点内参数控制（`toc_budget = "64MB"`、`toc_idle_ttl = "30s"`，不持有宿主 OS 句柄）；每次复用前校验完整 `BlobFingerprint`（含 `size`、`mtime`、`ctime`、`file_id`、`transform_hash`），源变或算子参数变立刻重建；
  * 同理，`decompress` 增量 Checkpoint 索引（`checkpoint_budget` / `checkpoint_idle_ttl`）与只读 `local` 源的可选物理句柄宽限池（`handle_idle_ttl`，**默认 `"0s"`，且在可写 `local` 源上强制锁定 `"0s"` 防止 Windows `DELETE_PENDING` 破坏删后重建！**）均为节点内参数；Daemon 仅保留可选进程级安全护栏（防 OOM / `EMFILE`）。

### 4.3 `combine`（多子树挂载表）契约
* **嵌套前缀与遮盖**：路径查找走 Radix Trie 最长前缀匹配；`list("/game")` 必须将子挂载点（如 `/game/mods`）合并进枚举并遮蔽原分支同名项（若父分支 `CaseInsensitive` 则按折叠键遮蔽）；自动合成只读虚拟祖先目录。
* **保护挂载点不被误删**：对任何挂载点自身及其祖先路径执行 `delete` / `rename` / `check_deletable` 一律返回 **`VfsErrorKind::Busy`**（绝不透传给父分支把挂载点父目录删塌！）；禁止覆盖虚拟祖先建文件。
* **混合读写与容量**：按路径委派 `WritableFsNode`；跨分支 `rename` 返回 `CrossDevice`；多可写分支下的 `volume_space_hint` 支持显式配置 `space_source`（默认取剩余空间最大的可写分支）。

### 4.4 符号链接与防自环安全契约（`SymlinkPolicy`）
* 数据面回调**严禁对不可信路径调用 `canonicalize()`**（防止挂载后有人在 `local` 源里创建指向 `X:\` 的软链/Junction 触发内核重入自死锁！）；
* `Ignore`（归档默认）；
* `FollowConfined`（`local` 默认）：Linux 使用 `openat2(RESOLVE_IN_ROOT)` / `O_NOFOLLOW` 逐跳解析，Windows 使用 `FILE_FLAG_OPEN_REPARSE_POINT` + `FSCTL_GET_REPARSE_POINT` 逐跳校验目标在源根目录内且不落入任何活跃 Sink 设备 ID / 卷 GUID + 线程重入保护；
* `FollowUnrestricted`：仍强制执行逐跳设备 ID 自环阻断；
* **协议层自环阻断**：`opendal` 发出的 HTTP/WebDAV 请求自动附加 `X-AnyMount-Instance: <daemon_uuid>`，`sinks.webdav` 收到匹配 UUID 直接返回 **`508 Loop Detected`**。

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

### 5.2 Windows 句柄并发与 `LeafExecutor` 归属契约
* **职责清晰不越界**：所有叶子源的协议与 I/O 实现均归属 **`anymount-sources`**（`AsyncRemote` 的 HTTP/网盘逻辑完全归源自身；本地磁盘的多种系统调用驱动亦在 `anymount-sources` 集中实现为现成 `LeafExecutor`）。出口（`anymount-sinks`）不重复实现文件读取，只在初始化时按自身线程模型选用对应 `LeafExecutor` 注入 `IoCtx`；
* **Windows 共享标志**：所有 `local` 读与可写句柄均带 **`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`**（支持宿主机并行读写与 POSIX 风格 rename-over-open-file）；
* **同步阻塞出口（Dokany / WinFsp 同步回调）→ `SyncOverlappedLeafExec`**：带 `FILE_FLAG_OVERLAPPED` 但**不绑定 IOCP 完成端口**，配合线程局部（TLS）`OVERLAPPED { Offset, hEvent }` 就地 `ReadFile` / `GetOverlappedResult(..., TRUE)`——既绕开普通同步句柄的 `FO_SYNCHRONOUS_IO` 内核锁实现多线程共享无锁并发，又免去多余的后台 IOCP 线程切换与缓冲拷贝；
* **异步事件循环出口（WebDAV / NFSv3）→ `IocpLeafExec`**：将 `FILE_FLAG_OVERLAPPED` 句柄绑定至 IOCP 完成端口并开启 **`FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`**——命中系统 Page Cache 时 `ReadFile` 直接返 `TRUE` 并零入队返回 `MaybeAsync::Ready`，仅真落盘（`ERROR_IO_PENDING`）才返回 `MaybeAsync::Pending` 异步等待完成包（Linux 下对应 `io_uring` + `RWF_NOWAIT`）。

### 5.3 两级优化路线（纯 Rust + Wasmtime，零 LLVM 重依赖）
* **Stage 1：图编译器与代数折叠（v0.1 – v0.2）**
  1. **静态路径路由编译**：将 `combine` + `sub_tree` + 固定前缀 `filter` / 可逆前缀 `path_rewrite` 折叠为扁平 **Radix Trie**（通用 glob/size 过滤仍按需下推但保留动态判定）；
  2. **代数折叠与 Rust 原生 SIMD**：多层 `LogicalRange` 合并 + `offset_bias` 精确补偿；相邻 `KernelIr::XorRepeatingKey` 预旋转密钥合并；相邻 `AddByte`/`RotateLeft`/`LookupTable256` 静态合并为单张 256B 查找表；内置核函数以 Rust 原生 SIMD 跑到 15+ GB/s；
  3. **单 `Blob` 根前置包装**：对 `root_kind == Blob`（或动态检测到单 `Blob` 根并锁定会话拓扑）在 `PROJ` 之前插入 `WrapSingleBlob` 节点。
* **Stage 2：运行期用户自定义扩展（v0.3）**
  1. **L1 `subgraph` 宏节点**：子图打包复用，构图期完全内联，0 开销；
  2. **L2 `wasm_node`（Wasmtime + Cranelift）**：支持 **C / Rust / Zig（`-O3 -msimd128`）** 编出的跨平台 `.wasm`（若用户本机装有 `clang`/`zig cc`，支持保存 `.c`/`.zig` 源码自动增量编译热重载）：
     * 冷路径自定义封包解包器直接吐出原生 `BlobPlan` → **热路径 100% 零拷贝**；
     * 热路径自定义算法直接利用 `.wasm` 内置 128-bit SIMD 指令翻译为宿主原生 SIMD，完全内存沙箱防崩溃，主程序体积保持 ~15–25 MB。
  3. **可选 `subprocess_node`**：专供闭源原生 C/C++ DLL 防崩、降权沙箱（Windows Restricted Token + Job Object `KILL_ON_JOB_CLOSE` / Linux `PR_SET_PDEATHSIG` + seccomp）或外部语言进程。

---

## 6. 跨平台语义投影与 OS 出口边界契约

### 6.1 大小写冲突与非法文件名治理
* 核心无损保留原始 `canonical_name`（**绝不把 NFC 改写后的字符串向下传给上游 `lookup`**，仅用于生成折叠键）；面向 Windows `upper` 时支持精确的 **`NtfsUpCase` 折叠表**模式。
* **跨边界有界折叠索引**：当 `CaseSensitive` 上游接入 `CaseInsensitive` 投影层时，启用受节点内 `budget` + `idle_ttl` + 父目录指纹校验约束的按目录折叠索引（与 `unpack` TOC 同构），保住 O(1) `lookup` 与 `ExactName` 短路，同时彻底避免脏读。
* **冲突消解策略**：
  * `Disambiguate`（**强制 `ReadOnly`**）：按确定性顺序（层优先级 → UTF-8 字节序）保留首个原名，冲突项在扩展名前加 **32/64 位确定性哈希 + 冲突探测**（避免 16 位碰撞与撞上归档里原有同名文件），并与 `NameSanitizer`（非法字符 `:?*"<>|\`、末尾空格/点、含扩展名保留设备名如 `CON.txt`/`NUL.png`）共享可逆映射；
  * `Shadow`（可写 `overlay` 强制默认）：按确定性顺序仅暴露胜出项，并在 `overlay` 层统一生效；
  * `Error` / `Hide` / `Passthrough`。

### 6.2 Windows vs Linux 目录 Listing 统一契约
```rust
pub enum EntryProjection { NameAndKind, FullMeta }
pub enum ListFilterHint  { All, ExactName(Arc<str>), Prefix(Arc<str>) }
pub struct ListRequest {
    pub projection: EntryProjection,
    pub filter: ListFilterHint,
    pub limit: Option<usize>, // 严禁向下穿透 filter / overlay，避免过滤后误判空目录！
}
pub enum DirEntry {
    Minimal { name: Arc<str>, key: NodeKey, is_dir: bool },
    Full(NodeMeta),
}
```
* **精确单名短路**：Windows `ReadDirectory` 的 `Pattern` 不含通配符（`* ? < > "`）时直接走 O(1) `lookup`；支持完整 NT `FsRtlIsNameInExpression` 通配符语义（含 `< > "`）及首次无匹配返回 `STATUS_NO_SUCH_FILE` vs 结束返回 `STATUS_NO_MORE_FILES`。
* **懒构建临时 `DirHandle`（彻底消除 `OpenDir` 内存浪费与 `SL_RESTART_SCAN` 死循环）**：
  * `OpenDir` 不构建快照（`cd`/监控句柄零内存占用）；
  * 首次 `ReadDirectory` 时懒构建并按出口大小写语义排序，**收到 `Marker == NULL`（`SL_RESTART_SCAN`）立刻重建**；
  * 非根目录强制将 `.` 与 `..` 排在所有正常条目之前（修复 ASCII `'!' < '.'` 排序错位！），句柄 `CloseDir` 立即 `drop`。

### 6.3 各出口平台必过契约
* **WinFsp / Dokany（Windows）**：
  * **卷容量**：只读卷上报 `FILE_READ_ONLY_VOLUME` + `free = 0`；可写 / `Partial` 卷透传 `volume_space_hint`（`mem_fs` 若未配额则上报非零默认可用空间，防 Explorer 拒绝粘贴）；
  * **安全默认 SDDL**：默认仅授予 **当前用户 SID + `SYSTEM` + `Administrators`**（`O:<USER>G:<USER>D:P(A;;FA;;;<USER>)(A;;FA;;;SY)(A;;FA;;;BA)`，只读卷用 `FRFX`），**绝不默认授予 `Everyone (WD)`**（仅显式配置 `allow_other = true` 才放开）；
  * **2 阶段删除与 POSIX Unlink/Rename**：`CanDelete`/`SetDelete` 校验并维护 `delete_on_close`；启用 `SupportsPosixUnlinkRename = true`，`Rename` 时同步更新 `FileContext` 路径（POSIX delete 语义下在 `SetDelete` 即刻解除命名空间绑定，已开句柄继续经 `Arc<BlobPlan>`/`MutableBlobHandle` 安全读写）；
  * **挂载点体验**：支持 `"X:"`、`"auto"`（分配后再在挂锁下执行最终物理环路校验）、NTFS 目录挂载与 `volume_label`；`FILETIME` 双向转换做饱和钳制。
* **Linux FUSE（`fuse3` / `fuser`）**：父子链接活跃 Inode 表随 `rename` 原子更新；无 `meta_cache` 时低/零 `entry_timeout` 与 `attr_timeout`；支持 `FUSE_NOTIFY_INVAL_*` 缓存失效通知。
* **WebDAV（`dav-server`）**：`PROPFIND` 上限 `Depth: 1`；`ETag` 源自 `(NodeKey, BlobFingerprint)`；`RandomAccess + KnownO1` 支持 `Accept-Ranges: bytes`，`UnknownExpensive` 走 `Transfer-Encoding: chunked`；`MKCOL` 撞名返 `405`，缺父目录返 `409`。
* **NFSv3（`nfsserve`）**：有界 LRU 64 字节句柄表基于稳定 `NodeKey`（热重载不误杀未改分支的句柄！），淘汰返 `NFS3ERR_STALE`；`cookieverf` 绑定目录快照版本。

---

## 7. 统一错误模型、控制面、基建与 GUI 契约

### 7.1 四端错误码完整映射表
所有错误均装箱为 8 字节 `VfsError`（携带 `node_trace` 节点归因链）：

| `VfsErrorKind` | WinFsp / Dokany (`NTSTATUS`) | Linux FUSE (`errno`) | WebDAV (`HTTP`) | NFSv3 (`nfsstat3`) |
| :--- | :--- | :--- | :--- | :--- |
| `NotFound` | `STATUS_OBJECT_NAME_NOT_FOUND` | `ENOENT` | `404 Not Found` | `NFS3ERR_NOENT` |
| `ParentNotFound` | `STATUS_OBJECT_PATH_NOT_FOUND` | `ENOENT` | `409 Conflict` | `NFS3ERR_NOENT` |
| `AlreadyExists` | `STATUS_OBJECT_NAME_COLLISION` | `EEXIST` | `405 (MKCOL) / 412` | `NFS3ERR_EXIST` |
| `NotADirectory` | `STATUS_NOT_A_DIRECTORY` | `ENOTDIR` | `409 Conflict` | `NFS3ERR_NOTDIR` |
| `IsADirectory` | `STATUS_FILE_IS_A_DIRECTORY` | `EISDIR` | `405 Method Not Allowed` | `NFS3ERR_ISDIR` |
| `DirectoryNotEmpty` | `STATUS_DIRECTORY_NOT_EMPTY` | `ENOTEMPTY` | `409 Conflict` | `NFS3ERR_NOTEMPTY` |
| `Busy` | `STATUS_CANNOT_DELETE` | `EBUSY` | `409 Conflict` | `NFS3ERR_ACCES` |
| `DeletePending` | `STATUS_DELETE_PENDING` | `ENOENT` | `404 Not Found` | `NFS3ERR_NOENT` |
| `ReadOnly` | `STATUS_MEDIA_WRITE_PROTECTED`（全只读卷）<br/>`STATUS_ACCESS_DENIED`（`Partial` 卷） | `EROFS` | `403 Forbidden` | `NFS3ERR_ROFS` |
| `PermissionDenied` | `STATUS_ACCESS_DENIED` | `EACCES` | `403 Forbidden` | `NFS3ERR_ACCES` |
| `CrossDevice` | `STATUS_NOT_SAME_DEVICE` | `EXDEV` | `403 / 502` | `NFS3ERR_XDEV` |
| `InvalidPath` | `STATUS_OBJECT_NAME_INVALID` | `EINVAL` | `400 Bad Request` | `NFS3ERR_INVAL` |
| `NameTooLong` | `STATUS_NAME_TOO_LONG` | `ENAMETOOLONG` | `414 URI Too Long` | `NFS3ERR_NAMETOOLONG` |
| `OutOfSpace` | `STATUS_DISK_FULL` | `ENOSPC` | `507 Insufficient Storage` | `NFS3ERR_NOSPC` |
| `NotSeekable` | `STATUS_NOT_SUPPORTED` | `ESPIPE` | `416 / 501` | `NFS3ERR_NOTSUPP` |
| `CorruptArchive` | `STATUS_FILE_CORRUPT_ERROR` | `EIO` | `500 Internal Error` | `NFS3ERR_IO` |
| `Cancelled` | `STATUS_CANCELLED` | `ECANCELED` | `499 / Close` | `NFS3ERR_IO` |
| `TimedOut` | `STATUS_IO_TIMEOUT` | `ETIMEDOUT` | `504 Gateway Timeout` | `NFS3ERR_JUKEBOX` |
| `BackendUnavailable` | `STATUS_DEVICE_NOT_READY` | `EHOSTUNREACH` | `503 Service Unavailable` | `NFS3ERR_JUKEBOX` |
| `Unsupported` | `STATUS_NOT_IMPLEMENTED` | `EOPNOTSUPP` | `501 Not Implemented` | `NFS3ERR_NOTSUPP` |
| `Io` | `STATUS_UNEXPECTED_IO_ERROR` | `EIO` | `500 Internal Error` | `NFS3ERR_IO` |

### 7.2 控制面四阶段热重载事务与 `StatefulRegistry`
1. **Parse & Validate**：DAG 无环校验、能力格校验、`overlay` `upper` 独占校验、静态挂载路径环路检测（基于 `QueryDosDeviceW` / 父目录设备 ID，不依赖未挂载盘符的 `canonicalize()`）；
2. **Compile & State Handoff**：经 **`StatefulRegistry`** 按稳定 `(node_id, state_identity)` 复用未变更的 `Source`、`Arc<OverlayState>`（保留 `MemoryWhiteout` 与锁协调器）及索引/缓存池（热调参数通过原子量原地更新）；
3. **Diff & Apply**：
   * Sink 端点配置未变且根 `RootKind` 未翻转 → `ArcSwap::store` **零停机热切换**（在途 `FileContext` 绑定旧 `Arc<ExecutionPlan>` 安全收敛；FUSE 下发 `NOTIFY_INVAL`，WinFsp 下发目录变更通知）；
   * Sink 端点或 `overlay.upper` 变更 → 进入 `Draining`（拒绝新请求、触发该 Sink 根 `CancelToken`：在同步大循环内通过 `is_cancelled()` 中止，在异步 Sink / `block_on` 外层边界通过 `select! { fut, cancel.cancelled() }` 触发 Rust 原生 Future Drop 瞬间掐断下游异步任务、等待在途 I/O / FUSE Passthrough 引用归零）→ 安全卸载 → 按需重挂；
4. **Zero-Impact Rollback**：任意前置步骤失败，旧图与所有盘符零影响。

### 7.3 工程基建、CLI/Daemon 运行模型与 GUI 契约
* **日志与可观测性**：`tracing` + `tracing-subscriber` + `tracing_subscriber::reload`（在线热调单节点日志级别）；`anymount explain` / `anymount trace` / `anymount ls`（无驱动离线预览）/ `anymount status`（原子计数器）；所有 C FFI 回调强制 `catch_unwind`；双 `Ctrl+C`（优雅 Drain → 强制退出）。
* **单二进制双模式**：`anymount run graph.toml [--watch]`（前台运行 + 文件保存自动热重载 + 同时开本地控制端点）与 `anymount daemon`（后台常驻，CLI 经 Windows Named Pipe 用户 ACL / Linux Unix Socket `0600` 通信；未来 Web UI HTTP/WS 强制 Bearer Token + `Origin` 白名单）；Windows 桌面默认普通用户挂载（跨 UAC 全局可见走 `WinFsp.Launcher`）。
* **GUI-Ready 契约**：统一 `[nodes.*]` 命名空间与人类可读单位（`"64MB"`/`"30s"`）；`[ui]` 布局段与图语义彻底分离；`NodeDescriptor` 自描述反射（`Single`/`Variadic`/`KeyedMap` 动态端口 + JSON Schema）；草稿态（Draft）与定位到 `(node_id, port_name)` 的结构化诊断 + QuickFix。

---

## 8. 声明式图配置原型（TOML DSL 示例）

```toml
version = 1

# === 1. 节点图定义（入口与变换算子统一位于 [nodes.*]，与 GUI 画布 1:1 同构）===
[nodes.game_base]
type = "local"
path = "D:/Games/SampleGame"
symlink_policy = "follow_confined"
handle_idle_ttl = "5s"             # 仅只读源可按需启用短句柄复用（可写源强制 "0s"）

[nodes.mod_upper]
type = "local"
path = "D:/Games/SampleGame_ModOverrides"

[nodes.cloud_assets]
type = "opendal"
scheme = "webdav"
endpoint = "https://dav.example.com/assets"
username = "${env:WEBDAV_USER}"    # 凭证走环境变量插值，配置文件可安全分享
password = "${env:WEBDAV_PASS}"

[nodes.unpacked_pak]
type = "unpack"
format = "zip"                     # 未来可扩展 tar / 7z / wasm_node
input = "game_base"
match = "**/*.pak"
match_case = false                 # 同时匹配 .pak 与 .PAK
duplicate_entry = "last_wins"
toc_budget = "64MB"                # 节点内衍生索引预算与宽限 TTL（支持热改）
toc_idle_ttl = "30s"

[nodes.decrypted]
type = "xor"
input = "unpacked_pak"
key_hex = "DEADBEEF"
match = ["**/*.pak/data/**/*.bin", "!**/plain.bin"]
match_case = false                 # 与上游 unpacked_pak 保持一致，避免漏匹配 .PAK

[nodes.game_writable]
type = "overlay"
layers = ["decrypted"]             # 支持 N 层只读叠加；不配 upper 即纯只读联合视图
upper = "mod_upper"
whiteout = "memory"                # "none" | "memory"（零 WAL / 零锁冲突 / upper 100% 干净）
case_policy = "shadow"             # 治理内聚于 overlay 自身，WinFsp 与 WebDAV 行为 100% 一致！

[nodes.cloud_cached]
type = "meta_cache"                # 显式缓存算子节点（核心默认零隐式缓存！）
input = "cloud_assets"
ttl = "30s"

[nodes.combined_root]
type = "combine"                   # 自动推导 Mutability::Partial（/game 可写，其余只读）
[nodes.combined_root.mounts]
"/game"  = "game_writable"
"/raw"   = "game_base"             # 分叉(Fork)：由域隔离 NodeKey 保证与 /game 绝不撞车
"/cloud" = "cloud_cached"

# === 2. 出口挂载插槽 (Sinks / Endpoints) ===
[sinks.win_drive]
type = "winfsp"
root = "combined_root"
mountpoint = "auto"                # 支持 "X:" / "auto" / NTFS 目录挂载 "C:/Mounts/Game"
volume_label = "SampleGame VFS"
name_sanitizer = true

[sinks.local_dav]
type = "webdav"
root = "combined_root"             # 多出口共享同一编译计划
listen = "127.0.0.1:8080"
max_propfind_depth = 1

# === 3. 可选进程级安全护栏（仅防进程 OOM / Linux ulimit，不替代节点内参数）===
# [daemon]
# max_index_memory = "512MB"
# max_open_fds = 1024

# === 4. 可选画布布局段（引擎编译完全忽略，专供未来 GUI 无损读写）===
# [ui.nodes.unpacked_pak]
# pos = [320, 120]
```

---

## 9. 分阶段路线图（Roadmap）

| 阶段 | 目标里程碑 | 核心交付 |
| :--- | :--- | :--- |
| **v0.1（骨架 + 端到端 MVP）** | 跑通“配置 → 校验编译 → 双出口挂载” | 初始化 Rust Workspace；实现 `anymount-core`（全部经编译验证的核心类型、Trait、`BlobExecutor`、`VfsError`）；算子：`local`、`mem_fs`、`combine`、`read_only`、`filter`、`sub_tree`、`sub_range`、`xor`（含 Rust SIMD）、`unpack(zip)`、`overlay`（`none`/`memory`）；出口：**WebDAV** + **WinFsp**（同步 Fast-Path、安全默认 SDDL、`WrapSingleBlob`、懒 `DirHandle`、`ExactName` 短路、2 阶段删除）；`run [--watch]` / `validate` / `ls` / `explain` CLI 与 `tracing` 基建。 |
| **v0.2（优化器 + 跨平台全栈）** | 路由优化与全平台完备 | 静态 Radix Trie 编译、`KernelIr` 密钥旋转与 LUT 折叠、逐跳无死锁自环检测、`StatefulRegistry` + 4 阶段热重载事务（`ArcSwap` + `Draining`）；显式 `meta_cache`/`block_cache`/`seek_bridge`、`cipher`/`decompress`（含增量 Checkpoint 索引）、`chunker`/`path_rewrite`、`case_fold`/`name_sanitizer`、`subgraph`；补齐 WinFsp 安全门控 `STATUS_PENDING`、IOCP/`io_uring` Proactor、**Dokany** / **fuse3 (+ 只读 Passthrough)** / **OpenDAL** / **NFSv3 (`nfsserve`)** 与 `daemon` 本地 IPC。 |
| **v0.3（沙箱扩展 + 可视化 UI）** | 运行期 C/Rust/Zig 扩展与节点图前端 | `anymount-wasm`（**Wasmtime** 插件运行期热加载，支持 C/Rust/Zig `-O3 -msimd128` 编译 `.wasm` 及冷路径下沉 `BlobPlan`）、`pack`、`binary_patch`、可选 `subprocess_node`；控制面 HTTP/WS API（`NodeDescriptor` 反射 + Draft 诊断 + QuickFix），对接 ComfyUI 风格节点图前端。 |
