use anyhow::{Context, Result, bail};
use bincode::{Decode, Encode};
use indoc::formatdoc;
use serde::Deserialize;
use turbo_rcstr::{RcStr, rcstr};
use turbo_tasks::{Completion, Completions, ResolvedVc, TryFlatJoinIterExt, Vc, turbofmt};
use turbo_tasks_fs::{
    File, FileContent, FileSystemEntryType, FileSystemPath, json::parse_json_with_source_context,
    rope::Rope, to_sys_path,
};
use turbopack_core::{
    asset::{Asset, AssetContent},
    changed::any_source_content_changed_of_module,
    context::{AssetContext, ProcessResult},
    emitted_output::{EmittedFile, EmittedFilesLocation, emitted_files_output_assets},
    file_source::FileSource,
    ident::AssetIdent,
    module_graph::{ModuleGraph, ModuleGraphOptions, SingleModuleGraph},
    output::{OutputAssetsReference, OutputAssetsWithReferenced},
    reference_type::{EntryReferenceSubType, InnerAssets, ReferenceType},
    resolve::{FindContextFileResult, find_context_file_or_package_key, options::ImportMapping},
    source::Source,
    source_map::{GenerateSourceMap, SourceMapType, utils::resolve_source_map_sources},
    source_transform::SourceTransform,
    virtual_source::VirtualSource,
};
use turbopack_ecmascript::runtime_functions::TURBOPACK_EXTERNAL_IMPORT;

use crate::{
    embed_js::embed_file_path,
    evaluate::{EvaluateArg, SourceContentEncoding, get_evaluate_entries},
    execution_context::ExecutionContext,
    transforms::{
        util::{LoaderEmittedAsset, loader_emitted_assets_to_files},
        webpack::{WebpackLoaderContext, evaluate_webpack_loader},
    },
};

#[derive(Debug, Clone, Deserialize)]
#[turbo_tasks::value]
#[serde(rename_all = "camelCase")]
struct PostCssProcessingResult {
    css: String,
    map: Option<String>,
    assets: Option<Vec<LoaderEmittedAsset>>,
}

#[turbo_tasks::task_input]
#[derive(Default, Copy, Clone, PartialEq, Eq, Hash, Debug, Encode, Decode)]
pub enum PostCssConfigLocation {
    /// Searches for postcss config only starting from the project root directory.
    /// Used for foreign code (node_modules) where per-directory configs should be ignored.
    #[default]
    ProjectPath,
    /// Searches for postcss config starting from the project root directory first,
    /// then falls back to searching from the CSS file's parent directory if not found
    /// at the project root.
    ProjectPathOrLocalPath,
    /// Searches for postcss config starting from the CSS file's parent directory first,
    /// then falls back to the project root if not found locally. This allows per-directory
    /// postcss.config.js files to override the project root config.
    LocalPathOrProjectPath,
}

#[turbo_tasks::value(shared)]
#[derive(Clone, Default)]
pub struct PostCssTransformOptions {
    pub postcss_package: Option<ResolvedVc<ImportMapping>>,
    pub config_location: PostCssConfigLocation,
    pub config_content: Option<RcStr>,
    /// Where files from `asset` messages are written. `None` discards them.
    pub emitted_files_location: Option<ResolvedVc<EmittedFilesLocation>>,
    pub placeholder_for_future_extensions: u8,
}

