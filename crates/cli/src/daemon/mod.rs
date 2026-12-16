pub mod api;
pub mod client;
pub mod codec;
pub mod log_bus;
pub mod server;
mod vfs;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anymount_core::{CancelToken, Capabilities, FsNode, Mutability};
use anymount_graph::{GRAPH_SCHEMA_VERSION, GraphRegistry, LogicalGraph, StatefulRegistry};
use parking_lot::{Mutex as SyncMutex, RwLock as SyncRwLock};
use tokio::sync::{Mutex as AsyncMutex, broadcast, oneshot};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::daemon::api::{
    GraphDetailDto, GraphNodeSummaryDto, GraphStatsDto, GraphSummaryDto, HealthResponse,
    NodePosDto, RunGraphRequest, SaveGraphRequest, SaveScriptRequest, SchemaResponse,
    ScriptPresetDto, ScriptsResponseDto, SinkRuntimeDto, ValidateResponse, fmt_case,
    fmt_mutability,
};
use crate::daemon::codec::{
    extract_error_node, parse_raw_graph_doc, patch_toml_layout, render_graph_doc_to_toml,
};
use crate::daemon::log_bus::LogBus;
use crate::home::{FileStamp, HomeDir, validate_graph_name, write_file_atomic};
use crate::registry::{
    RunningSink, build_registry, compiled_features, sink_subgraph_fingerprint, start_sink,
};

const FILE_WATCH_INTERVAL: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
pub enum DaemonEvent {
    StateChanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SinkStatus {
    Running,
    Unmounted,
    Failed(String),
}

struct ActiveSinkEntry {
    kind: String,
    root_id: String,
    endpoint: Option<String>,
    fingerprint: String,
    status: SinkStatus,
    cancel: CancelToken,
    running: Option<RunningSink>,
    watcher: Option<JoinHandle<()>>,
}

impl ActiveSinkEntry {
    fn detach_for_shutdown(&mut self) -> (CancelToken, Option<RunningSink>) {
        if let Some(w) = self.watcher.take() {
            w.abort();
        }
        (self.cancel.clone(), self.running.take())
    }

    fn to_dto(&self, id: String) -> SinkRuntimeDto {
        let (status, error) = match &self.status {
            SinkStatus::Running => ("running", None),
            SinkStatus::Unmounted => ("unmounted", None),
            SinkStatus::Failed(msg) => ("failed", Some(msg.clone())),
        };
        SinkRuntimeDto {
            id,
            kind: self.kind.clone(),
            root: self.root_id.clone(),
            status: status.to_string(),
            endpoint: self.endpoint.clone(),
            error,
            metrics: self
                .running
                .as_ref()
                .map_or_else(Vec::new, RunningSink::metrics),
        }
    }
}

#[derive(Debug, Clone)]
enum GraphOrigin {
    /// Stored directly in `<home>/graphs/<name>.toml`.
    Home(PathBuf),
    /// Loaded from an external `.toml` path outside `<home>/graphs/`.
    External(PathBuf),
    /// Inline TOML submitted without a disk file.
    Inline,
}

impl GraphOrigin {
    fn is_home(&self) -> bool {
        matches!(self, Self::Home(_))
    }

    fn path(&self) -> Option<&PathBuf> {
        match self {
            Self::Home(p) | Self::External(p) => Some(p),
            Self::Inline => None,
        }
    }
}

pub(super) struct GraphSlot {
    name: String,
    origin: GraphOrigin,
    pub(super) raw_toml: String,
    file_stamp: Option<FileStamp>,
    autostart: bool,
    last_error: Option<String>,
    pub(super) registry: Arc<StatefulRegistry>,
    active_sinks: BTreeMap<String, ActiveSinkEntry>,
    /// Sinks explicitly stopped by the user so Diff hot-reload does not resurrect them.
    manually_stopped_sinks: BTreeSet<String>,
    /// Cached `AsyncEventLoop`-bound VFS nodes for Commander browsing/ops (invalidated on TOML edit).
    pub(super) browse_cache: HashMap<String, Arc<dyn FsNode>>,
    /// Cached static/capability summary of VFS nodes in this graph (invalidated on TOML edit).
    pub(super) node_summaries: Vec<GraphNodeSummaryDto>,
    /// Cached `(sink_id, kind, root)` declared in TOML (invalidated on TOML edit).
    spec_sinks: Vec<(String, String, String)>,
    /// Cached count of declared top-level nodes.
    node_count: usize,
    /// Nodes claimed as `exclusive_inputs` by another node (node_id -> owner_node_id).
    pub(super) exclusive_nodes: BTreeMap<String, String>,
}

impl GraphSlot {
    fn new(
        name: String,
        origin: GraphOrigin,
        raw_toml: String,
        file_stamp: Option<FileStamp>,
        factories: &GraphRegistry,
    ) -> Self {
        let mut slot = Self {
            name,
            origin,
            raw_toml,
            file_stamp,
            autostart: false,
            last_error: None,
            registry: Arc::new(StatefulRegistry::new()),
            active_sinks: BTreeMap::new(),
            manually_stopped_sinks: BTreeSet::new(),
            browse_cache: HashMap::new(),
            node_summaries: Vec::new(),
            spec_sinks: Vec::new(),
            node_count: 0,
            exclusive_nodes: BTreeMap::new(),
        };
        slot.refresh_metadata(factories);
        slot
    }

    fn has_running_sinks(&self) -> bool {
        self.active_sinks
            .values()
            .any(|s| s.status == SinkStatus::Running)
    }

