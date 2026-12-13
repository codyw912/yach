//! Headless driver (`yach run`): a second, non-interactive client over the
//! same `ClientEvent`/`BackendEvent` channels the TUI uses. Streams
//! progress to stderr, emits exactly one outcome JSON document on stdout
//! (or to a file), and maps outcomes to stable exit codes.
//!
//! Design: `docs/project/specs/2026-07-26-headless-driver-design.md`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use yach_backend::{
    ActiveModelTarget, ExtensionPackageRoot, ExtensionPackageRootLoader, ProviderConfig,
    ProviderConnectionRuntime, RunnerConfig, SessionEvent, SessionLog,
    estimate_current_context_tokens, fresh_session_id, project_session_log_dir,
    run_native_loop_with_negotiated_capabilities, session_log_path_in,
};
use yach_proto::{
    ApprovalMode, BackendEvent, ClientEvent, Handshake, NegotiatedCapabilities, PromptOutcome,
    ServerEvent, accept_prompt_attempt_sequence, default_ui_handshake, truncate_utf8_suffix,
};

pub(crate) const EXIT_COMPLETED: u8 = 0;
pub(crate) const EXIT_TURN_FAILED: u8 = 1;
pub(crate) const EXIT_SETUP_ERROR: u8 = 2;
pub(crate) const EXIT_APPROVAL_REQUIRED: u8 = 3;
pub(crate) const EXIT_TIMEOUT: u8 = 4;

const DEFAULT_TURN_TIMEOUT_SECS: u64 = 600;
/// After cancelling a turn (timeout or approval refusal), wait this long
/// for the backend to acknowledge with `PromptFinished` before moving on.
const CANCEL_DRAIN: Duration = Duration::from_secs(5);
const FULL_ACCESS_SELECTION_TIMEOUT: Duration = Duration::from_secs(5);
const EXTENSION_ACTIVATION_WAIT: Duration = Duration::from_secs(10);

const OUTCOME_SCHEMA: &str = "yach-run-outcome/1";
const RETRY_RESET_MARKER: &str = "[retry reset]";
const INVALID_PROMPT_ATTEMPT_RESET_MESSAGE: &str =
    "protocol-state failure: invalid prompt attempt reset";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunOptions {
    pub prompts: Vec<String>,
    pub project_root: Option<PathBuf>,
    pub session_path: Option<PathBuf>,
    /// Session id continuing (or naming) a session under the user-state
    /// directory for this project; the log is loaded if it exists, so repeated
    /// invocations with the same id form one long-running headless session.
    pub session_id: Option<String>,
    /// Overrides the env-derived model (yacht substitutes `{model}` here).
    pub model: Option<String>,
    pub full_auto: bool,
    /// Reviewer id for `--auto-review`; mutually exclusive with `--full-auto`.
    pub auto_review: Option<String>,
    pub turn_timeout: Duration,
    /// `None` writes the outcome document to stdout.
    pub outcome_path: Option<PathBuf>,
    pub quiet: bool,
    /// `yach run --preset <name>` applies a preset to this session only;
    /// user state is never read for components nor written.
    pub preset: Option<yach_backend::Preset>,
}

pub(crate) fn parse_run_args(args: &[String]) -> Result<RunOptions, String> {
    let mut prompt = None;
    let mut script = None;
    let mut project_root = None;
    let mut session_path = None;
    let mut session_id = None;
    let mut model = None;
    let mut full_auto = false;
    let mut auto_review = None;
    let mut turn_timeout_secs = DEFAULT_TURN_TIMEOUT_SECS;
    let mut outcome_path = None;
    let mut quiet = false;
    let mut preset = None;

    let mut index = 0;
    let value_of = |flag: &str, args: &[String], index: usize| -> Result<String, String> {
        args.get(index + 1)
            .cloned()
            .ok_or_else(|| format!("{flag} requires a value"))
    };
    while index < args.len() {
        match args[index].as_str() {
            "--prompt" => {
                prompt = Some(value_of("--prompt", args, index)?);
                index += 2;
            }
            "--script" => {
                script = Some(PathBuf::from(value_of("--script", args, index)?));
                index += 2;
            }
            "--project-root" => {
                project_root = Some(PathBuf::from(value_of("--project-root", args, index)?));
                index += 2;
            }
            "--session-path" => {
                session_path = Some(PathBuf::from(value_of("--session-path", args, index)?));
                index += 2;
            }
            "--session" => {
                let raw = value_of("--session", args, index)?;
                if raw.contains(['/', '\\']) || raw.contains("..") || raw.is_empty() {
                    return Err(format!("--session must be a plain session id, got '{raw}'"));
                }
                session_id = Some(raw);
                index += 2;
            }
            "--model" => {
                model = Some(value_of("--model", args, index)?);
                index += 2;
            }
            "--full-auto" => {
                full_auto = true;
                index += 1;
            }
            "--auto-review" => {
                auto_review = Some(value_of("--auto-review", args, index)?);
                index += 2;
            }
            "--turn-timeout-secs" => {
                let raw = value_of("--turn-timeout-secs", args, index)?;
                turn_timeout_secs = raw
                    .parse::<u64>()
                    .ok()
                    .filter(|secs| *secs > 0)
                    .ok_or_else(|| {
                        format!("--turn-timeout-secs must be a positive integer, got '{raw}'")
                    })?;
                index += 2;
            }
            "--outcome" => {
                let raw = value_of("--outcome", args, index)?;
                outcome_path = (raw != "-").then(|| PathBuf::from(raw));
                index += 2;
            }
            "--preset" => {
                let raw = value_of("--preset", args, index)?;
                preset = Some(
                    yach_backend::Preset::parse(&raw)
                        .ok_or_else(|| format!("unknown preset '{raw}'"))?,
                );
                index += 2;
            }
            "--quiet" => {
                quiet = true;
                index += 1;
            }
            other => return Err(format!("unknown 'run' flag '{other}'")),
        }
    }

    if session_id.is_some() && session_path.is_some() {
        return Err(String::from(
            "--session and --session-path are mutually exclusive",
        ));
    }
    if full_auto && auto_review.is_some() {
        return Err(String::from(
            "--full-auto and --auto-review are mutually exclusive",
        ));
    }
    let prompts = match (prompt, script) {
        (Some(_), Some(_)) => {
            return Err(String::from("--prompt and --script are mutually exclusive"));
        }
        (None, None) => {
            return Err(String::from("'run' requires --prompt or --script"));
        }
        (Some(prompt), None) => vec![prompt],
        (None, Some(script)) => parse_script_file(&script)?,
    };

    Ok(RunOptions {
        prompts,
        project_root,
        session_path,
        session_id,
        model,
        full_auto,
        auto_review,
        turn_timeout: Duration::from_secs(turn_timeout_secs),
        outcome_path,
        preset,
        quiet,
    })
}

/// Script files are JSON Lines, one `{"prompt": "..."}` object per turn.
fn parse_script_file(path: &std::path::Path) -> Result<Vec<String>, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|error| format!("failed to read script {}: {error}", path.display()))?;
    let mut prompts = Vec::new();
    for (line_index, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line).map_err(|error| {
            format!(
                "script {} line {}: invalid JSON: {error}",
                path.display(),
                line_index + 1
            )
        })?;
        let prompt = value
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                format!(
                    "script {} line {}: expected an object with a string 'prompt' field",
                    path.display(),
                    line_index + 1
                )
            })?;
        prompts.push(String::from(prompt));
    }
    if prompts.is_empty() {
        return Err(format!("script {} contains no turns", path.display()));
    }
    Ok(prompts)
}

/// Streaming progress goes to stderr by contract (stdout carries exactly
/// the outcome JSON); routed through `Write` rather than the `eprint!`
/// macros the crate lints against.
fn stream_line(quiet: bool, line: &str) {
    if quiet {
        return;
    }
    let mut stderr = std::io::stderr();
    let _ = writeln!(stderr, "{line}");
}

fn stream_chunk(quiet: bool, chunk: &str) {
    if quiet {
        return;
    }
    let mut stderr = std::io::stderr();
    let _ = write!(stderr, "{chunk}");
    let _ = stderr.flush();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnRunOutcome {
    Completed,
    Failed,
    Timeout,
    ApprovalRequired,
    Skipped,
}

impl TurnRunOutcome {
    /// Per-turn outcome label; approval refusal is a failure at turn
    /// granularity (the overall outcome carries `approval_required`).
    fn turn_label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed | Self::ApprovalRequired => "failed",
            Self::Timeout => "timeout",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug)]
struct TurnRun {
    prompt: String,
    outcome: TurnRunOutcome,
    failure_reason: Option<String>,
    response: String,
    duration_ms: u64,
}

fn headless_negotiated_capabilities(
    provider_connections_available: bool,
) -> NegotiatedCapabilities {
    let backend_handshake = Handshake::new(
        "yach-native-headless",
        super::native_backend_capabilities(provider_connections_available),
    );
    NegotiatedCapabilities::from_handshakes(&default_ui_handshake(), &backend_handshake)
}

