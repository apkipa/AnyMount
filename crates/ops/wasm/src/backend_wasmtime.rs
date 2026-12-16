//! Default `wasmtime` Cranelift JIT backend for `anymount-op-wasm`.
//!
//! Uses a single process-wide `wasmtime::Engine` with `epoch_interruption(true)` and an
//! on-demand `Condvar`-parked ticker thread (zero CPU wakeups when idle, 25 ms cancellation &
//! timeout latency while a WASM call is active). This avoids per-instruction fuel overhead
//! (~28% faster) while preserving full infinite-loop and `CancelToken` safety.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anymount_core::{
    BlobPlan, Bytes, FsNode, IoCtx, NodeAttrs, VfsError, VfsErrorKind, VfsPath, VfsResult,
};
use parking_lot::{Condvar, Mutex};
use wasmtime::{
    Caller, Config, Engine, Instance, Linker, Memory, Module, OptLevel, Store, StoreLimits,
    StoreLimitsBuilder, TypedFunc, UpdateDeadline,
};

use crate::runtime::{
    HostCallState, MAX_GUEST_MEMORY_BYTES, MAX_KV_KEY_BYTES, MAX_KV_VAL_BYTES, MAX_POOL_INSTANCES,
    MAX_PROBE_META_BYTES, MAX_SIBLING_READ_BYTES, PluginKvCache, ProbeOutcome, ProbeOutput,
    SUPPORTED_ABI_VERSION, WasmPluginDescriptor, WasmSandboxLimits, WasmSiblingDep,
    compute_module_hash, compute_probe_state_hash, compute_sibling_deps_tag,
    parse_custom_section_descriptor, read_plan_sync, wasm_io_err,
};

const EPOCH_TICK_MS: u64 = 25;
const MAX_READ_CHUNK_BYTES: usize = 1024 * 1024;

struct WasmtimeHostState {
    limits: StoreLimits,
    call: HostCallState,
    ticks_elapsed: u64,
    max_ticks: u64,
}

impl WasmtimeHostState {
    fn new(max_memory_bytes: usize) -> Self {
        let limits = StoreLimitsBuilder::new()
            .memory_size(max_memory_bytes)
            .memories(2)
            .tables(8)
            .instances(2)
            .build();
        Self {
            limits,
            call: HostCallState::default(),
            ticks_elapsed: 0,
            max_ticks: 1,
        }
    }

    fn reset_for_call(&mut self, max_ticks: u64) {
        self.ticks_elapsed = 0;
        self.max_ticks = max_ticks.max(1);
        self.call.cancelled = false;
        self.call.timed_out = false;
    }

    fn clear_transient(&mut self) {
        self.call.clear_transient();
        self.ticks_elapsed = 0;
        self.max_ticks = 1;
    }
}

fn timeout_to_ticks(dur: Duration) -> u64 {
    let ms = dur.as_millis() as u64;
    ms.div_ceil(EPOCH_TICK_MS).max(1)
}

struct SharedEngine {
    engine: Engine,
    linker: Linker<WasmtimeHostState>,
    active_calls: AtomicUsize,
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
}

static SHARED_ENGINE: OnceLock<Result<SharedEngine, String>> = OnceLock::new();

