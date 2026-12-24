use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use chrono::{SecondsFormat, Utc};
use clap::error::ErrorKind;
use prog_adapters::{
    cli::{CliOperation, CliSource},
    http::{DEFAULT_MAX_RESPONSE_BYTES, HttpOperation, HttpSource},
    mcp::{McpSource, McpTaskResult},
};
use prog_core::importers::{
    ImportContext, ImportReport, import_cli_help, import_json_schema, import_openapi,
};
use prog_core::{
    AuthRef, BudgetSource, CacheEntryMeta, CacheInfo, CachePolicy, CacheStatus, CallFlags,
    CallProvenance, CaptureBudget, CaptureCompleteness, CaptureLimit, CaptureScope,
    CaptureStopReason, CommandHintConfig, CoreError, CoverageReport, DISCLOSURE_SCHEMA,
    DisclosureBudget, DisclosureEnvelope, EffectSet, EvidenceAvailability, EvidenceBlock,
    EvidenceGrade, EvidenceRef, ExpansionScope, Extra, FindingIdentityContext, FindingOptions,
    InspectRequest, InspectResponse, LensManifest, NewObservation, NewSessionEvent, NextAction,
    ObligationDeclarer, ObservationCompleteness, ObservationFreshness, ObservationMetadata,
    ObservationPayloadStatus, ObservationSafety, ObservationTrust, OmissionReason, OmittedRegion,
    OperationProfile, PersistedPayload, PreviewPolicy, RawPayload, ReadinessReport,
    RedactionPolicy, Result, SOURCE_PROFILE_SCHEMA, ScopedSlice, SearchOptions, SearchResponse,
    SelectResponse, SelectionCoverage, SliceRequest, SourceProfile, SourceStateToken,
    StorageBudget, Store, Summary, TrustSettings, VERIFICATION_SCHEMA, ValidatedCursor,
    VerificationObligation, VerificationOperation, VerificationStateRelationship,
    VerificationStatus, cache_allowed, call_effect_warnings, canonical_json, check_call,
    check_discovery, cli_adapter_effects, cli_hardening_effects, effective_effects, evidence_block,
    expand, finding_derivation_is_complete, http_adapter_effects, http_hardening_effects, infer,
    inspect_response, join, lens_slice_request, new_cache_entry, project, project_with_lens,
    public_contract_schemas, render_hints, scan_findings_with_lens, search_payload_with_lens,
    slice_value, tighten_effects, validate_lens_manifest,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command as TokioCommand,
    sync::mpsc,
};
use tracing_subscriber::{EnvFilter, fmt::writer::MakeWriterExt};

mod cli_args;
mod commands;
mod obligation;
mod reports;
mod storage_guard;

use cli_args::*;
use commands::{
    adapters::*,
    cache::cache_command,
    call::{call_source, until_interrupted},
    codex::codex_launch,
    cost::cost_report,
    delta::{
        bound_delta_response, compare_observation_ids, delta_observations, record_delta_between,
    },
    discover::{discover_from_seed, discover_source, profile_operation},
    envelope::{
        adapter_capture, compact_envelope_to_budget, compact_pagination_extra_to_budget,
        complete_capture, cursor_for_projection, cursor_lens_extra, envelope_for_page,
        envelope_for_payload, evidence_ref, record_capture, run_capture_completeness,
        selection_coverage, shrink_policy, source_kind_provider, source_state_from_response,
    },
    expand::expand_cursor,
    harness_log::harness_log_report,
    hints::hints_source,
    hook::{claude_code_hook, codex_hook, read_hook_input},
    init::{doctor_harness, init_integration, install_harness, print_skill_content},
    lenses::{
        load_lens, parse_json_argument, parse_view, validate_lens_matches_call,
        validate_lens_matches_observe, validate_lens_matches_run,
    },
    mcp_task::mcp_task_command,
    meta::meta_contracts,
    navigation::{evidence_cursor, inspect_cursor, search_cursor},
    observe::{observe_artifact, sniff_mime_from_bytes},
    paths::{action_templates, expansion_next_actions, paths_cursor},
    profiles::*,
    receipt::receipt_report,
    recipe::run_recipe,
    route::route_command,
    run::{RunProcessStatus, child_exit_code, redact_run_argv, run_command},
    select::{
        collection_search_root, coverage_cursor, envelope_covered_extra, record_select_event,
        select_cursor, visible_items,
    },
    session::{
        bound_readiness_report, bound_session_trail, declare_recipe_obligation, readiness_report,
        session_show,
    },
    shim::{ShimCall, shim_env, shim_exec, shim_install, shim_list, shim_uninstall},
    source::{shell_quote, source_command},
    status::status_report,
    update::update_command,
    verification::{begin_verification, readback_verification},
};
pub(crate) use obligation::evaluate_obligation;
use reports::*;

#[cfg(test)]
use commands::run::{
    cargo_test_target_actions, go_test_target_actions, jest_vitest_target_actions,
    targeted_rerun_actions,
};

static RUN_CAPTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const PROG_AGENT_SKILL: &str = include_str!("../assets/prog-skill.md");
const DEFAULT_DISCLOSURE_BUDGET_BYTES: usize = 16 * 1024;
const MAX_DISCLOSURE_BUDGET_BYTES: usize = 64 * 1024;
const MIN_DISCLOSURE_BUDGET_BYTES: usize = 512;
const BUDGET_METADATA_RESERVE_BYTES: usize = 512;
const TOKEN_ESTIMATOR: &str = "bytes_div_4_approximate";

#[derive(Clone, Debug)]
struct EffectiveDisclosureBudget {
    requested_bytes: Option<u64>,
    requested_tokens: Option<u64>,
    source: &'static str,
    effective_bytes: usize,
}

/// Per-invocation budgets threaded explicitly through one CLI run.
///
/// Replaces the three former process-global locked singletons so that the
/// disclosure precedence (flag → environment → profile → default) is enforced
/// by construction in [`Self::apply_profile_disclosure`] instead of depending
/// on call ordering between `resolve_disclosure_budget` and
/// `apply_profile_disclosure_budget`, and so that two distinct invocations can
/// coexist in one process (required for unit tests and for the #120 host
/// facade).
pub(crate) struct InvocationContext {
    disclosure: EffectiveDisclosureBudget,
    capture: CaptureBudget,
    storage: StorageBudget,
    view: prog_core::ResponseView,
}

impl InvocationContext {
    fn new(disclosure: EffectiveDisclosureBudget) -> Self {
        Self {
            disclosure,
            capture: CaptureBudget::unavailable(),
            storage: StorageBudget::default(),
            view: prog_core::ResponseView::Full,
        }
    }

    fn with_view(mut self, view: prog_core::ResponseView) -> Self {
        self.view = view;
        self
    }

    /// Context for error rendering before the disclosure budget resolves
    /// (argument-parse or budget-resolution failures). Matches the previous
    /// `get_or_init` default so early error envelopes stay byte-identical.
    fn for_unresolved_budget() -> Self {
        Self::new(EffectiveDisclosureBudget {
            requested_bytes: None,
            requested_tokens: None,
            source: "default",
            effective_bytes: DEFAULT_DISCLOSURE_BUDGET_BYTES,
        })
    }

    /// Largest envelope body that fits under the disclosure budget once the
    /// reserved metadata overhead is subtracted.
    pub(crate) fn max_envelope_bytes(&self) -> usize {
        self.disclosure
            .effective_bytes
            .saturating_sub(BUDGET_METADATA_RESERVE_BYTES)
    }

    /// State an envelope that is too large in terms of the whole response,
    /// which is what `--budget-bytes` limits.
    pub(crate) fn with_response_overhead(&self, error: CoreError) -> CoreError {
        match error {
            CoreError::BudgetTooSmall { minimum_bytes, .. } => CoreError::BudgetTooSmall {
                requested_bytes: self.disclosure.effective_bytes,
                minimum_bytes: minimum_bytes + BUDGET_METADATA_RESERVE_BYTES,
            },
            error => error,
        }
    }

