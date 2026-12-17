use anyhow::{Result, bail};
use indoc::formatdoc;
use smallvec::smallvec;
use tracing::Instrument;
use turbo_rcstr::{RcStr, rcstr};
use turbo_tasks::{ResolvedVc, TryJoinIterExt, ValueToString, Vc};
use turbopack_core::{
    chunk::{
        AsyncModuleInfo, ChunkData, ChunkableModule, ChunkingContext, ChunksData,
        ModuleChunkItemIdExt, ModuleId, NamedAsyncGroup, OptionChunkGroupResult,
        availability_info::AvailabilityInfo,
    },
    ident::AssetIdent,
    module::{Module, ModuleSideEffects},
    module_graph::ModuleGraph,
    output::OutputAssetsWithReferenced,
    reference::ModuleReferences,
};

use super::{AsyncChunkGroup, loader_ident};
use crate::{
    chunk::{
        EcmascriptChunkItemContent, EcmascriptChunkItemOptions, EcmascriptChunkPlaceable,
        EcmascriptChunkType, EcmascriptExports, data::EcmascriptChunkData, ecmascript_chunk_item,
    },
    runtime_functions::{TURBOPACK_EXPORT_VALUE, TURBOPACK_LOAD, TURBOPACK_MODULE},
    utils::{StringifyJs, StringifyModuleId},
};

/// HMR tracks all loader paths. Only simple URLs can share a chunk-local
/// table because complex descriptors carry additional runtime metadata.
#[turbo_tasks::value(shared)]
#[derive(Debug)]
pub struct LoaderPaths {
    pub target: ModuleId,
    pub paths: Vec<RcStr>,
    pub can_share: bool,
}

/// The AsyncLoaderModule is a module that loads another module async, by
/// putting it into a separate chunk group.
#[turbo_tasks::value]
pub struct AsyncLoaderModule {
    pub inner: ResolvedVc<Box<dyn ChunkableModule>>,
    group: Option<NamedAsyncGroup>,
    pub chunking_context: ResolvedVc<Box<dyn ChunkingContext>>,
    pub availability_info: AvailabilityInfo,
}

#[turbo_tasks::value_impl]
impl AsyncLoaderModule {
    #[turbo_tasks::function]
    pub fn new(
        module: ResolvedVc<Box<dyn ChunkableModule>>,
        chunking_context: ResolvedVc<Box<dyn ChunkingContext>>,
        availability_info: AvailabilityInfo,
        group: Option<NamedAsyncGroup>,
    ) -> Vc<Self> {
        Self::cell(AsyncLoaderModule {
            inner: module,
            group,
            chunking_context,
            availability_info,
        })
    }

    #[turbo_tasks::function]
    pub async fn asset_ident_for(
        module: Vc<Box<dyn ChunkableModule>>,
        group: Option<NamedAsyncGroup>,
    ) -> Result<Vc<AssetIdent>> {
        loader_ident(module, group.as_ref(), rcstr!("async loader")).await
    }

    /// The chunk group this loader loads, or `None` when `inner` is already available and
    /// nothing needs to be loaded.
    #[turbo_tasks::function]
    pub async fn chunk_group_result(
        &self,
        module_graph: Vc<ModuleGraph>,
    ) -> Result<Vc<OptionChunkGroupResult>> {
        let group = AsyncChunkGroup::new(self.inner, self.group.clone());
        if group
            .is_available(
                module_graph.to_resolved().await?,
                self.chunking_context,
                self.availability_info,
            )
            .await?
        {
            return Ok(Vc::cell(None));
        }
        Ok(Vc::cell(Some(
            self.chunking_context
                .chunk_group(
                    group
                        .ident(self.chunking_context, self.availability_info)
                        .await?,
                    smallvec![group.key(self.availability_info)],
                    module_graph,
                    self.availability_info,
                )
                .to_resolved()
                .await?,
        )))
    }

    #[turbo_tasks::function]
    pub(super) async fn chunk_group(
        self: Vc<Self>,
        module_graph: Vc<ModuleGraph>,
    ) -> Result<Vc<OutputAssetsWithReferenced>> {
        let Some(chunk_group) = *self.chunk_group_result(module_graph).await? else {
            return Ok(OutputAssetsWithReferenced {
                assets: ResolvedVc::cell(vec![]),
                referenced_assets: ResolvedVc::cell(vec![]),
                references: ResolvedVc::cell(vec![]),
            }
            .cell());
        };
        Ok(chunk_group.output_assets_with_referenced())
    }

