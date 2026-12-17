//! Open-registry declarative TOML graph DSL, DAG/exclusivity validator,
//! type-erased [`StatefulRegistry`], and per-Sink execution compiler for AnyMount.
//!
//! `anymount-graph` has **zero** compile-time dependency on any concrete source,
//! operator, or sink crate. Built-in crates and external third-party crates alike
//! register [`NodeFactory`] and [`SinkFactory`] implementations into a
//! [`GraphRegistry`], making custom Rust nodes first-class citizens in TOML graphs.

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::fmt;
use std::marker::PhantomData;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anymount_core::{Capabilities, FsNode, NodeKey, SinkExecModel};
use bytesize::ByteSize;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::de::DeserializeOwned;

pub mod schema;

pub use schema::{
    ArchiveFormatInfo, MetricUnit, MetricValue, NodeCategory, NodeDescriptor, NodeMetric,
    NodeMetrics, ParamDefault, ParamDescriptor, ParamKind, ParamOption, PortModel, RegistrySchema,
    SinkDescriptor, WasmPluginInfo, fmt_exec_model, format_bytes, hit_rate_percent,
};
pub use toml;

/// Current supported graph TOML schema version.
pub const GRAPH_SCHEMA_VERSION: u32 = 1;

fn default_version() -> u32 {
    GRAPH_SCHEMA_VERSION
}

/// Errors produced while parsing, validating, or compiling an AnyMount graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    TomlParse(String),
    UnsupportedVersion(u32),
    UnknownNodeKind { node: String, kind: String },
    UnknownSinkKind { sink: String, kind: String },
    UnknownSubgraph { node: String, subgraph: String },
    SubgraphCycle(Vec<String>),
    UnknownNodeRef { from: String, target: String },
    UnknownSinkRoot { sink: String, root: String },
    UnknownSink(String),
    UnknownNode(String),
    CycleDetected(Vec<String>),
    ExclusiveInputViolation { input: String, holders: Vec<String> },
    InvalidParam { id: String, detail: String },
    EnvVarMissing { name: String },
    RuntimeInit { node: String, detail: String },
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TomlParse(msg) => write!(f, "TOML parse error: {msg}"),
            Self::UnsupportedVersion(v) => {
                write!(
                    f,
                    "unsupported graph schema version {v} (expected {GRAPH_SCHEMA_VERSION})"
                )
            }
            Self::UnknownNodeKind { node, kind } => {
                write!(
                    f,
                    "node '{node}' uses unregistered type '{kind}' (missing plugin or feature?)"
                )
            }
            Self::UnknownSinkKind { sink, kind } => {
                write!(
                    f,
                    "sink '{sink}' uses unregistered type '{kind}' (missing plugin or feature?)"
                )
            }
            Self::UnknownSubgraph { node, subgraph } => {
                write!(
                    f,
                    "node '{node}' references unknown subgraph '{subgraph}'"
                )
            }
            Self::SubgraphCycle(cycle) => {
                write!(
                    f,
                    "subgraph definitions contain a recursive cycle: {}",
                    cycle.join(" -> ")
                )
            }
            Self::UnknownNodeRef { from, target } => {
                write!(f, "node '{from}' references unknown upstream node '{target}'")
            }
            Self::UnknownSinkRoot { sink, root } => {
                write!(f, "sink '{sink}' references unknown root node '{root}'")
            }
            Self::UnknownSink(s) => write!(f, "unknown sink '{s}'"),
            Self::UnknownNode(n) => write!(f, "unknown node '{n}'"),
            Self::CycleDetected(cycle) => {
                write!(f, "graph contains a dependency cycle: {}", cycle.join(" -> "))
            }
            Self::ExclusiveInputViolation { input, holders } => {
                write!(
                    f,
                    "exclusive upstream node '{input}' cannot be shared across multiple references: {}",
                    holders.join(", ")
                )
            }
            Self::InvalidParam { id, detail } => {
                write!(f, "invalid parameter on '{id}': {detail}")
            }
            Self::EnvVarMissing { name } => {
                write!(f, "missing environment variable referenced as ${{env:{name}}}")
            }
            Self::RuntimeInit { node, detail } => {
                write!(f, "failed to initialize runtime state for '{node}': {detail}")
            }
        }
    }
}

impl GraphError {
    pub fn invalid_param(id: &str, detail: impl Into<String>) -> Self {
        Self::InvalidParam {
            id: id.to_string(),
            detail: detail.into(),
        }
    }
}

impl std::error::Error for GraphError {}

/// Promoted parameter binding on a `[subgraphs.<id>.params.<name>]` definition.
#[derive(Debug, Clone, Deserialize)]
pub struct SubgraphParamSpec {
    /// Dotted target inside this subgraph: `<inner_node_id>.<param_key>`.
    pub target: String,
    /// Optional default value applied when an instance does not override this parameter.
    #[serde(default)]
    pub default: Option<toml::Value>,
}

/// Self-contained reusable macro subgraph definition (`[subgraphs.<id>]`), flattened at graph
/// compile time with zero runtime overhead.
#[derive(Debug, Clone, Deserialize)]
pub struct SubgraphDef {
    /// Ordered input port names (referenced inside inner nodes as `"$<port>"`).
    #[serde(default)]
    pub inputs: Vec<String>,
    /// Inner node ID whose VFS becomes the output of any instance of this subgraph.
    pub output: String,
    /// Named promoted parameters exposed on subgraph instances.
    #[serde(default)]
    pub params: BTreeMap<String, SubgraphParamSpec>,
    /// Internal nodes (may themselves instantiate nested `type = "subgraph"` definitions).
    #[serde(default)]
    pub nodes: BTreeMap<String, RawNodeSpec>,
    /// Passthrough UI metadata (node positions inside the subgraph canvas).
    #[serde(default)]
    pub ui: Option<toml::Value>,
}

/// Raw TOML configuration schema (open to any registered node/sink `type`).
#[derive(Debug, Clone, Deserialize)]
pub struct GraphConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    /// When stored in `<home>/graphs/*.toml`, whether the daemon mounts this graph on boot.
    #[serde(default)]
    pub autostart: bool,
    /// Self-contained reusable macro subgraph definitions.
    #[serde(default)]
    pub subgraphs: BTreeMap<String, SubgraphDef>,
    #[serde(default)]
    pub nodes: BTreeMap<String, RawNodeSpec>,
    #[serde(default)]
    pub sinks: BTreeMap<String, RawSinkSpec>,
    /// Passthrough UI metadata (e.g. node positions in a visual editor).
    #[serde(default)]
    pub ui: Option<toml::Value>,
}

/// Raw `[nodes.<id>]` entry with its `type` discriminant and remaining parameters.
#[derive(Debug, Clone, Deserialize)]
pub struct RawNodeSpec {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub params: toml::Table,
}

/// Raw `[sinks.<id>]` entry with its `type`, `root` node ID, and remaining parameters.
#[derive(Debug, Clone, Deserialize)]
pub struct RawSinkSpec {
    #[serde(rename = "type")]
    pub kind: String,
    pub root: String,
    #[serde(flatten)]
    pub params: toml::Table,
}

/// Upstream dependency and exclusivity declaration returned by [`NodeFactory::inspect`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeWiring {
    /// Upstream node IDs consumed by this node (in declaration order; duplicates preserved so
    /// accidental self-aliasing against `exclusive_inputs` is detected).
    pub inputs: Vec<String>,
    /// Subset of upstream node IDs that MUST have total reference count == 1 across the entire
    /// graph (all node inputs + all sink roots). Used e.g. by `overlay.upper` to guarantee no
    /// sibling node or sink can bypass Overlay's `CommitLock`.
    pub exclusive_inputs: Vec<String>,
}

impl NodeWiring {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn single(input: impl Into<String>) -> Self {
        Self {
            inputs: vec![input.into()],
            exclusive_inputs: Vec::new(),
        }
    }
}

