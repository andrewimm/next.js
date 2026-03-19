use std::fmt;

use anyhow::{Context, Result};
use turbo_rcstr::{RcStr, rcstr};
use turbo_tasks::{ResolvedVc, Vc};
use turbo_tasks_fs::{FileSystem, FileSystemPath};
use turbopack::{
    ModuleAssetContext,
    collect_module::CollectModuleType,
    module_options::{
        EcmascriptOptionsContext, JsxTransformOptions, LoaderRuleItem, ModuleOptionsContext,
        ModuleRule, ModuleRuleEffect, ModuleType, RuleCondition, TypescriptTransformOptions,
        WebpackLoaderBuiltinConditionSet, WebpackLoaderBuiltinConditionSetMatch,
        WebpackLoadersOptions,
    },
};
use turbopack_browser::react_refresh::assert_can_resolve_react_refresh;
use turbopack_core::{
    chunk::SourceMapsType,
    compile_time_defines,
    compile_time_info::{CompileTimeDefines, CompileTimeInfo},
    condition::ContextCondition,
    context::AssetContext,
    environment::{BrowserEnvironment, Environment, ExecutionEnvironment},
    free_var_references,
    ident::Layer,
    loader::WebpackLoaderItem,
    reference_type::ReferenceTypeCondition,
    resolve::{
        ExternalTraced, ExternalType,
        options::{ImportMap, ImportMapping},
    },
};
use turbopack_ecmascript::{EcmascriptInputTransform, TreeShakingMode};
use turbopack_ecmascript_plugins::transform::swc_ecma_transform_plugins::{
    SwcEcmaTransformPluginsTransformer, SwcPluginModule,
};
use turbopack_node::{
    execution_context::ExecutionContext, transforms::postcss::PostCssTransformOptions,
};
use turbopack_resolve::resolve_options_context::ResolveOptionsContext;

use crate::arguments::{SwcPluginConfig, WebpackLoaderConfig};

/// A no-op condition set for the standalone CLI (no framework-specific conditions).
#[turbo_tasks::value]
struct CliWebpackLoaderBuiltinConditionSet;

#[turbo_tasks::value_impl]
impl WebpackLoaderBuiltinConditionSet for CliWebpackLoaderBuiltinConditionSet {
    fn match_condition(&self, _condition: &str) -> WebpackLoaderBuiltinConditionSetMatch {
        WebpackLoaderBuiltinConditionSetMatch::Invalid
    }
}

#[turbo_tasks::value(shared)]
pub enum NodeEnv {
    Development,
    Production,
}

impl fmt::Display for NodeEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeEnv::Development => f.write_str("development"),
            NodeEnv::Production => f.write_str("production"),
        }
    }
}

fn foreign_code_context_condition() -> ContextCondition {
    ContextCondition::InNodeModules
}

#[turbo_tasks::function]
pub async fn get_client_import_map(project_path: FileSystemPath) -> Result<Vc<ImportMap>> {
    let mut import_map = ImportMap::empty();

    import_map.insert_singleton_alias(rcstr!("@swc/helpers"), project_path.clone());
    import_map.insert_singleton_alias(rcstr!("styled-jsx"), project_path.clone());
    import_map.insert_singleton_alias(rcstr!("react"), project_path.clone());
    import_map.insert_singleton_alias(rcstr!("react-dom"), project_path.clone());

    import_map.insert_wildcard_alias(
        rcstr!("@vercel/turbopack-ecmascript-runtime/"),
        ImportMapping::PrimaryAlternative(
            rcstr!("./*"),
            Some(
                turbopack_ecmascript_runtime::embed_fs()
                    .root()
                    .owned()
                    .await?,
            ),
        )
        .resolved_cell(),
    );

    Ok(import_map.cell())
}

#[turbo_tasks::function]
pub async fn get_client_resolve_options_context(
    project_path: FileSystemPath,
    node_env: Vc<NodeEnv>,
) -> Result<Vc<ResolveOptionsContext>> {
    let next_client_import_map = get_client_import_map(project_path.clone())
        .to_resolved()
        .await?;
    let module_options_context = ResolveOptionsContext {
        enable_node_modules: Some(project_path.root().owned().await?),
        custom_conditions: vec![node_env.await?.to_string().into(), rcstr!("browser")],
        import_map: Some(next_client_import_map),
        browser: true,
        module: true,
        ..Default::default()
    };
    Ok(ResolveOptionsContext {
        enable_typescript: true,
        enable_react: true,
        rules: vec![(
            foreign_code_context_condition(),
            module_options_context.clone().resolved_cell(),
        )],
        ..module_options_context
    }
    .cell())
}

