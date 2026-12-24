//! CLI argument and subcommand definitions, split from `main.rs` as part of #183.
//!
//! Items are `pub(crate)` so the crate root can compose command dispatch.
//! Command and argument doc comments are part of the agent-facing help surface.

use std::{ffi::OsString, path::PathBuf};

use clap::{
    Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum, parser::ValueSource,
};
use prog_core::{ObligationDeclarer, VerificationStateRelationship};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Parser)]
#[command(
    name = "prog",
    version,
    about = "Agent-harness extension for bounded, cursor-backed tool results"
)]
pub(crate) struct Cli {
    #[arg(long, env = "PROG_DIR", default_value = "./.prog", global = true)]
    pub(crate) dir: PathBuf,

    /// External lenses.
    #[arg(long, env = "PROG_LENS_DIR", global = true)]
    pub(crate) lens_dir: Option<PathBuf>,

    #[arg(long, global = true)]
    pub(crate) pretty: bool,

    /// Hard byte limit for each JSON response.
    #[arg(long, global = true)]
    pub(crate) budget_bytes: Option<u64>,

    /// Approximate token limit, converted with bytes/4.
    #[arg(long, global = true)]
    pub(crate) budget_tokens: Option<u64>,

    // Repeated in every subcommand's help, so the text stays short. `compact`
    // keeps data, next moves, and every caveat; `full` is the JSON contract.
    /// `full` (default) or `compact`.
    #[arg(
        long,
        env = "PROG_FORMAT",
        global = true,
        value_enum,
        default_value_t = FormatArg::Full,
        hide_default_value = true,
        hide_possible_values = true
    )]
    pub(crate) format: FormatArg,

    #[command(subcommand)]
    pub(crate) command: Command,
}