struct EpochCallGuard(&'static SharedEngine);

impl Drop for EpochCallGuard {
    fn drop(&mut self) {
        self.0.active_calls.fetch_sub(1, Ordering::SeqCst);
    }
}

impl SharedEngine {
    fn global() -> Result<&'static Self, String> {
        SHARED_ENGINE
            .get_or_init(|| {
                let mut cfg = Config::new();
                cfg.epoch_interruption(true);
                cfg.cranelift_opt_level(OptLevel::Speed);
                cfg.wasm_simd(true);
                cfg.wasm_bulk_memory(true);
                let engine =
                    Engine::new(&cfg).map_err(|e| format!("failed to init wasmtime engine: {e}"))?;
                let linker = build_linker(&engine)?;
                Ok(Self {
                    engine,
                    linker,
                    active_calls: AtomicUsize::new(0),
                    wake_lock: Mutex::new(()),
                    wake_cv: Condvar::new(),
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn ensure_ticker_started(&'static self) {
        static TICKER_STARTED: OnceLock<()> = OnceLock::new();
        TICKER_STARTED.get_or_init(|| {
            let _ = std::thread::Builder::new()
                .name("anymount-wasm-epoch".to_string())
                .spawn(move || loop {
                    if self.active_calls.load(Ordering::SeqCst) == 0 {
                        let mut guard = self.wake_lock.lock();
                        while self.active_calls.load(Ordering::SeqCst) == 0 {
                            self.wake_cv.wait(&mut guard);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(EPOCH_TICK_MS));
                    if self.active_calls.load(Ordering::SeqCst) > 0 {
                        self.engine.increment_epoch();
                    }
                });
        });
    }

    fn begin_call(&'static self) -> EpochCallGuard {
        self.ensure_ticker_started();
        if self.active_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let _guard = self.wake_lock.lock();
            self.wake_cv.notify_one();
        }
        EpochCallGuard(self)
    }
}

fn read_guest_bytes(
    caller: &mut Caller<'_, WasmtimeHostState>,
    ptr: i32,
    len: i32,
    max_len: usize,
) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    if ptr <= 0 || len < 0 || (len as usize) > max_len {
        return None;
    }
    let mem = caller.get_export("memory")?.into_memory()?;
    let mut buf = vec![0u8; len as usize];
    mem.read(&*caller, ptr as usize, &mut buf).ok()?;
    Some(buf)
}

fn read_guest_str(
    caller: &mut Caller<'_, WasmtimeHostState>,
    ptr: i32,
    len: i32,
) -> Option<String> {
    let buf = read_guest_bytes(caller, ptr, len, 16 * 1024)?;
    String::from_utf8(buf).ok()
}

fn write_guest_bytes(
    caller: &mut Caller<'_, WasmtimeHostState>,
    ptr: i32,
    data: &[u8],
) -> bool {
    if data.is_empty() {
        return true;
    }
    if ptr <= 0 {
        return false;
    }
    let Some(mem) = caller.get_export("memory").and_then(|e| e.into_memory()) else {
        return false;
    };
    mem.write(caller, ptr as usize, data).is_ok()
}

fn build_linker(engine: &Engine) -> Result<Linker<WasmtimeHostState>, String> {
    let mut linker = Linker::<WasmtimeHostState>::new(engine);

    linker
        .func_wrap(
            "anymount",
            "source_size",
            |caller: Caller<'_, WasmtimeHostState>| -> i64 {
                caller.data().call.source_size as i64
            },
        )
        .map_err(|e| format!("link source_size: {e}"))?;

    linker
        .func_wrap(
            "anymount",
            "source_cookie",
            |caller: Caller<'_, WasmtimeHostState>| -> i64 {
                caller.data().call.source_cookie as i64
            },
        )
        .map_err(|e| format!("link source_cookie: {e}"))?;

    linker
        .func_wrap(
            "anymount",
            "read_source",
            |mut caller: Caller<'_, WasmtimeHostState>,
             offset: i64,
             dst_ptr: i32,
             dst_len: i32|
             -> i32 {
                if offset < 0 || dst_ptr <= 0 || dst_len <= 0 {
                    return 0;
                }
                if caller.data().call.ctx.cancel.is_cancelled() {
                    caller.data_mut().call.cancelled = true;
                    return -100;
                }
                let Some(plan) = caller.data().call.source_plan.clone() else {
                    return -2;
                };
                let ctx = caller.data().call.ctx.clone();
                let want = (dst_len as usize).min(4 * 1024 * 1024);
                match read_plan_sync(&plan, &ctx, offset as u64, want) {
                    Ok(bytes) => {
                        if !write_guest_bytes(&mut caller, dst_ptr, &bytes) {
                            return -3;
                        }
                        bytes.len() as i32
                    }
                    Err(e) if e.kind() == VfsErrorKind::Cancelled => {
                        caller.data_mut().call.cancelled = true;
                        -100
                    }
                    Err(_) => -4,
                }
            },
        )
        .map_err(|e| format!("link read_source: {e}"))?;

    linker
        .func_wrap(
            "anymount",
            "sibling_size",
            |mut caller: Caller<'_, WasmtimeHostState>, name_ptr: i32, name_len: i32| -> i64 {
                let Some(name) = read_guest_str(&mut caller, name_ptr, name_len) else {
                    return -1;
                };
                match caller.data_mut().call.open_or_get_sibling(&name) {
                    Some((size, _)) => size as i64,
                    None => -1,
                }
            },
        )
        .map_err(|e| format!("link sibling_size: {e}"))?;

    linker
        .func_wrap(
            "anymount",
            "read_sibling",
            |mut caller: Caller<'_, WasmtimeHostState>,
             name_ptr: i32,
             name_len: i32,
             offset: i64,
             dst_ptr: i32,
             dst_len: i32|
             -> i32 {
                if offset < 0 || dst_ptr <= 0 || dst_len <= 0 {
                    return 0;
                }
                let Some(name) = read_guest_str(&mut caller, name_ptr, name_len) else {
                    return -1;
                };
                let Some((_, plan)) = caller.data_mut().call.open_or_get_sibling(&name) else {
                    return -1;
                };
                let ctx = caller.data().call.ctx.clone();
                let want = (dst_len as usize).min(MAX_SIBLING_READ_BYTES);
                match read_plan_sync(&plan, &ctx, offset as u64, want) {
                    Ok(bytes) => {
                        if !write_guest_bytes(&mut caller, dst_ptr, &bytes) {
                            return -3;
                        }
                        bytes.len() as i32
                    }
                    Err(e) if e.kind() == VfsErrorKind::Cancelled => {
                        caller.data_mut().call.cancelled = true;
                        -100
                    }
                    Err(_) => -4,
                }
            },
        )
        .map_err(|e| format!("link read_sibling: {e}"))?;

    linker
        .func_wrap(
            "anymount",
            "get_param",
            |mut caller: Caller<'_, WasmtimeHostState>,
             key_ptr: i32,
             key_len: i32,
             dst_ptr: i32,
             dst_cap: i32|
             -> i32 {
                let Some(key) = read_guest_str(&mut caller, key_ptr, key_len) else {
                    return -1;
                };
                let Some(val) = caller.data().call.params.get(&key).cloned() else {
                    return -1;
                };
                let bytes = val.as_bytes();
                if dst_ptr > 0 && dst_cap > 0 {
                    let n = bytes.len().min(dst_cap as usize);
                    if !write_guest_bytes(&mut caller, dst_ptr, &bytes[..n]) {
                        return -3;
                    }
                }
                bytes.len() as i32
            },
        )
        .map_err(|e| format!("link get_param: {e}"))?;

    linker
        .func_wrap(
            "anymount",
            "get_attr",
            |mut caller: Caller<'_, WasmtimeHostState>,
             key_ptr: i32,
             key_len: i32,
             dst_ptr: i32,
             dst_cap: i32|
             -> i32 {
                let Some(key) = read_guest_str(&mut caller, key_ptr, key_len) else {
                    return -1;
                };
                let Some(val) = caller.data().call.get_attr(&key).map(str::to_owned) else {
                    return -1;
                };
                let bytes = val.as_bytes();
                if dst_ptr > 0 && dst_cap > 0 {
                    let n = bytes.len().min(dst_cap as usize);
                    if !write_guest_bytes(&mut caller, dst_ptr, &bytes[..n]) {
                        return -3;
                    }
                }
                bytes.len() as i32
            },
        )
        .map_err(|e| format!("link get_attr: {e}"))?;

    linker
        .func_wrap(
            "anymount",
            "kv_get",
            |mut caller: Caller<'_, WasmtimeHostState>,
             key_ptr: i32,
             key_len: i32,
             dst_ptr: i32,
             dst_cap: i32,
             ver_out_ptr: i32|
             -> i32 {
                let Some(key) = read_guest_bytes(&mut caller, key_ptr, key_len, MAX_KV_KEY_BYTES)
                else {
                    return -2;
                };
                let Some(kv) = caller.data().call.kv.clone() else {
                    return -1;
                };
                match kv.get(&key) {
                    None => {
                        if ver_out_ptr > 0 && !write_guest_bytes(&mut caller, ver_out_ptr, &0u64.to_le_bytes()) {
                            return -3;
                        }
                        -1
                    }
                    Some((ver, val)) => {
                        if ver_out_ptr > 0 && !write_guest_bytes(&mut caller, ver_out_ptr, &ver.to_le_bytes()) {
                            return -3;
                        }
                        if dst_ptr > 0 && dst_cap > 0 {
                            let n = val.len().min(dst_cap as usize);
                            if !write_guest_bytes(&mut caller, dst_ptr, &val[..n]) {
                                return -3;
                            }
                        }
                        val.len() as i32
                    }
                }
            },
        )
        .map_err(|e| format!("link kv_get: {e}"))?;

    linker
        .func_wrap(
            "anymount",
            "kv_cas",
            |mut caller: Caller<'_, WasmtimeHostState>,
             key_ptr: i32,
             key_len: i32,
             expected_ver: i64,
             val_ptr: i32,
             val_len: i32|
             -> i64 {
                let Some(key) = read_guest_bytes(&mut caller, key_ptr, key_len, MAX_KV_KEY_BYTES)
                else {
                    return -2;
                };
                let Some(val) = read_guest_bytes(&mut caller, val_ptr, val_len, MAX_KV_VAL_BYTES)
                else {
                    return -2;
                };
                let Some(kv) = caller.data().call.kv.clone() else {
                    return -1;
                };
                kv.cas(&key, expected_ver, &val)
            },
        )
        .map_err(|e| format!("link kv_cas: {e}"))?;

    Ok(linker)
}

fn new_configured_store(engine: &Engine, max_ticks: u64) -> Store<WasmtimeHostState> {
    let mut store = Store::new(engine, WasmtimeHostState::new(MAX_GUEST_MEMORY_BYTES));
    store.limiter(|state| &mut state.limits);
    store.data_mut().reset_for_call(max_ticks);
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|mut hook| {
        let data = hook.data_mut();
        if data.call.ctx.cancel.is_cancelled() {
            data.call.cancelled = true;
            return Ok(UpdateDeadline::Interrupt);
        }
        data.ticks_elapsed = data.ticks_elapsed.saturating_add(1);
        if data.ticks_elapsed >= data.max_ticks {
            data.call.timed_out = true;
            return Ok(UpdateDeadline::Interrupt);
        }
        Ok(UpdateDeadline::Continue(1))
    });
    store
}