#[turbo_tasks::function]
async fn get_client_module_options_context(
    project_path: FileSystemPath,
    execution_context: ResolvedVc<ExecutionContext>,
    env: ResolvedVc<Environment>,
    node_env: Vc<NodeEnv>,
    source_maps_type: SourceMapsType,
    swc_plugins: Vec<SwcPluginConfig>,
    webpack_loaders: Vec<WebpackLoaderConfig>,
) -> Result<Vc<ModuleOptionsContext>> {
    let is_dev = matches!(*node_env.await?, NodeEnv::Development);
    let module_options_context = ModuleOptionsContext {
        environment: Some(env),
        execution_context: Some(execution_context),
        tree_shaking_mode: Some(TreeShakingMode::ReexportsOnly),
        keep_last_successful_parse: is_dev,
        module_rules: vec![ModuleRule::new(
            RuleCondition::ReferenceType(ReferenceTypeCondition::Collect),
            vec![ModuleRuleEffect::ModuleType(ModuleType::Custom(
                ResolvedVc::upcast(CollectModuleType::new().to_resolved().await?),
            ))],
        )],
        ..Default::default()
    };

    let resolve_options_context =
        get_client_resolve_options_context(project_path.clone(), node_env);

    let enable_react_refresh = is_dev
        && assert_can_resolve_react_refresh(project_path.clone(), resolve_options_context)
            .await?
            .is_found();

    let enable_jsx = Some(
        JsxTransformOptions {
            react_refresh: enable_react_refresh,
            ..Default::default()
        }
        .resolved_cell(),
    );

    // Start with the collect module rule from the base context, then add
    // any SWC plugin rules. The collect rule must be preserved because the
    // second ModuleOptionsContext below overrides module_rules.
    let mut module_rules = vec![ModuleRule::new(
        RuleCondition::ReferenceType(ReferenceTypeCondition::Collect),
        vec![ModuleRuleEffect::ModuleType(ModuleType::Custom(
            ResolvedVc::upcast(CollectModuleType::new().to_resolved().await?),
        ))],
    )];
    if !swc_plugins.is_empty() {
        let rule = build_swc_plugin_rule(&swc_plugins).await?;
        module_rules.push(rule);
    }

    let enable_webpack_loaders = if !webpack_loaders.is_empty() {
        Some(
            build_webpack_loaders_options(&webpack_loaders)
                .await?
                .resolved_cell(),
        )
    } else {
        None
    };

    let module_options_context = ModuleOptionsContext {
        ecmascript: EcmascriptOptionsContext {
            enable_jsx,
            enable_typescript_transform: Some(
                TypescriptTransformOptions::default().resolved_cell(),
            ),
            source_maps: source_maps_type,
            ..module_options_context.ecmascript.clone()
        },
        enable_postcss_transform: Some(PostCssTransformOptions::default().resolved_cell()),
        enable_webpack_loaders,
        module_rules,
        rules: vec![(
            foreign_code_context_condition(),
            module_options_context.clone().resolved_cell(),
        )],
        ..module_options_context
    }
    .cell();

    Ok(module_options_context)
}

/// Load SWC WASM plugins from disk and build a [`ModuleRule`] that applies them
/// to all JS/TS files.
async fn build_swc_plugin_rule(plugins: &[SwcPluginConfig]) -> Result<ModuleRule> {
    let mut plugin_modules = Vec::with_capacity(plugins.len());
    for plugin in plugins {
        let wasm_bytes = tokio::fs::read(plugin.path.as_str())
            .await
            .with_context(|| format!("Failed to read SWC plugin: {}", plugin.path))?;
        let config: serde_json::Value = serde_json::from_str(plugin.config.as_str())
            .with_context(|| format!("Failed to parse plugin config for: {}", plugin.path))?;
        let module = SwcPluginModule::new(plugin.path.clone(), wasm_bytes).resolved_cell();
        plugin_modules.push((module, config));
    }

    let transformer = EcmascriptInputTransform::Plugin(ResolvedVc::cell(Box::new(
        SwcEcmaTransformPluginsTransformer::new(plugin_modules),
    )
        as Box<dyn turbopack_ecmascript::CustomTransformer + Send + Sync>));

    // Match JS/TS files (not URL references)
    let condition = RuleCondition::all(vec![
        RuleCondition::not(RuleCondition::ReferenceType(ReferenceTypeCondition::Url(
            None,
        ))),
        RuleCondition::any(vec![
            RuleCondition::ResourcePathEndsWith(".js".to_string()),
            RuleCondition::ResourcePathEndsWith(".jsx".to_string()),
            RuleCondition::ResourcePathEndsWith(".mjs".to_string()),
            RuleCondition::ResourcePathEndsWith(".cjs".to_string()),
            RuleCondition::All(vec![
                RuleCondition::ResourcePathEndsWith(".ts".to_string()),
                RuleCondition::Not(Box::new(RuleCondition::ResourcePathEndsWith(
                    ".d.ts".to_string(),
                ))),
            ]),
            RuleCondition::ResourcePathEndsWith(".tsx".to_string()),
            RuleCondition::ResourcePathEndsWith(".mts".to_string()),
            RuleCondition::ResourcePathEndsWith(".cts".to_string()),
        ]),
    ]);

    Ok(ModuleRule::new(
        condition,
        vec![ModuleRuleEffect::ExtendEcmascriptTransforms {
            preprocess: ResolvedVc::cell(vec![]),
            main: ResolvedVc::cell(vec![transformer]),
            postprocess: ResolvedVc::cell(vec![]),
        }],
    ))
}