/// Type-erased, cross-Sink shared stateful resource registry.
///
/// When multiple Sinks (e.g. Dokany `SyncThreadPool` + WebDAV `AsyncEventLoop`) compile the
/// same [`LogicalGraph`], each Sink gets its own execution-bound [`FsNode`] tree while
/// sharing stateful pools (such as `IocpReactor`, `BlockCachePool`, `MetaCacheState`,
/// `ArchivePool`, `OverlayState`, or any third-party custom state `T`) through this registry.
///
/// Entries are keyed by `(TypeId::of::<T>(), key)`, so distinct crates/types never collide.
#[derive(Default)]
struct StatefulInner {
    entries: HashMap<(TypeId, String), Arc<dyn Any + Send + Sync>>,
    metrics: BTreeMap<String, Arc<dyn NodeMetrics>>,
}

pub struct StatefulRegistry {
    inner: Mutex<StatefulInner>,
}

impl fmt::Debug for StatefulRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let g = self.inner.lock();
        f.debug_struct("StatefulRegistry")
            .field("entry_count", &g.entries.len())
            .field("observable_count", &g.metrics.len())
            .finish()
    }
}

impl Default for StatefulRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl StatefulRegistry {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(StatefulInner::default()),
        }
    }

    /// Return an existing shared `Arc<T>` for `key`, or initialize and store one.
    ///
    /// Note: `init` must not re-enter this [`StatefulRegistry`] on the same thread.
    pub fn get_or_init_arc<T>(
        &self,
        key: impl Into<String>,
        init: impl FnOnce() -> Arc<T>,
    ) -> Arc<T>
    where
        T: Send + Sync + 'static,
    {
        match self.get_or_try_init_arc::<T, Infallible>(key, || Ok(init())) {
            Ok(v) => v,
            Err(never) => match never {},
        }
    }

    /// Fallible variant of [`Self::get_or_init_arc`].
    ///
    /// Note: `init` must not re-enter this [`StatefulRegistry`] on the same thread.
    pub fn get_or_try_init_arc<T, E>(
        &self,
        key: impl Into<String>,
        init: impl FnOnce() -> Result<Arc<T>, E>,
    ) -> Result<Arc<T>, E>
    where
        T: Send + Sync + 'static,
    {
        let map_key = (TypeId::of::<T>(), key.into());
        let mut guard = self.inner.lock();
        if let Some(existing) = guard.entries.get(&map_key) {
            return Ok(Arc::clone(existing)
                .downcast::<T>()
                .expect("StatefulRegistry TypeId key guarantees exact type"));
        }
        let created = init()?;
        let erased: Arc<dyn Any + Send + Sync> = Arc::clone(&created) as Arc<dyn Any + Send + Sync>;
        guard.entries.insert(map_key, erased);
        Ok(created)
    }

    /// Like [`Self::get_or_init_arc`], and also registers `T` as the live [`NodeMetrics`]
    /// provider for `node_id`.
    pub fn get_or_init_observable<T>(
        &self,
        node_id: impl Into<String>,
        init: impl FnOnce() -> Arc<T>,
    ) -> Arc<T>
    where
        T: NodeMetrics + Send + Sync + 'static,
    {
        match self.get_or_try_init_observable::<T, Infallible>(node_id, || Ok(init())) {
            Ok(v) => v,
            Err(never) => match never {},
        }
    }

    /// Fallible variant of [`Self::get_or_init_observable`].
    pub fn get_or_try_init_observable<T, E>(
        &self,
        node_id: impl Into<String>,
        init: impl FnOnce() -> Result<Arc<T>, E>,
    ) -> Result<Arc<T>, E>
    where
        T: NodeMetrics + Send + Sync + 'static,
    {
        let id = node_id.into();
        let map_key = (TypeId::of::<T>(), id.clone());
        let mut guard = self.inner.lock();
        if let Some(existing) = guard.entries.get(&map_key) {
            let typed = Arc::clone(existing)
                .downcast::<T>()
                .expect("StatefulRegistry TypeId key guarantees exact type");
            guard
                .metrics
                .insert(id, Arc::clone(&typed) as Arc<dyn NodeMetrics>);
            return Ok(typed);
        }
        let created = init()?;
        let erased: Arc<dyn Any + Send + Sync> = Arc::clone(&created) as Arc<dyn Any + Send + Sync>;
        let observable: Arc<dyn NodeMetrics> = Arc::clone(&created) as Arc<dyn NodeMetrics>;
        guard.entries.insert(map_key, erased);
        guard.metrics.insert(id, observable);
        Ok(created)
    }

    /// Clears registered metric bindings without dropping preserved stateful entries (`MemFs`,
    /// `Overlay`, caches). Call right before re-compiling a graph after edits so removed or
    /// type-changed nodes never report stale ghost metrics.
    pub fn clear_metrics(&self) {
        self.inner.lock().metrics.clear();
    }

    /// Snapshots live runtime metrics for a single node ID (empty if stateless or not initialized).
    pub fn snapshot_metrics(&self, node_id: &str) -> Vec<NodeMetric> {
        let provider = self.inner.lock().metrics.get(node_id).cloned();
        provider.map_or_else(Vec::new, |p| p.snapshot_metrics())
    }

    /// Snapshots live metrics for all expanded child nodes whose ID starts with `"{prefix}/"`
    /// (e.g. stateful operators inside a subgraph instance), prefixing metric keys & labels with
    /// the inner child ID.
    pub fn snapshot_prefixed_metrics(&self, prefix: &str) -> Vec<NodeMetric> {
        let needle = format!("{prefix}/");
        let providers: Vec<(String, Arc<dyn NodeMetrics>)> = {
            let g = self.inner.lock();
            g.metrics
                .iter()
                .filter_map(|(k, v)| {
                    k.strip_prefix(&needle)
                        .map(|inner| (inner.to_string(), Arc::clone(v)))
                })
                .collect()
        };
        let mut out = Vec::new();
        for (inner, provider) in providers {
            for mut m in provider.snapshot_metrics() {
                m.key = format!("{inner}.{}", m.key);
                m.label = format!("{inner}: {}", m.label);
                out.push(m);
            }
        }
        out
    }
}

/// Compilation context passed to [`NodeFactory::build`].
pub struct BuildCtx<'a> {
    pub node_id: &'a str,
    pub exec_model: SinkExecModel,
    pub registry: &'a StatefulRegistry,
    compiled: &'a HashMap<String, Arc<dyn FsNode>>,
}

impl fmt::Debug for BuildCtx<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuildCtx")
            .field("node_id", &self.node_id)
            .field("exec_model", &self.exec_model)
            .field("compiled_count", &self.compiled.len())
            .finish()
    }
}

impl<'a> BuildCtx<'a> {
    /// Fetch an already-compiled upstream node referenced in [`NodeWiring::inputs`].
    pub fn input(&self, id: &str) -> Result<Arc<dyn FsNode>, GraphError> {
        self.compiled
            .get(id)
            .cloned()
            .ok_or_else(|| GraphError::UnknownNodeRef {
                from: self.node_id.to_string(),
                target: id.to_string(),
            })
    }
}

/// Extension point for registering a VFS source or operator node kind into [`GraphRegistry`].
pub trait NodeFactory: Send + Sync + fmt::Debug {
    /// TOML `type = "<kind>"` identifier handled by this factory.
    fn kind(&self) -> &str;

    /// Self-describing metadata (category, port model, parameters) for CLI/WebUI/Agent introspection.
    fn descriptor(&self) -> NodeDescriptor {
        NodeDescriptor::fallback(self.kind())
    }

    /// Validate parameters and declare upstream node references & exclusivity rules.
    fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError>;

    /// Build a concrete [`FsNode`] bound to `ctx.exec_model`, sharing cross-Sink state in
    /// `ctx.registry`.
    fn build(
        &self,
        ctx: &BuildCtx<'_>,
        params: &toml::Table,
    ) -> Result<Arc<dyn FsNode>, GraphError>;
}

