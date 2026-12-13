# AnyMount Architecture & Design Specification (RFC v0.2)

> **定位**：一个面向现代操作系统的**声明式、可组合、编译器优化驱动的虚拟文件系统（Composable Graph VFS）引擎**。  
> 多来源入口（本地目录 / 网盘 / 内存 / 远程协议） → 任意 DAG 变换编排（Overlay / Combine / 过滤 / 封包解开 / 加解密 / 解压 / 显式缓存） → 多协议出口挂载（WinFsp / Dokany / FUSE / WebDAV / NFSv3）。

---

## 1. 设计目标与核心原则

### 1.1 六大架构原则
1. **Read-Only First（默认只读优先）**
   * 绝大多数变换节点（解包、解压、解密、过滤、聚合）天然是只读视图。引擎核心围绕**纯只读、无副作用视图**构建，大幅降低算子开发门槛，并彻底解放多出口共享与跨节点编译优化。
   * 写入/删除（CRUD）作为显式的可选能力（Opt-in），绝大部分“可写挂载”需求通过 **`CoW Overlay`（写时复制叠加层）** 兜底，不强迫封包或压缩算子实现脆弱的原地随机改写。
2. **统一 `FsNode` 抽象 + 运行期互斥 `Blob / Tree` 载荷**
   * **图连线层完全统一**：整个节点图只传递一种主数据端口 **`FsNode`**（其根在运行期动态表现为单文件 `Blob` 或目录树 `Tree`）；所有算子自动支持单 `Blob` 直接变换 / 整 `Tree` 按 `match` 广播，出口遇到单 `Blob` 根时自动包一层单文件虚拟根目录，彻底消除静态 `RootKind` 类型分裂。
   * **具体路径实体严格互斥**：在挂载视图的任意具体路径下，载荷要么是 `Blob`（字节数据），要么是 `Tree`（目录容器），绝不同时兼任，从根源避免 Reiser4 式双栖节点带来的锁死锁、双倍计费、双重真值写入以及 POSIX/Win32 契约破坏。
   * 封包/压缩包展开通过显式的 `unpack` 算子完成；若需同时保留原始文件与解包目录，通过图分叉（多下游引用同一节点）投影到不同路径。
3. **控制面与数据面彻底分离**
   * **数据面**：不可变（Immutable）的 DAG 快照及其编译产物 `ExecutionPlan`，通过 `ArcSwap` 实现无锁原子热切换。
   * **控制面**：独立托管外部资源（网盘连接、WinFsp/Dokany 驱动盘符、FUSE 挂载点、WebDAV/NFS 服务）的生命周期状态机、自环检测、健康检查与优雅热重载。
4. **核心零隐式缓存（Stateless Core, Cache-as-a-Node）**
   * 核心引擎默认无状态、不内置隐式数据缓存或常驻目录缓存——避免脏读、缓存失效地狱以及与 OS Page Cache 的双重缓存浪费。
   * 所有真正需要的缓存（`MetaCache`、`BlockCache`、`SeekableDiskCache`）全部下沉为**显式可插拔的图算子节点**，由用户在需要的地方（如慢速网盘、流式解压后）按需编排。
5. **执行模型多态（Sans-I/O 算子 + 路径级 Lowering）**
   * 中间算子与 I/O 调度彻底解耦（不被 Sync 或 Async 染色），叶子入口与出口各自暴露最原生的 OS/网络能力。
   * 编译器针对每条具体路径的**「出口 × 算子链 × 入口」**自动特化（Lowering）成最优执行形态：本地走零分配同步直通 / IOCP / `io_uring` / 内核 Passthrough，网络走端到端 Async / WinFsp `STATUS_PENDING` 异步完成。
6. **拥抱现有 OS 生态（吸取 Plan 9 教训）**
   * 不另起炉灶，而是把灵活的 VFS 投影为标准磁盘或网络盘，无缝服务现有软件（游戏引擎、播放器、IDE、资源管理器）。
   * 不走极端“一切皆文件”的控制面路线；所有拓扑编排、状态监控、错误诊断均通过强类型 API / CLI / 未来图形界面完成。

### 1.2 明确的 Non-Goals（v0.1 阶段不做）
* 不要求所有中间节点支持原地随机写回（重打包/同步回源作为显式离线 `Export / Repack` 任务处理）。
* 不在 v0.1 引入重型 LLVM 编译依赖（先固化分层 IR、`KernelIr` 代数化简与图优化器，Cranelift/LLVM JIT 融合作为 Stage 2 可选后端）。
* 不在 v0.1 耦合重型桌面 GUI（先以 TOML 图定义 + CLI + 控制面 API 跑通，未来可无缝对接 ComfyUI 风格前端）。

---

## 2. 总体分层架构与 Workspace 布局

```mermaid
flowchart TB
    subgraph CP["控制面 (Control Plane / Supervisor)"]
        CFG["TOML DSL / 控制 API / 未来可视化 UI"]
        COMP["图校验器与编译器 (DAG 校验 · 能力推导 · Lowering)"]
        LIFE["资源生命周期管理器 (Source 复用 · Sink 装卸 · 自环检测)"]
        DIAG["诊断引擎 (EXPLAIN / TRACE)"]
    end

    subgraph DP["数据面 (Data Plane — Immutable ExecutionPlan Snapshot)"]
        direction LR
        SRC["叶子入口 (LocalDir · MemFS · OpenDAL)"]
        TREE["树与路由层 (Radix Trie · MaybeAsync · Combine · Overlay · Unpack)"]
        BLOB["展平数据计划 (BlobPlan: RangeMap · InPlaceKernel · BlockCodec · Cache)"]
        PROJ["语义投影层 (CaseFold · NameSanitizer · 临时 DirHandle)"]
        SRC --> TREE --> BLOB --> PROJ
    end

    subgraph OUT["出口层 (OS Sinks — 按 BlobPlan 选最优执行器)"]
        WINFSP["WinFsp (Sync Direct + STATUS_PENDING) / Dokany"]
        FUSE["fuse3 / fuser (+ Linux FUSE Passthrough)"]
        PROTO["WebDAV (Async + IOCP/io_uring) / NFSv3 (nfsserve)"]
    end

    CFG --> COMP
    COMP -- "ArcSwap 无锁原子热切换" --> DP
    LIFE -. "生命周期与 Draining 守护" .-> SRC & OUT
    PROJ --> WINFSP & FUSE & PROTO
    DIAG -. "只读探针" .-> COMP & DP
```

### 2.1 Rust Workspace 目录规划
采用 **Rust（Edition 2024）** 实现，核心 crate（`anymount-core`、`anymount-graph`、`anymount-ops`）默认 `#![forbid(unsafe_code)]`，将所有 OS FFI 严格隔离在 `anymount-sources` 与 `anymount-sinks` 边界层内：

```text
AnyMount/
├── docs/
│   └── DESIGN.md                  # 本架构设计文档
├── crates/
│   ├── anymount-core/             # VfsPath、NodeMeta、Capabilities、MaybeAsync、BlobPlan、FsNode/WritableFsNode、VfsError
│   ├── anymount-graph/            # DAG IR、拓扑与能力校验、物理自环检测、Radix Trie 编译与代数优化器
│   ├── anymount-ops/              # 内置算子：Combine、CoW Overlay、Filter、Unpack、XOR/BlockCodec、CaseFold、NameSanitizer、显式 Cache
│   ├── anymount-sources/          # 入口适配：LocalDir (NT/POSIX/IOCP/io_uring)、MemFS、OpenDAL
│   ├── anymount-sinks/            # 出口适配：WinFsp、Dokany、fuse3/fuser、dav-server、nfsserve
│   ├── anymount-daemon/           # 控制面 Supervisor、4 阶段热重载事务、控制 API
│   └── anymount-cli/              # CLI：mount / validate / explain / trace / export
└── Cargo.toml
```

---

## 3. 核心对象模型与 Rust 接口规范

> 本章核心数据结构与 Trait 契约已遵循 `#![forbid(unsafe_code)]`、`Send + Sync` 与 `dyn` 对象安全约束验证通过（Rust 1.99 / Edition 2024）。

### 3.1 强类型规范路径（`VfsPath`）
核心引擎内部**禁止传递裸 `&str` 或 `std::path::Path`**，所有路径必须在 Sink 入口第一时间清洗为 `VfsPath`（内部以 `/` 分隔、无首尾多余 `/`、无 `.` 与 `..`、无 `\0` 字节）：

```rust
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VfsPath {
    /// "" 表示根目录 "/"；非根目录形如 "game/data/a.bin"
    inner: Arc<str>,
}

impl VfsPath {
    /// POSIX / URL / 归档 / TOML 入口：仅以 `/` 为分隔符
    /// 保留单段文件名中的 `\`（ext4/S3 合法字符），留待 Windows NameSanitizer 清洗
    pub fn parse_posix(raw: &str) -> VfsResult<Self>;

    /// Windows 驱动出口（WinFsp / Dokany）：将 `\` 与 `/` 均视为路径分隔符
    pub fn parse_win32(raw: &str) -> VfsResult<Self>;

    pub fn join_segment(&self, segment: &str) -> VfsResult<Self>;
    pub fn parent(&self) -> Option<Self>;
    pub fn file_name(&self) -> Option<&str>;
}
```

