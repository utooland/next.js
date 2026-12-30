use std::{cmp::min, sync::LazyLock};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use auto_hash_map::AutoMap;
use qstring::QString;
use regex::Regex;
use smallvec::{SmallVec, smallvec};
use tracing::Instrument;
use turbo_rcstr::{RcStr, rcstr};
use turbo_tasks::{
    FxIndexSet, ResolvedVc, TryJoinIterExt, Upcast, ValueToString, ValueToStringRef, Vc,
};
use turbo_tasks_fs::FileSystemPath;
use turbo_tasks_hash::{HashAlgorithm, hash_xxh3_hash64};
use turbopack_core::{
    asset::{Asset, AssetContent, no_hash_salt},
    chunk::{
        AssetSuffix, Chunk, ChunkGroupResult, ChunkItem, ChunkItemOrBatchWithAsyncModuleInfo,
        ChunkItemWithAsyncModuleInfo, ChunkLoadRetry, ChunkType, ChunkableModule, ChunkingConfig,
        ChunkingConfigs, ChunkingContext, ContentHashing, CrossOrigin, EmitOption, EmitOptions,
        EntryChunkGroupResult, EvaluatableAsset, EvaluatableAssets, HmrChunkListSource,
        NamedAsyncGroup, SourceMapSourceType, UnusedReferences, UrlBehavior,
        WorkerConfigurationOptions,
        availability_info::AvailabilityInfo,
        chunk_group::{MakeChunkGroupResult, make_chunk_group},
        chunk_id_strategy::ModuleIdStrategy,
        worker_type::WorkerType,
    },
    environment::{ChunkLoading, Environment},
    ident::{AssetIdent, escape_file_path},
    issue::{Issue, IssueExt, IssueSeverity, IssueStage, StyledString},
    module::Module,
    module_graph::{
        ModuleGraph,
        binding_usage_info::{BindingUsageInfo, ModuleExportUsage},
        chunk_group_info::{ChunkGroup, ChunkGroupKey},
    },
    output::{ExpandOutputAssetsInput, OutputAsset, OutputAssets, expand_output_assets},
    source_map::{OptionSourceMapType, SourceMapGenerationOptions, SourceMapType},
};
use turbopack_ecmascript::{
    async_chunk::module::AsyncLoaderModule,
    chunk::{
        EcmascriptChunk, EcmascriptChunkContent, EcmascriptChunkPlaceable, EcmascriptChunkType,
    },
    manifest::{chunk_asset::ManifestAsyncModule, loader_module::ManifestLoaderModule},
    worker_chunk::module::{WorkerLoaderModule, worker_loader_asset_ident_for},
};
use turbopack_ecmascript_runtime::{ExternalRuntime, RuntimeType};

use crate::ecmascript::{
    chunk::EcmascriptBrowserChunk,
    evaluate::{
        chunk::EcmascriptBrowserEvaluateChunk,
        runtime::{EcmascriptBrowserRuntimeChunk, external_runtime},
        single_entry_chunk::EcmascriptBrowserSingleEntryChunk,
    },
    list::asset::{EcmascriptDevChunkList, EcmascriptDevChunkListSource},
    worker::EcmascriptBrowserWorkerEntrypoint,
};

#[turbo_tasks::value]
#[derive(Debug, Clone, Copy, Hash)]
pub enum CurrentChunkMethod {
    StringLiteral,
    DocumentCurrentScript,
}

/// Written in minified form, like the rest of the chunk scaffolding.
pub const CURRENT_CHUNK_METHOD_DOCUMENT_CURRENT_SCRIPT_EXPR: &str =
    "\"object\"==typeof document?document.currentScript:void 0";

pub struct BrowserChunkingContextBuilder {
    chunking_context: BrowserChunkingContext,
}

impl BrowserChunkingContextBuilder {
    pub fn name(mut self, name: RcStr) -> Self {
        self.chunking_context.name = Some(name);
        self
    }

    pub fn hot_module_replacement(mut self) -> Self {
        self.chunking_context.enable_hot_module_replacement = true;
        self
    }

    /// Generate a separate HMR chunk list for each dynamic chunk group instead of recursively
    /// adding every reachable dynamic chunk to the entry chunk list.
    pub fn dynamic_hmr_chunk_lists(mut self) -> Self {
        self.chunking_context.enable_dynamic_hmr_chunk_lists = true;
        self
    }

    pub fn source_map_source_type(mut self, source_map_source_type: SourceMapSourceType) -> Self {
        self.chunking_context.source_map_source_type = source_map_source_type;
        self
    }

    pub fn entry_root_export(mut self, name: Option<RcStr>) -> Self {
        self.chunking_context.entry_root_export = name;
        self
    }

    pub fn nested_async_availability(mut self, enable_nested_async_availability: bool) -> Self {
        self.chunking_context.enable_nested_async_availability = enable_nested_async_availability;
        self
    }

    pub fn module_merging(mut self, enable_module_merging: bool) -> Self {
        self.chunking_context.enable_module_merging = enable_module_merging;
        self
    }

    pub fn dynamic_chunk_content_loading(
        mut self,
        enable_dynamic_chunk_content_loading: bool,
    ) -> Self {
        self.chunking_context.enable_dynamic_chunk_content_loading =
            enable_dynamic_chunk_content_loading;
        self
    }

    pub fn asset_base_path(mut self, asset_base_path: Option<RcStr>) -> Self {
        self.chunking_context.asset_base_path = asset_base_path;
        self
    }

    pub fn service_worker_scope_base_path(
        mut self,
        service_worker_scope_base_path: Option<RcStr>,
    ) -> Self {
        self.chunking_context.service_worker_scope_base_path = service_worker_scope_base_path;
        self
    }

    pub fn chunk_base_path(mut self, chunk_base_path: Option<RcStr>) -> Self {
        self.chunking_context.chunk_base_path = chunk_base_path;
        self
    }

    pub fn worker_asset_prefix(mut self, worker_asset_prefix: Option<RcStr>) -> Self {
        self.chunking_context.worker_asset_prefix = worker_asset_prefix;
        self
    }

    pub fn asset_suffix(mut self, asset_suffix: ResolvedVc<AssetSuffix>) -> Self {
        self.chunking_context.asset_suffix = Some(asset_suffix);
        self
    }

    pub fn runtime_type(mut self, runtime_type: RuntimeType) -> Self {
        self.chunking_context.runtime_type = runtime_type;
        self
    }

    pub fn manifest_chunks(mut self, manifest_chunks: bool) -> Self {
        self.chunking_context.manifest_chunks = manifest_chunks;
        self
    }

    pub fn emit_option(mut self, opt: ResolvedVc<Box<dyn EmitOption>>) -> Self {
        self.chunking_context.emit_options.push(opt);
        self
    }

    pub fn emit_options(
        mut self,
        opts: impl IntoIterator<Item = ResolvedVc<Box<dyn EmitOption>>>,
    ) -> Self {
        self.chunking_context.emit_options.extend(opts);
        self
    }

    pub fn source_map_generation_options(mut self, options: SourceMapGenerationOptions) -> Self {
        self.chunking_context.source_map_generation_options = Some(options);
        self
    }

    /// Selects the source map variant emitted to disk.
    pub fn emitted_source_map_type(
        mut self,
        emitted_source_map_type: Option<SourceMapType>,
    ) -> Self {
        self.chunking_context.emitted_source_map_type = emitted_source_map_type;
        self
    }

    pub fn current_chunk_method(mut self, method: CurrentChunkMethod) -> Self {
        self.chunking_context.current_chunk_method = method;
        self
    }

    pub fn module_id_strategy(mut self, module_id_strategy: ResolvedVc<ModuleIdStrategy>) -> Self {
        self.chunking_context.module_id_strategy = Some(module_id_strategy);
        self
    }

    pub fn export_usage(mut self, export_usage: Option<ResolvedVc<BindingUsageInfo>>) -> Self {
        self.chunking_context.export_usage = export_usage;
        self
    }

    pub fn unused_references(mut self, unused_references: ResolvedVc<UnusedReferences>) -> Self {
        self.chunking_context.unused_references = Some(unused_references);
        self
    }

    pub fn debug_ids(mut self, debug_ids: bool) -> Self {
        self.chunking_context.debug_ids = debug_ids;
        self
    }

    pub fn shared_runtime(mut self, shared_runtime: bool) -> Self {
        self.chunking_context.shared_runtime = shared_runtime;
        self
    }

    /// Include module federation support in every browser runtime emitted by this context.
    /// Decide this per project, not per entry: independent graphs may share a runtime chunk.
    pub fn support_module_federation(mut self, support: bool) -> Self {
        self.chunking_context.support_module_federation = support;
        self
    }

    /// The template attribute containing JSON-encoded entry bootstrap params.
    pub fn bootstrap_metadata_attribute(mut self, attribute: Option<RcStr>) -> Self {
        self.chunking_context.bootstrap_metadata_attribute = attribute;
        self
    }

    /// Keep an entry's bootstrap as a script asset when sharing the browser runtime.
    /// Consumers that do not inline bootstrap params into HTML need this asset.
    pub fn emit_entry_bootstrap(mut self, emit_entry_bootstrap: bool) -> Self {
        self.chunking_context.emit_entry_bootstrap = emit_entry_bootstrap;
        self
    }

    /// Marks this context as being shared by multiple independent module graphs (e.g. per-page
    /// graphs), each of which only sees part of what is written to `chunk_root_path`.
    ///
    /// The runtime chunk is emitted to a fixed path, so every graph sharing this context writes
    /// the same file. Optional runtime features must therefore not be decided from a single
    /// graph: one graph would omit a helper that another graph's chunks call, and which variant
    /// lands on disk depends on emission order.
    pub fn shared_runtime_chunk(mut self, shared_runtime_chunk: bool) -> Self {
        self.chunking_context.shared_runtime_chunk = shared_runtime_chunk;
        self
    }