    #[turbo_tasks::function]
    async fn chunks_data(self: Vc<Self>, module_graph: Vc<ModuleGraph>) -> Result<Vc<ChunksData>> {
        let this = self.await?;
        let span = tracing::info_span!(
            "compute async chunks",
            name = self.ident().to_string().await?.as_str()
        );
        async move {
            Ok(ChunkData::from_assets(
                this.chunking_context.output_root().owned().await?,
                *self.chunk_group(module_graph).await?.assets,
            ))
        }
        .instrument(span)
        .await
    }
}

#[turbo_tasks::value_impl]
impl Module for AsyncLoaderModule {
    #[turbo_tasks::function]
    fn ident(&self) -> Vc<AssetIdent> {
        Self::asset_ident_for(*self.inner, self.group.clone())
    }

    #[turbo_tasks::function]
    fn source(&self) -> Vc<turbopack_core::source::OptionSource> {
        Vc::cell(None)
    }

    #[turbo_tasks::function]
    async fn references(self: Vc<Self>) -> Result<Vc<ModuleReferences>> {
        bail!("AsyncLoaderModule::references should never be called")
    }

    #[turbo_tasks::function]
    fn side_effects(self: Vc<Self>) -> Vc<ModuleSideEffects> {
        ModuleSideEffects::SideEffectFree.cell()
    }
}

#[turbo_tasks::value_impl]
impl ChunkableModule for AsyncLoaderModule {
    #[turbo_tasks::function]
    fn as_chunk_item(
        self: ResolvedVc<Self>,
        module_graph: ResolvedVc<ModuleGraph>,
        chunking_context: ResolvedVc<Box<dyn ChunkingContext>>,
    ) -> Vc<Box<dyn turbopack_core::chunk::ChunkItem>> {
        ecmascript_chunk_item(ResolvedVc::upcast(self), module_graph, chunking_context)
    }
}

#[turbo_tasks::value_impl]
impl EcmascriptChunkPlaceable for AsyncLoaderModule {
    #[turbo_tasks::function]
    fn get_exports(&self) -> Vc<EcmascriptExports> {
        EcmascriptExports::Value.cell()
    }