#[turbo_tasks::function]
fn postcss_configs() -> Vc<Vec<RcStr>> {
    Vc::cell(vec![
        rcstr!(".postcssrc"),
        rcstr!(".postcssrc.json"),
        rcstr!(".postcssrc.yaml"),
        rcstr!(".postcssrc.yml"),
        rcstr!(".postcssrc.js"),
        rcstr!(".postcssrc.mjs"),
        rcstr!(".postcssrc.cjs"),
        rcstr!(".postcssrc.ts"),
        rcstr!(".postcssrc.mts"),
        rcstr!(".postcssrc.cts"),
        rcstr!(".config/postcssrc"),
        rcstr!(".config/postcssrc.json"),
        rcstr!(".config/postcssrc.yaml"),
        rcstr!(".config/postcssrc.yml"),
        rcstr!(".config/postcssrc.js"),
        rcstr!(".config/postcssrc.mjs"),
        rcstr!(".config/postcssrc.cjs"),
        rcstr!(".config/postcssrc.ts"),
        rcstr!(".config/postcssrc.mts"),
        rcstr!(".config/postcssrc.cts"),
        rcstr!("postcss.config.js"),
        rcstr!("postcss.config.mjs"),
        rcstr!("postcss.config.cjs"),
        rcstr!("postcss.config.ts"),
        rcstr!("postcss.config.mts"),
        rcstr!("postcss.config.cts"),
        rcstr!("postcss.config.json"),
    ])
}

#[turbo_tasks::value]
pub struct PostCssTransform {
    evaluate_context: ResolvedVc<Box<dyn AssetContext>>,
    config_tracing_context: ResolvedVc<Box<dyn AssetContext>>,
    execution_context: ResolvedVc<ExecutionContext>,
    config_location: PostCssConfigLocation,
    config_content: Option<RcStr>,
    source_maps: bool,
    emitted_files_location: Option<ResolvedVc<EmittedFilesLocation>>,
}

#[turbo_tasks::value_impl]
impl PostCssTransform {
    #[turbo_tasks::function]
    pub fn new(
        evaluate_context: ResolvedVc<Box<dyn AssetContext>>,
        config_tracing_context: ResolvedVc<Box<dyn AssetContext>>,
        execution_context: ResolvedVc<ExecutionContext>,
        config_location: PostCssConfigLocation,
        config_content: Option<RcStr>,
        source_maps: bool,
        emitted_files_location: Option<ResolvedVc<EmittedFilesLocation>>,
    ) -> Vc<Self> {
        PostCssTransform {
            evaluate_context,
            config_tracing_context,
            execution_context,
            config_location,
            config_content,
            source_maps,
            emitted_files_location,
        }
        .cell()
    }
}

#[turbo_tasks::value_impl]
impl SourceTransform for PostCssTransform {
    #[turbo_tasks::function]
    fn transform(
        &self,
        source: ResolvedVc<Box<dyn Source>>,
        asset_context: ResolvedVc<Box<dyn AssetContext>>,
    ) -> Vc<Box<dyn Source>> {
        Vc::upcast(
            PostCssTransformedAsset {
                evaluate_context: self.evaluate_context,
                config_tracing_context: self.config_tracing_context,
                execution_context: self.execution_context,
                config_location: self.config_location,
                config_content: self.config_content.clone(),
                source,
                asset_context,
                source_map: self.source_maps,
                emitted_files_location: self.emitted_files_location,
            }
            .cell(),
        )
    }
}

#[turbo_tasks::value]
struct PostCssTransformedAsset {
    evaluate_context: ResolvedVc<Box<dyn AssetContext>>,
    config_tracing_context: ResolvedVc<Box<dyn AssetContext>>,
    execution_context: ResolvedVc<ExecutionContext>,
    config_location: PostCssConfigLocation,
    config_content: Option<RcStr>,
    source: ResolvedVc<Box<dyn Source>>,
    asset_context: ResolvedVc<Box<dyn AssetContext>>,
    source_map: bool,
    emitted_files_location: Option<ResolvedVc<EmittedFilesLocation>>,
}

#[turbo_tasks::task_input]
#[derive(Clone, PartialEq, Eq, Hash, Debug, Encode, Decode)]
enum PostCssConfigSource {
    Inline(RcStr),
    Path(FileSystemPath),
}

#[turbo_tasks::value_impl]
impl Source for PostCssTransformedAsset {
    #[turbo_tasks::function]
    fn ident(&self) -> Vc<AssetIdent> {
        self.source.ident()
    }