struct PooledInstance {
    store: Store<WasmtimeHostState>,
    memory: Memory,
    alloc: TypedFunc<i32, i32>,
    dealloc: TypedFunc<(i32, i32), ()>,
    probe_fn: TypedFunc<(i32, i32), i64>,
    read_range_fn: TypedFunc<(i64, i32, i32, i32, i32), i32>,
    io_buf_ptr: i32,
    io_buf_cap: usize,
    meta_buf_ptr: i32,
    meta_buf_cap: usize,
    last_cookie: u64,
}

impl PooledInstance {
    fn instantiate(
        shared: &'static SharedEngine,
        module: &Module,
        init_ticks: u64,
    ) -> Result<Self, String> {
        let _epoch_guard = shared.begin_call();
        let mut store = new_configured_store(&shared.engine, init_ticks);
        let instance: Instance = shared
            .linker
            .instantiate(&mut store, module)
            .map_err(|e| format!("failed to instantiate WASM plugin: {e}"))?;

        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| "WASM plugin missing required export 'memory'".to_string())?;
        let abi_fn = instance
            .get_typed_func::<(), i32>(&mut store, "anymount_abi_version")
            .map_err(|e| format!("WASM plugin missing 'anymount_abi_version': {e}"))?;
        let abi_ver = abi_fn
            .call(&mut store, ())
            .map_err(|e| format!("anymount_abi_version trapped: {e}"))?;
        if abi_ver != SUPPORTED_ABI_VERSION {
            return Err(format!(
                "unsupported WASM plugin ABI version {abi_ver} (expected {SUPPORTED_ABI_VERSION})"
            ));
        }
        let alloc = instance
            .get_typed_func::<i32, i32>(&mut store, "anymount_alloc")
            .map_err(|e| format!("WASM plugin missing 'anymount_alloc': {e}"))?;
        let dealloc = instance
            .get_typed_func::<(i32, i32), ()>(&mut store, "anymount_dealloc")
            .map_err(|e| format!("WASM plugin missing 'anymount_dealloc': {e}"))?;
        let probe_fn = instance
            .get_typed_func::<(i32, i32), i64>(&mut store, "anymount_probe")
            .map_err(|e| format!("WASM plugin missing 'anymount_probe': {e}"))?;
        let read_range_fn = instance
            .get_typed_func::<(i64, i32, i32, i32, i32), i32>(&mut store, "anymount_read_range")
            .map_err(|e| format!("WASM plugin missing 'anymount_read_range': {e}"))?;