    fn refresh_metadata(&mut self, factories: &GraphRegistry) {
        self.browse_cache.clear();
        match LogicalGraph::from_toml_str(&self.raw_toml, factories) {
            Ok(parsed) => {
                self.autostart = parsed.config().autostart;
                self.node_count = parsed.config().nodes.len();
                self.spec_sinks = parsed
                    .config()
                    .sinks
                    .iter()
                    .map(|(id, s)| (id.clone(), s.kind.clone(), s.root.clone()))
                    .collect();
                self.registry.clear_metrics();
                let (summaries, exclusives) =
                    compute_node_summaries(&parsed, factories, &self.registry);
                self.node_summaries = summaries;
                self.exclusive_nodes = exclusives;
                self.last_error = None;
            }
            Err(e) => {
                if let Ok(raw_doc) = parse_raw_graph_doc(&self.raw_toml) {
                    self.autostart = raw_doc.autostart;
                    self.node_count = raw_doc.nodes.len();
                    self.spec_sinks = raw_doc
                        .sinks
                        .into_iter()
                        .map(|(id, s)| (id, s.kind, s.root))
                        .collect();
                } else {
                    self.autostart = false;
                    self.node_count = 0;
                    self.spec_sinks.clear();
                }
                self.node_summaries.clear();
                self.exclusive_nodes.clear();
                self.last_error = Some(e.to_string());
            }
        }
    }

    fn summary(&self) -> GraphSummaryDto {
        let mut sinks_out = Vec::new();
        let mut seen = BTreeSet::new();

        for (id, kind, root) in &self.spec_sinks {
            seen.insert(id.as_str());
            if let Some(act) = self.active_sinks.get(id) {
                sinks_out.push(act.to_dto(id.clone()));
            } else {
                sinks_out.push(SinkRuntimeDto {
                    id: id.clone(),
                    kind: kind.clone(),
                    root: root.clone(),
                    status: "stopped".to_string(),
                    endpoint: None,
                    error: None,
                    metrics: Vec::new(),
                });
            }
        }
        for (id, act) in &self.active_sinks {
            if !seen.contains(id.as_str()) {
                sinks_out.push(act.to_dto(id.clone()));
            }
        }

        let running_n = sinks_out.iter().filter(|s| s.status == "running").count();
        let failed_n = sinks_out.iter().filter(|s| s.status == "failed").count();
        let total_n = sinks_out.len();

        let status = if running_n > 0 && running_n == total_n {
            "running"
        } else if running_n > 0 {
            "partial"
        } else if failed_n > 0 {
            "failed"
        } else {
            "stopped"
        };

        let nodes = self
            .node_summaries
            .iter()
            .cloned()
            .map(|mut n| {
                n.metrics = if n.kind == "subgraph" {
                    self.registry.snapshot_prefixed_metrics(&n.id)
                } else {
                    self.registry.snapshot_metrics(&n.id)
                };
                n
            })
            .collect();

        GraphSummaryDto {
            name: self.name.clone(),
            in_home: self.origin.is_home(),
            source_path: self.origin.path().map(|p| p.display().to_string()),
            autostart: self.autostart,
            status: status.to_string(),
            error: self.last_error.clone(),
            node_count: self.node_count,
            nodes,
            sinks: sinks_out,
        }
    }

    fn stats(&self) -> GraphStatsDto {
        let s = self.summary();
        GraphStatsDto {
            name: s.name,
            status: s.status,
            nodes: s.nodes,
            sinks: s.sinks,
        }
    }
}

fn exclusive_owner_map(parsed: &LogicalGraph) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (owner_id, wiring) in parsed.wiring() {
        for exc in &wiring.exclusive_inputs {
            map.insert(exc.clone(), owner_id.clone());
        }
    }
    map
}

fn compute_node_summaries(
    parsed: &LogicalGraph,
    factories: &GraphRegistry,
    registry: &StatefulRegistry,
) -> (Vec<GraphNodeSummaryDto>, BTreeMap<String, String>) {
    let exclusives = exclusive_owner_map(parsed);
    let mut consumed_by_node: BTreeSet<&str> = BTreeSet::new();
    for w in parsed.wiring().values() {
        for inp in &w.inputs {
            consumed_by_node.insert(inp.as_str());
        }
    }
    let sink_roots: BTreeSet<&str> = parsed
        .config()
        .sinks
        .values()
        .map(|s| s.root.as_str())
        .collect();

    let mut cap_map: HashMap<String, Capabilities> = HashMap::new();
    if let Ok(report) = parsed.explain(factories, registry) {
        for n in report.nodes {
            cap_map.insert(n.id, n.capabilities);
        }
    }

    let mut out: Vec<GraphNodeSummaryDto> = parsed
        .config()
        .nodes
        .iter()
        .map(|(id, spec)| {
            let inputs = parsed
                .wiring()
                .get(id)
                .map(|w| w.inputs.clone())
                .unwrap_or_default();
            let is_terminal = sink_roots.contains(id.as_str()) || !consumed_by_node.contains(id.as_str());
            let exclusive_owner = exclusives.get(id).cloned();
            let caps = cap_map.get(id).copied();
            let raw_writable = caps.is_some_and(|c| c.mutability != Mutability::ReadOnly);
            let writable = raw_writable && exclusive_owner.is_none();
            GraphNodeSummaryDto {
                id: id.clone(),
                kind: spec.kind.clone(),
                inputs,
                is_terminal,
                exclusive_owner,
                writable,
                mutability: caps.map_or_else(String::new, |c| fmt_mutability(c.mutability).to_string()),
                case_semantics: caps.map_or_else(String::new, |c| fmt_case(c.case_semantics)),
                metrics: Vec::new(),
            }
        })
        .collect();

    // Terminal output nodes first, then regular nodes, then exclusive backing nodes last.
    out.sort_by(|a, b| {
        b.is_terminal
            .cmp(&a.is_terminal)
            .then_with(|| a.exclusive_owner.is_some().cmp(&b.exclusive_owner.is_some()))
            .then_with(|| a.id.cmp(&b.id))
    });

    (out, exclusives)
}