    #[turbo_tasks::function]
    async fn description(&self) -> Result<Vc<RcStr>> {
        let inner = self.source.description().await?;
        Ok(Vc::cell(format!("PostCSS transform of {}", inner).into()))
    }
}

#[turbo_tasks::value_impl]
impl Asset for PostCssTransformedAsset {
    #[turbo_tasks::function]
    async fn content(self: Vc<Self>) -> Result<Vc<AssetContent>> {
        Ok(*self.process().await?.content)
    }
}

#[turbo_tasks::value_impl]
impl OutputAssetsReference for PostCssTransformedAsset {
    /// Files from PostCSS `asset` messages, including those emitted by loaders before PostCSS.
    #[turbo_tasks::function]
    async fn references(self: Vc<Self>) -> Result<Vc<OutputAssetsWithReferenced>> {
        let this = self.await?;
        emitted_files_output_assets(
            this.source,
            &self.process().await?.emitted_files,
            this.emitted_files_location,
        )
        .await
    }
}

#[turbo_tasks::value]
struct ProcessPostCssResult {
    content: ResolvedVc<AssetContent>,
    source_map: ResolvedVc<FileContent>,
    emitted_files: Vec<ResolvedVc<EmittedFile>>,
}

#[turbo_tasks::function]
async fn config_changed(
    asset_context: Vc<Box<dyn AssetContext>>,
    postcss_config_path: FileSystemPath,
) -> Result<Vc<Completion>> {
    let config_asset = asset_context
        .process(
            Vc::upcast(FileSource::new(postcss_config_path.clone())),
            ReferenceType::Internal(InnerAssets::empty().to_resolved().await?),
        )
        .module();

    Ok(Vc::<Completions>::cell(vec![
        any_source_content_changed_of_module(config_asset)
            .to_resolved()
            .await?,
        extra_configs_changed(asset_context, postcss_config_path)
            .to_resolved()
            .await?,
    ])
    .completed())
}

#[turbo_tasks::function]
async fn extra_configs_changed(
    asset_context: Vc<Box<dyn AssetContext>>,
    postcss_config_path: FileSystemPath,
) -> Result<Vc<Completion>> {
    let parent_path = postcss_config_path.parent();

    let config_paths = [
        parent_path.join("tailwind.config.js")?,
        parent_path.join("tailwind.config.mjs")?,
        parent_path.join("tailwind.config.ts")?,
    ];

    let configs = config_paths
        .into_iter()
        .map(async |path| {
            Ok(
                if matches!(&*path.get_type().await?, FileSystemEntryType::File) {
                    match *asset_context
                        .process(
                            Vc::upcast(FileSource::new(path)),
                            ReferenceType::Internal(InnerAssets::empty().to_resolved().await?),
                        )
                        .try_into_module()
                        .await?
                    {
                        Some(module) => Some(
                            any_source_content_changed_of_module(*module)
                                .to_resolved()
                                .await?,
                        ),
                        None => None,
                    }
                } else {
                    None
                },
            )
        })
        .try_flat_join()
        .await?;

    Ok(Vc::<Completions>::cell(configs).completed())
}

#[turbo_tasks::value]
struct JsonSource {
    path: FileSystemPath,
    key: ResolvedVc<Option<RcStr>>,
    allow_json5: bool,
}

#[turbo_tasks::value_impl]
impl JsonSource {
    #[turbo_tasks::function]
    fn new(path: FileSystemPath, key: ResolvedVc<Option<RcStr>>, allow_json5: bool) -> Vc<Self> {
        JsonSource {
            path,
            key,
            allow_json5,
        }
        .cell()
    }
}

#[turbo_tasks::value_impl]
impl Source for JsonSource {
    #[turbo_tasks::function]
    fn description(&self) -> Vc<RcStr> {
        Vc::cell(format!("JSON content of {}", self.path).into())
    }

    #[turbo_tasks::function]
    async fn ident(&self) -> Result<Vc<AssetIdent>> {
        match &*self.key.await? {
            Some(key) => Ok(AssetIdent::from_path(
                self.path.append(".")?.append(key)?.append(".json")?,
            )
            .into_vc()),
            None => Ok(AssetIdent::from_path(self.path.append(".json")?).into_vc()),
        }
    }
}

