//! Explicit LRU `BlockCache` and TTL `MetaCache` operators powered by `moka`.

pub mod block_cache;
pub mod meta_cache;

pub use block_cache::{
    BlockCacheNode, BlockCachePool, DEFAULT_BLOCK_CACHE_BUDGET, DEFAULT_BLOCK_SIZE,
};
pub use meta_cache::{
    DEFAULT_META_CACHE_MAX_ENTRIES, DEFAULT_META_CACHE_TTL, MetaCacheNode, MetaCacheState,
};

#[cfg(feature = "graph")]
mod graph_binding {
    use std::sync::Arc;

    use anymount_graph::{
        GraphError, GraphRegistry, NodeCategory, NodeDescriptor, NodeMetric, NodeMetrics,
        NodeWiring, ParamDescriptor, PortModel, hit_rate_percent, parse_byte_size, parse_duration,
    };
    use serde::Deserialize;

    use super::*;

    impl NodeMetrics for BlockCachePool {
        fn snapshot_metrics(&self) -> Vec<NodeMetric> {
            let (entries, used_bytes) = self.usage();
            let hits = self.hits();
            let misses = self.misses();
            let mut out = vec![
                NodeMetric::bytes("used_bytes", "Cached", used_bytes),
                NodeMetric::bytes("budget_bytes", "Budget", self.budget_bytes() as u64),
                NodeMetric::count("entries", "Blocks", entries),
                NodeMetric::count("hits", "Hits", hits),
                NodeMetric::count("misses", "Misses", misses),
            ];
            if let Some(rate) = hit_rate_percent(hits, misses) {
                out.push(NodeMetric::percent("hit_rate", "Hit rate", rate));
            }
            out
        }
    }

    impl NodeMetrics for MetaCacheState {
        fn snapshot_metrics(&self) -> Vec<NodeMetric> {
            let hits = self.hits();
            let misses = self.misses();
            let mut out = vec![
                NodeMetric::count("lookup_entries", "Lookups cached", self.lookup_entry_count()),
                NodeMetric::count("list_entries", "Dirs cached", self.list_entry_count()),
                NodeMetric::count("max_entries", "Max entries", self.max_entries() as u64),
                NodeMetric::count("hits", "Hits", hits),
                NodeMetric::count("misses", "Misses", misses),
            ];
            if let Some(rate) = hit_rate_percent(hits, misses) {
                out.push(NodeMetric::percent("hit_rate", "Hit rate", rate));
            }
            out
        }
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct BlockCacheParams {
        input: String,
        #[serde(default)]
        budget: Option<String>,
        #[serde(default)]
        block_size: Option<String>,
        #[serde(default)]
        cache_passthrough: bool,
    }

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct MetaCacheParams {
        input: String,
        #[serde(default)]
        ttl: Option<String>,
        #[serde(default)]
        negative_ttl: Option<String>,
        #[serde(default)]
        max_entries: Option<usize>,
    }

    /// Register `"block_cache"` and `"meta_cache"` operator factories into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry
            .register_parsed_node(
                "block_cache",
                |id, p: BlockCacheParams| {
                    let budget = match p.budget.as_deref() {
                        Some(s) => parse_byte_size(s).map_err(|d| GraphError::invalid_param(id, d))? as usize,
                        None => DEFAULT_BLOCK_CACHE_BUDGET,
                    };
                    let block_size = match p.block_size.as_deref() {
                        Some(s) => parse_byte_size(s).map_err(|d| GraphError::invalid_param(id, d))? as usize,
                        None => DEFAULT_BLOCK_SIZE,
                    };
                    if block_size < 4 * 1024 {
                        return Err(GraphError::invalid_param(
                            id,
                            "block_cache.block_size must be >= 4096 bytes",
                        ));
                    }
                    if budget == 0 {
                        return Err(GraphError::invalid_param(
                            id,
                            "block_cache.budget must be > 0",
                        ));
                    }
                    Ok((
                        NodeWiring::single(&p.input),
                        (p.input, budget, block_size, p.cache_passthrough),
                    ))
                },
                |ctx, (input, budget, block_size, cache_passthrough)| {
                    let pool = ctx
                        .registry
                        .get_or_try_init_observable(ctx.node_id, || BlockCachePool::try_new(budget, block_size))
                        .map_err(|e| GraphError::invalid_param(ctx.node_id, e.to_string()))?;
                    Ok(Arc::new(
                        BlockCacheNode::new(ctx.input(&input)?, pool)
                            .with_cache_passthrough(cache_passthrough),
                    ))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "block_cache",
                    "Block Cache",
                    NodeCategory::Operator,
                    PortModel::Single,
                    "Cache decompressed, transformed, or remote file blocks in memory (LRU).",
                )
                .params(vec![
                    ParamDescriptor::byte_size("budget", "Memory budget")
                        .default_str("64 MiB")
                        .placeholder("64 MiB")
                        .description("Maximum memory retained for cached file blocks."),
                    ParamDescriptor::byte_size("block_size", "Block size")
                        .default_str("256 KiB")
                        .placeholder("256 KiB")
                        .description("Fixed cache tile granularity (>= 4 KiB)."),
                    ParamDescriptor::boolean("cache_passthrough", "Cache direct local files", false)
                        .advanced()
                        .description(
                            "Also cache direct local/stored file plans instead of letting the OS page cache serve them (useful for slow SMB/network drives).",
                        ),
                ]),
            )
            .register_parsed_node(
                "meta_cache",
                |id, p: MetaCacheParams| {
                    let ttl = match p.ttl.as_deref() {
                        Some(s) => parse_duration(s).map_err(|d| GraphError::invalid_param(id, d))?,
                        None => DEFAULT_META_CACHE_TTL,
                    };
                    let negative_ttl = p
                        .negative_ttl
                        .as_deref()
                        .map(|s| parse_duration(s).map_err(|d| GraphError::invalid_param(id, d)))
                        .transpose()?;
                    let max_entries = p.max_entries.unwrap_or(DEFAULT_META_CACHE_MAX_ENTRIES);
                    Ok((
                        NodeWiring::single(&p.input),
                        (p.input, ttl, negative_ttl, max_entries),
                    ))
                },
                |ctx, (input, ttl, negative_ttl, max_entries)| {
                    let state = ctx
                        .registry
                        .get_or_init_observable(ctx.node_id, || MetaCacheState::new(ttl, negative_ttl, max_entries));
                    Ok(Arc::new(MetaCacheNode::new(ctx.input(&input)?, state)))
                },
            )
            .describe_node(
                NodeDescriptor::new(
                    "meta_cache",
                    "Metadata Cache",
                    NodeCategory::Operator,
                    PortModel::Single,
                    "Cache directory listings and file attributes with TTL.",
                )
                .params(vec![
                    ParamDescriptor::duration("ttl", "Entry TTL")
                        .default_str("5s")
                        .placeholder("5s")
                        .description("Time-to-live for positive lookup and directory list entries."),
                    ParamDescriptor::duration("negative_ttl", "Negative TTL")
                        .placeholder("2s")
                        .description("Optional TTL for caching NotFound lookup results."),
                    ParamDescriptor::integer("max_entries", "Max entries")
                        .default_int(DEFAULT_META_CACHE_MAX_ENTRIES as i64)
                        .placeholder("16384")
                        .description("Maximum cached lookup/list entries per table."),
                ]),
            );
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