#[derive(Clone)]
struct RegistrySnapshot {
    factories: Arc<GraphRegistry>,
    home_root: PathBuf,
    #[cfg(feature = "script")]
    presets: crate::registry::LoadedScriptPresets,
}

impl RegistrySnapshot {
    fn fingerprint(&self, graph: &LogicalGraph, sink_id: &str) -> String {
        sink_subgraph_fingerprint(
            graph,
            sink_id,
            Some(&self.home_root),
            #[cfg(feature = "script")]
            &self.presets,
        )
        .unwrap_or_default()
    }
}

pub struct DaemonState {
    started_at: Instant,
    addr: SocketAddr,
    home: HomeDir,
    webui_enabled: bool,
    registry_snap: SyncRwLock<RegistrySnapshot>,
    #[cfg(feature = "script")]
    script_write_lock: AsyncMutex<()>,
    log_bus: Arc<LogBus>,
    events_tx: broadcast::Sender<DaemonEvent>,
    shutdown_tx: SyncMutex<Option<oneshot::Sender<()>>>,
    instance_id: String,
    pub(super) graphs: AsyncMutex<BTreeMap<String, GraphSlot>>,
}

impl fmt::Debug for DaemonState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonState")
            .field("addr", &self.addr)
            .field("home", &self.home)
            .field("webui_enabled", &self.webui_enabled)
            .finish()
    }
}

impl DaemonState {
    pub fn new(
        addr: SocketAddr,
        home: HomeDir,
        webui_enabled: bool,
        log_bus: Arc<LogBus>,
    ) -> (Arc<Self>, oneshot::Receiver<()>) {
        let (events_tx, _) = broadcast::channel(64);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        #[cfg(feature = "script")]
        let (reg, presets) = build_registry(Some(&home.root));
        #[cfg(not(feature = "script"))]
        let (reg, _) = build_registry(Some(&home.root));
        let snap = RegistrySnapshot {
            factories: Arc::new(reg),
            home_root: home.root.clone(),
            #[cfg(feature = "script")]
            presets,
        };
        let state = Arc::new(Self {
            started_at: Instant::now(),
            addr,
            home,
            webui_enabled,
            registry_snap: SyncRwLock::new(snap),
            #[cfg(feature = "script")]
            script_write_lock: AsyncMutex::new(()),
            log_bus,
            events_tx,
            shutdown_tx: SyncMutex::new(Some(shutdown_tx)),
            instance_id: format!("anymount-daemon-pid-{}", std::process::id()),
            graphs: AsyncMutex::new(BTreeMap::new()),
        });
        (state, shutdown_rx)
    }

    fn registry_snapshot(&self) -> RegistrySnapshot {
        self.registry_snap.read().clone()
    }

    pub(super) fn factories(&self) -> Arc<GraphRegistry> {
        Arc::clone(&self.registry_snap.read().factories)
    }

    #[cfg(feature = "script")]
    async fn reload_script_registry_and_notify(&self) {
        let (reg, presets) = build_registry(Some(&self.home.root));
        let fresh_factories = Arc::new(reg);
        *self.registry_snap.write() = RegistrySnapshot {
            factories: Arc::clone(&fresh_factories),
            home_root: self.home.root.clone(),
            presets,
        };
        {
            let mut map = self.graphs.lock().await;
            for slot in map.values_mut() {
                slot.refresh_metadata(&fresh_factories);
            }
        }
        self.notify_state_changed();
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn home(&self) -> &HomeDir {
        &self.home
    }

    pub fn webui_enabled(&self) -> bool {
        self.webui_enabled
    }

    pub fn log_bus(&self) -> &Arc<LogBus> {
        &self.log_bus
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }

    fn notify_state_changed(&self) {
        let _ = self.events_tx.send(DaemonEvent::StateChanged);
    }

    pub fn trigger_shutdown(&self) {
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(());
        }
    }

    /// Loads all `<home>/graphs/*.toml` metadata into memory and returns graph names marked
    /// `autostart = true`. Fast disk-only scan run before opening the HTTP accept loop so
    /// `/api/v1/graphs` is immediately populated without blocking `/api/v1/health` on slow mounts.
    pub async fn load_home_graphs(self: &Arc<Self>) -> Vec<String> {
        let factories = self.factories();
        let files = self.home.list_graph_files();
        let mut to_autostart = Vec::new();
        let mut map = self.graphs.lock().await;
        for (name, path) in files {
            match fs::read_to_string(&path) {
                Ok(raw) => {
                    let stamp = FileStamp::of(&path);
                    let slot = GraphSlot::new(
                        name.clone(),
                        GraphOrigin::Home(path),
                        raw,
                        stamp,
                        &factories,
                    );
                    if slot.autostart {
                        to_autostart.push(name.clone());
                    }
                    map.insert(name, slot);
                }
                Err(e) => {
                    warn!(graph = %name, error = %e, "Failed to read graph file during boot");
                    let mut slot = GraphSlot::new(
                        name.clone(),
                        GraphOrigin::Home(path),
                        String::new(),
                        None,
                        &factories,
                    );
                    slot.last_error = Some(format!("failed to read file: {e}"));
                    map.insert(name, slot);
                }
            }
        }
        to_autostart
    }

    /// Auto-starts graphs with `autostart = true` in the background after HTTP `serve()` is
    /// already accepting connections; respects `cancel` so shutdown never blocks on boot mounts.
    pub fn spawn_autostart(
        self: &Arc<Self>,
        to_autostart: Vec<String>,
        cancel: CancelToken,
    ) -> JoinHandle<()> {
        let state = Arc::clone(self);
        tokio::spawn(async move {
            for name in to_autostart {
                if cancel.is_cancelled() {
                    break;
                }
                info!(graph = %name, "Auto-starting graph");
                if let Err(e) = state.start_graph(&name, &[]).await {
                    error!(graph = %name, error = %e, "Autostart failed for graph");
                }
            }
        })
    }