#[turbo_tasks::value_impl]
impl Asset for JsonSource {
    #[turbo_tasks::function]
    async fn content(&self) -> Result<Vc<AssetContent>> {
        let file_type = &*self.path.get_type().await?;
        match file_type {
            FileSystemEntryType::File => {
                let json = if self.allow_json5 {
                    self.path.read_json5().content().await?
                } else {
                    self.path.read_json().content().await?
                };
                let value = match &*self.key.await? {
                    Some(key) => {
                        let Some(value) = json.get(&**key) else {
                            anyhow::bail!("Invalid file type {:?}", file_type)
                        };
                        value
                    }
                    None => &*json,
                };
                Ok(AssetContent::file(
                    FileContent::Content(File::from(value.to_string())).cell(),
                ))
            }
            FileSystemEntryType::NotFound => {
                Ok(AssetContent::File(FileContent::NotFound.resolved_cell()).cell())
            }
            _ => bail!("Invalid file type {:?}", file_type),
        }
    }
}

#[turbo_tasks::function]
async fn config_loader_source(
    project_path: FileSystemPath,
    config_source: PostCssConfigSource,
) -> Result<Vc<Box<dyn Source>>> {
    let postcss_config_path = match config_source {
        PostCssConfigSource::Inline(config_content) => {
            let code = format!("export default {config_content};\n");

            return Ok(Vc::upcast(VirtualSource::new(
                project_path.join(".postcss.config.mjs")?,
                AssetContent::file(FileContent::Content(File::from(code)).cell()),
            )));
        }
        PostCssConfigSource::Path(postcss_config_path) => postcss_config_path,
    };

    let postcss_config_path_value = postcss_config_path.clone();
    let postcss_config_path_filename = postcss_config_path_value.file_name();

    if postcss_config_path_filename == "package.json" {
        return Ok(Vc::upcast(JsonSource::new(
            postcss_config_path,
            Vc::cell(Some(rcstr!("postcss"))),
            false,
        )));
    }

    if postcss_config_path_value.path.ends_with(".json")
        || postcss_config_path_filename == ".postcssrc"
    {
        return Ok(Vc::upcast(JsonSource::new(
            postcss_config_path,
            Vc::cell(None),
            true,
        )));
    }

    // We can only load js files with `import()`.
    if !postcss_config_path_value.path.ends_with(".js") {
        return Ok(Vc::upcast(FileSource::new(postcss_config_path)));
    }

    let config_path = project_path.get_relative_path_to(&postcss_config_path_value);

    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    let config_path_expr =
        if let Some(config_sys_path) = to_sys_path(postcss_config_path_value.clone()).await? {
            serde_json::to_string(&config_sys_path.to_string_lossy())
                .expect("a string should be serializable")
        } else {
            let Some(config_path) = config_path.as_ref() else {
                bail!("Unable to get relative path to postcss config");
            };
            format!(
                "path.join(process.cwd(), {})",
                serde_json::to_string(config_path).expect("a string should be serializable")
            )
        };

    // We don't want to bundle the config file, so we load it with `import()`.
    // Bundling would break the ability to use `require.resolve` in the config file.
    // Resolve string plugins from the config location before passing them to the
    // evaluated transform module, whose own `module.require` has a different
    // resolution base.
    #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
    let code = formatdoc! {
        r#"
            import {{ createRequire }} from 'node:module';
            import {{ pathToFileURL }} from 'node:url';
            import path from 'node:path';

            const configPath = {config_path_expr};
            const configUrl = pathToFileURL(configPath).toString();
            const requireConfig = createRequire(configUrl);
            let mod;
            try {{
                mod = requireConfig(configPath);
            }} catch (error) {{
                if (
                    error == null ||
                    (error.code !== 'ERR_REQUIRE_ESM' &&
                        error.code !== 'ERR_REQUIRE_ASYNC_MODULE')
                ) {{
                    throw error;
                }}

                // Absolute paths don't work with ESM imports on Windows:
                // https://github.com/nodejs/node/issues/31710
                // convert it to a file:// URL, which works on all platforms
                mod = await {TURBOPACK_EXTERNAL_IMPORT}(configUrl);
            }}

            const resolvePlugin = (plugin) => requireConfig.resolve(plugin);
            const normalizePlugin = (plugin) => {{
                if (typeof plugin === 'string') {{
                    return [resolvePlugin(plugin), {{}}];
                }}

                if (Array.isArray(plugin) && typeof plugin[0] === 'string') {{
                    return [resolvePlugin(plugin[0]), plugin[1]];
                }}

                return plugin;
            }};
            const normalizePlugins = (plugins) => {{
                if (Array.isArray(plugins)) {{
                    return plugins.map(normalizePlugin);
                }}

                if (plugins && typeof plugins === 'object') {{
                    return Object.fromEntries(
                        Object.entries(plugins).map(([plugin, options]) => [
                            resolvePlugin(plugin),
                            options,
                        ]),
                    );
                }}

                return plugins;
            }};
            const normalizeConfig = (config) => {{
                if (!config || typeof config !== 'object') {{
                    return config;
                }}

                return {{
                    ...config,
                    plugins: normalizePlugins(config.plugins),
                }};
            }};

            const config = mod.default ?? mod;
            export default typeof config === 'function'
                ? async (...args) => normalizeConfig(await config(...args))
                : normalizeConfig(config);
        "#,
        config_path_expr = config_path_expr,
    };

    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    let code = formatdoc! {
        r#"
            import path from 'node:path';

            const configPath = path.join(process.cwd(), {config_path});
            const mod = module.require(configPath);

            export default mod.default ?? mod;
        "#,
        config_path = serde_json::to_string(
            &config_path.context("Unable to get relative path to postcss config")?
        )
        .expect("a string should be serializable"),
    };

    Ok(Vc::upcast(VirtualSource::new(
        postcss_config_path.append("_.loader.mjs")?,
        AssetContent::file(FileContent::Content(File::from(code)).cell()),
    )))
}