        Ok(Self {
            store,
            memory,
            alloc,
            dealloc,
            probe_fn,
            read_range_fn,
            io_buf_ptr: 0,
            io_buf_cap: 0,
            meta_buf_ptr: 0,
            meta_buf_cap: 0,
            last_cookie: 0,
        })
    }

    fn ensure_meta_buf(&mut self, needed: usize) -> VfsResult<i32> {
        let cap = needed.max(MAX_PROBE_META_BYTES);
        if self.meta_buf_cap < cap {
            if self.meta_buf_ptr != 0 {
                let _ = self
                    .dealloc
                    .call(&mut self.store, (self.meta_buf_ptr, self.meta_buf_cap as i32));
            }
            let ptr = self
                .alloc
                .call(&mut self.store, cap as i32)
                .map_err(|e| wasm_io_err(format!("WASM alloc(meta) trapped: {e}")))?;
            if ptr <= 0 {
                return Err(wasm_io_err("WASM alloc(meta) returned null"));
            }
            self.meta_buf_ptr = ptr;
            self.meta_buf_cap = cap;
        }
        Ok(self.meta_buf_ptr)
    }

    fn ensure_io_buf(&mut self, needed: usize) -> VfsResult<i32> {
        let cap = needed.clamp(4096, MAX_READ_CHUNK_BYTES);
        if self.io_buf_cap < cap {
            if self.io_buf_ptr != 0 {
                let _ = self
                    .dealloc
                    .call(&mut self.store, (self.io_buf_ptr, self.io_buf_cap as i32));
            }
            let ptr = self
                .alloc
                .call(&mut self.store, cap as i32)
                .map_err(|e| wasm_io_err(format!("WASM alloc(io) trapped: {e}")))?;
            if ptr <= 0 {
                return Err(wasm_io_err("WASM alloc(io) returned null"));
            }
            self.io_buf_ptr = ptr;
            self.io_buf_cap = cap;
        }
        Ok(self.io_buf_ptr)
    }
}