/// Runs the headless session end to end; returns the process exit code.
/// Setup errors are handled by the caller before this point — from here on
/// an outcome document is always emitted.
#[expect(
    clippy::too_many_arguments,
    reason = "trace is the same optional sink the TUI already threads; bundling would only rename the argument list"
)]
pub(crate) fn run_headless_command(
    options: &RunOptions,
    provider: Option<ProviderConfig>,
    provider_connections: Option<Arc<dyn ProviderConnectionRuntime>>,
    layers: &super::ModelOverrideLayers,
    extension_package_roots: Vec<ExtensionPackageRoot>,
    extension_package_root_loader: Option<ExtensionPackageRootLoader>,
    catalog_refresh: std::sync::mpsc::Receiver<String>,
    trace: Option<&yach_trace::TraceSink>,
) -> u8 {
    let project_root = options
        .project_root
        .clone()
        .or_else(|| std::env::current_dir().ok());
    let session_path = if let Some(session_path) = options.session_path.clone() {
        session_path
    } else {
        let Some(project_root) = project_root.as_deref() else {
            stream_line(false, "error=unable to resolve the current project");
            return EXIT_SETUP_ERROR;
        };
        let session_dir = match project_session_log_dir(project_root) {
            Ok(path) => path,
            Err(error) => {
                stream_line(
                    false,
                    &format!("error=failed to resolve session storage: {error}"),
                );
                return EXIT_SETUP_ERROR;
            }
        };
        let session_id = options.session_id.clone().unwrap_or_else(fresh_session_id);
        session_log_path_in(&session_dir, &session_id)
    };

    // `--preset` makes this session ephemeral: no first-run apply, no user
    // state writes; the config is still loaded once for unknown-component
    // warnings. Without it, the first-run `full` apply runs.
    let components = match options.preset {
        Some(preset) => {
            super::warn_unknown_config_components();
            yach_backend::ComponentSet::from_preset(preset)
        }
        None => super::first_run_session_components(),
    };
    let extension_package_root_loader = match options.preset {
        Some(preset) => Some(super::ephemeral_loader(preset)),
        None => extension_package_root_loader,
    };

    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        stream_line(false, "error=failed to create tokio runtime");
        return EXIT_SETUP_ERROR;
    };

    let startup_model_override = options.model.as_ref().and_then(|_| {
        provider.as_ref().map(|provider| ActiveModelTarget {
            provider: provider.provider_label().to_owned(),
            connection_id: provider
                .connection_id
                .clone()
                .unwrap_or_else(yach_connections::ConnectionId::environment),
            connection_key: provider.connection_key.clone(),
            model: provider.model.clone(),
        })
    });
    let fallback_model = provider.as_ref().map_or_else(
        || String::from("unresolved"),
        |provider| provider.model.clone(),
    );
    let started = Instant::now();
    #[cfg(feature = "bench")]
    let scripted_script = if std::env::var("YACH_RIG_PROVIDER").as_deref() == Ok("scripted") {
        match super::load_bench_script() {
            Ok(script) => Some(script),
            Err(message) => {
                stream_line(false, &format!("error={message}"));
                return EXIT_SETUP_ERROR;
            }
        }
    } else {
        None
    };
    let wait_for_extensions =
        !extension_package_roots.is_empty() || extension_package_root_loader.is_some();
    let turns = runtime.block_on(async {
        let (client_tx, client_rx) = mpsc::unbounded_channel();
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        let negotiated = headless_negotiated_capabilities(provider_connections.is_some());
        let config = RunnerConfig {
            components,
            session_path: session_path.clone(),
            project_root: project_root.clone(),
            provider,
            startup_model_override,
            provider_setup_error: None,
            extension_package_roots,
            extension_package_root_loader,
            trace: trace.cloned(),
            catalog_refresh: Some(catalog_refresh),
            model_discovery: None,
            provider_connections,
        };
        #[cfg(feature = "bench")]
        let backend_handle = if let Some(script) = scripted_script {
            tokio::spawn(yach_backend::run_native_loop_with_scripted_provider(
                client_rx, backend_tx, config, script,
            ))
        } else {
            tokio::spawn(run_native_loop_with_negotiated_capabilities(
                client_rx, backend_tx, config, negotiated,
            ))
        };
        #[cfg(not(feature = "bench"))]
        let backend_handle = tokio::spawn(run_native_loop_with_negotiated_capabilities(
            client_rx, backend_tx, config, negotiated,
        ));
        let mut extension_activation = ExtensionActivationWait::Pending;
        let (turns, active_model, setup_error) =
            match prepare_model(&client_tx, &mut backend_rx, &mut extension_activation).await {
                Ok(target) => {
                    let activation = if wait_for_extensions {
                        match extension_activation {
                            ExtensionActivationWait::Succeeded => Ok(()),
                            ExtensionActivationWait::Failed(message) => Err(message),
                            ExtensionActivationWait::Pending => {
                                wait_for_extension_activation(&mut backend_rx).await
                            }
                        }
                    } else {
                        Ok(())
                    };
                    match activation {
                        Ok(()) => {
                            let turns = drive_turns(&client_tx, &mut backend_rx, options).await;
                            (turns, target.model_id, false)
                        }
                        Err(message) => {
                            stream_line(false, &format!("error={message}"));
                            (
                                failed_setup_turns(&options.prompts, &message),
                                target.model_id,
                                true,
                            )
                        }
                    }
                }
                Err(message) => (
                    failed_setup_turns(&options.prompts, &message),
                    fallback_model,
                    false,
                ),
            };
        // Closing the client channel ends the loop; awaiting it flushes
        // pending session events to disk before the log is read back.
        drop(client_tx);
        let _ = backend_handle.await;
        (turns, active_model, setup_error)
    });

    let (turns, active_model, setup_error) = turns;
    let profile = super::resolve_model_profile(layers, "unknown", &active_model);
    let resolved_output_budget =
        yach_catalog::effective_output_budget(&profile, layers.env.max_tokens);
    let log = SessionLog::load_from_file(&session_path).ok();
    let outcome_json = build_outcome_document(
        &turns,
        log.as_ref(),
        &active_model,
        &session_path,
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        &profile,
        &resolved_output_budget,
    );
    // stdout is line-oriented machine output (consumers read the final
    // non-empty line), so the document is compact there; the --outcome
    // file is a human-inspectable artifact and stays pretty-printed.
    let written = if let Some(path) = options.outcome_path.as_ref() {
        std::fs::write(path, format!("{outcome_json:#}\n"))
            .map_err(|error| format!("failed to write outcome to {}: {error}", path.display()))
    } else {
        let mut stdout = std::io::stdout();
        writeln!(stdout, "{outcome_json}")
            .and_then(|()| stdout.flush())
            .map_err(|error| format!("failed to write outcome to stdout: {error}"))
    };
    if let Err(message) = written {
        stream_line(false, &format!("error={message}"));
        return EXIT_SETUP_ERROR;
    }

    headless_exit_code(&turns, setup_error)
}

/// Sum provider-reported usage across the log's assistant entries.
/// Returns (input, output, reported) where `reported` is false when no
/// entry carried usage (the integers are then honest zeros, flagged in
/// evidence extras rather than silently estimated).
fn sum_log_usage(log: Option<&SessionLog>) -> (u64, u64, bool) {
    let mut input: u64 = 0;
    let mut output: u64 = 0;
    let mut reported = false;
    for event in log.map(|log| log.events.as_slice()).unwrap_or_default() {
        if let SessionEvent::EntryAppended {
            provider: Some(metadata),
            ..
        } = event
            && let Some(usage) = metadata.usage
        {
            reported = true;
            input = input.saturating_add(usage.input_tokens.unwrap_or(0));
            output = output.saturating_add(usage.output_tokens.unwrap_or(0));
        }
    }
    (input, output, reported)
}

/// The stopping turn's outcome, or `Completed` when every turn completed.
fn overall_outcome(turns: &[TurnRun]) -> TurnRunOutcome {
    turns
        .iter()
        .map(|turn| turn.outcome)
        .find(|outcome| !matches!(outcome, TurnRunOutcome::Completed | TurnRunOutcome::Skipped))
        .unwrap_or(TurnRunOutcome::Completed)
}

fn headless_exit_code(turns: &[TurnRun], setup_error: bool) -> u8 {
    if setup_error {
        return EXIT_SETUP_ERROR;
    }
    match overall_outcome(turns) {
        TurnRunOutcome::Completed => EXIT_COMPLETED,
        TurnRunOutcome::ApprovalRequired => EXIT_APPROVAL_REQUIRED,
        TurnRunOutcome::Timeout => EXIT_TIMEOUT,
        TurnRunOutcome::Failed | TurnRunOutcome::Skipped => EXIT_TURN_FAILED,
    }
}

