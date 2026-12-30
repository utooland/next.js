use std::future::IntoFuture;

use anyhow::Result;
use either::Either;
use turbo_tasks::{ReadRef, ResolvedVc, TryJoinIterExt, Vc};
use turbopack_core::{
    chunk::{ChunkItem, ChunkItems, ChunkingContext, batch_info},
    code_builder::Code,
};

use crate::{
    chunk::{
        CodeModuleIdAndPath,
        batch::{EcmascriptChunkItemBatchGroup, EcmascriptChunkItemOrBatchWithAsyncInfo},
        batch_group_code_module_ids_and_paths, item_code_module_ids_and_paths,
    },
    emit_options::{ChunkItemMinifyOptions, EcmascriptEmitOptions},
    minify::minify,
};

/// How a JavaScript chunk is minified.
pub enum ChunkMinification {
    None,
    PerItem(ResolvedVc<ChunkItemMinifyOptions>),
    WholeChunk(ReadRef<EcmascriptEmitOptions>),
}

impl ChunkMinification {
    pub async fn for_chunking_context(
        chunking_context: Vc<Box<dyn ChunkingContext>>,
    ) -> Result<Self> {
        let Some(options) = EcmascriptEmitOptions::for_chunking_context(chunking_context).await?
        else {
            return Ok(Self::None);
        };
        let value = options.await?;
        if value.minify_whole_chunk {
            return Ok(if value.standalone_minify_options.is_some() {
                Self::WholeChunk(value)
            } else {
                Self::None
            });
        }
        if value.chunk_item_minify_options.is_none() {
            return Ok(Self::None);
        }
        Ok(Self::PerItem(
            options.chunk_item_minify().to_resolved().await?,
        ))
    }

    pub fn per_item(&self) -> Option<ResolvedVc<ChunkItemMinifyOptions>> {
        match self {
            Self::PerItem(options) => Some(*options),
            Self::None | Self::WholeChunk(_) => None,
        }
    }

    pub fn finish_chunk(&self, code: Code, source_maps: bool) -> Result<Code> {
        if let Self::WholeChunk(options) = self
            && let Some(swc_options) = &options.standalone_minify_options
        {
            return minify(code, source_maps, swc_options);
        }
        Ok(code)
    }
}

/// Options for minifying individual items during sizing and emission. These options are part of
/// the per-item tasks' cache keys. Whole-chunk minification sizes items before minifying.
pub async fn chunk_item_minify_options(
    chunking_context: Vc<Box<dyn ChunkingContext>>,
) -> Result<Option<ResolvedVc<ChunkItemMinifyOptions>>> {
    Ok(ChunkMinification::for_chunking_context(chunking_context)
        .await?
        .per_item())
}

#[turbo_tasks::value(shared)]
pub struct EcmascriptChunkContent {
    pub chunk_items: Vec<EcmascriptChunkItemOrBatchWithAsyncInfo>,
    pub batch_groups: Vec<ResolvedVc<EcmascriptChunkItemBatchGroup>>,
}

#[turbo_tasks::value_impl]
impl EcmascriptChunkContent {
    #[turbo_tasks::function]
    pub async fn included_chunk_items(&self) -> Result<Vc<ChunkItems>> {
        Ok(ChunkItems(
            self.chunk_items
                .iter()
                .map(async |item| match item {
                    EcmascriptChunkItemOrBatchWithAsyncInfo::ChunkItem(item) => {
                        Ok(Either::Left(item.chunk_item))
                    }
                    EcmascriptChunkItemOrBatchWithAsyncInfo::Batch(batch) => {
                        Ok(Either::Right(batch.await?))
                    }
                })
                .try_join()
                .await?
                .iter()
                .flat_map(|item| match item {
                    Either::Left(item) => Either::Left(std::iter::once(*item)),
                    Either::Right(batch) => {
                        Either::Right(batch.chunk_items.iter().map(|item| item.chunk_item))
                    }
                })
                .map(ResolvedVc::upcast::<Box<dyn ChunkItem>>)
                .collect(),
        )
        .cell())
    }
}

impl EcmascriptChunkContent {
    /// Returns the code of every chunk item, each minified on its own if `minify` asks for it.
    pub async fn chunk_item_code_module_ids_and_paths(
        &self,
        minify: Option<Vc<ChunkItemMinifyOptions>>,
        source_maps: bool,
    ) -> Result<Vec<CodeModuleIdAndPath>> {
        // Source maps only affect the minification. Normalize the flag otherwise so it doesn't fork
        // the per-item tasks for chunks that aren't minified.
        let source_maps = source_maps && minify.is_some();
        let chunk_item_groups = batch_info(
            &self.batch_groups,
            &self.chunk_items,
            |batch| batch_group_code_module_ids_and_paths(batch, minify, source_maps).into_future(),
            |item| item_code_module_ids_and_paths(item.clone(), minify, source_maps).into_future(),
        )
        .await?;
        let mut chunk_items = chunk_item_groups
            .iter()
            .flat_map(|items| items.iter().cloned())
            .collect::<Vec<_>>();
        // Strict items come first so they form one contiguous group (see `write_module_factories`).
        // Within each group, sort by module path so that similar modules stay together and the
        // chunks gzip better.
        chunk_items.sort_by(|a, b| (!a.strict, &a.path, &a.id).cmp(&(!b.strict, &b.path, &b.id)));
        Ok(chunk_items)
    }
}