### 3.2 统一 `NodeMeta` 与按出口分化的 64 位 Inode 策略

```rust
/// 内部复合唯一键（BranchId 在单份 ExecutionPlan 内唯一，LocalId 由源/封包确定性分配）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeKey {
    pub branch_id: u32,
    pub local_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobFingerprint {
    pub size: Option<u64>,
    pub modified: Option<Timestamp>,
    pub etag_hash: u64,
}

pub enum NodeKind {
    Blob(BlobMeta), // 含 size: Option<u64> 与 fingerprint
    Tree(TreeMeta), // 含 child_count_hint: Option<u64>
}

pub struct NodeMeta {
    pub key: NodeKey,
    pub canonical_name: Arc<str>,  // 无损保留原始精确大小写
    pub kind: NodeKind,
    pub timestamps: Timestamps,    // 内部统一 i64 Unix 秒 + u32 纳秒
    pub capabilities: Capabilities,
    /// 文件自身的只读属性位（如 NTFS FILE_ATTRIBUTE_READONLY），可写卷上可通过 set_basic_attrs 清除；
    /// 区别于 capabilities.mutability == ReadOnly（拓扑不可写）
    pub readonly_attr: bool,
}
```

**为何不在核心层维护全局 `u128 ↔ u64` Inode 映射表？**
* WinFsp（`IndexNumber`）、Dokany（`FileIndex`）、Linux FUSE（`fuse_ino_t`）、NFSv3（`fileid`）均只接受 `u64`（且 FUSE 保留 `0` 无效、`1` 固定为根目录）。
* **Windows WinFsp / Dokany 没有类似 FUSE `FORGET` 的释放回调**——若维护全局无限增长的双向映射表，遍历百万级文件会持续泄漏内存直至 OOM。
* **分化解法**：
  * **Windows / WebDAV 出口**：已打开文件靠 `FileContext` 句柄直接定位，无需反查 `IndexNumber`。`IndexNumber` 直接由 `NodeKey` 经无状态确定性 64 位混合哈希生成（避开 `0` 与 `1`，根固定 `1`），**零内存占用、永不泄漏**。
  * **Linux FUSE 出口**：FUSE 内核严格配对 `lookup(+1)` 与 `forget(-n)`，由 FUSE Sink 独立维护有界活跃表 `u64 ↔ ActiveNode`，内核淘汰 dcache 时自动回收。
  * **NFSv3 出口**：见 §6.3（有界 LRU 无状态 64 字节句柄表 + `NFS3ERR_STALE`）。

