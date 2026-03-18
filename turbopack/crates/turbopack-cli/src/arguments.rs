use std::{
    net::IpAddr,
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::anyhow;
use bincode::{Decode, Encode};
use clap::{Args, Parser, ValueEnum};
use turbo_rcstr::RcStr;
use turbo_tasks::{NonLocalValue, TaskInput, trace::TraceRawVcs};
use turbopack_core::issue::IssueSeverity;

/// A parsed `--swc-plugin` argument: path to a `.wasm` file plus optional JSON config.
#[derive(Debug, Clone)]
pub struct SwcPluginArg {
    pub path: PathBuf,
    pub config: serde_json::Value,
}

/// Turbo-tasks-compatible representation of SWC plugin configs for threading through
/// `#[turbo_tasks::function]` boundaries.
#[derive(
    Clone, Debug, TaskInput, Hash, PartialEq, Eq, NonLocalValue, TraceRawVcs, Encode, Decode,
)]
pub struct SwcPluginConfig {
    /// Absolute path to the `.wasm` plugin file.
    pub path: RcStr,
    /// JSON-serialized plugin configuration.
    pub config: RcStr,
}

impl SwcPluginArg {
    /// Convert to a turbo-tasks-compatible config, resolving the path to absolute.
    pub fn to_config(&self) -> Result<SwcPluginConfig, std::io::Error> {
        let abs_path = if self.path.is_absolute() {
            self.path.clone()
        } else {
            std::env::current_dir()?.join(&self.path)
        };
        Ok(SwcPluginConfig {
            path: abs_path.to_string_lossy().into(),
            config: self.config.to_string().into(),
        })
    }
}

/// A parsed `--webpack-loader` argument: glob pattern, loader name, optional module type, and
/// optional JSON config.
#[derive(Debug, Clone)]
pub struct WebpackLoaderArg {
    pub glob: String,
    pub module_type: Option<String>,
    pub loader: String,
    pub options: serde_json::Map<String, serde_json::Value>,
}

/// Turbo-tasks-compatible representation of webpack loader configs.
///
/// The `options` field is a JSON-serialized `serde_json::Map` that was already validated during
/// argument parsing. The round-trip through RcStr is required because `serde_json::Map` does not
/// implement the turbo-tasks traits needed to cross `#[turbo_tasks::function]` boundaries.
#[derive(
    Clone, Debug, TaskInput, Hash, PartialEq, Eq, NonLocalValue, TraceRawVcs, Encode, Decode,
)]
pub struct WebpackLoaderConfig {
    /// Glob pattern to match files (e.g. `*.svg`, `**/*.css`).
    pub glob: RcStr,
    /// Optional module type (e.g. `ecmascript`, `css`). Tells turbopack how to treat the
    /// loader output without renaming the file, preserving the original module identity for HMR.
    pub module_type: Option<RcStr>,
    /// Loader package name (e.g. `@svgr/webpack`, `sass-loader`).
    pub loader: RcStr,
    /// JSON-serialized loader options (always a valid JSON object).
    pub options: RcStr,
}

impl WebpackLoaderArg {
    pub fn to_config(&self) -> Result<WebpackLoaderConfig, std::io::Error> {
        // Resolve relative loader paths to absolute so they work in turbopack's
        // evaluation context (which runs from a different directory).
        let loader: RcStr = if self.loader.starts_with('.') {
            let abs = std::env::current_dir()?.join(&self.loader);
            abs.to_string_lossy().into()
        } else {
            self.loader.as_str().into()
        };
        Ok(WebpackLoaderConfig {
            glob: self.glob.as_str().into(),
            module_type: self.module_type.as_deref().map(Into::into),
            loader,
            options: serde_json::to_string(&self.options)
                .unwrap_or_default()
                .into(),
        })
    }
}