impl Cli {
    /// Read the command line. A shim subcommand's `--dir` shares its name
    /// with the store option, which also has an environment variable and a
    /// default: neither says where shims go.
    pub(crate) fn from_command_line() -> std::result::Result<Self, clap::Error> {
        let mut matches = Self::command().try_get_matches()?;
        let typed = matches.value_source("dir") == Some(ValueSource::CommandLine);
        let mut cli = Self::from_arg_matches_mut(&mut matches)
            .map_err(|error| error.format(&mut Self::command()))?;
        if let Command::Shim { command } = &mut cli.command
            && !typed
        {
            match command {
                ShimCommand::Install(args) => args.dir = None,
                ShimCommand::Uninstall(args) | ShimCommand::List(args) => args.dir = None,
                ShimCommand::Env(args) => args.dir = None,
                ShimCommand::Exec(_) => {}
            }
        }
        Ok(cli)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum FormatArg {
    Full,
    Compact,
}

impl From<FormatArg> for prog_core::ResponseView {
    fn from(format: FormatArg) -> Self {
        match format {
            FormatArg::Full => Self::Full,
            FormatArg::Compact => Self::Compact,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Install and verify prog as an extension of the current agent harness.
    Harness {
        #[command(subcommand)]
        command: HarnessCommand,
    },
    /// Infer a source profile from an OpenAPI spec, JSON Schema, or CLI help text.
    Discover(DiscoverArgs),
    /// Register and manage reusable HTTP, CLI, and MCP source profiles.
    Source {
        #[command(subcommand)]
        command: SourceCommand,
    },
    /// Classify an exact argv vector as raw, progressive, passthrough, or unknown guidance.
    Route(RouteArgs),
    /// Show a source operation's arguments, effects, and safety gates before calling it.
    Hints(HintsArgs),
    /// Invoke a registered source operation and return a bounded envelope.
    Call(CallArgs),
    /// Capture a file or stdin artifact (JSON, SARIF, JUnit, diff, CSV, logs) as an observation.
    Observe(ObserveArgs),
    /// Run a local command and capture its output as a bounded envelope.
    Run(RunArgs),
    /// Run a first-party workflow that composes capture, a domain lens, and inspection.
    Recipe(RecipeArgs),
    /// Install a project-local agent skill and wrappers (legacy alias for harness install).
    Init(InitArgs),
    /// Replace a curl-managed prog binary with a verified release.
    Update(UpdateArgs),
    /// Report stored payload bytes, cache entries, and disclosure economics.
    Cost(CostArgs),
    /// List addressable JSON Pointer paths within a cursor's cached payload.
    Paths(PathsArgs),
    /// Filter, project, and page the records of a cached collection; each row keeps its JSON Pointer.
    Select(SelectArgs),
    /// Report which records of a cached collection prog has returned in this session.
    Coverage(CoverageArgs),
    /// Rank cached evidence against a goal, without contacting the source.
    Inspect(InspectArgs),
    /// Emit a compact, citable evidence block for one JSON Pointer path.
    Evidence(EvidenceArgs),
    /// Search a cursor's cached payload by text or bounded regex.
    Search(SearchArgs),
    /// Find structural evidence in a cursor by kind, such as error or test_failure.
    Find(FindArgs),
    /// Conservatively compare two observations; only proven absence counts as resolved.
    Delta(DeltaArgs),
    /// Summarize verification readiness and an optional observation delta.
    Status(StatusArgs),
    /// Summarize the latest run as a compact verdict compared with the previous identical run.
    Receipt(ReceiptArgs),
    /// Manage PATH shims that capture test and build runs without changing their output.
    Shim {
        #[command(subcommand)]
        command: ShimCommand,
    },
    /// Verify an externally executed mutation using an independent safe read-back.
    Verification {
        #[command(subcommand)]
        command: VerificationCommand,
    },
    /// Manage long-running MCP tasks that outlive a single call.
    McpTask {
        #[command(subcommand)]
        command: McpTaskCommand,
    },
    /// Record goals, notes, and verification obligations for an investigation.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Reveal a bounded slice of a cursor's cached payload at a JSON Pointer.
    Expand(ExpandArgs),
    /// Inspect, configure retention for, and purge the local observation store.
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },
    /// Print prog's own public contract schemas through the same envelope.
    Meta(MetaArgs),
}

#[derive(Debug, Subcommand)]
pub(crate) enum HarnessCommand {
    /// Install portable skills and detected host adapters into a project.
    Install(HarnessInstallArgs),
    /// Verify that the binary and selected project adapters are ready for an agent loop.
    Doctor(HarnessDoctorArgs),
    /// Handle one host hook event from stdin (used by the Claude Code plugin); never fails the host.
    Hook(HarnessHookArgs),
    /// Show or summarize the local log of hook decisions.
    Log(HarnessLogArgs),
    /// Launch Codex with prog's shims, a sandbox-writable store, and optionally the stop gate.
    Codex(CodexArgs),
}

#[derive(Debug, Args)]
pub(crate) struct CodexArgs {
    /// Enable the stop gate (`PROG_STOP_GATE=1`).
    #[arg(long)]
    pub(crate) stop_gate: bool,

    /// Skip the `allow_login_shell` and `writable_roots` overrides.
    #[arg(long)]
    pub(crate) keep_codex_config: bool,

    /// Arguments for `codex`, unchanged.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) args: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct HarnessLogArgs {
    /// Aggregate instead of listing entries: blocks per turn end, by rule, repeats, and what the agent did after a block.
    #[arg(long)]
    pub(crate) summary: bool,

    /// Only entries newer than this: `<N>d` or an RFC 3339 timestamp (default 30d).
    #[arg(long)]
    pub(crate) since: Option<String>,

    /// Project whose store holds the log (default: the current directory); `PROG_DIR` wins when set.
    #[arg(long, default_value = ".")]
    pub(crate) project: PathBuf,

    /// Read the logs of every per-project store instead of one project.
    #[arg(long)]
    pub(crate) all_projects: bool,
}

#[derive(Debug, Args)]
pub(crate) struct HarnessHookArgs {
    /// Host whose hook protocol is spoken on stdin/stdout: `claude-code` or `codex`.
    pub(crate) host: String,
}

#[derive(Debug, Args)]
pub(crate) struct HarnessInstallArgs {
    /// Install only these host adapters; repeat for more than one host.
    #[arg(long = "host", conflicts_with = "auto")]
    pub(crate) hosts: Vec<String>,

    /// Detect installed harnesses; this is also the default when --host is omitted.
    #[arg(long)]
    pub(crate) auto: bool,

    #[arg(long)]
    pub(crate) dry_run: bool,

    #[arg(long, default_value = ".")]
    pub(crate) root: PathBuf,

    /// Load additional integration-target JSON manifests from this directory.
    #[arg(long)]
    pub(crate) manifest_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct HarnessDoctorArgs {
    /// Check only these host adapters; repeat for more than one host.
    #[arg(long = "host")]
    pub(crate) hosts: Vec<String>,

    #[arg(long, default_value = ".")]
    pub(crate) root: PathBuf,

    /// Load additional integration-target JSON manifests from this directory.
    #[arg(long)]
    pub(crate) manifest_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct RouteArgs {
    /// Optional JSON RoutePolicy whose exact argv rules take precedence.
    #[arg(long)]
    pub(crate) policy: Option<PathBuf>,

    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, num_args = 1..)]
    pub(crate) command: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum McpTaskCommand {
    /// Start a long-running MCP task and return its task reference.
    Start(McpTaskStartArgs),
    /// Report a started task's current status.
    Get(McpTaskReferenceArgs),
    /// Retrieve a completed task's result as a bounded envelope.
    Result(McpTaskReferenceArgs),
    /// Request cancellation of a started task.
    Cancel(McpTaskReferenceArgs),
}

#[derive(Debug, Args)]
pub(crate) struct McpTaskStartArgs {
    pub(crate) source_id: String,
    pub(crate) operation: String,
    #[arg(long)]
    pub(crate) args: String,
    #[arg(long)]
    pub(crate) ttl_ms: Option<u64>,
    #[arg(long)]
    pub(crate) yes: bool,
    #[arg(long)]
    pub(crate) parent_observation: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct McpTaskReferenceArgs {
    pub(crate) source_id: String,
    pub(crate) task_id: String,
    #[arg(long)]
    pub(crate) parent_observation: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum SourceKind {
    Http,
    Cli,
    Mcp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum ImportFormat {
    Auto,
    Openapi,
    JsonSchema,
    CliHelp,
}

impl ImportFormat {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ImportFormat::Auto => "auto",
            ImportFormat::Openapi => "openapi",
            ImportFormat::JsonSchema => "json-schema",
            ImportFormat::CliHelp => "cli-help",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FrontmatterFlavor {
    Yaml,
    Mdc,
    None,
}

#[derive(Debug, Args)]
pub(crate) struct DiscoverArgs {
    pub(crate) source_id: String,

    #[arg(long)]
    pub(crate) kind: SourceKind,

    #[arg(long)]
    pub(crate) seed: String,

    #[arg(long = "import", value_enum)]
    pub(crate) import: Option<ImportFormat>,

    /// Command an import describes; `{name}` is an argument
    #[arg(long)]
    pub(crate) command_base: Option<String>,

    /// Server for an OpenAPI import, or URL a schema describes
    #[arg(long)]
    pub(crate) base_url: Option<String>,

    #[arg(long, default_value_t = 10)]
    pub(crate) max_schema_depth: usize,

    #[arg(long)]
    pub(crate) probe: bool,
}

#[derive(Debug, Subcommand)]
// The shared Add prefix is the stable public CLI grammar: source add-http,
// source add-cli, and source add-mcp. Renaming variants would change it.
#[allow(clippy::enum_variant_names)]
pub(crate) enum SourceCommand {
    /// Register an HTTP operation with explicit method, URL, auth, and effect policy.
    AddHttp(SourceAddHttpArgs),
    /// Register a local command as argv; never stored or run as a shell string.
    AddCli(SourceAddCliArgs),
    /// Register an MCP stdio server as argv and discover its advertised operations.
    AddMcp(SourceAddMcpArgs),
}

#[derive(Debug, Args)]
pub(crate) struct SourceAddHttpArgs {
    pub(crate) source_id: String,

    #[arg(long)]
    pub(crate) operation: String,

    #[arg(long)]
    pub(crate) url: String,

    #[arg(long, default_value = "GET")]
    pub(crate) method: String,

    #[arg(long)]
    pub(crate) probe: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SourceAddCliArgs {
    pub(crate) source_id: String,

    #[arg(long)]
    pub(crate) operation: String,

    #[arg(long)]
    pub(crate) read_only: bool,

    #[arg(long)]
    pub(crate) probe: bool,

    /// Apply a conservatively detected structured-output flag when one is
    /// known to be valid for this CLI invocation.
    #[arg(long)]
    pub(crate) prefer_json: bool,

    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, num_args = 1..)]
    pub(crate) command: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct SourceAddMcpArgs {
    pub(crate) source_id: String,

    /// MCP stdio server command and arguments. The argv is preserved exactly;
    /// no shell parses or rewrites it.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, num_args = 1..)]
    pub(crate) command: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct HintsArgs {
    pub(crate) source_id: String,
    pub(crate) operation: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct CallArgs {
    pub(crate) source_id: String,
    pub(crate) operation: String,

    #[arg(long)]
    pub(crate) args: String,

    #[arg(long)]
    pub(crate) view: Option<String>,

    #[arg(long)]
    pub(crate) lens: Option<String>,

    #[arg(long)]
    pub(crate) yes: bool,

    #[arg(long)]
    pub(crate) no_cache: bool,

    #[arg(long)]
    pub(crate) refresh: bool,

    /// Comparison family for successive observations.
    #[arg(long)]
    pub(crate) comparison_family: Option<String>,

    /// Declare a captured scope; repeat for collections.
    #[arg(long = "selection-scope")]
    pub(crate) selection_scopes: Vec<String>,

    /// Declare every supplied scope exhaustive.
    #[arg(long, requires = "selection_scopes")]
    pub(crate) selection_exhaustive: bool,

    /// Follow pagination links for read-only operations, prefetching up to N
    /// pages into the local cache under hard page/byte/time caps.
    #[arg(long, default_value_t = 1)]
    pub(crate) pages: usize,

    /// Next-page URL offered by an earlier paginated call
    #[arg(long, value_name = "URL")]
    pub(crate) page_url: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ObserveArgs {
    #[arg(long, conflicts_with = "stdin")]
    pub(crate) file: Option<PathBuf>,

    #[arg(long, conflicts_with = "file")]
    pub(crate) stdin: bool,

    /// Artifact byte cap (+1 overflow probe) [default: 16777216].
    #[arg(long, value_name = "BYTES")]
    pub(crate) max_input_bytes: Option<u64>,

    /// Acquisition deadline, including stdin EOF [default: 30000 ms].
    #[arg(long, value_name = "MS", value_parser = clap::value_parser!(u64).range(1..))]
    pub(crate) timeout_ms: Option<u64>,

    #[arg(long)]
    pub(crate) mime: Option<String>,

    #[arg(long)]
    pub(crate) name: Option<String>,

    #[arg(long)]
    pub(crate) lens: Option<String>,

    /// Comparison family for successive observations.
    #[arg(long)]
    pub(crate) comparison_family: Option<String>,

    /// Declare a captured scope; repeat for collections.
    #[arg(long = "selection-scope")]
    pub(crate) selection_scopes: Vec<String>,

    /// Declare every supplied scope exhaustive.
    #[arg(long, requires = "selection_scopes")]
    pub(crate) selection_exhaustive: bool,

    #[arg(long, default_value_t = 86_400, value_parser = clap::value_parser!(u64).range(..=prog_core::MAX_LIFETIME_SECONDS))]
    pub(crate) ttl_seconds: u64,

    /// Internal stable identity for generated artifacts whose temporary path
    /// must not make otherwise identical observations incomparable.
    #[arg(skip)]
    pub(crate) invocation_identity: Option<Value>,

    /// Internal: how the command that just generated this artifact ended.
    #[arg(skip)]
    pub(crate) generated_by: Option<Box<GeneratedBy>>,
}

/// The command behind a report `prog recipe` generated and observed itself.
#[derive(Debug, Clone)]
pub(crate) struct GeneratedBy {
    pub(crate) tool: prog_core::ReportTool,
    /// The fields of a run payload's `/command` that describe its outcome.
    pub(crate) command: Value,
    pub(crate) stdout: String,
    /// Where the command ran; test files in the report are relative to it.
    pub(crate) cwd: PathBuf,
}

#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// Kill the command after this many milliseconds; `0` disables prog's
    /// deadline so the calling harness's own timeout governs long test suites
    #[arg(long, default_value_t = 30_000)]
    pub(crate) timeout_ms: u64,

    #[arg(long, default_value_t = 1024 * 1024)]
    pub(crate) max_stdout_bytes: usize,

    #[arg(long, default_value_t = 1024 * 1024)]
    pub(crate) max_stderr_bytes: usize,

    #[arg(long, default_value_t = 86_400, value_parser = clap::value_parser!(u64).range(..=prog_core::MAX_LIFETIME_SECONDS))]
    pub(crate) ttl_seconds: u64,

    #[arg(long)]
    pub(crate) preserve_exit_code: bool,

    #[arg(long)]
    pub(crate) out: Option<PathBuf>,

    #[arg(long)]
    pub(crate) lens: Option<String>,

    /// Comparison family for successive observations.
    #[arg(long)]
    pub(crate) comparison_family: Option<String>,

    /// Declare a captured scope; repeat for collections.
    #[arg(long = "selection-scope")]
    pub(crate) selection_scopes: Vec<String>,

    /// Declare every supplied scope exhaustive.
    #[arg(long, requires = "selection_scopes")]
    pub(crate) selection_exhaustive: bool,

    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, num_args = 1..)]
    pub(crate) command: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum RecipeKind {
    CargoTest,
    Pytest,
    NpmTest,
    GoTest,
    Vitest,
    Playwright,
    BunTest,
    DenoTest,
    Ruff,
    Biome,
    Semgrep,
    GhIssues,
    DiffReview,
    LogsRootCause,
}

impl RecipeKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::CargoTest => "cargo-test",
            Self::Pytest => "pytest",
            Self::NpmTest => "npm-test",
            Self::GoTest => "go-test",
            Self::Vitest => "vitest",
            Self::Playwright => "playwright",
            Self::BunTest => "bun-test",
            Self::DenoTest => "deno-test",
            Self::Ruff => "ruff",
            Self::Biome => "biome",
            Self::Semgrep => "semgrep",
            Self::GhIssues => "gh-issues",
            Self::DiffReview => "diff-review",
            Self::LogsRootCause => "logs-root-cause",
        }
    }

    pub(crate) fn default_goal(self) -> &'static str {
        match self {
            Self::CargoTest
            | Self::Pytest
            | Self::NpmTest
            | Self::GoTest
            | Self::Vitest
            | Self::Playwright
            | Self::BunTest
            | Self::DenoTest => "find the first causal test failure",
            Self::Ruff | Self::Biome | Self::Semgrep => {
                "find the highest-severity static-analysis diagnostic"
            }
            Self::GhIssues => "triage the most important issue evidence",
            Self::DiffReview => "find risky changed hunks",
            Self::LogsRootCause => "find the root cause in the logs",
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct RecipeArgs {
    #[arg(value_enum)]
    pub(crate) recipe: RecipeKind,

    #[arg(long)]
    pub(crate) goal: Option<String>,

    #[arg(long)]
    pub(crate) file: Option<PathBuf>,

    /// Deadline per command/acquisition stage, in milliseconds.
    #[arg(long, value_name = "MS", default_value_t = 30_000, value_parser = clap::value_parser!(u64).range(1..))]
    pub(crate) timeout_ms: u64,

    /// Artifact byte cap for file/report recipes.
    #[arg(long, value_name = "BYTES", default_value_t = crate::commands::observe_input::DEFAULT_MAX_INPUT_BYTES)]
    pub(crate) max_input_bytes: u64,

    #[arg(long, default_value_t = 86_400, value_parser = clap::value_parser!(u64).range(..=prog_core::MAX_LIFETIME_SECONDS))]
    pub(crate) ttl_seconds: u64,

    /// Comparison family for successive observations.
    #[arg(long)]
    pub(crate) comparison_family: Option<String>,

    /// Declare a captured scope; repeat for collections.
    #[arg(long = "selection-scope")]
    pub(crate) selection_scopes: Vec<String>,

    /// Declare every supplied scope exhaustive.
    #[arg(long, requires = "selection_scopes")]
    pub(crate) selection_exhaustive: bool,

    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) command: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct InitArgs {
    /// Name of a built-in or manifest-directory integration target.
    #[arg(
        long,
        required_unless_present = "print_skill",
        conflicts_with = "print_skill"
    )]
    pub(crate) agent: Option<String>,

    #[arg(long, conflicts_with = "print_skill")]
    pub(crate) project: bool,

    #[arg(long, conflicts_with = "print_skill")]
    pub(crate) dry_run: bool,

    #[arg(long, default_value = ".", conflicts_with = "print_skill")]
    pub(crate) root: PathBuf,

    /// Load additional integration-target JSON manifests from this directory.
    #[arg(long, conflicts_with = "print_skill")]
    pub(crate) manifest_dir: Option<PathBuf>,

    /// Print the canonical skill to stdout without writing any files.
    #[arg(long)]
    pub(crate) print_skill: bool,

    /// Frontmatter format for --print-skill (defaults to yaml).
    #[arg(long, value_enum, requires = "print_skill")]
    pub(crate) frontmatter: Option<FrontmatterFlavor>,
}

#[derive(Debug, Args)]
pub(crate) struct UpdateArgs {
    /// Confirm the network download and replacement of the installed binary.
    #[arg(long)]
    pub(crate) yes: bool,

    /// Install an exact release tag instead of the latest release.
    #[arg(long)]
    pub(crate) target_version: Option<String>,

    /// Explicit destination for non-curl-managed installations.
    #[arg(long)]
    pub(crate) install_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct CostArgs {
    #[arg(long)]
    pub(crate) model_profile: PathBuf,

    #[arg(long)]
    pub(crate) raw_file: PathBuf,

    #[arg(long)]
    pub(crate) mime: Option<String>,

    #[arg(long = "expand-path")]
    pub(crate) expand_paths: Vec<String>,

    #[arg(long, default_value_t = 0)]
    pub(crate) estimated_output_tokens: u64,

    #[arg(long, default_value_t = 3)]
    pub(crate) repeated_inspections: u64,
}

#[derive(Debug, Args)]
pub(crate) struct PathsArgs {
    pub(crate) cursor: String,

    #[arg(long, default_value = "")]
    pub(crate) prefix: String,

    #[arg(long)]
    pub(crate) reason: Option<String>,

    #[arg(long, value_delimiter = ',')]
    pub(crate) field: Vec<String>,

    #[arg(long)]
    pub(crate) omitted_only: bool,

    #[arg(long)]
    pub(crate) expandable_only: bool,

    #[arg(long, default_value_t = 200)]
    pub(crate) limit: usize,

    #[arg(long, default_value_t = 6)]
    pub(crate) depth: usize,
}

#[derive(Debug, Args)]
pub(crate) struct InspectArgs {
    pub(crate) cursor: String,

    #[arg(long)]
    pub(crate) goal: String,

    #[arg(long, default_value_t = 10)]
    pub(crate) limit: usize,

    #[arg(long)]
    pub(crate) kind: Option<String>,

    #[arg(long, default_value = "")]
    pub(crate) path: String,
}

#[derive(Debug, Args)]
pub(crate) struct EvidenceArgs {
    pub(crate) cursor: String,

    #[arg(long, default_value = "")]
    pub(crate) path: String,
}

#[derive(Debug, Args)]
pub(crate) struct SearchArgs {
    pub(crate) cursor: String,
    pub(crate) query: String,

    #[arg(long)]
    pub(crate) kind: Option<String>,

    #[arg(long, default_value = "")]
    pub(crate) path: String,

    #[arg(long, default_value_t = 20)]
    pub(crate) limit: usize,

    #[arg(long)]
    pub(crate) case_sensitive: bool,

    #[arg(long)]
    pub(crate) regex: bool,
}

#[derive(Debug, Args)]
pub(crate) struct FindArgs {
    pub(crate) cursor: String,

    #[arg(long)]
    pub(crate) kind: String,

    #[arg(long, default_value = "")]
    pub(crate) path: String,

    #[arg(long, default_value_t = 20)]
    pub(crate) limit: usize,
}

#[derive(Debug, Args)]
pub(crate) struct DeltaArgs {
    /// Earlier observation id used as the reference point.
    pub(crate) baseline: String,
    /// Later observation id compared against the baseline.
    pub(crate) subject: String,
    /// Record key, e.g. `id` or `metadata/uid`; inferred when omitted.
    #[arg(long)]
    pub(crate) key: Option<String>,
    /// Collection to compare by key; inferred when omitted.
    #[arg(long = "records-path")]
    pub(crate) records_path: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct SelectArgs {
    pub(crate) cursor: String,

    /// Collection pointer; defaults to the largest record collection.
    #[arg(long)]
    pub(crate) path: Option<String>,

    /// `field=value`, `field!=value`, or `field~text` (substring); repeatable.
    #[arg(long = "where")]
    pub(crate) filters: Vec<String>,

    /// Record fields to return, e.g. `number,user/login`.
    #[arg(long, value_delimiter = ',')]
    pub(crate) fields: Vec<String>,

    /// Skip this many matching records.
    #[arg(long, default_value_t = 0)]
    pub(crate) offset: usize,

    #[arg(long, default_value_t = 20)]
    pub(crate) limit: usize,

    /// Characters kept per string before a labelled cut.
    #[arg(long, default_value_t = 200)]
    pub(crate) max_chars: usize,
}

#[derive(Debug, Args)]
pub(crate) struct CoverageArgs {
    pub(crate) cursor: String,

    /// Collection pointer; defaults to the largest record collection.
    #[arg(long)]
    pub(crate) path: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct StatusArgs {
    /// Earlier observation id used as the optional delta reference point.
    #[arg(long, requires = "subject")]
    pub(crate) baseline: Option<String>,

    /// Later observation id used as the optional delta subject.
    #[arg(long, requires = "baseline")]
    pub(crate) subject: Option<String>,

    /// Session whose declared verification obligations should be evaluated.
    /// Defaults to the active session.
    #[arg(long)]
    pub(crate) session_id: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ReceiptArgs {
    /// Observation to summarize; defaults to the most recent observation.
    #[arg(conflicts_with = "since")]
    pub(crate) observation: Option<String>,

    /// Summarize every observation captured at or after this RFC 3339 time
    /// (at most five, oldest first).
    #[arg(long, conflicts_with = "pending")]
    pub(crate) since: Option<String>,

    /// Summarize shim captures not yet reported, then mark them reported.
    #[arg(long, conflicts_with = "observation")]
    pub(crate) pending: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ShimCommand {
    /// Write shim scripts for test and build tools into a directory.
    Install(ShimInstallArgs),
    /// Remove shim scripts that prog generated, leaving other files untouched.
    Uninstall(ShimDirArgs),
    /// Print the PATH (and optional per-project store) exports that activate the shims.
    Env(ShimEnvArgs),
    /// List generated shims, whether they are active on PATH, and what each wraps.
    List(ShimDirArgs),
    /// Run one tool on behalf of a generated shim script; prints nothing of its own.
    Exec(ShimExecArgs),
}

#[derive(Debug, Args)]
pub(crate) struct ShimInstallArgs {
    /// Shim directory; defaults to $XDG_DATA_HOME/prog/shims (~/.local/share/prog/shims).
    #[arg(long)]
    pub(crate) dir: Option<PathBuf>,

    /// Tool to shim; repeat for several. Defaults to common test, build, and lint tools.
    #[arg(long = "tool")]
    pub(crate) tools: Vec<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ShimDirArgs {
    /// Shim directory; defaults to $XDG_DATA_HOME/prog/shims.
    #[arg(long)]
    pub(crate) dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(crate) struct ShimEnvArgs {
    /// Shim directory; defaults to $XDG_DATA_HOME/prog/shims.
    #[arg(long)]
    pub(crate) dir: Option<PathBuf>,

    /// Project root; adds a PROG_DIR export for a per-project store kept outside the project.
    #[arg(long)]
    pub(crate) project: Option<PathBuf>,

    /// Print only the shell export lines (for CLAUDE_ENV_FILE) instead of JSON.
    #[arg(long)]
    pub(crate) shell: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ShimExecArgs {
    /// Directory containing the calling shim; skipped when resolving the real tool.
    #[arg(long)]
    pub(crate) shim_dir: PathBuf,

    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, num_args = 1..)]
    pub(crate) command: Vec<OsString>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum VerificationCommand {
    /// Record the entity, precondition, expected state, and safe read operation.
    Begin(VerificationBeginArgs),
    /// Execute only the declared safe read and record a deterministic verification receipt.
    Readback(VerificationReadbackArgs),
}

#[derive(Debug, Args)]
pub(crate) struct VerificationBeginArgs {
    /// Observation captured before the external mutation.
    #[arg(long)]
    pub(crate) pre_observation: String,

    /// Source profile for the independent read. Defaults to the pre-observation source.
    #[arg(long)]
    pub(crate) source_id: Option<String>,

    /// Proven read-only operation for the independent read. Defaults to the pre-observation operation.
    #[arg(long)]
    pub(crate) read_operation: Option<String>,

    /// Exact JSON arguments passed to the independent read operation.
    #[arg(long)]
    pub(crate) read_args: String,

    /// Exact JSON Pointer to the entity identity scalar.
    #[arg(long)]
    pub(crate) identity_path: String,

    /// Exact JSON Pointer to the entity version scalar.
    #[arg(long)]
    pub(crate) version_path: String,

    /// JSON object mapping exact JSON Pointers to their expected post-mutation values.
    #[arg(long)]
    pub(crate) expected: String,

    /// Keep a mismatch pending for this eventual-consistency window.
    #[arg(long)]
    pub(crate) eventual_consistency_ms: Option<u64>,
}

#[derive(Debug, Args)]
pub(crate) struct VerificationReadbackArgs {
    /// Action intent returned by `verification begin`.
    pub(crate) intent_id: String,

    /// Optional observation containing the externally captured mutation response.
    #[arg(long)]
    pub(crate) mutation_response: Option<String>,

    /// Satisfy an independently confirmation-gated read operation; never authorizes mutation.
    #[arg(long)]
    pub(crate) yes: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum SessionCommand {
    /// Begin a session and record its goal.
    Start(SessionStartArgs),
    /// Show the session trail, or evaluate obligations with --readiness.
    Show(SessionShowArgs),
    /// Append a redacted note to the session trail.
    Note(SessionNoteArgs),
    /// Declare a verification obligation that evidence must later satisfy.
    ObligationAdd(Box<ObligationAddArgs>),
    /// List declared obligations and their current verification status.
    ObligationList(ObligationListArgs),
}

#[derive(Debug, Args)]
pub(crate) struct SessionStartArgs {
    #[arg(long)]
    pub(crate) goal: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct SessionShowArgs {
    pub(crate) session_id: Option<String>,

    /// Evaluate declared verification obligations instead of returning the session trail.
    #[arg(long)]
    pub(crate) readiness: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SessionNoteArgs {
    pub(crate) note: String,
}

#[derive(Debug, Args)]
pub(crate) struct ObligationAddArgs {
    /// Stable identifier, unique within the session.
    pub(crate) id: String,

    /// Human-readable check the agent intends to run or evaluate.
    #[arg(long = "check")]
    pub(crate) intended_check: String,

    /// Scope that this check covers, such as target, affected-suite, or regression-suite.
    #[arg(long)]
    pub(crate) scope: String,

    /// Canonical invocation family expected for evidence.
    #[arg(long)]
    pub(crate) comparison_family: Option<String>,

    /// Earlier observation containing the finding that must disappear.
    #[arg(long)]
    pub(crate) origin_observation: Option<String>,

    /// Stable finding fingerprint that must be absent from the evidence observation.
    #[arg(long)]
    pub(crate) expected_absent_fingerprint: Option<String>,

    /// Observation used to evaluate this obligation.
    #[arg(long)]
    pub(crate) evidence_observation: Option<String>,

    /// Record an advisory obligation that does not block readiness.
    #[arg(long)]
    pub(crate) optional: bool,

    /// Declarer of this obligation. Non-user declarations are always advisory.
    #[arg(long, value_enum, default_value_t = ObligationDeclarerArg::User)]
    pub(crate) declared_by: ObligationDeclarerArg,

    /// Exact argv represented by suitable evidence; never interpreted as a shell command.
    /// Write a command that contains options after `--` instead.
    #[arg(long, num_args = 1.., conflicts_with = "source_operation")]
    pub(crate) expected_argv: Vec<String>,

    /// The expected argv written after `--`, options included: `… -- cargo test --all`.
    #[arg(last = true, value_name = "EXPECTED_COMMAND", conflicts_with_all = ["expected_argv", "source_operation"])]
    pub(crate) expected_command: Vec<String>,

    /// Source-native operation represented by suitable evidence.
    #[arg(long, conflicts_with = "expected_argv")]
    pub(crate) source_operation: Option<String>,

    /// Required validity relationship for workspace and source state.
    #[arg(long, value_enum, default_value_t = StateRelationshipArg::Any)]
    pub(crate) required_state: StateRelationshipArg,

    /// Advisory exact argv hint. It is displayed only and is never auto-run.
    /// Write an element that starts with `-` as `--advisory-argv=--flag`.
    #[arg(long, num_args = 1..)]
    pub(crate) advisory_argv: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum ObligationDeclarerArg {
    #[default]
    User,
    Recipe,
    Normalizer,
    Harness,
}

impl From<ObligationDeclarerArg> for ObligationDeclarer {
    fn from(value: ObligationDeclarerArg) -> Self {
        match value {
            ObligationDeclarerArg::User => Self::User,
            ObligationDeclarerArg::Recipe => Self::Recipe,
            ObligationDeclarerArg::Normalizer => Self::Normalizer,
            ObligationDeclarerArg::Harness => Self::Harness,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum StateRelationshipArg {
    #[default]
    Any,
    WorkspaceUnchanged,
    SourceUnchanged,
    WorkspaceAndSourceUnchanged,
}

impl From<StateRelationshipArg> for VerificationStateRelationship {
    fn from(value: StateRelationshipArg) -> Self {
        match value {
            StateRelationshipArg::Any => Self::Any,
            StateRelationshipArg::WorkspaceUnchanged => Self::WorkspaceUnchanged,
            StateRelationshipArg::SourceUnchanged => Self::SourceUnchanged,
            StateRelationshipArg::WorkspaceAndSourceUnchanged => Self::WorkspaceAndSourceUnchanged,
        }
    }
}

#[derive(Debug, Args)]
pub(crate) struct ObligationListArgs {
    /// Session to evaluate. Defaults to the active session.
    pub(crate) session_id: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct ExpandArgs {
    pub(crate) cursor: String,

    #[arg(long, default_value = "")]
    pub(crate) path: String,

    /// Items or characters to return; `next_offset` continues
    #[arg(long)]
    pub(crate) limit: Option<usize>,

    /// Items, fields, or characters to skip
    #[arg(long)]
    pub(crate) offset: Option<usize>,

    #[arg(long)]
    pub(crate) depth: Option<usize>,

    /// Fields to keep from each object
    #[arg(long, value_delimiter = ',')]
    pub(crate) fields: Vec<String>,

    #[arg(long)]
    pub(crate) out: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum CacheCommand {
    /// List cache entries with their keys, sizes, and expiry, newest first.
    List(CacheListArgs),
    /// List stored observations, most recent first.
    Observations(CacheObservationsArgs),
    /// Show one cache entry's metadata by key.
    Get(CacheGetArgs),
    /// Remove cache entries and session trails, preserving retention policy.
    Purge(CachePurgeArgs),
    /// Show or persist payload-byte and age retention limits.
    Retention(CacheRetentionArgs),
}

#[derive(Debug, Args)]
pub(crate) struct CacheListArgs {
    /// List at most this many entries. A page also ends where the disclosure
    /// budget does.
    #[arg(long, default_value_t = 100, value_parser = page_limit)]
    pub(crate) limit: usize,

    /// Skip this many of the newest entries; pass `next_offset` to continue.
    #[arg(long, default_value_t = 0)]
    pub(crate) offset: usize,
}

#[derive(Debug, Args)]
pub(crate) struct CacheObservationsArgs {
    /// List at most this many observations, up to 100. A page also ends where
    /// the disclosure budget does.
    #[arg(long, default_value_t = 20, value_parser = page_limit)]
    pub(crate) limit: usize,

    /// Skip this many of the newest observations; pass `next_offset` to
    /// continue.
    #[arg(long, default_value_t = 0)]
    pub(crate) offset: usize,
}

/// A page of zero items would repeat the same `next_offset` forever.
fn page_limit(value: &str) -> std::result::Result<usize, String> {
    match value.parse() {
        Ok(0) => Err("must be at least 1".to_string()),
        Ok(limit) => Ok(limit),
        Err(error) => Err(error.to_string()),
    }
}

#[derive(Debug, Args)]
pub(crate) struct CacheGetArgs {
    pub(crate) key: String,
}

#[derive(Debug, Args)]
pub(crate) struct CachePurgeArgs {
    #[arg(long)]
    pub(crate) source: Option<String>,

    #[arg(long)]
    pub(crate) expired: bool,

    #[arg(long)]
    pub(crate) all: bool,

    /// Retain at most this many bytes of redacted payload blobs, evicting
    /// oldest payload-reference groups while preserving metadata lineage.
    #[arg(long)]
    pub(crate) payload_budget_bytes: Option<u64>,
}

#[derive(Debug, Args)]
pub(crate) struct CacheRetentionArgs {
    /// Persist a maximum number of redacted payload bytes. Omit to keep the
    /// current value; use --clear-max-payload-bytes to remove the cap.
    #[arg(long, conflicts_with = "clear_max_payload_bytes")]
    pub(crate) max_payload_bytes: Option<u64>,

    /// Persist a maximum cache-entry age in seconds. Omit to keep the current
    /// value; use --clear-max-age-seconds to remove the cap.
    #[arg(long, conflicts_with = "clear_max_age_seconds", value_parser = clap::value_parser!(u64).range(..=prog_core::MAX_LIFETIME_SECONDS))]
    pub(crate) max_age_seconds: Option<u64>,

    #[arg(long)]
    pub(crate) clear_max_payload_bytes: bool,

    #[arg(long)]
    pub(crate) clear_max_age_seconds: bool,
}

#[derive(Debug, Args)]
pub(crate) struct MetaArgs {
    pub(crate) contract: Option<String>,
}