#[turbo_tasks::function]
async fn postcss_executor(
    asset_context: Vc<Box<dyn AssetContext>>,
    project_path: FileSystemPath,
    config_source: PostCssConfigSource,
    additional_config_content: Option<RcStr>,
) -> Result<Vc<ProcessResult>> {
    let postcss_config_path = match &config_source {
        PostCssConfigSource::Inline(_) => project_path.join(".postcss.config.mjs")?,
        PostCssConfigSource::Path(path) => path.clone(),
    };
    let config_asset = asset_context
        .process(
            config_loader_source(project_path.clone(), config_source),
            ReferenceType::Entry(EntryReferenceSubType::default()),
        )
        .module()
        .to_resolved()
        .await?;

    let config_asset = if let Some(additional_config_content) = additional_config_content {
        let additional_config_asset = asset_context
            .process(
                config_loader_source(
                    project_path.clone(),
                    PostCssConfigSource::Inline(additional_config_content),
                ),
                ReferenceType::Entry(EntryReferenceSubType::default()),
            )
            .module()
            .to_resolved()
            .await?;
        let code = r#"
            import config from 'CONFIG';
            import additionalConfig from 'ADDITIONAL_CONFIG';

            const resolveConfig = async (value, args) =>
                typeof value === 'function' ? await value(...args) : value;
            const pluginsToArray = (plugins) => {
                if (Array.isArray(plugins)) {
                    return plugins;
                }

                if (plugins && typeof plugins === 'object') {
                    return Object.entries(plugins).filter(([, options]) => options);
                }

                return [];
            };

            export default async (...args) => {
                const resolvedConfig = await resolveConfig(config, args);
                const resolvedAdditionalConfig = await resolveConfig(additionalConfig, args);

                if (
                    typeof resolvedConfig === 'undefined' ||
                    typeof resolvedAdditionalConfig === 'undefined'
                ) {
                    return undefined;
                }

                return {
                    plugins: [
                        ...pluginsToArray(resolvedConfig.plugins),
                        ...pluginsToArray(resolvedAdditionalConfig.plugins),
                    ],
                };
            };
        "#;

        asset_context
            .process(
                Vc::upcast(VirtualSource::new(
                    project_path.join(".postcss.merged.config.mjs")?,
                    AssetContent::file(FileContent::Content(File::from(code)).cell()),
                )),
                ReferenceType::Internal(ResolvedVc::cell(
                    [
                        (rcstr!("CONFIG"), config_asset),
                        (rcstr!("ADDITIONAL_CONFIG"), additional_config_asset),
                    ]
                    .into(),
                )),
            )
            .module()
            .to_resolved()
            .await?
    } else {
        config_asset
    };

    let path = embed_file_path(rcstr!("transforms/postcss.ts"))
        .owned()
        .await?;

    Ok(asset_context.process(
        Vc::upcast(FileSource::new_with_query(
            path,
            turbofmt!("?config={postcss_config_path}").await?,
        )),
        ReferenceType::Internal(ResolvedVc::cell([(rcstr!("CONFIG"), config_asset)].into())),
    ))
}