/// Extension point for registering a mount Sink kind into [`GraphRegistry`].
pub trait SinkFactory: Send + Sync + fmt::Debug {
    /// TOML `type = "<kind>"` identifier handled by this sink factory.
    fn kind(&self) -> &str;

    /// Execution model required by this sink (`SyncThreadPool` or `AsyncEventLoop`).
    fn exec_model(&self) -> SinkExecModel;

    /// Self-describing metadata (platform, parameters) for CLI/WebUI/Agent introspection.
    fn descriptor(&self) -> SinkDescriptor {
        SinkDescriptor::fallback(self.kind(), self.exec_model())
    }

    /// Validate sink-specific parameters (beyond `type` and `root`).
    fn validate(&self, sink_id: &str, params: &toml::Table) -> Result<(), GraphError>;
}

struct ParsedNodeFactory<P, V, FParse, FBuild> {
    kind: &'static str,
    parse: FParse,
    build: FBuild,
    _marker: PhantomData<fn() -> (P, V)>,
}

impl<P, V, FParse, FBuild> fmt::Debug for ParsedNodeFactory<P, V, FParse, FBuild> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedNodeFactory")
            .field("kind", &self.kind)
            .finish()
    }
}

impl<P, V, FParse, FBuild> NodeFactory for ParsedNodeFactory<P, V, FParse, FBuild>
where
    P: DeserializeOwned + 'static,
    V: 'static,
    FParse: Fn(&str, P) -> Result<(NodeWiring, V), GraphError> + Send + Sync + 'static,
    FBuild: Fn(&BuildCtx<'_>, V) -> Result<Arc<dyn FsNode>, GraphError> + Send + Sync + 'static,
{
    fn kind(&self) -> &str {
        self.kind
    }

    fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
        let p: P = deserialize_params(node_id, params)?;
        (self.parse)(node_id, p).map(|(wiring, _)| wiring)
    }

    fn build(
        &self,
        ctx: &BuildCtx<'_>,
        params: &toml::Table,
    ) -> Result<Arc<dyn FsNode>, GraphError> {
        let p: P = deserialize_params(ctx.node_id, params)?;
        let (_, validated) = (self.parse)(ctx.node_id, p)?;
        (self.build)(ctx, validated)
    }
}

struct TypedSinkFactory<P, FVal> {
    kind: &'static str,
    exec_model: SinkExecModel,
    validate: FVal,
    _marker: PhantomData<fn() -> P>,
}

impl<P, FVal> fmt::Debug for TypedSinkFactory<P, FVal> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedSinkFactory")
            .field("kind", &self.kind)
            .field("exec_model", &self.exec_model)
            .finish()
    }
}

impl<P, FVal> SinkFactory for TypedSinkFactory<P, FVal>
where
    P: DeserializeOwned + 'static,
    FVal: Fn(&str, P) -> Result<(), GraphError> + Send + Sync + 'static,
{
    fn kind(&self) -> &str {
        self.kind
    }

    fn exec_model(&self) -> SinkExecModel {
        self.exec_model
    }

    fn validate(&self, sink_id: &str, params: &toml::Table) -> Result<(), GraphError> {
        let p: P = deserialize_params(sink_id, params)?;
        (self.validate)(sink_id, p)
    }
}

/// Open registry mapping TOML `type = "..."` strings to [`NodeFactory`] and [`SinkFactory`]
/// implementations, together with their self-describing parameter schemas.
#[derive(Debug, Default, Clone)]
pub struct GraphRegistry {
    nodes: BTreeMap<String, Arc<dyn NodeFactory>>,
    sinks: BTreeMap<String, Arc<dyn SinkFactory>>,
    node_descriptors: BTreeMap<String, NodeDescriptor>,
    sink_descriptors: BTreeMap<String, SinkDescriptor>,
    archive_formats: Vec<ArchiveFormatInfo>,
    wasm_plugins: Vec<WasmPluginInfo>,
}

impl GraphRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_node<F: NodeFactory + 'static>(&mut self, factory: F) -> &mut Self {
        self.nodes
            .insert(factory.kind().to_string(), Arc::new(factory));
        self
    }

    /// Attach or override the [`NodeDescriptor`] for a registered node kind.
    pub fn describe_node(&mut self, descriptor: NodeDescriptor) -> &mut Self {
        self.node_descriptors
            .insert(descriptor.kind.clone(), descriptor);
        self
    }

    /// Register a node kind with a single shared `parse` step (returning `(NodeWiring, V)`) used
    /// by both `inspect` and `build`, eliminating duplicate parameter deserialization & validation.
    pub fn register_parsed_node<P, V, FParse, FBuild>(
        &mut self,
        kind: &'static str,
        parse: FParse,
        build: FBuild,
    ) -> &mut Self
    where
        P: DeserializeOwned + 'static,
        V: 'static,
        FParse: Fn(&str, P) -> Result<(NodeWiring, V), GraphError> + Send + Sync + 'static,
        FBuild: Fn(&BuildCtx<'_>, V) -> Result<Arc<dyn FsNode>, GraphError> + Send + Sync + 'static,
    {
        self.register_node(ParsedNodeFactory {
            kind,
            parse,
            build,
            _marker: PhantomData,
        })
    }

    /// Register a node kind whose TOML parameters `P` require no extra parsed intermediate state.
    pub fn register_typed_node<P, FWiring, FBuild>(
        &mut self,
        kind: &'static str,
        wiring: FWiring,
        build: FBuild,
    ) -> &mut Self
    where
        P: DeserializeOwned + 'static,
        FWiring: Fn(&str, &P) -> Result<NodeWiring, GraphError> + Send + Sync + 'static,
        FBuild: Fn(&BuildCtx<'_>, P) -> Result<Arc<dyn FsNode>, GraphError> + Send + Sync + 'static,
    {
        self.register_parsed_node(kind, move |id, p: P| Ok((wiring(id, &p)?, p)), build)
    }

    pub fn with_node<F: NodeFactory + 'static>(mut self, factory: F) -> Self {
        self.register_node(factory);
        self
    }

    pub fn register_sink<F: SinkFactory + 'static>(&mut self, factory: F) -> &mut Self {
        self.sinks
            .insert(factory.kind().to_string(), Arc::new(factory));
        self
    }

    /// Attach or override the [`SinkDescriptor`] for a registered sink kind.
    pub fn describe_sink(&mut self, descriptor: SinkDescriptor) -> &mut Self {
        self.sink_descriptors
            .insert(descriptor.kind.clone(), descriptor);
        self
    }

    /// Register a sink kind with automatic TOML parameter deserialization into `P`.
    pub fn register_typed_sink<P, FVal>(
        &mut self,
        kind: &'static str,
        exec_model: SinkExecModel,
        validate: FVal,
    ) -> &mut Self
    where
        P: DeserializeOwned + 'static,
        FVal: Fn(&str, P) -> Result<(), GraphError> + Send + Sync + 'static,
    {
        self.register_sink(TypedSinkFactory {
            kind,
            exec_model,
            validate,
            _marker: PhantomData,
        })
    }

    pub fn with_sink<F: SinkFactory + 'static>(mut self, factory: F) -> Self {
        self.register_sink(factory);
        self
    }

    /// Record the archive format drivers registered under the `"unpack"` operator.
    pub fn register_archive_formats(&mut self, formats: Vec<ArchiveFormatInfo>) -> &mut Self {
        self.archive_formats = formats;
        self
    }

    /// Record the discovered WASM transcoding plugins exposed by the `"wasm"` operator.
    pub fn register_wasm_plugins(&mut self, plugins: Vec<WasmPluginInfo>) -> &mut Self {
        self.wasm_plugins = plugins;
        self
    }

    pub fn node_factory(&self, kind: &str) -> Option<&Arc<dyn NodeFactory>> {
        self.nodes.get(kind)
    }

    pub fn sink_factory(&self, kind: &str) -> Option<&Arc<dyn SinkFactory>> {
        self.sinks.get(kind)
    }

    /// Sorted list of all registered node `type` names.
    pub fn node_kinds(&self) -> Vec<&str> {
        self.nodes.keys().map(String::as_str).collect()
    }

    /// Sorted list of all registered sink `type` names.
    pub fn sink_kinds(&self) -> Vec<&str> {
        self.sinks.keys().map(String::as_str).collect()
    }

    /// Returns the self-describing schema for `kind` if registered as a node.
    pub fn node_descriptor(&self, kind: &str) -> Option<NodeDescriptor> {
        let factory = self.nodes.get(kind)?;
        Some(
            self.node_descriptors
                .get(kind)
                .cloned()
                .unwrap_or_else(|| factory.descriptor()),
        )
    }

    /// Returns the self-describing schema for `kind` if registered as a sink.
    pub fn sink_descriptor(&self, kind: &str) -> Option<SinkDescriptor> {
        let factory = self.sinks.get(kind)?;
        Some(
            self.sink_descriptors
                .get(kind)
                .cloned()
                .unwrap_or_else(|| factory.descriptor()),
        )
    }

    /// Descriptors for all registered node kinds (sorted by category: sources first, then kind).
    pub fn node_descriptors(&self) -> Vec<NodeDescriptor> {
        let mut list: Vec<NodeDescriptor> = self
            .nodes
            .iter()
            .map(|(k, f)| {
                self.node_descriptors
                    .get(k)
                    .cloned()
                    .unwrap_or_else(|| f.descriptor())
            })
            .collect();
        list.sort_by(|a, b| {
            let cat_rank = |c: NodeCategory| match c {
                NodeCategory::Source => 0u8,
                NodeCategory::Operator => 1u8,
            };
            cat_rank(a.category)
                .cmp(&cat_rank(b.category))
                .then_with(|| a.kind.cmp(&b.kind))
        });
        list
    }

    /// Descriptors for all registered sink kinds (sorted by kind).
    pub fn sink_descriptors(&self) -> Vec<SinkDescriptor> {
        self.sinks
            .iter()
            .map(|(k, f)| {
                self.sink_descriptors
                    .get(k)
                    .cloned()
                    .unwrap_or_else(|| f.descriptor())
            })
            .collect()
    }

    /// Registered archive formats exposed by the `"unpack"` node.
    pub fn archive_formats(&self) -> &[ArchiveFormatInfo] {
        &self.archive_formats
    }

    /// Discovered external WASM plugins exposed by the `"wasm"` node.
    pub fn wasm_plugins(&self) -> &[WasmPluginInfo] {
        &self.wasm_plugins
    }

    /// Complete schema snapshot of all registered nodes, sinks, archive formats, and WASM plugins.
    pub fn schema(&self) -> RegistrySchema {
        RegistrySchema {
            nodes: self.node_descriptors(),
            sinks: self.sink_descriptors(),
            archive_formats: self.archive_formats.clone(),
            wasm_plugins: self.wasm_plugins.clone(),
        }
    }
}