    pub fn should_use_absolute_url_references(
        mut self,
        should_use_absolute_url_references: bool,
    ) -> Self {
        self.chunking_context.should_use_absolute_url_references =
            should_use_absolute_url_references;
        self
    }

    pub fn asset_root_path_override(mut self, tag: RcStr, path: FileSystemPath) -> Self {
        self.chunking_context.asset_root_paths.insert(tag, path);
        self
    }

    pub fn client_roots_override(mut self, tag: RcStr, path: FileSystemPath) -> Self {
        self.chunking_context.client_roots.insert(tag, path);
        self
    }

    pub fn asset_base_path_override(mut self, tag: RcStr, path: RcStr) -> Self {
        self.chunking_context.asset_base_paths.insert(tag, path);
        self
    }

    pub fn url_behavior_override(mut self, tag: RcStr, behavior: UrlBehavior) -> Self {
        self.chunking_context.url_behaviors.insert(tag, behavior);
        self
    }

    pub fn default_url_behavior(mut self, behavior: UrlBehavior) -> Self {
        self.chunking_context.default_url_behavior = Some(behavior);
        self
    }

    pub fn chunking_config<T>(mut self, ty: ResolvedVc<T>, chunking_config: ChunkingConfig) -> Self
    where
        T: Upcast<Box<dyn ChunkType>>,
    {
        self.chunking_context
            .chunking_configs
            .push((ResolvedVc::upcast_non_strict(ty), chunking_config));
        self
    }

    /// Enables commons chunking for development chunking of the chunk type `ty`, see
    /// [`ChunkingContext::dev_chunking_configs`]. Has no effect for a chunk type that has a
    /// [`BrowserChunkingContextBuilder::chunking_config`].
    pub fn dev_chunking_config<T>(
        mut self,
        ty: ResolvedVc<T>,
        chunking_config: ChunkingConfig,
    ) -> Self
    where
        T: Upcast<Box<dyn ChunkType>>,
    {
        self.chunking_context
            .dev_chunking_configs
            .push((ResolvedVc::upcast_non_strict(ty), chunking_config));
        self
    }

    pub fn chunk_content_hashing(mut self, content_hashing: ContentHashing) -> Self {
        self.chunking_context.chunk_content_hashing = Some(content_hashing);
        self
    }

    pub fn asset_content_hashing(mut self, content_hashing: ContentHashing) -> Self {
        self.chunking_context.asset_content_hashing = content_hashing;
        self
    }

    pub fn worker_forwarded_globals(mut self, globals: Vec<RcStr>) -> Self {
        self.chunking_context
            .worker_forwarded_globals
            .extend(globals);
        self
    }

    pub fn filename(mut self, filename: RcStr) -> Self {
        self.chunking_context.filename = Some(filename);
        self
    }

    pub fn chunk_filename(mut self, chunk_filename: RcStr) -> Self {
        self.chunking_context.chunk_filename = Some(chunk_filename);
        self
    }

    pub fn css_filename(mut self, css_filename: RcStr) -> Self {
        self.chunking_context.css_filename = Some(css_filename);
        self
    }

    pub fn css_chunk_filename(mut self, css_chunk_filename: RcStr) -> Self {
        self.chunking_context.css_chunk_filename = Some(css_chunk_filename);
        self
    }

    pub fn asset_module_filename(mut self, asset_module_filename: RcStr) -> Self {
        self.chunking_context.asset_module_filename = Some(asset_module_filename);
        self
    }

    pub fn chunk_loading_global(mut self, chunk_loading_global: RcStr) -> Self {
        self.chunking_context.chunk_loading_global = Some(chunk_loading_global);
        self
    }

    pub fn hash_salt(mut self, salt: ResolvedVc<RcStr>) -> Self {
        self.chunking_context.hash_salt = salt;
        self
    }

    pub fn cross_origin(mut self, cross_origin: CrossOrigin) -> Self {
        self.chunking_context.cross_origin = cross_origin;
        self
    }

    pub fn chunk_load_retry(mut self, chunk_load_retry: ChunkLoadRetry) -> Self {
        self.chunking_context.chunk_load_retry = chunk_load_retry;
        self
    }

    pub async fn single_chunk(mut self) -> Result<Self> {
        self.chunking_context.single_chunk = true;
        // Force every ECMAScript chunk item into a single output chunk.
        let ecmascript_ty: ResolvedVc<Box<dyn ChunkType>> =
            ResolvedVc::upcast(Vc::<EcmascriptChunkType>::default().to_resolved().await?);
        self.chunking_context.chunking_configs.push((
            ecmascript_ty,
            ChunkingConfig {
                min_chunk_size: usize::MAX,
                max_chunk_count_per_group: 1,
                max_merge_chunk_size: usize::MAX,
                ..Default::default()
            },
        ));
        Ok(self)
    }

    pub fn build(self) -> Vc<BrowserChunkingContext> {
        BrowserChunkingContext::cell(self.chunking_context)
    }
}

/// A chunking context for development mode.
///
/// It uses readable filenames and module ids to improve development.
/// It also uses a chunking heuristic that is incremental and cacheable.
/// It splits "node_modules" separately as these are less likely to change
/// during development
#[turbo_tasks::value]
#[derive(Debug, Clone)]
pub struct BrowserChunkingContext {
    name: Option<RcStr>,
    /// The root path of the project
    root_path: FileSystemPath,
    /// The strategy to use for generating source map source uris
    source_map_source_type: SourceMapSourceType,
    /// This path is used to compute the url to request chunks from
    output_root: FileSystemPath,
    /// The relative path from the output_root to the root_path.
    output_root_to_root_path: RcStr,
    /// This path is used to compute the url to request assets from
    client_root: FileSystemPath,
    /// This path is used to compute the url to request chunks or assets from
    client_roots: AutoMap<RcStr, FileSystemPath>,
    /// Chunks are placed at this path
    chunk_root_path: FileSystemPath,
    /// Static assets are placed at this path
    asset_root_path: FileSystemPath,
    /// Static assets are placed at this path
    asset_root_paths: AutoMap<RcStr, FileSystemPath>,
    /// Base path that will be prepended to all chunk URLs when loading them.
    /// This path will not appear in chunk paths or chunk data.
    chunk_base_path: Option<RcStr>,
    /// Base path for Web Worker URLs (the entrypoint and the module chunks
    /// loaded inside the worker). When `Some`, overrides `chunk_base_path`
    /// for those URLs. Mirrors webpack's `output.workerPublicPath`. Primary
    /// use case: keep Worker URLs same-origin when
    /// `chunk_base_path`/`assetPrefix` points to a cross-origin CDN
    /// (browsers reject cross-origin Worker construction, and the worker
    /// bootstrap rejects cross-origin module chunks).
    worker_asset_prefix: Option<RcStr>,
    /// Suffix that will be appended to all chunk URLs when loading them.
    /// This path will not appear in chunk paths or chunk data.
    asset_suffix: Option<ResolvedVc<AssetSuffix>>,
    /// URL prefix that will be prepended to all static asset URLs when loading
    /// them.
    asset_base_path: Option<RcStr>,
    /// URL prefix that will be prepended to all static asset URLs when loading
    /// them.
    asset_base_paths: AutoMap<RcStr, RcStr>,
    /// This is the base path used to generate the service worker scope, it is
    /// not used for output subdirectory logic
    service_worker_scope_base_path: Option<RcStr>,
    /// URL behavior overrides for different tags.
    url_behaviors: AutoMap<RcStr, UrlBehavior>,
    /// Default URL behavior when no tag-specific override is found.
    default_url_behavior: Option<UrlBehavior>,
    /// Enable HMR for this chunking
    enable_hot_module_replacement: bool,
    /// Track dynamic chunk groups in their own HMR chunk lists instead of the entry chunk list.
    enable_dynamic_hmr_chunk_lists: bool,
    /// Enable nested async availability for this chunking
    enable_nested_async_availability: bool,
    /// Enable module merging
    enable_module_merging: bool,
    /// Enable dynamic chunk content loading.
    enable_dynamic_chunk_content_loading: bool,
    /// Enable debug IDs for chunks and source maps.
    debug_ids: bool,
    /// Share the browser runtime across routes as a single `runtime.js` asset and expose each
    /// entrypoint's chunk group bootstrap params via
    /// `ChunkGroupResult.chunk_group_bootstrap_params`.
    shared_runtime: bool,
    support_module_federation: bool,
    /// An optional template attribute containing an array of JSON-encoded entry bootstrap params.
    /// The DOM runtime consumes these templates as they arrive while the document is loading.
    bootstrap_metadata_attribute: Option<RcStr>,
    /// Emit entry bootstrap scripts instead of returning params for HTML inlining.
    emit_entry_bootstrap: bool,
    /// Whether the runtime chunk is shared with other module graphs using this context.
    /// See [`BrowserChunkingContextBuilder::shared_runtime_chunk`].
    shared_runtime_chunk: bool,
    /// The environment chunks will be evaluated in.
    environment: ResolvedVc<Environment>,
    /// The kind of runtime to include in the output.
    runtime_type: RuntimeType,
    /// Crate-specific emit options (e.g. JS/CSS minification settings).
    emit_options: Vec<ResolvedVc<Box<dyn EmitOption>>>,
    /// Whether content hashing is enabled for chunk filenames.
    chunk_content_hashing: Option<ContentHashing>,
    /// Content hashing for asset filenames.
    asset_content_hashing: ContentHashing,
    /// Whether to generate source maps
    emitted_source_map_type: Option<SourceMapType>,
    source_map_generation_options: Option<SourceMapGenerationOptions>,
    /// Method to use when figuring out the current chunk src
    current_chunk_method: CurrentChunkMethod,
    /// Whether to use manifest chunks for lazy compilation
    manifest_chunks: bool,
    /// The module id strategy to use
    module_id_strategy: Option<ResolvedVc<ModuleIdStrategy>>,
    /// The module export usage info, if available.
    export_usage: Option<ResolvedVc<BindingUsageInfo>>,
    /// Which references are unused and should be skipped (e.g. during codegen).
    unused_references: Option<ResolvedVc<UnusedReferences>>,
    /// The chunking configs
    chunking_configs: Vec<(ResolvedVc<Box<dyn ChunkType>>, ChunkingConfig)>,
    /// The chunking configs for commons chunking in development chunking
    dev_chunking_configs: Vec<(ResolvedVc<Box<dyn ChunkType>>, ChunkingConfig)>,
    /// Whether to use absolute URLs for static assets (e.g. in CSS: `url("/absolute/path")`)
    should_use_absolute_url_references: bool,
    /// Global variable names to forward to workers (e.g. NEXT_DEPLOYMENT_ID)
    worker_forwarded_globals: Vec<RcStr>,
    /// The global variable name used for chunk loading.
    /// Default: "TURBOPACK"
    chunk_loading_global: Option<RcStr>,
    /// Salt mixed into chunk and asset content hashes. Empty string means no salt.
    hash_salt: ResolvedVc<RcStr>,
    /// The crossorigin mode for dynamically loaded chunks.
    /// Supported: anonymous, use-credentials.
    cross_origin: CrossOrigin,
    /// The retry policy for transient chunk load failures in the browser runtime.
    chunk_load_retry: ChunkLoadRetry,
    /// When enabled, module closure is inlined into a single output chunk
    /// (no runtime chunk loading).
    single_chunk: bool,
    /// Evaluate chunk filename template
    filename: Option<RcStr>,
    /// Non evaluate chunk filename template
    chunk_filename: Option<RcStr>,
    /// Initial css chunk filename template
    css_filename: Option<RcStr>,
    /// Non initial css chunk filename template
    css_chunk_filename: Option<RcStr>,
    /// Asset module filename template
    asset_module_filename: Option<RcStr>,
    /// Expose entry module exports to global scope with the specified name.
    /// When set, all named exports from the entry module will be available on
    /// `window`/`globalThis` under the specified name.
    /// Default: None (no exposure)
    entry_root_export: Option<RcStr>,
}