fn failed_setup_turns(prompts: &[String], message: &str) -> Vec<TurnRun> {
    prompts
        .iter()
        .enumerate()
        .map(|(index, prompt)| TurnRun {
            prompt: prompt.clone(),
            outcome: if index == 0 {
                TurnRunOutcome::Failed
            } else {
                TurnRunOutcome::Skipped
            },
            failure_reason: (index == 0).then(|| message.to_owned()),
            response: String::new(),
            duration_ms: 0,
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExtensionActivationWait {
    Pending,
    Succeeded,
    Failed(String),
}

fn extension_activation_from_status(message: &str) -> Option<Result<(), String>> {
    if message.starts_with("extension_background_activation_finished") {
        Some(Ok(()))
    } else if message.starts_with("extension_background_activation_failed")
        || message.starts_with("extension_manifest_scan_failed")
    {
        Some(Err(message.to_owned()))
    } else {
        None
    }
}

async fn wait_for_extension_activation(
    backend_rx: &mut mpsc::UnboundedReceiver<BackendEvent>,
) -> Result<(), String> {
    let deadline = Instant::now() + EXTENSION_ACTIVATION_WAIT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(String::from(
                "timed out waiting for extension background activation",
            ));
        }
        let event = tokio::time::timeout(remaining, backend_rx.recv())
            .await
            .map_err(|_| String::from("timed out waiting for extension background activation"))?
            .ok_or_else(|| String::from("backend channel closed during extension activation"))?;
        let BackendEvent::Server(ServerEvent::StatusUpdated { message }) = event else {
            continue;
        };
        if let Some(result) = extension_activation_from_status(&message) {
            return result;
        }
    }
}

async fn prepare_model(
    client_tx: &mpsc::UnboundedSender<ClientEvent>,
    backend_rx: &mut mpsc::UnboundedReceiver<BackendEvent>,
    extension_activation: &mut ExtensionActivationWait,
) -> Result<yach_proto::ModelTarget, String> {
    client_tx
        .send(ClientEvent::FirstRenderCompleted)
        .map_err(|_| String::from("backend channel closed before model resolution"))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(String::from("timed out resolving the session model"));
        }
        let event = tokio::time::timeout(remaining, backend_rx.recv())
            .await
            .map_err(|_| String::from("timed out resolving the session model"))?
            .ok_or_else(|| String::from("backend channel closed during model resolution"))?;
        let BackendEvent::Server(event) = event else {
            continue;
        };
        match event {
            ServerEvent::ModelActivationFinished(result) if result.session_activated => {
                return Ok(result.target);
            }
            ServerEvent::ModelActivationFinished(result) => {
                return Err(result
                    .message
                    .unwrap_or_else(|| String::from("model activation failed")));
            }
            ServerEvent::ModelSelectionRequired { reason, .. } => {
                return Err(format!("model selection required: {reason:?}"));
            }
            ServerEvent::StatusUpdated { message } => {
                if let Some(result) = extension_activation_from_status(&message) {
                    *extension_activation = match result {
                        Ok(()) => ExtensionActivationWait::Succeeded,
                        Err(message) => ExtensionActivationWait::Failed(message),
                    };
                }
            }
            _ => {}
        }
    }
}

async fn drive_turns(
    client_tx: &mpsc::UnboundedSender<ClientEvent>,
    backend_rx: &mut mpsc::UnboundedReceiver<BackendEvent>,
    options: &RunOptions,
) -> Vec<TurnRun> {
    if options.full_auto
        && let Err(message) = select_full_access(client_tx, backend_rx).await
    {
        return options
            .prompts
            .iter()
            .enumerate()
            .map(|(index, prompt)| TurnRun {
                prompt: prompt.clone(),
                outcome: if index == 0 {
                    TurnRunOutcome::Failed
                } else {
                    TurnRunOutcome::Skipped
                },
                failure_reason: (index == 0).then(|| message.clone()),
                response: String::new(),
                duration_ms: 0,
            })
            .collect();
    }
    if let Some(reviewer_id) = &options.auto_review
        && let Err(message) = select_auto_review(client_tx, backend_rx, reviewer_id).await
    {
        return options
            .prompts
            .iter()
            .enumerate()
            .map(|(index, prompt)| TurnRun {
                prompt: prompt.clone(),
                outcome: if index == 0 {
                    TurnRunOutcome::Failed
                } else {
                    TurnRunOutcome::Skipped
                },
                failure_reason: (index == 0).then(|| message.clone()),
                response: String::new(),
                duration_ms: 0,
            })
            .collect();
    }
    let mut turns = Vec::new();
    let mut stopped = false;
    for prompt in &options.prompts {
        if stopped {
            turns.push(TurnRun {
                prompt: prompt.clone(),
                outcome: TurnRunOutcome::Skipped,
                failure_reason: None,
                response: String::new(),
                duration_ms: 0,
            });
            continue;
        }
        let turn = drive_one_turn(client_tx, backend_rx, prompt, options).await;
        stopped = !matches!(turn.outcome, TurnRunOutcome::Completed);
        turns.push(turn);
    }
    turns
}

async fn select_full_access(
    client_tx: &mpsc::UnboundedSender<ClientEvent>,
    backend_rx: &mut mpsc::UnboundedReceiver<BackendEvent>,
) -> Result<(), String> {
    const REQUEST_ID: u64 = 1;
    client_tx
        .send(ClientEvent::ApprovalModeSelected {
            request_id: REQUEST_ID,
            mode: ApprovalMode::FullAccess,
        })
        .map_err(|_| String::from("backend channel closed before full-access selection"))?;
    let deadline = Instant::now() + FULL_ACCESS_SELECTION_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(String::from("timed out selecting full-access"));
        }
        let event = tokio::time::timeout(remaining, backend_rx.recv())
            .await
            .map_err(|_| String::from("timed out selecting full-access"))?
            .ok_or_else(|| String::from("backend channel closed during full-access selection"))?;
        let BackendEvent::Server(event) = event else {
            continue;
        };
        match event {
            ServerEvent::ApprovalModeChanged {
                request_id: REQUEST_ID,
                mode: ApprovalMode::FullAccess,
            } => return Ok(()),
            ServerEvent::ApprovalModeChangeFailed {
                request_id: REQUEST_ID,
                message,
                ..
            } => return Err(format!("full-access selection failed: {message}")),
            _ => {}
        }
    }
}

async fn select_auto_review(
    client_tx: &mpsc::UnboundedSender<ClientEvent>,
    backend_rx: &mut mpsc::UnboundedReceiver<BackendEvent>,
    reviewer_id: &str,
) -> Result<(), String> {
    const REQUEST_ID: u64 = 1;
    client_tx
        .send(ClientEvent::ApprovalModeSelected {
            request_id: REQUEST_ID,
            mode: ApprovalMode::AutoReview,
        })
        .map_err(|_| String::from("backend channel closed before auto-review selection"))?;
    let deadline = Instant::now() + FULL_ACCESS_SELECTION_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(String::from("timed out selecting auto-review"));
        }
        let event = tokio::time::timeout(remaining, backend_rx.recv())
            .await
            .map_err(|_| String::from("timed out selecting auto-review"))?
            .ok_or_else(|| String::from("backend channel closed during auto-review selection"))?;
        let BackendEvent::Server(event) = event else {
            continue;
        };
        match event {
            ServerEvent::ApprovalModeChanged {
                request_id: REQUEST_ID,
                mode: ApprovalMode::AutoReview,
            } => return Ok(()),
            ServerEvent::ApprovalModeChangeFailed {
                request_id: REQUEST_ID,
                message,
                ..
            } => return Err(format!("auto-review selection failed: {message}")),
            ServerEvent::ReviewerStatusChanged {
                reviewer_id: reported,
                state: yach_proto::ReviewerState::Unavailable,
                ..
            } if reported == reviewer_id => {
                return Err(format!("reviewer '{reviewer_id}' is unavailable"));
            }
            _ => {}
        }
    }
}