/// Compiled, validated, JIT-accelerated WASM transcode plugin backed by an affinity instance pool.
pub struct WasmModule {
    shared: &'static SharedEngine,
    module: Module,
    descriptor: WasmPluginDescriptor,
    plugin_hash: u64,
    limits: WasmSandboxLimits,
    kv: Arc<PluginKvCache>,
    pool: Mutex<Vec<PooledInstance>>,
}

impl fmt::Debug for WasmModule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmModule")
            .field("backend", &"wasmtime")
            .field("id", &self.descriptor.id)
            .field("input_exts", &self.descriptor.input_exts)
            .field("output_ext", &self.descriptor.output_ext)
            .field("plugin_hash", &format_args!("{:016x}", self.plugin_hash))
            .finish()
    }
}

impl WasmModule {
    /// Compiles and validates `wasm_bytes` with default sandbox limits.
    pub fn compile(fallback_id: &str, wasm_bytes: &[u8]) -> Result<Arc<Self>, String> {
        Self::compile_with_limits(fallback_id, wasm_bytes, WasmSandboxLimits::default())
    }

    /// Compiles and validates `wasm_bytes` with explicit sandbox timeout / fuel limits.
    pub fn compile_with_limits(
        fallback_id: &str,
        wasm_bytes: &[u8],
        limits: WasmSandboxLimits,
    ) -> Result<Arc<Self>, String> {
        let descriptor = parse_custom_section_descriptor(fallback_id, wasm_bytes)?;
        let shared = SharedEngine::global()?;
        let module = Module::new(&shared.engine, wasm_bytes)
            .map_err(|e| format!("invalid WASM module: {e}"))?;

        let init_ticks = timeout_to_ticks(limits.probe_timeout);
        let _epoch_guard = shared.begin_call();
        let mut store = new_configured_store(&shared.engine, init_ticks);
        let instance = shared
            .linker
            .instantiate(&mut store, &module)
            .map_err(|e| format!("failed to instantiate WASM plugin: {e}"))?;

        let _ = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| "WASM plugin missing required export 'memory'".to_string())?;
        let abi = instance
            .get_typed_func::<(), i32>(&mut store, "anymount_abi_version")
            .map_err(|e| format!("WASM plugin missing 'anymount_abi_version': {e}"))?
            .call(&mut store, ())
            .map_err(|e| format!("anymount_abi_version trapped: {e}"))?;
        if abi != SUPPORTED_ABI_VERSION {
            return Err(format!(
                "unsupported WASM plugin ABI version {abi} (expected {SUPPORTED_ABI_VERSION})"
            ));
        }
        let _ = instance
            .get_typed_func::<i32, i32>(&mut store, "anymount_alloc")
            .map_err(|e| format!("WASM plugin missing 'anymount_alloc': {e}"))?;
        let _ = instance
            .get_typed_func::<(i32, i32), ()>(&mut store, "anymount_dealloc")
            .map_err(|e| format!("WASM plugin missing 'anymount_dealloc': {e}"))?;
        let _ = instance
            .get_typed_func::<(i32, i32), i64>(&mut store, "anymount_probe")
            .map_err(|e| format!("WASM plugin missing 'anymount_probe': {e}"))?;
        let _ = instance
            .get_typed_func::<(i64, i32, i32, i32, i32), i32>(&mut store, "anymount_read_range")
            .map_err(|e| format!("WASM plugin missing 'anymount_read_range': {e}"))?;

