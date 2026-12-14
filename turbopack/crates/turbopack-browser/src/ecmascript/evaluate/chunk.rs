use std::io::Write;

use anyhow::Result;
use either::Either;
use indoc::writedoc;
use serde::Serialize;
use turbo_rcstr::{RcStr, rcstr};
use turbo_tasks::{FxIndexSet, ResolvedVc, TryJoinIterExt, ValueToString, Vc, turbobail};
use turbo_tasks_fs::{File, FileContent, FileSystemPath};
use turbo_tasks_hash::HashAlgorithm;
use turbopack_core::{
    asset::{Asset, AssetContent},
    chunk::{
        Chunk, ChunkData, ChunkingContext, ChunksData, EvaluatableAssets, ModuleChunkItemIdExt,
        ModuleId,
    },
    code_builder::{Code, CodeBuilder},
    ident::AssetIdent,
    json::RcJsonRawValue,
    module::Module,
    module_graph::ModuleGraph,
    output::{OutputAsset, OutputAssets, OutputAssetsReference, OutputAssetsWithReferenced},
    source_map::{GenerateSourceMap, SourceMapAsset, SourceMapType},
};
use turbopack_ecmascript::{
    chunk::{EcmascriptChunkData, EcmascriptChunkPlaceable},
    emit_options::EcmascriptEmitOptions,
    minify::minify,
    references::external_module::CachedExternalModule,
    utils::StringifyJs,
    worker_chunk::{WorkerType, module::WorkerLoaderModule},
};
use turbopack_ecmascript_runtime::{RuntimeType, browser_runtime_options};

use crate::{
    BrowserChunkingContext,
    chunking_context::{CURRENT_CHUNK_METHOD_DOCUMENT_CURRENT_SCRIPT_EXPR, CurrentChunkMethod},
    ecmascript::chunk::EcmascriptBrowserChunk,
};

/// An Ecmascript chunk that registers an entrypoint's chunks and runtime module
/// IDs onto the browser-global chunk queue, which the shared
/// [`crate::ecmascript::evaluate::runtime::EcmascriptBrowserRuntimeChunk`] drains.
#[turbo_tasks::value(shared)]
#[derive(Clone, ValueToString)]
#[value_to_string("Ecmascript Browser Evaluate Chunk")]
pub struct EcmascriptBrowserEvaluateChunk {
    chunking_context: ResolvedVc<BrowserChunkingContext>,
    ident: ResolvedVc<AssetIdent>,
    other_chunks: ResolvedVc<OutputAssets>,
    /// Entry-private registrations emitted before this bootstrap, in their original order.
    pub embedded_chunks: Vec<ResolvedVc<EcmascriptBrowserChunk>>,
    evaluatable_assets: ResolvedVc<EvaluatableAssets>,
    // TODO(sokra): It's weird to use ModuleGraph here, we should convert evaluatable_assets to a
    // list of chunk items before passing it to this struct.
    module_graph: ResolvedVc<ModuleGraph>,
    /// Worker chunk paths belong to the outer entry bootstrap, rather than the
    /// worker's own chunks, so recursive workers do not hash their own paths.
    include_worker_manifest: bool,
}

#[turbo_tasks::value_impl]
impl EcmascriptBrowserEvaluateChunk {
    /// Creates a new [`Vc<EcmascriptBrowserEvaluateChunk>`].
    #[turbo_tasks::function]
    pub fn new(
        chunking_context: ResolvedVc<BrowserChunkingContext>,
        ident: ResolvedVc<AssetIdent>,
        other_chunks: ResolvedVc<OutputAssets>,
        evaluatable_assets: ResolvedVc<EvaluatableAssets>,
        module_graph: ResolvedVc<ModuleGraph>,
        include_worker_manifest: bool,
    ) -> Vc<Self> {
        EcmascriptBrowserEvaluateChunk {
            chunking_context,
            ident,
            other_chunks,
            embedded_chunks: Vec::new(),
            evaluatable_assets,
            module_graph,
            include_worker_manifest,
        }
        .cell()
    }

