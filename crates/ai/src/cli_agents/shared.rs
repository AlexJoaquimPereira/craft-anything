//! Agent chats with a project shared by the desktop and MCP process. All preparation, polling
//! and project refresh work stays on this worker, so drawing never waits for filesystem I/O.

use super::*;
use crate::BackendEntry;
use craft_anything_engine::{Engine, ProjectRefreshOutcome};
use std::sync::mpsc::RecvTimeoutError;

/// How many optimistic version-refused attempts the shared chat makes before publishing under
/// the session lock.
const SHARED_REFRESH_CHANGED_TRIES: usize = 8;

enum Command {
    Send(String),
    Answer(String, bool),
    Stop,
    Quit,
}

#[derive(Default)]
struct SharedSignals {
    #[cfg(test)]
    turn_events_handled: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    quit_finish: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    forced_changes: std::sync::atomic::AtomicUsize,
}

impl SharedSignals {
    /// Record that a triggered turn-event batch was handled.
    fn turn_events_handled(&self) {
        #[cfg(test)]
        self.turn_events_handled.fetch_add(1, Ordering::SeqCst);
    }

    /// Record that Quit entered the pending-refresh publication path.
    fn quit_finish(&self) {
        #[cfg(test)]
        self.quit_finish.fetch_add(1, Ordering::SeqCst);
    }
}

pub(crate) struct SharedConversation {
    commands: Sender<Command>,
    events: Receiver<AgentEvent>,
    report: Sender<AgentEvent>,
    busy: Arc<AtomicBool>,
    session: Arc<Mutex<Option<String>>>,
}

impl SharedConversation {
    /// Start the shared-chat worker and its command and event channels, so preparation, polling
    /// and project refresh run off the drawing thread.
    pub(crate) fn new(engine: Arc<Engine>, keys: crate::KeyStore, entry: BackendEntry, beginner: bool, detach_workspace: bool) -> Result<Self, ToolError> {
        Self::start(engine, keys, entry, beginner, detach_workspace, None)
    }

    /// Start a shared-chat worker with fixture-scoped test signals.
    #[cfg(test)]
    fn new_for_test(
        engine: Arc<Engine>,
        keys: crate::KeyStore,
        entry: BackendEntry,
        beginner: bool,
        detach_workspace: bool,
        signals: Arc<SharedSignals>,
    ) -> Result<Self, ToolError> {
        Self::start(engine, keys, entry, beginner, detach_workspace, Some(signals))
    }

