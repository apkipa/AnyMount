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

    use anymount_core::FsNode;
    use anymount_graph::{
        BuildCtx, GraphError, GraphRegistry, NodeFactory, NodeWiring, deserialize_params,
        parse_byte_size, parse_duration, toml,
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

    fn resolve_block_cache_sizes(
        id: &str,
        p: &BlockCacheParams,
    ) -> Result<(usize, usize), GraphError> {
        let budget = match &p.budget {
            Some(s) => parse_byte_size(s).map_err(|detail| GraphError::InvalidParam {
                id: id.to_string(),
                detail,
            })? as usize,
            None => DEFAULT_BLOCK_CACHE_BUDGET,
        };
        let block_size = match &p.block_size {
            Some(s) => parse_byte_size(s).map_err(|detail| GraphError::InvalidParam {
                id: id.to_string(),
                detail,
            })? as usize,
            None => DEFAULT_BLOCK_SIZE,
        };
        Ok((budget, block_size))
    }

    #[derive(Debug)]
    struct BlockCacheFactory;

    impl NodeFactory for BlockCacheFactory {
        fn kind(&self) -> &str {
            "block_cache"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: BlockCacheParams = deserialize_params(node_id, params)?;
            let (budget, block_size) = resolve_block_cache_sizes(node_id, &p)?;
            if block_size < 4 * 1024 {
                return Err(GraphError::InvalidParam {
                    id: node_id.to_string(),
                    detail: "block_cache.block_size must be >= 4096 bytes".to_string(),
                });
            }
            if budget == 0 {
                return Err(GraphError::InvalidParam {
                    id: node_id.to_string(),
                    detail: "block_cache.budget must be > 0".to_string(),
                });
            }
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: BlockCacheParams = deserialize_params(ctx.node_id, params)?;
            let (budget, block_size) = resolve_block_cache_sizes(ctx.node_id, &p)?;
            let pool = ctx
                .registry
                .get_or_try_init_arc(ctx.node_id, || BlockCachePool::try_new(budget, block_size))
                .map_err(|e| GraphError::InvalidParam {
                    id: ctx.node_id.to_string(),
                    detail: e.to_string(),
                })?;
            Ok(Arc::new(BlockCacheNode::new(ctx.input(&p.input)?, pool)))
        }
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

    #[derive(Debug)]
    struct MetaCacheFactory;

    impl NodeFactory for MetaCacheFactory {
        fn kind(&self) -> &str {
            "meta_cache"
        }

        fn inspect(&self, node_id: &str, params: &toml::Table) -> Result<NodeWiring, GraphError> {
            let p: MetaCacheParams = deserialize_params(node_id, params)?;
            if let Some(t) = &p.ttl {
                parse_duration(t).map_err(|detail| GraphError::InvalidParam {
                    id: node_id.to_string(),
                    detail,
                })?;
            }
            if let Some(nt) = &p.negative_ttl {
                parse_duration(nt).map_err(|detail| GraphError::InvalidParam {
                    id: node_id.to_string(),
                    detail,
                })?;
            }
            Ok(NodeWiring::single(p.input))
        }

        fn build(
            &self,
            ctx: &BuildCtx<'_>,
            params: &toml::Table,
        ) -> Result<Arc<dyn FsNode>, GraphError> {
            let p: MetaCacheParams = deserialize_params(ctx.node_id, params)?;
            let ttl = match &p.ttl {
                Some(s) => parse_duration(s).map_err(|detail| GraphError::InvalidParam {
                    id: ctx.node_id.to_string(),
                    detail,
                })?,
                None => DEFAULT_META_CACHE_TTL,
            };
            let negative_ttl = match &p.negative_ttl {
                Some(s) => Some(parse_duration(s).map_err(|detail| GraphError::InvalidParam {
                    id: ctx.node_id.to_string(),
                    detail,
                })?),
                None => None,
            };
            let max_entries = p.max_entries.unwrap_or(DEFAULT_META_CACHE_MAX_ENTRIES);
            let state = ctx
                .registry
                .get_or_init_arc(ctx.node_id, || MetaCacheState::new(ttl, negative_ttl, max_entries));
            Ok(Arc::new(MetaCacheNode::new(ctx.input(&p.input)?, state)))
        }
    }

    /// Register `"block_cache"` and `"meta_cache"` operator factories into `registry`.
    pub fn register(registry: &mut GraphRegistry) {
        registry
            .register_node(BlockCacheFactory)
            .register_node(MetaCacheFactory);
    }
}

#[cfg(feature = "graph")]
pub use graph_binding::register;