async fn find_config_in_location(
    project_path: FileSystemPath,
    location: PostCssConfigLocation,
    source: Vc<Box<dyn Source>>,
) -> Result<Option<FileSystemPath>> {
    // Build an ordered list of directories to search based on the location strategy.
    let search_paths = match location {
        // Only check project root (used for foreign/node_modules code).
        PostCssConfigLocation::ProjectPath => {
            vec![project_path]
        }
        // Check project root first, fall back to the CSS file's directory.
        PostCssConfigLocation::ProjectPathOrLocalPath => {
            vec![project_path, source.ident().await?.path.parent()]
        }
        // Check the CSS file's directory first, fall back to the project root.
        PostCssConfigLocation::LocalPathOrProjectPath => {
            vec![source.ident().await?.path.parent(), project_path]
        }
    };

    for path in search_paths {
        if let FindContextFileResult::Found(config_path, _) =
            &*find_context_file_or_package_key(path, postcss_configs(), rcstr!("postcss")).await?
        {
            return Ok(Some(config_path.clone()));
        }
    }

    Ok(None)
}

#[turbo_tasks::value_impl]
impl GenerateSourceMap for PostCssTransformedAsset {
    #[turbo_tasks::function]
    async fn generate_source_map(self: Vc<Self>, _ty: SourceMapType) -> Result<Vc<FileContent>> {
        Ok(*self.process().await?.source_map)
    }
}

