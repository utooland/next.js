use std::cmp::Reverse;

use anyhow::Result;
use fixedbitset::FixedBitSet;
use indexmap::map::Entry;
use rustc_hash::{FxHashMap, FxHashSet};
use turbo_rcstr::RcStr;
use turbo_tasks::{FxIndexMap, FxIndexSet, ResolvedVc, TryJoinIterExt, Vc};

use crate::{
    chunk::{
        ChunkItemBatchWithAsyncModuleInfo, ChunkItemWithAsyncModuleInfo, ChunkType,
        ChunkableModule, ChunkingContext, chunk_item_batch::attach_async_info_to_chunkable_module,
    },
    module::{Module, StyleModule, StyleType},
    module_graph::{
        GraphTraversalAction, ModuleGraph,
        chunk_group_info::{ChunkGroup, ChunkGroupEntry},
        module_batch::ModuleOrBatch,
        module_batches::ModuleBatchesGraphEdge,
        style_groups::{StyleGroups, StyleGroupsAlgorithm, StyleGroupsConfig, StyleItemInfo},
    },
};

#[derive(Debug)]
struct ModuleInfo {
    style_type: StyleType,
    ident: RcStr,
    chunk_group_indices: FxHashMap<usize, usize>,
    index_sum: usize,
    size: usize,
    chunk_item: Option<ChunkItemWithAsyncModuleInfo>,
}

impl ModuleInfo {
    fn new(style_type: StyleType, ident: RcStr) -> Self {
        Self {
            style_type,
            ident,
            chunk_group_indices: Default::default(),
            index_sum: 0,
            size: 0,
            chunk_item: None,
        }
    }
}

struct ChunkGroupState {
    entry_index: Option<usize>,
    styles: FxIndexSet<ResolvedVc<Box<dyn ChunkableModule>>>,
    /// Number of distinct chunks this chunk group still needs to load. The legacy algorithm
    /// decrements this as it merges items into shared chunks.
    requests: usize,
}

/// Per-chunk-group style module collection plus per-module metadata. Internal to the legacy
/// algorithm.
struct StyleCollection {
    /// Per-module info, keyed by chunkable module. After collection, every value is `Some`
    /// (vacant entries used while traversing have been dropped). The map is sorted by
    /// `(index_sum, ident)` so insertion order is deterministic.
    module_info_map: FxIndexMap<ResolvedVc<Box<dyn ChunkableModule>>, Option<ModuleInfo>>,
    /// Per-chunk-group state. Indexed by the same `idx` stored in
    /// `ModuleInfo::chunk_group_indices`.
    chunk_group_state: Vec<ChunkGroupState>,
}