    #[turbo_tasks::function]
    async fn chunk_item_content(
        self: Vc<Self>,
        chunking_context: Vc<Box<dyn ChunkingContext>>,
        module_graph: Vc<ModuleGraph>,
        _async_module_info: Option<Vc<AsyncModuleInfo>>,
        estimated: bool,
    ) -> Result<Vc<EcmascriptChunkItemContent>> {
        let supports_arrow_functions = *chunking_context
            .environment()
            .runtime_versions()
            .supports_arrow_functions()
            .await?;
        let options = EcmascriptChunkItemOptions {
            supports_arrow_functions,
            ..Default::default()
        };
        let hot_module_replacement = *chunking_context.is_hot_module_replacement_enabled().await?;
        let accept_loader_update = |code: String| {
            if hot_module_replacement {
                // Only the generated chunk URLs changed. The runtime looks up this loader by
                // module ID on every import and tracks the imported module's original parent.
                format!("{TURBOPACK_MODULE}.hot.accept();\n{code}")
            } else {
                code
            }
        };
        let parent_import_function = if supports_arrow_functions {
            "(parentImport) => {"
        } else {
            "function(parentImport) {"
        };
        let no_args_function = if supports_arrow_functions {
            "() => {"
        } else {
            "function() {"
        };
        let empty_function = if supports_arrow_functions {
            "() => {}"
        } else {
            "function() {}"
        };
        let load_chunk_function = if supports_arrow_functions {
            format!("(chunk) => {TURBOPACK_LOAD}(chunk)")
        } else {
            format!("function(chunk) {{ return {TURBOPACK_LOAD}(chunk); }}")
        };

        if estimated {
            let code = formatdoc! {
                r#"
                    {TURBOPACK_EXPORT_VALUE}({parent_import_function}
                        return Promise.all([].map({load_chunk_function})).then({empty_function});
                    }});
                "#,
            };
            return Ok(EcmascriptChunkItemContent {
                inner_code: accept_loader_update(code).into(),
                options,
                ..Default::default()
            }
            .cell());
        }

        let this = self.await?;

        let id = if let Some(placeable) =
            ResolvedVc::try_downcast::<Box<dyn EcmascriptChunkPlaceable>>(this.inner)
        {
            Some(placeable.chunk_item_id(chunking_context).await?)
        } else {
            None
        };
        let id = id.as_ref();

        let chunks_data = self.chunks_data(module_graph).await?;
        let chunks_data = chunks_data.iter().try_join().await?;
        let chunks_data: Vec<_> = chunks_data
            .iter()
            .map(|chunk_data| EcmascriptChunkData::new(chunk_data))
            .collect();

        let code = match (id, chunks_data.is_empty()) {
            (Some(id), true) => {
                formatdoc! {
                    r#"
                        {TURBOPACK_EXPORT_VALUE}({parent_import_function}
                            return Promise.resolve().then({no_args_function}
                                return parentImport({id});
                            }});
                        }});
                    "#,
                    id = StringifyModuleId(id),
                }
            }
            (Some(id), false) => {
                formatdoc! {
                    r#"
                        {TURBOPACK_EXPORT_VALUE}({parent_import_function}
                            return Promise.all({chunks:#}.map({load_chunk_function})).then({no_args_function}
                                return parentImport({id});
                            }});
                        }});
                    "#,
                    chunks = StringifyJs(&chunks_data),
                    id = StringifyModuleId(id),
                }
            }
            (None, true) => {
                formatdoc! {
                    r#"
                        {TURBOPACK_EXPORT_VALUE}({parent_import_function}
                            return Promise.resolve();
                        }});
                    "#,
                }
            }
            (None, false) => {
                formatdoc! {
                    r#"
                        {TURBOPACK_EXPORT_VALUE}({parent_import_function}
                            return Promise.all({chunks:#}.map({load_chunk_function})).then({empty_function});
                        }});
                    "#,
                    chunks = StringifyJs(&chunks_data),
                }
            }
        };

        let loader_paths = if let Some(target) = id
            && hot_module_replacement
            && !chunks_data.is_empty()
            && chunking_context
                .dev_chunking_configs()
                .await?
                .contains_key(&ResolvedVc::upcast(
                    Vc::<EcmascriptChunkType>::default().to_resolved().await?,
                )) {
            let mut can_share = supports_arrow_functions;
            let paths = chunks_data
                .iter()
                .map(|chunk| match chunk {
                    EcmascriptChunkData::Simple(path) => RcStr::from(*path),
                    EcmascriptChunkData::WithRuntimeInfo { path, .. } => {
                        can_share = false;
                        RcStr::from(*path)
                    }
                })
                .collect();
            Some(
                LoaderPaths {
                    target: target.clone(),
                    paths,
                    can_share,
                }
                .resolved_cell(),
            )
        } else {
            None
        };
        Ok(EcmascriptChunkItemContent {
            loader_paths,
            inner_code: accept_loader_update(code).into(),
            options,
            ..Default::default()
        }
        .cell())
    }

    #[turbo_tasks::function]
    async fn chunk_item_content_ident(
        self: Vc<Self>,
        _chunking_context: Vc<Box<dyn ChunkingContext>>,
        module_graph: Vc<ModuleGraph>,
    ) -> Result<Vc<AssetIdent>> {
        let this = self.await?;

        let nested_async_availability = this
            .chunking_context
            .is_nested_async_availability_enabled()
            .await?;

        let availability_ident = if *nested_async_availability {
            Some(
                self.chunks_data(module_graph)
                    .hash()
                    .await?
                    .to_string()
                    .into(),
            )
        } else {
            this.availability_info.ident().await?
        };

        Ok(if let Some(availability_ident) = availability_ident {
            self.ident()
                .owned()
                .await?
                .with_modifier(availability_ident)
                .into_vc()
        } else {
            self.ident()
        })
    }

    #[turbo_tasks::function]
    fn chunk_item_output_assets(
        self: Vc<Self>,
        _chunking_context: Vc<Box<dyn ChunkingContext>>,
        module_graph: Vc<ModuleGraph>,
    ) -> Vc<OutputAssetsWithReferenced> {
        self.chunk_group(module_graph)
    }
}