/// Summary of one node produced by [`LogicalGraph::explain`].
#[derive(Debug, Clone)]
pub struct NodeExplain {
    pub id: String,
    pub kind: String,
    pub capabilities: Capabilities,
    pub inputs: Vec<String>,
}

/// Summary of one sink produced by [`LogicalGraph::explain`].
#[derive(Debug, Clone)]
pub struct SinkExplain {
    pub id: String,
    pub kind: String,
    pub root: String,
    pub exec_model: SinkExecModel,
    pub capabilities: Capabilities,
}

/// Diagnostic report returned by [`LogicalGraph::explain`].
#[derive(Debug, Clone)]
pub struct ExplainReport {
    pub nodes: Vec<NodeExplain>,
    pub sinks: Vec<SinkExplain>,
}

/// Validated, acyclic declarative VFS graph ready for per-Sink compilation.
#[derive(Debug, Clone)]
pub struct LogicalGraph {
    config: GraphConfig,
    expanded_nodes: BTreeMap<String, RawNodeSpec>,
    wiring: BTreeMap<String, NodeWiring>,
    topo_order: Vec<String>,
}

const MAX_SUBGRAPH_DEPTH: usize = 16;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubgraphInstanceParams {
    subgraph: String,
    #[serde(default)]
    inputs: BTreeMap<String, String>,
    #[serde(default)]
    params: BTreeMap<String, toml::Value>,
}

fn expand_all_subgraphs(
    config: &GraphConfig,
) -> Result<BTreeMap<String, RawNodeSpec>, GraphError> {
    let mut out = BTreeMap::new();
    for (id, spec) in &config.nodes {
        if spec.kind == "subgraph" {
            let mut stack = Vec::new();
            expand_subgraph_instance(
                id,
                spec,
                &config.subgraphs,
                &mut stack,
                &mut out,
            )?;
        } else {
            if out.contains_key(id) {
                return Err(GraphError::invalid_param(
                    id,
                    format!("node ID '{id}' collides with an expanded subgraph node"),
                ));
            }
            out.insert(id.clone(), spec.clone());
        }
    }
    Ok(out)
}