/// Walk every chunk group in `module_graph` post-order, collecting:
///  * the ordered list of CSS modules each chunk group loads,
///  * per-module metadata (style type, ident, size, chunk item, and per-group position).
async fn collect_style_modules_per_chunk_group(
    module_graph: Vc<ModuleGraph>,
    chunking_context: Vc<Box<dyn ChunkingContext>>,
    algorithm: &StyleGroupsAlgorithm,
) -> Result<StyleCollection> {
    // Chunk group IDs follow graph traversal, while the common group's CSS order
    // uses the entry declaration order to break ties.
    let mut entry_order = FxIndexSet::default();
    if matches!(algorithm, StyleGroupsAlgorithm::EntryCommon { .. }) {
        for entry in module_graph.await?.all_chunk_group_entries() {
            if let ChunkGroupEntry::Entry { modules, .. } = entry {
                entry_order.insert(modules.clone());
            }
        }
    }
    let all_chunk_groups = module_graph.chunk_group_info().chunk_groups().await?;
    let batches_graph = module_graph
        .module_batches(chunking_context.batching_config())
        .await?;
    let async_module_info = module_graph.async_module_info();
    let mut module_info_map: FxIndexMap<ResolvedVc<Box<dyn ChunkableModule>>, Option<ModuleInfo>> =
        FxIndexMap::default();

    // Compute the style modules in each chunk group
    let mut chunk_group_state: Vec<ChunkGroupState> = Vec::new();
    let mut idx = 0;
    for (i, chunk_group) in all_chunk_groups.iter().enumerate() {
        let ordered_entries = batches_graph.get_ordered_entries(chunk_group, i)?;
        let mut entries = Vec::with_capacity(chunk_group.entries_count());
        for entry in ordered_entries {
            entries.push(batches_graph.get_entry_index(entry).await?);
        }
        let mut visited = FxHashSet::default();
        let mut items_in_postorder = FxIndexSet::default();
        batches_graph.traverse_edges_from_entries_dfs(
            entries.iter().copied(),
            // TODO this would be wrong with emitted CSS modules
            None,
            &mut (),
            |parent_info, module, _| {
                if let Some((_, ModuleBatchesGraphEdge { ty, .. })) = parent_info
                    && !ty.is_parallel()
                {
                    return Ok(GraphTraversalAction::Exclude);
                }
                if visited.insert(module) {
                    Ok(GraphTraversalAction::Continue)
                } else {
                    Ok(GraphTraversalAction::Exclude)
                }
            },
            |parent_info, item, _| {
                if let Some((_, ModuleBatchesGraphEdge { ty, .. })) = parent_info
                    && !ty.is_parallel()
                {
                    return;
                }
                items_in_postorder.insert(*item);
            },
        )?;

        let mut styles = FxIndexSet::default();
        let mut handle_module = async |module| {
            match module_info_map.entry(module) {
                Entry::Occupied(mut e) => {
                    if let Some(info) = e.get_mut() {
                        info.chunk_group_indices.insert(idx, styles.len());
                        info.index_sum += styles.len();
                        styles.insert(module);
                    }
                }
                Entry::Vacant(e) => {
                    if let Some(style_module) =
                        ResolvedVc::try_sidecast::<Box<dyn StyleModule>>(module)
                    {
                        let style_type = *style_module.style_type().await?;
                        let mut info =
                            ModuleInfo::new(style_type, module.ident_string().owned().await?);
                        info.chunk_group_indices.insert(idx, styles.len());
                        info.index_sum += styles.len();
                        styles.insert(module);
                        e.insert(Some(info));
                    } else {
                        e.insert(None);
                    }
                }
            }
            anyhow::Ok(())
        };

        for item in items_in_postorder {
            match item {
                ModuleOrBatch::Batch(batch) => {
                    for &module in &batch.await?.modules {
                        handle_module(module).await?;
                    }
                }
                ModuleOrBatch::Module(module) => {
                    if let Some(chunkable_module) = ResolvedVc::try_downcast(module) {
                        handle_module(chunkable_module).await?;
                    }
                }
                ModuleOrBatch::None(_) => {}
            }
        }

        if !styles.is_empty() {
            chunk_group_state.push(ChunkGroupState {
                entry_index: match chunk_group {
                    ChunkGroup::Entry(modules) => entry_order.get_index_of(modules),
                    _ => None,
                },
                requests: styles.len(),
                styles,
            });
            idx += 1;
        }
    }

    module_info_map.retain(|_, info| info.is_some());

    module_info_map.sort_by(|_, a, _, b| {
        let a = a.as_ref().unwrap();
        let b = b.as_ref().unwrap();
        a.index_sum
            .cmp(&b.index_sum)
            .then_with(|| a.ident.cmp(&b.ident))
    });

    // Compute the chunk item and size of each module
    let chunk_item_and_sizes = module_info_map
        .keys()
        .map(async |&module| {
            let chunk_item = attach_async_info_to_chunkable_module(
                module,
                async_module_info,
                module_graph,
                chunking_context,
            )
            .await?;
            let size = *chunk_item
                .chunk_type
                .chunk_item_size(chunking_context, *chunk_item.chunk_item, None)
                .await?;
            Ok((chunk_item, size))
        })
        .try_join()
        .await?;
    module_info_map
        .iter_mut()
        .zip(chunk_item_and_sizes)
        .for_each(|((_, info), (chunk_item, size))| {
            let info = info.as_mut().unwrap();
            info.size = size;
            info.chunk_item = Some(chunk_item);
        });

    Ok(StyleCollection {
        module_info_map,
        chunk_group_state,
    })
}