async fn drive_one_turn(
    client_tx: &mpsc::UnboundedSender<ClientEvent>,
    backend_rx: &mut mpsc::UnboundedReceiver<BackendEvent>,
    prompt: &str,
    options: &RunOptions,
) -> TurnRun {
    let started = Instant::now();
    let deadline = started + options.turn_timeout;
    let mut turn = TurnRun {
        prompt: String::from(prompt),
        outcome: TurnRunOutcome::Failed,
        failure_reason: None,
        response: String::new(),
        duration_ms: 0,
    };
    if client_tx
        .send(ClientEvent::PromptSubmitted {
            session_id: String::from("default"),
            prompt: String::from(prompt),
        })
        .is_err()
    {
        turn.failure_reason = Some(String::from("backend channel closed before prompt"));
        turn.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        return turn;
    }

    let mut cancel_sent_for: Option<TurnRunOutcome> = None;
    let mut last_attempt_sequence: Option<u64> = None;
    let mut desynchronized = false;
    loop {
        let now = Instant::now();
        let remaining = if let Some(pending) = cancel_sent_for {
            // Already cancelling: give the backend a bounded window to
            // acknowledge, then stop waiting.
            let drain_deadline = deadline + CANCEL_DRAIN;
            if now >= drain_deadline {
                turn.outcome = pending;
                break;
            }
            drain_deadline - now
        } else if now >= deadline {
            let _ = client_tx.send(ClientEvent::PromptCancelled {
                session_id: String::from("default"),
            });
            turn.failure_reason = Some(format!(
                "turn exceeded --turn-timeout-secs {}",
                options.turn_timeout.as_secs()
            ));
            cancel_sent_for = Some(TurnRunOutcome::Timeout);
            continue;
        } else {
            deadline - now
        };

        let Ok(received) = tokio::time::timeout(remaining, backend_rx.recv()).await else {
            continue;
        };
        let Some(event) = received else {
            turn.outcome = cancel_sent_for.unwrap_or(TurnRunOutcome::Failed);
            turn.failure_reason
                .get_or_insert_with(|| String::from("backend channel closed mid-turn"));
            break;
        };
        let BackendEvent::Server(event) = event else {
            continue;
        };
        match event {
            ServerEvent::PromptDelta { delta, .. } => {
                if desynchronized {
                    continue;
                }
                turn.response.push_str(&delta);
                stream_chunk(options.quiet, &delta);
            }
            ServerEvent::PromptAttemptReset {
                attempt_sequence,
                discarded_utf8_bytes,
                ..
            } => {
                if desynchronized {
                    continue;
                }
                let applied =
                    accept_prompt_attempt_sequence(last_attempt_sequence, attempt_sequence)
                        .and_then(|seq| {
                            truncate_utf8_suffix(&mut turn.response, discarded_utf8_bytes)?;
                            Ok(seq)
                        });
                if let Ok(seq) = applied {
                    last_attempt_sequence = Some(seq);
                    stream_line(options.quiet, RETRY_RESET_MARKER);
                } else {
                    desynchronized = true;
                    turn.failure_reason = Some(String::from(INVALID_PROMPT_ATTEMPT_RESET_MESSAGE));
                    if cancel_sent_for.is_none() {
                        let _ = client_tx.send(ClientEvent::PromptCancelled {
                            session_id: String::from("default"),
                        });
                        cancel_sent_for = Some(TurnRunOutcome::Failed);
                    }
                }
            }
            ServerEvent::StatusUpdated { message } => {
                stream_line(options.quiet, &format!("status: {message}"));
            }
            ServerEvent::ToolCallStarted { tool_name, .. } => {
                stream_line(options.quiet, &format!("tool: {tool_name}"));
            }
            ServerEvent::ToolReviewRequested { tool_name, .. } => {
                if cancel_sent_for.is_none() {
                    turn.failure_reason = Some(if options.full_auto {
                        format!(
                            "approval required for tool '{tool_name}' despite backend full-access"
                        )
                    } else if options.auto_review.is_some() {
                        format!(
                            "approval required for tool '{tool_name}' (reviewer held or unavailable)"
                        )
                    } else {
                        format!("approval required for tool '{tool_name}' (run with --full-auto)")
                    });
                    let _ = client_tx.send(ClientEvent::PromptCancelled {
                        session_id: String::from("default"),
                    });
                    cancel_sent_for = Some(TurnRunOutcome::ApprovalRequired);
                }
            }
            ServerEvent::PromptFinished {
                outcome, message, ..
            } => {
                if desynchronized {
                    turn.outcome = TurnRunOutcome::Failed;
                    turn.failure_reason
                        .get_or_insert_with(|| String::from(INVALID_PROMPT_ATTEMPT_RESET_MESSAGE));
                    break;
                }
                turn.outcome = cancel_sent_for.unwrap_or(match outcome {
                    PromptOutcome::Completed => TurnRunOutcome::Completed,
                    PromptOutcome::Failed | PromptOutcome::Cancelled => TurnRunOutcome::Failed,
                });
                if turn.failure_reason.is_none()
                    && !matches!(turn.outcome, TurnRunOutcome::Completed)
                {
                    turn.failure_reason = message;
                }
                break;
            }
            _ => {}
        }
    }
    stream_line(options.quiet, "");
    turn.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    turn
}

/// Per-turn enrichment read back from the session log — the log is
/// authoritative for tool activity, compactions, masking, and failure reasons.
#[derive(Debug, Default)]
struct TurnLogFacts {
    tool_calls: BTreeMap<String, u64>,
    compactions: u64,
    masked_results: u64,
    masked_bytes: u64,
    finish_reason: Option<String>,
}

fn turn_facts_from_log(log: &SessionLog, executed_turns: usize) -> Vec<TurnLogFacts> {
    let mut order: Vec<&str> = Vec::new();
    let mut facts: BTreeMap<&str, TurnLogFacts> = BTreeMap::new();
    for event in &log.events {
        let turn_id = match event {
            SessionEvent::EntryAppended { turn_id, .. }
            | SessionEvent::ToolRequestRecorded { turn_id, .. }
            | SessionEvent::TurnFinished { turn_id, .. }
            | SessionEvent::CompactionCheckpoint { turn_id, .. }
            | SessionEvent::ToolResultMasked { turn_id, .. } => turn_id.0.as_str(),
            _ => continue,
        };
        if !facts.contains_key(turn_id) {
            order.push(turn_id);
            facts.insert(turn_id, TurnLogFacts::default());
        }
        let Some(entry) = facts.get_mut(turn_id) else {
            continue;
        };
        match event {
            SessionEvent::ToolRequestRecorded { tool_name, .. } => {
                *entry.tool_calls.entry(tool_name.clone()).or_insert(0) += 1;
            }
            SessionEvent::CompactionCheckpoint { .. } => entry.compactions += 1,
            SessionEvent::ToolResultMasked { bytes_freed, .. } => {
                entry.masked_results = entry.masked_results.saturating_add(1);
                entry.masked_bytes = entry.masked_bytes.saturating_add(*bytes_freed);
            }
            SessionEvent::TurnFinished { reason, .. } => {
                entry.finish_reason.clone_from(reason);
            }
            _ => {}
        }
    }
    // The driver's turns are the newest N in the log (a caller-supplied
    // --session-path may hold earlier history).
    let skip = order.len().saturating_sub(executed_turns);
    order
        .into_iter()
        .skip(skip)
        .filter_map(|turn_id| facts.remove(turn_id))
        .collect()
}

/// Stable snake_case labels for evidence: "baked:<date>", "fetched:<date>",
/// "override:user", "override:project", "env", "default".
fn catalog_source_label(source: &yach_catalog::CatalogSource) -> String {
    match source {
        yach_catalog::CatalogSource::Baked { snapshot_date } => format!("baked:{snapshot_date}"),
        yach_catalog::CatalogSource::Fetched { retrieved } => format!("fetched:{retrieved}"),
        yach_catalog::CatalogSource::Override {
            scope: yach_catalog::OverrideScope::User,
        } => String::from("override:user"),
        yach_catalog::CatalogSource::Override {
            scope: yach_catalog::OverrideScope::Project,
        } => String::from("override:project"),
        yach_catalog::CatalogSource::EnvOverride => String::from("env"),
        yach_catalog::CatalogSource::Default => String::from("default"),
    }
}

/// Cost honesty mirrors the meter: unreported usage -> no cost claim;
/// unknown rates -> explicit "unknown". Never a fabricated zero.
#[expect(
    clippy::cast_precision_loss,
    reason = "token counts are far below f64's exact-integer range (2^53); \
              precision loss is not a concern at realistic usage volumes"
)]
fn cost_block(
    profile: &yach_catalog::ModelProfile,
    input: u64,
    output: u64,
    reported: bool,
) -> serde_json::Value {
    // A rate pair of input == 0.0 && output == 0.0 is catalog data absence
    // in disguise (e.g. baked nvidia entries with no cost data upstream),
    // not a genuinely free model — computing and presenting a $0 figure
    // from it would be exactly the fabricated zero the spec forbids.
    let cost = profile
        .cost
        .as_ref()
        .filter(|cost| cost.value.input != 0.0 || cost.value.output != 0.0);
    match (cost, reported) {
        (Some(cost), true) => {
            let rates = &cost.value;
            // Cache-read rates are deliberately omitted: `sum_log_usage`
            // does not separate cache reads from regular input tokens, so
            // there is no reported count to apply that rate to — including
            // it here would either double-count or fabricate a number.
            let amount = (input as f64 * rates.input + output as f64 * rates.output) / 1_000_000.0;
            serde_json::json!({
                "status": "computed",
                "usd": (amount * 1_000_000.0).round() / 1_000_000.0,
                "rates_source": catalog_source_label(&cost.source),
            })
        }
        (None, true) => serde_json::json!({ "status": "unknown_rates" }),
        (_, false) => serde_json::json!({ "status": "unreported_usage" }),
    }
}