impl BrowserChunkingContext {
    pub fn builder(
        root_path: FileSystemPath,
        output_root: FileSystemPath,
        output_root_to_root_path: RcStr,
        client_root: FileSystemPath,
        chunk_root_path: FileSystemPath,
        asset_root_path: FileSystemPath,
        environment: ResolvedVc<Environment>,
        runtime_type: RuntimeType,
    ) -> BrowserChunkingContextBuilder {
        BrowserChunkingContextBuilder {
            chunking_context: BrowserChunkingContext {
                name: None,
                root_path,
                output_root,
                output_root_to_root_path,
                client_root,
                client_roots: Default::default(),
                chunk_root_path,
                source_map_source_type: SourceMapSourceType::TurbopackUri,
                asset_root_path,
                asset_root_paths: Default::default(),
                chunk_base_path: None,
                worker_asset_prefix: None,
                asset_suffix: None,
                asset_base_path: None,
                asset_base_paths: Default::default(),
                service_worker_scope_base_path: None,
                url_behaviors: Default::default(),
                default_url_behavior: None,
                enable_hot_module_replacement: false,
                enable_dynamic_hmr_chunk_lists: false,
                enable_nested_async_availability: false,
                enable_module_merging: false,
                enable_dynamic_chunk_content_loading: false,
                debug_ids: false,
                shared_runtime: false,
                support_module_federation: false,
                bootstrap_metadata_attribute: None,
                emit_entry_bootstrap: false,
                shared_runtime_chunk: false,
                environment,
                runtime_type,
                emit_options: vec![],
                chunk_content_hashing: None,
                asset_content_hashing: ContentHashing::Direct { length: 13 },
                emitted_source_map_type: Some(SourceMapType::Full),
                source_map_generation_options: None,
                current_chunk_method: CurrentChunkMethod::StringLiteral,
                manifest_chunks: false,
                module_id_strategy: None,
                export_usage: None,
                unused_references: None,
                chunking_configs: Default::default(),
                dev_chunking_configs: Default::default(),
                should_use_absolute_url_references: false,
                worker_forwarded_globals: vec![],
                chunk_loading_global: Default::default(),
                hash_salt: ResolvedVc::cell(RcStr::default()),
                cross_origin: Default::default(),
                chunk_load_retry: Default::default(),
                single_chunk: false,
                filename: Default::default(),
                chunk_filename: Default::default(),
                css_filename: Default::default(),
                css_chunk_filename: Default::default(),
                asset_module_filename: Default::default(),
                entry_root_export: None,
            },
        }
    }
}
impl BrowserChunkingContext {
    fn generate_evaluate_chunk(
        self: Vc<Self>,
        ident: Vc<AssetIdent>,
        other_chunks: Vc<OutputAssets>,
        evaluatable_assets: Vc<EvaluatableAssets>,
        module_graph: Vc<ModuleGraph>,
        include_worker_manifest: bool,
    ) -> Vc<EcmascriptBrowserEvaluateChunk> {
        EcmascriptBrowserEvaluateChunk::new(
            self,
            ident,
            other_chunks,
            evaluatable_assets,
            module_graph,
            include_worker_manifest,
        )
    }

    /// The shared browser runtime chunk for this chunking context.
    ///
    /// Returns the same asset every time: [`EcmascriptBrowserRuntimeChunk::new`] is a
    /// `#[turbo_tasks::function]` memoized on the chunking context and runtime feature
    /// flags.
    pub(crate) async fn generate_runtime_chunk(
        self: Vc<Self>,
        module_graph: Vc<ModuleGraph>,
    ) -> Result<Vc<EcmascriptBrowserRuntimeChunk>> {
        // Only omit the machinery when this graph sees every chunk that shares the runtime. With
        // per-page graphs it doesn't, and this asset is emitted to a fixed path, so a graph
        // without async modules would otherwise strip a helper another page's chunks call.
        let context = self.await?;
        let shared_runtime_chunk = context.shared_runtime_chunk;
        let include_async_module_runtime =
            shared_runtime_chunk || *module_graph.has_async_modules().await?;
        // A later HMR update or independent graph can require any helper at the same runtime URL.
        let external_runtime =
            if shared_runtime_chunk || matches!(context.runtime_type, RuntimeType::Development) {
                ExternalRuntime::WithImport
            } else {
                *external_runtime(module_graph).await?
            };
        Ok(EcmascriptBrowserRuntimeChunk::new(
            self,
            include_async_module_runtime,
            external_runtime,
        ))
    }

    fn generate_chunk_list_register_chunk(
        self: Vc<Self>,
        ident: Vc<AssetIdent>,
        evaluatable_assets: Vc<EvaluatableAssets>,
        other_chunks: Vc<OutputAssets>,
        source: EcmascriptDevChunkListSource,
    ) -> Vc<Box<dyn OutputAsset>> {
        Vc::upcast(EcmascriptDevChunkList::new(
            self,
            ident,
            evaluatable_assets,
            other_chunks,
            source,
        ))
    }
    // A hash distinguishes differing contents emitted by independent worker or entry graphs
    // that use the same group name. Hashless templates keep the existing asset-derived name.
    fn can_name_async_chunk(&self) -> bool {
        match &self.chunk_filename {
            Some(template) => {
                match_name_placeholder(template)
                    && CONTENT_HASH_PLACEHOLDER_REGEX
                        .captures_iter(template)
                        .any(|captures| {
                            captures.name("len").is_none_or(|length| {
                                length.as_str().parse::<usize>().unwrap_or(usize::MAX) >= 8
                            })
                        })
            }
            None => {
                matches!(self.chunk_content_hashing, Some(ContentHashing::Direct { length }) if length >= 8)
            }
        }
    }

    async fn generate_chunk(
        self: Vc<Self>,
        chunk: ResolvedVc<Box<dyn Chunk>>,
        group_name: Option<RcStr>,
    ) -> Result<ResolvedVc<Box<dyn OutputAsset>>> {
        Ok(
            if let Some(ecmascript_chunk) = ResolvedVc::try_downcast_type::<EcmascriptChunk>(chunk)
            {
                ResolvedVc::upcast(
                    EcmascriptBrowserChunk::new(self, *ecmascript_chunk, group_name)
                        .to_resolved()
                        .await?,
                )
            } else if let Some(output_asset) =
                ResolvedVc::try_sidecast::<Box<dyn OutputAsset>>(chunk)
            {
                output_asset
            } else {
                bail!("Unable to generate output asset for chunk");
            },
        )
    }
}

/// Give the stable group stem to a single JS chunk wholly owned by that group. Shared
/// chunks must have the same URL whichever importer reaches them first. If the group is
/// split into multiple exclusive chunks there is no unique representative to name.
async fn exclusive_async_chunk(
    chunks: &[ResolvedVc<Box<dyn Chunk>>],
    module_graph: ResolvedVc<ModuleGraph>,
    group_index: u32,
    module_merging: bool,
) -> Result<Option<ResolvedVc<Box<dyn Chunk>>>> {
    let module_groups = module_graph.chunk_group_info().module_chunk_groups();
    let mut candidate = None;
    'chunks: for &chunk in chunks {
        let Some(js) = ResolvedVc::try_downcast_type::<EcmascriptChunk>(chunk) else {
            continue;
        };
        let items = js.chunk_items().await?;
        if items.is_empty() {
            continue;
        }
        for item in items.iter() {
            let module = item.module().to_resolved().await?;
            let groups = match module_groups.get(&module).await? {
                Some(groups) => Some(groups),
                None if module_merging => {
                    if let Some(original) = module_graph
                        .merged_modules()
                        .await?
                        .get_original_module(module)
                        .await?
                    {
                        module_groups.get(&original).await?
                    } else {
                        None
                    }
                }
                None => None,
            };
            if !groups
                .is_some_and(|groups| groups.count_ones() == 1 && groups.contains(group_index))
            {
                continue 'chunks;
            }
        }
        if candidate.replace(chunk).is_some() {
            return Ok(None);
        }
    }
    Ok(candidate)
}