    /// Spawn the shared-chat worker with an optional test signal hook.
    fn start(
        engine: Arc<Engine>,
        keys: crate::KeyStore,
        entry: BackendEntry,
        beginner: bool,
        detach_workspace: bool,
        signals: Option<Arc<SharedSignals>>,
    ) -> Result<Self, ToolError> {
        let (commands, requests) = std::sync::mpsc::channel();
        let (output, events) = std::sync::mpsc::channel();
        let report = output.clone();
        let busy = Arc::new(AtomicBool::new(false));
        let session = Arc::new(Mutex::new(None));
        let (working, saved_session) = (busy.clone(), session.clone());
        std::thread::Builder::new()
            .name("ai-shared-project".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut conversation: Option<Box<dyn Conversation>> = None;
                    let mut context: Option<Value> = None;
                    let mut refresh_pending = false;
                    let mut refresh_warned = false;
                    let mut refresh_changed_tries = 0usize;
                    let mut refresh_root: Option<std::path::PathBuf> = None;
                    let mut active_project: Option<std::path::PathBuf> = None;
                    let mut held_events: Vec<AgentEvent> = Vec::new();
                    // The key state the conversation was made with, compared in memory only:
                    // a key entered after a held-back notice must reach the retry, and a key
                    // since removed or held back must stop being sent. Never in the JSON
                    // context, which is not a place for credential values.
                    let mut auth: Option<(Option<String>, Option<String>, Option<String>)> = None;
                    loop {
                        match requests.recv_timeout(Duration::from_millis(25)) {
                            Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => {
                                // Stop the conversation's child process before waiting on the
                                // session to publish a pending refresh.
                                drop(conversation.take());
                                if refresh_pending {
                                    if let Some(signals) = signals.as_ref() {
                                        signals.quit_finish();
                                    }
                                    finish_pending_refresh(&engine, refresh_root.as_deref());
                                }
                                break;
                            }
                            Ok(Command::Send(text)) => {
                                let _ = output.send(AgentEvent::Status { text: "Preparing the shared investigation...".into() });
                                match prepare(&engine, &keys, &entry, beginner, detach_workspace) {
                                    Ok(mut spec) => {
                                        active_project = spec.project.clone();
                                        let next = json!({"project": spec.project, "targets": spec.targets, "deep": spec.deep, "options": spec.options});
                                        let next_auth = (spec.key.clone(), spec.key_notice.clone(), spec.key_destination.clone());
                                        if context.as_ref() != Some(&next) || auth.as_ref() != Some(&next_auth) {
                                            if continues(context.as_ref(), &next) {
                                                spec.resume = conversation.as_ref().and_then(|conversation| conversation.session_id());
                                            }
                                            conversation = Some(super::conversation(spec));
                                            context = Some(next);
                                            auth = Some(next_auth);
                                        }
                                    }
                                    Err(error) => {
                                        let _ = output.send(AgentEvent::Error { message: error.message, remediation: error.remediation, log: None });
                                        let _ = output.send(AgentEvent::TurnDone {
                                            backend: entry.config.name.clone(),
                                            input_tokens: 0,
                                            output_tokens: 0,
                                            tokens_unknown: false,
                                            cost_usd: None,
                                            cost_is_estimate: false,
                                        });
                                        working.store(false, Ordering::SeqCst);
                                        continue;
                                    }
                                }
                                if let Some(conversation) = conversation.as_mut() {
                                    conversation.send(&text);
                                }
                            }
                            Ok(Command::Answer(id, allow)) => {
                                if let Some(conversation) = conversation.as_mut() {
                                    conversation.answer_consent(&id, allow);
                                }
                            }
                            Ok(Command::Stop) => {
                                if let Some(conversation) = conversation.as_mut() {
                                    conversation.stop();
                                }
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                        }
                        let Some(conversation) = conversation.as_mut() else { continue };
                        let events = conversation.poll();
                        let triggered = events.iter().any(|event| matches!(event, AgentEvent::ToolFinished { .. } | AgentEvent::TurnDone { .. }));
                        if triggered {
                            refresh_pending = true;
                            refresh_warned = false;
                            if refresh_root.is_none() {
                                refresh_root = active_project.clone();
                                refresh_changed_tries = 0;
                            }
                        }
                        if refresh_pending {
                            let root = refresh_root.clone().or_else(|| active_project.clone());
                            refresh_root = root.clone();
                            // Non-blocking on the session lock; when it is free this attempt
                            // still finishes its one project read before commands are handled.
                            let outcome = root.as_deref().map(|root| {
                                #[cfg(test)]
                                if let Some(signals) = signals.as_ref()
                                    && signals.forced_changes.load(Ordering::SeqCst) > 0
                                {
                                    signals.forced_changes.fetch_sub(1, Ordering::SeqCst);
                                    return Ok(ProjectRefreshOutcome::Changed);
                                }
                                engine.try_refresh_open_project_at(root)
                            });
                            match outcome {
                                Some(Ok(ProjectRefreshOutcome::Refreshed | ProjectRefreshOutcome::NotOpen)) => {
                                    refresh_pending = false;
                                    refresh_root = None;
                                    refresh_changed_tries = 0;
                                }
                                Some(Ok(ProjectRefreshOutcome::Busy)) => {
                                    if !refresh_warned {
                                        log::warn!("Couldn't refresh the shared investigation yet: the session is busy.");
                                        refresh_warned = true;
                                    }
                                }
                                Some(Ok(ProjectRefreshOutcome::Changed)) => {
                                    if refresh_changed_tries < SHARED_REFRESH_CHANGED_TRIES {
                                        refresh_changed_tries += 1;
                                    }
                                    if refresh_changed_tries >= SHARED_REFRESH_CHANGED_TRIES {
                                        match try_refresh_pending_under_lock(&engine, root.as_deref()) {
                                            Ok(Some(_)) => {
                                                refresh_pending = false;
                                                refresh_root = None;
                                                refresh_changed_tries = 0;
                                            }
                                            Ok(None) => {}
                                            Err(error) => {
                                                refresh_pending = false;
                                                refresh_root = None;
                                                refresh_changed_tries = 0;
                                                queue_refresh_error(
                                                    &mut held_events,
                                                    AgentEvent::Error {
                                                        message: format!("Couldn't refresh the shared investigation: {}", error.message),
                                                        remediation: error.remediation,
                                                        log: None,
                                                    },
                                                );
                                            }
                                        }
                                    } else if !refresh_warned {
                                        log::warn!("Couldn't refresh the shared investigation yet: the session kept changing.");
                                        refresh_warned = true;
                                    }
                                }
                                Some(Err(error)) => {
                                    refresh_pending = false;
                                    refresh_root = None;
                                    refresh_changed_tries = 0;
                                    queue_refresh_error(
                                        &mut held_events,
                                        AgentEvent::Error {
                                            message: format!("Couldn't refresh the shared investigation: {}", error.message),
                                            remediation: error.remediation,
                                            log: None,
                                        },
                                    );
                                }
                                None => {
                                    refresh_pending = false;
                                    refresh_root = None;
                                    refresh_changed_tries = 0;
                                }
                            }
                        }
                        *saved_session.lock().unwrap_or_else(PoisonError::into_inner) = conversation.session_id();
                        // Hold the events with a pending refresh so a tool card or completion
                        // can't show before the findings saved by that turn are published.
                        if refresh_pending {
                            held_events.extend(events);
                        } else {
                            let mut outgoing = std::mem::take(&mut held_events);
                            outgoing.extend(events);
                            for event in outgoing {
                                let _ = output.send(event);
                            }
                        }
                        working.store(conversation.is_busy() || !held_events.is_empty() || refresh_pending, Ordering::SeqCst);
                        if triggered && let Some(signals) = signals.as_ref() {
                            signals.turn_events_handled();
                        }
                    }
                }));
                if result.is_err() {
                    let _ = output.send(AgentEvent::Error {
                        message: "The shared investigation worker stopped safely after an internal error.".into(),
                        remediation: None,
                        log: None,
                    });
                    let _ = output.send(AgentEvent::TurnDone {
                        backend: entry.config.name.clone(),
                        input_tokens: 0,
                        output_tokens: 0,
                        tokens_unknown: false,
                        cost_usd: None,
                        cost_is_estimate: false,
                    });
                }
                working.store(false, Ordering::SeqCst);
            })
            .map_err(|error| ToolError::internal(format!("Couldn't start the investigation worker: {error}")))?;
        Ok(Self { commands, events, report, busy, session })
    }
}