        Ok(Arc::new(Self {
            shared,
            module,
            descriptor,
            plugin_hash: compute_module_hash(wasm_bytes),
            limits,
            kv: Arc::new(PluginKvCache::new()),
            pool: Mutex::new(Vec::new()),
        }))
    }

    pub fn descriptor(&self) -> &WasmPluginDescriptor {
        &self.descriptor
    }

    pub fn plugin_hash(&self) -> u64 {
        self.plugin_hash
    }

    fn acquire_instance(&self, preferred_cookie: u64) -> VfsResult<PooledInstance> {
        {
            let mut pool = self.pool.lock();
            if preferred_cookie != 0
                && let Some(pos) = pool.iter().position(|i| i.last_cookie == preferred_cookie)
            {
                return Ok(pool.swap_remove(pos));
            }
            if let Some(inst) = pool.pop() {
                return Ok(inst);
            }
        }
        PooledInstance::instantiate(
            self.shared,
            &self.module,
            timeout_to_ticks(self.limits.probe_timeout),
        )
        .map_err(wasm_io_err)
    }

    fn release_instance(&self, mut inst: PooledInstance) {
        inst.store.data_mut().clear_transient();
        let mut pool = self.pool.lock();
        if pool.len() < MAX_POOL_INSTANCES {
            pool.push(inst);
        }
    }

    /// Executes cold-path `anymount_probe` for `source_plan` in a blocking worker context.
    #[allow(clippy::too_many_arguments)]
    pub fn probe_blocking(
        &self,
        source_plan: BlobPlan,
        source_size: u64,
        source_cookie: u64,
        upstream: Arc<dyn FsNode>,
        parent_dir: VfsPath,
        params: BTreeMap<String, String>,
        attrs: Option<NodeAttrs>,
        ctx: &IoCtx,
    ) -> VfsResult<ProbeOutcome> {
        ctx.cancel.check()?;
        let mut inst = self.acquire_instance(0)?;
        let _epoch_guard = self.shared.begin_call();
        let max_ticks = timeout_to_ticks(self.limits.probe_timeout);
        inst.store.data_mut().reset_for_call(max_ticks);
        inst.store.set_epoch_deadline(1);

        let meta_ptr = inst.ensure_meta_buf(MAX_PROBE_META_BYTES)?;
        inst.memory
            .write(&mut inst.store, meta_ptr as usize, &[0u8; 4])
            .map_err(|e| wasm_io_err(format!("WASM memory write failed: {e}")))?;

        {
            let data = inst.store.data_mut();
            data.reset_for_call(max_ticks);
            data.call.source_plan = Some(source_plan);
            data.call.source_size = source_size;
            data.call.source_cookie = source_cookie;
            data.call.upstream = Some(upstream);
            data.call.parent_dir = Some(parent_dir);
            data.call.params = params;
            data.call.attrs = attrs;
            data.call.kv = Some(Arc::clone(&self.kv));
            data.call.ctx = ctx.clone();
        }
        inst.store.set_epoch_deadline(1);

        let call_res = inst
            .probe_fn
            .call(&mut inst.store, (meta_ptr, MAX_PROBE_META_BYTES as i32));
        let was_cancelled = inst.store.data().call.cancelled || ctx.cancel.is_cancelled();
        let timed_out = inst.store.data().call.timed_out;
        let sibling_deps: Arc<[WasmSiblingDep]> =
            Arc::from(std::mem::take(&mut inst.store.data_mut().call.sibling_deps));

        let out_size_i64 = match call_res {
            Ok(v) => v,
            Err(e) => {
                // Do not return a trapped/interrupted instance to the pool.
                if was_cancelled {
                    return Err(VfsError::cancelled());
                }
                if timed_out {
                    return Err(wasm_io_err(format!(
                        "WASM plugin '{}' probe timed out after {:?}",
                        self.descriptor.id, self.limits.probe_timeout
                    )));
                }
                return Err(wasm_io_err(format!(
                    "WASM plugin '{}' probe failed: {e}",
                    self.descriptor.id
                )));
            }
        };

        if was_cancelled {
            self.release_instance(inst);
            return Err(VfsError::cancelled());
        }
        if out_size_i64 == -1 {
            self.release_instance(inst);
            return Ok(ProbeOutcome::Declined(sibling_deps));
        }
        if out_size_i64 < 0 {
            self.release_instance(inst);
            return Err(wasm_io_err(format!(
                "WASM plugin '{}' probe returned error code {out_size_i64}",
                self.descriptor.id
            )));
        }

        let mut len_buf = [0u8; 4];
        inst.memory
            .read(&inst.store, meta_ptr as usize, &mut len_buf)
            .map_err(|e| wasm_io_err(format!("WASM read probe_state len: {e}")))?;
        let state_len = (u32::from_le_bytes(len_buf) as usize).min(MAX_PROBE_META_BYTES - 4);
        let probe_state = if state_len > 0 {
            let mut raw = vec![0u8; state_len];
            inst.memory
                .read(&inst.store, meta_ptr as usize + 4, &mut raw)
                .map_err(|e| wasm_io_err(format!("WASM read probe_state: {e}")))?;
            Bytes::from(raw)
        } else {
            Bytes::new()
        };

        let probe_state_hash = compute_probe_state_hash(&probe_state);
        let sibling_deps_tag = compute_sibling_deps_tag(&sibling_deps);

        self.release_instance(inst);
        Ok(ProbeOutcome::Accepted(ProbeOutput {
            out_size: out_size_i64 as u64,
            probe_state,
            probe_state_hash,
            sibling_deps,
            sibling_deps_tag,
        }))
    }

    /// Executes hot-path `anymount_read_range` using an affinity-pooled JIT WASM instance.
    #[allow(clippy::too_many_arguments)]
    pub fn read_range_blocking(
        &self,
        source_plan: BlobPlan,
        source_size: u64,
        source_cookie: u64,
        upstream: Arc<dyn FsNode>,
        parent_dir: VfsPath,
        probe_state: &Bytes,
        params: &BTreeMap<String, String>,
        attrs: Option<NodeAttrs>,
        offset: u64,
        dst: &mut [u8],
        ctx: &IoCtx,
    ) -> VfsResult<usize> {
        ctx.cancel.check()?;
        if dst.is_empty() {
            return Ok(0);
        }

        let mut inst = self.acquire_instance(source_cookie)?;
        let _epoch_guard = self.shared.begin_call();
        let max_ticks = timeout_to_ticks(self.limits.read_timeout);
        inst.store.data_mut().reset_for_call(max_ticks);
        inst.store.set_epoch_deadline(1);

        let state_ptr = if probe_state.is_empty() {
            0
        } else {
            let ptr = inst.ensure_meta_buf(probe_state.len())?;
            inst.memory
                .write(&mut inst.store, ptr as usize, probe_state)
                .map_err(|e| wasm_io_err(format!("WASM write probe_state: {e}")))?;
            ptr
        };

        let max_chunk = dst.len().min(MAX_READ_CHUNK_BYTES);
        let io_ptr = inst.ensure_io_buf(max_chunk)?;

        {
            let data = inst.store.data_mut();
            data.call.source_plan = Some(source_plan);
            data.call.source_size = source_size;
            data.call.source_cookie = source_cookie;
            data.call.upstream = Some(upstream);
            data.call.parent_dir = Some(parent_dir);
            data.call.params = params.clone();
            data.call.attrs = attrs;
            data.call.kv = Some(Arc::clone(&self.kv));
            data.call.ctx = ctx.clone();
        }

        let mut total_written = 0usize;
        while total_written < dst.len() {
            ctx.cancel.check()?;
            inst.store.data_mut().reset_for_call(max_ticks);
            inst.store.set_epoch_deadline(1);

            let want = (dst.len() - total_written).min(inst.io_buf_cap);
            let cur_off = offset + total_written as u64;
            let call_res = inst.read_range_fn.call(
                &mut inst.store,
                (
                    cur_off as i64,
                    io_ptr,
                    want as i32,
                    state_ptr,
                    probe_state.len() as i32,
                ),
            );
            let was_cancelled = inst.store.data().call.cancelled || ctx.cancel.is_cancelled();
            let timed_out = inst.store.data().call.timed_out;
            let got = match call_res {
                Ok(n) => n,
                Err(e) => {
                    if was_cancelled {
                        return Err(VfsError::cancelled());
                    }
                    if timed_out {
                        return Err(wasm_io_err(format!(
                            "WASM plugin '{}' read_range timed out at offset {cur_off} after {:?}",
                            self.descriptor.id, self.limits.read_timeout
                        )));
                    }
                    return Err(wasm_io_err(format!(
                        "WASM plugin '{}' read_range trapped at offset {cur_off}: {e}",
                        self.descriptor.id
                    )));
                }
            };
            if was_cancelled {
                inst.last_cookie = source_cookie;
                self.release_instance(inst);
                return Err(VfsError::cancelled());
            }
            if got < 0 {
                inst.last_cookie = 0;
                self.release_instance(inst);
                return Err(wasm_io_err(format!(
                    "WASM plugin '{}' read_range returned error {got} at offset {cur_off}",
                    self.descriptor.id
                )));
            }
            let n = (got as usize).min(want);
            if n == 0 {
                break;
            }
            inst.memory
                .read(
                    &inst.store,
                    io_ptr as usize,
                    &mut dst[total_written..total_written + n],
                )
                .map_err(|e| wasm_io_err(format!("WASM memory read failed: {e}")))?;
            total_written += n;
            if n < want {
                break;
            }
        }

        inst.last_cookie = source_cookie;
        self.release_instance(inst);
        Ok(total_written)
    }
}