/// Parse a `--webpack-loader` value into a [`WebpackLoaderArg`].
///
/// Formats:
/// - `<glob>:<loader>` — e.g. `*.css:css-loader`
/// - `<glob>=<type>:<loader>` — e.g. `*.vue=ecmascript:vue-loader` (treat output as ecmascript)
/// - `<glob>:<loader>:<json-config>` — e.g. `*.css:css-loader:{"modules":true}`
/// - `<glob>=<type>:<loader>:<json-config>` — all combined
///
/// Valid types: ecmascript, typescript, css, css-module, json, asset, wasm, raw, node, bytes
fn parse_webpack_loader(s: &str) -> Result<WebpackLoaderArg, String> {
    // Split on first ':' to get glob[=type] portion
    let (glob_part, rest) = s.split_once(':').ok_or_else(|| {
        "expected format: <glob>:<loader> or <glob>=<type>:<loader>".to_string()
    })?;

    if glob_part.is_empty() {
        return Err("glob pattern cannot be empty".to_string());
    }

    // Check for '=' to extract optional module_type
    let (glob, module_type) = match glob_part.split_once('=') {
        Some((g, t)) => {
            if g.is_empty() {
                return Err("glob pattern cannot be empty".to_string());
            }
            if t.is_empty() {
                return Err("module type cannot be empty".to_string());
            }
            (g, Some(t.to_string()))
        }
        None => (glob_part, None),
    };

    // Split rest on ':{' to separate loader name from optional JSON config
    let (loader, options) = match rest.find(":{") {
        Some(pos) => {
            let (l, c) = rest.split_at(pos);
            let json: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&c[1..])
                .map_err(|e| format!("invalid loader config JSON: {e}"))?;
            (l, json)
        }
        None => (rest, Default::default()),
    };

    if loader.is_empty() {
        return Err("loader name cannot be empty".to_string());
    }

    Ok(WebpackLoaderArg {
        glob: glob.to_string(),
        module_type,
        loader: loader.to_string(),
        options,
    })
}

/// Parse `<path>` or `<path>:<json>` into an [`SwcPluginArg`].
fn parse_swc_plugin(s: &str) -> Result<SwcPluginArg, String> {
    // Find the first ':' that is followed by '{' (to avoid splitting on Windows drive letters
    // like C:\...)
    let (path_str, config) = match s.find(":{") {
        Some(pos) => {
            let (p, c) = s.split_at(pos);
            let json: serde_json::Value = serde_json::from_str(&c[1..])
                .map_err(|e| format!("invalid plugin config JSON: {e}"))?;
            (p, json)
        }
        None => (s, serde_json::Value::Object(Default::default())),
    };

    let path = PathBuf::from(path_str);
    if !path_str.ends_with(".wasm") {
        return Err(format!(
            "SWC plugin path must end with .wasm, got: {path_str}"
        ));
    }

    Ok(SwcPluginArg { path, config })
}

#[derive(Debug, Parser)]
#[clap(author, version, about, long_about = None)]
pub enum Arguments {
    Build(BuildArguments),
    Dev(DevArguments),
}

impl Arguments {
    /// The directory of the application. see [CommonArguments]::dir
    pub fn dir(&self) -> Option<&Path> {
        match self {
            Arguments::Build(args) => args.common.dir.as_deref(),
            Arguments::Dev(args) => args.common.dir.as_deref(),
        }
    }

    /// The number of worker threads to use. see [CommonArguments]::worker_threads
    pub fn worker_threads(&self) -> Option<usize> {
        match self {
            Arguments::Build(args) => args.common.worker_threads,
            Arguments::Dev(args) => args.common.worker_threads,
        }
    }

    /// SWC WASM plugins to apply. see [CommonArguments]::swc_plugins
    pub fn swc_plugins(&self) -> &[SwcPluginArg] {
        match self {
            Arguments::Build(args) => &args.common.swc_plugins,
            Arguments::Dev(args) => &args.common.swc_plugins,
        }
    }

    /// Webpack loaders to apply. see [CommonArguments]::webpack_loaders
    pub fn webpack_loaders(&self) -> &[WebpackLoaderArg] {
        match self {
            Arguments::Build(args) => &args.common.webpack_loaders,
            Arguments::Dev(args) => &args.common.webpack_loaders,
        }
    }
}

#[derive(
    Copy,
    Clone,
    Debug,
    ValueEnum,
    PartialEq,
    Eq,
    Hash,
    TaskInput,
    NonLocalValue,
    TraceRawVcs,
    Encode,
    Decode,
)]
pub enum Target {
    Browser,
    Node,
}

#[derive(Debug, Args, Clone)]
pub struct CommonArguments {
    /// The entrypoints of the project. Resolved relative to the project's
    /// directory (`--dir`).
    #[clap(value_parser)]
    pub entries: Option<Vec<String>>,

    /// The directory of the application.
    /// If no directory is provided, the current directory will be used.
    #[clap(short, long, value_parser)]
    pub dir: Option<PathBuf>,

    /// The root directory of the project. Nothing outside of this directory can
    /// be accessed. e. g. the monorepo root.
    /// If no directory is provided, `dir` will be used.
    #[clap(long, value_parser)]
    pub root: Option<PathBuf>,

    /// Filter by issue severity.
    #[clap(short, long)]
    pub log_level: Option<IssueSeverityCliOption>,

    /// Show all log messages without limit.
    #[clap(long)]
    pub show_all: bool,

