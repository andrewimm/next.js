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

/// Parse `<path>` or `<path>:<json>` into an [`SwcPluginArg`].
fn parse_swc_plugin(s: &str) -> Result<SwcPluginArg, String> {
    // Find the first ':' that is followed by '{' (to avoid splitting on Windows drive letters
    // like C:\...)
    let (path_str, config) = match s.find(":{") {
        Some(pos) => {
            let (p, c) = s.split_at(pos);
            let json: serde_json::Value =
                serde_json::from_str(&c[1..]).map_err(|e| format!("invalid plugin config JSON: {e}"))?;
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