/// Queue a refresh error before the first held turn completion so it belongs to the failed
/// turn, while leaving other held events where they are.
fn queue_refresh_error(held_events: &mut Vec<AgentEvent>, error: AgentEvent) {
    match held_events.iter().position(|event| matches!(event, AgentEvent::TurnDone { .. })) {
        Some(index) => held_events.insert(index, error),
        None => held_events.push(error),
    }
}

/// Publish a refresh under the session lock only while the target project is still open; returns
/// `false` without reading anything when another project or none is open. The blocking wait is
/// intentional for the final publication on close, after the conversation has stopped.
fn refresh_pending_under_lock(engine: &Engine, root: Option<&std::path::Path>) -> Result<bool, ToolError> {
    let Some(root) = root else { return Ok(false) };
    let target = craft_anything_engine::workspace::normalized(root);
    let mut session = engine.session();
    publish_pending_refresh(&mut session, &target)
}

/// Try to publish a pending refresh without waiting for the session lock. Returns `None` when the
/// session is busy, so the caller keeps the pending refresh and handles commands.
fn try_refresh_pending_under_lock(engine: &Engine, root: Option<&std::path::Path>) -> Result<Option<bool>, ToolError> {
    let Some(root) = root else { return Ok(Some(false)) };
    let target = craft_anything_engine::workspace::normalized(root);
    let Some(mut session) = engine.try_session() else { return Ok(None) };
    publish_pending_refresh(&mut session, &target).map(Some)
}

/// Read and apply the open target project's refresh; returns `false` without reading when another
/// project or none is open.
fn publish_pending_refresh(session: &mut craft_anything_engine::Session, target: &std::path::Path) -> Result<bool, ToolError> {
    if session.project.as_ref().is_none_or(|project| craft_anything_engine::workspace::normalized(&project.root) != target) {
        return Ok(false);
    }
    let Some(project) = session.project.clone() else { return Ok(false) };
    session.open_project(project)?;
    Ok(true)
}