impl StyleCollection {
    /// Mixed initial and lazy imports stay out of the named batch. If every
    /// consumer starts its remaining CSS with the same items, we can append
    /// them to the shared file without changing the cascade or lazy groups.
    fn common_remainder_prefix(
        &self,
        common: &FxHashMap<ChunkItemWithAsyncModuleInfo, StyleItemInfo>,
    ) -> Vec<ChunkItemWithAsyncModuleInfo> {
        let mut prefix: Option<Vec<_>> = None;
        for group in &self.chunk_group_state {
            if group.entry_index.is_none() {
                continue;
            }
            let items = group.styles.iter().map(|module| {
                self.module_info_map[module]
                    .as_ref()
                    .unwrap()
                    .chunk_item
                    .unwrap()
            });
            if !items.clone().any(|item| common.contains_key(&item)) {
                continue;
            }
            let remainder = items.filter(|item| !common.contains_key(item));
            let shared = if let Some(shared) = &mut prefix {
                let len = shared
                    .iter()
                    .copied()
                    .zip(remainder)
                    .take_while(|(a, b)| a == b)
                    .count();
                shared.truncate(len);
                shared
            } else {
                prefix.insert(remainder.collect())
            };
            if shared.is_empty() {
                break;
            }
        }
        prefix.unwrap_or_default()
    }

    /// A named group combines styles with different sets of consumers. Never pull a
    /// style used by an async group into an unrelated entry through this union.
    fn common_entry_items(&self, min_chunks: usize) -> Vec<ChunkItemWithAsyncModuleInfo> {
        let common: FxIndexMap<_, _> = self
            .module_info_map
            .iter()
            .filter_map(|(&module, info)| {
                let info = info.as_ref()?;
                let groups = &info.chunk_group_indices;
                (groups.len() >= min_chunks
                    && groups
                        .keys()
                        .all(|&idx| self.chunk_group_state[idx].entry_index.is_some()))
                .then_some((module, info.chunk_item?))
            })
            .collect();
        if common.is_empty() {
            return Vec::new();
        }

        let mut entries = self
            .chunk_group_state
            .iter()
            .filter(|group| group.entry_index.is_some())
            .collect::<Vec<_>>();
        entries.sort_by_key(|group| group.entry_index);
        let entry_styles = entries
            .into_iter()
            .map(|group| {
                group
                    .styles
                    .iter()
                    .filter_map(|module| common.get_index_of(module))
                    .collect()
            })
            .collect();
        order_styles_like_webpack(entry_styles, common.len())
            .into_iter()
            .map(|index| common[index])
            .collect()
    }
}

/// MiniCssExtractPlugin chooses the first entry's next style whose predecessors have all been
/// emitted. For conflicting entry orders, it chooses the style with the fewest unmet predecessors,
/// using entry order to break ties.
fn order_styles_like_webpack(mut entry_styles: Vec<Vec<usize>>, style_count: usize) -> Vec<usize> {
    let mut dependents = vec![FixedBitSet::with_capacity(style_count); style_count];
    for styles in &mut entry_styles {
        styles.reverse();
        let mut later = FixedBitSet::with_capacity(style_count);
        for &style in styles.iter() {
            dependents[style].union_with(&later);
            later.insert(style);
        }
    }

    let mut pending = vec![0; style_count];
    for later in &dependents {
        for style in later.ones() {
            pending[style] += 1;
        }
    }
    let mut order = Vec::with_capacity(style_count);
    let mut emitted = vec![false; style_count];
    loop {
        let next = entry_styles
            .iter_mut()
            .filter_map(|styles| {
                while styles.last().is_some_and(|&style| emitted[style]) {
                    styles.pop();
                }
                styles.last().copied()
            })
            .min_by_key(|&style| pending[style]);
        let Some(next) = next else {
            break;
        };
        emitted[next] = true;
        order.push(next);
        for dependent in dependents[next].ones() {
            pending[dependent] -= 1;
        }
    }
    order
}