    /// Expand the log details.
    #[clap(long)]
    pub log_detail: bool,

    /// Whether to enable full task stats recording in Turbo Engine.
    #[clap(long)]
    pub full_stats: bool,

    /// Whether to build for the `browser` or `node`
    #[clap(long)]
    pub target: Option<Target>,

    /// Number of worker threads to use for parallel processing
    #[clap(long)]
    pub worker_threads: Option<usize>,

    /// SWC WASM transform plugin. Can be specified multiple times.
    /// Format: <path-to-plugin.wasm> or <path-to-plugin.wasm>:<json-config>
    /// Example: --swc-plugin ./my-plugin.wasm --swc-plugin ./other.wasm:'{"key":"value"}'
    #[clap(long = "swc-plugin", value_parser = parse_swc_plugin, num_args = 1)]
    pub swc_plugins: Vec<SwcPluginArg>,

    /// Webpack loader to apply to matching files. Can be specified multiple times.
    /// Format: <glob>:<loader> or <glob>=<type>:<loader> or <glob>:<loader>:<json-config>
    /// Use =<type> to set the module type (e.g. *.vue=ecmascript:vue-loader).
    /// Valid types: ecmascript, typescript, css, css-module, json, asset, raw
    /// Example: --webpack-loader '*.vue=ecmascript:vue-loader' --webpack-loader
    /// '*.css:css-loader:{"modules":true}'
    #[clap(long = "webpack-loader", value_parser = parse_webpack_loader, num_args = 1)]
    pub webpack_loaders: Vec<WebpackLoaderArg>,
    // Enable experimental garbage collection with the provided memory limit in
    // MB.
    // #[clap(long)]
    // pub memory_limit: Option<usize>,
}

#[derive(Debug, Args)]
#[clap(author, version, about, long_about = None)]
pub struct DevArguments {
    #[clap(flatten)]
    pub common: CommonArguments,

    /// The port number on which to start the application
    /// Note: setting env PORT allows to configure port without explicit cli
    /// args. However, this is temporary measure to conform with existing
    /// next.js devserver and can be removed in the future.
    #[clap(short, long, value_parser, default_value_t = 3000, env = "PORT")]
    pub port: u16,

    /// Hostname on which to start the application
    #[clap(short = 'H', long, value_parser, default_value = "0.0.0.0")]
    pub hostname: IpAddr,

    /// Compile all, instead of only compiling referenced assets when their
    /// parent asset is requested
    #[clap(long)]
    pub eager_compile: bool,

    /// Don't open the browser automatically when the dev server has started.
    #[clap(long)]
    pub no_open: bool,

    // ==
    // = Inherited options from next-dev, need revisit later.
    // ==
    /// If port is not explicitly specified, use different port if it's already
    /// in use.
    #[clap(long)]
    pub allow_retry: bool,
}

#[derive(Debug, Args)]
#[clap(author, version, about, long_about = None)]
pub struct BuildArguments {
    #[clap(flatten)]
    pub common: CommonArguments,

    /// Don't generate sourcemaps.
    #[clap(long)]
    pub no_sourcemap: bool,

    /// Don't minify build output.
    #[clap(long)]
    pub no_minify: bool,

    /// Don't perform scope hoisting.
    #[clap(long)]
    pub no_scope_hoist: bool,

    /// Drop the `TurboTasks` object upon exit. By default we intentionally leak this memory, as
    /// we're about to exit the process anyways, but that can cause issues with valgrind or other
    /// leak detectors.
    #[clap(long, hide = true)]
    pub force_memory_cleanup: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct IssueSeverityCliOption(pub IssueSeverity);

impl ValueEnum for IssueSeverityCliOption {
    fn value_variants<'a>() -> &'a [Self] {
        const VARIANTS: [IssueSeverityCliOption; 8] = [
            IssueSeverityCliOption(IssueSeverity::Bug),
            IssueSeverityCliOption(IssueSeverity::Fatal),
            IssueSeverityCliOption(IssueSeverity::Error),
            IssueSeverityCliOption(IssueSeverity::Warning),
            IssueSeverityCliOption(IssueSeverity::Hint),
            IssueSeverityCliOption(IssueSeverity::Note),
            IssueSeverityCliOption(IssueSeverity::Suggestion),
            IssueSeverityCliOption(IssueSeverity::Info),
        ];
        &VARIANTS
    }

    fn to_possible_value<'a>(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.0.as_str()).help(self.0.as_help_str()))
    }
}

impl FromStr for IssueSeverityCliOption {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <IssueSeverityCliOption as clap::ValueEnum>::from_str(s, true).map_err(|s| anyhow!("{}", s))
    }
}