    /// The caller must ensure these registrations are exclusive to this browser entry.
    /// They no longer have separate files or appear in the runtime's otherChunks list.
    #[turbo_tasks::function]
    pub async fn with_embedded_chunks(
        &self,
        embedded_chunks: Vec<ResolvedVc<EcmascriptBrowserChunk>>,
    ) -> Result<Vc<Self>> {
        let mut selected: FxIndexSet<_> = embedded_chunks.into_iter().collect();
        let mut embedded_chunks = Vec::with_capacity(selected.len());
        let mut other_chunks = Vec::new();
        for &asset in self.other_chunks.await?.iter() {
            if let Some(chunk) = ResolvedVc::try_downcast_type::<EcmascriptBrowserChunk>(asset)
                && selected.swap_remove(&chunk)
            {
                embedded_chunks.push(chunk);
            } else {
                other_chunks.push(asset);
            }
        }
        if !selected.is_empty() || !self.embedded_chunks.is_empty() {
            turbobail!("Expected registrations from an unmodified browser entry");
        }
        Ok(Self {
            other_chunks: ResolvedVc::cell(other_chunks),
            embedded_chunks,
            ..self.clone()
        }
        .cell())
    }

    #[turbo_tasks::function]
    pub async fn chunks_data(&self) -> Result<Vc<ChunksData>> {
        Ok(ChunkData::from_assets(
            self.chunking_context.output_root().owned().await?,
            *self.other_chunks,
        ))
    }

    #[turbo_tasks::function]
    pub fn ident(&self) -> Vc<AssetIdent> {
        *self.ident
    }

    #[turbo_tasks::function]
    pub fn evaluatable_assets(&self) -> Vc<EvaluatableAssets> {
        *self.evaluatable_assets
    }

    #[turbo_tasks::function]
    pub fn module_graph(&self) -> Vc<ModuleGraph> {
        *self.module_graph
    }

    #[turbo_tasks::function]
    pub fn chunking_context(&self) -> Vc<Box<dyn ChunkingContext>> {
        Vc::upcast(*self.chunking_context)
    }