### 3.3 静态能力传播系统（`Capabilities`）

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutability {
    ReadOnly, // 整棵子树完全只读
    Partial,  // 混合读写（例如 Combine 下 /game 可写、/raw 与 /cloud 只读）
    Writable, // 整棵子树支持写入
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekMode {
    RandomAccess,
    SequentialOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeMode {
    KnownO1,          // O(1) 直接可知（读元信息或常数公式推导，无需扫描内容）
    UnknownExpensive, // 需消费数据流才能知晓（未建索引的单流 .gz（>4GB时尾部ISIZE回绕）/ 实时转码）
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseSemantics {
    CaseSensitive,
    CaseInsensitive,
}

pub struct Capabilities {
    pub mutability: Mutability,
    pub seek_mode: SeekMode,
    pub size_mode: SizeMode,
    pub case_semantics: CaseSemantics,
}
```

**编译期校验规则**：
* `Mutability`：经过只读算子自动降级为 `ReadOnly`；经过带 `upper` 的 `overlay` 升级为 `Writable`；`combine` 聚合多个分支时，全 `ReadOnly` 则 `ReadOnly`、全 `Writable` 则 `Writable`，否则为 `Partial`。
* `SeekMode`：经过顺序流算子（`CustomBlobOp` 声明 `SequentialOnly`）时降级。接入随机读出口（WinFsp / Dokany / FUSE / NFS）时，校验器报错并提示一键插入 `seek_bridge` 节点。
* `SizeMode`：`UnknownExpensive` 节点接入需要精确文件尺寸的出口前，必须显式配置物化策略（或仅接入支持 `Transfer-Encoding: chunked` 的流式出口如 WebDAV）。

### 3.4 三级字节原语与五态正交 `BlobPlan`

针对不同变换算子的数学性质，字节面收敛为 **3 级核心原语 + 1 个开放扩展口**：

| 级别 | 接口原语 | 语义与不变式 | 典型算子 |
| :--- | :--- | :--- | :--- |
| **Level 0** | `RangeMap { base_offset, logical_len }` | 纯偏移裁剪与长度钳制；多层嵌套可代数合并（零拷贝）。 | 未压缩 `.zip`/`.tar`/`.pak` 条目、`sub_range` |
| **Level 1** | `InPlaceKernel` + 可选 `KernelIr` | **严格逐字节独立不变式**：输出 `byte[i]` 仅依赖输入 `byte[i]` 与 `logical_offset + i`。支持原地修改调用方缓冲与 Stage 2 JIT 循环融合 + SIMD。 | `XOR`、`AES-CTR`、`ChaCha20`、256B 查找表（LUT）、位旋转 |
| **Level 2** | `BlockCodec` | 多对多块/帧映射（含块对齐加密与压缩）；支持**稀疏全零块**（0 I/O）、**跨块读**、以及**整块对齐时零 scratch 拷贝直出**。 | Seekable Zstd、LZ4 分块封包、`AES-CBC`、`AES-XTS`、`AES-GCM` |
| **Extension** | `CustomBlobOp`（含顺序流） | 开放逃生口（MLIR / DataFusion Extension 模式）：统一承载未建索引的顺序流（裸单流 `.gz` / solid `.7z`）、程序化生成、多路容灾与 WASM 黑盒，并支持渐进式 `lower()` 下沉。 | 未索引流、实时转码、`wasm_node`、`script_node` |

#### 核心数据结构：`BlobPlan`（5 态正交展平 IR，无功能重叠）

```rust
/// Level 1 核函数与偏移相位补偿：
/// 当 RangeMap(base) 下推穿过偏移敏感核函数（如 XOR / AES-CTR）时，
/// 必须对核函数叠加 offset_bias += base，确保数学 100% 等价！
#[derive(Clone)]
pub struct BiasedKernel {
    pub kernel: Arc<dyn InPlaceKernel>,
    pub offset_bias: u64,
}

/// 极简字节核 IR（零外部依赖；Stage 1 做常量折叠/LUT合并，Stage 2 直接喂给 Cranelift / LLVM）
#[derive(Debug, Clone)]
pub enum KernelIr {
    XorRepeatingKey { key: Arc<[u8]> },
    AddByte { delta: u8 },
    RotateLeft { bits: u32 },
    LookupTable256 { lut: Arc<[u8; 256]> },
    Sequence(Vec<KernelIr>),
}

/// Level 2 块读取计划项（清晰表达跨块、稀疏零块与目标偏移切片）
#[derive(Debug, Clone, Copy)]
pub struct BlockPlanItem {
    pub block_idx: u64,
    pub physical_span: Option<ReadSpan>, // None = 稀疏全零块，无需上游 I/O
    pub decoded_block_len: usize,
    pub slice_offset: usize,             // 若 == 0 && slice_len == decoded_block_len，可直解进目标 buf！
    pub slice_len: usize,
    pub dst_offset: usize,
}

/// 多源片段表项（1 Blob ← N Blobs：统一分片合并 Chunker、二进制补丁 Patch、文件头注入与稀疏零洞）
#[derive(Clone)]
pub struct ExtentSegment {
    pub logical_start: u64,
    pub len: u64,
    /// None = 稀疏全零洞；Some = 指向对应子区间已对齐的上游 BlobPlan
    pub source: Option<Arc<BlobPlan>>,
}

/// 开放自定义数据算子（同时统一顺序流与任意扩展，避免 BlobPlan 枚举膨胀）
pub trait CustomBlobOp: Send + Sync {
    fn logical_size(&self) -> Option<u64>;
    fn capabilities(&self) -> Capabilities;
    /// 渐进式下沉（Progressive Lowering）：若当前实例可翻译为标准 BlobPlan，
    /// 编译器自动吸收并释放全部跨节点优化与 JIT；返回 None 则作为优化屏障由自身执行
    fn lower(&self) -> Option<BlobPlan> { None }
    /// 若 SeekMode::SequentialOnly，非连续 offset 返回 VfsErrorKind::NotSeekable
    fn read_at(&self, ctx: &IoCtx, offset: u64, sync_buf: &mut [u8]) -> MaybeAsync<VfsResult<ReadOut>>;
}

/// open_read() 返回的展平数据计划（4 态封闭代数原语 + 第 5 态开放扩展口）
#[derive(Clone)]
pub enum BlobPlan {
    /// 0. 纯内存零拷贝
    Memory {
        data: Arc<[u8]>,
        range: RangeMap,
        kernels: KernelChain,
    },
    /// 1. 叶子物理源直通快路径（连续 RangeMap 与 InPlaceKernel 已全部折叠）
    Direct {
        leaf: LeafBlobRef,
        range: RangeMap,
        kernels: KernelChain,
    },
    /// 2. 多源片段表（按 logical_start 有序，支持 O(log K) 二分定位与 subrange 裁剪）
    Extents {
        segments: Arc<[ExtentSegment]>,
        total_len: u64,
        post_kernels: KernelChain,
    },
    /// 3. 块/帧级编解码（upstream 自身为 BlobPlan，支持 AES 加密封包内含 Zstd 压缩块、压缩包套压缩包）
    BlockDecoded {
        upstream: Arc<BlobPlan>,
        codec: Arc<dyn BlockCodec>,
        range: RangeMap,
        post_kernels: KernelChain,
    },
    /// 4. 开放扩展逃生口（未索引顺序流、程序化生成、多路容灾/竞速、WASM 黑盒、运行期脚本自定义算子）
    Custom {
        op: Arc<dyn CustomBlobOp>,
        range: Option<RangeMap>,
        post_kernels: KernelChain,
    },
}
```

**`BlobPlan` 四条强制不变式**：
1. **相位补偿律**：对任意 `BlobPlan` 施加 `subrange(RangeMap { base_offset, logical_len })` 时，在合并 `range`（或裁剪 `Extents` 片段）的同时，必须将当前层所有 `kernels` / `post_kernels` 的 `offset_bias` 加上 `base_offset`（使用 `checked_add` 防溢出）。
2. **渐进式下沉优先**：构造 `BlobPlan::Custom` 时，编译器先尝试调用 `op.lower()`；一旦成功下沉为标准原语，立即触发常规代数化简与算子融合。
3. **内部精确读契约**：底层 OS/网络读可能产生短读（Short Read）；所有内部 `BlockCodec` 与 `Unpack` TOC 解析调用上游 `BlobPlan` 时，必须经由 `read_exact_span` 循环读满 `physical_span.len` 字节，提前遇 EOF 明确报 `CorruptArchive`。
4. **FUSE Passthrough 判定**：当且仅当 `BlobPlan::Direct { leaf: LocalFile(f), range, kernels }` 满足 `kernels.is_empty() && range.base_offset == 0 && range.logical_len == f.physical_len` 时，允许 Linux FUSE 触发内核直通。

### 3.5 `MaybeAsync<T>`、`ReadOut` 与完整 Trait 契约

#### 1. `MaybeAsync<T>`（同步零分配 + 无缝升级异步）与零样板 DX
元数据操作（`lookup` / `list` / `open` / 写操作）统一返回 `MaybeAsync<T>`（内部含 `Ready(T) | Pending(BoxFuture<'static, T>) | Done` 状态机，并直接实现 `Future + Unpin`）：
* 纯本地/内存链路全程命中 `Ready(T)`：**纯栈返回，0 `Box` 堆分配、0 Tokio 调度**；
* 只有真正触达网络/慢速 `OpenDAL` 时才返回 `Pending(fut)`：在异步 Sink（WebDAV / NFS / `fuse3`）中可直接 `.await`；在 WinFsp 中按操作支持度转 `STATUS_PENDING` 或隔离桥接。
* 节点 Trait 统一使用 `&self`（不在热路径支付 `Arc::clone` 原子计数开销）；可能返回 `Pending` 的节点内部持 `Arc<Inner>`，仅在确实升级为 `Pending` 时克隆内部句柄进入 `'static` Future。
* **算子编写人体工程学（DX）**：提供极薄的 **`SyncFsNode` 适配 Trait**（通过 blanket impl 自动零成本包成 `MaybeAsync::ready(...)`），编写纯同步算子完全无需接触 `MaybeAsync`；节点级错误归因（`with_node`）与 `TRACE` 计时由外层图装配包装器统一注入（未开启 trace 时零开销），算子本身只管返回纯净的 `VfsError`。

#### 2. `ReadOut`（消灭 `MutableBlobHandle::read_at` 的生命周期冲突）
若异步可写句柄需返回 `'static` Future，不能借用调用方的 `&mut [u8]`。因此设计双模返回：
```rust
pub enum ReadOut {
    Filled(usize),   // 同步快路径：已零拷贝直写入调用方提供的 sync_buf
    Owned(Vec<u8>),  // 异步路径：由异步任务安全持有并返回（0 unsafe！）
}
```

#### 3. 完备的创建语义（`CreateDisposition`）与属性补丁（`BasicAttrPatch`）
> **Windows `MetaOnly` 派发铁律**：当 Windows 以 `FILE_READ_ATTRIBUTES` 或 `0` 打开文件仅查属性时，Sink 直接调用 `FsNode::lookup`，**绝不调用 `open_read`**（避免打开底层数据句柄或触发解包流），无需额外仪式枚举。

```rust
/// 1:1 精确映射全部 5 种 Windows CreateDisposition 与 POSIX O_CREAT|O_EXCL|O_TRUNC 组合
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateDisposition {
    OpenExisting,     // 存在打开，不存在 -> NotFound
    CreateNew,        // 不存在创建，存在 -> AlreadyExists (O_CREAT | O_EXCL)
    OpenOrCreate,     // 存在打开，不存在创建 (O_CREAT)
    TruncateExisting, // 存在截断为 0，不存在 -> NotFound (O_TRUNC)
    CreateOrTruncate, // 存在截断为 0，不存在创建 (O_CREAT | O_TRUNC)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct BasicAttrPatch {
    pub timestamps: Timestamps,
    pub readonly_attr: Option<bool>, // 覆盖 Windows SetBasicInformation(READONLY) 与 POSIX 只读位修改
}
```

#### 4. 统一核心 Trait：`FsNode` / `WritableFsNode` / `MutableBlobHandle`
```rust
/// 图里所有主数据连线的唯一统一端口 Trait（根既可动态为单 Blob，也可为目录 Tree！）
pub trait FsNode: Send + Sync {
    fn capabilities(&self) -> Capabilities;
    fn lookup(&self, ctx: &IoCtx, path: &VfsPath) -> MaybeAsync<VfsResult<NodeMeta>>;
    fn list(&self, ctx: &IoCtx, path: &VfsPath, req: ListRequest) -> MaybeAsync<VfsResult<DirListing>>;
    fn open_read(&self, ctx: &IoCtx, path: &VfsPath) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>>;
    /// 统一卷容量提示（只读卷可报总容量 + free=0；可写卷透传 Upper 真实剩余空间）
    fn volume_space_hint(&self, ctx: &IoCtx) -> MaybeAsync<Option<VolumeSpace>> {
        MaybeAsync::ready(None)
    }
    fn as_writable(&self) -> Option<&dyn WritableFsNode> { None }
}

pub trait WritableFsNode: Send + Sync {
    /// 返回同时支持 read_at + write_at 的 MutableBlobHandle，彻底解决 O_RDWR 写后读旧长度问题
    fn open_mutable(
        &self, ctx: &IoCtx, path: &VfsPath,
        disposition: CreateDisposition, read_access: bool,
    ) -> MaybeAsync<VfsResult<(NodeMeta, Box<dyn MutableBlobHandle>)>>;

    fn create_dir(&self, ctx: &IoCtx, path: &VfsPath) -> MaybeAsync<VfsResult<NodeMeta>>;
    /// 对应 Windows CanDelete（只校验不删：检查只读属性与合并视图下目录是否为空）
    fn check_deletable(&self, ctx: &IoCtx, path: &VfsPath) -> MaybeAsync<VfsResult<()>>;
    /// 对应 POSIX unlink/rmdir 与 Windows Cleanup(FspCleanupDelete)
    fn delete(&self, ctx: &IoCtx, path: &VfsPath) -> MaybeAsync<VfsResult<()>>;
    fn rename(&self, ctx: &IoCtx, from: &VfsPath, to: &VfsPath, replace_if_exists: bool) -> MaybeAsync<VfsResult<()>>;
    fn set_basic_attrs(&self, ctx: &IoCtx, path: &VfsPath, patch: BasicAttrPatch) -> MaybeAsync<VfsResult<()>>;
}

pub trait MutableBlobHandle: Send + Sync {
    fn read_at(&self, ctx: &IoCtx, offset: u64, sync_buf: &mut [u8]) -> MaybeAsync<VfsResult<ReadOut>>;
    fn write_at(&self, ctx: &IoCtx, offset: u64, data: &[u8]) -> MaybeAsync<VfsResult<usize>>;
    fn set_len(&self, ctx: &IoCtx, new_len: u64) -> MaybeAsync<VfsResult<()>>;
    fn flush(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<()>>;
    fn current_meta(&self, ctx: &IoCtx) -> MaybeAsync<VfsResult<NodeMeta>>;
}
```

---

## 4. 节点全景清单与核心算子契约

### 4.0 节点全景清单（Node Catalog）

> **统一连线模型**：全图所有主数据连线只传递一种统一类型 **`FsNode`**（运行期动态表现为单 `Blob` 或目录 `Tree`）；任意节点天然支持一拖多扇出（`Fork`），无需单独 `Tee` 节点。字节算子与 `unpack` 对单 `Blob` 直接生效、对 `Tree` 按 `match` 自动广播；Sink 收到单 `Blob` 根时自动包一层单文件虚拟根目录。

#### ① 入口节点（Sources：`0 → FsNode`）
| 节点类型 | 读写性 | 核心职责与特性 | 目标版本 |
| :--- | :--- | :--- | :--- |
| `local` | `Writable` | 宿主本地路径源（指向目录即 `Tree`，指向单文件即 `Blob`）；按出口提供原生同步 / IOCP / `io_uring` / FUSE Passthrough | v0.1 |
| `mem_fs` | `Writable` | 纯内存文件系统（空构造即空树，配合 `read_only` 可作只读空根）；零拷贝切片，卸载即焚 | v0.1 |
| `opendal` | 按后端 | 聚合 S3 / WebDAV / SFTP / HTTP / 主流网盘，原生 Async Stream（支持单对象或前缀目录） | v0.2 |

#### ② 结构与路由算子（Structure Operators：`FsNode(×N) → FsNode`）
| 节点类型 | 输入端口 | 读写性影响 | 核心职责 | 目标版本 |
| :--- | :--- | :--- | :--- | :--- |
| `combine` | `KeyedMap<Path, FsNode>` | `ReadOnly / Partial / Writable` | 按路径前缀拼接多路输入（既可挂 `Tree` 作目录，也可挂单 `Blob` 作文件），支持嵌套遮盖与混合读写委派 | v0.1 |
| `overlay` | `layers: Variadic<FsNode>` + 可选 `upper: FsNode` | 无 `upper` 降为 `ReadOnly`；有 `upper` 升为 `Writable` | **统一多层只读合并（原 `union`）与多层 CoW Overlay**：按优先级叠加 N 层 `layers`，若配 `upper`（任意 `WritableFsNode`）则写入落入 `upper` | v0.1 |
| `sub_tree` | `FsNode` | 继承上游 | 截取上游指定子路径（可指向子目录或单个文件）作为新根 | v0.1 |
| `read_only` | `FsNode` | 强制 `ReadOnly` | 显式剥离写入能力 | v0.1 |
| `filter` | `FsNode` | 继承上游 | 按 glob / 正则 / 大小 / 类型过滤目录项（可静态下推） | v0.1 |
| `path_rewrite` | `FsNode` | 降为 `ReadOnly` | 正则路径重命名与虚拟目录重排 | v0.2 |
| `case_fold` / `name_sanitizer` | `FsNode` | 继承上游 | 显式大小写折叠消歧与非法字符转义（亦由 Sink 投影层按需自动挂接） | v0.2 |

#### ③ 维度变换算子（Container Operators：`FsNode → FsNode`）
| 节点类型 | 行为（单 `Blob` / 整 `Tree` 自动广播） | 读写性影响 | 核心职责 | 目标版本 |
| :--- | :--- | :--- | :--- | :--- |
| `unpack` | 单 `Blob` 直接展开为根 `Tree`；`Tree` 按 `match` 将匹配文件原地展开为子 `Tree` | 降为 `ReadOnly` | 封包/归档展开（v0.1 内置 `zip`，后续扩展 `tar`/`7z`/游戏封包与脚本/插件） | v0.1+ |
| `pack` | 输入 `Tree` → 输出单个虚拟 `Blob`（如 `.tar` / `.iso`） | 降为 `ReadOnly` | 反向实时虚拟打包，可直接连进 `xor` / `combine` / `winfsp`（自动包壳） | v0.3 |

#### ④ 字节内容算子（Blob Operators：`FsNode → FsNode`，单 `Blob` 直作用 / `Tree` 按 `match` 广播）
| 节点类型 | 对应字节原语 | `SeekMode` | 核心职责 | 目标版本 |
| :--- | :--- | :--- | :--- | :--- |
| `sub_range` | Level 0 `RangeMap` | `RandomAccess` | 定长去头/截尾切片，零拷贝代数合并 | v0.1 |
| `xor` | Level 1 `InPlaceKernel` | `RandomAccess` | 重复密钥 XOR，提供 `KernelIr` 支持常量折叠与 JIT 融合 | v0.1 |
| `cipher` | Level 1 / Level 2 | `RandomAccess` | `AES-CTR`/`ChaCha20`（原地核）与 `AES-CBC`/`AES-XTS`/`AES-GCM`（块编解码） | v0.2 |
| `decompress` | Level 2 / `Custom` | 分块随机 / Checkpoint 索引随机 / 流式 | Seekable Zstd、LZ4、BGZF 分块随机读；单流 Gzip 支持 `zran`/`rapidgzip` 式 32KB 滑动窗口 Checkpoint 索引升格为 `BlockCodec`（无需全量落盘），未建索引时退回顺序流 | v0.2 |
| `chunker` / `concat` | `BlobPlan::Extents` | `RandomAccess` | 将多路单 `Blob` 或分片按片段表无缝拼成单个逻辑大文件 | v0.2 |
| `binary_patch` | `Extents` / `BlockCodec` | `RandomAccess` | 基于原文件 + 差分补丁实时合成打补丁后的文件视图 | v0.3 |

#### ⑤ 显式缓存与桥接算子（Explicit Cache & Bridge：`FsNode → FsNode`，核心默认不插入）
| 节点类型 | 核心职责 | 目标版本 |
| :--- | :--- | :--- |
| `meta_cache` | 带 TTL 的目录与属性缓存（专治慢网盘/远程源） | v0.2 |
| `block_cache` | 内存或磁盘定长分块读取缓存（专治慢网络/高 CPU 解压） | v0.2 |
| `seek_bridge` | `SeekableDiskCache`，将 `SequentialOnly` 流索引/物化为 `RandomAccess` 供本地挂盘随机读 | v0.2 |

#### ⑥ 运行期用户自定义节点（Runtime Custom Nodes）
| 节点类型 | 层级 | 核心职责与执行方式 | 目标版本 |
| :--- | :--- | :--- | :--- |
| `subgraph` | L1 宏节点 | 打包复用子图并保存为带参模板，构图期内联展开（0 开销） | v0.2 |
| `byte_kernel_dsl` / `path_expr_dsl` | L2 受限表达式 | 运行期动态编写保存逐字节算法或路径规则，直接编译为 `KernelIr` → JIT SIMD | v0.3 |
| `script_node` | L3 嵌入式脚本 | 零工具链编写任意游戏封包解包器/动态路由，冷路径解析 TOC 后直接下沉标准 `BlobPlan` | v0.3 |
| `wasm_node` | L4 沙箱插件 | Wasmtime 跨平台热加载 `.wasm`，通过 `BlobPlan::Custom` 承载重度图灵完备自定义算子 | v0.3 |
| `subprocess_node` | 可选进程隔离 | 托管原生 C/C++ DLL 防崩、降权安全沙箱或 Python/Go/C# 外部进程节点 | v0.3 |

#### ⑦ 出口挂载节点（Sinks：`FsNode → OS / Protocol`，单 `Blob` 根自动包单文件虚拟根目录）
| 节点类型 | 目标平台 | 核心特点 | 目标版本 |
| :--- | :--- | :--- | :--- |
| `winfsp` | Windows | 高性能原生盘符；支持 Sync Direct 快路径与异步 `STATUS_PENDING` | v0.1 |
| `webdav` | 全平台 | 免驱动 HTTP/WebDAV 服务；全异步流式 + IOCP/`io_uring` | v0.1 |
| `dokan` | Windows | Dokany 备选出口（LGPL/MIT 授权友好） | v0.2 |
| `fuse` | Linux / macOS | `fuse3` / `fuser` + Linux 6.9+ 内核 FUSE Passthrough | v0.2 |
| `nfs` | 全平台 | 免驱动本地 NFSv3 服务（`nfsserve`） | v0.2 |

---

### 4.1 `overlay`（多层合并 & CoW Overlay）算子完整契约
`overlay` 接收有序列表 `layers: Vec<Arc<dyn FsNode>>`（从高到低优先级合并）+ 可选可写节点 **`upper: Option<Arc<dyn FsNode>>`（要求 `as_writable().is_some()`**——可以是 `local`、`mem_fs`，也可以是带对称变换或前缀映射的可写节点，**绝不硬编码绑定本地 `std::fs`**）。不配 `upper` 时退化为纯只读多层联合视图（零白化开销）；配置 `upper` 时激活完整 CoW 语义：

1. **可插拔白化存储（`WhiteoutStore`）**：Windows NTFS 不支持 Linux `mknod 0/0` 白化设备文件，统一抽象为同步 `WhiteoutStore` Trait，提供三种后端：
   * `MemoryWhiteout`：零落盘（适合 `upper` 为 `MemFS` 或临时只读会话）；
   * `SidecarJournal`（**持久化默认**）：白化表、不透明目录表与未完成临时文件登记表保存在独立本地状态文件（如 `state_path` 指定或 Daemon 数据目录下，WAL/原子替换防崩溃损坏），**确保 `upper` 目录（如 `ModOverrides`）100% 干净无杂文件**；
   * `OciPrefix`（可选）：纯通过 `upper` 的 `WritableFsNode` 接口读写 OCI 标准 `.wh.<name>` 与 `.wh..wh..opq` 标记文件（适用于任何抽象 `WritableFsNode`，并屏蔽用户态访问 `.wh.*`）。
2. **纯抽象原子 Copy-Up 与并发锁（Cancellation-Safe）**：
   * 使用按规范路径哈希的分段锁（Striped Lock，如 256 桶）序列化同一路径的并发 Copy-Up；
   * 流程完全走 `upper` 的标准 `WritableFsNode` 接口：`open_mutable(".anymount-tmp-<id>", CreateNew)` → 写入 `lower` 数据 → `flush()` → 原子 `rename` 至目标路径 → 清除白化标记；即使中途崩溃或取消也不残留损坏目标文件，启动时按登记表通过 `upper.delete()` 清理未完成临时文件；
   * **截断零拷贝快路径**：当打开方式为 `TruncateExisting` 或 `CreateOrTruncate` 时，**完全跳过读取 `lower`**，直接在 `upper` 创建 0 字节文件。
3. **非空目录删除与防僵尸重建（Opaque Dir）**：
   * `check_deletable` / `delete` 必须检查**合并视图（`Upper ∪ Lower \ Whiteouts`）**下目录是否为空；非空返回 `DirectoryNotEmpty`；
   * 删除曾存在于 `lower` 的目录后记录 `Whiteout(dir)`；后续在同一路径重新 `create_dir(dir)` 时，清除 `Whiteout` 并设置 **`OpaqueDir(dir)`**，防止 `lower` 中原有的旧子文件像僵尸一样重新浮现。
4. **目录重命名策略（`dir_rename_policy`）**：
   * `RejectCrossLayer`（**v0.1 默认**）：纯 `upper` 目录 O(1) 原地重命名；若源目录包含 `lower` 内容，返回 `VfsErrorKind::CrossDevice`（Linux `EXDEV` / Windows `STATUS_NOT_SAME_DEVICE`，OS 与文件管理器会自动平滑回退为带进度的复制+删除，避免盲目深拷贝 50GB 封包卡死系统）；
   * `LogicalRedirect`（v0.2 可选）：在 `WhiteoutStore` 中记录逻辑路径重定向，实现 O(1) 虚拟目录重命名。
5. **与大小写不敏感 `Upper`（如 Windows NTFS）的冲突防御（关键校验！）**：
   * 若 `lower` 为 `CaseSensitive`（如 `.pak` 同时含 `Tex.dds` 与 `tex.dds`），而 `upper` 的 `Capabilities::case_semantics == CaseInsensitive`，在 `case_policy = "disambiguate"` 下同时修改两者会导致后者在 `upper` 上静默覆盖前者！
   * **编译器强制防线**：校验器检测此类组合时拒绝启动或要求显式二选一：① 改用 `case_policy = "shadow"`（推荐，贴合 Windows 游戏 Mod 语义）；② 启用 `upper_case_encoding = true`（对冲突名走编码映射）。
6. **独占写保护（崩溃安全锁）**：图校验器禁止两个 `CoW Overlay` 共用同一个 `upper` 节点；跨进程互斥由持久化 `WhiteoutStore` 的具体宿主实现（如 `SidecarJournal` 在其独立本地状态文件上使用 OS 内核文件锁）完成，进程崩溃时由 OS 内核自动释放，永不死锁——`anymount-core` 与 `CoW Overlay` 本体不耦合宿主 `std::fs`。

### 4.2 `Unpack`（封包 / 归档展开）契约
* **原地目录投影与类型限定**：`match` 规则仅作用于 `NodeKind::Blob`（自动忽略同名真实目录如 `mods.pak/`）；匹配到的 `paks/main.pak` 原地变换为 `Tree`，其内部条目路径为 `paks/main.pak/<inner_path>`，避免多封包直接打平冲突（若需合并多个封包内容，下游显式接 `overlay` 的多 `layers` 即可）。
* **损坏容错（`on_corrupt`）**：支持 `fallback_blob`（**默认**：解析失败退回为普通只读文件，不拖垮整目录枚举，并在 `EXPLAIN` 记录告警）、`error`、`hide`。
* **归档路径安全与合成**：统一清洗反斜杠与多余斜杠，严拒含 `..` 或 `\0` 的 Zip Slip 恶意路径；自动为仅有叶子的归档（如 `a/b/c.dds`）合成隐式中间 `Tree` 节点；归档内重复路径按 `duplicate_entry = "last_wins" | "first_wins" | "error"` 处理（默认 `last_wins`）。
* **零脏缓存鲜度校验与节点内索引预算**：
  * 频繁 `Open → Read → Close` 场景下，为避免每次空窗期瞬间销毁 TOC 导致性能雪崩，`unpack` 节点内置纯内存衍生索引宽限池，由**节点内参数**控制（`toc_budget = "64MB"`、`toc_idle_ttl = "30s"`，支持运行期热改，不持有任何宿主 OS 文件句柄）；
  * 每次复用 TOC 前校验极轻量的上游 `BlobFingerprint`（本地 `stat` 微秒级）；若封包已被外部更新，立即重新解析新 TOC，旧打开的 `FileHandle` 继续安全读旧 `Arc<Toc>` 直到关闭。
  * 同理，`decompress` 节点的增量 Checkpoint 索引（`checkpoint_budget` / `checkpoint_idle_ttl` / `checkpoint_interval`）与 `local` 源的可选物理句柄宽限池（`handle_idle_ttl`，**默认 `"0s"` 不滞留宿主句柄**以免影响 Windows 删父目录或弹出 U 盘，固定盘只读封包源可单独开启如 `"5s"`）均为**节点内参数**；进程级 Daemon 仅留可选的总内存 / 总 fd 安全护栏（防 OOM 与 Linux `EMFILE`）。

### 4.3 `Combine`（多子树挂载表）契约
* **嵌套 / 重叠前缀处理**：支持如 `"/"`、`"/game"`、`"/game/mods"` 的嵌套挂载。路径查找走 Radix Trie 最长前缀匹配；**目录 `list("/game")` 必须将子挂载点 `"mods"` 合并进枚举结果，并遮蔽 `/game` 原分支中可能存在的同名旧文件/目录**（与 Linux `mount` 遮盖语义一致）。
* **虚拟祖先目录**：若仅挂载了 `"/a/b/game"`，自动合成只读虚拟目录 `/`、`/a`、`/a/b`。
* **混合读写委派**：`Combine` 自身实现 `WritableFsNode`——按目标路径路由到所属分支并检查 `branch.as_writable()`；写入只读分支或虚拟祖先目录返回 `ReadOnly`；跨不同子挂载分支的 `rename` 返回 `CrossDevice`。

### 4.4 符号链接安全策略（`SymlinkPolicy`）
为防止 `LocalDir` 或 `.tar`/`.zip` 中的符号链接导致沙箱逃逸或绕过自环检测：
* `Ignore`（归档 `Unpack` 默认：忽略符号链接条目）；
* `FollowConfined`（`LocalDir` 默认：跟随符号链接，但强制 `canonicalize` 验证真实目标位于源根目录之内且不落入任何 Sink 挂载点）；
* `FollowUnrestricted`（显式配置放行，仍强制执行物理自环挂载检测）；
* `Expose`（v0.2 可选：作为独立符号链接类型透传）。

---

## 5. 执行模型多态与两级编译优化

### 5.1 Sans-I/O 算子与路径级 Execution Lowering 矩阵

同一张图里不同分支由编译器按**「出口 × 算子 × 入口」**静态下沉为各自最优执行管线：

| 组合路径（出口 ← 算子 ← 入口） | 编译器 Lowering 后的最优执行器 | 性能与调度特征 |
| :--- | :--- | :--- |
| **`WinFsp` ← `Filter + XOR` ← `LocalDir(NT)`** | **Sync Direct Fast-Path**：同步 `ReadFile` 直读入 WinFsp IRP 缓冲区 + 原地执行融合后的 `InPlaceKernel` | **0 `Box::pin`、0 线程切换、0 中间拷贝、完全绕过 Tokio** |
| **`WinFsp` ← `Combine` ← `LocalDir(NT)`**（无变换） | **Sync Direct NT Passthrough** | 逼近原生 NTFS 吞吐 |
| **`WinFsp` ← `XOR` ← `网盘(Async)`** | **WinFsp 异步 `STATUS_PENDING`**（适用于 **`Read` / `Write` / `ReadDirectory`**）：在回调 TLS 中提取 `Request->Hint` 返回 `STATUS_PENDING` → Tokio 拉取分片 → 同步 `InPlaceKernel` → 写入 IRP Buffer 并调 `FspFileSystemSendResponse` 唤醒内核。<br/>*注：`Open`/`GetFileInfo` 等不支持 `STATUS_PENDING` 的回调通过按源隔离的 Tokio Runtime 同步桥接，防止拖死本地分支。* | **不阻塞 WinFsp 同步驱动线程池，慢网盘与快本地盘互不干扰** |
| **`WebDAV(Async)` ← `XOR` ← `网盘(Async)`** | **End-to-End Async Stream**：全程 Tokio 流式透传，chunk 到达后原地同步跑 `InPlaceKernel` 直接写出 | **0 `spawn_blocking`、极低内存、高并发吞吐** |
| **`WebDAV(Async)` ← `XOR` ← `LocalDir`** | **Completion Proactor（Windows IOCP / Linux `io_uring`）**：由专用完成端口工作线程提交异步文件读并经 `oneshot` 通知 Tokio，不与 Tokio 争抢运行循环 | 真异步磁盘 I/O，无阻塞线程池膨胀 |
| **`Linux FUSE` ← `Combine` ← `LocalDir`**（整文件零变换） | **内核 `FUSE Passthrough`（Linux 6.9+）**：通过 `FUSE_DEV_IOC_BACKING_OPEN` 关联底层 `fd`（`Close` 时配对 `BACKING_CLOSE`）。*受限于特权要求、`max_stack_depth` 与 1:1 整文件约束，不满足时自动无缝降级为常规路径。* | 读写与 `mmap` 完全不进用户态，100% 物理盘带宽 |

### 5.2 Windows 句柄并发契约与 Buffer 所有权双模
1. **Windows 共享标志与锁竞争规避**：
   * 打开 `LocalDir` 源文件必须携带 **`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`**，绝不锁死宿主机上外部编辑器或游戏更新器对原文件的修改/替换！
   * `LocalFileLeaf` 在 Linux/macOS 上可共享只读 `posix_shared_fd`（无锁 `pread`）；但在 **Windows 上绝不跨并发读者复用同一个非 Overlapped 同步 `HANDLE`**（会触发内核 `FO_SYNCHRONOUS_IO` 锁串行化），且 IOCP Proactor 路径必须独立以 **`FILE_FLAG_OVERLAPPED`** 打开句柄。
2. **Buffer 所有权双模契约**：
   * **Sync Fast-Path**：直接借用调用方切片 `&mut [u8]` 原地零拷贝写入；
   * **Completion / Async 路径**（Windows Overlapped IOCP、Linux `io_uring`、异步网络、WinFsp `STATUS_PENDING`）：完成事件返回前内核/异步任务必须独占缓冲所有权（`IoBuf` 池化缓冲或 I/O Manager 托管的 IRP Buffer），卸载时强制进入 `Draining` 等待所有在途完成事件收敛，彻底杜绝取消或提前 Drop 引发的 UAF。

### 5.3 两级编译优化路线
* **Stage 1：图级编译器与代数优化（v0.1 – v0.2）**
  1. **静态路径路由编译**：将多层 `Combine + Filter + PathRewrite + ReadOnly` 静态折叠为扁平 **Radix Trie**；
  2. **代数化简与常量折叠**：多层 `RangeMap` 合并 + `offset_bias` 精确补偿；相邻 `KernelIr::XorRepeatingKey`（当 `lcm <= 4096`）合并为单密钥；相邻 `AddByte`/`RotateLeft`/`LookupTable256` 静态融合为单张 256B 查找表；过滤器下推与公共子表达式消除（CSE）。
* **Stage 2：数据面 JIT 融合与运行期动态节点生态（v0.3+）**
  1. **字节核函数 JIT**：将任意长度的 `KernelIr::Sequence` 与用户运行期编写的 ByteKernel DSL 经轻量 **Cranelift**（毫秒级热编译，适配改图即生效）或可选 **LLVM（ORC JIT）** 编译为单循环 + SIMD（AVX2 / NEON）纯同步核函数；无论外层是 NT 同步、IOCP、`io_uring` 还是 Tokio，全部复用同一份机器码；
  2. **运行期可编写、可保存的四层用户自定义节点体系**（无需重新编译 AnyMount 即可在运行期编写、保存、热重载与分享）：
     * **L1 · Subgraph 宏节点**：将一组已连接节点封装为带参数端口的可复用子节点并保存（TOML/JSON），构图期完全内联展开，0 额外开销；
     * **L2 · ByteKernel / PathExpr DSL**：类似 GPU Shader 的受限纯函数表达式（无副作用、无死循环、可直接保存为纯文本），直接下沉 `KernelIr` → Cranelift/LLVM JIT 生成 GB/s 级 SIMD 机器码并跨节点融合；
     * **L3 · 嵌入式运行期脚本（零工具链，如 Rhai / Lua）**：用于编写任意自定义游戏封包解包器（冷路径解析二进制头部与 TOC）、动态路径规则或轻量程序化生成；**核心杀招**：脚本解析完封包 TOC 后直接产出原生 `BlobPlan`（如 `Direct`/`Extents`/`BlockDecoded` + JIT `Kernel`），**开发零门槛、读 10GB 数据依然跑原生机器码！**
     * **L4 · WebAssembly 插件（Wasmtime JIT）**：当热路径本身需要图灵完备的高性能自定义算法（如私有 LZ 压缩、复杂补丁算法、外部协议）时，以单 `.wasm` 文件跨平台安全沙箱热加载，并通过 `BlobPlan::Custom` 接入。

---

## 6. 跨平台语义投影与 OS 出口边界契约

### 6.1 大小写冲突与非法文件名治理
核心引擎全程无损保留 UTF-8 原始规范名；面向不敏感或字符受限出口时，在投影层应用 **`NFC → Unicode Simple Case Folding`**（ASCII 走单周期快路径，可选对齐 Windows NTFS `$UpCase`）生成每级目录内的 `FoldedKey`：

| 冲突策略 (`CollisionPolicy`) | 行为说明 | 适用场景 |
| :--- | :--- | :--- |
| **`Disambiguate`（只读卷默认）** | 信息无损。保留首个规范名（`Readme.md`），冲突项在**扩展名之前**插入短哈希后缀（`README~a3f1.md`）并维持目录内可逆映射，确保双击扩展名关联不被破坏。 | 通用只读挂载、封包与跨平台归档浏览 |
| **`Shadow`（Windows 可写 Overlay 推荐）** | 仅暴露优先级最高条目，其余遮蔽并在 `EXPLAIN` 标出 `ShadowedByCaseCollision`。 | 游戏 Mod 叠加、避免与 Windows NTFS `Upper` 发生双写覆盖 |
| **`Error` / `Hide`** | 隐藏冲突项并告警，或严格模式下拒绝挂载。 | 审计、强一致同步 |
| **`Passthrough`** | 原样透传，不做折叠。 | Linux FUSE、WebDAV、开启 `CaseSensitiveSearch` 的 WinFsp 卷 |

**`NameSanitizer`（Windows 非法文件名清洗）**：与 `Disambiguate` 共享可逆映射机制，处理：
* 非法字符：`:` `?` `*` `"` `<` `>` `|` `\`（来自 POSIX 源的单段名）；
* 末尾空格与末尾点（如 `"foo. "`）；
* Windows 保留设备名——**含带任意扩展名的形式**（检查去掉第一个 `.` 之前的 stem：`CON`、`CON.txt`、`PRN`、`AUX`、`NUL.png`、`COM1..9`、`LPT1..9` 均须转义）。

**可写挂载下的新建文件约束**：在不敏感卷上新建文件若与已有文件折叠后撞名（如已有 `Readme.md` 欲建 `README.md`），遵循 OS 契约（`CreateNew` 报 `AlreadyExists`，`CreateOrTruncate` 覆盖已有规范名 `Readme.md`），不产生新冲突。

### 6.2 Windows vs Linux 目录 Listing 差异与统一桥接

| 维度 | Windows (`NtQueryDirectoryFile` / WinFsp / Dokany) | Linux (`getdents64` / FUSE `readdir` & `readdirplus`) |
| :--- | :--- | :--- |
| **元数据打包** | 天生附带完整属性（大小、时间戳、属性、`FileIndex`）；Explorer 期望一次枚举拿全。 | `readdir` 仅返 `(name, ino, d_type)`；`readdirplus` 顺带返完整 `attr` 消除 `N+1` 次 IPC。 |
| **游标与排序** | WinFsp 使用**字符串游标 `Marker`**，**强制要求有序返回**（否则漏项或死循环）。 | 使用**整数 `off_t offset`**，不要求排序。 |
| **通配符下推** | `FindFirstFile` 将 `Pattern` 传入内核；且高频以**无通配符精确名（如 `foo.txt`）代替 `stat` 探测**。 | 通配符由 Shell 用户态展开，内核全量枚举。 |
| **判空与控制** | 支持 `SL_RETURN_SINGLE_ENTRY`（仅取第 1 条判空）、`SL_RESTART_SCAN`；非根目录需包含 `.` 与 `..`。 | 按 buffer 填满返回。 |

**统一接口与零常驻缓存实现**：
```rust
pub enum EntryProjection { NameAndKind, FullMeta }
pub enum ListFilterHint { All, ExactName(Arc<str>), Prefix(Arc<str>) }
pub struct ListRequest {
    pub projection: EntryProjection,
    pub filter: ListFilterHint,
    pub limit: Option<usize>, // Windows SL_RETURN_SINGLE_ENTRY -> Some(1)
}
/// 杜绝字段冗余与状态不一致（非法状态不可表示）
pub enum DirEntry {
    Minimal { name: Arc<str>, key: NodeKey, is_dir: bool }, // 响应 NameAndKind
    Full(NodeMeta),                                         // 响应 FullMeta
}
pub enum DirListing {
    Materialized(Vec<DirEntry>),  // 中小目录直接返回
    Stream(Box<dyn DirStream>),   // 超大目录（> 10 万项）按批懒拉取，防内存尖峰
}
```
1. **精确单名短路**：Windows Sink 检测到 `Pattern` 不含 `* ? < > "` 时，自动降级为 `ListFilterHint::ExactName` → 走 O(1) `lookup`，彻底避免遍历大目录；
2. **临时 `DirHandle` 有序快照（零常驻缓存）**：投影层仅在 `OpenDir` 到 `CloseDir` 的毫秒级句柄生命周期内构建并排序当前目录视图（挂载在 `Mutex<DirCursor>` 上），`CloseDir` 时立即 `drop`——既以 O(log N) 二分满足 WinFsp `Marker` 排序分页，又彻底消除常驻目录缓存的脏读问题；需要跨请求缓存慢网盘目录时，由用户显式插入 `[MetaCache]` 节点。

### 6.3 各出口平台必过细节契约
* **WinFsp / Dokany（Windows）**：
  * **卷容量（`VolumeInfo`）**：只读卷上报 `FILE_READ_ONLY_VOLUME` 且 `free_bytes = 0`；`Writable` / `Partial` 卷必须透传可写 `Upper` 的真实可用空间（否则 Explorer 拒绝粘贴文件）；
  * **默认安全描述符（SDDL）**：只读卷默认 `O:BAG:BAD:P(A;;FRFX;;;WD)`，可写卷默认 `O:BAG:BAD:P(A;;FA;;;WD)`，避免 Explorer 报 `ACCESS_DENIED`；
  * **2 阶段删除**：`CanDelete` / `SetDelete` 仅校验并更新句柄上的 `delete_on_close: AtomicBool`（允许关闭前反悔改回 `false`），直到 `Cleanup(FspCleanupDelete)` 才调用 `WritableFsNode::delete`；启用 `SupportsPosixUnlinkRename = true`，完美配合打开句柄 `Arc<BlobPlan>` 保活；
  * **时间戳转换**：`FILETIME`（1601 基准 100ns）与 Unix `Timestamp` 之间做饱和钳制，防止异常归档时间戳溢出 panic。
* **Linux FUSE（`fuse3` / `fuser`）**：
  * 维护严格绑定 `lookup`/`forget` 的有界活跃 Inode 表；
  * 无显式 `MetaCache` 节点时设置极短/零 `entry_timeout` 与 `attr_timeout`，保证本地变更即时可见；有 `MetaCache(ttl)` 时同步透传对应 TTL。
* **WebDAV（`dav-server`）**：
  * `PROPFIND` 默认禁用 `Depth: infinity`（上限 `Depth: 1`），防御递归遍历 DoS；
  * `ETag` 由 `(NodeKey, size, mtime, plan_epoch)` 生成；
  * `RandomAccess + KnownO1` 宣称 `Accept-Ranges: bytes` 支持 206 断点续传；`UnknownExpensive` 自动走 `Transfer-Encoding: chunked`。
* **NFSv3（`nfsserve`）**：
  * 无状态 64 字节 `nfs_fh3` 通过有界 LRU 句柄表编码 `(plan_gen: u32, handle_id: u64)`，淘汰旧句柄返回标准 `NFS3ERR_STALE` 由客户端自动重新 `LOOKUP`；
  * `READDIR` / `READDIRPLUS` 的 8 字节 `cookieverf` 绑定快照版本，变更返 `NFS3ERR_BAD_COOKIE`。

---

## 7. 统一错误模型、控制面生命周期与可观测性

### 7.1 错误结构与四端错误码映射表
所有错误均封装为 `VfsError { kind: VfsErrorKind, node_trace: Vec<Arc<str>>, detail, source }`，沿图冒泡时逐层追加节点 ID，彻底告别笼统的 `EIO`：

| `VfsErrorKind` | WinFsp / Dokany (`NTSTATUS`) | Linux FUSE (`errno`) | WebDAV (`HTTP`) | NFSv3 (`nfsstat3`) |
| :--- | :--- | :--- | :--- | :--- |
| `NotFound` | `STATUS_OBJECT_NAME_NOT_FOUND` | `ENOENT` | `404 Not Found` | `NFS3ERR_NOENT` |
| `AlreadyExists` | `STATUS_OBJECT_NAME_COLLISION` | `EEXIST` | `409 / 412` | `NFS3ERR_EXIST` |
| `NotADirectory` | `STATUS_NOT_A_DIRECTORY` | `ENOTDIR` | `409 Conflict` | `NFS3ERR_NOTDIR` |
| `IsADirectory` | `STATUS_FILE_IS_A_DIRECTORY` | `EISDIR` | `405 Method Not Allowed` | `NFS3ERR_ISDIR` |
| `DirectoryNotEmpty` | `STATUS_DIRECTORY_NOT_EMPTY` | `ENOTEMPTY` | `409 Conflict` | `NFS3ERR_NOTEMPTY` |
| `ReadOnly` | `STATUS_MEDIA_WRITE_PROTECTED` | `EROFS` | `403 Forbidden` | `NFS3ERR_ROFS` |
| `PermissionDenied` | `STATUS_ACCESS_DENIED` | `EACCES` | `403 Forbidden` | `NFS3ERR_ACCES` |
| `CrossDevice` | `STATUS_NOT_SAME_DEVICE` | `EXDEV` | `403 / 502` | `NFS3ERR_XDEV` |
| `InvalidPath` | `STATUS_OBJECT_NAME_INVALID` | `EINVAL` | `400 Bad Request` | `NFS3ERR_INVAL` |
| `NameTooLong` | `STATUS_NAME_TOO_LONG` | `ENAMETOOLONG` | `414 URI Too Long` | `NFS3ERR_NAMETOOLONG` |
| `OutOfSpace` | `STATUS_DISK_FULL` | `ENOSPC` | `507 Insufficient Storage` | `NFS3ERR_NOSPC` |
| `NotSeekable` | `STATUS_NOT_SUPPORTED` | `ESPIPE` | `416 / 501` | `NFS3ERR_NOTSUPP` |
| `CorruptArchive` | `STATUS_FILE_CORRUPT_ERROR` | `EIO` | `500 Internal Error` | `NFS3ERR_IO` |
| `Cancelled` | `STATUS_CANCELLED` | `ECANCELED` | `499 / Close` | `NFS3ERR_IO` |
| `TimedOut` | `STATUS_IO_TIMEOUT` | `ETIMEDOUT` | `504 Gateway Timeout` | `NFS3ERR_JUKEBOX` |
| `BackendUnavailable` | `STATUS_DEVICE_NOT_READY` | `EHOSTUNREACH` / `EIO` | `503 Service Unavailable` | `NFS3ERR_JUKEBOX` |
| `Unsupported` | `STATUS_NOT_IMPLEMENTED` | `ENOSYS` / `EOPNOTSUPP` | `501 Not Implemented` | `NFS3ERR_NOTSUPP` |
| `Io` | `STATUS_UNEXPECTED_IO_ERROR` | `EIO` | `500 Internal Error` | `NFS3ERR_IO` |

### 7.2 控制面四阶段热重载事务
每个 Source 与 Sink 拥有独立状态机：`Stopped → Starting → Active → Degraded → Draining → Unmounted`。配置变更时执行原子事务：
1. **Parse & Validate**：DAG 无环检查、能力契约检查、Overlay `Upper` 独占检查、`CaseSemantics` 冲突检查、**物理路径自环检查（`canonicalize` 解析全部 `LocalDir` 源路径与所有活跃/待挂载 Sink 路径，含 Symlink/Junction 与 Windows 盘符映射，阻断一切祖先/后代包含环路）**；
2. **Compile & Reuse**：后台编译新 `ExecutionPlan`，复用配置未变的 `Source` 实例与连接池；
3. **Diff & Apply**：
   * 仅图变化、Sink 端点未变 → `ArcSwap::store` **零停机原子切换**（已打开 `FileHandle` 持旧 `Arc<BlobPlan>` 安全读完直至关闭）+ 通知 OS 刷新缓存；
   * Sink 端点配置变更或被移除 → 进入 `Draining`（拒绝新请求、触发 `CancelToken`、等待在途 `STATUS_PENDING` / IOCP / `io_uring` 完成收敛）→ 安全卸载 → 按需重挂；
4. **Zero-Impact Rollback**：任意前置校验或编译失败，旧图与在途盘符丝毫不受影响。

### 7.3 可观测性与工程基建（Logging / Metrics / Panic 防护）
1. **结构化日志与运行期热调级（`tracing`）**：
   * 统一基于 `tracing` + `tracing-subscriber`：每个请求在 Sink 入口建立 `Span(req_id, sink, path)`，向下游自动关联 `node_id`；
   * 双输出：`anymount run` 终端彩色可读日志，`anymount daemon` 轮转 JSON/文本日志文件（`tracing-appender`）；
   * 支持 `tracing_subscriber::reload`：**无需卸载盘符即可在线动态调整日志过滤规则**（如 `anymount log-level debug --node=unpacked_pak`）。
2. **`EXPLAIN` & `TRACE` 与轻量化指标**：
   * `anymount explain <sink> <virtual_path>`：打印命中的 Radix Trie 路由分支、编译后的 `BlobPlan` 形态、合并后的 `RangeMap` 与 `KernelChain`、推导出的 `Capabilities`、执行 Lowering 模式与大小写告警；
   * `anymount trace <sink> [glob]`：订阅内部 `tracing` 事件流实时展示逐节点耗时分布，并复用为未来前端节点高亮的数据源；
   * 每个 Source / Node / Sink 内置轻量原子计数器（`ops_total`、`bytes_read`、`errors_total`、`inflight`），供 `anymount status` 实时巡检。
3. **FFI 边界崩溃防护与信号收尾**：
   * 所有跨 C FFI 回调入口（WinFsp / Dokany / FUSE）强制包裹 `std::panic::catch_unwind`，杜绝 Rust panic 穿透 C 边界引发 UB 或宿主机挂载异常，捕获后记录完整 Backtrace 并转为 `VfsErrorKind::Io`；
   * 注册信号处理器（`SIGINT` / `SIGTERM` / Windows Ctrl Handler）：首次触发优雅 `Draining` 卸载，二次触发强制兜底退出，防卡死网盘阻断进程退出。

### 7.4 CLI / Daemon 运行模型、UAC 与可选子进程节点隔离
1. **单二进制双运行模式**：
   * `anymount run graph.toml`：前台直接运行完整引擎 + 挂盘 + 暴露本地控制端点（便于调试与脚本使用，同时允许另一终端执行 `explain` / `trace` / `reload`）；
   * `anymount daemon`：常驻后台服务，CLI 作为轻量客户端通过 **OS 本地 IPC**（Windows **Named Pipe** + 仅限当前用户 ACL；Linux **Unix Domain Socket** `0600`）交互，防恶意浏览器网页横向操控；未来给 Web UI 开放 localhost HTTP/WS 时强制校验随机 Bearer Token 与 `Origin` 白名单。
2. **Windows UAC 与会话可见性**：
   * Windows 驱动器盘符按登录会话/UAC 令牌隔离；WinFsp 挂载盘符**无需管理员权限**，桌面场景默认以**当前普通用户身份运行 Daemon**，避免 Explorer 看不见盘符；若需跨 UAC 全局可见，通过 WinFsp 官方 `WinFsp.Launcher` 托管。
   * 强杀恢复：Linux FUSE 启动前探测僵尸挂载点并提示/清理；配置支持 `${env:VAR_NAME}` 环境变量插值与相对 `graph.toml` 路径，方便安全分享。
3. **可选子进程节点隔离（Out-of-Process Worker Node，v0.3 扩展）**：
   * 默认节点在主进程内运行以保证零拷贝极致性能（纯计算第三方扩展优先走 **WASM / Wasmtime 沙箱**）；
   * 针对**原生闭源 C/C++ DLL 解包库（防 Segfault 拖垮主进程）**、**需降权沙箱隔离的不可信解析器（Windows Restricted Token + Job Object `KILL_ON_JOB_CLOSE` / Linux `PR_SET_PDEATHSIG` + seccomp）**、或 **Python/Go/C# 外部语言节点**，通过 `Out-of-Process Proxy Node` 托管为受控子进程（Named Pipe/Unix Socket 传元数据 + 共享内存传大块）；
   * **热路径绕过优势**：若外部子进程解包器解析完 TOC 后直接返回标准 `BlobPlan`（如 `Direct { leaf, offset, len }`），热路径读数据仍由主进程本地零拷贝直读，完全免去子进程 IPC 往返。

### 7.5 面向可视化节点图 GUI 与日常使用的人体工程学契约
为保证 CLI 配置手写爽快、调试零摩擦，且未来接入 ComfyUI 风格前端（Web / Tauri / egui）无需重构内核或配置格式，控制面提前确立以下契约：
1. **统一 `[nodes.*]` 命名空间与人类可读单位**：入口源（`local`/`mem_fs`/`opendal`）与变换算子同属 `[nodes.<id>]`（引用直接写 `"game_base"` 而非 `"sources.game_base"`），与 GUI 画布节点模型 1:1 同构；容量与时间参数统一支持人类可读单位（`"64MB"`、`"30s"`、`"500ms"`）。
2. **`match` 规则与桌面噪声过滤**：`match` 同时支持单字符串或有序正/反向数组（如 `["**/*.bin", "!**/config.bin"]`）与可选大小写忽略（`match_case = false`，避免 Windows 游戏里的 `MAIN.PAK` 漏匹配）；`filter` 内置可选 `preset = "ignore_os_junk"` 拦截 `desktop.ini` / `Thumbs.db` / `.DS_Store` 防慢网盘 404 风暴。
3. **开发调试利器（`--watch` / 离线预览 / 灵活挂载点）**：
   * `anymount run graph.toml --watch`：监听图文件及关联脚本变更，保存即触发 4 阶段热重载；
   * `anymount ls <graph|sink> /path`：无需安装 WinFsp/FUSE 驱动即可离线预览虚拟目录树与节点推导结果；
   * WinFsp 支持 `mountpoint = "auto"`（自动分配空闲盘符）、**挂载到 NTFS 空目录**（突破 26 盘符限制）以及自定义 `volume_label`。
4. **GUI-Ready 扩展契约**：
   * **语义图与画布布局分离**：画布坐标 `(x, y)`、折叠态、分组框与注释全放可选 `[ui]` 段，引擎完全忽略，CLI 与 GUI 无损共享同一文件；
   * **节点自描述反射（`NodeDescriptor`）**：下发所有内置与运行期自定义节点（`subgraph`/`dsl`/`script`/`wasm`）的分类、动态端口（`Single`/`Variadic`/`KeyedMap`）及参数 JSON Schema，**前端零硬编码表单**；
   * **草稿态（Draft）与定位式实时诊断**：区分保存草稿与编译部署（Apply），校验器返回绑定 `(node_id, port_name)` 的结构化错误/告警与一键修复建议（QuickFix）。

---

## 8. 声明式图配置原型（TOML DSL 示例）

```toml
version = 1

# === 1. 节点图定义（入口与变换算子统一位于 [nodes.*]，与 GUI 画布 1:1 同构）===
[nodes.game_base]
type = "local"
path = "D:/Games/SampleGame"
symlink_policy = "follow_confined"
handle_idle_ttl = "5s"             # 固定盘只读游戏源按需启用短句柄复用（默认 "0s"）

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
format = "zip"                     # 未来可扩展 ue_pak / script / wasm 插件
input = "game_base"
match = "**/*.pak"
match_case = false                 # 同时匹配 .pak 与 .PAK
on_corrupt = "fallback_blob"       # fallback_blob | error | hide
duplicate_entry = "last_wins"
toc_budget = "64MB"                # 节点内衍生索引预算与宽限 TTL（可运行期热改）
toc_idle_ttl = "30s"

[nodes.decrypted]
type = "xor"
input = "unpacked_pak"
key_hex = "DEADBEEF"
match = ["**/*.pak/data/**/*.bin", "!**/plain.bin"] # 支持包含 + 排除规则

[nodes.game_writable]
type = "overlay"
layers = ["decrypted"]             # 支持 N 层只读叠加；不配 upper 即纯只读联合视图
upper = "mod_upper"
whiteout_store = "sidecar_journal" # sidecar_journal | oci_prefix | memory
dir_rename_policy = "reject_cross_layer"

[nodes.cloud_cached]
type = "meta_cache"                # 显式缓存算子节点（核心默认零隐式缓存！）
input = "cloud_assets"
ttl = "30s"

[nodes.combined_root]
type = "combine"                   # 自动推导 Mutability::Partial（/game 可写，其余只读）
[nodes.combined_root.mounts]
"/game"  = "game_writable"
"/raw"   = "game_base"             # 分叉(Fork)：同时保留原始未解包文件视图
"/cloud" = "cloud_cached"

# === 2. 出口挂载插槽 (Sinks / Endpoints) ===
[sinks.win_drive]
type = "winfsp"
root = "combined_root"
mountpoint = "auto"                # 支持 "X:" / "auto" / NTFS 目录挂载 "C:/Mounts/Game"
volume_label = "SampleGame VFS"
case_policy = "shadow"             # 配合 Windows NTFS 可写 Overlay，规避双写大小写冲突
name_sanitizer = true

[sinks.local_dav]
type = "webdav"
root = "combined_root"             # 多出口共享同一编译计划
listen = "127.0.0.1:8080"
max_propfind_depth = 1

# === 3. 可选进程级安全护栏（仅防整个进程 OOM / 撞破 OS ulimit，不替代节点内参数）===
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
| **v0.1（骨架 + 端到端 MVP）** | 跑通“配置 → 校验编译 → 双出口挂载” | 初始化 Rust Workspace；实现 `anymount-core`（`VfsPath`、`MaybeAsync`、`BlobPlan`、`FsNode`/`WritableFsNode`/`MutableBlobHandle`、`VfsError`）；算子：`local`、`mem_fs`、`combine`、`read_only`、`filter`、`sub_range`、`xor`、`unpack(zip)`、`overlay`（`SidecarJournal`）；出口：**WebDAV** + **WinFsp**（含同步 Fast-Path、单 `Blob` 自动包壳、`ExactName` 短路、2 阶段删除）；`run` / `validate` / `explain` CLI 与 `tracing` 日志基建。 |
| **v0.2（优化器 + 跨平台全栈）** | 极致路由性能与多平台完备 | 静态 Radix Trie 路由编译、`KernelIr` 常量/LUT 折叠、物理自环检测、4 阶段热重载事务（`ArcSwap` + `Draining`）；显式 `MetaCache`/`BlockCache`/`SeekableDiskCache` 算子；补齐 `CaseFold` + `NameSanitizer`、WinFsp `STATUS_PENDING`、IOCP/`io_uring` Proactor、**Dokany** / **fuse3 (+ Passthrough)** / **OpenDAL** / **NFSv3 (`nfsserve`)**。 |
| **v0.3（JIT 融合 + 插件与 UI）** | 极致数据面融合与生态开放 | **Wasmtime** 插件沙箱（社区游戏封包与自定义加解密）；`KernelIr` **Cranelift / 可选 LLVM JIT** 循环融合 + SIMD；控制面 HTTP/WebSocket API，对接 ComfyUI 风格节点图前端。 |
