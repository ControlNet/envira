use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "envira", version, about = "Install, update and track your Linux and macOS toolset", long_about = None)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Clone, Args)]
pub struct Global {
    /// Catalog file or directory to use instead of the embedded catalog (repeatable).
    #[arg(long, global = true, env = "ENVIRA_CATALOG", value_delimiter = ':')]
    pub catalog: Vec<PathBuf>,
    /// Ignore ~/.config/envira/catalog.d.
    #[arg(long, global = true)]
    pub no_overlay: bool,
    /// Use the catalog built into this envira, not the published one.
    #[arg(long, global = true, env = "ENVIRA_NO_REMOTE", value_parser = clap::builder::BoolishValueParser::new())]
    pub no_remote: bool,
    /// `user`: plan without sudo (user mode). `system`: use sudo, asking for its password up front. Default: sudo when available, and user mode offered when it asks for a password.
    #[arg(long, global = true, value_enum)]
    pub scope: Option<ScopeArg>,
    /// Stop and fail a step that runs longer than this many seconds.
    #[arg(
        long,
        global = true,
        env = "ENVIRA_STEP_TIMEOUT",
        value_name = "SECONDS"
    )]
    pub step_timeout: Option<u64>,
    /// Retries of a step that failed for a transient reason (network error, busy apt); default 2.
    #[arg(long, global = true, env = "ENVIRA_RETRIES", value_name = "N")]
    pub retries: Option<u32>,
    /// Items installed at the same time (default 4); 1 installs them one by one. Package
    /// managers, pipx, npm, builds and configs still take turns.
    #[arg(short, long, global = true, env = "ENVIRA_JOBS", value_name = "N", value_parser = clap::value_parser!(u16).range(1..))]
    pub jobs: Option<u16>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ScopeArg {
    User,
    System,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show the status of every catalog item.
    Status {
        #[arg(long)]
        json: bool,
        /// Check for newer versions (cached for 6 hours; uses the network).
        #[arg(long)]
        latest: bool,
        /// With --latest: ignore the cache.
        #[arg(long)]
        refresh: bool,
    },
    /// Install tools, configs or bundles with their dependencies; bundles named here are kept
    /// on this machine. Without arguments: whatever the kept bundles miss.
    Install {
        items: Vec<String>,
        /// Read bundles and items to install from a selection file (`envira export`).
        #[arg(long, value_name = "FILE", conflicts_with = "items")]
        from: Option<PathBuf>,
        /// Reinstall even when already present.
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        run: RunOpts,
    },
    /// Update outdated tools (all, or the given ids/bundles) in place.
    Update {
        items: Vec<String>,
        /// Only list what is outdated.
        #[arg(long)]
        check: bool,
        /// Ignore cached latest versions.
        #[arg(long, conflicts_with = "offline")]
        refresh: bool,
        /// Use cached latest versions only (no network).
        #[arg(long)]
        offline: bool,
        #[command(flatten)]
        run: RunOpts,
    },
    /// Record tools installed outside envira (adoptable) as managed, without reinstalling.
    Adopt {
        /// Tool ids or bundles; default: every adoptable tool.
        items: Vec<String>,
        /// Show what would be adopted.
        #[arg(long)]
        dry_run: bool,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Retry what failed or was blocked in the last run.
    Retry {
        #[command(flatten)]
        run: RunOpts,
    },
    /// Apply or revert configs.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Show what `install` (or `install <items>`) would do.
    Plan {
        items: Vec<String>,
        /// Print the plan as a shell script.
        #[arg(long)]
        script: bool,
        /// Print the plan as JSON.
        #[arg(long, conflicts_with = "script")]
        json: bool,
    },
    /// Regenerate the managed shell environment (~/.config/envira) and rc blocks.
    Env,
    /// Show the log of the last run (or of one item in it).
    Log {
        item: Option<String>,
        #[arg(long)]
        run: Option<String>,
        /// List the kept runs with their outcome counts.
        #[arg(long, conflicts_with_all = ["item", "run"])]
        list: bool,
        /// Print the run record (or the list of runs) as JSON.
        #[arg(long, conflicts_with = "item")]
        json: bool,
    },
    /// Why an item has its status: detect/check commands with their exit codes and output,
    /// the install route, recorded state and what installing it would run.
    Explain {
        item: String,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Machine facts, catalog layers, PATH and shell integration.
    Doctor {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
        /// Repair shell integration and adopt tools installed outside envira.
        #[arg(long)]
        fix: bool,
        /// With --fix: do not ask for confirmation.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Export the bundles and items managed on this machine.
    Export {
        /// File to write instead of stdout.
        file: Option<PathBuf>,
        /// Print JSON instead of TOML.
        #[arg(long)]
        json: bool,
    },
    /// Update envira itself, the way it was installed (release binary, pipx, uv, pip, cargo).
    SelfUpdate {
        /// Only say whether a newer release exists (exit 1 when there is one).
        #[arg(long, conflicts_with = "version")]
        check: bool,
        /// Install this release instead of the latest (also to go back to an older one).
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
        /// Accepted for older scripts; self-update does not ask.
        #[arg(short = 'y', long, hide = true)]
        yes: bool,
    },
    /// Catalog utilities.
    Catalog {
        #[command(subcommand)]
        cmd: CatalogCmd,
    },
    /// Idempotent file edits used by config actions.
    #[command(hide = true)]
    Fs {
        #[command(subcommand)]
        cmd: FsCmd,
    },
    /// Refresh apt's package lists unless they were refreshed within the last day.
    #[command(hide = true)]
    AptRefresh {
        /// Refresh when the last refresh is older than this.
        #[arg(long, value_name = "SECONDS")]
        max_age: Option<u64>,
    },
    /// Download a GitHub release asset and install binaries from it.
    #[command(hide = true)]
    FetchRelease {
        #[arg(long)]
        repo: String,
        /// Asset name globs, tried in order.
        #[arg(long = "asset", num_args = 1.., required = true)]
        assets: Vec<String>,
        #[arg(long = "bin", num_args = 1.., required = true)]
        bins: Vec<String>,
        #[arg(long)]
        to: PathBuf,
        #[arg(long)]
        tag: Option<String>,
        /// Command that copies the binaries into --to (`sudo -A` for system scope); the
        /// download runs as the caller.
        #[arg(long, default_value = "")]
        install_with: String,
    },
}

impl Command {
    /// Whether the command prints JSON (`--json`): errors are then JSON too.
    pub fn json(&self) -> bool {
        match self {
            Command::Status { json, .. }
            | Command::Adopt { json, .. }
            | Command::Plan { json, .. }
            | Command::Log { json, .. }
            | Command::Explain { json, .. }
            | Command::Doctor { json, .. }
            | Command::Export { json, .. } => *json,
            Command::Install { run, .. }
            | Command::Update { run, .. }
            | Command::Retry { run }
            | Command::Config {
                cmd: ConfigCmd::Apply { run, .. } | ConfigCmd::Revert { run, .. },
            } => run.json,
            Command::Catalog {
                cmd: CatalogCmd::Check { json } | CatalogCmd::Show { json },
            } => *json,
            Command::Catalog {
                cmd: CatalogCmd::Schema,
            }
            | Command::Env
            | Command::SelfUpdate { .. }
            | Command::Fs { .. }
            | Command::AptRefresh { .. }
            | Command::FetchRelease { .. } => false,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct RunOpts {
    /// Do not ask for confirmation.
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Print the plan and exit.
    #[arg(long)]
    pub dry_run: bool,
    /// Do not print step output.
    #[arg(short = 'q', long)]
    pub quiet: bool,
    /// Print the plan and the run's progress as JSON, one object per line. It never asks, so
    /// a run needs -y.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    Apply {
        #[arg(required = true)]
        items: Vec<String>,
        #[command(flatten)]
        run: RunOpts,
    },
    Revert {
        #[arg(required = true)]
        items: Vec<String>,
        /// Run nothing; drop envira's record of the changes it made, after they were undone by
        /// hand (changes by steps the catalog no longer has).
        #[arg(long)]
        forget: bool,
        #[command(flatten)]
        run: RunOpts,
    },
}

#[derive(Debug, Subcommand)]
pub enum CatalogCmd {
    /// Validate the merged catalog (exit 1 on errors).
    Check {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Print the JSON Schema of catalog files.
    Schema,
    /// Print the merged catalog as TOML.
    Show {
        /// Print it as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum FsCmd {
    /// Whole file with fixed content.
    Write {
        path: String,
        #[arg(long)]
        content: String,
        /// Octal mode, e.g. 644.
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        check: bool,
    },
    /// Marked block inside a file.
    Block {
        path: String,
        #[arg(long)]
        id: String,
        #[arg(long, default_value = "#")]
        comment: String,
        #[arg(long, required_unless_present = "remove")]
        content: Option<String>,
        #[arg(long)]
        remove: bool,
        #[arg(long)]
        check: bool,
    },
    /// Set a dotted key in a TOML file.
    TomlSet {
        file: String,
        key: String,
        value: String,
        #[arg(long)]
        check: bool,
    },
    /// Set a key in an INI section.
    IniSet {
        file: String,
        section: String,
        key: String,
        value: String,
        #[arg(long)]
        check: bool,
    },
    /// Set one whole line, found by a regex (inserted after `--after` or appended when absent).
    Line {
        file: String,
        #[arg(long = "match")]
        pattern: String,
        #[arg(long)]
        line: String,
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        check: bool,
    },
    /// Symbolic link.
    Link {
        target: String,
        link: String,
        #[arg(long)]
        check: bool,
    },
    /// Back up a file (or that it is absent) before a command changes it; `restore` puts it back.
    Keep { path: String },
    /// Undo envira's changes to a file (or one key).
    Restore {
        path: String,
        #[arg(long)]
        key: Option<String>,
    },
}
