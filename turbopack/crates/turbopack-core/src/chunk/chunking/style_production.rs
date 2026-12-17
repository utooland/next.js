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
        style_groups::{
            OrderedStyleRun, StyleGroups, StyleGroupsAlgorithm, StyleGroupsConfig, StyleItemInfo,
        },
    },
};

// A page with many overlapping style subsets could otherwise fetch a file for every
// other import. Keep high-reuse runs separate and emit the gaps as local CSS in place.
const MAX_SHARED_STYLE_RUNS: usize = 4;

fn shared_runs_for_entry(
    runs: impl Iterator<Item = Option<OrderedStyleRun>>,
) -> Option<FxHashSet<usize>> {
    let mut segments: Vec<_> = runs.collect();
    segments.dedup();
    // Four shared segments can leave five local gaps. If the original plan already fits
    // that many requests, folding any shared segment into a page would waste reuse.
    if segments.len() <= MAX_SHARED_STYLE_RUNS * 2 + 1 {
        return None;
    }
    let mut runs: Vec<_> = segments.into_iter().flatten().collect();
    runs.sort_unstable_by_key(|run| (std::cmp::Reverse(run.savings), run.index));
    runs.dedup_by_key(|run| run.index);
    Some(
        runs.into_iter()
            .take(MAX_SHARED_STYLE_RUNS)
            .map(|run| run.index)
            .collect(),
    )
}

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

        if let Some(runs) = &style_groups.ordered_runs
            && (is_initial_group
                || matches!(
                    chunking_config.style_groups_algorithm,
                    StyleGroupsAlgorithm::Strict
                ))
        {
            // Emit only items still present after availability filtering, in actual import
            // order. In entry-common mode, unmarked items form the local runs between
            // shared files. The same shared run can occur at a different offset per page.
            let selected = if matches!(
                chunking_config.style_groups_algorithm,
                StyleGroupsAlgorithm::EntryCommon { .. }
            ) {
                shared_runs_for_entry(flat_items.iter().map(|(item, _)| runs.get(item).copied()))
            } else {
                None
            };
            let mut items = Vec::new();
            let mut previous = None;
            for (chunk_item, _) in flat_items {
                let run = runs.get(&chunk_item).filter(|run| {
                    selected
                        .as_ref()
                        .is_none_or(|selected| selected.contains(&run.index))
                });
                // CSS emits external @imports at the start of their file. A module carrying
                // one must start a fresh file to avoid crossing any previous rule.
                if !items.is_empty()
                    && (run != previous || *chunk_item.chunk_item.has_hoisted_imports().await?)
                {
                    make_chunk(
                        items.iter().collect(),
                        vec![],
                        vec![],
                        &mut String::new(),
                        &mut split_context,
                    )
                    .await?;
                    items.clear();
                }
                items.push(ChunkItemOrBatchWithInfo::ChunkItem {
                    chunk_item,
                    size: 0,
                    asset_ident: rcstr!(""),
                });
                previous = run;
            }
            if !items.is_empty() {
                make_chunk(
                    items.iter().collect(),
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
/// sort by `StyleItemInfo::order`. Only acyclic graph grouping supplies a global order.
/// Other algorithms preserve each group's original import sequence.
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

#[cfg(test)]
mod tests {
    use super::{OrderedStyleRun, shared_runs_for_entry};

    #[test]
    fn short_entries_keep_all_shared_runs() {
        let runs = (0..7).map(|index| Some(OrderedStyleRun { index, savings: 1 }));
        assert!(shared_runs_for_entry(runs).is_none());
    }

    #[test]
    fn fragmented_entries_prioritize_reuse_and_count_each_run_once() {
        let selected = shared_runs_for_entry(
            [
                (0, 1000),
                (0, 1000),
                (5, 5),
                (1, 200),
                (2, 10),
                (4, 5),
                (3, 1),
            ]
            .into_iter()
            .flat_map(|(index, savings)| [Some(OrderedStyleRun { index, savings }), None]),
        )
        .unwrap();
        assert_eq!(selected, [0, 1, 2, 4].into_iter().collect());
    }
}