fn expand_subgraph_instance(
    target_id: &str,
    inst_spec: &RawNodeSpec,
    defs: &BTreeMap<String, SubgraphDef>,
    active_stack: &mut Vec<String>,
    out: &mut BTreeMap<String, RawNodeSpec>,
) -> Result<(), GraphError> {
    let inst: SubgraphInstanceParams = deserialize_params(target_id, &inst_spec.params)?;
    let def = defs.get(&inst.subgraph).ok_or_else(|| GraphError::UnknownSubgraph {
        node: target_id.to_string(),
        subgraph: inst.subgraph.clone(),
    })?;

    if let Some(pos) = active_stack.iter().position(|s| s == &inst.subgraph) {
        let mut cycle = active_stack[pos..].to_vec();
        cycle.push(inst.subgraph.clone());
        return Err(GraphError::SubgraphCycle(cycle));
    }
    if active_stack.len() >= MAX_SUBGRAPH_DEPTH {
        return Err(GraphError::invalid_param(
            target_id,
            format!("subgraph nesting exceeds max depth ({MAX_SUBGRAPH_DEPTH})"),
        ));
    }

    if !def.nodes.contains_key(&def.output) {
        return Err(GraphError::invalid_param(
            target_id,
            format!(
                "subgraph '{}' output '{}' does not exist in its internal nodes",
                inst.subgraph, def.output
            ),
        ));
    }

    // Validate input port bindings against declared `def.inputs`.
    let declared_inputs: HashSet<&str> = def.inputs.iter().map(String::as_str).collect();
    for required in &def.inputs {
        let bound = inst.inputs.get(required).map(String::as_str).unwrap_or("");
        if bound.is_empty() {
            return Err(GraphError::invalid_param(
                target_id,
                format!(
                    "subgraph '{}' is missing required input binding '{}'",
                    inst.subgraph, required
                ),
            ));
        }
    }
    for extra in inst.inputs.keys() {
        if !declared_inputs.contains(extra.as_str()) {
            return Err(GraphError::invalid_param(
                target_id,
                format!(
                    "unknown input port '{}' on subgraph '{}'",
                    extra, inst.subgraph
                ),
            ));
        }
    }

    // Validate promoted param overrides & build `(inner_node, field) -> value` overrides.
    for extra in inst.params.keys() {
        if !def.params.contains_key(extra) {
            return Err(GraphError::invalid_param(
                target_id,
                format!(
                    "unknown promoted parameter '{}' on subgraph '{}'",
                    extra, inst.subgraph
                ),
            ));
        }
    }
    let mut param_overrides: HashMap<&str, Vec<(&str, toml::Value)>> = HashMap::new();
    for (param_name, pspec) in &def.params {
        let Some((inner_node, field_key)) = pspec.target.split_once('.') else {
            return Err(GraphError::invalid_param(
                target_id,
                format!(
                    "subgraph '{}' promoted param '{}' target '{}' must have format '<node>.<field>'",
                    inst.subgraph, param_name, pspec.target
                ),
            ));
        };
        if !def.nodes.contains_key(inner_node) {
            return Err(GraphError::invalid_param(
                target_id,
                format!(
                    "subgraph '{}' promoted param '{}' targets unknown inner node '{}'",
                    inst.subgraph, param_name, inner_node
                ),
            ));
        }
        let val = inst
            .params
            .get(param_name)
            .cloned()
            .or_else(|| pspec.default.clone());
        if let Some(v) = val {
            param_overrides
                .entry(inner_node)
                .or_default()
                .push((field_key, v));
        }
    }

    // Map internal node IDs: `def.output` keeps `target_id` so outer refs & Commander work verbatim;
    // all other inner nodes get `<target_id>/<inner_id>` for StatefulRegistry isolation.
    let mut id_map: HashMap<&str, String> = HashMap::with_capacity(def.nodes.len());
    for inner_id in def.nodes.keys() {
        let mapped = if inner_id == &def.output {
            target_id.to_string()
        } else {
            format!("{target_id}/{inner_id}")
        };
        id_map.insert(inner_id.as_str(), mapped);
    }

    active_stack.push(inst.subgraph.clone());
    for (inner_id, raw_inner) in &def.nodes {
        let mapped_id = &id_map[inner_id.as_str()];
        let mut rewritten = raw_inner.clone();

        // Apply promoted parameter defaults/overrides.
        if let Some(entries) = param_overrides.get(inner_id.as_str()) {
            for (field_key, val) in entries {
                if rewritten.kind == "subgraph" {
                    let sub_params = rewritten
                        .params
                        .entry("params".to_string())
                        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                    if let Some(tbl) = sub_params.as_table_mut() {
                        tbl.insert((*field_key).to_string(), val.clone());
                    }
                } else {
                    rewritten.params.insert((*field_key).to_string(), val.clone());
                }
            }
        }

        // Rewrite node reference fields (`$port` -> bound outer ID; inner ID -> mapped scoped ID).
        rewrite_node_refs(
            mapped_id,
            &rewritten.kind,
            &mut rewritten.params,
            &inst.inputs,
            &id_map,
        )?;

        if rewritten.kind == "subgraph" {
            expand_subgraph_instance(mapped_id, &rewritten, defs, active_stack, out)?;
        } else {
            if out.contains_key(mapped_id) {
                active_stack.pop();
                return Err(GraphError::invalid_param(
                    mapped_id,
                    format!("expanded subgraph node ID '{mapped_id}' collides with existing node"),
                ));
            }
            out.insert(mapped_id.clone(), rewritten);
        }
    }
    active_stack.pop();
    Ok(())
}

fn resolve_ref_str(
    owner_id: &str,
    raw: &str,
    port_bindings: &BTreeMap<String, String>,
    id_map: &HashMap<&str, String>,
) -> Result<String, GraphError> {
    if let Some(port) = raw.strip_prefix('$') {
        port_bindings.get(port).cloned().ok_or_else(|| {
            GraphError::invalid_param(owner_id, format!("unbound subgraph input port '${port}'"))
        })
    } else if let Some(mapped) = id_map.get(raw) {
        Ok(mapped.clone())
    } else {
        Ok(raw.to_string())
    }
}

fn rewrite_node_refs(
    owner_id: &str,
    kind: &str,
    params: &mut toml::Table,
    port_bindings: &BTreeMap<String, String>,
    id_map: &HashMap<&str, String>,
) -> Result<(), GraphError> {
    if kind == "subgraph" {
        if let Some(toml::Value::Table(tbl)) = params.get_mut("inputs") {
            for (_, val) in tbl.iter_mut() {
                if let toml::Value::String(s) = val {
                    *s = resolve_ref_str(owner_id, s, port_bindings, id_map)?;
                }
            }
        }
        return Ok(());
    }

    for single_key in ["input", "upper"] {
        if let Some(toml::Value::String(s)) = params.get_mut(single_key) {
            *s = resolve_ref_str(owner_id, s, port_bindings, id_map)?;
        }
    }
    if let Some(toml::Value::Array(arr)) = params.get_mut("layers") {
        for item in arr.iter_mut() {
            if let toml::Value::String(s) = item {
                *s = resolve_ref_str(owner_id, s, port_bindings, id_map)?;
            }
        }
    }
    if let Some(toml::Value::Table(tbl)) = params.get_mut("mounts") {
        for (_, val) in tbl.iter_mut() {
            if let toml::Value::String(s) = val {
                *s = resolve_ref_str(owner_id, s, port_bindings, id_map)?;
            }
        }
    }
    Ok(())
}

impl LogicalGraph {
    /// Parse a TOML graph string, expand `${env:VAR}` placeholders inside string values,
    /// validate every node & sink via `factories`, verify exclusivity constraints, and sort
    /// the DAG topologically.
    pub fn from_toml_str(raw: &str, factories: &GraphRegistry) -> Result<Self, GraphError> {
        let mut value: toml::Value =
            toml::from_str(raw).map_err(|e| GraphError::TomlParse(e.to_string()))?;
        expand_toml_env_vars(&mut value)?;
        let config: GraphConfig = value
            .try_into()
            .map_err(|e| GraphError::TomlParse(e.to_string()))?;
        Self::from_config(config, factories)
    }

    /// Validate a pre-parsed [`GraphConfig`] against `factories`.
    pub fn from_config(
        config: GraphConfig,
        factories: &GraphRegistry,
    ) -> Result<Self, GraphError> {
        if config.version != GRAPH_SCHEMA_VERSION {
            return Err(GraphError::UnsupportedVersion(config.version));
        }

        // 0. Expand all self-contained `type = "subgraph"` macro nodes into a flat DAG.
        let expanded_nodes = expand_all_subgraphs(&config)?;

        // 1. Inspect every node via its registered NodeFactory.
        let mut wiring = BTreeMap::new();
        for (node_id, spec) in &expanded_nodes {
            let factory = factories.node_factory(&spec.kind).ok_or_else(|| {
                GraphError::UnknownNodeKind {
                    node: node_id.clone(),
                    kind: spec.kind.clone(),
                }
            })?;
            let node_wiring = factory.inspect(node_id, &spec.params)?;
            wiring.insert(node_id.clone(), node_wiring);
        }

        // 2. Validate every node's upstream references exist.
        for (node_id, w) in &wiring {
            for target in w.inputs.iter().chain(w.exclusive_inputs.iter()) {
                if !expanded_nodes.contains_key(target) {
                    return Err(GraphError::UnknownNodeRef {
                        from: node_id.clone(),
                        target: target.clone(),
                    });
                }
            }
        }

        // 3. Validate every sink via its registered SinkFactory & verify root exists.
        for (sink_id, sink) in &config.sinks {
            let factory = factories.sink_factory(&sink.kind).ok_or_else(|| {
                GraphError::UnknownSinkKind {
                    sink: sink_id.clone(),
                    kind: sink.kind.clone(),
                }
            })?;
            factory.validate(sink_id, &sink.params)?;
            if !expanded_nodes.contains_key(&sink.root) {
                return Err(GraphError::UnknownSinkRoot {
                    sink: sink_id.clone(),
                    root: sink.root.clone(),
                });
            }
        }

        // 4. Enforce exclusive_inputs across ALL nodes and ALL sinks.
        let mut ref_holders: HashMap<&str, Vec<String>> = HashMap::new();
        for (node_id, w) in &wiring {
            for target in &w.inputs {
                ref_holders
                    .entry(target.as_str())
                    .or_default()
                    .push(format!("node:{node_id}"));
            }
        }
        for (sink_id, sink) in &config.sinks {
            ref_holders
                .entry(sink.root.as_str())
                .or_default()
                .push(format!("sink:{sink_id}"));
        }
        for (owner_id, w) in &wiring {
            for exc in &w.exclusive_inputs {
                let holders = ref_holders.get(exc.as_str()).cloned().unwrap_or_default();
                let is_single_owner =
                    holders.len() == 1 && holders[0] == format!("node:{owner_id}");
                if !is_single_owner {
                    return Err(GraphError::ExclusiveInputViolation {
                        input: exc.clone(),
                        holders,
                    });
                }
            }
        }

        // 5. Cycle detection & deterministic topological ordering (DFS post-order).
        let topo_order = topological_sort(&wiring)?;

        Ok(Self {
            config,
            expanded_nodes,
            wiring,
            topo_order,
        })
    }

