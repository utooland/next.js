use anyhow::Result;
use bincode::{Decode, Encode};
use bitfield::bitfield;
use turbo_rcstr::RcStr;
use turbo_tasks::{ResolvedVc, ShrinkToFit, Vc};
use turbo_tasks_hash::Xxh3Hash64Hasher;

use crate::{
    chunk::{NamedAsyncGroup, available_chunk_groups::AvailableChunkGroups},
    module::{Module, Modules},
    module_graph::{
        ModuleGraph,
        chunk_group_info::{AsyncLoaderRelevantChunkGroupsMap, ChunkGroupKey},
        module_batch::ChunkableModuleOrBatch,
    },
};

bitfield! {
    #[turbo_tasks::task_input]
    #[derive(Clone, Copy, Default, PartialEq, Eq, Hash, Encode, Decode)]
    pub struct AvailabilityFlags(u8);
    impl Debug;
    pub is_in_async_module, set_is_in_async_module: 0;
}

#[turbo_tasks::task_input]
#[derive(Eq, PartialEq, Hash, Clone, Copy, Debug, Encode, Decode)]
pub struct AvailabilityInfo {
    flags: AvailabilityFlags,
    /// Chunk groups whose contents are already available.
    available_chunk_groups: Option<ResolvedVc<AvailableChunkGroups>>,
    /// The isolated runtime, if its graph contains named async groups.
    isolated_root: Option<ResolvedVc<Box<dyn Module>>>,
    /// The root ChunkGroup::Entry
    entry_group: Option<ResolvedVc<Modules>>,
}

impl AvailabilityInfo {
    pub fn root() -> Self {
        Self {
            flags: AvailabilityFlags::default(),
            isolated_root: None,
            available_chunk_groups: None,
            entry_group: None,
        }
    }

    pub fn isolated_root(self) -> Option<ResolvedVc<Box<dyn Module>>> {
        self.isolated_root
    }

    pub fn named_async_chunk_group_key(self, group: NamedAsyncGroup) -> ChunkGroupKey {
        ChunkGroupKey::NamedAsync {
            group,
            isolated_root: self.isolated_root,
        }
    }

    pub fn async_chunk_group_key(
        self,
        module: ResolvedVc<Box<dyn Module>>,
        group: Option<NamedAsyncGroup>,
    ) -> ChunkGroupKey {
        match group {
            Some(group) => self.named_async_chunk_group_key(group),
            None => ChunkGroupKey::Async(module),
        }
    }

    pub fn available_chunk_groups(&self) -> Option<ResolvedVc<AvailableChunkGroups>> {
        self.available_chunk_groups
    }

    pub async fn with_chunk_group(
        self,
        module_graph: ResolvedVc<ModuleGraph>,
        chunk_group: ChunkGroupKey,
    ) -> Result<Self> {
        let isolated_root = match &chunk_group {
            ChunkGroupKey::Isolated(root) => module_graph
                .chunk_group_info()
                .runtime_chunk_groups()
                .contains_key(&Some(*root))
                .await?
                .then_some(*root),
            _ => self.isolated_root,
        };
        let chunk_group = module_graph
            .chunk_group_info()
            .get_index_of(chunk_group)
            .await? as u32;
        Ok(Self {
            flags: self.flags,
            isolated_root,
            available_chunk_groups: Some(
                if let Some(available_chunk_groups) = self.available_chunk_groups {
                    available_chunk_groups
                        .with_chunk_group(*module_graph, chunk_group)
                        .to_resolved()
                        .await?
                } else {
                    AvailableChunkGroups::new(*module_graph, chunk_group)
                        .to_resolved()
                        .await?
                },
            ),
            entry_group: self.entry_group,
        })
    }

    /// Whether the module or module batch is already part of one of the available chunk groups.
    pub async fn is_available(
        &self,
        module_graph: ResolvedVc<ModuleGraph>,
        item: ChunkableModuleOrBatch,
    ) -> Result<bool> {
        let Some(available_chunk_groups) = self.available_chunk_groups else {
            return Ok(false);
        };
        let available_chunk_groups = available_chunk_groups.await?;
        let module = match item {
            ChunkableModuleOrBatch::Module(module) => ResolvedVc::upcast(module),
            // All modules of a batch have the same chunk groups, so the first one is
            // representative.
            ChunkableModuleOrBatch::Batch(batch) => match batch.await?.modules.first() {
                Some(&module) => ResolvedVc::upcast(module),
                None => return Ok(false),
            },
            ChunkableModuleOrBatch::None(_) => return Ok(false),
        };
        let available = available_chunk_groups.chunk_groups(module_graph)?;
        // A keyed read of the one module's chunk groups, so this neither depends on the whole
        // `ChunkGroupInfo` nor on the chunk groups of other modules.
        Ok(module_graph
            .chunk_group_info()
            .module_chunk_groups()
            .get(&module)
            .await?
            .is_some_and(|groups| !groups.is_disjoint(available)))
    }