fn build_outcome_document(
    turns: &[TurnRun],
    log: Option<&SessionLog>,
    resolved_model: &str,
    session_path: &std::path::Path,
    duration_ms: u64,
    profile: &yach_catalog::ModelProfile,
    resolved_output_budget: &yach_catalog::Sourced<u64>,
) -> serde_json::Value {
    let executed = turns
        .iter()
        .filter(|turn| !matches!(turn.outcome, TurnRunOutcome::Skipped))
        .count();
    let mut log_facts = log
        .map(|log| turn_facts_from_log(log, executed))
        .unwrap_or_default();
    // Pad so zip below stays aligned if the log is missing turns (e.g. a
    // turn cancelled before any event was persisted).
    while log_facts.len() < executed {
        log_facts.insert(0, TurnLogFacts::default());
    }

    let mut facts_iter = log_facts.into_iter();
    let turn_documents: Vec<serde_json::Value> = turns
        .iter()
        .map(|turn| {
            let facts = if matches!(turn.outcome, TurnRunOutcome::Skipped) {
                TurnLogFacts::default()
            } else {
                facts_iter.next().unwrap_or_default()
            };
            let failure_reason = turn.failure_reason.clone().or(facts.finish_reason);
            serde_json::json!({
                "prompt": turn.prompt,
                "outcome": turn.outcome.turn_label(),
                "failure_reason": failure_reason,
                "tool_calls": facts
                    .tool_calls
                    .iter()
                    .map(|(name, count)| serde_json::json!({ "name": name, "count": count }))
                    .collect::<Vec<_>>(),
                "compactions": facts.compactions,
                "duration_ms": turn.duration_ms,
                "masked_results": facts.masked_results,
                "masked_bytes": facts.masked_bytes,
            })
        })
        .collect();

    let response = turns
        .iter()
        .rfind(|turn| !matches!(turn.outcome, TurnRunOutcome::Skipped))
        .map(|turn| turn.response.clone())
        .unwrap_or_default();
    // Provider-reported token sums across the session's requests. Always
    // present so dotted-path consumers never dangle: honest zeros with
    // `reported: false` when the provider reported nothing — never
    // estimated.
    let (input_tokens, output_tokens, usage_reported) = sum_log_usage(log);
    // Session-level tool totals, aggregated from the per-turn documents.
    let mut tool_totals: BTreeMap<String, u64> = BTreeMap::new();
    for turn in &turn_documents {
        for call in turn["tool_calls"].as_array().unwrap_or(&Vec::new()) {
            if let (Some(name), Some(count)) = (call["name"].as_str(), call["count"].as_u64()) {
                *tool_totals.entry(String::from(name)).or_insert(0) += count;
            }
        }
    }
    let overall = match overall_outcome(turns) {
        TurnRunOutcome::Completed => "completed",
        TurnRunOutcome::ApprovalRequired => "approval_required",
        TurnRunOutcome::Timeout => "timeout",
        TurnRunOutcome::Failed | TurnRunOutcome::Skipped => "failed",
    };

    serde_json::json!({
        "schema": OUTCOME_SCHEMA,
        "outcome": overall,
        "response": response,
        "model": resolved_model,
        "turns": turn_documents,
        "tool_calls": tool_totals
            .iter()
            .map(|(name, count)| serde_json::json!({ "name": name, "count": count }))
            .collect::<Vec<_>>(),
        "tokens": log.map(|log| {
            serde_json::json!({
                "context_estimate": estimate_current_context_tokens(log),
                "provenance": "estimated",
            })
        }),
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "reported": usage_reported,
        },
        "config": {
            "context_window": {
                "value": profile.context_window.value,
                "source": catalog_source_label(&profile.context_window.source),
            },
            "output_budget": {
                "value": resolved_output_budget.value,
                "source": catalog_source_label(&resolved_output_budget.source),
            },
        },
        "cost": cost_block(profile, input_tokens, output_tokens, usage_reported),
        "session_path": session_path.to_string_lossy(),
        "duration_ms": duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use yach_proto::ToolReviewPayload;

    #[tokio::test]
    async fn prepare_model_waits_for_exact_active_target() {
        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        let backend = tokio::spawn(async move {
            assert_eq!(
                client_rx.recv().await,
                Some(ClientEvent::FirstRenderCompleted)
            );
            let _ = backend_tx.send(BackendEvent::Server(ServerEvent::ModelActivationFinished(
                yach_proto::ModelActivationResult {
                    request_id: 0,
                    target: yach_proto::ModelTarget {
                        provider: String::from("anthropic"),
                        model_id: String::from("claude"),
                        connection_id: String::from("connection-a"),
                        connection_key: Some(String::from("work")),
                    },
                    session_activated: true,
                    default_update: yach_proto::DefaultUpdateOutcome::NotAttempted,
                    message: None,
                },
            )));
        });

        let mut activation = ExtensionActivationWait::Pending;
        let target = prepare_model(&client_tx, &mut backend_rx, &mut activation).await;
        assert!(target.is_ok());
        assert!(target.is_ok_and(|target| target.model_id == "claude"));
        assert!(backend.await.is_ok());
    }

    #[tokio::test]
    async fn prepare_model_fails_before_prompt_for_unresolved_target() {
        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        let backend = tokio::spawn(async move {
            assert_eq!(
                client_rx.recv().await,
                Some(ClientEvent::FirstRenderCompleted)
            );
            let _ = backend_tx.send(BackendEvent::Server(ServerEvent::ModelSelectionRequired {
                requested: None,
                reason: yach_proto::ModelTargetResolutionReason::ConnectionMissing,
            }));
            assert!(client_rx.try_recv().is_err());
        });

        let mut activation = ExtensionActivationWait::Pending;
        let result = prepare_model(&client_tx, &mut backend_rx, &mut activation).await;
        assert!(result.is_err_and(|message| message.contains("ConnectionMissing")));
        assert!(backend.await.is_ok());
    }

    #[tokio::test]
    async fn first_prompt_is_deferred_until_extension_activation_status() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        let prompt_before_activation = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&prompt_before_activation);
        let backend = tokio::spawn(async move {
            assert_eq!(
                client_rx.recv().await,
                Some(ClientEvent::FirstRenderCompleted)
            );
            let _ = backend_tx.send(BackendEvent::Server(ServerEvent::ModelActivationFinished(
                yach_proto::ModelActivationResult {
                    request_id: 0,
                    target: yach_proto::ModelTarget {
                        provider: String::from("anthropic"),
                        model_id: String::from("claude"),
                        connection_id: String::from("connection-a"),
                        connection_key: Some(String::from("work")),
                    },
                    session_activated: true,
                    default_update: yach_proto::DefaultUpdateOutcome::NotAttempted,
                    message: None,
                },
            )));
            tokio::time::sleep(Duration::from_millis(50)).await;
            if matches!(
                client_rx.try_recv(),
                Ok(ClientEvent::PromptSubmitted { .. })
            ) {
                flag.store(true, Ordering::SeqCst);
            }
            let _ = backend_tx.send(BackendEvent::Server(ServerEvent::StatusUpdated {
                message: String::from(
                    "extension_background_activation_finished active_extension_count=1 registered_tool_count=2 host_start_count=1",
                ),
            }));
            while let Some(event) = client_rx.recv().await {
                if matches!(event, ClientEvent::PromptSubmitted { .. }) {
                    let _ = backend_tx.send(BackendEvent::Server(ServerEvent::PromptFinished {
                        session_id: String::from("default"),
                        outcome: PromptOutcome::Completed,
                        message: None,
                    }));
                    break;
                }
            }
        });

        let mut activation = ExtensionActivationWait::Pending;
        let target = prepare_model(&client_tx, &mut backend_rx, &mut activation).await;
        assert!(target.is_ok());
        if activation == ExtensionActivationWait::Pending {
            let waited = wait_for_extension_activation(&mut backend_rx).await;
            assert!(waited.is_ok(), "activation wait failed: {waited:?}");
        }
        let options = quiet_options(vec![String::from("hello")], false);
        let turns = drive_turns(&client_tx, &mut backend_rx, &options).await;
        drop(client_tx);
        assert!(backend.await.is_ok());
        assert!(
            !prompt_before_activation.load(Ordering::SeqCst),
            "prompt was submitted before extension activation finished"
        );
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].outcome, TurnRunOutcome::Completed);
    }

    #[tokio::test]
    async fn missing_extension_activation_does_not_submit_prompt_and_is_setup_error() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (client_tx, mut client_rx) = mpsc::unbounded_channel();
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        let prompt_submitted = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&prompt_submitted);
        let backend = tokio::spawn(async move {
            assert_eq!(
                client_rx.recv().await,
                Some(ClientEvent::FirstRenderCompleted)
            );
            let _ = backend_tx.send(BackendEvent::Server(ServerEvent::ModelActivationFinished(
                yach_proto::ModelActivationResult {
                    request_id: 0,
                    target: yach_proto::ModelTarget {
                        provider: String::from("anthropic"),
                        model_id: String::from("claude"),
                        connection_id: String::from("connection-a"),
                        connection_key: Some(String::from("work")),
                    },
                    session_activated: true,
                    default_update: yach_proto::DefaultUpdateOutcome::NotAttempted,
                    message: None,
                },
            )));
            drop(backend_tx);
            while let Some(event) = client_rx.recv().await {
                if matches!(event, ClientEvent::PromptSubmitted { .. }) {
                    flag.store(true, Ordering::SeqCst);
                }
            }
        });

        let mut activation = ExtensionActivationWait::Pending;
        let target = prepare_model(&client_tx, &mut backend_rx, &mut activation).await;
        assert!(target.is_ok());
        let activation_result = match activation {
            ExtensionActivationWait::Succeeded => Ok(()),
            ExtensionActivationWait::Failed(message) => Err(message),
            ExtensionActivationWait::Pending => {
                wait_for_extension_activation(&mut backend_rx).await
            }
        };
        assert!(
            activation_result.is_err(),
            "activation should fail when the status never arrives: {activation_result:?}"
        );
        let Err(message) = activation_result else {
            return;
        };
        let options = quiet_options(vec![String::from("hello")], false);
        let turns = failed_setup_turns(&options.prompts, &message);
        drop(client_tx);
        assert!(backend.await.is_ok());
        assert!(
            !prompt_submitted.load(Ordering::SeqCst),
            "prompt was submitted even though extension activation never arrived"
        );
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].outcome, TurnRunOutcome::Failed);
        assert_eq!(headless_exit_code(&turns, true), EXIT_SETUP_ERROR);
    }

    #[tokio::test]
    async fn failed_extension_activation_status_is_an_error() {
        let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
        let _ = backend_tx.send(BackendEvent::Server(ServerEvent::StatusUpdated {
            message: String::from("extension_background_activation_failed reason=host_crash"),
        }));
        drop(backend_tx);
        let waited = wait_for_extension_activation(&mut backend_rx).await;
        assert!(
            waited.is_err(),
            "failed activation should be Err: {waited:?}"
        );
        let Err(message) = waited else {
            return;
        };
        assert!(
            message.starts_with("extension_background_activation_failed"),
            "unexpected failure message: {message}"
        );
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| String::from(*arg)).collect()
    }

    /// A model profile resolved entirely to the behavior floor (every
    /// field's source is `Default`) — the fixture the un-cataloged test
    /// provider gets. `cost` is the one field callers vary.
    fn fixture_profile(
        cost: Option<yach_catalog::Sourced<yach_catalog::CostRates>>,
    ) -> yach_catalog::ModelProfile {
        yach_catalog::ModelProfile {
            context_window: yach_catalog::Sourced {
                value: 200_000,
                source: yach_catalog::CatalogSource::Default,
            },
            output_ceiling: yach_catalog::Sourced {
                value: 32_000,
                source: yach_catalog::CatalogSource::Default,
            },
            output_tokens_param: yach_catalog::Sourced {
                value: yach_catalog::OutputTokensParam::MaxTokens,
                source: yach_catalog::CatalogSource::Default,
            },
            display_name: yach_catalog::Sourced {
                value: String::from("test-model"),
                source: yach_catalog::CatalogSource::Default,
            },
            cost,
            responses_compact: None,
            tool_mode: None,
            use_responses_lite: None,
            default_reasoning_level: None,
            supported_reasoning_levels: None,
        }
    }

    fn fixture_output_budget() -> yach_catalog::Sourced<u64> {
        yach_catalog::Sourced {
            value: 32_000,
            source: yach_catalog::CatalogSource::Default,
        }
    }

    /// A one-entry session log carrying provider-reported usage, matching
    /// the shape `sum_log_usage` reads.
    fn log_with_usage(input_tokens: u64, output_tokens: u64) -> SessionLog {
        use yach_backend::{EntryId, ProviderMetadata, ProviderUsage, Role, SessionId, TurnId};
        let mut log = SessionLog::default();
        log.push(SessionEvent::EntryAppended {
            session_id: SessionId(String::from("default")),
            entry_id: EntryId(String::from("entry-0")),
            parent_entry_id: None,
            turn_id: TurnId(String::from("turn-0")),
            role: Role::Assistant,
            text: String::from("answer"),
            provider: Some(ProviderMetadata {
                provider: String::from("anthropic"),
                model: String::from("test-model"),
                response_id: None,
                usage: Some(ProviderUsage {
                    input_tokens: Some(input_tokens),
                    output_tokens: Some(output_tokens),
                    total_tokens: Some(input_tokens + output_tokens),
                }),
            }),
        });
        log
    }

    #[test]
    fn parse_run_args_requires_a_prompt_source() {
        let missing = parse_run_args(&[]);
        assert!(missing.is_err());
        let both = parse_run_args(&args(&["--prompt", "hi", "--script", "s.jsonl"]));
        assert!(both.is_err());
    }

    #[test]
    fn parse_run_args_reads_flags() {
        let parsed = parse_run_args(&args(&[
            "--prompt",
            "do the thing",
            "--project-root",
            "/tmp/fixture",
            "--full-auto",
            "--turn-timeout-secs",
            "30",
            "--outcome",
            "-",
            "--quiet",
        ]));
        assert_eq!(
            parsed,
            Ok(RunOptions {
                prompts: vec![String::from("do the thing")],
                project_root: Some(PathBuf::from("/tmp/fixture")),
                session_path: None,
                session_id: None,
                model: None,
                full_auto: true,
                auto_review: None,
                turn_timeout: Duration::from_secs(30),
                outcome_path: None,
                quiet: true,
                preset: None,
            })
        );
    }

    #[test]
    fn parse_run_args_session_id_is_validated_and_exclusive() {
        let parsed = parse_run_args(&args(&["--prompt", "hi", "--session", "nightly-refactor"]));
        assert_eq!(
            parsed.map(|options| options.session_id),
            Ok(Some(String::from("nightly-refactor")))
        );
        // Path-shaped ids are rejected; ids name files under the project's
        // session directory.
        assert!(parse_run_args(&args(&["--prompt", "hi", "--session", "a/b"])).is_err());
        assert!(parse_run_args(&args(&["--prompt", "hi", "--session", ".."])).is_err());
        assert!(
            parse_run_args(&args(&[
                "--prompt",
                "hi",
                "--session",
                "x",
                "--session-path",
                "s.jsonl"
            ]))
            .is_err()
        );
    }

    #[test]
    fn parse_run_args_rejects_unknown_flags_and_bad_timeouts() {
        assert!(parse_run_args(&args(&["--prompt", "hi", "--nope"])).is_err());
        assert!(parse_run_args(&args(&["--prompt", "hi", "--turn-timeout-secs", "0"])).is_err());
        assert!(parse_run_args(&args(&["--prompt", "hi", "--turn-timeout-secs", "abc"])).is_err());
    }

    #[test]
    fn run_accepts_preset() {
        let options = parse_run_args(&args(&["--preset", "minimal", "--prompt", "hi"]));
        assert!(matches!(options, Ok(o) if o.preset == Some(yach_backend::Preset::Minimal)));
        assert!(parse_run_args(&args(&["--preset", "tiny", "--prompt", "hi"])).is_err());
    }

    #[test]
    fn script_files_parse_one_prompt_per_line() {
        let dir = std::env::temp_dir().join(format!(
            "yach-headless-script-{}-{}",
            std::process::id(),
            line!()
        ));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let path = dir.join("script.jsonl");
        assert!(
            std::fs::write(
                &path,
                "{\"prompt\": \"first\"}\n\n{\"prompt\": \"second\"}\n"
            )
            .is_ok()
        );
        let parsed = parse_script_file(&path);
        assert_eq!(
            parsed,
            Ok(vec![String::from("first"), String::from("second")])
        );

        let bad = dir.join("bad.jsonl");
        assert!(std::fs::write(&bad, "{\"not_prompt\": 1}\n").is_ok());
        assert!(parse_script_file(&bad).is_err());
    }

    fn quiet_options(prompts: Vec<String>, full_auto: bool) -> RunOptions {
        RunOptions {
            prompts,
            project_root: None,
            session_path: None,
            session_id: None,
            model: None,
            full_auto,
            auto_review: None,
            turn_timeout: Duration::from_secs(5),
            outcome_path: None,
            quiet: true,
            preset: None,
        }
    }

    /// A scripted fake backend: replies to each prompt with the given
    /// event batches, in order.
    fn spawn_fake_backend(
        mut client_rx: mpsc::UnboundedReceiver<ClientEvent>,
        backend_tx: mpsc::UnboundedSender<BackendEvent>,
        mut responses: Vec<Vec<ServerEvent>>,
    ) -> tokio::task::JoinHandle<Vec<ClientEvent>> {
        responses.reverse();
        tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(event) = client_rx.recv().await {
                let respond = matches!(event, ClientEvent::PromptSubmitted { .. });
                if let ClientEvent::ApprovalModeSelected { request_id, mode } = &event {
                    let _ =
                        backend_tx.send(BackendEvent::Server(ServerEvent::ApprovalModeChanged {
                            request_id: *request_id,
                            mode: *mode,
                        }));
                }
                seen.push(event);
                if respond && let Some(batch) = responses.pop() {
                    for server_event in batch {
                        let _ = backend_tx.send(BackendEvent::Server(server_event));
                    }
                }
            }
            seen
        })
    }

    fn finished(outcome: PromptOutcome, message: Option<&str>) -> ServerEvent {
        ServerEvent::PromptFinished {
            session_id: String::from("default"),
            outcome,
            message: message.map(String::from),
        }
    }

    fn delta(text: &str) -> ServerEvent {
        ServerEvent::PromptDelta {
            session_id: String::from("default"),
            delta: String::from(text),
        }
    }

    #[test]
    fn drive_turns_collects_responses_and_stops_on_failure() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        assert!(runtime.is_ok());
        let Ok(runtime) = runtime else {
            return;
        };
        runtime.block_on(async {
            let (client_tx, client_rx) = mpsc::unbounded_channel();
            let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
            let fake = spawn_fake_backend(
                client_rx,
                backend_tx,
                vec![
                    vec![
                        delta("first "),
                        delta("answer"),
                        finished(PromptOutcome::Completed, None),
                    ],
                    vec![finished(PromptOutcome::Failed, Some("provider exploded"))],
                ],
            );
            let options = quiet_options(
                vec![
                    String::from("one"),
                    String::from("two"),
                    String::from("three"),
                ],
                false,
            );
            let turns = drive_turns(&client_tx, &mut backend_rx, &options).await;
            drop(client_tx);
            let _ = fake.await;

            assert_eq!(turns.len(), 3);
            assert_eq!(turns[0].outcome, TurnRunOutcome::Completed);
            assert_eq!(turns[0].response, "first answer");
            assert_eq!(turns[1].outcome, TurnRunOutcome::Failed);
            assert_eq!(
                turns[1].failure_reason.as_deref(),
                Some("provider exploded")
            );
            assert_eq!(turns[2].outcome, TurnRunOutcome::Skipped);
            assert_eq!(overall_outcome(&turns), TurnRunOutcome::Failed);
        });
    }

    #[test]
    fn review_request_without_full_auto_cancels_and_reports_approval_required() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        assert!(runtime.is_ok());
        let Ok(runtime) = runtime else {
            return;
        };
        runtime.block_on(async {
            let (client_tx, client_rx) = mpsc::unbounded_channel();
            let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
            let review = ServerEvent::ToolReviewRequested {
                request_id: String::from("review-1"),
                tool_name: String::from("write_text_file"),
                payload: ToolReviewPayload::Command {
                    command: yach_proto::CommandReviewSummary {
                        review_id: String::from("cmd-review-1"),
                        permission_decision_id: String::from("perm-1"),
                        command: String::from("rm -rf ."),
                        workdir: None,
                        timeout_ms: 1_000,
                        review_origin: None,
                    },
                },
            };
            let fake = spawn_fake_backend(
                client_rx,
                backend_tx,
                vec![vec![review, finished(PromptOutcome::Cancelled, None)]],
            );
            let options = quiet_options(vec![String::from("edit stuff")], false);
            let turns = drive_turns(&client_tx, &mut backend_rx, &options).await;
            drop(client_tx);
            let seen = fake.await;

            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].outcome, TurnRunOutcome::ApprovalRequired);
            let reason = turns[0].failure_reason.as_deref().unwrap_or_default();
            assert!(reason.contains("approval required"));
            assert!(reason.contains("--full-auto"));
            let Ok(seen) = seen else {
                unreachable!("fake backend must join");
            };
            assert!(
                seen.iter()
                    .any(|event| matches!(event, ClientEvent::PromptCancelled { .. }))
            );
            assert_eq!(overall_outcome(&turns), TurnRunOutcome::ApprovalRequired);
        });
    }

    #[test]
    fn review_request_with_full_auto_fails_closed_without_auto_approving() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        assert!(runtime.is_ok());
        let Ok(runtime) = runtime else {
            return;
        };
        runtime.block_on(async {
            let (client_tx, client_rx) = mpsc::unbounded_channel();
            let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
            let review = ServerEvent::ToolReviewRequested {
                request_id: String::from("review-1"),
                tool_name: String::from("bash"),
                payload: ToolReviewPayload::Command {
                    command: yach_proto::CommandReviewSummary {
                        review_id: String::from("cmd-review-1"),
                        permission_decision_id: String::from("perm-1"),
                        command: String::from("cargo test"),
                        workdir: None,
                        timeout_ms: 1_000,
                        review_origin: None,
                    },
                },
            };
            let fake = spawn_fake_backend(
                client_rx,
                backend_tx,
                vec![vec![review, finished(PromptOutcome::Cancelled, None)]],
            );
            let options = quiet_options(vec![String::from("run tests")], true);
            let turns = drive_turns(&client_tx, &mut backend_rx, &options).await;
            drop(client_tx);
            let seen = fake.await;

            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].outcome, TurnRunOutcome::ApprovalRequired);
            assert!(
                turns[0]
                    .failure_reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("despite backend full-access"))
            );
            let Ok(seen) = seen else {
                unreachable!("fake backend must join");
            };
            assert!(seen.iter().any(|event| matches!(
                event,
                ClientEvent::ApprovalModeSelected {
                    mode: ApprovalMode::FullAccess,
                    ..
                }
            )));
            assert!(
                !seen
                    .iter()
                    .any(|event| matches!(event, ClientEvent::ToolReviewDecisionSubmitted { .. }))
            );
        });
    }

    #[test]
    fn turn_timeout_cancels_and_reports_timeout() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        assert!(runtime.is_ok());
        let Ok(runtime) = runtime else {
            return;
        };
        runtime.block_on(async {
            let (client_tx, client_rx) = mpsc::unbounded_channel();
            let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
            // Backend that never finishes the prompt, then acknowledges the
            // cancel.
            let fake = tokio::spawn(async move {
                let mut client_rx = client_rx;
                let mut cancelled = false;
                while let Some(event) = client_rx.recv().await {
                    if matches!(event, ClientEvent::PromptCancelled { .. }) && !cancelled {
                        cancelled = true;
                        let _ =
                            backend_tx.send(BackendEvent::Server(ServerEvent::PromptFinished {
                                session_id: String::from("default"),
                                outcome: PromptOutcome::Cancelled,
                                message: None,
                            }));
                    }
                }
            });
            let mut options = quiet_options(vec![String::from("hang forever")], false);
            options.turn_timeout = Duration::from_millis(100);
            let turns = drive_turns(&client_tx, &mut backend_rx, &options).await;
            drop(client_tx);
            let _ = fake.await;

            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].outcome, TurnRunOutcome::Timeout);
            assert_eq!(overall_outcome(&turns), TurnRunOutcome::Timeout);
        });
    }

    #[test]
    fn log_usage_sums_across_assistant_entries() {
        use yach_backend::{EntryId, ProviderMetadata, ProviderUsage, Role, SessionId, TurnId};
        let mut log = SessionLog::default();
        for (index, (input, output)) in [(100_u64, 20_u64), (200, 30)].iter().enumerate() {
            log.push(SessionEvent::EntryAppended {
                session_id: SessionId(String::from("default")),
                entry_id: EntryId(format!("entry-{index}")),
                parent_entry_id: None,
                turn_id: TurnId(format!("turn-{index}")),
                role: Role::Assistant,
                text: String::from("answer"),
                provider: Some(ProviderMetadata {
                    provider: String::from("anthropic"),
                    model: String::from("test-model"),
                    response_id: None,
                    usage: Some(ProviderUsage {
                        input_tokens: Some(*input),
                        output_tokens: Some(*output),
                        total_tokens: Some(input + output),
                    }),
                }),
            });
        }
        assert_eq!(sum_log_usage(Some(&log)), (300, 50, true));
        assert_eq!(sum_log_usage(None), (0, 0, false));
    }

    #[test]
    fn outcome_document_carries_schema_turns_and_estimated_tokens() {
        let turns = vec![
            TurnRun {
                prompt: String::from("one"),
                outcome: TurnRunOutcome::Completed,
                failure_reason: None,
                response: String::from("answer one"),
                duration_ms: 1_200,
            },
            TurnRun {
                prompt: String::from("two"),
                outcome: TurnRunOutcome::Failed,
                failure_reason: Some(String::from("provider exploded")),
                response: String::new(),
                duration_ms: 300,
            },
        ];
        let profile = fixture_profile(None);
        let budget = fixture_output_budget();
        let document = build_outcome_document(
            &turns,
            None,
            "test-model",
            std::path::Path::new("/tmp/session.jsonl"),
            2_000,
            &profile,
            &budget,
        );
        assert_eq!(document["schema"], OUTCOME_SCHEMA);
        assert_eq!(document["outcome"], "failed");
        assert_eq!(document["response"], "");
        assert_eq!(document["model"], "test-model");
        assert_eq!(document["turns"][0]["outcome"], "completed");
        assert_eq!(document["turns"][1]["failure_reason"], "provider exploded");
        assert_eq!(document["tokens"], serde_json::Value::Null);
        // No log → honest zeros flagged unreported, never estimated; the
        // object is always present so dotted-path consumers never dangle.
        assert_eq!(document["usage"]["input_tokens"], 0);
        assert_eq!(document["usage"]["output_tokens"], 0);
        assert_eq!(document["usage"]["reported"], false);
        assert_eq!(document["session_path"], "/tmp/session.jsonl");
        // An un-cataloged fixture profile resolves every field to the
        // behavior floor — the document must say so, not attribute the
        // floor to a layer that never supplied it.
        assert_eq!(document["config"]["context_window"]["value"], 200_000);
        assert_eq!(document["config"]["context_window"]["source"], "default");
        assert_eq!(document["config"]["output_budget"]["value"], 32_000);
        assert_eq!(document["config"]["output_budget"]["source"], "default");
        // Turns failed before any usage was reported — no cost claim, and
        // definitely no fabricated zero.
        assert_eq!(document["cost"]["status"], "unreported_usage");
        assert!(document["cost"].get("usd").is_none());
        // The document is compact when serialized plainly (stdout is
        // line-oriented for final-line consumers).
        assert!(!format!("{document}").contains('\n'));
    }

    #[test]
    fn outcome_document_attributes_mask_only_accounting_to_masking_turn() {
        use yach_backend::{EntryId, MaskReason, Role, SessionId, ToolRequestId, TurnId};

        let turns = vec![TurnRun {
            prompt: String::from("compact"),
            outcome: TurnRunOutcome::Completed,
            failure_reason: None,
            response: String::from("done"),
            duration_ms: 100,
        }];
        let mut log = SessionLog::default();
        let session_id = SessionId(String::from("default"));
        let turn_id = TurnId(String::from("turn-1"));
        log.push(SessionEvent::EntryAppended {
            session_id: session_id.clone(),
            entry_id: EntryId(String::from("entry-1")),
            parent_entry_id: None,
            turn_id: turn_id.clone(),
            role: Role::User,
            text: String::from("compact"),
            provider: None,
        });
        log.push(SessionEvent::ToolResultMasked {
            session_id,
            turn_id,
            masked_turn_id: TurnId(String::from("turn-0")),
            tool_request_id: ToolRequestId(String::from("request-0")),
            bytes_freed: 12_345,
            reason: MaskReason::ThresholdPrePass,
        });
        let profile = fixture_profile(None);
        let budget = fixture_output_budget();

        let document = build_outcome_document(
            &turns,
            Some(&log),
            "test-model",
            std::path::Path::new("/tmp/session.jsonl"),
            100,
            &profile,
            &budget,
        );

        assert_eq!(document["turns"][0]["compactions"], 0);
        assert_eq!(document["turns"][0]["masked_results"], 1);
        assert_eq!(document["turns"][0]["masked_bytes"], 12_345);
    }

    #[test]
    fn outcome_document_computes_cost_from_reported_usage_and_baked_rates() {
        let turns = vec![TurnRun {
            prompt: String::from("one"),
            outcome: TurnRunOutcome::Completed,
            failure_reason: None,
            response: String::from("answer"),
            duration_ms: 100,
        }];
        let log = log_with_usage(1_200, 340);
        let profile = fixture_profile(Some(yach_catalog::Sourced {
            value: yach_catalog::CostRates {
                input: 1.0,
                output: 5.0,
                cache_read: Some(0.1),
                cache_write: None,
            },
            source: yach_catalog::CatalogSource::Baked {
                snapshot_date: String::from("2026-08-02"),
            },
        }));
        let budget = fixture_output_budget();
        let document = build_outcome_document(
            &turns,
            Some(&log),
            "test-model",
            std::path::Path::new("/tmp/session.jsonl"),
            100,
            &profile,
            &budget,
        );
        assert_eq!(document["cost"]["status"], "computed");
        // 1_200 input @ 1.0/million + 340 output @ 5.0/million:
        // (1_200 + 1_700) / 1_000_000 = 0.0029.
        assert_eq!(document["cost"]["usd"], 0.0029);
        assert_eq!(document["cost"]["rates_source"], "baked:2026-08-02");
    }

    #[test]
    fn outcome_document_reports_unknown_rates_when_the_catalog_has_no_cost_data() {
        let turns = vec![TurnRun {
            prompt: String::from("one"),
            outcome: TurnRunOutcome::Completed,
            failure_reason: None,
            response: String::from("answer"),
            duration_ms: 100,
        }];
        let log = log_with_usage(1_200, 340);
        let profile = fixture_profile(None);
        let budget = fixture_output_budget();
        let document = build_outcome_document(
            &turns,
            Some(&log),
            "test-model",
            std::path::Path::new("/tmp/session.jsonl"),
            100,
            &profile,
            &budget,
        );
        assert_eq!(document["cost"]["status"], "unknown_rates");
        assert!(document["cost"].get("usd").is_none());
    }

    #[test]
    fn outcome_document_reports_unknown_rates_when_baked_rates_are_zero() {
        // Baked zero rates (e.g. nvidia entries with no cost data upstream)
        // are catalog data absence in disguise, not a free model — this
        // must never surface as a computed $0.
        let turns = vec![TurnRun {
            prompt: String::from("one"),
            outcome: TurnRunOutcome::Completed,
            failure_reason: None,
            response: String::from("answer"),
            duration_ms: 100,
        }];
        let log = log_with_usage(1_200, 340);
        let profile = fixture_profile(Some(yach_catalog::Sourced {
            value: yach_catalog::CostRates {
                input: 0.0,
                output: 0.0,
                cache_read: None,
                cache_write: None,
            },
            source: yach_catalog::CatalogSource::Baked {
                snapshot_date: String::from("2026-08-02"),
            },
        }));
        let budget = fixture_output_budget();
        let document = build_outcome_document(
            &turns,
            Some(&log),
            "test-model",
            std::path::Path::new("/tmp/session.jsonl"),
            100,
            &profile,
            &budget,
        );
        assert_eq!(document["cost"]["status"], "unknown_rates");
        assert!(document["cost"].get("usd").is_none());
    }

    #[test]
    fn outcome_document_reports_unreported_usage_when_the_provider_sent_no_usage() {
        let turns = vec![TurnRun {
            prompt: String::from("one"),
            outcome: TurnRunOutcome::Completed,
            failure_reason: None,
            response: String::from("answer"),
            duration_ms: 100,
        }];
        // Cost rates ARE known here — the point is that unreported usage
        // still yields no cost claim, never a computed-from-zero number.
        let profile = fixture_profile(Some(yach_catalog::Sourced {
            value: yach_catalog::CostRates {
                input: 1.0,
                output: 5.0,
                cache_read: None,
                cache_write: None,
            },
            source: yach_catalog::CatalogSource::Baked {
                snapshot_date: String::from("2026-08-02"),
            },
        }));
        let budget = fixture_output_budget();
        let document = build_outcome_document(
            &turns,
            None,
            "test-model",
            std::path::Path::new("/tmp/session.jsonl"),
            100,
            &profile,
            &budget,
        );
        assert_eq!(document["cost"]["status"], "unreported_usage");
        assert!(document["cost"].get("usd").is_none());
    }

    #[test]
    fn headless_native_negotiation_enables_prompt_attempt_reset() {
        let negotiated = headless_negotiated_capabilities(false);
        assert!(negotiated.supports(yach_proto::Capability::PromptAttemptReset));
    }

    fn reset(sequence: u64, discarded_utf8_bytes: usize) -> ServerEvent {
        ServerEvent::PromptAttemptReset {
            session_id: String::from("default"),
            attempt_sequence: sequence,
            discarded_utf8_bytes,
        }
    }

    #[test]
    fn retry_reset_marker_is_concise_and_append_only() {
        assert_eq!(RETRY_RESET_MARKER, "[retry reset]");
    }

    #[test]
    fn valid_reset_truncates_exact_response_suffix_before_replacement() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        assert!(runtime.is_ok());
        let Ok(runtime) = runtime else {
            return;
        };
        runtime.block_on(async {
            let (client_tx, client_rx) = mpsc::unbounded_channel();
            let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
            let fake = spawn_fake_backend(
                client_rx,
                backend_tx,
                vec![vec![
                    delta("keep"),
                    delta("fail"),
                    reset(2, 4),
                    delta("ok"),
                    finished(PromptOutcome::Completed, None),
                ]],
            );
            let options = quiet_options(vec![String::from("retry me")], false);
            let turns = drive_turns(&client_tx, &mut backend_rx, &options).await;
            drop(client_tx);
            let _ = fake.await;

            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].outcome, TurnRunOutcome::Completed);
            assert_eq!(turns[0].response, "keepok");
        });
    }

    #[test]
    fn invalid_reset_fails_closed_cancels_once_and_ignores_replacement() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        assert!(runtime.is_ok());
        let Ok(runtime) = runtime else {
            return;
        };
        runtime.block_on(async {
            let (client_tx, client_rx) = mpsc::unbounded_channel();
            let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
            let fake = spawn_fake_backend(
                client_rx,
                backend_tx,
                vec![vec![
                    delta("hello"),
                    reset(0, 5),
                    reset(2, 5),
                    delta("replacement"),
                    finished(PromptOutcome::Completed, Some("should not win")),
                ]],
            );
            let options = quiet_options(vec![String::from("desync me")], false);
            let turns = drive_turns(&client_tx, &mut backend_rx, &options).await;
            drop(client_tx);
            let seen = fake.await;

            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].outcome, TurnRunOutcome::Failed);
            assert_eq!(turns[0].response, "hello");
            assert_eq!(
                turns[0].failure_reason.as_deref(),
                Some(INVALID_PROMPT_ATTEMPT_RESET_MESSAGE)
            );
            let Ok(seen) = seen else {
                unreachable!("fake backend must join");
            };
            let cancels = seen
                .iter()
                .filter(|event| matches!(event, ClientEvent::PromptCancelled { .. }))
                .count();
            assert_eq!(cancels, 1);
        });
    }

    #[test]
    fn utf8_invalid_and_impossible_resets_preserve_response() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        assert!(runtime.is_ok());
        let Ok(runtime) = runtime else {
            return;
        };
        runtime.block_on(async {
            let (client_tx, client_rx) = mpsc::unbounded_channel();
            let (backend_tx, mut backend_rx) = mpsc::unbounded_channel();
            let fake = spawn_fake_backend(
                client_rx,
                backend_tx,
                vec![vec![
                    delta("café"),
                    reset(2, 1),
                    delta("nope"),
                    finished(PromptOutcome::Completed, None),
                ]],
            );
            let options = quiet_options(vec![String::from("utf8")], false);
            let turns = drive_turns(&client_tx, &mut backend_rx, &options).await;
            drop(client_tx);
            let _ = fake.await;

            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].outcome, TurnRunOutcome::Failed);
            assert_eq!(turns[0].response, "café");
        });
    }
}