    /// Apply a profile-owned disclosure ceiling only when no higher-precedence
    /// source (flag or environment) already set the budget. This is the
    /// previously-implicit `source != "default"` guard made explicit.
    pub(crate) fn apply_profile_disclosure(&mut self, profile: &SourceProfile) -> Result<()> {
        let Some(DisclosureBudget { max_bytes, .. }) = &profile.disclosure_budget else {
            return Ok(());
        };
        if self.disclosure.source != "default" {
            return Ok(());
        }
        self.disclosure = effective_disclosure_budget(Some(*max_bytes), None, "profile")?;
        Ok(())
    }

    pub(crate) fn set_capture(&mut self, budget: CaptureBudget) {
        self.capture = budget;
    }

    pub(crate) fn set_storage(&mut self, budget: StorageBudget) {
        self.storage = budget;
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    storage_guard::install_panic_hook();

    // A shim must reproduce the wrapped tool exactly, so it runs before any
    // step that could print prog's own output (usage errors, logging, budget
    // validation errors).
    if let Some(call) = ShimCall::from_command_line() {
        return shim_exec(call).await;
    }
    // Hooks also come before the option parser: a `PROG_*` value that the
    // parser rejects must not switch them off.
    if let [_, harness, hook, host] = &std::env::args_os().collect::<Vec<_>>()[..]
        && harness == "harness"
        && hook == "hook"
        && let Some(host) = host.to_str().filter(|host| !host.starts_with('-'))
    {
        return run_hook(host);
    }
    init_tracing();

    let cli = match Cli::from_command_line() {
        Ok(cli) => cli,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            let _ = err.print();
            return ExitCode::from(err.exit_code() as u8);
        }
        Err(err) => {
            let error = CoreError::CliUsage(err.to_string());
            return write_error(&error, false, &InvocationContext::for_unresolved_budget());
        }
    };

    if let Command::Shim {
        command: ShimCommand::Exec(args),
    } = &cli.command
    {
        return shim_exec(ShimCall {
            store: cli.dir.clone(),
            shim_dir: args.shim_dir.clone(),
            argv: args.command.clone(),
        })
        .await;
    }

    if let Command::Harness {
        command: HarnessCommand::Hook(args),
    } = &cli.command
    {
        return run_hook(&args.host);
    }

    // The Codex launcher replaces this process with `codex`; it only returns
    // on failure.
    if let Command::Harness {
        command: HarnessCommand::Codex(args),
    } = &cli.command
    {
        let error = codex_launch(args);
        return write_error(
            &error,
            cli.pretty,
            &InvocationContext::for_unresolved_budget().with_view(cli.format.into()),
        );
    }

    let mut ctx = match resolve_disclosure_budget(&cli) {
        Ok(budget) => InvocationContext::new(budget).with_view(cli.format.into()),
        Err(error) => {
            return write_error(
                &error,
                cli.pretty,
                &InvocationContext::for_unresolved_budget().with_view(cli.format.into()),
            );
        }
    };

    let outcome = storage_guard::guard_async(run(&cli, &mut ctx)).await;
    match outcome.and_then(|result| result) {
        Ok(exit_code) => exit_code,
        Err(error) => write_error(&error, cli.pretty, &ctx),
    }
}

fn resolve_disclosure_budget(cli: &Cli) -> Result<EffectiveDisclosureBudget> {
    let ((requested_bytes, requested_tokens), source) = if let Some(bytes) = cli.budget_bytes {
        ((Some(bytes), None), "flag")
    } else if let Some(tokens) = cli.budget_tokens {
        ((None, Some(tokens)), "flag")
    } else if let Some(bytes) = budget_env("PROG_BUDGET_BYTES")? {
        ((Some(bytes), None), "environment")
    } else if let Some(tokens) = budget_env("PROG_BUDGET_TOKENS")? {
        ((None, Some(tokens)), "environment")
    } else {
        ((None, None), "default")
    };
    effective_disclosure_budget(requested_bytes, requested_tokens, source)
}

fn effective_disclosure_budget(
    requested_bytes: Option<u64>,
    requested_tokens: Option<u64>,
    source: &'static str,
) -> Result<EffectiveDisclosureBudget> {
    let requested = match (requested_bytes, requested_tokens) {
        (Some(bytes), None) => bytes,
        (None, Some(tokens)) => tokens.checked_mul(4).ok_or_else(|| CoreError::BadArgs {
            operation: "disclosure budget".to_string(),
            reason: "token budget overflows the bytes/4 approximation".to_string(),
        })?,
        (None, None) => DEFAULT_DISCLOSURE_BUDGET_BYTES as u64,
        (Some(_), Some(_)) => unreachable!("budget source has one authoritative value"),
    };
    if requested == 0 {
        return Err(CoreError::BadArgs {
            operation: "disclosure budget".to_string(),
            reason: "budget values must be greater than zero".to_string(),
        });
    }
    let effective_bytes = requested.min(MAX_DISCLOSURE_BUDGET_BYTES as u64) as usize;
    if effective_bytes < MIN_DISCLOSURE_BUDGET_BYTES {
        return Err(CoreError::BudgetTooSmall {
            requested_bytes: effective_bytes,
            minimum_bytes: MIN_DISCLOSURE_BUDGET_BYTES,
        });
    }
    Ok(EffectiveDisclosureBudget {
        requested_bytes: requested_bytes.map(|_| requested),
        requested_tokens,
        source,
        effective_bytes,
    })
}

fn budget_env(name: &str) -> Result<Option<u64>> {
    let Some(value) = std::env::var_os(name) else {
        return Ok(None);
    };
    let value = value.into_string().map_err(|_| CoreError::BadArgs {
        operation: "disclosure budget".to_string(),
        reason: format!("{name} must be valid UTF-8 digits"),
    })?;
    let parsed = value.parse::<u64>().map_err(|_| CoreError::BadArgs {
        operation: "disclosure budget".to_string(),
        reason: format!("{name} must be an unsigned integer"),
    })?;
    Ok(Some(parsed))
}

fn open_store(dir: &Path, ctx: &mut InvocationContext) -> Result<Store> {
    let store = Store::open(dir)?;
    ctx.set_storage(store.storage_budget()?);
    Ok(store)
}

/// Answer one host hook. Host hooks speak the host's protocol on stdout and
/// must never fail the host: unsupported hosts and every internal problem
/// produce no output.
fn run_hook(host: &str) -> ExitCode {
    let output = storage_guard::guard(|| match host {
        "claude-code" => claude_code_hook(&read_hook_input()),
        "codex" => codex_hook(&read_hook_input()),
        _ => None,
    })
    .unwrap_or_default();
    if let Some(output) = output {
        let _ = print_response(&output.to_string());
    }
    ExitCode::SUCCESS
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("off"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr.with_max_level(tracing::Level::TRACE))
        .try_init();
}