    /// Spawns the lightweight background config watcher detecting new/deleted/modified `.toml`
    /// files on disk and automatically hot-reloading active graphs.
    pub fn spawn_file_watcher(self: &Arc<Self>, cancel: CancelToken) -> JoinHandle<()> {
        let state = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(FILE_WATCH_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await; // skip immediate first tick
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        state.poll_disk_changes().await;
                    }
                }
            }
        })
    }

    async fn poll_disk_changes(self: &Arc<Self>) {
        let disk_files: BTreeMap<String, PathBuf> =
            self.home.list_graph_files().into_iter().collect();

        let mut changed_names = Vec::new();
        let mut catalog_changed = false;

        let factories = self.factories();
        {
            let mut map = self.graphs.lock().await;

            // 1. Discover newly added files in `<home>/graphs/`.
            for (name, path) in &disk_files {
                if !map.contains_key(name)
                    && let Ok(raw) = fs::read_to_string(path)
                {
                    let stamp = FileStamp::of(path);
                    info!(graph = %name, "Discovered new graph file in home directory");
                    let slot = GraphSlot::new(
                        name.clone(),
                        GraphOrigin::Home(path.clone()),
                        raw,
                        stamp,
                        &factories,
                    );
                    map.insert(name.clone(), slot);
                    catalog_changed = true;
                }
            }

            // 2. Remove stopped home graphs whose `.toml` file was deleted externally.
            let removed_home: Vec<String> = map
                .iter()
                .filter_map(|(name, slot)| {
                    if slot.origin.is_home()
                        && !disk_files.contains_key(name)
                        && !slot.has_running_sinks()
                    {
                        Some(name.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for name in removed_home {
                info!(graph = %name, "Removed deleted graph file from catalog");
                map.remove(&name);
                catalog_changed = true;
            }

            // 3. Detect modified `.toml` files (both `<home>/graphs/*.toml` and active external files).
            for (name, slot) in map.iter_mut() {
                let Some(path) = slot.origin.path().cloned() else {
                    continue;
                };
                let Some(new_stamp) = FileStamp::of(&path) else {
                    continue;
                };
                if slot.file_stamp != Some(new_stamp) {
                    if slot.has_running_sinks() {
                        changed_names.push(name.clone());
                    } else if let Ok(raw) = fs::read_to_string(&path) {
                        slot.file_stamp = Some(new_stamp);
                        slot.raw_toml = raw;
                        slot.refresh_metadata(&factories);
                        catalog_changed = true;
                    }
                }
            }
        }

        for name in changed_names {
            info!(graph = %name, "Detected external config change; hot-reloading graph");
            if let Err(e) = self.reload_graph(&name, None).await {
                warn!(graph = %name, error = %e, "Auto hot-reload failed");
            }
        }

        if catalog_changed {
            self.notify_state_changed();
        }
    }

    pub async fn health(&self) -> HealthResponse {
        let factories = self.factories();
        let map = self.graphs.lock().await;
        let active_sink_count = map
            .values()
            .flat_map(|g| g.active_sinks.values())
            .filter(|s| s.status == SinkStatus::Running)
            .count();
        HealthResponse {
            version: env!("CARGO_PKG_VERSION").to_string(),
            platform: current_platform().to_string(),
            pid: std::process::id(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            addr: self.addr.to_string(),
            home_dir: self.home.root.display().to_string(),
            home_mode: self.home.mode.as_str().to_string(),
            webui_enabled: self.webui_enabled,
            graph_count: map.len(),
            active_sink_count,
            features: compiled_features().into_iter().map(str::to_string).collect(),
            node_kinds: factories
                .node_kinds()
                .into_iter()
                .map(str::to_string)
                .collect(),
            sink_kinds: factories
                .sink_kinds()
                .into_iter()
                .map(str::to_string)
                .collect(),
        }
    }

    pub fn schema(&self) -> SchemaResponse {
        let reg = self.factories().schema();
        SchemaResponse {
            version: GRAPH_SCHEMA_VERSION,
            platform: current_platform().to_string(),
            features: compiled_features().into_iter().map(str::to_string).collect(),
            archive_formats: reg.archive_formats,
            wasm_plugins: reg.wasm_plugins,
            nodes: reg.nodes,
            sinks: reg.sinks,
        }
    }

    pub fn list_scripts(&self) -> ScriptsResponseDto {
        let scripts_dir = self.home.scripts_dir().display().to_string();
        #[cfg(feature = "script")]
        {
            let snap = self.registry_snapshot();
            let items = snap.presets.list().into_iter().map(preset_to_dto).collect();
            ScriptsResponseDto {
                scripts_dir,
                api_reference: anymount_op_script::SCRIPT_API_QUICK_REF.to_string(),
                presets: items,
            }
        }
        #[cfg(not(feature = "script"))]
        {
            ScriptsResponseDto {
                scripts_dir,
                api_reference: String::new(),
                presets: Vec::new(),
            }
        }
    }

    #[cfg(feature = "script")]
    pub async fn save_script(
        &self,
        id: &str,
        req: SaveScriptRequest,
    ) -> Result<ScriptPresetDto, String> {
        let _guard = self.script_write_lock.lock().await;
        let clean_id = anymount_op_script::validate_preset_id(id)?;
        let path = self.home.script_path(&clean_id)?;
        let parsed = anymount_op_script::parse_preset_source(
            &clean_id,
            &req.source,
            anymount_op_script::PresetOrigin::User(path.clone()),
        )?;
        if parsed.id != clean_id {
            return Err(format!(
                "script //! @id '{}' must match target preset id '{clean_id}'",
                parsed.id
            ));
        }
        write_file_atomic(&path, &req.source)?;
        self.reload_script_registry_and_notify().await;
        Ok(preset_to_dto(&parsed))
    }

    #[cfg(not(feature = "script"))]
    pub async fn save_script(
        &self,
        _id: &str,
        _req: SaveScriptRequest,
    ) -> Result<ScriptPresetDto, String> {
        Err("script feature is not enabled in this build".to_string())
    }

    #[cfg(feature = "script")]
    pub async fn delete_script(&self, id: &str) -> Result<(), String> {
        let _guard = self.script_write_lock.lock().await;
        let clean_id = anymount_op_script::validate_preset_id(id)?;
        let target_path = {
            let snap = self.registry_snapshot();
            match snap.presets.get(&clean_id).map(|p| &p.origin) {
                Some(anymount_op_script::PresetOrigin::User(p)) => p.clone(),
                _ => self.home.script_path(&clean_id)?,
            }
        };
        if !target_path.is_file() {
            return Err(format!(
                "user script preset '{clean_id}' not found in {} (built-in presets cannot be deleted)",
                self.home.scripts_dir().display()
            ));
        }
        fs::remove_file(&target_path)
            .map_err(|e| format!("failed to delete {}: {e}", target_path.display()))?;
        self.reload_script_registry_and_notify().await;
        Ok(())
    }

    #[cfg(not(feature = "script"))]
    pub async fn delete_script(&self, _id: &str) -> Result<(), String> {
        Err("script feature is not enabled in this build".to_string())
    }

    pub async fn graph_stats(&self, name: &str) -> Result<GraphStatsDto, String> {
        let map = self.graphs.lock().await;
        let slot = map
            .get(name)
            .ok_or_else(|| format!("graph '{name}' not found"))?;
        Ok(slot.stats())
    }

    pub fn validate_toml(&self, raw: &str) -> ValidateResponse {
        let factories = self.factories();
        let doc = parse_raw_graph_doc(raw).ok();
        match LogicalGraph::from_toml_str(raw, &factories) {
            Ok(graph) => {
                let autostart = graph.config().autostart;
                let exclusive_nodes = exclusive_owner_map(&graph);
                let reg = StatefulRegistry::new();
                match graph.explain(&factories, &reg) {
                    Ok(_) => ValidateResponse {
                        ok: true,
                        autostart,
                        doc,
                        exclusive_nodes,
                        error: None,
                        error_node: None,
                    },
                    Err(e) => ValidateResponse {
                        ok: false,
                        autostart,
                        doc,
                        exclusive_nodes,
                        error_node: extract_error_node(&e),
                        error: Some(e.to_string()),
                    },
                }
            }
            Err(e) => ValidateResponse {
                ok: false,
                autostart: false,
                doc,
                exclusive_nodes: BTreeMap::new(),
                error_node: extract_error_node(&e),
                error: Some(e.to_string()),
            },
        }
    }

    pub async fn list_graphs(&self) -> Vec<GraphSummaryDto> {
        let map = self.graphs.lock().await;
        map.values().map(GraphSlot::summary).collect()
    }

    pub async fn get_graph(&self, name: &str) -> Result<GraphDetailDto, String> {
        let map = self.graphs.lock().await;
        let slot = map
            .get(name)
            .ok_or_else(|| format!("graph '{name}' not found"))?;
        Ok(GraphDetailDto {
            summary: slot.summary(),
            toml: slot.raw_toml.clone(),
            doc: parse_raw_graph_doc(&slot.raw_toml).ok(),
            exclusive_nodes: slot.exclusive_nodes.clone(),
        })
    }

    /// Atomically writes a graph (including incomplete/WIP drafts; preserving `External` file
    /// origin if applicable). Strict compilation is enforced only when `req.start` or `req.reload`
    /// is requested so users can freely save work-in-progress graphs.
    pub async fn save_graph(
        self: &Arc<Self>,
        name: &str,
        req: SaveGraphRequest,
    ) -> Result<GraphSummaryDto, String> {
        validate_graph_name(name)?;
        let raw_toml = match (req.toml, req.doc) {
            (Some(t), _) => t,
            (None, Some(d)) => render_graph_doc_to_toml(&d)?,
            (None, None) => return Err("request must provide either 'toml' or 'doc'".to_string()),
        };

        let factories = self.factories();
        if req.reload || req.start {
            LogicalGraph::from_toml_str(&raw_toml, &factories).map_err(|e| e.to_string())?;
        }

        // Determine write target: preserve External file path rather than silently forking into home.
        let existing_origin = {
            let map = self.graphs.lock().await;
            map.get(name).map(|s| s.origin.clone())
        };

        let (origin, stamp) = match existing_origin {
            Some(GraphOrigin::External(p)) => {
                write_file_atomic(&p, &raw_toml)?;
                let st = FileStamp::of(&p);
                (GraphOrigin::External(p), st)
            }
            Some(GraphOrigin::Home(p)) => {
                write_file_atomic(&p, &raw_toml)?;
                let st = FileStamp::of(&p);
                (GraphOrigin::Home(p), st)
            }
            Some(GraphOrigin::Inline) | None => {
                let p = self.home.write_graph_atomic(name, &raw_toml)?;
                let st = FileStamp::of(&p);
                (GraphOrigin::Home(p), st)
            }
        };

        let was_running = {
            let mut map = self.graphs.lock().await;
            if let Some(slot) = map.get_mut(name) {
                slot.origin = origin;
                slot.raw_toml = raw_toml.clone();
                slot.file_stamp = stamp;
                slot.refresh_metadata(&factories);
                slot.has_running_sinks()
            } else {
                let slot = GraphSlot::new(
                    name.to_string(),
                    origin,
                    raw_toml.clone(),
                    stamp,
                    &factories,
                );
                map.insert(name.to_string(), slot);
                false
            }
        };

        if req.reload && was_running {
            return self.reload_graph(name, Some(raw_toml)).await;
        }
        if req.start && !was_running {
            return self.start_graph(name, &[]).await;
        }

        self.notify_state_changed();
        let map = self.graphs.lock().await;
        Ok(map[name].summary())
    }

    /// Updates ONLY `[ui.positions]` (or `[subgraphs.<id>.ui.positions]`) without reloading mounts.
    pub async fn save_layout(
        &self,
        name: &str,
        subgraph: Option<&str>,
        positions: BTreeMap<String, NodePosDto>,
    ) -> Result<(), String> {
        let (target_path, patched) = {
            let map = self.graphs.lock().await;
            let slot = map
                .get(name)
                .ok_or_else(|| format!("graph '{name}' not found"))?;
            let patched = patch_toml_layout(&slot.raw_toml, subgraph, &positions)?;
            let target_path = slot.origin.path().cloned();
            (target_path, patched)
        };

        let new_stamp = if let Some(path) = target_path {
            write_file_atomic(&path, &patched)?;
            FileStamp::of(&path)
        } else {
            None
        };

        let mut map = self.graphs.lock().await;
        if let Some(slot) = map.get_mut(name) {
            slot.raw_toml = patched;
            if new_stamp.is_some() {
                slot.file_stamp = new_stamp;
            }
        }
        Ok(())
    }

    /// Stops any active sinks for `name` and removes `<home>/graphs/<name>.toml` (if managed in home).
    pub async fn delete_graph(&self, name: &str) -> Result<(), String> {
        validate_graph_name(name)?;
        let to_stop = {
            let mut map = self.graphs.lock().await;
            let Some(slot) = map.remove(name) else {
                self.home.delete_graph_file(name)?;
                return Err(format!("graph '{name}' not found"));
            };
            let mut handles = Vec::new();
            for (_, mut entry) in slot.active_sinks {
                handles.push(entry.detach_for_shutdown());
            }
            if slot.origin.is_home() {
                self.home.delete_graph_file(name)?;
            }
            handles
        };

        shutdown_detached(to_stop).await;
        self.notify_state_changed();
        Ok(())
    }

    /// Runs an arbitrary graph (external file or inline) in the daemon.
    pub async fn run_graph(
        self: &Arc<Self>,
        req: RunGraphRequest,
    ) -> Result<GraphSummaryDto, String> {
        validate_graph_name(&req.name)?;
        let factories = self.factories();
        let _parsed = LogicalGraph::from_toml_str(&req.toml, &factories)
            .map_err(|e| e.to_string())?;

        let (origin, stamp) = if req.save {
            let p = self.home.write_graph_atomic(&req.name, &req.toml)?;
            let st = FileStamp::of(&p);
            (GraphOrigin::Home(p), st)
        } else if let Some(ref src) = req.source_path {
            let p = PathBuf::from(src);
            let st = FileStamp::of(&p);
            (GraphOrigin::External(p), st)
        } else {
            (GraphOrigin::Inline, None)
        };

        let existing_running = {
            let map = self.graphs.lock().await;
            map.get(&req.name).is_some_and(GraphSlot::has_running_sinks)
        };

        if existing_running {
            if !req.replace {
                return Err(format!(
                    "graph '{}' is already running (pass --replace or run 'anymount reload {}')",
                    req.name, req.name
                ));
            }
            {
                let mut map = self.graphs.lock().await;
                if let Some(slot) = map.get_mut(&req.name) {
                    slot.origin = origin;
                    slot.file_stamp = stamp;
                }
            }
            return self.reload_graph(&req.name, Some(req.toml)).await;
        }

        {
            let mut map = self.graphs.lock().await;
            let slot = GraphSlot::new(
                req.name.clone(),
                origin,
                req.toml,
                stamp,
                &factories,
            );
            map.insert(req.name.clone(), slot);
        }

        self.start_graph(&req.name, &req.sinks).await
    }

    /// Starts all (or selected) sinks of a graph already registered in the daemon.
    pub async fn start_graph(
        self: &Arc<Self>,
        name: &str,
        sink_filter: &[String],
    ) -> Result<GraphSummaryDto, String> {
        let snap = self.registry_snapshot();
        let (registry, target_sinks, parsed) = {
            let mut map = self.graphs.lock().await;
            let slot = map
                .get_mut(name)
                .ok_or_else(|| format!("graph '{name}' not found"))?;
            // Re-read from disk if backed by a file so `start` always picks up latest edits.
            if let Some(path) = slot.origin.path().cloned()
                && let Ok(fresh) = fs::read_to_string(&path)
            {
                slot.raw_toml = fresh;
                slot.file_stamp = FileStamp::of(&path);
                slot.refresh_metadata(&snap.factories);
            }
            let parsed = match LogicalGraph::from_toml_str(&slot.raw_toml, &snap.factories) {
                Ok(g) => {
                    slot.autostart = g.config().autostart;
                    slot.last_error = None;
                    g
                }
                Err(e) => {
                    let msg = e.to_string();
                    slot.last_error = Some(msg.clone());
                    return Err(msg);
                }
            };
            let targets: Vec<String> = if sink_filter.is_empty() {
                parsed.config().sinks.keys().cloned().collect()
            } else {
                for s in sink_filter {
                    if !parsed.config().sinks.contains_key(s) {
                        return Err(format!("sink '{s}' not defined in graph '{name}'"));
                    }
                }
                sink_filter.to_vec()
            };
            if targets.is_empty() {
                return Err(format!("graph '{name}' has no sinks configured"));
            }
            for s in &targets {
                slot.manually_stopped_sinks.remove(s);
            }
            let pending: Vec<String> = targets
                .into_iter()
                .filter(|id| {
                    !matches!(
                        slot.active_sinks.get(id).map(|e| &e.status),
                        Some(SinkStatus::Running)
                    )
                })
                .collect();
            (slot.registry.clone(), pending, parsed)
        };

        let (started, errors) = self
            .start_sinks_batch(name, &parsed, &snap, &registry, target_sinks)
            .await;

        let summary = {
            let mut map = self.graphs.lock().await;
            let Some(slot) = map.get_mut(name) else {
                let cleanup: Vec<_> = started
                    .into_iter()
                    .map(|(_, mut e)| e.detach_for_shutdown())
                    .collect();
                drop(map);
                shutdown_detached(cleanup).await;
                return Err(format!("graph '{name}' was deleted during startup"));
            };
            for (id, entry) in started {
                slot.active_sinks.insert(id, entry);
            }
            slot.last_error = format_sink_errors(&errors);
            slot.summary()
        };

        self.notify_state_changed();
        if !errors.is_empty() && summary.status == "failed" {
            return Err(summary
                .error
                .unwrap_or_else(|| "failed to start sinks".to_string()));
        }
        Ok(summary)
    }

    /// Stops all sinks (or a single `sink_id`) of `name`.
    pub async fn stop_graph(
        &self,
        name: &str,
        sink_id: Option<&str>,
    ) -> Result<GraphSummaryDto, String> {
        let (to_stop, summary_opt) = {
            let mut map = self.graphs.lock().await;
            let slot = map
                .get_mut(name)
                .ok_or_else(|| format!("graph '{name}' not found"))?;
            let mut handles = Vec::new();
            if let Some(sid) = sink_id {
                let mut entry = slot
                    .active_sinks
                    .remove(sid)
                    .ok_or_else(|| format!("sink '{sid}' is not active in graph '{name}'"))?;
                slot.manually_stopped_sinks.insert(sid.to_string());
                handles.push(entry.detach_for_shutdown());
            } else {
                let keys: Vec<String> = slot.active_sinks.keys().cloned().collect();
                for k in keys {
                    if let Some(mut entry) = slot.active_sinks.remove(&k) {
                        handles.push(entry.detach_for_shutdown());
                    }
                }
                slot.manually_stopped_sinks.clear();
                slot.last_error = None;
            }
            let drop_slot = !slot.origin.is_home() && slot.active_sinks.is_empty();
            let summary = slot.summary();
            if drop_slot {
                map.remove(name);
            }
            (handles, summary)
        };

        shutdown_detached(to_stop).await;
        self.notify_state_changed();
        Ok(summary_opt)
    }

    /// Stops every active graph (used by `anymount stop --all`).
    pub async fn stop_all_graphs(&self) -> usize {
        let names: Vec<String> = {
            let map = self.graphs.lock().await;
            map.iter()
                .filter(|(_, s)| !s.active_sinks.is_empty())
                .map(|(n, _)| n.clone())
                .collect()
        };
        let mut count = 0usize;
        for name in names {
            if self.stop_graph(&name, None).await.is_ok() {
                count += 1;
            }
        }
        count
    }

    /// Diff-based hot-reload: validates new TOML first, preserves unchanged running sinks with
    /// zero downtime, respects manually stopped sinks, shuts down removed/changed sinks, and
    /// starts newly added or changed sinks.
    pub async fn reload_graph(
        self: &Arc<Self>,
        name: &str,
        new_toml: Option<String>,
    ) -> Result<GraphSummaryDto, String> {
        let (candidate_toml, stamp) = {
            let map = self.graphs.lock().await;
            let slot = map
                .get(name)
                .ok_or_else(|| format!("graph '{name}' not found"))?;
            if let Some(raw) = new_toml {
                (raw, slot.file_stamp)
            } else if let Some(path) = slot.origin.path() {
                let raw = fs::read_to_string(path)
                    .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
                (raw, FileStamp::of(path))
            } else {
                (slot.raw_toml.clone(), None)
            }
        };

        let snap = self.registry_snapshot();
        let parsed = LogicalGraph::from_toml_str(&candidate_toml, &snap.factories)
            .map_err(|e| e.to_string())?;

        let (to_stop, to_start, registry) = {
            let mut map = self.graphs.lock().await;
            let slot = map
                .get_mut(name)
                .ok_or_else(|| format!("graph '{name}' not found"))?;
            slot.raw_toml = candidate_toml;
            slot.file_stamp = stamp;
            slot.refresh_metadata(&snap.factories);

            let mut stop_handles = Vec::new();
            let mut start_ids = Vec::new();
            let new_ids: BTreeSet<String> = parsed.config().sinks.keys().cloned().collect();

            // Prune deleted sink IDs from manually_stopped_sinks.
            slot.manually_stopped_sinks
                .retain(|id| new_ids.contains(id));

            // Stop removed sinks or sinks whose subgraph fingerprint changed.
            let old_ids: Vec<String> = slot.active_sinks.keys().cloned().collect();
            for old_id in old_ids {
                let keep = if new_ids.contains(&old_id) {
                    let new_fp = snap.fingerprint(&parsed, &old_id);
                    slot.active_sinks.get(&old_id).is_some_and(|e| {
                        e.status == SinkStatus::Running && e.fingerprint == new_fp
                    })
                } else {
                    false
                };
                if !keep && let Some(mut removed) = slot.active_sinks.remove(&old_id) {
                    stop_handles.push(removed.detach_for_shutdown());
                }
            }

            // Start every non-manually-stopped sink in new_graph that isn't kept running.
            for id in parsed.config().sinks.keys() {
                if !slot.active_sinks.contains_key(id) && !slot.manually_stopped_sinks.contains(id)
                {
                    start_ids.push(id.clone());
                }
            }

            (stop_handles, start_ids, slot.registry.clone())
        };

        shutdown_detached(to_stop).await;

        let (started, errors) = self
            .start_sinks_batch(name, &parsed, &snap, &registry, to_start)
            .await;

        let summary = {
            let mut map = self.graphs.lock().await;
            let slot = map
                .get_mut(name)
                .ok_or_else(|| format!("graph '{name}' disappeared during reload"))?;
            for (id, entry) in started {
                slot.active_sinks.insert(id, entry);
            }
            if let Some(err_str) = format_sink_errors(&errors) {
                slot.last_error = Some(err_str);
            }
            slot.summary()
        };

        self.notify_state_changed();
        Ok(summary)
    }

    async fn start_sinks_batch(
        self: &Arc<Self>,
        graph_name: &str,
        parsed: &LogicalGraph,
        snap: &RegistrySnapshot,
        registry: &Arc<StatefulRegistry>,
        sink_ids: Vec<String>,
    ) -> (Vec<(String, ActiveSinkEntry)>, Vec<(String, String)>) {
        let mut started = Vec::with_capacity(sink_ids.len());
        let mut errors = Vec::new();
        for sink_id in sink_ids {
            let cancel = CancelToken::new();
            let fp = snap.fingerprint(parsed, &sink_id);
            match start_sink(
                parsed,
                &sink_id,
                &snap.factories,
                registry,
                cancel.clone(),
                &self.instance_id,
            )
            .await
            {
                Ok(s) => {
                    let watcher = self.spawn_external_unmount_watcher(
                        graph_name.to_string(),
                        sink_id.clone(),
                        s.running.external_close_fut(),
                    );
                    started.push((
                        sink_id,
                        ActiveSinkEntry {
                            kind: s.kind,
                            root_id: s.root_id,
                            endpoint: Some(s.endpoint),
                            fingerprint: fp,
                            status: SinkStatus::Running,
                            cancel,
                            running: Some(s.running),
                            watcher,
                        },
                    ));
                }
                Err(err) => {
                    let spec = &parsed.config().sinks[&sink_id];
                    errors.push((sink_id.clone(), err.clone()));
                    started.push((
                        sink_id,
                        ActiveSinkEntry {
                            kind: spec.kind.clone(),
                            root_id: spec.root.clone(),
                            endpoint: None,
                            fingerprint: fp,
                            status: SinkStatus::Failed(err),
                            cancel,
                            running: None,
                            watcher: None,
                        },
                    ));
                }
            }
        }
        (started, errors)
    }

    pub async fn shutdown_all(&self) {
        let to_stop = {
            let mut map = self.graphs.lock().await;
            let mut handles = Vec::new();
            for slot in map.values_mut() {
                let keys: Vec<String> = slot.active_sinks.keys().cloned().collect();
                for k in keys {
                    if let Some(mut entry) = slot.active_sinks.remove(&k) {
                        handles.push(entry.detach_for_shutdown());
                    }
                }
            }
            handles
        };
        shutdown_detached(to_stop).await;
    }

    fn spawn_external_unmount_watcher(
        self: &Arc<Self>,
        graph_name: String,
        sink_id: String,
        close_fut: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
    ) -> Option<JoinHandle<()>> {
        let fut = close_fut?;
        let state = Arc::clone(self);
        Some(tokio::spawn(async move {
            fut.await;
            let handle = {
                let mut map = state.graphs.lock().await;
                let Some(slot) = map.get_mut(&graph_name) else {
                    return;
                };
                let Some(entry) = slot.active_sinks.get_mut(&sink_id) else {
                    return;
                };
                if entry.status != SinkStatus::Running {
                    return;
                }
                entry.status = SinkStatus::Unmounted;
                entry.endpoint = None;
                entry.watcher = None;
                let running = entry.running.take();
                (entry.cancel.clone(), running)
            };
            info!(graph = %graph_name, sink = %sink_id, "OS mount sink unmounted externally");
            handle.0.cancel();
            if let Some(r) = handle.1 {
                r.shutdown().await;
            }
            state.notify_state_changed();
        }))
    }
}

fn current_platform() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "other"
    }
}

fn format_sink_errors(errors: &[(String, String)]) -> Option<String> {
    if errors.is_empty() {
        return None;
    }
    Some(
        errors
            .iter()
            .map(|(id, e)| format!("{id}: {e}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

async fn shutdown_detached(handles: Vec<(CancelToken, Option<RunningSink>)>) {
    for (cancel, _) in &handles {
        cancel.cancel();
    }
    for (_, running) in handles {
        if let Some(r) = running {
            r.shutdown().await;
        }
    }
}

#[cfg(feature = "script")]
fn format_magic_display(bytes: &[u8]) -> String {
    if !bytes.is_empty()
        && bytes
            .iter()
            .all(|&b| (b.is_ascii_graphic() || b == b' ') && b != b'"' && b != b'\\')
    {
        format!("\"{}\"", String::from_utf8_lossy(bytes))
    } else {
        let mut s = String::from("0x");
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut s, "{b:02X}");
        }
        s
    }
}

#[cfg(feature = "script")]
fn preset_to_dto(p: &anymount_op_script::ScriptPreset) -> ScriptPresetDto {
    ScriptPresetDto {
        id: p.id.clone(),
        name: p.name.clone(),
        description: p.description.clone(),
        suffixes: p.suffixes.clone(),
        magics: p.magics.iter().map(|m| format_magic_display(m)).collect(),
        origin: p.origin.as_str().to_string(),
        source: p.source.clone(),
    }
}
