//! `anymount-graph` factory registration for the `"mux_mkv"` virtual Matroska remux operator.

use std::sync::Arc;

use anymount_graph::{
    GraphError, GraphRegistry, NodeCategory, NodeDescriptor, NodeMetric, NodeMetrics, NodeWiring,
    ParamDescriptor, ParamOption, PortModel, hit_rate_percent, scope_tag_for,
};
use serde::Deserialize;

use crate::mkv_builder::parse_fps_str;
use crate::{MkvIndexPool, MkvLayout, MuxMkvNode, MuxMkvOptions};

const DEFAULT_FALLBACK_FPS: &str = "30000/1001";
const DEFAULT_CUE_INTERVAL_MS: u64 = 1000;
const DEFAULT_MAX_CACHED_INDEXES: u64 = 128;

impl NodeMetrics for MkvIndexPool {
    fn snapshot_metrics(&self) -> Vec<NodeMetric> {
        let hits = self.hits();
        let misses = self.misses();
        let mut out = vec![
            NodeMetric::count("indexed_movies", "Indexed MKVs", self.entry_count()),
            NodeMetric::count("cache_capacity", "Index capacity", self.max_entries()),
            NodeMetric::count("index_hits", "Index hits", hits),
            NodeMetric::count("index_misses", "Index misses", misses),
        ];
        if let Some(rate) = hit_rate_percent(hits, misses) {
            out.push(NodeMetric::percent("index_hit_rate", "Index hit rate", rate));
        }
        out
    }
}

fn default_fallback_fps() -> String {
    DEFAULT_FALLBACK_FPS.to_string()
}

fn default_cue_interval_ms() -> u64 {
    DEFAULT_CUE_INTERVAL_MS
}

fn default_max_cached_indexes() -> u64 {
    DEFAULT_MAX_CACHED_INDEXES
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMuxMkvParams {
    input: String,
    #[serde(default)]
    layout: MkvLayout,
    #[serde(default = "default_fallback_fps")]
    fallback_fps: String,
    #[serde(default = "default_cue_interval_ms")]
    cue_interval_ms: u64,
    #[serde(default = "default_max_cached_indexes")]
    max_cached_indexes: u64,
}

/// Registers the `"mux_mkv"` virtual Matroska remux operator into `registry`.
pub fn register(registry: &mut GraphRegistry) {
    registry
        .register_typed_node(
            "mux_mkv",
            |id, raw: &RawMuxMkvParams| {
                if raw.input.trim().is_empty() {
                    return Err(GraphError::invalid_param(id, "input must not be empty"));
                }
                let _ = parse_fps_str(&raw.fallback_fps)
                    .map_err(|e| GraphError::invalid_param(id, e))?;
                if !(200..=10_000).contains(&raw.cue_interval_ms) {
                    return Err(GraphError::invalid_param(
                        id,
                        "cue_interval_ms must be between 200 and 10000",
                    ));
                }
                if !(1..=4096).contains(&raw.max_cached_indexes) {
                    return Err(GraphError::invalid_param(
                        id,
                        "max_cached_indexes must be between 1 and 4096",
                    ));
                }
                Ok(NodeWiring::single(raw.input.clone()))
            },
            |ctx, raw: RawMuxMkvParams| {
                let fps = parse_fps_str(&raw.fallback_fps)
                    .map_err(|e| GraphError::invalid_param(ctx.node_id, e))?;
                let cap = raw.max_cached_indexes;
                let pool = ctx
                    .registry
                    .get_or_init_observable(ctx.node_id, || MkvIndexPool::new(cap));
                let node = MuxMkvNode::new(
                    ctx.input(&raw.input)?,
                    MuxMkvOptions {
                        layout: raw.layout,
                        fallback_fps: fps,
                        cue_interval_ms: raw.cue_interval_ms,
                    },
                    pool,
                    scope_tag_for(ctx.node_id),
                );
                Ok(Arc::new(node))
            },
        )
        .describe_node(
            NodeDescriptor::new(
                "mux_mkv",
                "Mux MKV",
                NodeCategory::Operator,
                PortModel::Single,
                "Zero-copy virtual Matroska (.mkv) remuxer combining unpacked video (.ivf/.h264) and PCM audio (.wav) tracks with seekable Cues.",
            )
            .params(vec![
                ParamDescriptor::enum_param(
                    "layout",
                    "Output layout",
                    "collapse",
                    vec![
                        ParamOption::new("collapse", "Collapse folder -> movie.mkv"),
                        ParamOption::new("keep_tracks", "Keep folder + sibling movie.mkv"),
                        ParamOption::new("inside", "Place movie.mkv inside folder"),
                    ],
                )
                .description(
                    "How remuxed .mkv files appear relative to their source track directories.",
                ),
                ParamDescriptor::string("fallback_fps", "Fallback FPS")
                    .default_str(DEFAULT_FALLBACK_FPS)
                    .placeholder("30000/1001")
                    .advanced()
                    .description(
                        "Frame rate used for raw .h264 streams when upstream does not provide video.fps.",
                    ),
                ParamDescriptor::integer("cue_interval_ms", "Cue interval (ms)")
                    .default_int(DEFAULT_CUE_INTERVAL_MS as i64)
                    .advanced()
                    .description(
                        "Target milliseconds between Matroska Cluster / Cue seek points (200..10000).",
                    ),
                ParamDescriptor::integer("max_cached_indexes", "Index cache capacity")
                    .default_int(DEFAULT_MAX_CACHED_INDEXES as i64)
                    .advanced()
                    .description("Maximum number of built virtual MKV indexes kept in memory."),
            ]),
        );
}