/// Publish a refresh still pending when the shared chat closes: the worker is the only retry
/// owner left after the desktop drops the conversation, so finish once under the session lock
/// only while the target project is still open, never reading a successor project's files.
fn finish_pending_refresh(engine: &Engine, root: Option<&std::path::Path>) {
    if let Err(error) = refresh_pending_under_lock(engine, root) {
        log::warn!("Couldn't refresh the shared investigation: {}", error.message);
    }
}

/// Whether a chat prepared as `next` continues the one prepared as `previous`: the same project,
/// and not a Clean room chat after a Deep one, which would carry what Deep mode read.
fn continues(previous: Option<&Value>, next: &Value) -> bool {
    let Some(previous) = previous else { return false };
    let deep = |context: &Value| context.get("deep").and_then(Value::as_bool) != Some(false);
    previous.get("project") == next.get("project") && (deep(next) || !deep(previous))
}

fn prepare(engine: &Engine, keys: &crate::KeyStore, entry: &BackendEntry, beginner: bool, detach_workspace: bool) -> Result<CliSpec, ToolError> {
    let mut session = engine.session();
    let config = crate::AiConfig::from_settings(&session.settings);
    let entry = config.get(&entry.config.name).unwrap_or(entry);
    if detach_workspace {
        session.detach_workspace_investigation();
    }
    let project = session.ensure_shared_project()?;
    let targets = session.shared_targets();
    serde_json::to_value(&targets).map_err(|error| ToolError::invalid(format!("Couldn't share the target metadata: {error}")))?;
    let mut spec = CliSpec::new(entry.config.clone(), entry.options.clone(), beginner, Some(project));
    spec.targets = targets;
    spec.deep = !session.clean_room();
    spec.logs = Some(crate::failure_log::dir_in(&session.config_dir()));
    (spec.key, spec.key_notice, spec.key_destination) = acp::key_lookup(keys, entry);
    spec.cost_totals = Some(crate::cli_agents::claude_cost::path_in(&session.config_dir()));
    Ok(spec)
}

impl Conversation for SharedConversation {
    fn send(&mut self, text: &str) {
        if self.busy.swap(true, Ordering::SeqCst) {
            let _ = self.report.send(AgentEvent::Error {
                message: "Still working on the last message.".into(),
                remediation: Some("Wait for it to finish or press stop.".into()),
                log: None,
            });
            return;
        }
        if self.commands.send(Command::Send(text.into())).is_err() {
            self.busy.store(false, Ordering::SeqCst);
            let _ = self.report.send(AgentEvent::Error {
                message: "The investigation worker is no longer running.".into(),
                remediation: Some("Start a new conversation and try again.".into()),
                log: None,
            });
        }
    }

    fn session_id(&self) -> Option<String> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
    fn poll(&mut self) -> Vec<AgentEvent> {
        self.events.try_iter().collect()
    }
    fn answer_consent(&mut self, id: &str, allow: bool) {
        let _ = self.commands.send(Command::Answer(id.into(), allow));
    }
    fn stop(&mut self) {
        let _ = self.commands.send(Command::Stop);
    }
    fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
}

