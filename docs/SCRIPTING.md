# AnyMount Scripting Guide (`unpack_script`)

`unpack_script` 是 AnyMount 的 **QuickBMS 模型冷路径沙箱脚本解包器**（基于 [Rhai](https://rhai.rs/)）。

核心设计原则：**冷路径脚本解析目录，热路径原生零拷贝读取**。
- 当 OS / WebDAV / Commander 首次展开匹配的归档文件时，AnyMount 在后台线程（`blocking::unblock`）运行一次沙箱 Rhai 脚本解析二进制头与 TOC（目录表），结果缓存在有界 `moka` TOC 池中（按 `(BlobFingerprint, script_hash, duplicate_entry)` 键控）。
- 脚本输出的不是解压后的文件内容，而是轻量级的原生 **`BlobPlan` 读取配方**（零拷贝切片、SIMD 重复键 XOR、带稀疏 Seek 跳点的 DEFLATE/Zlib 流、稀疏空洞或多段 `ExtentTable`）。
- 后续所有 `ReadFile` / HTTP `GET` 热路径 **100% 走原生 Rust 管道，不执行任何脚本解释器代码**。

---

## 1. TOML 节点配置与 Preset 机制

脚本既可以通过 **`unpack_script`** 节点独立使用（支持 `preset` / `script` / `script_file` 三选一），也可以作为 **Preset** 直接在融合解包节点 **`unpack`** 的 `formats = [...]` 中显式勾选，从而与 `zip` / `7z` / `rar` 共享同一个 `ArchivePool` 并支持任意顺序递归嵌套（例如 `backup.7z/Sounds/sample_bgm.acb/sample_bgm.hca`）。

### 方式 A：在 `unpack` 节点里混合启用脚本 Preset（推荐用于可复用格式）

```toml
[nodes.unpacked]
type = "unpack"
input = "src"
# 省略 formats 时只启用内置通用归档 (zip/7z/rar)，不误伤游戏后缀；
# 显式列出即可混合内置格式与脚本 Preset：
formats = ["zip", "7z", "cri_acb"]
```

### 方式 B：独立 `unpack_script` 节点（支持 Preset、内联脚本或外部文件）

```toml
version = 1

[nodes.src]
type = "local"
path = "."
writable = false

[nodes.audio]
type = "unpack_script"
input = "src"
# preset / script / script_file 三选一（严格互斥）
preset = "cri_acb"
# 使用 preset 时 suffix 可省略（自动采用 preset 声明的 @suffix）
# suffix = ".acb"
# suffixes = [".acb", ".awb"]
# detect = "suffix"          # 或 "magic"（需要 preset 或脚本顶部声明 //! @magic）
# recursive = true
# match_case = false
# toc_budget = "256 MiB"
# decode_budget = "128 MiB"
# max_ops = 5000000
# duplicate_entry = "last_wins"
```

### 内置 Preset 与用户自定义 Preset（`<home>/scripts/*.rhai`）

AnyMount 会自动加载两层 Preset：
1. **内置 Preset**：
   - `cri_afs2`（`.awb`，`@magic "AFS2"`）：零拷贝解包 CRIWARE `AFS2` 容器为 `.hca`/`.adx`；
   - `cri_acb`（`.acb`，`@magic "@UTF"`）：解析 CRI `@UTF` Cue 表，自动联合内嵌 `AwbFile` 与同目录伴生 `.awb`（`open_ext(".awb")`），按真实曲名/语音名零拷贝展开全部音轨。
2. **用户自定义 Preset**：把 `.rhai` 放到 `<home>/scripts/<id>.rhai`（与 `<home>/graphs/*.toml` 平级，兼容 Portable / `--home` / `ANYMOUNT_HOME` / `%APPDATA%`；同名可覆盖内置 Preset）。手动写入该目录的文件会在 daemon 启动和离线 CLI 命令运行时自动加载；通过 WebUI 的 **Save as Preset** 或 `PUT /api/v1/scripts/<id>` 保存时，daemon 会立即热重载，无需重启。

Preset 顶部支持用 `//!` 注释声明元数据头：

```rhai
//! @id my_pak
//! @name My Game Pack
//! @suffix .pak, .dat
//! @magic "MPAK"
//! @magic 0x4D50414B
//! @description Unpack custom MPAK binary containers.
```

- `@magic` 同时支持带转义的字符串（如 `"AFS2"`、`"UnityFS\0"`、`"\x80\x00"`）与十六进制字节（`0x...` 或 `hex:...`）。
- `@id` 只允许小写字母、数字、`_` 和 `-`（不可与 `zip`/`7z`/`rar`/`script` 重名）；省略时默认取文件名（不含 `.rhai`）。

### 参数说明

| 参数 | 类型 | 必填 | 默认值 | 说明 |
| :--- | :--- | :---: | :--- | :--- |
| `input` | `string` | 是 | — | 上游节点 ID |
| `preset` | `string` | 三选一 | — | 内置或 `<home>/scripts/*.rhai` Preset ID |
| `script` | `string` | 三选一 | — | 内联 Rhai 脚本文本 |
| `script_file` | `string` | 三选一 | — | 外部 `.rhai` 脚本路径 |
| `suffix` | `string` | 视情况 | 来自 preset | 单个目标后缀（如 `".awb"`）；使用含 `@suffix` 的 preset/脚本头或 `detect = "magic"` 时可省 |
| `suffixes` | `string_list` | 否 | — | 多后缀列表（与 `suffix` 互斥） |
| `detect` | `enum` | 否 | `"suffix"` | `"suffix"` 或 `"magic"`（需 preset 或 `//! @magic` 头） |
| `recursive` | `bool` | 否 | `true` | 是否递归展开嵌套归档 |
| `match_case` | `bool` | 否 | `false` | 后缀匹配是否区分大小写 |
| `toc_budget` | `byte_size` | 否 | `"256 MiB"` | 共享 TOC 缓存池容量上限 |
| `decode_budget` | `byte_size` | 否 | `"128 MiB"` | 共享解码/DEFLATE Seek 跳点缓存容量上限 |
| `max_ops` | `integer` | 否 | `5000000` | 单次解析允许的最大 Rhai VM 操作步数（下限 `1000`，防死循环） |
| `duplicate_entry` | `enum` | 否 | `"last_wins"` | 重名条目冲突策略：`"last_wins"` / `"first_wins"` / `"error"` |

### 常见图组合技巧

- **只对特定子目录生效**：用 `sub_tree` 切出目标子目录，挂 `unpack_script`，再用 `combine` 按最长前缀覆盖挂回原目录路径：
  ```toml
  [nodes.sounds_dir]
  type = "sub_tree"
  input = "src"
  prefix = "/Data/StreamingAssets/Sounds"

  [nodes.sounds_unpacked]
  type = "unpack_script"
  input = "sounds_dir"
  preset = "cri_afs2"        # 或指定 script_file = "scripts/my_format.rhai" + suffix = ".pak"

  [nodes.merged]
  type = "combine"
  [nodes.merged.mounts]
  "/" = "src"
  "/Data/StreamingAssets/Sounds" = "sounds_unpacked"
  ```
- **同时保留原始文件与解包结果**：`unpack_script` 默认把匹配的归档文件原地投影成同名目录；若需同时保留原文件，可通过 `combine` 把原始 `src` 挂到 `/raw`、把 `unpack_script` 挂到 `/unpacked`。

---

## 2. 内置作用域变量（Scope）

脚本启动时自动注入以下变量：

| 变量名 | 类型 | 可变性 | 说明 |
| :--- | :--- | :---: | :--- |
| `r` | `BinaryReader` | 可变 | 指向当前归档文件的二进制读取游标（初始 `pos = 0`，小端 LE） |
| `archive_name` | `String` | 只读常量 | 当前归档文件名（不含父路径，如 `"sample_bgm.acb"`） |
| `archive_stem` | `String` | 只读常量 | 去掉扩展名后的文件名主干（如 `"sample_bgm"`） |
| `archive_size` | `i64` | 只读常量 | 当前归档文件总字节数 |

---

## 3. 内置 API 参考

> Rhai 中整数类型统一为 64 位有符号整数 `i64`；字节数组类型为 `Blob`（底层 `Vec<u8>`，支持 `blob.len()`、`blob[i]` 索引返回 `u8` 字节整数等 Rhai 原生 `Blob` 操作）。

### 3.1 `BinaryReader` 游标与字节序

`BinaryReader` 同时用于主归档 `r` 和 `mem_reader(blob)` 创建的内存流（QuickBMS `MEMORY_FILE`）。

| 方法 | 返回值 | 说明 |
| :--- | :--- | :--- |
| `r.len()` | `i64` | 流总字节数 |
| `r.pos()` | `i64` | 当前游标偏移 |
| `r.remaining()` | `i64` | 剩余可读字节数（`len - pos`） |
| `r.eof()` | `bool` | 是否已达或超过末尾（`pos >= len`） |
| `r.set_big_endian(be)` | `()` | 设置默认字节序（`true` 为大端 BE，`false` 为小端 LE；默认 `false`） |
| `r.seek(off)` | `()` | 跳转到绝对偏移 `off`（`0 <= off <= len`，越界报错） |
| `r.seek_end(back)` | `()` | 跳转到距末尾 `back` 字节处（`len - back`） |
| `r.skip(delta)` | `()` | 相对当前偏移移动 `delta` 字节（可正可负，越界报错） |
| `r.align(boundary)` | `()` | 将 `pos` 向上对齐到 `boundary`（必须 `> 0`）的整数倍 |

### 3.2 整数读取（读取并前移 `pos`）

| 方法 | 说明 |
| :--- | :--- |
| `r.u8()` / `r.i8()` | 1 字节无符号 (`0..=255`) / 有符号 (`-128..=127`) 整数 |
| `r.u16_le()` / `r.u16_be()` / `r.u16()` | 2 字节无符号整数（小端 / 大端 / 按当前 `set_big_endian`） |
| `r.i16_le()` / `r.i16_be()` | 2 字节有符号整数（小端 / 大端） |
| `r.u32_le()` / `r.u32_be()` / `r.u32()` | 4 字节无符号整数（小端 / 大端 / 按当前字节序） |
| `r.i32_le()` / `r.i32_be()` / `r.i32()` | 4 字节有符号整数（小端 / 大端 / 按当前字节序） |
| `r.u64_le()` / `r.u64_be()` / `r.u64()` | 8 字节无符号整数（超出 `i64::MAX` 会报错） |

### 3.3 字节、魔数校验、搜索与字符串

| 方法 | 返回值 | 说明 |
| :--- | :--- | :--- |
| `r.bytes(n)` | `Blob` | 从当前 `pos` 读取 `n` 字节并前移游标（单次上限 64 MiB） |
| `r.bytes_at(off, n)` | `Blob` | 从绝对偏移 `off` 读取 `n` 字节，**不移动 `pos`** |
| `r.assert_magic(s)` | `()` | 读取 `s.len()` 字节并与 UTF-8 字符串 `s` 比对，不匹配则报错 |
| `r.assert_magic_bytes(blob)` | `()` | 读取 `blob.len()` 字节并逐字节比对，不匹配则报错 |
| `r.find(pat)` | `i64` | 从当前 `pos` 起搜索字节串 `pat`，返回首个绝对偏移或 `-1`，**不移动 `pos`** |
| `r.find_bytes(blob)` | `i64` | 同上，按原始字节 `Blob` 搜索 |
| `r.string(n)` | `String` | 读取定长 `n` 字节，截断首个 `0x00` 及其后缀，按 UTF-8（lossy）解码 |
| `r.string(n, enc)` | `String` | 同上，但按指定编码 `enc` 解码 |
| `r.cstring()` | `String` | 读取以 `0x00` 结尾的字符串（不含 NUL，单次安全上限 64 KiB），按 UTF-8 解码 |
| `r.cstring(enc)` | `String` | 同上，但按指定编码 `enc` 解码 |

### 3.4 同目录伴生文件（Sibling Companion Files）

支持类似 QuickBMS `open FDSE` 的双文件/分卷封包访问（如 `.acb` + `.awb`、`.idx` + `.pak`、`.toc` + `.dat`），且同时兼容顶层目录与嵌套归档内同目录（如 `game.7z/Sounds/sample_bgm.acb` 读取同包内的 `sample_bgm.awb`）：

| 函数 / 方法 | 返回值 | 说明 |
| :--- | :--- | :--- |
| `open_sibling(filename)` | `BinaryReader` \| `()` | 只读打开同目录下的伴生文件；不存在或为目录时返回 `()`；严格拒绝 `..`、`/`、`\` 越界路径 |
| `open_ext(".awb")` | `BinaryReader` \| `()` | 将 `archive_name` 的扩展名替换为指定后缀后调用 `open_sibling`（如 `sample_bgm.acb` → `sample_bgm.awb`） |
| `rd.slice(offset, len)` | `Plan` | 构造绑定到 **该 `BinaryReader` 所属数据源** 的零拷贝切片 `Plan`（主文件 `r` 与伴生文件 `awb` 为文件范围切片；`mem_reader` 零拷贝切分其 `Bytes` 内存缓冲区为 `PlanKind::Memory`） |

> **自动缓存失效**：脚本在解析 TOC 期间查询过的伴生文件（包括返回 `()` 的负查询）都会被记录为 `SiblingDep`。下次命中 TOC 缓存前会做一次轻量元数据指纹校验，只要伴生文件被新增、修改或删除就会自动重新解析 TOC。

### 3.5 内存流、冷路径编解码与字符集检测

这些函数只在冷路径解析加密/压缩 TOC 时使用：

| 函数 | 返回值 | 说明 |
| :--- | :--- | :--- |
| `mem_reader(blob)` | `BinaryReader` | 将 `Blob` 包装成独立的内存流游标（QuickBMS `MEMORY_FILE` 等价物） |
| `from_hex(s)` | `Blob` | 解析十六进制字符串（忽略空白，允许 `0x`/`0X` 前缀） |
| `to_blob(s)` | `Blob` | 将 UTF-8 字符串转为 `Blob` |
| `crc32(blob)` | `i64` | 计算 IEEE CRC-32 校验值 |
| `xor_bytes(blob, key_hex)` | `Blob` | 用十六进制重复密钥对 `Blob` 做 XOR（返回新 `Blob`） |
| `xor_bytes_raw(blob, key_blob)` | `Blob` | 用原始字节 `Blob` 密钥对 `Blob` 做 XOR |
| `inflate_bytes(blob)` | `Blob` | 解压 raw DEFLATE 数据（解压上限 64 MiB） |
| `zlib_bytes(blob)` | `Blob` | 解压 Zlib（RFC 1950）数据（解压上限 64 MiB） |
| `decode_bytes(blob, enc)` | `String` | 截断首个 `0x00` 后按编码 `enc` 解码为字符串 |
| `detect_encoding(samples)` | `String` | 传入 `Array<Blob>` 原始文件名样本，执行 `0x5C` 安全的跨语种检测，返回标准编码名 |

**支持的编码名（大小写及 `-`/`_`/空格不敏感）**：
- `utf-8`（`65001`）
- `gbk`（`gb2312`, `gb18030`, `cp936`, `936`）
- `cp932`（`shift_jis`, `sjis`, `932`, `mskanji`, `windows-31j`）
- `big5`（`big5hkscs`, `cp950`, `950`）
- `cp949`（`euc-kr`, `uhc`, `949`）
- `euc-jp`
- `cp1250`..`cp1258`（`windows-1250`..`windows-1258`, `latin1`, `iso-8859-1` 等）
- `windows-874`（`cp874`, `tis-620`）、`koi8-r`、`cp866`、`cp850`、`cp437`、`macintosh`（`macroman`）

### 3.6 可组合热路径 `Plan` 构造器

当文件需要组合多层变换（例如“先 XOR 解密再 DEFLATE 解压”，或“合成文件头 + 零拷贝原数据 + 稀疏空洞”）时，使用 `Plan` 构造器并在最后调用 `emit(path, plan)`。

| 函数 / 方法 | 返回值 | 说明 |
| :--- | :--- | :--- |
| `plan_slice(offset, len)` | `Plan` | 指向当前归档 `[offset .. offset + len)` 的零拷贝切片 |
| `plan_sparse(len)` | `Plan` | `len` 字节全零稀疏区间（零内存、零磁盘 I/O） |
| `plan_memory(blob)` | `Plan` | 常驻内存的字节数据（适合小合成文件或伪造文件头） |
| `plan_deflate(off, zsize, size)` | `Plan` | 切片 `[off .. off + zsize)` 的 raw DEFLATE 流（展开后长度 `size`，自动接入稀疏 Seek 跳点池） |
| `plan_zlib(off, zsize, size)` | `Plan` | 切片 `[off .. off + zsize)` 的 Zlib 流（展开后长度 `size`） |
| `plan_extents(items)` | `Plan` | 将 `Array<Plan>` 顺序拼接成一个连续虚拟文件（零拷贝 `ExtentTable`） |
| `plan.xor_hex(key_hex)` | `Plan` | 给已有 `Plan` 叠加 SIMD 重复键 XOR（十六进制密钥） |
| `plan.xor_bytes(key_blob)` | `Plan` | 给已有 `Plan` 叠加 SIMD 重复键 XOR（原始字节密钥） |
| `plan.deflate(size)` | `Plan` | 将已有 `Plan` 的输出作为 raw DEFLATE 密流实时解压为长度 `size` |
| `plan.zlib(size)` | `Plan` | 将已有 `Plan` 的输出作为 Zlib 密流实时解压为长度 `size` |

> **变换顺序**：链式调用按**读取时的数据流顺序**执行。例如 `plan_slice(off, z).xor_hex("CAFE").deflate(size)` 表示：先读切片 → 用 `0xCAFE` XOR 解密 → 再 raw-DEFLATE 解压成最终明文。

### 3.7 条目发射函数（Emit）

| 函数 | 说明 |
| :--- | :--- |
| `emit(path, plan)` | 发射任意组合后的 `Plan` 为虚拟文件 |
| `emit_dir(path)` | 显式发射空目录（普通文件的父目录会自动隐式创建，无需手动调用） |
| `emit_slice(path, offset, len)` | `emit(path, plan_slice(offset, len))` 快捷方式 |
| `emit_xor_slice(path, offset, len, key_hex)` | `emit(path, plan_slice(offset, len).xor_hex(key_hex))` 快捷方式 |
| `emit_deflate(path, off, zsize, size)` | `emit(path, plan_deflate(off, zsize, size))` 快捷方式 |
| `emit_zlib(path, off, zsize, size)` | `emit(path, plan_zlib(off, zsize, size))` 快捷方式 |
| `emit_memory(path, blob)` | `emit(path, plan_memory(blob))` 快捷方式 |
| `emit_extents(path, items)` | `emit(path, plan_extents(items))` 快捷方式 |

---

## 4. 沙箱护栏与限制

为保证挂载恶意或损坏封包时不拖垮宿主进程，Rhai VM 强制启用以下护栏：

| 护栏项 | 上限 / 行为 |
| :--- | :--- |
| 最大操作步数 | `max_ops`（默认 `5,000,000`，每 4096 步响应一次 `CancelToken` 取消） |
| 调用栈 / 表达式深度 | 最大调用层数 `32`，表达式嵌套深度 `32` |
| 容器尺寸上限 | `Array <= 200,000` 元素、`Map <= 100,000` 键、`String <= 16 MiB` |
| 单次冷路径读取 / 解压 | `64 MiB`（`r.bytes` / `r.bytes_at` / `inflate_bytes` / `zlib_bytes`） |
| 单个 `cstring` 长度 | `64 KiB`（未遇 `0x00` 则报错） |
| 单个归档最大条目数 | `500,000` 条 |
| 单次脚本最多查询伴生文件 | `64` 个不同文件名（`MAX_OPEN_SIBLINGS`，包含未命中的负查询；同文件重复打开自动去重复用） |
| 边界与路径校验 | 自动拒绝越界切片、Zip Slip（`..`）、`open_sibling` 跨目录路径、Windows 盘符前缀、空路径或以 `/`、`\` 结尾的文件路径 |
| `print` / `debug` | 沙箱内静默禁用（无 stdout 副作用） |

**当前版本已知边界**：
- 脚本仅支持上面列出的原生热路径原语（切片 / 跨伴生零拷贝切片 / XOR / DEFLATE / Zlib / 稀疏段 / 内存块 / 多段拼接），不支持在热路径运行自定义音频/图像解码（例如将 `.hca` 转码为 `.wav`）。

---

## 5. 实战示例

### 示例 1：CRIWARE AWB (`AFS2`) 零拷贝解包脚本

将 CRIWARE `.awb` 容器实时展开为内部 `.hca` / `.adx` 音频文件（支持 AFS2 v1/v2、2B/4B 偏移与 ID、字节对齐与格式后缀识别）：

```rhai
r.assert_magic("AFS2");
let version = r.u8();
let offset_size = r.u8();
let id_size = r.u8();
let _pad = r.u8();
let count = r.u32_le();

let align = if version >= 2 {
    let a = r.u16_le();
    let _subkey = r.u16_le();
    a
} else {
    r.u32_le()
};

let ids = [];
for i in 0..count {
    if id_size == 2 {
        ids.push(r.u16_le());
    } else if id_size == 4 {
        ids.push(r.u32_le());
    } else {
        throw `unsupported AFS2 id_size: ${id_size}`;
    }
}

let offsets = [];
for i in 0..(count + 1) {
    if offset_size == 2 {
        offsets.push(r.u16_le());
    } else if offset_size == 4 {
        offsets.push(r.u32_le());
    } else {
        throw `unsupported AFS2 offset_size: ${offset_size}`;
    }
}

for i in 0..count {
    let start = offsets[i];
    if align > 0 && (start % align) != 0 {
        start += align - (start % align);
    }
    let end = offsets[i + 1];
    if end < start {
        throw `invalid AFS2 entry ${i}: end ${end} < start ${start}`;
    }
    let len = end - start;

    // 探测子流魔数自动分配扩展名（兼容未加密 HCA / 掩码 HCA / ADX）
    let ext = ".bin";
    if len >= 4 {
        let h = r.bytes_at(start, 4);
        if (h[0] & 0x7F) == 0x48 && (h[1] & 0x7F) == 0x43 && (h[2] & 0x7F) == 0x41 && h[3] == 0x00 {
            ext = ".hca";
        } else if h[0] == 0x80 && h[1] == 0x00 {
            ext = ".adx";
        }
    }

    let id_str = `${ids[i]}`;
    while id_str.len() < 4 {
        id_str = "0" + id_str;
    }
    emit_slice(`${id_str}${ext}`, start, len);
}
```

### 示例 2：加密压缩目录表（`MEMORY_FILE`）+ 自动编码识别 + 组合 `Plan`

展示当目录表被 XOR 加密并 Zlib 压缩、且文件名含日文 Shift-JIS（`0x5C` 字符如 `表`）或分块存储时的典型写法：

```rhai
r.assert_magic("PAK1");
let toc_off = r.u32_le();
let toc_zsize = r.u32_le();

// 1. 冷路径：解密并解压目录表到 MEMORY_FILE
let enc_toc = r.bytes_at(toc_off, toc_zsize);
let raw_toc = zlib_bytes(xor_bytes(enc_toc, "A55A"));
let t = mem_reader(raw_toc);

// 2. 先收集全部原始文件名做跨条目编码检测（避免 0x5C 误判为路径分隔符）
let count = t.u32_le();
let raw_names = [];
let metas = [];
for i in 0..count {
    let nlen = t.u16_le();
    raw_names.push(t.bytes(nlen));
    metas.push([t.u8(), t.u32_le(), t.u32_le(), t.u32_le()]); // [kind, off, zsize, size]
}
let enc = detect_encoding(raw_names);

// 3. 发射原生热路径 BlobPlan
for i in 0..count {
    let name = decode_bytes(raw_names[i], enc);
    let m = metas[i];
    let kind = m[0];
    let off = m[1];
    let zsize = m[2];
    let size = m[3];

    if kind == 0 {
        emit_slice(name, off, size);
    } else if kind == 1 {
        emit_xor_slice(name, off, size, "DEADBEEF");
    } else if kind == 2 {
        // 先用 0xCAFE XOR 解密，再 raw DEFLATE 解压
        emit(name, plan_slice(off, zsize).xor_hex("CAFE").deflate(size));
    } else if kind == 3 {
        emit_zlib(name, off, zsize, size);
    }
}

// 4. 拼接多段数据（零拷贝切片 + 稀疏全零空洞 + 内存合成尾部）
emit_extents("stitched/demo.bin", [
    plan_memory(to_blob("HDR:")),
    plan_slice(12, 32),
    plan_sparse(16),
]);
```

---

## 6. 本地免驱动调试脚本

开发脚本时不需要启动 Dokany / FUSE / WebDAV，直接用 CLI 的离线校验和列目录命令即可秒级验证：

```bash
# 1. 在终端随时查看 unpack_script 参数与完整 Rhai API 速查表
anymount schema unpack_script

# 2. 检查 TOML 配置与 Rhai 编译期语法错误
anymount validate my_graph.toml

# 3. 直接预览某个节点下的虚拟目录与展开后的归档内容
anymount ls my_graph.toml / --node audio
anymount ls my_graph.toml /sample_bgm.acb --node audio
```

在 WebUI 中，选中 `unpack_script` 节点即可在右侧直接切换 **Preset / Inline / File** 三种模式，点击 **Open Code Editor & API Help** 弹出带语法高亮与侧栏 API 速查的 CodeMirror 编辑器，并支持一键 **Fork** 内置预设或 **Save as Preset** 保存到 `<home>/scripts/`。