fn safe_chunk_stem(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 100
        || !name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
    {
        return false;
    }
    // On Windows the device names are reserved even when followed by a file extension.
    let name = name.to_ascii_uppercase();
    !matches!(name.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !matches!(
            name.as_bytes(),
            [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
        )
}

#[turbo_tasks::value_impl]
impl BrowserChunkingContext {
    #[turbo_tasks::function]
    pub fn current_chunk_method(&self) -> Vc<CurrentChunkMethod> {
        self.current_chunk_method.cell()
    }

    #[turbo_tasks::function]
    pub fn hash_salt(&self) -> Vc<RcStr> {
        *self.hash_salt
    }

    /// Returns the kind of runtime to include in output chunks.
    ///
    /// This is defined directly on `BrowserChunkingContext` so it is zero-cost
    /// when `RuntimeType` has a single variant.
    #[turbo_tasks::function]
    pub fn runtime_type(&self) -> Vc<RuntimeType> {
        self.runtime_type.cell()
    }

    /// Whether the browser runtime is shared across routes (as a single `runtime.js` asset) and
    /// the chunk-group bootstrap is inlined by the consumer. When `false`, the runtime is emitted
    /// inline in each route's evaluate chunk (the pre-shared-runtime behavior).
    #[turbo_tasks::function]
    pub fn shared_runtime(&self) -> Vc<bool> {
        Vc::cell(self.shared_runtime)
    }

    #[turbo_tasks::function]
    pub fn support_module_federation(&self) -> Vc<bool> {
        Vc::cell(self.support_module_federation)
    }

    #[turbo_tasks::function]
    pub fn bootstrap_metadata_attribute(&self) -> Vc<Option<RcStr>> {
        Vc::cell(self.bootstrap_metadata_attribute.clone())
    }

    /// Whether the runtime chunk is shared with other module graphs using this context, meaning no
    /// single graph may decide which optional runtime features to omit.
    /// See [`BrowserChunkingContextBuilder::shared_runtime_chunk`].
    #[turbo_tasks::function]
    pub fn shared_runtime_chunk(&self) -> Vc<bool> {
        Vc::cell(self.shared_runtime_chunk)
    }

    /// Returns the asset base path.
    #[turbo_tasks::function]
    pub fn chunk_base_path(&self) -> Vc<Option<RcStr>> {
        Vc::cell(self.chunk_base_path.clone())
    }

    /// Returns the asset suffix path.
    #[turbo_tasks::function]
    pub fn asset_suffix(&self) -> Vc<AssetSuffix> {
        if let Some(asset_suffix) = self.asset_suffix {
            *asset_suffix
        } else {
            AssetSuffix::None.cell()
        }
    }

    /// Returns the entry root export name to expose to global scope.
    #[turbo_tasks::function]
    pub fn entry_root_export(&self) -> Vc<Option<RcStr>> {
        Vc::cell(self.entry_root_export.clone())
    }

    /// Returns the chunk path information.
    #[turbo_tasks::function]
    fn chunk_path_info(&self) -> Vc<ChunkPathInfo> {
        ChunkPathInfo {
            root_path: self.root_path.clone(),
            chunk_root_path: self.chunk_root_path.clone(),
            chunk_content_hashing: self.chunk_content_hashing,
        }
        .cell()
    }

    /// Returns the chunk loading global variable name.
    /// Defaults to "TURBOPACK" if not set.
    #[turbo_tasks::function]
    pub fn chunk_loading_global(&self) -> Vc<RcStr> {
        Vc::cell(
            self.chunk_loading_global
                .clone()
                .unwrap_or_else(|| rcstr!("TURBOPACK")),
        )
    }

    /// Returns the global object identifier used by generated browser chunks.
    #[turbo_tasks::function]
    pub async fn browser_global_ident(&self) -> Result<Vc<RcStr>> {
        let ident = if *self
            .environment
            .runtime_versions()
            .supports_global_this()
            .await?
        {
            rcstr!("globalThis")
        } else {
            rcstr!("self")
        };
        Ok(Vc::cell(ident))
    }

    #[turbo_tasks::function]
    pub fn cross_origin(&self) -> Vc<CrossOrigin> {
        self.cross_origin.cell()
    }

    #[turbo_tasks::function]
    pub fn chunk_load_retry(&self) -> Vc<ChunkLoadRetry> {
        self.chunk_load_retry.cell()
    }

    /// Whether the ECMAScript chunking config emits component chunks alongside merged chunks.
    #[turbo_tasks::function]
    pub async fn generate_component_chunks(&self) -> Result<Vc<bool>> {
        let ecmascript_ty: ResolvedVc<Box<dyn ChunkType>> =
            ResolvedVc::upcast(Vc::<EcmascriptChunkType>::default().to_resolved().await?);
        Ok(Vc::cell(self.chunking_configs.iter().any(
            |(ty, config)| *ty == ecmascript_ty && config.generate_component_chunks,
        )))
    }
}

#[turbo_tasks::value_impl]
impl ChunkingContext for BrowserChunkingContext {
    #[turbo_tasks::function]
    fn source_map_generation_options(&self) -> Vc<SourceMapGenerationOptions> {
        self.source_map_generation_options
            .unwrap_or_else(|| {
                SourceMapGenerationOptions::from_emitted(self.emitted_source_map_type)
            })
            .cell()
    }

    #[turbo_tasks::function]
    fn emitted_source_map_type(&self) -> Vc<OptionSourceMapType> {
        Vc::cell(self.emitted_source_map_type)
    }

    #[turbo_tasks::function]
    fn is_hot_module_replacement_enabled(&self) -> Vc<bool> {
        Vc::cell(
            self.enable_hot_module_replacement
                && matches!(self.runtime_type, RuntimeType::Development),
        )
    }

    #[turbo_tasks::function]
    fn worker_chunks_in_manifest(&self) -> Vc<bool> {
        // HMR updates worker loader modules directly, without rerunning the
        // entry bootstrap. Keep their chunk paths in those modules in dev.
        Vc::cell(!self.enable_hot_module_replacement)
    }

    #[turbo_tasks::function]
    fn name(&self) -> Vc<RcStr> {
        if let Some(name) = &self.name {
            Vc::cell(name.clone())
        } else {
            Vc::cell(rcstr!("unknown"))
        }
    }

    #[turbo_tasks::function]
    fn root_path(&self) -> Vc<FileSystemPath> {
        self.root_path.clone().cell()
    }

    #[turbo_tasks::function]
    fn output_root(&self) -> Vc<FileSystemPath> {
        self.output_root.clone().cell()
    }

    #[turbo_tasks::function]
    fn output_root_to_root_path(&self) -> Vc<RcStr> {
        Vc::cell(self.output_root_to_root_path.clone())
    }

    #[turbo_tasks::function]
    fn environment(&self) -> Vc<Environment> {
        *self.environment
    }

    #[turbo_tasks::function]
    fn chunk_root_path(&self) -> Vc<FileSystemPath> {
        self.chunk_root_path.clone().cell()
    }

    #[turbo_tasks::function]
    async fn chunk_path(
        self: Vc<Self>,
        asset: Option<Vc<Box<dyn Asset>>>,
        ident: Vc<AssetIdent>,
        prefix: Option<RcStr>,
        extension: RcStr,
    ) -> Result<Vc<FileSystemPath>> {
        debug_assert!(
            extension.starts_with("."),
            "`extension` should include the leading '.', got '{extension}'"
        );
        let ChunkPathInfo {
            root_path,
            chunk_root_path,
            chunk_content_hashing,
        } = &*self.chunk_path_info().await?;

        let output_name = ident
            .output_name(root_path.clone(), prefix.clone(), extension.clone())
            .owned()
            .await?;

        let mut filename = match asset {
            Some(asset) => {
                let ident = ident.await?;
                let resolved_asset = asset.to_resolved().await?;
                let dev_chunk_list =
                    ResolvedVc::try_downcast_type::<EcmascriptDevChunkList>(resolved_asset)
                        .is_some();
                let evaluate = ident.modifiers.iter().any(|m| m.contains("evaluate"));
                let query = QString::from(ident.query.as_str());
                let name = if dev_chunk_list {
                    output_name.as_str()
                } else {
                    query.get("name").unwrap_or(output_name.as_str())
                };

                let this = self.await?;
                let filename_template = if evaluate {
                    this.filename.clone()
                } else if extension == ".css" {
                    // TODO: distinguish initial and non-initial CSS chunks. The latter should
                    // use css_chunk_filename as the template.
                    this.css_filename.clone()
                } else {
                    this.chunk_filename.clone()
                };

                // Explicit templates take precedence over the default content-hashed names.
                match (filename_template, *chunk_content_hashing) {
                    (Some(filename), _) => {
                        let mut filename = filename.to_string();
                        let name = if let Some(stem) = &prefix
                            && ResolvedVc::try_downcast_type::<EcmascriptBrowserChunk>(
                                resolved_asset,
                            )
                            .is_some()
                        {
                            stem.to_string()
                        } else {
                            escape_file_path(name)
                        };

                        if match_name_placeholder(&filename) {
                            filename = replace_name_placeholder(&filename, &name);
                        }

                        if match_content_hash_placeholder(&filename) {
                            let content_hash = if dev_chunk_list {
                                // HMR subscribes to this URL. Hash the list's logical name so
                                // editing its chunks cannot change the subscription's identity.
                                format!("{:016x}", hash_xxh3_hash64(output_name.as_str())).into()
                            } else {
                                asset
                                    .content_hash(no_hash_salt(), HashAlgorithm::Xxh3Hash64Hex)
                                    .owned()
                                    .await?
                                    .context(
                                        "chunk_path requires an asset with file content when \
                                         content hashing is enabled",
                                    )?
                            };
                            filename = replace_content_hash_placeholder(&filename, &content_hash);
                        };

                        filename
                    }
                    (None, Some(ContentHashing::Direct { length })) => {
                        let hash = asset
                            .content_hash(*this.hash_salt, HashAlgorithm::Xxh3Hash128Base38)
                            .await?;
                        let hash = hash.as_ref().context(
                            "chunk_path requires an asset with file content when content hashing \
                             is enabled",
                        )?;
                        let hash = &hash[..min(length as usize, hash.len())];
                        if let Some(prefix) = prefix {
                            format!("{prefix}-{hash}")
                        } else {
                            hash.to_string()
                        }
                    }
                    (None, None) => name.to_string(),
                }
            }
            None => {
                if chunk_content_hashing.is_some() {
                    bail!("chunk_path requires an asset when content hashing is enabled");
                }
                output_name.to_string()
            }
        };

        if !filename.ends_with(extension.as_str()) {
            filename.push_str(&extension);
        }

        Ok(chunk_root_path.join(&filename)?.cell())
    }

    #[turbo_tasks::function]
    async fn asset_url(&self, ident: FileSystemPath, tag: Option<RcStr>) -> Result<Vc<RcStr>> {
        let asset_path = ident.to_string();

        // let client_root = tag
        //     .as_ref()
        //     .and_then(|tag| self.client_roots.get(tag))
        //     .unwrap_or(&self.client_root);

        let asset_base_path = tag
            .as_ref()
            .and_then(|tag| self.asset_base_paths.get(tag))
            .or(self.asset_base_path.as_ref());

        let asset_path = asset_path
            .strip_prefix(&format!("{}/", self.client_root.path))
            .unwrap_or(&asset_path);

        Ok(Vc::cell(
            format!(
                "{}{}",
                asset_base_path.map(|s| s.as_str()).unwrap_or("/"),
                asset_path
            )
            .into(),
        ))
    }

    #[turbo_tasks::function]
    fn service_worker_scope_base_path(&self) -> Vc<RcStr> {
        Vc::cell(
            self.service_worker_scope_base_path
                .clone()
                .unwrap_or_default(),
        )
    }

    #[turbo_tasks::function]
    fn reference_chunk_source_maps(&self, _chunk: Vc<Box<dyn OutputAsset>>) -> Vc<bool> {
        Vc::cell(self.emitted_source_map_type.is_some())
    }

    #[turbo_tasks::function]
    async fn asset_path(
        self: Vc<Self>,
        content: Vc<AssetContent>,
        original_asset_ident: Vc<AssetIdent>,
        tag: Option<RcStr>,
    ) -> Result<Vc<FileSystemPath>> {
        let this = self.await?;
        let ident = original_asset_ident.await?;
        let source_path = &ident.path;
        let basename = source_path.file_name();
        let content_hash = content
            .content_hash(no_hash_salt(), HashAlgorithm::Xxh3Hash64Hex)
            .await?;
        let content_hash = content_hash
            .as_ref()
            .context("Missing content when trying to generate the content hash for static asset")?;

        let asset_path = match &this.asset_module_filename {
            Some(filename_template) => {
                let mut filename = filename_template.to_string();

                let (_, name, ext) = source_path.split_file_stem_extension();
                let name = escape_file_path(name);

                if match_name_placeholder(&filename) {
                    filename = replace_name_placeholder(&filename, &name);
                }

                if match_content_hash_placeholder(&filename) {
                    filename = replace_content_hash_placeholder(&filename, content_hash);
                };

                if let Some(ext) = ext
                    && !filename.ends_with(ext)
                {
                    filename = format!("{filename}.{ext}");
                }

                filename
            }
            None => match source_path.extension() {
                Some(ext) => format!(
                    "{basename}.{content_hash}.{ext}",
                    basename = &basename[..basename.len() - ext.len() - 1],
                    content_hash = &content_hash[..8],
                ),
                None => format!(
                    "{basename}.{content_hash}",
                    content_hash = &content_hash[..8]
                ),
            },
        };

        let asset_root_path = tag
            .as_ref()
            .and_then(|tag| this.asset_root_paths.get(tag))
            .unwrap_or(&this.asset_root_path);

        Ok(asset_root_path.join(&asset_path)?.cell())
    }

    #[turbo_tasks::function]
    fn url_behavior(&self, tag: Option<RcStr>) -> Vc<UrlBehavior> {
        tag.as_ref()
            .and_then(|tag| self.url_behaviors.get(tag))
            .cloned()
            .or_else(|| self.default_url_behavior.clone())
            .unwrap_or(UrlBehavior {
                suffix: AssetSuffix::Inferred,
                static_suffix: ResolvedVc::cell(None),
            })
            .cell()
    }

    #[turbo_tasks::function]
    fn chunking_configs(&self) -> Vc<ChunkingConfigs> {
        Vc::cell(self.chunking_configs.iter().cloned().collect())
    }

    #[turbo_tasks::function]
    fn dev_chunking_configs(&self) -> Vc<ChunkingConfigs> {
        Vc::cell(
            self.dev_chunking_configs
                .iter()
                .filter(|(ty, _)| !self.chunking_configs.iter().any(|(other, _)| other == ty))
                .cloned()
                .collect(),
        )
    }

    #[turbo_tasks::function]
    fn source_map_source_type(&self) -> Vc<SourceMapSourceType> {
        self.source_map_source_type.cell()
    }

    #[turbo_tasks::function]
    fn is_nested_async_availability_enabled(&self) -> Vc<bool> {
        Vc::cell(self.enable_nested_async_availability)
    }

    #[turbo_tasks::function]
    fn is_module_merging_enabled(&self) -> Vc<bool> {
        Vc::cell(self.enable_module_merging)
    }

    #[turbo_tasks::function]
    fn is_dynamic_chunk_content_loading_enabled(&self) -> Vc<bool> {
        Vc::cell(self.enable_dynamic_chunk_content_loading)
    }

    #[turbo_tasks::function]
    fn emit_options(&self) -> Vc<EmitOptions> {
        Vc::cell(self.emit_options.clone())
    }

    #[turbo_tasks::function]
    fn should_use_absolute_url_references(&self) -> Vc<bool> {
        Vc::cell(self.should_use_absolute_url_references)
    }

    #[turbo_tasks::function]
    async fn chunk_group(
        self: ResolvedVc<Self>,
        ident: Vc<AssetIdent>,
        chunk_groups: SmallVec<[ChunkGroupKey; 1]>,
        module_graph: ResolvedVc<ModuleGraph>,
        availability_info: AvailabilityInfo,
    ) -> Result<Vc<ChunkGroupResult>> {
        let span = tracing::info_span!("chunking", name = display(ident.to_string().await?));
        async move {
            let this = self.await?;
            let is_async_chunk_group = matches!(
                chunk_groups.as_slice(),
                [ChunkGroupKey::Async(_) | ChunkGroupKey::NamedAsync { .. }]
            );
            let chunk_group_info = module_graph.chunk_group_info();
            let named_group = match chunk_groups.as_slice() {
                [key @ ChunkGroupKey::NamedAsync { group, .. }]
                    if matches!(this.runtime_type, RuntimeType::Production)
                        && this.can_name_async_chunk()
                        && safe_chunk_stem(&group.name) =>
                {
                    Some((
                        group.name.clone(),
                        chunk_group_info.get_index_of(key.clone()).await? as u32,
                    ))
                }
                _ => None,
            };
            let mut groups = SmallVec::with_capacity(chunk_groups.len());
            for key in chunk_groups {
                groups.push(chunk_group_info.get_chunk_group(key).await?);
            }
            let input_availability_info = availability_info;
            let MakeChunkGroupResult {
                chunks,
                references,
                availability_info,
                async_loader_availability,
            } = make_chunk_group(
                groups,
                module_graph,
                ResolvedVc::upcast(self),
                input_availability_info,
            )
            .await?;

            let chunks = chunks.await?;

            let named_chunk = if let Some((_, index)) = &named_group {
                exclusive_async_chunk(&chunks, module_graph, *index, this.enable_module_merging)
                    .await?
            } else {
                None
            };
            let mut assets = chunks
                .iter()
                .map(|&chunk| {
                    let name = named_group
                        .as_ref()
                        .filter(|_| named_chunk == Some(chunk))
                        .map(|(name, _)| name.clone());
                    self.generate_chunk(chunk, name)
                })
                .try_join()
                .await?;

            if this.enable_hot_module_replacement
                && this.enable_dynamic_hmr_chunk_lists
                && is_async_chunk_group
            {
                let ident = if let Some(input_availability_info_ident) =
                    input_availability_info.ident().await?
                {
                    ident
                        .owned()
                        .await?
                        .with_modifier(input_availability_info_ident)
                        .into_vc()
                } else {
                    ident
                };
                let other_assets = Vc::cell(assets.clone());
                let chunk_list = self
                    .generate_chunk_list_register_chunk(
                        ident,
                        EvaluatableAssets::empty(),
                        other_assets,
                        EcmascriptDevChunkListSource::Dynamic,
                    )
                    .to_resolved()
                    .await?;

                // The regular chunks keep their existing loading behavior. The additional list
                // only scopes HMR tracking after this dynamic group has actually been loaded.
                assets.push(chunk_list);
            }

            Ok(ChunkGroupResult {
                assets: ResolvedVc::cell(assets),
                referenced_assets: OutputAssets::empty_resolved(),
                references: ResolvedVc::cell(references),
                availability_info,
                chunk_group_bootstrap_params: None,
                async_loader_availability: vec![async_loader_availability],
            }
            .cell())
        }
        .instrument(span)
        .await
    }

    #[turbo_tasks::function]
    async fn evaluated_chunk_group(
        self: ResolvedVc<Self>,
        ident: Vc<AssetIdent>,
        chunk_group: ChunkGroupKey,
        module_graph: ResolvedVc<ModuleGraph>,
        // Extra chunks to include in the HMR chunk list beyond what is reachable from this chunk
        // group. Used to cover RSC client reference chunks that are built separately.
        extra_chunks: Vc<OutputAssets>,
        input_availability_info: AvailabilityInfo,
    ) -> Result<Vc<ChunkGroupResult>> {
        let span = tracing::info_span!(
            "chunking",
            name = display(ident.to_string().await?),
            chunking_type = "evaluated",
        );
        async move {
            let this = self.await?;
            let chunk_group = module_graph
                .chunk_group_info()
                .get_chunk_group(chunk_group)
                .await?;
            let MakeChunkGroupResult {
                chunks,
                references,
                availability_info,
                async_loader_availability,
            } = make_chunk_group(
                smallvec![chunk_group.clone()],
                module_graph,
                ResolvedVc::upcast(self),
                input_availability_info,
            )
            .await?;

            let chunks = chunks.await?;

            let mut assets: Vec<ResolvedVc<Box<dyn OutputAsset>>> = chunks
                .iter()
                .map(|chunk| self.generate_chunk(*chunk, None))
                .try_join()
                .await?;

            // The evaluate chunk loads `other_assets` as `SourceType.Runtime` (without script
            // tags), so it must contain only the directly-generated chunks for this chunk group.
            // `extra_chunks` are loaded separately (already in the HTML), so excluding them here
            // prevents the runtime from blocking on a load that will never happen.
            let other_assets = Vc::cell(assets.clone());

            let entries = Vc::cell(
                chunk_group
                    .entries()
                    .map(|m| {
                        ResolvedVc::try_downcast::<Box<dyn EvaluatableAsset>>(m)
                            .context("evaluated_chunk_group entries must be evaluatable assets")
                    })
                    .collect::<Result<Vec<_>>>()?,
            );

            if this.enable_hot_module_replacement {
                let extra_chunks_ref = extra_chunks.await?;
                let mut hmr_chunks: FxIndexSet<ResolvedVc<Box<dyn OutputAsset>>> =
                    if this.enable_dynamic_hmr_chunk_lists {
                        // Dynamic groups register their own lists when loaded, so the entry only
                        // tracks its directly-generated chunks.
                        assets.iter().copied().collect()
                    } else {
                        // Follow references (async loaders) to get actual dynamic component chunks,
                        // so the single HMR chunk list covers all lazily-loaded modules.
                        // `inner=false` avoids source maps and other asset-adjacent files that the
                        // DOM backend can't reload.
                        expand_output_assets(
                            references
                                .iter()
                                .copied()
                                .map(ExpandOutputAssetsInput::Reference)
                                .chain(assets.iter().copied().map(ExpandOutputAssetsInput::Asset)),
                            false,
                        )
                        .await?
                        .into_iter()
                        .collect()
                    };

                // Caller-provided chunks (for example RSC client references) are built outside
                // this graph and must always remain in the entry list.
                hmr_chunks.extend(extra_chunks_ref.iter().copied());
                let hmr_other_assets = Vc::cell(hmr_chunks.into_iter().collect());

                let ident = if let Some(input_availability_info_ident) =
                    input_availability_info.ident().await?
                {
                    ident
                        .owned()
                        .await?
                        .with_modifier(input_availability_info_ident)
                        .into_vc()
                } else {
                    ident
                };
                assets.push(
                    self.generate_chunk_list_register_chunk(
                        ident,
                        entries,
                        hmr_other_assets,
                        EcmascriptDevChunkListSource::Entry,
                    )
                    .to_resolved()
                    .await?,
                );
            }

            // The evaluate chunk registers this entry's chunks/modules onto the
            // browser-global chunk queue. When `shared_runtime` is enabled we return that chunk
            // group's bootstrap params for the host to inline into the HTML and skip emitting the
            // per-route evaluate chunk file, unless the consumer requests a bootstrap asset.
            // Only `ChunkGroup::Entry` groups can be inlined. With `shared_runtime` disabled, the
            // evaluate chunk itself carries the runtime and is always emitted as an asset.
            let evaluate_chunk = self
                .generate_evaluate_chunk(
                    ident,
                    other_assets,
                    entries,
                    *module_graph,
                    matches!(chunk_group, ChunkGroup::Entry(_))
                        && !this.enable_hot_module_replacement,
                )
                .to_resolved()
                .await?;
            // Exporting entry bootstraps call into the shared registry synchronously. Load the
            // shared runtime first for these entries; ordinary bootstraps still queue before it.
            if this.shared_runtime && this.entry_root_export.is_some() {
                assets.push(ResolvedVc::upcast(
                    self.generate_runtime_chunk(*module_graph)
                        .await?
                        .to_resolved()
                        .await?,
                ));
            }
            let chunk_group_bootstrap_params = if this.shared_runtime
                && !this.emit_entry_bootstrap
                // Exporting entries need a bootstrap factory to return their namespace.
                && this.entry_root_export.is_none()
                && matches!(chunk_group, ChunkGroup::Entry(_))
            {
                Some(
                    evaluate_chunk
                        .chunk_group_bootstrap_params()
                        .owned()
                        .await?,
                )
            } else {
                assets.push(ResolvedVc::upcast(evaluate_chunk));
                None
            };

            // Ordinary shared runtime chunks must be the LAST asset of the group. They drain
            // the registration queue set up by the chunks above, so it has to load
            // after them: on a page it is the last `<script>`, and in a web worker the
            // bootstrap relies on it being last to load it after the module chunks and
            // to keep it out of `TURBOPACK_NEXT_CHUNK_URLS` (see
            // `EcmascriptBrowserWorkerEntrypoint`).
            //
            // Only emitted when `shared_runtime` is enabled; otherwise the runtime lives inline in
            // the evaluate chunk above.
            if this.shared_runtime && this.entry_root_export.is_none() {
                assets.push(ResolvedVc::upcast(
                    self.generate_runtime_chunk(*module_graph)
                        .await?
                        .to_resolved()
                        .await?,
                ));
            }

            Ok(ChunkGroupResult {
                assets: ResolvedVc::cell(assets),
                referenced_assets: OutputAssets::empty_resolved(),
                references: ResolvedVc::cell(references),
                availability_info,
                chunk_group_bootstrap_params,
                async_loader_availability: vec![async_loader_availability],
            }
            .cell())
        }
        .instrument(span)
        .await
    }

    #[turbo_tasks::function]
    async fn hmr_chunk_list(
        self: Vc<Self>,
        ident: Vc<AssetIdent>,
        chunks: Vc<OutputAssets>,
        source: HmrChunkListSource,
    ) -> Result<Vc<OutputAssets>> {
        let this = self.await?;
        if !this.enable_hot_module_replacement {
            unreachable!("hmr_chunk_list called with enable_hot_module_replacement disabled");
        }
        let resolved_chunks = chunks.await?;
        if resolved_chunks.is_empty() {
            return Ok(OutputAssets::empty());
        }
        // Dynamic chunk groups already append a list covering all their preceding chunks.
        // A lazy import's manifest must reuse it instead of nesting it inside another list:
        // chunk-list partial updates are not ECMAScript merged updates.
        if matches!(source, HmrChunkListSource::Dynamic)
            && this.enable_dynamic_hmr_chunk_lists
            && resolved_chunks.last().is_some_and(|chunk| {
                ResolvedVc::try_downcast_type::<EcmascriptDevChunkList>(*chunk).is_some()
            })
        {
            return Ok(OutputAssets::empty());
        }
        Ok(Vc::cell(vec![
            self.generate_chunk_list_register_chunk(
                ident,
                EvaluatableAssets::empty(),
                chunks,
                match source {
                    HmrChunkListSource::Entry => EcmascriptDevChunkListSource::Entry,
                    HmrChunkListSource::Dynamic => EcmascriptDevChunkListSource::Dynamic,
                },
            )
            .to_resolved()
            .await?,
        ]))
    }

    #[turbo_tasks::function]
    async fn entry_chunk_group(
        self: ResolvedVc<Self>,
        path: FileSystemPath,
        chunk_group: ChunkGroupKey,
        module_graph: ResolvedVc<ModuleGraph>,
        extra_chunks: Vc<OutputAssets>,
        extra_referenced_assets: Vc<OutputAssets>,
        availability_info: AvailabilityInfo,
    ) -> Result<Vc<EntryChunkGroupResult>> {
        if !self.await?.single_chunk {
            bail!("Browser chunking context only supports entry chunk groups in single-chunk mode");
        }

        if !extra_chunks.await?.is_empty() {
            bail!("single-chunk entry does not support extra chunks");
        }

        let span = tracing::info_span!(
            "chunking",
            name = display(path.to_string_ref().await?),
            chunking_type = "single-chunk entry",
        );
        async move {
            let chunk_group = module_graph
                .chunk_group_info()
                .get_chunk_group(chunk_group)
                .await?;
            let MakeChunkGroupResult {
                chunks,
                references,
                availability_info,
                async_loader_availability: _,
            } = make_chunk_group(
                smallvec![chunk_group.clone()],
                module_graph,
                ResolvedVc::upcast(self),
                availability_info,
            )
            .await?;

            let chunks = chunks.await?;

            let ecmascript_chunk = chunks
                .iter()
                .find_map(|chunk| ResolvedVc::try_downcast_type::<EcmascriptChunk>(*chunk));

            if chunks.len() != 1 || ecmascript_chunk.is_none() {
                SingleChunkProducedMultipleChunksIssue {
                    path: path.clone(),
                    chunk_count: chunks.len(),
                }
                .resolved_cell()
                .emit();
            }

            // use a stub if chunks == 0, we already emitted an issue
            let ecmascript_chunk = match ecmascript_chunk {
                Some(ecmascript_chunk) => ecmascript_chunk,
                None => {
                    EcmascriptChunk::new(
                        Vc::upcast(*self),
                        EcmascriptChunkContent {
                            chunk_items: Vec::new(),
                            batch_groups: Vec::new(),
                        }
                        .cell(),
                        Box::default(),
                    )
                    .to_resolved()
                    .await?
                }
            };

            let evaluatable_assets = chunk_group
                .entries()
                .map(|entry| {
                    ResolvedVc::try_sidecast::<Box<dyn EvaluatableAsset>>(entry)
                        .context("entry_chunk_group entries must be evaluatable assets")
                })
                .collect::<Result<Vec<_>>>()?;

            let asset = ResolvedVc::upcast(
                EcmascriptBrowserSingleEntryChunk::new(
                    *self,
                    path,
                    *ecmascript_chunk,
                    Vc::cell(evaluatable_assets),
                    extra_referenced_assets,
                    Vc::cell(references),
                    *module_graph,
                )
                .to_resolved()
                .await?,
            );

            Ok(EntryChunkGroupResult {
                asset,
                availability_info,
            }
            .cell())
        }
        .instrument(span)
        .await
    }

    #[turbo_tasks::function]
    fn chunk_item_id_strategy(&self) -> Vc<ModuleIdStrategy> {
        *self
            .module_id_strategy
            .unwrap_or_else(|| ModuleIdStrategy::default().resolved_cell())
    }

    #[turbo_tasks::function]
    async fn worker_loader_chunk_item(
        self: ResolvedVc<Self>,
        module: ResolvedVc<Box<dyn ChunkableModule>>,
        worker_type: WorkerType,
        module_graph: ResolvedVc<ModuleGraph>,
        availability_info: AvailabilityInfo,
    ) -> Result<Vc<Box<dyn ChunkItem>>> {
        Ok(
            WorkerLoaderModule::new(*module, worker_type, availability_info)
                .as_chunk_item(*module_graph, Vc::upcast(*self)),
        )
    }

    #[turbo_tasks::function]
    fn worker_loader_chunk_item_ident(
        &self,
        module: Vc<Box<dyn ChunkableModule>>,
        worker_type: WorkerType,
    ) -> Vc<AssetIdent> {
        worker_loader_asset_ident_for(module, worker_type)
    }

    #[turbo_tasks::function]
    async fn async_loader_chunk_item(
        self: ResolvedVc<Self>,
        module: Vc<Box<dyn ChunkableModule>>,
        module_graph: Vc<ModuleGraph>,
        availability_info: AvailabilityInfo,
        group: Option<NamedAsyncGroup>,
    ) -> Result<Vc<Box<dyn ChunkItem>>> {
        let chunking_context = ResolvedVc::upcast::<Box<dyn ChunkingContext>>(self);
        if self.await?.single_chunk {
            // Single-chunk (eg. service-workers) entries cannot split a
            // separate async chunk.
            SingleChunkAsyncLoaderIssue {
                path: module.ident().await?.path.clone(),
            }
            .resolved_cell()
            .emit();
            return Ok(module.as_chunk_item(module_graph, *chunking_context));
        }
        let use_manifest = self.await?.manifest_chunks
            // This guard is in place so that only javascript goes
            // this path for lazy loading dynamic imports not things like css.
            && ResolvedVc::try_downcast::<Box<dyn EcmascriptChunkPlaceable>>(
                module.to_resolved().await?,
            )
            .is_some();
        Ok(if use_manifest {
            let manifest_asset = ManifestAsyncModule::new(
                module,
                module_graph,
                *chunking_context,
                availability_info,
                group,
            );
            let loader_module = ManifestLoaderModule::new(manifest_asset, module);
            loader_module.as_chunk_item(module_graph, *chunking_context)
        } else {
            let module =
                AsyncLoaderModule::new(module, *chunking_context, availability_info, group);
            module.as_chunk_item(module_graph, *chunking_context)
        })
    }

    #[turbo_tasks::function]
    async fn standalone_chunk(
        self: Vc<Self>,
        chunk_item: ResolvedVc<Box<dyn ChunkItem>>,
    ) -> Result<Vc<Box<dyn OutputAsset>>> {
        let chunk_type = chunk_item.ty().await?.to_resolved().await?;
        let chunk = chunk_type
            .chunk(
                Vc::upcast(self),
                Box::new([ChunkItemOrBatchWithAsyncModuleInfo::ChunkItem(
                    ChunkItemWithAsyncModuleInfo {
                        chunk_item,
                        chunk_type,
                        module: None,
                        async_info: None,
                    },
                )]),
                Box::default(),
                Box::default(),
            )
            .to_resolved()
            .await?;
        Ok(*self.generate_chunk(chunk, None).await?)
    }

    #[turbo_tasks::function]
    async fn async_loader_chunk_item_ident(
        self: Vc<Self>,
        module: Vc<Box<dyn ChunkableModule>>,
        group: Option<NamedAsyncGroup>,
    ) -> Result<Vc<AssetIdent>> {
        let use_manifest = self.await?.manifest_chunks
            // This guard is in place so that only javascript goes
            // this path for lazy loading dynamic imports not things like css.
            && ResolvedVc::try_downcast::<Box<dyn EcmascriptChunkPlaceable>>(
                module.to_resolved().await?,
            )
            .is_some();
        Ok(if use_manifest {
            ManifestLoaderModule::asset_ident_for(module, group)
        } else {
            AsyncLoaderModule::asset_ident_for(module, group)
        })
    }

    #[turbo_tasks::function]
    async fn module_export_usage(
        &self,
        module: ResolvedVc<Box<dyn Module>>,
    ) -> Result<Vc<ModuleExportUsage>> {
        if let Some(export_usage) = self.export_usage {
            Ok(export_usage.await?.used_exports(module).await?)
        } else {
            Ok(ModuleExportUsage::unknown())
        }
    }

    #[turbo_tasks::function]
    fn unused_references(&self) -> Vc<UnusedReferences> {
        if let Some(unused_references) = self.unused_references {
            *unused_references
        } else {
            Vc::cell(Default::default())
        }
    }

    #[turbo_tasks::function]
    async fn debug_ids_enabled(self: Vc<Self>) -> Result<Vc<bool>> {
        Ok(Vc::cell(self.await?.debug_ids))
    }

    #[turbo_tasks::function]
    fn worker_configuration_options(&self) -> Vc<WorkerConfigurationOptions> {
        WorkerConfigurationOptions {
            asset_prefix: self.worker_asset_prefix.clone(),
            forwarded_globals: self.worker_forwarded_globals.clone(),
        }
        .cell()
    }

    #[turbo_tasks::function]
    async fn worker_entrypoint(self: Vc<Self>) -> Result<Vc<Box<dyn OutputAsset>>> {
        let chunking_context: Vc<Box<dyn ChunkingContext>> = Vc::upcast(self);
        let resolved = chunking_context.to_resolved().await?;
        let forwarded_globals = Vc::cell(self.await?.worker_forwarded_globals.clone());
        let entrypoint = EcmascriptBrowserWorkerEntrypoint::new(*resolved, forwarded_globals);
        Ok(Vc::upcast(entrypoint))
    }

    #[turbo_tasks::function]
    fn chunk_loading(&self) -> Vc<ChunkLoading> {
        if self.single_chunk {
            ChunkLoading::SingleChunk.cell()
        } else {
            self.environment.chunk_loading()
        }
    }
}

#[turbo_tasks::value]
struct ChunkPathInfo {
    root_path: FileSystemPath,
    chunk_root_path: FileSystemPath,
    chunk_content_hashing: Option<ContentHashing>,
}

#[turbo_tasks::value(shared)]
struct SingleChunkProducedMultipleChunksIssue {
    path: FileSystemPath,
    chunk_count: usize,
}

#[async_trait]
#[turbo_tasks::value_impl]
impl Issue for SingleChunkProducedMultipleChunksIssue {
    fn severity(&self) -> IssueSeverity {
        IssueSeverity::Error
    }

    async fn file_path(&self) -> Result<FileSystemPath> {
        Ok(self.path.clone())
    }

    fn stage(&self) -> IssueStage {
        IssueStage::CodeGen
    }

    async fn title(&self) -> Result<StyledString> {
        Ok(StyledString::Text(rcstr!(
            "Single-chunk entry could not be reduced to a single ECMAScript chunk"
        )))
    }

    async fn description(&self) -> Result<Option<StyledString>> {
        Ok(Some(StyledString::Stack(vec![
            StyledString::Line(vec![
                StyledString::Text(rcstr!(
                    "A single-chunk entry must produce exactly one ECMAScript chunk, but it \
                     produced "
                )),
                StyledString::Strong(RcStr::from(format!("{}", self.chunk_count))),
                StyledString::Text(rcstr!(" chunk(s).")),
            ]),
            StyledString::Text(rcstr!(
                "This usually means the module graph contains non-ECMAScript chunkable items \
                 (e.g. CSS, image or font imports), which cannot be inlined into a single chunk."
            )),
        ])))
    }
}

#[turbo_tasks::value(shared)]
struct SingleChunkAsyncLoaderIssue {
    path: FileSystemPath,
}

#[async_trait]
#[turbo_tasks::value_impl]
impl Issue for SingleChunkAsyncLoaderIssue {
    fn severity(&self) -> IssueSeverity {
        IssueSeverity::Error
    }

    async fn file_path(&self) -> Result<FileSystemPath> {
        Ok(self.path.clone())
    }

    fn stage(&self) -> IssueStage {
        IssueStage::CodeGen
    }

    async fn title(&self) -> Result<StyledString> {
        Ok(StyledString::Text(rcstr!(
            "Async loaders are not supported in single-chunk mode"
        )))
    }

    async fn description(&self) -> Result<Option<StyledString>> {
        Ok(Some(StyledString::Stack(vec![StyledString::Text(rcstr!(
            "The dynamically imported module is inlined into the single chunk and cannot be \
             code-split. Remove the dynamic import (import the module statically) if separate \
             loading is not required."
        ))])))
    }
}

static NAME_PLACEHOLDER_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[name\]").unwrap());

pub fn match_name_placeholder(s: &str) -> bool {
    NAME_PLACEHOLDER_REGEX.is_match(s)
}

pub fn replace_name_placeholder(s: &str, name: &str) -> String {
    NAME_PLACEHOLDER_REGEX
        .replace_all(s, |caps: &regex::Captures| {
            let m = caps.get(0).unwrap();
            let after = &s[m.end()..];
            // If the name already ends with an extension (e.g. "foo.js") and the template
            // text right after [name] starts with that same extension (e.g. ".js"), strip
            // the extension from the name to avoid duplication like "foo.js.js".
            if let Some(dot_pos) = name.rfind('.') {
                let ext = &name[dot_pos..]; // e.g. ".js"
                if after.starts_with(ext) {
                    return name[..dot_pos].to_string();
                }
            }
            name.to_string()
        })
        .to_string()
}

static CONTENT_HASH_PLACEHOLDER_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[contenthash(?::(?P<len>\d+))?\]").unwrap());

pub fn match_content_hash_placeholder(s: &str) -> bool {
    CONTENT_HASH_PLACEHOLDER_REGEX.is_match(s)
}

pub fn replace_content_hash_placeholder(s: &str, hash: &str) -> String {
    CONTENT_HASH_PLACEHOLDER_REGEX
        .replace_all(s, |caps: &regex::Captures| {
            let len = caps.name("len").map(|m| m.as_str()).unwrap_or("");
            let len = if len.is_empty() {
                hash.len()
            } else {
                len.parse().unwrap_or(hash.len())
            };
            let len = min(len, hash.len());
            hash[..len].to_string()
        })
        .to_string()
}

#[cfg(test)]
mod tests {
    use turbo_tasks::{Completion, TurboTasks};
    use turbo_tasks_backend::{BackendOptions, TurboTasksBackend, noop_backing_storage};
    use turbo_tasks_fs::{File, FileContent, FileSystem, VirtualFileSystem};
    use turbopack_core::{
        environment::{BrowserEnvironment, ExecutionEnvironment},
        virtual_output::VirtualOutputAsset,
    };
    use turbopack_ecmascript::references::external_module::{
        CachedExternalModule, CachedExternalTracingMode, CachedExternalType,
    };

    use super::*;

    async fn output_asset(
        path: FileSystemPath,
        content: &str,
    ) -> Result<ResolvedVc<Box<dyn OutputAsset>>> {
        Vc::upcast::<Box<dyn OutputAsset>>(VirtualOutputAsset::new(
            path,
            AssetContent::file(FileContent::Content(File::from(content)).cell()),
        ))
        .to_resolved()
        .await
    }

    #[turbo_tasks::function(operation, root)]
    async fn hmr_chunk_list_paths_operation() -> Result<Vc<Completion>> {
        let root = VirtualFileSystem::new_with_name(rcstr!("hmr-chunk-list-paths"))
            .root()
            .owned()
            .await?;
        let output_root = root.join("dist")?;
        let environment = Environment::new(ExecutionEnvironment::Browser(
            BrowserEnvironment {
                dom: true,
                web_worker: false,
                service_worker: false,
                browserslist_query: rcstr!("defaults"),
            }
            .resolved_cell(),
        ))
        .to_resolved()
        .await?;
        let before = output_asset(output_root.join("lazy.js")?, "export default 1;").await?;
        let after = output_asset(output_root.join("lazy.js")?, "export default 2;").await?;
        let before_chunks: Vc<OutputAssets> = Vc::cell(vec![before]);
        let after_chunks: Vc<OutputAssets> = Vc::cell(vec![after]);
        let evaluatable_assets = EvaluatableAssets::empty();
        let entry_ident = AssetIdent::from_path(root.join("src/entry.js")?).into_vc();
        let other_entry_ident = AssetIdent::from_path(root.join("src/other.js")?).into_vc();

        for template in [
            None,
            Some("custom/[name].dev.js"),
            Some("assets/[name].[contenthash:8].async.js"),
            Some("lists/[contenthash:16].hmr.js"),
        ] {
            let mut builder = BrowserChunkingContext::builder(
                root.clone(),
                output_root.clone(),
                rcstr!(".."),
                output_root.clone(),
                output_root.clone(),
                output_root.clone(),
                environment,
                RuntimeType::Development,
            )
            .hot_module_replacement()
            .current_chunk_method(CurrentChunkMethod::DocumentCurrentScript);
            if let Some(template) = template {
                builder = builder.chunk_filename(template.into());
            }
            let context = builder.build().to_resolved().await?;
            let list = |ident, chunks, source| {
                EcmascriptDevChunkList::new(*context, ident, evaluatable_assets, chunks, source)
            };
            let initial_list = list(
                entry_ident,
                before_chunks,
                EcmascriptDevChunkListSource::Entry,
            );
            let updated_list = list(
                entry_ident,
                after_chunks,
                EcmascriptDevChunkListSource::Entry,
            );
            let initial_path = initial_list.path().owned().await?;
            assert_eq!(initial_path, updated_list.path().owned().await?);
            assert_ne!(
                initial_list
                    .content_hash(no_hash_salt(), HashAlgorithm::Xxh3Hash64Hex)
                    .await?,
                updated_list
                    .content_hash(no_hash_salt(), HashAlgorithm::Xxh3Hash64Hex)
                    .await?,
            );
            assert_ne!(
                initial_path,
                list(
                    entry_ident,
                    before_chunks,
                    EcmascriptDevChunkListSource::Dynamic
                )
                .path()
                .owned()
                .await?,
            );
            assert_ne!(
                initial_path,
                list(
                    other_entry_ident,
                    before_chunks,
                    EcmascriptDevChunkListSource::Entry
                )
                .path()
                .owned()
                .await?,
            );

            let logical_name = entry_ident
                .owned()
                .await?
                .with_modifier(rcstr!("ecmascript dev chunk list"))
                .into_vc()
                .output_name(root.clone(), None, rcstr!(".js"))
                .owned()
                .await?;
            let relative_path = output_root.get_path_to(&initial_path).unwrap();
            match template {
                None => assert_eq!(relative_path, format!("{logical_name}.js")),
                Some("custom/[name].dev.js") => {
                    assert_eq!(relative_path, format!("custom/{logical_name}.dev.js"));
                }
                Some(template) => {
                    let suffix = if template.starts_with("assets/") {
                        assert!(relative_path.starts_with(&format!("assets/{logical_name}.")));
                        ".async.js"
                    } else {
                        assert!(relative_path.starts_with("lists/"));
                        ".hmr.js"
                    };
                    let filename = initial_path.file_name().strip_suffix(suffix).unwrap();
                    let hash = filename.rsplit('.').next().unwrap();
                    assert_eq!(hash.len(), if template.contains(":8]") { 8 } else { 16 });
                    assert!(hash.bytes().all(|byte| byte.is_ascii_hexdigit()));

                    let before_path = context
                        .chunk_path(Some(Vc::upcast(*before)), entry_ident, None, rcstr!(".js"))
                        .owned()
                        .await?;
                    let after_path = context
                        .chunk_path(Some(Vc::upcast(*after)), entry_ident, None, rcstr!(".js"))
                        .owned()
                        .await?;
                    assert_ne!(before_path, after_path);
                }
            }
        }
        Ok(Completion::new())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hmr_chunk_list_paths_survive_content_changes() {
        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async {
            hmr_chunk_list_paths_operation()
                .read_strongly_consistent()
                .await?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[turbo_tasks::function(operation, root)]
    async fn generated_async_loader_hmr_operation() -> Result<Vc<Completion>> {
        let root = VirtualFileSystem::new_with_name(rcstr!("async-loader-hmr"))
            .root()
            .owned()
            .await?;
        let environment = Environment::new(ExecutionEnvironment::Browser(
            BrowserEnvironment {
                dom: true,
                web_worker: false,
                service_worker: false,
                browserslist_query: rcstr!("defaults"),
            }
            .resolved_cell(),
        ))
        .to_resolved()
        .await?;
        let target = Vc::upcast::<Box<dyn ChunkableModule>>(CachedExternalModule::new(
            rcstr!("test-target"),
            None,
            CachedExternalType::CommonJs,
            CachedExternalTracingMode::Untraced,
        ));
        let graph = ModuleGraph::from_graphs(Vec::new(), None).connect();
        let mut baseline = None;
        for (runtime, hot, self_accept) in [
            (RuntimeType::Development, false, false),
            (RuntimeType::Development, true, true),
            (RuntimeType::Production, false, false),
            (RuntimeType::Production, true, false),
        ] {
            let mut builder = BrowserChunkingContext::builder(
                root.clone(),
                root.clone(),
                rcstr!("."),
                root.clone(),
                root.clone(),
                root.clone(),
                environment,
                runtime,
            );
            if hot {
                builder = builder.hot_module_replacement();
            }
            let context = Vc::upcast::<Box<dyn ChunkingContext>>(builder.build());
            assert_eq!(
                *context.is_hot_module_replacement_enabled().await?,
                self_accept
            );
            let loader = AsyncLoaderModule::new(target, context, AvailabilityInfo::root(), None);
            let content = loader
                .chunk_item_content(context, graph, None, true)
                .await?;
            let code = content.inner_code.to_str()?;
            let body = if self_accept {
                code.strip_prefix("__turbopack_context__.m.hot.accept();\n")
                    .expect("generated async loaders must accept metadata updates")
            } else {
                assert!(!code.contains(".hot.accept()"));
                &code
            };
            if let Some(baseline) = &baseline {
                assert_eq!(body, baseline);
            } else {
                baseline = Some(body.to_string());
            }
        }
        Ok(Completion::new())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn generated_async_loaders_only_self_accept_with_development_hmr() {
        let tt = TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async {
            generated_async_loader_hmr_operation()
                .read_strongly_consistent()
                .await?;
            Ok(())
        })
        .await
        .unwrap();
    }
}