    /// The params for bootstrapping: other chunks plus runtime module IDs.
    ///
    /// The emitted evaluate-chunk file reuses these same params, while Next.js can
    /// inline them in production.
    #[turbo_tasks::function]
    pub(crate) async fn chunk_group_bootstrap_params(self: Vc<Self>) -> Result<Vc<RcJsonRawValue>> {
        let this = self.await?;

        let other_chunks_data = if this.chunking_context.entry_root_export().await?.is_some() {
            // Initial JS factories are embedded into exporting bootstraps. Requesting their
            // original assets as well would download and register the same code a second time.
            let remaining_chunks = this
                .other_chunks
                .await?
                .iter()
                .copied()
                .filter(|chunk| {
                    ResolvedVc::try_downcast_type::<EcmascriptBrowserChunk>(*chunk).is_none()
                })
                .collect();
            ChunkData::from_assets(
                this.chunking_context.output_root().owned().await?,
                Vc::cell(remaining_chunks),
            )
            .await?
        } else {
            self.chunks_data().await?
        };
        let other_chunks_data = other_chunks_data.iter().try_join().await?;
        let other_chunks_data: Vec<_> = other_chunks_data
            .iter()
            .map(|chunk_data| EcmascriptChunkData::new(chunk_data))
            .collect();

        let runtime_module_ids = this
            .evaluatable_assets
            .await?
            .iter()
            .map({
                let chunking_context = this.chunking_context;
                move |entry| async move {
                    if let Some(placeable) =
                        ResolvedVc::try_sidecast::<Box<dyn EcmascriptChunkPlaceable>>(*entry)
                    {
                        Ok(Some(
                            placeable
                                .chunk_item_id(Vc::upcast(*chunking_context))
                                .await?,
                        ))
                    } else {
                        Ok(None)
                    }
                }
            })
            .try_join()
            .await?
            .into_iter()
            .flatten()
            .collect();

        let mut worker_chunks_data = if this.include_worker_manifest {
            this.module_graph
                .await?
                .iter_reachable_modules()?
                .filter_map(ResolvedVc::try_downcast_type::<WorkerLoaderModule>)
                .map(async |worker_loader| {
                    if matches!(
                        worker_loader.await?.worker_type,
                        WorkerType::NodeWorkerThread
                    ) {
                        return Ok(None);
                    }
                    let chunking_context = Vc::upcast(*this.chunking_context);
                    let id = worker_loader.chunk_item_id(chunking_context).await?;
                    let chunks_data = worker_loader
                        .chunks_data(chunking_context, *this.module_graph)
                        .await?;
                    Ok(Some((id, chunks_data.iter().try_join().await?)))
                })
                .try_join()
                .await?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        worker_chunks_data.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        worker_chunks_data.dedup_by(|left, right| left.0 == right.0);
        let worker_chunks = worker_chunks_data
            .iter()
            .map(|(id, chunks)| {
                (
                    id.clone(),
                    chunks
                        .iter()
                        .map(|chunk_data| EcmascriptChunkData::new(chunk_data))
                        .collect(),
                )
            })
            .collect();

        let params = EcmascriptBrowserChunkRuntimeParams {
            other_chunks: &other_chunks_data,
            runtime_module_ids,
            worker_chunks,
        };

        Ok(RcJsonRawValue::from_serialize(&params)?.cell())
    }

    #[turbo_tasks::function]
    pub(crate) async fn code(self: Vc<Self>) -> Result<Vc<Code>> {
        let this = self.await?;
        let source_map_generation_options = *this
            .chunking_context
            .source_map_generation_options()
            .await?;

        let params = self.chunk_group_bootstrap_params().await?;
        // Use the configured chunk loading global variable to store the chunk here.
        // This allows multiple runtimes to coexist on the same page when using different global
        // names.
        let chunk_loading_global = this.chunking_context.chunk_loading_global().await?;
        let browser_global_ident = this.chunking_context.browser_global_ident().await?;
        let use_string_literal = matches!(
            *this.chunking_context.current_chunk_method().await?,
            CurrentChunkMethod::StringLiteral
        );
        // Lifetime hack to keep the path read alive for the borrow below.
        let chunk_path;
        let script_or_path = if use_string_literal {
            let output_root = this.chunking_context.output_root().await?;
            chunk_path = self.path().await?;
            let chunk_server_path = if let Some(path) = output_root.get_path_to(&chunk_path) {
                path
            } else {
                turbobail!("chunk path {chunk_path} is not in output root {output_root}");
            };
            Either::Left(StringifyJs(chunk_server_path))
        } else {
            Either::Right(CURRENT_CHUNK_METHOD_DOCUMENT_CURRENT_SCRIPT_EXPR)
        };
        let mut code = CodeBuilder::new(
            *this.chunking_context.debug_ids_enabled().await?,
            source_map_generation_options,
        );
        let entry_root_export = this.chunking_context.entry_root_export().await?;
        if let Some(export_name) = entry_root_export.as_ref() {
            writedoc!(
                code,
                r#"
                    (function(root, factory) {{
                        if (typeof exports === 'object' && typeof module === 'object')
                            module.exports = factory();
                        else if (typeof exports === 'object')
                            exports[{export_name}] = factory();
                        else
                            root[{export_name}] = factory();
                    }}(typeof self !== 'undefined' ? self : this, function() {{
                "#,
                export_name = StringifyJs(export_name),
            )?;
            // Synchronous entry exports require every initial JS factory to be available when
            // the factory returns. CSS and dynamically imported chunks keep their normal loading.
            for chunk in this.other_chunks.await?.iter() {
                if let Some(chunk) = ResolvedVc::try_downcast_type::<EcmascriptBrowserChunk>(*chunk)
                {
                    code.push_code(&*chunk.own_content().code_with_chunk_path(true).await?)?;
                    code += ";\n";
                }
            }
            writedoc!(
                code,
                r#"
                    var __entryRegistration__ = [{script_or_path}, {params}];
                    ({browser_global_ident}[{chunk_loading_global}] || ({browser_global_ident}[{chunk_loading_global}] = [])).push(__entryRegistration__);
                "#,
                chunk_loading_global = StringifyJs(&chunk_loading_global),
                params = params.get(),
            )?;
        } else {
            writedoc! {
            code,
            // `||=` would be better but we need to be es2020 compatible.
            // `x || (x = default)` avoids _writing_ the property in the common case.
            r#"
                ({browser_global_ident}[{chunk_loading_global}] || ({browser_global_ident}[{chunk_loading_global}] = [])).push([
                    {script_or_path},
                    {params}
                ]);
            "#,
            chunk_loading_global = StringifyJs(&chunk_loading_global),
            browser_global_ident = browser_global_ident,
            script_or_path = script_or_path,
            params = params.get(),
            }?;
        }

        // When the runtime is not shared across routes, inline the full browser runtime into this
        // evaluate chunk so the route is self-contained (the pre-shared-runtime behavior). When it
        // is shared, the runtime lives in a separate `runtime.js` asset instead.
        if !*this.chunking_context.shared_runtime().await? {
            let environment = this.chunking_context.environment();
            let output_root_to_root_path = this
                .chunking_context
                .output_root_to_root_path()
                .owned()
                .await?;
            let asset_context =
                turbopack::get_runtime_asset_context(environment, source_map_generation_options);
            let runtime_type = *this.chunking_context.runtime_type().await?;
            // Detect async modules from the whole-app graph in production. In development the graph
            // is per-page, so always include the machinery.
            let include_async_module_runtime = if matches!(runtime_type, RuntimeType::Production) {
                *this.module_graph.has_async_modules().await?
            } else {
                true
            };
            // Development graphs are per entry. Another entry or an HMR update can add an
            // external after this runtime has initialized, so keep its helpers available.
            let has_external_modules = if matches!(runtime_type, RuntimeType::Development) {
                true
            } else {
                this.module_graph
                    .await?
                    .iter_reachable_modules()?
                    .any(|module| {
                        ResolvedVc::try_downcast_type::<CachedExternalModule>(module).is_some()
                    })
            };
            match runtime_type {
                RuntimeType::Production | RuntimeType::Development => {
                    let runtime_code = turbopack_ecmascript_runtime::get_browser_runtime_code(
                        asset_context,
                        source_map_generation_options,
                        this.chunking_context.chunk_base_path(),
                        this.chunking_context.worker_configuration_options(),
                        this.chunking_context.asset_suffix(),
                        runtime_type,
                        output_root_to_root_path,
                        this.chunking_context.chunk_loading_global(),
                        this.chunking_context.cross_origin(),
                        this.chunking_context.chunk_load_retry(),
                        this.chunking_context.chunk_loading(),
                        browser_runtime_options(
                            include_async_module_runtime,
                            has_external_modules,
                            this.chunking_context.entry_root_export().owned().await?,
                            *this.chunking_context.generate_component_chunks().await?,
                            this.chunking_context
                                .bootstrap_metadata_attribute()
                                .owned()
                                .await?,
                        ),
                    );
                    code.push_code(&*runtime_code.await?)?;
                }
                #[cfg(feature = "test")]
                RuntimeType::Dummy => {
                    let runtime_code = turbopack_ecmascript_runtime::get_dummy_runtime_code();
                    code.push_code(&runtime_code)?;
                }
            }
        }

        if entry_root_export.is_some() {
            writedoc!(
                code,
                r#"
                    return {browser_global_ident}[{chunk_loading_global}].getEntryExports(__entryRegistration__);
                    }}));
                "#,
                chunk_loading_global = StringifyJs(&chunk_loading_global),
            )?;
        }

        let mut code = code.build();

        let ecma_opts =
            EcmascriptEmitOptions::get_or_default(Vc::upcast(*this.chunking_context)).await?;
        if let Some(ref swc_opts) = ecma_opts.swc_minify_options {
            code = minify(
                code,
                this.chunking_context
                    .emitted_source_map_type()
                    .await?
                    .is_some(),
                swc_opts,
            )?;
        }

        // Keep the original factory wrappers and source maps. These registrations share
        // the entry's current script and must run before the runtime can evaluate the entry.
        if !this.embedded_chunks.is_empty() {
            let mut combined = CodeBuilder::new(
                *this.chunking_context.debug_ids_enabled().await?,
                source_map_generation_options,
            );
            for chunk in &this.embedded_chunks {
                combined.push_code(&*chunk.own_content().code().await?)?;
                combined += ";\n";
            }
            combined.push_code(&code)?;
            code = combined.build();
        }
        Ok(code.cell())
    }

    #[turbo_tasks::function]
    async fn ident_for_path(&self) -> Result<Vc<AssetIdent>> {
        let mut ident = self
            .ident
            .owned()
            .await?
            .with_modifier(rcstr!("ecmascript browser evaluate chunk"));

        let evaluatable_assets = self.evaluatable_assets.await?;
        ident.modifiers.extend(
            evaluatable_assets
                .iter()
                .map(|entry| entry.ident_string().owned())
                .try_join()
                .await?,
        );
        ident.modifiers.extend(
            self.other_chunks
                .await?
                .iter()
                .map(|chunk| chunk.path().to_string().owned())
                .try_join()
                .await?,
        );

        for chunk in &self.embedded_chunks {
            ident
                .modifiers
                .push(chunk.chunk().ident().to_string().owned().await?);
        }
        Ok(ident.into_vc())
    }

    #[turbo_tasks::function]
    async fn source_map(self: Vc<Self>) -> Result<Vc<SourceMapAsset>> {
        let this = self.await?;
        Ok(SourceMapAsset::new_for_output_asset(
            Vc::upcast(*this.chunking_context),
            Vc::upcast(self),
            Vc::upcast(self),
        ))
    }
}

#[turbo_tasks::value_impl]
impl OutputAssetsReference for EcmascriptBrowserEvaluateChunk {
    #[turbo_tasks::function]
    async fn references(self: Vc<Self>) -> Result<Vc<OutputAssetsWithReferenced>> {
        let this = self.await?;
        let mut references = Vec::new();

        let include_source_map = *this
            .chunking_context
            .reference_chunk_source_maps(Vc::upcast(self))
            .await?;

        if include_source_map {
            references.push(ResolvedVc::upcast(self.source_map().to_resolved().await?));
        }

        references.extend(this.other_chunks.await?.iter().copied());

        if !this.embedded_chunks.is_empty() {
            // Reference the underlying chunks, not the browser output wrappers. The latter
            // would emit a separate source map for a file that no longer exists.
            let embedded = this
                .embedded_chunks
                .iter()
                .map(async |chunk| Ok(ResolvedVc::upcast(chunk.chunk().to_resolved().await?)))
                .try_join()
                .await?;
            return Ok(OutputAssetsWithReferenced {
                assets: ResolvedVc::cell(references),
                referenced_assets: OutputAssets::empty_resolved(),
                references: ResolvedVc::cell(embedded),
            }
            .cell());
        }

        Ok(OutputAssetsWithReferenced::from_assets(Vc::cell(
            references,
        )))
    }
}

#[turbo_tasks::value_impl]
impl OutputAsset for EcmascriptBrowserEvaluateChunk {
    #[turbo_tasks::function]
    async fn path(self: Vc<Self>) -> Result<Vc<FileSystemPath>> {
        let this = self.await?;
        let ident = self.ident_for_path();
        Ok(this.chunking_context.chunk_path(
            Some(Vc::upcast(self)),
            ident,
            Some(rcstr!("turbopack")),
            rcstr!(".js"),
        ))
    }
}

#[turbo_tasks::value_impl]
impl Asset for EcmascriptBrowserEvaluateChunk {
    #[turbo_tasks::function]
    async fn content_hash(
        self: Vc<Self>,
        salt: Vc<RcStr>,
        algorithm: HashAlgorithm,
    ) -> Result<Vc<Option<RcStr>>> {
        let emitted_ty = *self
            .await?
            .chunking_context
            .emitted_source_map_type()
            .await?;
        Ok(self.code().content_hash(salt, algorithm, emitted_ty))
    }