    pub fn config(&self) -> &GraphConfig {
        &self.config
    }

    /// Flattened node table after compile-time subgraph expansion.
    pub fn expanded_nodes(&self) -> &BTreeMap<String, RawNodeSpec> {
        &self.expanded_nodes
    }

    /// Validated upstream dependency wiring per node ID.
    pub fn wiring(&self) -> &BTreeMap<String, NodeWiring> {
        &self.wiring
    }

    /// Compile a single node (and only its transitive dependencies) bound to `exec_model`.
    pub fn compile_node(
        &self,
        node_id: &str,
        exec_model: SinkExecModel,
        factories: &GraphRegistry,
        registry: &StatefulRegistry,
    ) -> Result<Arc<dyn FsNode>, GraphError> {
        if !self.expanded_nodes.contains_key(node_id) {
            return Err(GraphError::UnknownNode(node_id.to_string()));
        }
        let mut needed: HashSet<&str> = HashSet::new();
        let mut stack = vec![node_id];
        while let Some(cur) = stack.pop() {
            if needed.insert(cur)
                && let Some(w) = self.wiring.get(cur)
            {
                for dep in &w.inputs {
                    stack.push(dep.as_str());
                }
            }
        }
        let compiled = self.compile_subset(exec_model, factories, registry, Some(&needed))?;
        compiled
            .get(node_id)
            .cloned()
            .ok_or_else(|| GraphError::UnknownNode(node_id.to_string()))
    }

    /// Compile a configured Sink's root [`FsNode`] bound to that Sink's [`SinkExecModel`].
    pub fn compile_sink(
        &self,
        sink_id: &str,
        factories: &GraphRegistry,
        registry: &StatefulRegistry,
    ) -> Result<(RawSinkSpec, Arc<dyn FsNode>), GraphError> {
        let sink = self
            .config
            .sinks
            .get(sink_id)
            .ok_or_else(|| GraphError::UnknownSink(sink_id.to_string()))?;
        let sink_factory = factories.sink_factory(&sink.kind).ok_or_else(|| {
            GraphError::UnknownSinkKind {
                sink: sink_id.to_string(),
                kind: sink.kind.clone(),
            }
        })?;
        let exec_model = sink_factory.exec_model();
        let root = self.compile_node(&sink.root, exec_model, factories, registry)?;
        Ok((sink.clone(), root))
    }

    /// Compile every node & sink (at most once per distinct [`SinkExecModel`]) to produce a
    /// complete topology and capability report.
    pub fn explain(
        &self,
        factories: &GraphRegistry,
        registry: &StatefulRegistry,
    ) -> Result<ExplainReport, GraphError> {
        let mut sink_models = Vec::with_capacity(self.config.sinks.len());
        for (sink_id, sink) in &self.config.sinks {
            let factory = factories.sink_factory(&sink.kind).ok_or_else(|| {
                GraphError::UnknownSinkKind {
                    sink: sink_id.clone(),
                    kind: sink.kind.clone(),
                }
            })?;
            sink_models.push((sink_id, sink, factory.exec_model()));
        }

        let primary_model = sink_models
            .first()
            .map(|&(_, _, m)| m)
            .unwrap_or(SinkExecModel::SyncThreadPool);
        let mut by_model: HashMap<SinkExecModel, HashMap<String, Arc<dyn FsNode>>> = HashMap::new();
        by_model.insert(
            primary_model,
            self.compile_subset(primary_model, factories, registry, None)?,
        );

        let compiled_preview = &by_model[&primary_model];
        let mut nodes = Vec::with_capacity(self.topo_order.len());
        for id in &self.topo_order {
            let spec = &self.expanded_nodes[id];
            let node = &compiled_preview[id];
            let inputs = self
                .wiring
                .get(id)
                .map(|w| w.inputs.clone())
                .unwrap_or_default();
            nodes.push(NodeExplain {
                id: id.clone(),
                kind: spec.kind.clone(),
                capabilities: node.capabilities(),
                inputs,
            });
        }

        let mut sinks = Vec::with_capacity(sink_models.len());
        for (sink_id, sink, exec_model) in sink_models {
            if let std::collections::hash_map::Entry::Vacant(e) = by_model.entry(exec_model) {
                let compiled = self.compile_subset(exec_model, factories, registry, None)?;
                e.insert(compiled);
            }
            let root = &by_model[&exec_model][&sink.root];
            sinks.push(SinkExplain {
                id: sink_id.clone(),
                kind: sink.kind.clone(),
                root: sink.root.clone(),
                exec_model,
                capabilities: root.capabilities(),
            });
        }

        Ok(ExplainReport { nodes, sinks })
    }

    fn compile_subset(
        &self,
        exec_model: SinkExecModel,
        factories: &GraphRegistry,
        registry: &StatefulRegistry,
        filter: Option<&HashSet<&str>>,
    ) -> Result<HashMap<String, Arc<dyn FsNode>>, GraphError> {
        let mut compiled: HashMap<String, Arc<dyn FsNode>> =
            HashMap::with_capacity(filter.map_or(self.topo_order.len(), HashSet::len));
        for id in &self.topo_order {
            if let Some(needed) = filter
                && !needed.contains(id.as_str())
            {
                continue;
            }
            let spec = &self.expanded_nodes[id];
            let factory = factories.node_factory(&spec.kind).ok_or_else(|| {
                GraphError::UnknownNodeKind {
                    node: id.clone(),
                    kind: spec.kind.clone(),
                }
            })?;
            let ctx = BuildCtx {
                node_id: id,
                exec_model,
                registry,
                compiled: &compiled,
            };
            let built = factory.build(&ctx, &spec.params)?;
            compiled.insert(id.clone(), built);
        }
        Ok(compiled)
    }
}

fn topological_sort(wiring: &BTreeMap<String, NodeWiring>) -> Result<Vec<String>, GraphError> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mark {
        Visiting,
        Visited,
    }

    fn dfs(
        node: &str,
        wiring: &BTreeMap<String, NodeWiring>,
        marks: &mut HashMap<String, Mark>,
        stack: &mut Vec<String>,
        order: &mut Vec<String>,
    ) -> Result<(), GraphError> {
        if let Some(&mark) = marks.get(node) {
            if mark == Mark::Visiting {
                let start = stack.iter().position(|s| s == node).unwrap_or(0);
                let mut cycle = stack[start..].to_vec();
                cycle.push(node.to_string());
                return Err(GraphError::CycleDetected(cycle));
            }
            return Ok(());
        }

        marks.insert(node.to_string(), Mark::Visiting);
        stack.push(node.to_string());

        if let Some(w) = wiring.get(node) {
            for dep in &w.inputs {
                dfs(dep, wiring, marks, stack, order)?;
            }
        }

        stack.pop();
        marks.insert(node.to_string(), Mark::Visited);
        order.push(node.to_string());
        Ok(())
    }

    let mut marks = HashMap::with_capacity(wiring.len());
    let mut stack = Vec::new();
    let mut order = Vec::with_capacity(wiring.len());
    for node in wiring.keys() {
        dfs(node, wiring, &mut marks, &mut stack, &mut order)?;
    }
    Ok(order)
}