async fn run(cli: &Cli, ctx: &mut InvocationContext) -> Result<ExitCode> {
    match &cli.command {
        Command::Harness { command } => match command {
            HarnessCommand::Install(args) => {
                let report = install_harness(args)?;
                write_success(&report, cli.pretty, ctx)?;
                Ok(ExitCode::SUCCESS)
            }
            HarnessCommand::Hook(_) => unreachable!("hooks are dispatched before budgets"),
            HarnessCommand::Codex(_) => {
                unreachable!("the Codex launcher is dispatched before budgets")
            }
            HarnessCommand::Log(args) => {
                let report = harness_log_report(args)?;
                write_success(&report, cli.pretty, ctx)?;
                Ok(ExitCode::SUCCESS)
            }
            HarnessCommand::Doctor(args) => {
                let report = doctor_harness(args)?;
                let exit = if report.ready {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                };
                write_success(&report, cli.pretty, ctx)?;
                Ok(exit)
            }
        },
        Command::Discover(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let report = discover_source(&store, args).await?;
            write_success(&report, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Source { command } => {
            let store = open_store(&cli.dir, ctx)?;
            let report = source_command(&store, &cli.dir, command).await?;
            write_success(&report, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Route(args) => {
            let assessment = route_command(args)?;
            write_success(&assessment, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Hints(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let response = hints_source(&store, args, ctx)?;
            write_success(&response, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Call(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let mut result = call_source(&store, cli.lens_dir.as_deref(), args, ctx).await?;
            record_envelope_event(&store, &mut result.envelope, "call", ctx);
            write_success(&result.envelope, cli.pretty, ctx)?;
            Ok(if result.received_error {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Observe(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let mut envelope = observe_artifact(&store, cli.lens_dir.as_deref(), args, ctx).await?;
            record_envelope_event(&store, &mut envelope, "observe", ctx);
            write_success(&envelope, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Run(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let mut result = run_command(&store, cli.lens_dir.as_deref(), args, ctx).await?;
            record_envelope_event(&store, &mut result.envelope, "run", ctx);
            write_success(&result.envelope, cli.pretty, ctx)?;
            Ok(if args.preserve_exit_code {
                child_exit_code(result.exit_code)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Recipe(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let mut envelope = run_recipe(&store, cli.lens_dir.as_deref(), args, ctx).await?;
            declare_recipe_obligation(&store, args, &envelope)?;
            record_envelope_event(&store, &mut envelope, "recipe", ctx);
            write_success(&envelope, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Init(args) => {
            if args.print_skill {
                let skill =
                    print_skill_content(args.frontmatter.unwrap_or(FrontmatterFlavor::Yaml));
                std::io::stdout().lock().write_all(skill.as_bytes())?;
            } else {
                let report = init_integration(args)?;
                write_success(&report, cli.pretty, ctx)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Update(args) => {
            let report = update_command(args)?;
            write_success(&report, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Cost(args) => {
            let report = cost_report(args, ctx).await?;
            write_success(&report, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Paths(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let response = paths_cursor(&store, args, ctx)?;
            record_navigation_event(
                &store,
                "paths",
                Some(&args.cursor),
                Some(&response.prefix),
                None,
                Some(format!("listed {} cached path(s)", response.paths.len())),
            );
            write_success(&response, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Inspect(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let response = inspect_cursor(&store, cli.lens_dir.as_deref(), args, ctx)?;
            record_navigation_event(
                &store,
                "inspect",
                Some(&args.cursor),
                response.scope_path.as_deref(),
                None,
                Some(format!(
                    "ranked {} finding(s) for {}",
                    response.findings.len(),
                    response.goal
                )),
            );
            write_success(&response, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Evidence(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let response = evidence_cursor(&store, cli.lens_dir.as_deref(), args, ctx)?;
            record_navigation_event(
                &store,
                "evidence",
                Some(&args.cursor),
                Some(&response.path),
                response
                    .evidence_ref
                    .as_ref()
                    .and_then(|reference| reference.uri.as_deref()),
                Some(response.summary.clone()),
            );
            write_success(&response, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Search(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let response = search_cursor(
                &store,
                cli.lens_dir.as_deref(),
                &args.cursor,
                Some(args.query.clone()),
                args.kind.clone(),
                &args.path,
                args.limit,
                args.case_sensitive,
                args.regex,
                ctx,
            )?;
            record_navigation_event(
                &store,
                "search",
                Some(&args.cursor),
                response.scope_path.as_deref(),
                None,
                Some(format!("found {} cached match(es)", response.hits.len())),
            );
            write_success(&response, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Find(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let response = search_cursor(
                &store,
                cli.lens_dir.as_deref(),
                &args.cursor,
                None,
                Some(args.kind.clone()),
                &args.path,
                args.limit,
                false,
                false,
                ctx,
            )?;
            record_navigation_event(
                &store,
                "find",
                Some(&args.cursor),
                response.scope_path.as_deref(),
                None,
                Some(format!(
                    "found {} {} match(es)",
                    response.hits.len(),
                    args.kind
                )),
            );
            write_success(&response, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Select(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let (response, result) = select_cursor(&store, args, ctx)?;
            write_success(&response, cli.pretty, ctx)?;
            record_select_event(&store, &args.cursor, &response.path, &result);
            Ok(ExitCode::SUCCESS)
        }
        Command::Coverage(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let report = coverage_cursor(&store, args)?;
            write_success(&report, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Delta(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let mut delta = delta_observations(&store, args)?;
            bound_delta_response(&mut delta, ctx.max_envelope_bytes())?;
            write_success(&delta, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Shim { command } => {
            let report = match command {
                ShimCommand::Install(args) => shim_install(args)?,
                ShimCommand::Uninstall(args) => shim_uninstall(args)?,
                ShimCommand::Env(args) => {
                    let env = shim_env(args);
                    if args.shell {
                        print_response(env["exports"].as_str().unwrap_or_default().trim_end())?;
                        return Ok(ExitCode::SUCCESS);
                    }
                    env
                }
                ShimCommand::List(args) => shim_list(args)?,
                ShimCommand::Exec(_) => unreachable!("shim exec is dispatched before budgets"),
            };
            write_success(&report, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Receipt(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let report = receipt_report(&store, args)?;
            write_success(&report, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Status(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let report = status_report(&store, args, ctx.max_envelope_bytes())?;
            write_success(&report, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Verification { command } => {
            let store = open_store(&cli.dir, ctx)?;
            match command {
                VerificationCommand::Begin(args) => {
                    let intent = begin_verification(&store, args)?;
                    write_success(&intent, cli.pretty, ctx)?;
                    Ok(ExitCode::SUCCESS)
                }
                VerificationCommand::Readback(args) => {
                    let receipt =
                        readback_verification(&store, cli.lens_dir.as_deref(), args, ctx).await?;
                    let exit = if matches!(
                        receipt.status,
                        prog_core::ReadbackVerificationStatus::Verified
                    ) {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    };
                    write_success(&receipt, cli.pretty, ctx)?;
                    Ok(exit)
                }
            }
        }
        Command::McpTask { command } => {
            let store = open_store(&cli.dir, ctx)?;
            let output = mcp_task_command(&store, command, ctx).await?;
            write_success(&output, cli.pretty, ctx)?;
            // As for `call`: a tool's own error is evidence and a failure.
            Ok(if output.payload["received_error"] == json!(true) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Session { command } => {
            let store = open_store(&cli.dir, ctx)?;
            match command {
                SessionCommand::Start(args) => {
                    let trail = store.start_session(args.goal.clone())?;
                    write_success(&trail, cli.pretty, ctx)?;
                }
                SessionCommand::Show(args) => {
                    if args.readiness {
                        let session_id = args.session_id.as_deref();
                        let mut report = readiness_report(&store, session_id)?;
                        bound_readiness_report(&mut report, ctx.max_envelope_bytes())?;
                        write_success(&report, cli.pretty, ctx)?;
                    } else {
                        let mut trail = session_show(&store, args)?;
                        bound_session_trail(&mut trail, ctx.max_envelope_bytes())?;
                        write_success(&trail, cli.pretty, ctx)?;
                    }
                }
                SessionCommand::Note(args) => {
                    let event = store.record_session_event(NewSessionEvent {
                        kind: "conclusion".to_string(),
                        summary: Some(args.note.clone()),
                        ..NewSessionEvent::default()
                    })?;
                    write_success(&event, cli.pretty, ctx)?;
                }
                SessionCommand::ObligationAdd(args) => {
                    let session = match store.get_session(None)? {
                        Some(session) => session,
                        None => store.start_session(None)?,
                    };
                    let obligation = VerificationObligation {
                        schema: VERIFICATION_SCHEMA.to_string(),
                        id: args.id.clone(),
                        session_id: session.session_id,
                        required: !args.optional && args.declared_by == ObligationDeclarerArg::User,
                        intended_check: args.intended_check.clone(),
                        required_scope: args.scope.clone(),
                        declared_by: args.declared_by.into(),
                        expected_operation: if !args.expected_argv.is_empty() {
                            Some(VerificationOperation::Argv(args.expected_argv.clone()))
                        } else if !args.expected_command.is_empty() {
                            Some(VerificationOperation::Argv(args.expected_command.clone()))
                        } else {
                            args.source_operation
                                .clone()
                                .map(VerificationOperation::SourceOperation)
                        },
                        required_state: args.required_state.into(),
                        advisory_actions: (!args.advisory_argv.is_empty())
                            .then(|| NextAction {
                                kind: "verify".to_string(),
                                reason: Some("advisory only; executing it does not satisfy this obligation by itself".to_string()),
                                argv: Some(args.advisory_argv.clone()),
                                exactness: Some(prog_core::ActionExactness::Exact),
                                does_not_satisfy: vec![args.id.clone()],
                                extra: Extra::new(),
                                ..NextAction::default()
                            })
                            .into_iter()
                            .collect(),
                        comparison_family: args.comparison_family.clone(),
                        origin_observation_id: args.origin_observation.clone(),
                        expected_absent_fingerprint: args.expected_absent_fingerprint.clone(),
                        evidence_observation_id: args.evidence_observation.clone(),
                        created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                        extra: Extra::new(),
                    };
                    let obligation = store.put_obligation(&obligation)?;
                    write_success(&obligation, cli.pretty, ctx)?;
                }
                SessionCommand::ObligationList(args) => {
                    let mut report = readiness_report(&store, args.session_id.as_deref())?;
                    bound_readiness_report(&mut report, ctx.max_envelope_bytes())?;
                    write_success(&report, cli.pretty, ctx)?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Expand(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let mut envelope = expand_cursor(&store, args, ctx)?;
            record_envelope_event(&store, &mut envelope, "expand", ctx);
            write_success(&envelope, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Cache { command } => {
            let store = open_store(&cli.dir, ctx)?;
            cache_command(&store, command, cli.pretty, ctx)
        }
        Command::Meta(args) => {
            let store = open_store(&cli.dir, ctx)?;
            let envelope = meta_contracts(&store, args, ctx)?;
            write_success(&envelope, cli.pretty, ctx)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Resolve the persistence redaction policy for an optional source profile,
/// honoring per-source `RedactionConfig` and the `PROG_REDACTION_ALLOWLIST` /
/// `PROG_REDACTION_EXTRA_KEYWORDS` env overrides (comma-separated). The
/// built-in allowlist (e.g. `max_tokens`, `session_timeout`) is always present
/// so benign token-count fields survive by default.
fn resolve_redaction(profile: Option<&SourceProfile>) -> RedactionPolicy {
    let mut policy = match profile {
        Some(profile) => RedactionPolicy::from_config(&profile.redaction),
        None => RedactionPolicy::default(),
    };
    if let Ok(raw) = std::env::var("PROG_REDACTION_ALLOWLIST") {
        policy.allowlist.extend(
            raw.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string),
        );
    }
    if let Ok(raw) = std::env::var("PROG_REDACTION_EXTRA_KEYWORDS") {
        let names: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .map(str::to_string)
            .filter(|name| !name.is_empty())
            .collect();
        if !names.is_empty() {
            policy.rules.push(prog_core::RedactionRule {
                name: "env_extra".to_string(),
                class: prog_core::RedactionClass::Persistence,
                field_names: names,
            });
        }
    }
    policy
}

fn record_envelope_event(
    store: &Store,
    envelope: &mut DisclosureEnvelope,
    kind: &str,
    ctx: &InvocationContext,
) {
    let evidence_ref = envelope
        .extra
        .get("evidence_ref")
        .and_then(|reference| reference.get("uri"))
        .and_then(Value::as_str);
    let mut extra = Extra::new();
    if let Some(observation_id) = envelope
        .observation
        .as_ref()
        .and_then(|observation| observation.observation_id.as_ref())
    {
        extra.insert("observation_id".to_string(), json!(observation_id));
    }
    if let Some(covered) = envelope_covered_extra(envelope, ctx.view) {
        extra.insert("covered".to_string(), covered);
    }
    // An expansion returns what is at one path; `coverage` counts it from there.
    let expanded_path = (kind == "expand")
        .then_some(envelope.observation.as_ref())
        .flatten()
        .map(|observation| observation.completeness.root_path.clone());
    let _ = store.record_session_event(NewSessionEvent {
        kind: kind.to_string(),
        cursor: envelope.cursor.clone(),
        path: expanded_path,
        evidence_ref: evidence_ref.map(str::to_string),
        summary: Some(format!(
            "{} {} byte payload; {} finding(s)",
            envelope.summary.kind,
            envelope.summary.payload_bytes,
            envelope.findings.len()
        )),
        extra,
    });
    let _ = store.release();
}

fn record_navigation_event(
    store: &Store,
    kind: &str,
    cursor: Option<&str>,
    path: Option<&str>,
    evidence_ref: Option<&str>,
    summary: Option<String>,
) {
    let _ = store.record_session_event(NewSessionEvent {
        kind: kind.to_string(),
        cursor: cursor.map(str::to_string),
        path: path.map(str::to_string),
        evidence_ref: evidence_ref.map(str::to_string),
        summary,
        extra: Extra::new(),
    });
    let _ = store.release();
}

fn capture_budget_for_run(args: &RunArgs) -> CaptureBudget {
    CaptureBudget {
        source: BudgetSource::Invocation,
        limits: vec![
            CaptureLimit {
                scope: "stdout".to_string(),
                max_bytes: Some(args.max_stdout_bytes as u64),
                max_duration_ms: (args.timeout_ms > 0).then_some(args.timeout_ms),
                max_work_units: None,
                extra: Extra::new(),
            },
            CaptureLimit {
                scope: "stderr".to_string(),
                max_bytes: Some(args.max_stderr_bytes as u64),
                max_duration_ms: (args.timeout_ms > 0).then_some(args.timeout_ms),
                max_work_units: None,
                extra: Extra::new(),
            },
        ],
        extra: Extra::new(),
    }
}

fn invocation_config<'a>(
    operation: &'a OperationProfile,
    kind: &str,
) -> Result<&'a Map<String, Value>> {
    operation
        .extra
        .get("invocation")
        .and_then(|value| value.get(kind))
        .and_then(Value::as_object)
        .ok_or_else(|| CoreError::BadArgs {
            operation: operation.id.clone(),
            reason: format!(
                "profile is missing invocation.{kind}; re-run `prog discover` for this source"
            ),
        })
}

#[allow(clippy::too_many_arguments)]
fn update_profile_from_call(
    store: &Store,
    profile: &SourceProfile,
    operation_id: &str,
    args: &Value,
    redacted: &Value,
    observed: &prog_core::Shape,
) -> Result<()> {
    let profile_seed = profile.clone();
    let operation_id = operation_id.to_string();
    let args = args.clone();
    let redacted = redacted.clone();
    let observed = observed.clone();
    store.update_profile(&profile.id, |current| {
        let mut next = current.unwrap_or_else(|| profile_seed.clone());
        if let Some(operation) = next
            .operations
            .iter_mut()
            .find(|operation| operation.id == operation_id)
        {
            operation.output_shape = Some(match &operation.output_shape {
                Some(current) => join(current, &observed),
                None => observed.clone(),
            });
            push_bounded_example(operation, &args, &redacted);
        }
        next
    })?;
    Ok(())
}

fn push_bounded_example(operation: &mut OperationProfile, args: &Value, redacted: &Value) {
    let projection = project(redacted, &PreviewPolicy::default(), "");
    let redacted_args = redacted_profile_args(operation, args);
    let example = json!({
        "args": redacted_args,
        "projection": projection
    });
    let examples = operation
        .extra
        .entry("examples".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(examples) = examples {
        examples.push(example);
        while examples.len() > 5 {
            examples.remove(0);
        }
    }
}

fn redacted_profile_args(operation: &OperationProfile, args: &Value) -> Value {
    let sensitive_args = operation_sensitive_args(operation);
    let mut redacted = RedactionPolicy::with_extra_persistence_names(&sensitive_args)
        .apply_persistence(args)
        .0;
    // The server wrote a page link and may repeat a secret argument in it, in
    // any encoding.
    if redacted != *args
        && let Some(url) = redacted.get_mut(commands::call::PAGE_URL_KEY)
    {
        *url = json!("[REDACTED]");
    }
    redacted
}

fn operation_sensitive_args(operation: &OperationProfile) -> Vec<String> {
    let mut names = BTreeSet::new();
    if let Some(invocation) = operation.extra.get("invocation").and_then(Value::as_object) {
        for kind in ["http", "cli"] {
            if let Some(config) = invocation.get(kind).and_then(Value::as_object)
                && let Some(values) = config.get("sensitive_args").and_then(Value::as_array)
            {
                names.extend(values.iter().filter_map(Value::as_str).map(str::to_string));
            }
        }
    }
    names.into_iter().collect()
}

/// Write `bytes` so that only the owner can ever read them: a new file is
/// created private, and an existing one is made private before it is filled.
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // Devices such as /dev/stdout have no permissions of their own to change.
    if file.metadata()?.is_file() {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    Ok(())
}

fn age_seconds(created_at: &str) -> Result<u64> {
    let created = chrono::DateTime::parse_from_rfc3339(created_at)
        .map_err(CoreError::storage)?
        .with_timezone(&Utc);
    Ok((Utc::now() - created)
        .num_seconds()
        .max(0)
        .try_into()
        .unwrap_or(u64::MAX))
}

fn ttl_between(created_at: &str, expires_at: &str) -> Result<u64> {
    let created = chrono::DateTime::parse_from_rfc3339(created_at)
        .map_err(CoreError::storage)?
        .with_timezone(&Utc);
    let expires = chrono::DateTime::parse_from_rfc3339(expires_at)
        .map_err(CoreError::storage)?
        .with_timezone(&Utc);
    Ok((expires - created)
        .num_seconds()
        .max(0)
        .try_into()
        .unwrap_or(u64::MAX))
}

fn json_len_u64(value: &Value) -> Result<u64> {
    Ok(serde_json::to_vec(value)?
        .len()
        .try_into()
        .unwrap_or(u64::MAX))
}

fn compact_json(value: &Value) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn item_count(value: &Value) -> Option<u64> {
    match value {
        Value::Array(items) => Some(items.len().try_into().unwrap_or(u64::MAX)),
        Value::Object(map) => Some(map.len().try_into().unwrap_or(u64::MAX)),
        _ => None,
    }
}

fn halve_to_zero(value: usize) -> usize {
    if value <= 1 { 0 } else { value / 2 }
}

fn write_error(error: &CoreError, pretty: bool, ctx: &InvocationContext) -> ExitCode {
    match render_error(error, pretty, ctx) {
        Ok(json) => {
            let _ = print_response(&json);
            ExitCode::FAILURE
        }
        Err(error) => {
            let budget = ctx.disclosure.clone();
            let minimum = match error {
                CoreError::BudgetTooSmall { minimum_bytes, .. } => minimum_bytes,
                _ => MIN_DISCLOSURE_BUDGET_BYTES,
            }
            .max(MIN_DISCLOSURE_BUDGET_BYTES);
            let fallback = json!({
                "error": {
                    "kind": "budget_too_small",
                    "message": format!("response cannot fit in {} bytes", budget.effective_bytes),
                    "hint": format!("Raise --budget-bytes to at least {minimum}."),
                    "retryable": false
                }
            });
            let fallback = serde_json::to_string(&fallback).unwrap_or_else(|_| {
                "{\"error\":{\"kind\":\"json\",\"message\":\"failed to render error\",\"hint\":\"Report this bug.\",\"retryable\":false}}".to_string()
            });
            let _ = print_response(&fallback);
            ExitCode::FAILURE
        }
    }
}

/// An error that fits the budget. Errors quote the input that caused them, so a
/// long one is cut: what went wrong matters more than the whole quote.
fn render_error(error: &CoreError, pretty: bool, ctx: &InvocationContext) -> Result<String> {
    let mut value = serde_json::to_value(error.envelope())?;
    let mut rendered = render_budgeted_json(value.clone(), pretty, ctx);
    for limit in [2_000, 400, 100] {
        if rendered.is_ok() {
            break;
        }
        for field in ["message", "hint"] {
            if let Some(Value::String(text)) = value["error"].get_mut(field)
                && let Some((cut, _)) = text.char_indices().nth(limit)
            {
                text.truncate(cut);
                text.push_str("...");
            }
        }
        rendered = render_budgeted_json(value.clone(), pretty, ctx);
    }
    rendered
}

fn render_budgeted_json(mut value: Value, pretty: bool, ctx: &InvocationContext) -> Result<String> {
    if !value.is_object() {
        value = json!({"result": value});
    }
    if ctx.view == prog_core::ResponseView::Compact {
        return render_compact_json(&value, pretty, ctx);
    }
    let budget = ctx.disclosure.clone();
    let capture_budget = ctx.capture.clone();
    let storage_budget = ctx.storage.clone();
    let metadata = json!({
        "source": budget.source,
        "requested_bytes": budget.requested_bytes,
        "requested_tokens": budget.requested_tokens,
        "effective_bytes": budget.effective_bytes,
        "token_estimator": TOKEN_ESTIMATOR,
        "actual_bytes": 0
    });
    value
        .as_object_mut()
        .expect("response value is an object")
        .insert("disclosure_budget".to_string(), metadata.clone());
    value
        .as_object_mut()
        .expect("response value is an object")
        .insert(
            "capture_budget".to_string(),
            serde_json::to_value(capture_budget)?,
        );
    value
        .as_object_mut()
        .expect("response value is an object")
        .insert(
            "storage_budget".to_string(),
            serde_json::to_value(storage_budget)?,
        );
    let rendered = render_accounted_json(&mut value, pretty)?;
    if rendered.len().saturating_add(1) <= budget.effective_bytes {
        return Ok(rendered);
    }
    let rendered = if pretty {
        render_accounted_json(&mut value, false)?
    } else {
        rendered
    };
    let bytes = rendered.len().saturating_add(1);
    if bytes > budget.effective_bytes {
        return Err(CoreError::BudgetTooSmall {
            requested_bytes: budget.effective_bytes,
            minimum_bytes: bytes,
        });
    }
    Ok(rendered)
}

/// Compact responses carry no transport accounting: they exist to be read,
/// and the full view remains the auditable contract. The byte ceiling still
/// holds.
fn render_compact_json(value: &Value, pretty: bool, ctx: &InvocationContext) -> Result<String> {
    let compact = prog_core::compact_view(value);
    let budget = ctx.disclosure.effective_bytes;
    let mut rendered = if pretty {
        serde_json::to_string_pretty(&compact)?
    } else {
        serde_json::to_string(&compact)?
    };
    if pretty && rendered.len().saturating_add(1) > budget {
        rendered = serde_json::to_string(&compact)?;
    }
    let bytes = rendered.len().saturating_add(1);
    if bytes > budget {
        return Err(CoreError::BudgetTooSmall {
            requested_bytes: budget,
            minimum_bytes: bytes,
        });
    }
    Ok(rendered)
}

/// Final transport accounting, after all model-visible metadata is attached.
/// Classification remains in core; this layer supplies actual serialized sizes.
fn render_accounted_json(value: &mut Value, pretty: bool) -> Result<String> {
    let original_verdict: Option<prog_core::DisclosureVerdict> = value
        .get("disclosure_verdict")
        .filter(|_| value.get("summary").is_some_and(Value::is_object))
        .map(|verdict| serde_json::from_value(verdict.clone()))
        .transpose()?;
    let mut conservative_ratio = f64::INFINITY;
    for iteration in 0..24 {
        let rendered = if pretty {
            serde_json::to_string_pretty(value)?
        } else {
            serde_json::to_string(value)?
        };
        // stdout writes exactly one trailing newline, including in compact mode.
        let bytes = rendered.len().saturating_add(1) as u64;
        let mut unchanged = value["disclosure_budget"]["actual_bytes"] == json!(bytes);
        value["disclosure_budget"]["actual_bytes"] = json!(bytes);
        if let Some(original) = &original_verdict {
            let mut verdict = prog_core::DisclosureVerdict::for_baseline(original.baseline, bytes);
            if let Some(ratio) = verdict.ratio {
                // Let integer field widths settle first. If the ratio's own
                // width then oscillates, pin its smaller recent display value;
                // the classification and byte counters still use exact bytes.
                if iteration >= 8 {
                    conservative_ratio = conservative_ratio.min(ratio);
                }
                if iteration >= 16 {
                    verdict.ratio = Some(conservative_ratio);
                }
            }
            let verdict = serde_json::to_value(verdict)?;
            let tokens = bytes.saturating_add(3) / 4;
            unchanged &= value["disclosure_verdict"] == verdict
                && value["summary"]["envelope_bytes"] == json!(bytes)
                && value["summary"]["estimated_envelope_tokens"] == json!(tokens);
            value["disclosure_verdict"] = verdict;
            value["summary"]["envelope_bytes"] = json!(bytes);
            value["summary"]["estimated_envelope_tokens"] = json!(tokens);
        }
        if unchanged {
            return Ok(rendered);
        }
    }
    Err(CoreError::Storage(
        "delivered response accounting did not converge".to_string(),
    ))
}

#[cfg(test)]
mod invocation_context_tests {
    use super::*;

    fn assert_delivered_accounting(rendered: &str) -> Value {
        let value: Value = serde_json::from_str(rendered).unwrap();
        let bytes = rendered.len() as u64 + 1;
        assert_eq!(value["disclosure_budget"]["actual_bytes"], bytes);
        assert_eq!(value["summary"]["envelope_bytes"], bytes);
        assert_eq!(
            value["summary"]["estimated_envelope_tokens"],
            bytes.div_ceil(4)
        );
        assert_eq!(value["disclosure_verdict"]["envelope_bytes"], bytes);
        let verdict: prog_core::DisclosureVerdict =
            serde_json::from_value(value["disclosure_verdict"].clone()).unwrap();
        let expected = prog_core::DisclosureVerdict::for_baseline(verdict.baseline, bytes);
        assert_eq!(verdict.result, expected.result);
        if let (Some(actual), Some(expected)) = (verdict.ratio, expected.ratio) {
            assert!(actual <= expected);
            // A ratio-width cycle can change the denominator by a few bytes.
            // Its lower display bound must still be close to the exact ratio.
            let source = verdict.baseline.unwrap().bytes as f64;
            assert!(actual >= source / (bytes + 4) as f64 - 0.01);
        }
        value
    }

    #[test]
    fn delivered_accounting_converges_across_digit_ratio_and_threshold_boundaries() {
        // Sweep lengths around decimal width boundaries and ratios around 1,
        // 1.25, 10, and 100. The count must include all self-referential fields.
        for pretty in [false, true] {
            for padding in [0, 300, 400, 9_300, 9_400] {
                for source_bytes in [
                    0, 999, 1_000, 1_249, 1_250, 9_999, 10_000, 12_499, 12_500, 100_000,
                ] {
                    let mut value = json!({
                        "summary": {"envelope_bytes": 0, "estimated_envelope_tokens": 0},
                        "disclosure_verdict": prog_core::DisclosureVerdict::for_sizes(source_bytes, 0),
                        "disclosure_budget": {"actual_bytes": 0},
                        "data_preview": "x".repeat(padding),
                    });
                    assert_delivered_accounting(
                        &render_accounted_json(&mut value, pretty).unwrap(),
                    );
                }
            }
        }
    }

    #[test]
    fn pretty_formatting_can_change_a_savings_verdict() {
        let ctx = InvocationContext::new(
            effective_disclosure_budget(Some(16_384), None, "flag").unwrap(),
        );
        let value = json!({
            "summary": {"envelope_bytes": 0, "estimated_envelope_tokens": 0},
            "disclosure_verdict": prog_core::DisclosureVerdict::for_sizes(1_700, 0),
            "data_preview": vec![0; 180],
        });
        let compact =
            assert_delivered_accounting(&render_budgeted_json(value.clone(), false, &ctx).unwrap());
        let pretty = assert_delivered_accounting(&render_budgeted_json(value, true, &ctx).unwrap());
        assert_eq!(compact["disclosure_verdict"]["result"], "bounded_win");
        assert_eq!(pretty["disclosure_verdict"]["result"], "raw_cheaper");
    }

    #[test]
    fn pretty_fallback_reaccounts_the_actual_compact_response() {
        let ctx =
            InvocationContext::new(effective_disclosure_budget(Some(2_048), None, "flag").unwrap());
        let value = json!({
            "summary": {"envelope_bytes": 0, "estimated_envelope_tokens": 0},
            "disclosure_verdict": prog_core::DisclosureVerdict::for_sizes(3_072, 0),
            "data_preview": vec![0; 240],
        });
        let rendered = render_budgeted_json(value, true, &ctx).unwrap();
        assert!(
            !rendered.contains('\n'),
            "fixture must require compact fallback"
        );
        assert!(rendered.len() < 2_048);
        assert_delivered_accounting(&rendered);
    }

    #[test]
    fn two_contexts_hold_independent_disclosure_budgets() {
        // Two InvocationContexts with different disclosure budgets coexist in
        // one process and each renders through its own budget. This is
        // impossible with the former process-global singletons, which shared
        // one budget across every invocation (#184 acceptance).
        let small =
            InvocationContext::new(effective_disclosure_budget(Some(1024), None, "flag").unwrap());
        let large = InvocationContext::new(
            effective_disclosure_budget(Some(40_000), None, "flag").unwrap(),
        );

        assert_eq!(small.disclosure.source, "flag");
        assert_eq!(large.disclosure.source, "flag");
        assert_ne!(
            small.disclosure.effective_bytes,
            large.disclosure.effective_bytes
        );
        assert_eq!(
            small.max_envelope_bytes(),
            small.disclosure.effective_bytes - BUDGET_METADATA_RESERVE_BYTES,
        );
        assert!(small.max_envelope_bytes() < large.max_envelope_bytes());

        // Rendering through each context uses that context's own budget, not a
        // shared ambient one.
        let small_value: Value = serde_json::from_str(
            &render_budgeted_json(json!({"result": "ok"}), false, &small).unwrap(),
        )
        .unwrap();
        let large_value: Value = serde_json::from_str(
            &render_budgeted_json(json!({"result": "ok"}), false, &large).unwrap(),
        )
        .unwrap();
        assert_eq!(
            small_value["disclosure_budget"]["effective_bytes"],
            small.disclosure.effective_bytes
        );
        assert_eq!(
            large_value["disclosure_budget"]["effective_bytes"],
            large.disclosure.effective_bytes
        );
        assert_ne!(
            small_value["disclosure_budget"]["effective_bytes"],
            large_value["disclosure_budget"]["effective_bytes"]
        );
    }
}

#[cfg(test)]
mod capture_lifecycle_tests {
    use super::*;
    use crate::commands::mcp_task::{
        mcp_task_result_unavailable, record_mcp_task_unavailable_observation,
    };

    fn provenance(adapter: Value) -> CallProvenance {
        let mut extra = Extra::new();
        extra.insert("adapter".to_string(), adapter);
        CallProvenance {
            source_call_id: "call_test".to_string(),
            cache_key: None,
            captured_at: "2026-07-13T00:00:00Z".to_string(),
            status: None,
            duration_ms: None,
            extra,
        }
    }

    #[test]
    fn cli_stdout_truncation_cannot_be_marked_recoverable() {
        let provenance = provenance(json!({
            "stdout_bytes": 100,
            "stderr_bytes": 20,
            "stdout_truncated": true,
            "stderr_truncated": false,
            "diagnostics": {"stderr": {"byte_count": 20}}
        }));
        let (availability, capture) = adapter_capture(
            Some(&provenance),
            &json!({"format": "text", "byte_count": 64, "truncated": true}),
            90,
            true,
            false,
        );

        assert_eq!(availability, EvidenceAvailability::CaptureTruncated);
        assert_eq!(capture.total_bytes, Some(120));
        assert_eq!(capture.captured_bytes, 84);
        assert!(!capture.can_prove_absence);
        assert_eq!(capture.affected.len(), 1);
        assert_eq!(capture.affected[0].scope, "stdout");
        assert_eq!(capture.affected[0].total_bytes, Some(100));
        assert_eq!(capture.affected[0].captured_bytes, 64);
    }

    #[test]
    fn byte_limit_marks_a_truncated_run_stream_incomplete() {
        let stdout = RunCapture {
            stream: "stdout",
            bytes: vec![b'x'; 64],
            total_bytes: 100,
            truncated: true,
            gap: None,
        };
        let stderr = RunCapture {
            stream: "stderr",
            bytes: Vec::new(),
            total_bytes: 0,
            truncated: false,
            gap: None,
        };
        let (availability, capture) = run_capture_completeness(
            &stdout,
            &stderr,
            64,
            false,
            &RunProcessStatus::Exited {
                success: true,
                code: Some(0),
                signal: None,
            },
        );

        assert_eq!(availability, EvidenceAvailability::CaptureTruncated);
        assert_eq!(capture.stop_reason, CaptureStopReason::ByteLimit);
        assert_eq!(
            capture.affected[0].stop_reason,
            CaptureStopReason::ByteLimit
        );
        assert!(!capture.can_prove_absence);
    }

    #[test]
    fn cli_stderr_truncation_uses_diagnostic_capture_accounting() {
        let provenance = provenance(json!({
            "stdout_bytes": 20,
            "stderr_bytes": 100,
            "stdout_truncated": false,
            "stderr_truncated": true,
            "diagnostics": {"stderr": {"byte_count": 64, "truncated": true}}
        }));
        let (availability, capture) =
            adapter_capture(Some(&provenance), &json!({"ok": true}), 90, true, false);

        assert_eq!(availability, EvidenceAvailability::CaptureTruncated);
        assert_eq!(capture.total_bytes, Some(120));
        assert_eq!(capture.captured_bytes, 84);
        assert!(!capture.can_prove_absence);
        assert_eq!(capture.affected.len(), 1);
        assert_eq!(capture.affected[0].scope, "stderr");
        assert_eq!(capture.affected[0].total_bytes, Some(100));
        assert_eq!(capture.affected[0].captured_bytes, 64);
    }

    #[test]
    fn mcp_truncation_retains_its_known_total() {
        let provenance = provenance(json!({
            "server_command": ["mcp-server"],
            "response_bytes": 4096,
            "truncated": true
        }));
        let (availability, capture) = adapter_capture(
            Some(&provenance),
            &json!({"preview": "..."}),
            128,
            true,
            false,
        );

        assert_eq!(availability, EvidenceAvailability::CaptureTruncated);
        assert_eq!(capture.total_bytes, Some(4096));
        assert_eq!(capture.captured_bytes, 4096);
        assert_eq!(capture.stored_bytes, 128);
        assert_eq!(capture.stop_reason, CaptureStopReason::StorageLimit);
        assert_eq!(capture.affected[0].total_bytes, Some(4096));
        assert!(!capture.can_prove_absence);
    }

    #[test]
    fn record_capture_marks_windowed_persisted_payloads_non_exhaustive() {
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let payload = RawPayload::new(json!({
            "format": "text",
            "head": ["error first"],
            "tail": ["last"],
            "line_count": 21,
            "byte_count": 128,
            "truncated": false,
        }))
        .redact(&RedactionPolicy::default())
        .payload;
        let payload_hash = store.put_payload(&payload).unwrap();
        let observation_id = record_capture(
            &store,
            payload_hash,
            EvidenceAvailability::Recoverable,
            CaptureCompleteness::complete(128),
            "same-invocation".to_string(),
            "fixture".to_string(),
            "read".to_string(),
            Some("fixture".to_string()),
            SelectionCoverage {
                scopes: vec!["/".to_string()],
                exhaustive: true,
                extra: Extra::new(),
            },
            None,
            None,
            false,
            Some("cli".to_string()),
            None,
            None,
            None,
            prog_core::SourceValidity::ConfirmedUnchanged,
        )
        .unwrap();
        let observation = store.get_observation(&observation_id).unwrap().unwrap();
        assert!(!observation.capture.can_prove_absence);
        assert_eq!(
            observation.capture.stop_reason,
            CaptureStopReason::DerivationWindowed
        );
        assert!(observation.capture.affected.iter().any(|scope| {
            scope.scope == "payload" && scope.stop_reason == CaptureStopReason::DerivationWindowed
        }));
    }

    #[test]
    fn evidence_ref_without_an_observation_fails_closed() {
        let value = json!({"status": "unknown"});
        let reference = evidence_ref(EvidenceRefInput {
            source_id: "test",
            operation: "read",
            cursor: None,
            path: "/status",
            value: &value,
            observation: None,
            provenance: None,
            cache: None,
            omitted: &[],
            redacted_paths: 0,
        });

        assert_eq!(reference.availability, EvidenceAvailability::Unavailable);
        assert_eq!(
            reference.capture.stop_reason,
            CaptureStopReason::Unavailable
        );
        assert!(!reference.capture.can_prove_absence);
    }

    #[test]
    fn unavailable_mcp_task_result_is_durable_but_cannot_claim_completion() {
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path()).unwrap();
        let profile: SourceProfile = serde_json::from_value(json!({
            "schema": SOURCE_PROFILE_SCHEMA,
            "id": "task_source",
            "kind": "mcp"
        }))
        .unwrap();
        let output = record_mcp_task_unavailable_observation(
            &store,
            &profile,
            "mcp_task.result",
            &CoreError::McpProtocol {
                operation: "tasks/result".to_string(),
                message: "task expired".to_string(),
                preview: json!({"code": -32002}),
            },
            "external-task-42",
            None,
        )
        .unwrap();

        assert_eq!(output.availability, EvidenceAvailability::Unavailable);
        assert_eq!(output.payload["status"], "unavailable");
        assert_eq!(output.payload["error"]["kind"], "mcp_protocol");

        let observation = store
            .get_observation(&output.observation_id)
            .unwrap()
            .unwrap();
        assert_eq!(observation.availability, EvidenceAvailability::Unavailable);
        assert_eq!(observation.status.as_deref(), Some("unavailable"));
        assert_eq!(
            observation.capture.stop_reason,
            CaptureStopReason::Unavailable
        );
        assert!(!observation.capture.can_prove_absence);
        let task_reference = observation.lineage.extra["mcp_task_ref"].as_str().unwrap();
        assert!(task_reference.starts_with("sha256:"));
        assert!(!task_reference.contains("external-task-42"));

        let evaluation = evaluate_obligation(
            &store,
            VerificationObligation {
                schema: VERIFICATION_SCHEMA.to_string(),
                id: "task-result".to_string(),
                session_id: "session-1".to_string(),
                required: true,
                intended_check: "retrieve task result".to_string(),
                required_scope: "target".to_string(),
                declared_by: ObligationDeclarer::User,
                expected_operation: Some(VerificationOperation::SourceOperation(
                    "mcp_task.result".to_string(),
                )),
                required_state: VerificationStateRelationship::Any,
                advisory_actions: Vec::new(),
                comparison_family: None,
                origin_observation_id: None,
                expected_absent_fingerprint: None,
                evidence_observation_id: Some(output.observation_id),
                created_at: "2026-07-17T00:00:00Z".to_string(),
                extra: Extra::new(),
            },
        )
        .unwrap();
        assert_eq!(evaluation.status, VerificationStatus::Unverifiable);
        assert_eq!(
            evaluation.reasons,
            vec!["the evidence payload is no longer available".to_string()]
        );
    }

    #[test]
    fn only_mcp_result_retrieval_failures_become_unavailable_evidence() {
        assert!(mcp_task_result_unavailable(&CoreError::McpTimeout {
            operation: "tasks/result".to_string(),
            timeout_ms: 1,
        }));
        assert!(mcp_task_result_unavailable(&CoreError::McpTransport {
            operation: "tasks/result".to_string(),
            message: "connection closed".to_string(),
        }));
        assert!(mcp_task_result_unavailable(&CoreError::McpProtocol {
            operation: "tasks/result".to_string(),
            message: "task expired".to_string(),
            preview: Value::Null,
        }));
        assert!(!mcp_task_result_unavailable(&CoreError::BadArgs {
            operation: "mcp-task".to_string(),
            reason: "invalid task reference".to_string(),
        }));
    }

    #[test]
    fn refresh_warning_requires_an_expired_cache_budget() {
        let fresh = CacheInfo {
            status: CacheStatus::Hit,
            ttl_seconds: Some(60),
            expires_at: None,
            age_seconds: Some(59),
            refresh_after_seconds: None,
        };
        let expired = CacheInfo {
            age_seconds: Some(60),
            refresh_after_seconds: None,
            ..fresh.clone()
        };

        assert!(!cache_is_stale(Some(&fresh)));
        assert!(cache_is_stale(Some(&expired)));
        assert!(!cache_is_stale(None));
    }

    fn section(lines: &[&str]) -> RunFailureSection {
        RunFailureSection {
            kind: "test",
            stream: "stdout",
            line_start: 1,
            line_end: lines.len(),
            lines: lines.iter().map(|line| (*line).to_string()).collect(),
            reason: "test failure".to_string(),
            priority: 90,
        }
    }

    #[test]
    fn rerun_emitters_escape_identities_and_label_exactness_conservatively() {
        let go = go_test_target_actions(
            &[
                "go".to_string(),
                "test".to_string(),
                "-run".to_string(),
                "old".to_string(),
                "./pkg".to_string(),
            ],
            &[section(&[
                "--- FAIL: TestÜnicode[case].x/child+value (0.00s)",
                "FAIL\t./pkg\t0.003s",
            ])],
            &["affected".to_string()],
        );
        assert_eq!(go.len(), 1);
        assert_eq!(go[0].exactness, Some(prog_core::ActionExactness::Exact));
        assert_eq!(
            go[0].argv,
            Some(vec![
                "go".to_string(),
                "test".to_string(),
                "./pkg".to_string(),
                "-run".to_string(),
                "^TestÜnicode\\[case\\]\\.x$/^child\\+value$".to_string(),
            ])
        );
        assert_eq!(go[0].does_not_satisfy, vec!["affected"]);

        let cargo_exact = cargo_test_target_actions(
            &[
                "cargo".to_string(),
                "test".to_string(),
                "--test".to_string(),
                "integration".to_string(),
            ],
            &[section(&["test crate::quoted_name ... FAILED"])],
            &[],
        );
        assert_eq!(
            cargo_exact[0].exactness,
            Some(prog_core::ActionExactness::Exact)
        );
        assert_eq!(
            cargo_exact[0].argv,
            Some(vec![
                "cargo".to_string(),
                "test".to_string(),
                "--test".to_string(),
                "integration".to_string(),
                "crate::quoted_name".to_string(),
                "--".to_string(),
                "--exact".to_string(),
            ])
        );

        let cargo_filter = cargo_test_target_actions(
            &["cargo".to_string(), "test".to_string()],
            &[section(&[
                "test duplicate_name ... FAILED",
                "test duplicate_name ... FAILED",
            ])],
            &[],
        );
        assert_eq!(cargo_filter.len(), 1);
        assert_eq!(
            cargo_filter[0].exactness,
            Some(prog_core::ActionExactness::Filter)
        );

        let exact_jest = jest_vitest_target_actions(
            &["jest".to_string()],
            &[section(&[
                "FAIL src/math.test.ts",
                "  ✕ handles \"quoted\" [case] (5 ms)",
            ])],
            &[],
        );
        assert_eq!(
            exact_jest[0].exactness,
            Some(prog_core::ActionExactness::Exact)
        );
        assert_eq!(
            exact_jest[0].argv,
            Some(vec![
                "jest".to_string(),
                "src/math.test.ts".to_string(),
                "--testNamePattern".to_string(),
                "^handles \"quoted\" \\[case\\]$".to_string(),
            ])
        );

        let filtered_vitest = jest_vitest_target_actions(
            &["vitest".to_string()],
            &[section(&["  ✕ only a name (4 ms)"])],
            &[],
        );
        assert_eq!(
            filtered_vitest[0].exactness,
            Some(prog_core::ActionExactness::Filter)
        );

        let approximate_jest = jest_vitest_target_actions(
            &["jest".to_string()],
            &[section(&["FAIL src/whole-file.test.ts"])],
            &[],
        );
        assert_eq!(
            approximate_jest[0].exactness,
            Some(prog_core::ActionExactness::Approximate)
        );
    }

    #[test]
    fn rerun_emitters_reject_ambiguous_or_option_like_identities() {
        let go = go_test_target_actions(
            &["go".to_string(), "test".to_string(), "./...".to_string()],
            &[section(&["--- FAIL: -not-a-test (0.00s)"])],
            &[],
        );
        assert!(go.is_empty());

        let ambiguous_go_package = go_test_target_actions(
            &["go".to_string(), "test".to_string()],
            &[section(&[
                "--- FAIL: TestOne (0.00s)",
                "FAIL\t./first\t0.003s",
                "FAIL\t./second\t0.004s",
            ])],
            &[],
        );
        assert!(ambiguous_go_package.is_empty());

        let cargo = cargo_test_target_actions(
            &["cargo".to_string(), "test".to_string()],
            &[section(&["test -not-a-filter ... FAILED"])],
            &[],
        );
        assert!(cargo.is_empty());

        let store_dir = tempfile::tempdir().unwrap();
        let unknown_tool = targeted_rerun_actions(
            &Store::open(store_dir.path()).unwrap(),
            &["jest-30".to_string()],
            &[section(&["FAIL src/file.test.ts"])],
        );
        assert!(unknown_tool.is_empty());
    }
}