/// Build [`WebpackLoadersOptions`] from CLI loader configs, grouping loaders by glob pattern.
async fn build_webpack_loaders_options(
    loaders: &[WebpackLoaderConfig],
) -> Result<WebpackLoadersOptions> {
    // Group loaders by glob pattern, preserving order within each glob.
    // module_type is per-rule (not per-loader), so we take the first one specified for each glob.
    let mut rules: Vec<(RcStr, Option<RcStr>, Vec<WebpackLoaderItem>)> = Vec::new();
    for loader in loaders {
        // Safe to expect: the JSON was validated during CLI argument parsing.
        let options: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(loader.options.as_str())
                .expect("loader options were validated at parse time");
        let item = WebpackLoaderItem {
            loader: loader.loader.clone(),
            options,
        };
        // Append to existing group or create a new one.
        if let Some(entry) = rules.iter_mut().find(|(g, _, _)| *g == loader.glob) {
            // Use the first module_type specified for this glob.
            if entry.1.is_none() {
                entry.1.clone_from(&loader.module_type);
            }
            entry.2.push(item);
        } else {
            rules.push((loader.glob.clone(), loader.module_type.clone(), vec![item]));
        }
    }

    let webpack_rules: Vec<(RcStr, LoaderRuleItem)> = rules
        .into_iter()
        .map(|(glob, module_type, items)| {
            (
                glob,
                LoaderRuleItem {
                    loaders: ResolvedVc::cell(items),
                    rename_as: None,
                    condition: None,
                    module_type,
                },
            )
        })
        .collect();

    // Mark loader-runner as an external CommonJS require so it uses native Node.js
    // require() at runtime. This is critical because loader-runner internally uses
    // dynamic require(loader.path) which turbopack can't statically analyze.
    // Next.js does the same thing, pointing to its bundled copy.
    let loader_runner_package = ImportMapping::External(
        Some(rcstr!("loader-runner")),
        ExternalType::CommonJs,
        ExternalTraced::Untraced,
    )
    .resolved_cell();

    Ok(WebpackLoadersOptions {
        rules: ResolvedVc::cell(webpack_rules),
        builtin_conditions: Vc::upcast::<Box<dyn WebpackLoaderBuiltinConditionSet>>(
            CliWebpackLoaderBuiltinConditionSet.cell(),
        )
        .to_resolved()
        .await?,
        loader_runner_package: Some(loader_runner_package),
    })
}

#[turbo_tasks::function]
pub fn get_client_asset_context(
    project_path: FileSystemPath,
    execution_context: Vc<ExecutionContext>,
    compile_time_info: Vc<CompileTimeInfo>,
    node_env: Vc<NodeEnv>,
    source_maps_type: SourceMapsType,
    swc_plugins: Vec<SwcPluginConfig>,
    webpack_loaders: Vec<WebpackLoaderConfig>,
) -> Vc<Box<dyn AssetContext>> {
    let resolve_options_context =
        get_client_resolve_options_context(project_path.clone(), node_env);
    let module_options_context = get_client_module_options_context(
        project_path,
        execution_context,
        compile_time_info.environment(),
        node_env,
        source_maps_type,
        swc_plugins,
        webpack_loaders,
    );

    let asset_context: Vc<Box<dyn AssetContext>> = Vc::upcast(ModuleAssetContext::new(
        Default::default(),
        compile_time_info,
        module_options_context,
        resolve_options_context,
        Layer::new_with_user_friendly_name(rcstr!("client"), rcstr!("Pages Router Client")),
    ));

    asset_context
}

fn client_defines(node_env: &NodeEnv) -> CompileTimeDefines {
    compile_time_defines!(
        process.turbopack = true,
        process.env.TURBOPACK = "1",
        process.env.NODE_ENV = node_env.to_string()
    )
}

#[turbo_tasks::function]
pub async fn get_client_compile_time_info(
    browserslist_query: RcStr,
    node_env: Vc<NodeEnv>,
    hot_module_replacement_enabled: bool,
) -> Result<Vc<CompileTimeInfo>> {
    let node_env = node_env.await?;
    CompileTimeInfo::builder(
        Environment::new(ExecutionEnvironment::Browser(
            BrowserEnvironment {
                dom: true,
                web_worker: false,
                service_worker: false,
                browserslist_query,
            }
            .resolved_cell(),
        ))
        .to_resolved()
        .await?,
    )
    .defines(client_defines(&node_env).resolved_cell())
    .free_var_references(
        free_var_references!(..client_defines(&node_env).into_iter()).resolved_cell(),
    )
    .hot_module_replacement_enabled(hot_module_replacement_enabled)
    .cell()
    .await
}