    pub fn in_async_module(self) -> Self {
        let mut flags = self.flags;
        flags.set_is_in_async_module(true);
        Self { flags, ..self }
    }

    pub fn is_in_async_module(&self) -> bool {
        self.flags.is_in_async_module()
    }

    pub fn with_entry_group(self, entry_group: ResolvedVc<Modules>) -> Self {
        Self {
            entry_group: Some(entry_group),
            ..self
        }
    }

    pub fn entry_group(&self) -> Option<ResolvedVc<Modules>> {
        self.entry_group
    }

    /// Reduces the availability to the canonical set that always produces the same chunks for the
    /// async chunk group of `module` (and everything chunked from it). Use it for the availability
    /// an async loader is created with, so parents that make the same modules available share one
    /// async loader instead of each creating its own. The entry group is dropped unless chunking
    /// reaches a collecting module. See
    /// [`crate::module_graph::chunk_group_info::AsyncLoaderRelevantChunkGroups::canonicalize`].
    ///
    /// An [`crate::module::ActivatableModule`] can gain references later, so its async loader
    /// keeps the availability as is, and so does every module without an entry (see
    /// [`AsyncLoaderRelevantChunkGroupsMap`]). When the chunking of `module` reaches an
    /// activatable module, the result is only a subset of `self` and keeps the entry group.
    ///
    /// Not a `turbo_tasks::function`, to avoid a task per parent availability and module. It reads
    /// a single entry of the keyed [`AsyncLoaderRelevantChunkGroupsMap`] cell, and equal results
    /// share one cell through [`AvailableChunkGroups::from_chunk_groups`].
    pub async fn canonicalize_for_async_loader(
        self,
        module_graph: ResolvedVc<ModuleGraph>,
        module: ResolvedVc<Box<dyn Module>>,
    ) -> Result<Self> {
        self.canonicalize_for_async_group(module_graph, ChunkGroupKey::Async(module))
            .await
    }

    pub(crate) async fn canonicalize_for_async_group(
        self,
        module_graph: ResolvedVc<ModuleGraph>,
        group: ChunkGroupKey,
    ) -> Result<Self> {
        self.canonicalize_for_async_loader_with(
            module_graph,
            module_graph
                .chunk_group_info()
                .async_loader_relevant_chunk_groups(),
            group,
        )
        .await
    }

    /// [`AvailabilityInfo::canonicalize_for_async_loader`] with the relevant chunk groups of
    /// `module_graph` passed in.
    pub(crate) async fn canonicalize_for_async_loader_with(
        self,
        module_graph: ResolvedVc<ModuleGraph>,
        relevant_chunk_groups: Vc<AsyncLoaderRelevantChunkGroupsMap>,
        group: ChunkGroupKey,
    ) -> Result<Self> {
        let Some(relevant) = relevant_chunk_groups.get(&group).await? else {
            return Ok(self);
        };
        let available_chunk_groups = match self.available_chunk_groups {
            Some(available_chunk_groups) => {
                let available_chunk_groups = available_chunk_groups.await?;
                let mut canonical =
                    relevant.canonicalize(available_chunk_groups.chunk_groups(module_graph)?);
                if canonical.is_zero() {
                    None
                } else {
                    // The set is stored as a task input, but the set operations in `canonicalize`
                    // can leave leading and trailing zero blocks.
                    canonical.shrink_to_fit();
                    Some(
                        AvailableChunkGroups::from_chunk_groups(*module_graph, canonical)
                            .to_resolved()
                            .await?,
                    )
                }
            }
            None => None,
        };
        Ok(Self {
            flags: self.flags,
            isolated_root: self.isolated_root,
            available_chunk_groups,
            entry_group: if relevant.needs_entry_group() {
                self.entry_group
            } else {
                None
            },
        })
    }

    pub async fn ident(&self) -> Result<Option<RcStr>> {
        let available = match self.available_chunk_groups {
            Some(groups) => Some(*groups.hash().await?),
            None => None,
        };
        if let Some(root) = self.isolated_root {
            // Even an unnamed loader can reach a named group with different factories in the
            // page and the worker. Keep their HMR and availability-based asset identities apart.
            let mut hasher = Xxh3Hash64Hasher::new();
            hasher.write_value(available);
            hasher.write_ref(&*root.ident_string().await?);
            return Ok(Some(hasher.finish().to_string().into()));
        }
        Ok(available.map(|hash| hash.to_string().into()))
    }
}
