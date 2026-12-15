//! Explicit W-TinyLFU `BlockCache` and TTL `MetaCache` operators powered by `moka`.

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
        GraphError, GraphRegistry, NodeWiring, parse_byte_size, parse_duration,
    };
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct BlockCacheParams {
        input: String,
        #[serde(default)]
        budget: Option<String>,
        #[serde(default)]
        block_size: Option<String>,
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
                    Ok((NodeWiring::single(&p.input), (p.input, budget, block_size)))
                },
                |ctx, (input, budget, block_size)| {
                    let pool = ctx
                        .registry
                        .get_or_try_init_arc(ctx.node_id, || BlockCachePool::try_new(budget, block_size))
                        .map_err(|e| GraphError::invalid_param(ctx.node_id, e.to_string()))?;
                    Ok(Arc::new(BlockCacheNode::new(ctx.input(&input)?, pool)))
                },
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
                        .get_or_init_arc(ctx.node_id, || MetaCacheState::new(ttl, negative_ttl, max_entries));
                    Ok(Arc::new(MetaCacheNode::new(ctx.input(&input)?, state)))
                },
            );
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