pub async fn compute_style_groups(
    module_graph: Vc<ModuleGraph>,
    chunking_context: Vc<Box<dyn ChunkingContext>>,
    config: &StyleGroupsConfig,
) -> Result<Vc<StyleGroups>> {
    let styles =
        collect_style_modules_per_chunk_group(module_graph, chunking_context, &config.algorithm)
            .await?;
    let mut shared_chunk_items = FxHashMap::default();
    let mut initial_common = None;
    let mut common_remainder_prefix = Vec::new();
    if let StyleGroupsAlgorithm::EntryCommon { min_chunks } = config.algorithm {
        let items = styles.common_entry_items(min_chunks);
        if !items.is_empty() {
            let batch = ChunkItemBatchWithAsyncModuleInfo::new(items.clone())
                .to_resolved()
                .await?;
            initial_common = Some(batch);
            for item in items {
                shared_chunk_items.insert(
                    item,
                    StyleItemInfo {
                        order: None,
                        batch: Some(batch),
                    },
                );
            }
            common_remainder_prefix = styles.common_remainder_prefix(&shared_chunk_items);
        }
    }
    let StyleCollection {
        module_info_map,
        mut chunk_group_state,
    } = styles;

    // Compute the dependents of each module
    let mut module_dependents: FxHashMap<_, Vec<_>> = FxHashMap::default();
    let mut ordered_modules_with_state = FxIndexMap::default();
    for (&module, info) in &module_info_map {
        let info = info.as_ref().unwrap();
        // Initial styles are already assigned. Leave mixed initial/async styles
        // standalone on the async side so availability can omit them per caller.
        let in_entry = initial_common.is_some()
            && info
                .chunk_group_indices
                .keys()
                .any(|&idx| chunk_group_state[idx].entry_index.is_some());
        ordered_modules_with_state.insert(module, in_entry);
        if in_entry {
            continue;
        }
        // Find the shortest chunk group as it's most efficient to iterate
        let (&idx, &start_pos) = info
            .chunk_group_indices
            .iter()
            .min_by_key(|&(&idx, _)| chunk_group_state[idx].styles.len())
            .unwrap();
        let potential_dependents = &chunk_group_state[idx].styles[start_pos + 1..];

        let dependents = potential_dependents
            .iter()
            .copied()
            .filter(|dependent| {
                let dependent_info = module_info_map.get(dependent).unwrap();
                let dependent_info = dependent_info.as_ref().unwrap();

                // module is a dependency of dependent when it's included in all chunk groups of
                // dependent with an index lower than the index of the dependent
                info.chunk_group_indices.len() >= dependent_info.chunk_group_indices.len()
                    && dependent_info
                        .chunk_group_indices
                        .iter()
                        .all(|(idx, &dependent_pos)| {
                            info.chunk_group_indices
                                .get(idx)
                                .is_some_and(|&module_pos| module_pos < dependent_pos)
                        })
            })
            .collect::<Vec<_>>();

        if !dependents.is_empty() {
            module_dependents.insert(module, dependents);
        }
    }

    for i in 0..ordered_modules_with_state.len() {
        let (&module, processed) = ordered_modules_with_state.get_index_mut(i).unwrap();
        if *processed {
            continue;
        }
        *processed = true;

        let info = module_info_map.get(&module).unwrap().as_ref().unwrap();
        let mut global_mode = info.style_type == StyleType::GlobalStyle;

        // The current position of processing in all selected chunk groups
        let mut all_chunk_states = info.chunk_group_indices.clone();

        // The list of modules and chunk items that go into the new chunk
        let mut new_chunk_modules = [module].into_iter().collect::<FxHashSet<_>>();
        let mut new_chunk_items = vec![info.chunk_item.unwrap()];

        // The current size of the new chunk
        let mut current_size = info.size;

        // A pool of potential modules where the next module is selected from.
        // It's filled from the next module of the selected modules in every chunk group.
        let mut potential_next_modules = all_chunk_states
            .iter()
            .filter_map(|(&idx, pos)| {
                let following_styles = &chunk_group_state[idx].styles[pos + 1..];
                let i = following_styles
                    .iter()
                    .position(|m| !*ordered_modules_with_state.get(m).unwrap());
                i.map(|i| following_styles[i])
            })
            .collect::<FxHashSet<_>>();

        // Try to add modules to the chunk until a break condition is met
        'outer: loop {
            // We try to select a module that reduces request count and
            // has the highest number of requests
            let mut ordered_potential_next_modules = potential_next_modules
                .iter()
                .copied()
                .map(|module| {
                    let info = module_info_map.get(&module).unwrap().as_ref().unwrap();
                    let requests = info
                        .chunk_group_indices
                        .keys()
                        .filter(|idx| all_chunk_states.contains_key(idx))
                        .map(|&idx| chunk_group_state[idx].requests)
                        .max()
                        .unwrap();
                    (module, info, requests)
                })
                .collect::<Vec<_>>();
            ordered_potential_next_modules
                .sort_by_key(|(_, info, requests)| (Reverse(*requests), &info.ident));

            // Try every potential module
            for (module, info, _) in ordered_potential_next_modules {
                if current_size + info.size > config.max_chunk_size {
                    // Chunk would be too large
                    continue;
                }
                // In loose mode we only check if the dependencies are not violated
                if let Some(dependents) = module_dependents.get(&module)
                    && dependents.iter().any(|m| new_chunk_modules.contains(m))
                {
                    // A dependent of the module is already in the chunk, which would violate
                    // the order
                    continue;
                }

                // Global CSS must not leak into unrelated chunks
                let is_global = info.style_type == StyleType::GlobalStyle;
                if is_global
                    && global_mode
                    && all_chunk_states.len() != info.chunk_group_indices.len()
                {
                    // Fast check: chunk groups need to be identical
                    continue;
                }
                if global_mode
                    && info
                        .chunk_group_indices
                        .keys()
                        .any(|idx| !all_chunk_states.contains_key(idx))
                {
                    // Global CSS in new_chunk_items would leak into new chunk_group
                    continue;
                }
                if is_global
                    && all_chunk_states
                        .keys()
                        .any(|idx| !info.chunk_group_indices.contains_key(idx))
                {
                    // Global CSS would leak into existing chunk_group
                    continue;
                }
                potential_next_modules.remove(&module);
                current_size += info.size;
                if is_global {
                    global_mode = true;
                }
                for &idx in info.chunk_group_indices.keys() {
                    if all_chunk_states.contains_key(&idx) {
                        // This reduces the request count of the chunk group
                        chunk_group_state[idx].requests -= 1;
                    }
                    let pos = chunk_group_state[idx].styles.get_index_of(&module).unwrap();
                    all_chunk_states.insert(idx, pos);
                    let following_styles = &chunk_group_state[idx].styles[pos + 1..];
                    if let Some(i) = following_styles.iter().position(|m| {
                        !*ordered_modules_with_state.get(m).unwrap()
                            && !new_chunk_modules.contains(m)
                    }) {
                        let module = following_styles[i];
                        potential_next_modules.insert(module);
                    }
                }

                new_chunk_items.push(info.chunk_item.unwrap());
                new_chunk_modules.insert(module);
                *ordered_modules_with_state.get_mut(&module).unwrap() = true;
                continue 'outer;
            }
            break;
        }

        if new_chunk_items.len() > 1 {
            let style_group = ChunkItemBatchWithAsyncModuleInfo::new(new_chunk_items.clone())
                .to_resolved()
                .await?;
            for chunk_item in new_chunk_items {
                shared_chunk_items.insert(
                    chunk_item,
                    StyleItemInfo {
                        order: None,
                        batch: Some(style_group),
                    },
                );
            }
        }
    }

    Ok(StyleGroups {
        initial_common,
        common_remainder_prefix,
        shared_chunk_items,
    }
    .cell())
}

#[cfg(test)]
mod tests {
    use super::order_styles_like_webpack;

    #[test]
    fn resolves_css_order_conflicts_by_fewest_unmet_predecessors() {
        // All three candidates have two unmet predecessors. The first entry wins the tie.
        assert_eq!(
            order_styles_like_webpack(vec![vec![0, 1, 2], vec![1, 2, 0], vec![2, 0, 1]], 3),
            vec![0, 1, 2],
        );
        // Here 1 has fewer unmet predecessors than 0. Entry order breaks the next tie.
        assert_eq!(
            order_styles_like_webpack(vec![vec![0, 1, 2], vec![1, 2, 0]], 3),
            vec![1, 0, 2],
        );
    }
}