#[turbo_tasks::value_impl]
impl PostCssTransformedAsset {
    #[turbo_tasks::function]
    async fn process(&self) -> Result<Vc<ProcessPostCssResult>> {
        let original_source_map = if let Some(generator) =
            ResolvedVc::try_sidecast::<Box<dyn GenerateSourceMap>>(self.source)
        {
            generator
                .generate_source_map(SourceMapType::Full)
                .to_resolved()
                .await?
        } else {
            FileContent::NotFound.resolved_cell()
        };
        let ExecutionContext {
            project_path,
            chunking_context,
            env,
            node_backend,
        } = &*self.execution_context.await?;

        // For this postcss transform, there is no guarantee that looking up for the
        // source path will arrives specific project config for the postcss.
        // i.e, this is possible
        // - root
        //  - node_modules
        //     - somepkg/(some.module.css, postcss.config.js) // this could be symlinked local, or
        //       actual remote pkg or anything
        //  - packages // root of workspace pkgs
        //     - pkg1/(postcss.config.js) // The actual config we're looking for
        //
        // The search order depends on the configured location strategy.
        let evaluate_context = self.evaluate_context;
        let source_map = self.source_map;

        let config_path =
            find_config_in_location(project_path.clone(), self.config_location, *self.source)
                .await?;
        let (config_source, additional_config_content, additional_invalidation) =
            match (config_path, self.config_content.as_ref()) {
                (Some(config_path), config_content) => (
                    PostCssConfigSource::Path(config_path.clone()),
                    config_content.cloned(),
                    config_changed(*self.config_tracing_context, config_path)
                        .to_resolved()
                        .await?,
                ),
                (None, Some(config_content)) => (
                    PostCssConfigSource::Inline(config_content.clone()),
                    None,
                    Completion::immutable().to_resolved().await?,
                ),
                (None, None) => {
                    return Ok(ProcessPostCssResult {
                        content: self.source.content().to_resolved().await?,
                        source_map: original_source_map,
                        emitted_files: Vec::new(),
                    }
                    .cell());
                }
            };

        let input_source_map = match &*original_source_map.await? {
            FileContent::Content(file) => serde_json::from_str(&file.content().to_str()?)?,
            FileContent::NotFound => serde_json::Value::Null,
        };

        let postcss_executor = postcss_executor(
            *evaluate_context,
            project_path.clone(),
            config_source,
            additional_config_content,
        )
        .module();

        let entries =
            get_evaluate_entries(postcss_executor, *evaluate_context, **node_backend, None)
                .to_resolved()
                .await?;

        let module_graph = ModuleGraph::from_graphs(
            vec![SingleModuleGraph::new_with_entries(
                entries.graph_entries().to_resolved().await?,
                ModuleGraphOptions::default(),
            )],
            None,
        )
        .connect()
        .to_resolved()
        .await?;

        let source_ident = self.source.ident().await?;
        // Prefer an absolute filesystem path for PostCSS `from`/`to`.
        // Some plugins resolve dependencies relative to these fields, and on
        // Windows a cwd-relative path can be joined against the wrong base when
        // the project path and root path differ.
        let css_path = EvaluateArg::AbsolutePath(source_ident.path.clone());

        let config_value = evaluate_webpack_loader(WebpackLoaderContext {
            entries,
            cwd: project_path.clone(),
            env: *env,
            node_backend: *node_backend,
            context_source_for_issue: self.source,
            chunking_context: *chunking_context,
            evaluate_context: self.evaluate_context,
            build_dependency_context: self.config_tracing_context,
            module_graph,
            resolve_options_context: None,
            asset_context: self.asset_context,
            args: vec![
                EvaluateArg::SourceContent {
                    source: self.source,
                    encoding: SourceContentEncoding::Text,
                },
                css_path,
                EvaluateArg::Vc(ResolvedVc::cell(source_map.into())),
                EvaluateArg::Vc(ResolvedVc::cell(input_source_map)),
            ],
            additional_invalidation,
            loader_names: vec![turbo_rcstr::rcstr!("postcss")],
        })
        .await?;

        let Some(val) = &config_value.result else {
            // An error happened, which has already been converted into an issue.
            return Ok(ProcessPostCssResult {
                content: AssetContent::File(FileContent::NotFound.resolved_cell()).resolved_cell(),
                source_map: FileContent::NotFound.resolved_cell(),
                emitted_files: Vec::new(),
            }
            .cell());
        };
        let processed_css: PostCssProcessingResult = parse_json_with_source_context(val)
            .context("Unable to deserializate response from PostCSS transform operation")?;

        let source_map = processed_css.map.map(Rope::from);
        let source_map =
            resolve_source_map_sources(source_map.as_ref(), &source_ident.path).await?;
        let source_map = match source_map {
            Some(map) => FileContent::Content(File::from(map)).resolved_cell(),
            None => FileContent::NotFound.resolved_cell(),
        };
        let file = File::from(processed_css.css);
        let emitted_files =
            loader_emitted_assets_to_files(processed_css.assets, &self.source.ident().await?.path)?;
        let content =
            AssetContent::File(FileContent::Content(file).resolved_cell()).resolved_cell();
        Ok(ProcessPostCssResult {
            content,
            source_map,
            emitted_files,
        }
        .cell())
    }
}
