use anyhow::Result;
use bincode::{Decode, Encode};
use turbo_rcstr::{RcStr, rcstr};
use turbo_tasks::{ResolvedVc, Vc};
use turbopack_core::{
    chunk::{
        ChunkableModule, ChunkingContext, NamedAsyncGroup, availability_info::AvailabilityInfo,
    },
    ident::AssetIdent,
    module::Module,
    module_graph::{
        ModuleGraph,
        chunk_group_info::{ChunkGroup, ChunkGroupKey},
        module_batch::ChunkableModuleOrBatch,
    },
};

pub mod module;
pub mod proxy;

/// Actual import targets whose loader can request the assets referenced by a synthetic item.
pub async fn async_load_targets(module: ResolvedVc<Box<dyn Module>>) -> Result<Option<ChunkGroup>> {
    use crate::manifest::{chunk_asset::ManifestAsyncModule, loader_module::ManifestLoaderModule};
    let target = if let Some(loader) =
        ResolvedVc::try_downcast_type::<module::AsyncLoaderModule>(module)
    {
        loader.await?.inner
    } else if let Some(loader) = ResolvedVc::try_downcast_type::<ManifestLoaderModule>(module) {
        loader.await?.inner
    } else if let Some(manifest) = ResolvedVc::try_downcast_type::<ManifestAsyncModule>(module) {
        let manifest = manifest.await?;
        return Ok(Some(
            manifest
                .group
                .entries(*manifest.module_graph, manifest.availability_info)
                .await?,
        ));
    } else {
        return Ok(None);
    };
    Ok(Some(ChunkGroup::Async(ResolvedVc::upcast(target))))
}

/// The set of factories to fetch. A loader separately records which factory to evaluate.
#[turbo_tasks::task_input]
#[derive(Clone, Debug, PartialEq, Eq, Hash, Encode, Decode)]
pub enum AsyncChunkGroup {
    Module(ResolvedVc<Box<dyn ChunkableModule>>),
    Named(NamedAsyncGroup),
}

impl AsyncChunkGroup {
    pub(crate) fn new(
        module: ResolvedVc<Box<dyn ChunkableModule>>,
        group: Option<NamedAsyncGroup>,
    ) -> Self {
        group.map_or(Self::Module(module), Self::Named)
    }

    pub(crate) fn key(&self, availability: AvailabilityInfo) -> ChunkGroupKey {
        match self {
            Self::Module(module) => ChunkGroupKey::Async(ResolvedVc::upcast(*module)),
            Self::Named(group) => availability.named_async_chunk_group_key(group.clone()),
        }
    }

    async fn entries(
        &self,
        graph: Vc<ModuleGraph>,
        availability: AvailabilityInfo,
    ) -> Result<ChunkGroup> {
        match self {
            Self::Module(module) => Ok(ChunkGroup::Async(ResolvedVc::upcast(*module))),
            Self::Named(_) => {
                graph
                    .chunk_group_info()
                    .get_chunk_group(self.key(availability))
                    .await
            }
        }
    }

    pub(crate) async fn ident(
        &self,
        context: ResolvedVc<Box<dyn ChunkingContext>>,
        availability: AvailabilityInfo,
    ) -> Result<Vc<AssetIdent>> {
        match self {
            Self::Module(module) => Ok(module.ident()),
            Self::Named(group) => {
                let path = context.root_path().await?.join("named-async-group.js")?;
                let mut ident = with_group(AssetIdent::from_path(path), group);
                if let Some(root) = availability.isolated_root() {
                    ident = ident
                        .with_asset(rcstr!("isolated root"), root.ident().to_resolved().await?);
                }
                Ok(ident.into_vc())
            }
        }
    }

    pub(crate) async fn is_available(
        &self,
        graph: ResolvedVc<ModuleGraph>,
        context: ResolvedVc<Box<dyn ChunkingContext>>,
        availability: AvailabilityInfo,
    ) -> Result<bool> {
        let batches = graph.module_batches(context.batching_config()).await?;
        for entry in self.entries(*graph, availability).await?.entries() {
            let Some(batch) =
                ChunkableModuleOrBatch::from_module_or_batch(batches.get_entry(entry).await?)
            else {
                return Ok(false);
            };
            if !availability.is_available(graph, batch).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn with_group(mut ident: AssetIdent, group: &NamedAsyncGroup) -> AssetIdent {
    ident = ident
        .with_modifier(rcstr!("named async group"))
        .with_modifier(group.name.clone());
    if let Some(layer) = &group.layer {
        ident = ident.with_modifier(layer.clone());
    }
    ident
}

pub(crate) async fn loader_ident(
    module: Vc<Box<dyn ChunkableModule>>,
    group: Option<&NamedAsyncGroup>,
    modifier: RcStr,
) -> Result<Vc<AssetIdent>> {
    let mut ident = module.ident().owned().await?;
    if let Some(group) = group {
        ident = with_group(ident, group);
    }
    Ok(ident.with_modifier(modifier).into_vc())
}