impl Drop for SharedConversation {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Quit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BackendConfig, BackendKind};
    use craft_anything_engine::target::Target;

    #[test]
    fn a_clean_room_chat_does_not_continue_a_deep_one() {
        let context = |project: &str, deep: bool| json!({"project": project, "targets": [], "deep": deep, "options": {}});
        assert!(!continues(None, &context("p", false)), "nothing to continue");
        assert!(!continues(Some(&context("p", true)), &context("p", false)), "Deep, then Clean room");
        assert!(!continues(Some(&json!({"project": "p"})), &context("p", false)), "a context without a mode counts as Deep");
        assert!(!continues(Some(&context("p", false)), &context("q", false)), "another project");
        for (before, after) in [(false, false), (false, true), (true, true)] {
            assert!(continues(Some(&context("p", before)), &context("p", after)), "{before} then {after}");
        }
    }

    #[test]
    fn preparation_shares_the_project_and_keeps_the_active_target_last() {
        let directory = tempfile::tempdir().unwrap();
        let engine = Engine::new(craft_anything_engine::Session::isolated(directory.path()));
        let first = directory.path().join("first.bin");
        let second = directory.path().join("second.bin");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        let active = engine.session().add_target(Target::load(&first).unwrap());
        engine.session().add_target(Target::load(&second).unwrap());
        engine.session().set_active(&active).unwrap();
        let entry = BackendEntry {
            config: BackendConfig { name: "Agent".into(), kind: BackendKind::AgentCli, model: "copilot".into(), base_url: None, ssh_host: None, enabled: true },
            options: BackendOptions::default(),
        };
        let keys = crate::KeyStore::file_only(directory.path().join("keys.toml"));
        let spec = prepare(&engine, &keys, &entry, false, false).unwrap();
        assert_eq!(spec.key, None, "copilot is not a key-auth agent: the keychain is never asked");
        assert_eq!(spec.targets.len(), 2);
        assert_eq!(spec.targets.last().unwrap().path, first);
        assert_eq!(spec.project, engine.session().project.as_ref().map(|project| project.root.clone()));
        let command = super::super::mcp_for(&spec, false);
        assert_eq!(command.args.iter().filter(|argument| argument.as_str() == "--target").count(), 2);
        let mut updated = entry.clone();
        updated.options.cli_context = Some(crate::config::CliContext::Long);
        updated.options.cli_reasoning_effort = Some(crate::config::CliReasoningEffort::Max);
        let mut config = crate::AiConfig::default();
        config.upsert(updated);
        engine.session().settings.ai = config.to_table().unwrap();
        let refreshed = prepare(&engine, &keys, &entry, false, false).unwrap();
        assert_eq!(refreshed.options.cli_context, Some(crate::config::CliContext::Long));
        assert_eq!(refreshed.options.cli_reasoning_effort, Some(crate::config::CliReasoningEffort::Max));
    }

    /// A refresh error is queued before the first held turn completion.
    #[test]
    fn a_refresh_error_is_queued_before_a_held_completion() {
        let status = |text: &str| AgentEvent::Status { text: text.into() };
        let done = || AgentEvent::TurnDone {
            backend: "test".into(),
            input_tokens: 0,
            output_tokens: 0,
            tokens_unknown: false,
            cost_usd: None,
            cost_is_estimate: false,
        };
        let error = || AgentEvent::Error { message: "failed".into(), remediation: None, log: None };
        let mut held = vec![status("before"), done(), status("after")];
        queue_refresh_error(&mut held, error());
        let order: Vec<_> = held
            .iter()
            .map(|event| match event {
                AgentEvent::Status { text } => text.as_str(),
                AgentEvent::TurnDone { .. } => "done",
                AgentEvent::Error { .. } => "error",
                _ => "other",
            })
            .collect();
        assert_eq!(order, ["before", "error", "done", "after"]);

        let mut without_done = vec![status("only")];
        queue_refresh_error(&mut without_done, error());
        assert!(matches!(without_done.last(), Some(AgentEvent::Error { .. })));
    }

    #[cfg(unix)]
    struct GatedSharedChat {
        _directory: tempfile::TempDir,
        engine: std::sync::Arc<Engine>,
        project_root: std::path::PathBuf,
        unknown: craft_anything_evidence::Unknown,
        chat: Option<SharedConversation>,
        go: std::path::PathBuf,
        signals: std::sync::Arc<SharedSignals>,
    }

    #[cfg(unix)]
    /// Wait up to ten seconds for a fixture condition, panicking with `message` when it times out.
    fn wait_for(mut ready: impl FnMut() -> bool, message: &str) {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "{message}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Create a shared chat backed by a trigger-gated stand-in agent and its test signals.
    #[cfg(unix)]
    fn gated_shared_chat() -> GatedSharedChat {
        use craft_anything_engine::project::{Project, Purpose};
        use craft_anything_evidence::{Severity, Unknown};
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let data = directory.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let started = data.join("started");
        let go = data.join("go");
        let program = data.join("agent");
        let script = format!("#!/bin/sh\ntouch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.02; done\necho done\n", started.display(), go.display());
        std::fs::write(&program, &script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

        let engine = std::sync::Arc::new(Engine::new(craft_anything_engine::Session::isolated(directory.path())));
        let project = Project::create(&data.join("chat.cany"), "Chat", Purpose::default()).unwrap();
        let project_root = project.root.clone();
        engine.open_project(project.clone()).unwrap();
        let unknown = Unknown::new("Saved during the shared turn", "storage", Severity::Medium);
        project.store_unknown(&unknown).unwrap();

        let entry = BackendEntry {
            config: BackendConfig { name: "Echo".into(), kind: BackendKind::AgentCli, model: "echo".into(), base_url: None, ssh_host: None, enabled: true },
            options: BackendOptions { command: Some(program.display().to_string()), ..Default::default() },
        };
        let keys = crate::KeyStore::file_only(data.join("keys.toml"));
        let signals = std::sync::Arc::new(SharedSignals::default());
        let mut chat = SharedConversation::new_for_test(engine.clone(), keys, entry, true, false, signals.clone()).unwrap();
        chat.send("hello");
        wait_for(|| started.is_file(), "the stand-in agent never started");
        GatedSharedChat { _directory: directory, engine, project_root, unknown, chat: Some(chat), go, signals }
    }

    /// A turn's completion and tool events wait until the turn's investigation refresh has
    /// published its saved findings, so the desktop can't show an answer or tool card without
    /// the records saved by that turn.
    #[cfg(unix)]
    #[test]
    fn shared_turn_events_wait_for_the_pending_refresh() {
        use std::sync::atomic::Ordering;

        let mut fixture = gated_shared_chat();
        let engine = fixture.engine.clone();
        let unknown_id = fixture.unknown.id.clone();
        let before = fixture.signals.turn_events_handled.load(Ordering::SeqCst);

        let held = engine.session();
        std::fs::write(&fixture.go, b"").unwrap();
        wait_for(|| fixture.signals.turn_events_handled.load(Ordering::SeqCst) > before, "the worker did not handle the finished turn");
        let mut seen = fixture.chat.as_mut().unwrap().poll();
        assert!(!seen.iter().any(|event| matches!(event, AgentEvent::TurnDone { .. })), "completion arrived before the pending refresh could publish");
        assert!(fixture.chat.as_ref().unwrap().is_busy(), "the chat stays busy while events are held");
        drop(held);

        wait_for(
            || {
                seen.extend(fixture.chat.as_mut().unwrap().poll());
                seen.iter().any(|event| matches!(event, AgentEvent::TurnDone { .. }))
            },
            "completion was not delivered after the session became free",
        );
        assert!(engine.session().unknown(&unknown_id).is_some(), "the saved finding is published before completion");
    }

    /// A run of version-refused optimistic refreshes falls back to publishing under the lock so a
    /// contended small project cannot hold completion forever.
    #[cfg(unix)]
    #[test]
    fn contended_shared_refresh_falls_back_under_the_lock() {
        use std::sync::atomic::Ordering;

        let mut fixture = gated_shared_chat();
        let engine = fixture.engine.clone();
        let unknown_id = fixture.unknown.id.clone();
        fixture.signals.forced_changes.store(usize::MAX, Ordering::SeqCst);
        std::fs::write(&fixture.go, b"").unwrap();

        let mut seen = Vec::new();
        wait_for(
            || {
                seen.extend(fixture.chat.as_mut().unwrap().poll());
                seen.iter().any(|event| matches!(event, AgentEvent::TurnDone { .. }))
            },
            "the contended refresh did not fall back and deliver completion",
        );
        assert!(engine.session().unknown(&unknown_id).is_some(), "the lock fallback published the saved finding");
        assert_eq!(
            usize::MAX - fixture.signals.forced_changes.load(Ordering::SeqCst),
            SHARED_REFRESH_CHANGED_TRIES,
            "the retry bound ends in the lock fallback"
        );
    }

    /// A busy lock fallback keeps the pending refresh and fallback eligibility while the worker
    /// still consumes Quit, instead of blocking on the session lock.
    #[cfg(unix)]
    #[test]
    fn contended_shared_refresh_keeps_handling_commands_while_the_session_is_busy() {
        use std::sync::atomic::Ordering;

        let mut fixture = gated_shared_chat();
        let engine = fixture.engine.clone();
        let unknown_id = fixture.unknown.id.clone();
        let finishes_before = fixture.signals.quit_finish.load(Ordering::SeqCst);
        fixture.signals.forced_changes.store(usize::MAX, Ordering::SeqCst);
        let held = engine.session();
        std::fs::write(&fixture.go, b"").unwrap();
        wait_for(
            || usize::MAX - fixture.signals.forced_changes.load(Ordering::SeqCst) >= SHARED_REFRESH_CHANGED_TRIES,
            "the worker did not reach the busy fallback",
        );
        assert!(fixture.chat.as_ref().unwrap().is_busy(), "the pending refresh keeps the chat busy");
        drop(fixture.chat.take());
        wait_for(|| fixture.signals.quit_finish.load(Ordering::SeqCst) > finishes_before, "the busy fallback blocked Quit");
        drop(held);
        wait_for(|| engine.session().unknown(&unknown_id).is_some(), "the closing chat did not publish its retained refresh once the session was free");
    }

    /// A non-timeout refresh read error is reported before the held completion and releases all
    /// held events without publishing the failed refresh.
    #[cfg(unix)]
    #[test]
    fn shared_refresh_error_precedes_held_completion_and_releases_events() {
        use std::sync::atomic::Ordering;

        let mut fixture = gated_shared_chat();
        let engine = fixture.engine.clone();
        let pending_before = fixture.signals.turn_events_handled.load(Ordering::SeqCst);

        let held = engine.session();
        std::fs::write(&fixture.go, b"").unwrap();
        wait_for(|| fixture.signals.turn_events_handled.load(Ordering::SeqCst) > pending_before, "the worker did not handle the finished turn");
        let unknowns = fixture.project_root.join("unknowns");
        std::fs::remove_dir_all(&unknowns).unwrap();
        std::fs::write(&unknowns, b"not a directory").unwrap();
        drop(held);

        let mut seen = Vec::new();
        wait_for(
            || {
                seen.extend(fixture.chat.as_mut().unwrap().poll());
                seen.iter().any(|event| matches!(event, AgentEvent::TurnDone { .. }))
            },
            "the refresh error did not release the held completion",
        );
        let error = seen
            .iter()
            .position(|event| matches!(event, AgentEvent::Error { message, .. } if message.contains("Couldn't refresh the shared investigation")))
            .expect("the refresh read error was reported");
        let done = seen.iter().position(|event| matches!(event, AgentEvent::TurnDone { .. })).unwrap();
        assert!(error < done, "the refresh error is queued before the held completion");
    }

    /// Dropping the shared chat reaches the worker before its pending refresh can run. The
    /// worker must consume Quit while the refresh is still pending and publish under the lock
    /// once it is free, instead of relying on a retry that clears the pending flag first.
    #[cfg(unix)]
    #[test]
    fn closing_a_shared_chat_publishes_a_pending_refresh() {
        use std::sync::atomic::Ordering;

        let mut fixture = gated_shared_chat();
        let engine = fixture.engine.clone();
        let unknown_id = fixture.unknown.id.clone();
        let pending_before = fixture.signals.turn_events_handled.load(Ordering::SeqCst);
        let finishes_before = fixture.signals.quit_finish.load(Ordering::SeqCst);

        let held = engine.session();
        std::fs::write(&fixture.go, b"").unwrap();
        wait_for(|| fixture.signals.turn_events_handled.load(Ordering::SeqCst) > pending_before, "the worker did not handle the finished turn");
        drop(fixture.chat.take());
        wait_for(|| fixture.signals.quit_finish.load(Ordering::SeqCst) > finishes_before, "the worker did not consume Quit with a pending refresh");
        drop(held);

        wait_for(|| engine.session().unknown(&unknown_id).is_some(), "the closing shared chat abandoned its pending refresh");
    }

    /// Closing a pending chat refresh must not touch a successor project that became open
    /// after the completed chat's turn.
    #[test]
    fn closing_a_shared_chat_does_not_refresh_a_successor_project() {
        use craft_anything_engine::project::{Project, Purpose};
        use craft_anything_evidence::{Severity, Unknown};

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(craft_anything_engine::Session::isolated(dir.path()));
        let chat_project = Project::create(&dir.path().join("chat.cany"), "Chat", Purpose::default()).unwrap();
        engine.open_project(chat_project.clone()).unwrap();
        let successor = Project::create(&dir.path().join("successor.cany"), "Successor", Purpose::default()).unwrap();
        engine.open_project(successor.clone()).unwrap();
        let unknown = Unknown::new("Saved in the chat turn", "storage", Severity::Medium);
        chat_project.store_unknown(&unknown).unwrap();
        let successor_unknown = Unknown::new("Saved in the successor", "storage", Severity::Medium);
        successor.store_unknown(&successor_unknown).unwrap();

        finish_pending_refresh(&engine, Some(&chat_project.root));
        let session = engine.session();
        assert_eq!(session.project_root(), Some(successor.root.clone()));
        assert!(session.unknown(&successor_unknown.id).is_none(), "the successor project's files must not be read");
    }

    /// #2341: a chat explicitly started against project A's `investigation.cany` (`detach = false`,
    /// e.g. `craft-anything-cli --project <A>/investigation.cany chat`) keeps writing to project A,
    /// whereas a "Just look inside" chat (`detach = true`) detaches project A and creates its own
    /// `investigations/session-*.cany` while leaving standalone `.cany` projects shared.
    #[test]
    fn just_look_inside_chat_does_not_reuse_a_build_projects_investigation() {
        use craft_anything_engine::project::{Project, Purpose};
        use craft_anything_engine::workspace::{TargetRef, Workspace};

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(craft_anything_engine::Session::isolated(dir.path()));

        // Simulate project A having been built and its investigation attached to the session.
        let projects_root = dir.path().join("projects");
        let ws_a = Workspace::create(&projects_root, "Project A", "Build app A", TargetRef::None).unwrap();
        let inv_a = ws_a.investigation_dir();
        let project_a = Project::create(&inv_a, "Project A", Purpose::default()).unwrap();
        let brief_a = inv_a.join("investigation").join("brief.md");
        std::fs::create_dir_all(brief_a.parent().unwrap()).unwrap();
        std::fs::write(&brief_a, "Project A brief").unwrap();
        engine.session().open_project(project_a).unwrap();

        let entry = BackendEntry {
            config: BackendConfig { name: "Agent".into(), kind: BackendKind::AgentCli, model: "copilot".into(), base_url: None, ssh_host: None, enabled: true },
            options: BackendOptions::default(),
        };
        let keys = crate::KeyStore::file_only(dir.path().join("keys.toml"));

        // 1. Staying inside project A's own investigation (`detach_workspace = false`) keeps A attached.
        let spec_in_a = prepare(&engine, &keys, &entry, false, false).unwrap();
        assert_eq!(spec_in_a.project.as_ref(), Some(&inv_a), "explicitly chatting against project A keeps saving into project A");

        // 2a. Starting a "Just look inside" chat (`detach_workspace = true`) while build project A
        //     and its build target are still attached detaches A, drops A's target, and creates a
        //     fresh `investigations/session-*.cany`.
        let target_a = dir.path().join("app-a.bin");
        std::fs::write(&target_a, b"binary A").unwrap();
        engine.session().add_target(Target::load(&target_a).unwrap());

        let spec = prepare(&engine, &keys, &entry, false, true).unwrap();

        let chat_project = spec.project.as_ref().expect("chat has its own shared investigation");
        assert_ne!(chat_project, &inv_a, "Just look inside must not reuse build project A's investigation.cany");
        assert!(
            chat_project.starts_with(dir.path().join("investigations")),
            "chat investigation should live under investigations/, got {}",
            chat_project.display()
        );
        assert!(spec.targets.is_empty(), "detaching build project A must not pass A's target into the new chat");
        assert_eq!(std::fs::read_to_string(&brief_a).unwrap(), "Project A brief", "project A's brief stays intact");

        // 2b. Opening an unrelated target B after detaching A (the desktop "Just look inside"
        //     flow) keeps B in `spec.targets` and stays in the fresh session investigation.
        let target_b = dir.path().join("app-b.bin");
        std::fs::write(&target_b, b"binary B").unwrap();
        engine.session().add_target(Target::load(&target_b).unwrap());
        let spec_b = prepare(&engine, &keys, &entry, false, true).unwrap();
        assert_eq!(spec_b.project.as_ref(), Some(chat_project), "subsequent Just look inside turn stays in its own session investigation");
        assert_eq!(spec_b.targets.len(), 1, "unrelated target B stays shared with the coding agent");
        assert_eq!(spec_b.targets[0].path, target_b);

        // 3. A standalone investigation opened directly (not inside a build workspace) stays shared.
        let standalone_root = dir.path().join("custom.cany");
        let standalone = Project::create(&standalone_root, "Standalone", Purpose::Education).unwrap();
        engine.session().open_project(standalone).unwrap();
        let spec_standalone = prepare(&engine, &keys, &entry, false, true).unwrap();
        assert_eq!(spec_standalone.project.as_ref(), Some(&standalone_root), "non-workspace investigation stays shared");
    }
}