    #[turbo_tasks::function]
    async fn content(self: Vc<Self>) -> Result<Vc<AssetContent>> {
        Ok(AssetContent::file(
            FileContent::Content(File::from(
                self.code()
                    .to_rope_with_magic_comments(
                        *self
                            .await?
                            .chunking_context
                            .emitted_source_map_type()
                            .await?,
                        || self.source_map(),
                    )
                    .await?,
            ))
            .cell(),
        ))
    }
}

#[turbo_tasks::value_impl]
impl GenerateSourceMap for EcmascriptBrowserEvaluateChunk {
    #[turbo_tasks::function]
    fn generate_source_map(self: Vc<Self>, ty: SourceMapType) -> Vc<FileContent> {
        self.code().generate_source_map(ty)
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EcmascriptBrowserChunkRuntimeParams<'a, T> {
    /// Other chunks in the chunk group this chunk belongs to, if any. Does not
    /// include the chunk itself.
    ///
    /// These chunks must be loaed before the runtime modules can be
    /// instantiated.
    other_chunks: &'a [T],
    /// List of module IDs that this chunk should instantiate when executed.
    runtime_module_ids: Vec<ModuleId>,
    /// Web worker loaders look up these paths at runtime. Keeping this table
    /// outside worker chunks breaks cycles in their content-hashed filenames.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    worker_chunks: Vec<(ModuleId, Vec<T>)>,
}