/// Recursively expand `${env:VAR}` placeholders inside all TOML string values.
fn expand_toml_env_vars(value: &mut toml::Value) -> Result<(), GraphError> {
    match value {
        toml::Value::String(s) => {
            if s.contains("${env:") {
                *s = expand_env_vars(s)?;
            }
        }
        toml::Value::Array(arr) => {
            for item in arr {
                expand_toml_env_vars(item)?;
            }
        }
        toml::Value::Table(tbl) => {
            for (_, v) in tbl.iter_mut() {
                expand_toml_env_vars(v)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Expand `${env:NAME}` placeholders inside a string using `std::env::var`.
pub fn expand_env_vars(input: &str) -> Result<String, GraphError> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${env:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 6..];
        let Some(end) = after.find('}') else {
            return Err(GraphError::TomlParse(
                "unterminated ${env:...} placeholder".to_string(),
            ));
        };
        let var_name = &after[..end];
        let val = std::env::var(var_name).map_err(|_| GraphError::EnvVarMissing {
            name: var_name.to_string(),
        })?;
        out.push_str(&val);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Deterministic 64-bit domain-separation scope tag derived from a graph node ID.
pub fn scope_tag_for(node_id: &str) -> u64 {
    NodeKey::ROOT_SEED
        .derive_bytes(node_id.as_bytes())
        .as_u64()
}

/// Deserialize a node's or sink's `toml::Table` into a strongly-typed parameter struct.
pub fn deserialize_params<T: DeserializeOwned>(
    id: &str,
    params: &toml::Table,
) -> Result<T, GraphError> {
    toml::Value::Table(params.clone())
        .try_into::<T>()
        .map_err(|e| GraphError::InvalidParam {
            id: id.to_string(),
            detail: e.to_string(),
        })
}

/// Parse a human-readable byte size (`"64KB"`, `"64KiB"`, `"16MB"`, `"16MiB"`, `"1024"`) via
/// [`bytesize::ByteSize`].
pub fn parse_byte_size(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    ByteSize::from_str(trimmed)
        .map(|b| b.as_u64())
        .map_err(|e| format!("invalid byte size '{raw}': {e}"))
}

/// Parse a human-readable duration (`"500ms"`, `"5s"`, `"2m"`) via [`humantime::parse_duration`].
pub fn parse_duration(raw: &str) -> Result<Duration, String> {
    humantime::parse_duration(raw.trim()).map_err(|e| format!("invalid duration '{raw}': {e}"))
}

/// Decode a hexadecimal string (optional `0x` prefix and whitespace allowed) via [`hex::decode`].
pub fn decode_hex(raw: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .unwrap_or(raw.trim())
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Err("hex string must not be empty".to_string());
    }
    hex::decode(&cleaned).map_err(|e| format!("invalid hex '{raw}': {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anymount_core::{
        BlobMeta, BlobPlan, CaseSemantics, IoCtx, MaybeAsync, Mutability, NodeKey, NodeKind,
        NodeMeta, Timestamps, VfsError, VfsPath, VfsPathRef, VfsResult,
    };

    #[derive(Debug)]
    struct DummyState {
        counter: AtomicUsize,
    }

    #[derive(Debug)]
    struct DummyLeaf {
        payload: anymount_core::Bytes,
        state: Arc<DummyState>,
    }

    impl DummyLeaf {
        fn file_meta(&self) -> NodeMeta {
            NodeMeta {
                key: NodeKey::from_non_root(2),
                canonical_name: Arc::from("msg.txt"),
                kind: NodeKind::Blob(BlobMeta {
                    size: Some(self.payload.len() as u64),
                    transform_hash: 0,
                }),
                timestamps: Timestamps::default(),
                readonly_attr: true,
                attrs: None,
            }
        }
    }

    impl FsNode for DummyLeaf {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                mutability: Mutability::ReadOnly,
                case_semantics: CaseSemantics::CaseSensitive,
            }
        }

        fn lookup(&self, _ctx: &IoCtx, path: VfsPathRef<'_>) -> MaybeAsync<VfsResult<NodeMeta>> {
            if path.is_root() {
                MaybeAsync::ready(Ok(NodeMeta {
                    key: NodeKey::ROOT,
                    canonical_name: Arc::from(""),
                    kind: NodeKind::Tree,
                    timestamps: Timestamps::default(),
                    readonly_attr: true,
                    attrs: None,
                }))
            } else if path.as_str() == "msg.txt" {
                MaybeAsync::ready(Ok(self.file_meta()))
            } else {
                MaybeAsync::ready(Err(VfsError::not_found(path.as_str())))
            }
        }

        fn list(
            &self,
            _ctx: &IoCtx,
            _dir: VfsPathRef<'_>,
            _limit: Option<usize>,
        ) -> MaybeAsync<VfsResult<Vec<NodeMeta>>> {
            MaybeAsync::ready(Ok(vec![self.file_meta()]))
        }

        fn open_read(
            &self,
            _ctx: &IoCtx,
            path: VfsPathRef<'_>,
        ) -> MaybeAsync<VfsResult<(NodeMeta, BlobPlan)>> {
            if path.as_str() != "msg.txt" {
                return MaybeAsync::ready(Err(VfsError::not_found(path.as_str())));
            }
            self.state.counter.fetch_add(1, Ordering::Relaxed);
            MaybeAsync::ready(Ok((
                self.file_meta(),
                BlobPlan::from_memory(self.payload.clone()),
            )))
        }

        fn volume_space_hint(
            &self,
            _ctx: &IoCtx,
        ) -> MaybeAsync<Option<anymount_core::VolumeSpace>> {
            MaybeAsync::ready(None)
        }
    }

    #[derive(Debug)]
    struct CustomLeafFactory;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CustomLeafParams {
        message: String,
    }

    impl NodeFactory for CustomLeafFactory {
        fn kind(&self) -> &str {
            "custom_leaf"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let _: CustomLeafParams = deserialize_params(node_id, params)?;
            Ok(NodeWiring::none())
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: CustomLeafParams = deserialize_params(ctx.node_id, params)?;
            let state = ctx.registry.get_or_init_arc(ctx.node_id, || {
                Arc::new(DummyState {
                    counter: AtomicUsize::new(0),
                })
            });
            Ok(Arc::new(DummyLeaf {
                payload: anymount_core::Bytes::from(p.message.into_bytes()),
                state,
            }))
        }
    }

    #[derive(Debug)]
    struct CustomPairFactory;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CustomPairParams {
        lower: String,
        exclusive_upper: String,
    }

    impl NodeFactory for CustomPairFactory {
        fn kind(&self) -> &str {
            "custom_pair"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: CustomPairParams = deserialize_params(node_id, params)?;
            Ok(NodeWiring {
                inputs: vec![p.lower, p.exclusive_upper.clone()],
                exclusive_inputs: vec![p.exclusive_upper],
            })
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: CustomPairParams = deserialize_params(ctx.node_id, params)?;
            ctx.input(&p.lower)
        }
    }

    #[derive(Debug)]
    struct CustomWrapFactory;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CustomWrapParams {
        input: String,
    }

    impl NodeFactory for CustomWrapFactory {
        fn kind(&self) -> &str {
            "custom_wrap"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: CustomWrapParams = deserialize_params(node_id, params)?;
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: CustomWrapParams = deserialize_params(ctx.node_id, params)?;
            ctx.input(&p.input)
        }
    }

    #[derive(Debug)]
    struct CustomSinkFactory(SinkExecModel);

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CustomSinkParams {
        #[serde(default)]
        label: Option<String>,
    }

    impl SinkFactory for CustomSinkFactory {
        fn kind(&self) -> &str {
            "custom_sink"
        }

        fn exec_model(&self) -> SinkExecModel {
            self.0
        }

        fn validate(&self, sink_id: &str, params: &toml::Table) -> Result<(), GraphError> {
            let p: CustomSinkParams = deserialize_params(sink_id, params)?;
            if p.label.as_deref() == Some("") {
                return Err(GraphError::InvalidParam {
                    id: sink_id.to_string(),
                    detail: "label must not be empty".to_string(),
                });
            }
            Ok(())
        }
    }

    fn test_factories() -> GraphRegistry {
        GraphRegistry::new()
            .with_node(CustomLeafFactory)
            .with_node(CustomPairFactory)
            .with_node(CustomWrapFactory)
            .with_sink(CustomSinkFactory(SinkExecModel::AsyncEventLoop))
    }

    #[test]
    fn open_registry_compiles_third_party_node_and_shares_stateful_registry() {
        let toml = r#"
version = 1

[nodes.src]
type = "custom_leaf"
message = "hello open registry"

[nodes.wrapped]
type = "custom_wrap"
input = "src"

[sinks.s1]
type = "custom_sink"
root = "wrapped"
label = "primary"
"#;
        let factories = test_factories();
        let graph = LogicalGraph::from_toml_str(toml, &factories).expect("valid custom graph");
        let state = StatefulRegistry::new();

        let report = graph.explain(&factories, &state).expect("explain succeeds");
        assert_eq!(report.nodes.len(), 2);
        assert_eq!(report.sinks.len(), 1);
        assert_eq!(report.sinks[0].exec_model, SinkExecModel::AsyncEventLoop);

        // StatefulRegistry shares exact Arc<DummyState> across compilations and isolates by TypeId.
        let s_a = state.get_or_init_arc("src", || {
            Arc::new(DummyState {
                counter: AtomicUsize::new(99),
            })
        });
        let s_b = state.get_or_init_arc("src", || Arc::new(42u64));
        assert_eq!(s_a.counter.load(Ordering::Relaxed), 0); // created during explain()
        assert_eq!(*s_b, 42u64); // different TypeId on same key string!

        let (_, root) = graph.compile_sink("s1", &factories, &state).unwrap();
        let ctx = IoCtx::default();
        let meta = block_ready(root.lookup(&ctx, VfsPath::parse_posix("/msg.txt").unwrap().as_ref()))
            .unwrap();
        assert_eq!(meta.canonical_name.as_ref(), "msg.txt");
    }

    #[test]
    fn rejects_cycle_and_exclusive_input_sharing() {
        let factories = test_factories();

        let cyclic = r#"
version = 1
[nodes.a]
type = "custom_wrap"
input = "b"
[nodes.b]
type = "custom_wrap"
input = "a"
"#;
        assert!(matches!(
            LogicalGraph::from_toml_str(cyclic, &factories),
            Err(GraphError::CycleDetected(_))
        ));

        // Cross-sink exclusive violation
        let shared_upper = r#"
version = 1
[nodes.low]
type = "custom_leaf"
message = "low"
[nodes.up]
type = "custom_leaf"
message = "up"
[nodes.pair]
type = "custom_pair"
lower = "low"
exclusive_upper = "up"
[sinks.s1]
type = "custom_sink"
root = "up"
"#;
        assert!(matches!(
            LogicalGraph::from_toml_str(shared_upper, &factories),
            Err(GraphError::ExclusiveInputViolation { input, .. }) if input == "up"
        ));

        // Self-aliasing exclusive violation (lower == exclusive_upper)
        let self_alias = r#"
version = 1
[nodes.same]
type = "custom_leaf"
message = "same"
[nodes.pair]
type = "custom_pair"
lower = "same"
exclusive_upper = "same"
"#;
        assert!(matches!(
            LogicalGraph::from_toml_str(self_alias, &factories),
            Err(GraphError::ExclusiveInputViolation { input, .. }) if input == "same"
        ));
    }

    #[test]
    fn parses_units_hex_and_env_vars_safely() {
        assert_eq!(parse_byte_size("64KB").unwrap(), 64_000);
        assert_eq!(parse_byte_size("64KiB").unwrap(), 65_536);
        assert_eq!(parse_byte_size("16MiB").unwrap(), 16 * 1024 * 1024);
        assert_eq!(parse_duration("5s").unwrap(), Duration::from_secs(5));
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(decode_hex("0xDEAD BEEF").unwrap(), vec![0xDE, 0xAD, 0xBE, 0xEF]);
        assert!(decode_hex("").is_err());

        // PATH exists on every OS (and on Windows contains backslashes, proving post-parse expansion is safe!)
        let toml = r#"
version = 1
[nodes.a]
type = "custom_leaf"
message = "env=${env:PATH}"
"#;
        let factories = test_factories();
        let g = LogicalGraph::from_toml_str(toml, &factories).expect("env expansion works");
        let msg = g.config().nodes["a"].params["message"].as_str().unwrap();
        assert!(msg.starts_with("env="));
        assert!(!msg.contains("${env:"));
    }

    #[test]
    fn expands_nested_subgraphs_with_promoted_params_and_detects_cycles() {
        let factories = test_factories();
        let toml = r#"
version = 1

[subgraphs.inner_leaf]
inputs = []
output = "leaf"

[subgraphs.inner_leaf.params.msg]
target = "leaf.message"
default = "default_msg"

[subgraphs.inner_leaf.nodes.leaf]
type = "custom_leaf"
message = "ignored"

[subgraphs.outer_wrap]
inputs = ["src"]
output = "wrapped"

[subgraphs.outer_wrap.nodes.wrapped]
type = "custom_wrap"
input = "$src"

[nodes.a]
type = "subgraph"
subgraph = "inner_leaf"
params = { msg = "hello_a" }

[nodes.b]
type = "subgraph"
subgraph = "inner_leaf"

[nodes.wrapped_a]
type = "subgraph"
subgraph = "outer_wrap"
inputs = { src = "a" }

[sinks.out]
type = "custom_sink"
root = "wrapped_a"
"#;
        let g = LogicalGraph::from_toml_str(toml, &factories).expect("subgraph expansion succeeds");
        assert_eq!(
            g.expanded_nodes()["a"].params["message"].as_str(),
            Some("hello_a")
        );
        assert_eq!(
            g.expanded_nodes()["b"].params["message"].as_str(),
            Some("default_msg")
        );
        let reg = StatefulRegistry::new();
        let (_, root) = g.compile_sink("out", &factories, &reg).unwrap();
        let entries = block_ready(root.list(&IoCtx::default(), VfsPathRef::ROOT, None)).unwrap();
        assert_eq!(entries[0].canonical_name.as_ref(), "msg.txt");
        let (_, plan) = block_ready(root.open_read(
            &IoCtx::default(),
            VfsPath::parse_posix("/msg.txt").unwrap().as_ref(),
        ))
        .unwrap();
        let bytes = block_ready(anymount_core::BlobExecutor::read_owned(
            &plan,
            &IoCtx::default(),
            0,
            64,
        ))
        .unwrap();
        assert_eq!(&bytes[..], b"hello_a");

        // Recursive cycle detection across two subgraph defs
        let cycle_toml = r#"
version = 1
[subgraphs.s1]
inputs = []
output = "x"
[subgraphs.s1.nodes.x]
type = "subgraph"
subgraph = "s2"

[subgraphs.s2]
inputs = []
output = "y"
[subgraphs.s2.nodes.y]
type = "subgraph"
subgraph = "s1"

[nodes.root]
type = "subgraph"
subgraph = "s1"
"#;
        assert!(matches!(
            LogicalGraph::from_toml_str(cycle_toml, &factories),
            Err(GraphError::SubgraphCycle(_))
        ));
    }

    /// Tiny zero-dep poll helper for synchronous `Ready` futures in unit tests.
    fn block_ready<F: std::future::Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut fut = std::pin::pin!(fut);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("test future unexpectedly returned Pending"),
        }
    }
}
