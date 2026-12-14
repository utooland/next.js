use anyhow::Result;
use rustc_hash::FxHashSet;
use tracing::Instrument;
use turbo_rcstr::rcstr;
use turbo_tasks::{ResolvedVc, Vc};

use crate::{
    chunk::{
        ChunkItem, ChunkItemWithAsyncModuleInfo, ChunkingConfig, ChunkingContext,
        chunking::{ChunkItemOrBatchWithInfo, SplitContext, make_chunk},
    },
    module_graph::{
        ModuleGraph,
        style_groups::{StyleGroups, StyleGroupsConfig, StyleItemInfo},
    },
};

pub async fn make_style_production_chunks(
    chunk_items: Vec<&ChunkItemOrBatchWithInfo>,
    module_graph: Vc<ModuleGraph>,
    chunking_context: ResolvedVc<Box<dyn ChunkingContext>>,
    chunking_config: &ChunkingConfig,
    is_initial_group: bool,
    mut split_context: SplitContext<'_>,
) -> Result<()> {
    let span_outer = tracing::info_span!(
        "make style production chunks",
        chunk_items = chunk_items.len(),
    );
    async move {
        let style_groups = module_graph
            .style_groups(
                *chunking_context,
                StyleGroupsConfig {
                    max_chunk_size: chunking_config.max_merge_chunk_size,
                    algorithm: chunking_config.style_groups_algorithm.clone(),
                },
            )
            .await?;

        // Flatten the input to a sequence of (chunk item, info) pairs (preserving input order
        // as the tie-breaker for items without an explicit `order`), then stably sort by
        // `StyleItemInfo::order`. Each item's `StyleItemInfo` is fetched once here so the loop
        // below doesn't have to re-query the map.
        let flat_items = flatten_and_sort(chunk_items, &style_groups).await?;

        if is_initial_group && let Some(common) = style_groups.initial_common {
            let mut uses_common = false;
            let mut remainder = Vec::new();
            for (chunk_item, info) in flat_items {
                if info.and_then(|info| info.batch) == Some(common) {
                    uses_common = true;
                } else {
                    remainder.push(chunk_item);
                }
            }

            // Verify the actual entry order after availability filtering.
            // An external @import anywhere in the remainder would move across
            // the split because CSS emits it at the top of the file.
            let prefix = &style_groups.common_remainder_prefix;
            let mut split = 0;
            if uses_common && !prefix.is_empty() && remainder.starts_with(prefix) {
                split = prefix.len();
                for item in &remainder {
                    if *item.chunk_item.has_hoisted_imports().await? {
                        split = 0;
                        break;
                    }
                }
            }
            let items: Vec<_> = remainder
                .into_iter()
                .map(|chunk_item| ChunkItemOrBatchWithInfo::ChunkItem {
                    chunk_item,
                    size: 0,
                    asset_ident: rcstr!(""),
                })
                .collect();
            let (prefix, remainder) = items.split_at(split);
            if uses_common {
                let batch = ChunkItemOrBatchWithInfo::Batch {
                    batch: common,
                    size: 0,
                };
                make_chunk(
                    std::iter::once(&batch).chain(prefix).collect(),
                    vec![],
                    vec![],
                    &mut String::new(),
                    &mut split_context,
                )
                .await?;
            }
            if !remainder.is_empty() {
                make_chunk(
                    remainder.iter().collect(),
                    vec![],
                    vec![],
                    &mut String::new(),
                    &mut split_context,
                )
                .await?;
            }
            return Ok(());
        }

        let mut handled = FxHashSet::default();
        for (chunk_item, info) in &flat_items {
            if let Some(info) = info
                && let Some(batch) = info.batch
            {
                if handled.insert(batch) {
                    make_chunk(
                        vec![&ChunkItemOrBatchWithInfo::Batch { batch, size: 0 }],
                        vec![],
                        vec![],
                        &mut String::new(),
                        &mut split_context,
                    )
                    .await?;
                }
                continue;
            }
            make_chunk(
                vec![&ChunkItemOrBatchWithInfo::ChunkItem {
                    chunk_item: *chunk_item,
                    size: 0,
                    asset_ident: rcstr!(""),
                }],
                vec![],
                vec![],
                &mut String::new(),
                &mut split_context,
            )
            .await?;
        }

        Ok(())
    }
    .instrument(span_outer)
    .await
}

/// Flatten input batches into a single ordered list of `(chunk_item, info)` pairs and stably
/// sort by `StyleItemInfo::order`. In practice each [`StyleGroups`] result is uniform:
/// * the loose algorithm produces all `None` orders, so the sort is a no-op and items keep their
///   input position;
/// * the graph algorithm produces all `Some(_)` orders (including for singleton chunks; see
///   [`crate::module_graph::style_groups_graph::compute_style_groups_graph`]), so the sort key
///   fully determines the final order and any missing-from-map sentinel can't slip in.
///
/// Returns the `StyleItemInfo` reference for each item so the caller can avoid re-querying
/// `style_groups.shared_chunk_items`.
async fn flatten_and_sort<'a>(
    chunk_items: Vec<&ChunkItemOrBatchWithInfo>,
    style_groups: &'a StyleGroups,
) -> Result<Vec<(ChunkItemWithAsyncModuleInfo, Option<&'a StyleItemInfo>)>> {
    let mut flat_items: Vec<(ChunkItemWithAsyncModuleInfo, Option<&'a StyleItemInfo>)> =
        Vec::with_capacity(chunk_items.len());
    for chunk_item in chunk_items {
        match chunk_item {
            ChunkItemOrBatchWithInfo::ChunkItem { chunk_item, .. } => {
                let info = style_groups.shared_chunk_items.get(chunk_item);
                flat_items.push((*chunk_item, info));
            }
            ChunkItemOrBatchWithInfo::Batch { batch, .. } => {
                for chunk_item in &batch.await?.chunk_items {
                    let info = style_groups.shared_chunk_items.get(chunk_item);
                    flat_items.push((*chunk_item, info));
                }
            }
        }
    }
    flat_items.sort_by_key(|(_, info)| info.and_then(|i| i.order));
    Ok(flat_items)
}
