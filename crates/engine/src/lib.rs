//! The Craft Anything engine: one session, one registry of tools, one way in.
//!
//! The desktop UI, the CLI, the MCP server and the built-in AI agent all call [`Engine::call`]
//! with a tool id and JSON params. The engine checks availability and consent, runs the tool,
//! records the evidence it returns, and turns any escaped panic into an error.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod ai_requests;
pub mod automation;
pub mod clean_room;

/// Tools an agent app may be told to approve on its own side (Codex's `approval_mode`), because
/// we limit each one ourselves, so approving it there skips nothing: `rebuild_start` asks the
/// person (`Effects::needs_consent`), and the asset tools run only when the person turned on
/// generated assets for the project, within its budget, asking before going over it (#1464).
/// Everything else keeps the app's own policy; a test in the AI crate checks each is registered.
pub const AGENT_APP_PREAPPROVED_TOOLS: &[&str] = &["rebuild_start", ASSETS_SPENDING_TOOLS[0], ASSETS_SPENDING_TOOLS[1]];

/// The tools that spend the person's money on generated assets, within the project's budget.
pub const ASSETS_SPENDING_TOOLS: [&str; 2] = ["assets_image_generate", "assets_model_generate"];
pub mod failure_log;
pub mod feed;
pub mod inbox;
pub mod journal;
pub mod mechanics;
pub mod outputs;
pub mod pins;
pub mod plugins;
pub mod project;
pub mod questions;
pub mod registry;
pub mod self_test;
pub mod session;
pub mod settings;
pub mod target;
#[doc(hidden)]
pub mod testing;
pub mod tool;
pub mod tool_list;
pub mod toolchains;
pub mod tools;
pub mod versioned;
pub mod wasm_plugins;
pub mod workspace;

pub use craft_anything_evidence as evidence;
pub use registry::Registry;
pub use session::Session;
pub use settings::{Mode, Settings};
pub use target::{Target, TargetKind};
pub use tool::{AGENT_ENV, Caller, CancelToken, CliRunMode, Ctx, Effects, Progress, Requires, ToolOutput, ToolSpec, Toolset, agent_env_value, cli_run_mode};

use craft_anything_evidence::{ErrorCode, ToolError};
use craft_anything_platform::sync::{Mutex, MutexGuard};
use serde_json::Value;
use std::sync::PoisonError;

/// Whether the caller has the user's consent for a tool that runs code or changes a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Consent {
    /// Not asked: the engine refuses consent-gated tools unless the project or settings allow them.
    #[default]
    NotAsked,
    /// The user approved this one call.
    Granted,
}

/// Options for one call.
pub struct CallOptions<'a> {
    pub caller: Caller,
    pub consent: Consent,
    pub cancel: CancelToken,
    pub progress: &'a tool::ProgressFn,
}

fn no_progress(_: Progress) {}

impl CallOptions<'static> {
    pub fn new(caller: Caller) -> Self {
        CallOptions { caller, consent: Consent::NotAsked, cancel: CancelToken::default(), progress: &no_progress }
    }
}

impl<'a> CallOptions<'a> {
    pub fn with_consent(mut self, consent: Consent) -> Self {
        self.consent = consent;
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn with_progress<'b>(self, progress: &'b tool::ProgressFn) -> CallOptions<'b> {
        CallOptions { caller: self.caller, consent: self.consent, cancel: self.cancel, progress }
    }
}

/// Why a tool can't run right now, in words a beginner understands, plus how to fix it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Availability {
    pub available: bool,
    pub reason: Option<String>,
    pub remediation: Option<String>,
}

impl Availability {
    fn ok() -> Self {
        Availability { available: true, reason: None, remediation: None }
    }

    pub(crate) fn no(reason: impl Into<String>, remediation: impl Into<String>) -> Self {
        Availability { available: false, reason: Some(reason.into()), remediation: Some(remediation.into()) }
    }
}

/// The engine. Cheap to share behind an `Arc`.
pub struct Engine {
    registry: Registry,
    session: Mutex<Session>,
    /// Sign-in evidence that couldn't reach the ledger because Stop came while another tool held
    /// the session, with the project root it belongs to. Taken in whenever the session is next
    /// locked (see [`Engine::settle`]). Locked only briefly, and never while waiting for the session.
    pending: Mutex<Vec<(Option<std::path::PathBuf>, craft_anything_evidence::Evidence)>>,
    /// The project root the session showed the last time it was locked. Read when the session is busy
    /// (see [`Engine::shown_project_root`]).
    shown_root: Mutex<Option<std::path::PathBuf>>,
    /// The engine this one works beside ([`Engine::for_a_run`]).
    app: Option<std::sync::Weak<Engine>>,
    /// The asset keys this engine and the runs beside it spend from, once a run loaded them. Kept
    /// outside every session's lock, so a key saved or removed through any of them reaches the rest
    /// at their next tool call, and nobody waits for a busy session to say so (#943 review).
    asset_keys: AssetKeysCell,
}

type AssetKeysCell = std::sync::Arc<KeysCell>;

/// How many times a project refresh retries when another call changes the session while its files
/// are being read outside the lock.
const PROJECT_REFRESH_TRIES: usize = 8;

/// The outcome of one non-blocking target-specific project refresh attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectRefreshOutcome {
    /// The prepared refresh was applied to the open project.
    Refreshed,
    /// Another project (or no project) is open, so the session was left untouched.
    NotOpen,
    /// The session lock was busy before reading; try again later.
    Busy,
    /// The session changed or became busy after the read; retry or refresh under the lock.
    Changed,
}

/// The refresh couldn't take a stable snapshot because the session is busy or kept changing.
fn project_refresh_busy() -> ToolError {
    ToolError::new(ErrorCode::TimedOut, "The project is busy or changed while it was being refreshed.").with_remediation("Try again.")
}

/// The asset keys in use, and a lock that loads take in turn, so the keychain is read outside
/// the lock every tool call takes and a slow load still can't land after a newer one.
#[derive(Default)]
struct KeysCell {
    loading: Mutex<()>,
    keys: Mutex<Option<std::sync::Arc<tools::asset_tools::AssetKeys>>>,
}

/// A handle to the engine a tool runs in, for tools that start work which calls back into it (a
/// rebuild run). Only set on engines made with [`Engine::shared`]; it never keeps the engine alive.
pub struct EngineRef(pub std::sync::Weak<Engine>);

/// Opaque snapshot of which project and targets own a session, taken before a build attach reads
/// its files and checked by [`Engine::open_project_for_attach`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectOwnershipToken(crate::session::ProjectOwnership);

impl Engine {
    pub fn new(session: Session) -> Self {
        Engine {
            registry: Registry::with_all_tools(),
            session: Mutex::new(session),
            pending: Mutex::new(Vec::new()),
            shown_root: Mutex::new(None),
            app: None,
            asset_keys: AssetKeysCell::default(),
        }
    }

    /// The engine as most apps use it: shared, with tools from higher layers (`extra`, e.g. the
    /// AI layer's rebuild tools) registered next to the engine's own, and an [`EngineRef`] in the
    /// session so those tools can reach it. A duplicate id keeps the engine's own tool.
    pub fn shared(session: Session, extra: Vec<ToolSpec>) -> std::sync::Arc<Engine> {
        Engine::shared_with(session, extra, Vec::new())
    }

    /// [`Engine::shared`] plus tools defined at run time (a plugin's, an external MCP server's):
    /// owned names and a JSON schema, served by a function that can tell them apart by
    /// [`Ctx::tool`]. Invalid or duplicate ones are skipped and logged.
    pub fn shared_with(session: Session, extra: Vec<ToolSpec>, runtime: Vec<registry::RuntimeTool>) -> std::sync::Arc<Engine> {
        let mut tools = tools::all();
        tools.extend(extra);
        std::sync::Arc::new_cyclic(|me| {
            let mut session = session;
            session.ext.insert(std::sync::Arc::new(EngineRef(me.clone())));
            Engine {
                registry: Registry::new(tools).with_runtime(runtime),
                session: Mutex::new(session),
                pending: Mutex::new(Vec::new()),
                shown_root: Mutex::new(None),
                app: None,
                asset_keys: AssetKeysCell::default(),
            }
        })
    }

    /// An engine of its own for work whose tools point its session at one project: the same tools,
    /// with a session that takes on the person's changes here before each tool call
    /// ([`Session::follow`]). It's what lets two API-key builds work at once. Never waits: while
    /// this session is busy (a tool starting the run holds it), the run starts from `busy` (the
    /// saved settings) and catches up at its first tool call that finds this one free.
    pub fn for_a_run(self: &std::sync::Arc<Self>, busy: impl FnOnce() -> Session) -> std::sync::Arc<Engine> {
        let session = self.try_session().map(|s| s.for_a_run()).unwrap_or_else(busy);
        let (registry, asset_keys) = (self.registry.clone(), self.asset_keys.clone());
        std::sync::Arc::new_cyclic(|me| {
            let mut session = session;
            session.ext.insert(std::sync::Arc::new(EngineRef(me.clone())));
            Engine {
                registry,
                session: Mutex::new(session),
                pending: Mutex::new(Vec::new()),
                shown_root: Mutex::new(None),
                app: Some(std::sync::Arc::downgrade(self)),
                asset_keys,
            }
        })
    }

    /// Open `project` on this engine, reading and hashing its stored records outside the session
    /// lock. Opening installs the current `project.toml` metadata, including a saved allow-list
    /// removal; a stale supplied snapshot or unsaved live permission never overrides disk. Each
    /// attempt verifies the disk metadata again before applying, and retries reload metadata and
    /// records after any session or disk change. The lock is taken to snapshot what may be reused,
    /// read metadata, and swap in the prepared result. A missing or unreadable `project.toml`
    /// fails the open before the session changes instead of trusting the supplied snapshot. After
    /// repeated contention it falls back to opening under the lock so a caller such as build
    /// attach is not failed by a busy project.
    pub fn open_project(&self, project: crate::project::Project) -> Result<(), ToolError> {
        self.open_project_observing(project, |_| {})
    }

    /// Opaque snapshot of which project and targets own a session, taken before a build attach
    /// reads its files and checked by [`Engine::open_project_for_attach`].
    pub fn attach_ownership(&self) -> ProjectOwnershipToken {
        ProjectOwnershipToken(self.session().project_ownership())
    }

    /// Open `project` for a build attach unless project ownership in the session differs from the
    /// `ownership` token taken before its files were read, or changed while they were read: a
    /// desktop detach, project switch or target change wins, and `false` is returned without
    /// altering the session. Metadata-only changes retry normally.
    pub fn open_project_for_attach(&self, project: crate::project::Project, ownership: ProjectOwnershipToken) -> Result<bool, ToolError> {
        self.open_project_inner(project, true, Some(ownership.0), |_| {}, || {})
    }

    /// Open `project` with `after_prepare` called after each prepared read and before its
    /// session-locked apply, so a test can interleave a saved permission or project switch.
    fn open_project_observing(&self, project: crate::project::Project, after_prepare: impl FnMut(&crate::project::Project)) -> Result<(), ToolError> {
        self.open_project_inner(project, false, None, after_prepare, || {}).map(|_| ())
    }

    /// Apply metadata saved by another handle after the pre-apply check, still under the lock;
    /// keep the verified applied project when metadata can no longer be read.
    fn sync_opened_metadata(session: &mut crate::session::Session, root: &std::path::Path, applied_meta: &crate::project::ProjectMeta) {
        match crate::project::Project::open(root) {
            Ok(current) => {
                if current.meta != *applied_meta
                    && let Some(project) = session.project_mut()
                {
                    project.meta = current.meta;
                }
            }
            Err(error) => log::warn!("couldn't recheck project metadata after opening {}: {}", root.display(), error.message),
        }
    }

    /// The refresh loop behind [`Engine::open_project`] and [`Engine::open_project_for_attach`].
    fn open_project_inner(
        &self,
        project: crate::project::Project,
        guard_ownership: bool,
        expected_ownership: Option<crate::session::ProjectOwnership>,
        mut after_prepare: impl FnMut(&crate::project::Project),
        mut during_fallback: impl FnMut(),
    ) -> Result<bool, ToolError> {
        let root = project.root.clone();
        let mut initial_ownership = expected_ownership;
        for _ in 0..PROJECT_REFRESH_TRIES {
            let (seed, snapshot, disk_meta) = {
                let session = self.session();
                let seed = session.project_refresh_seed(&root);
                if guard_ownership {
                    let current = session.project_ownership();
                    match &initial_ownership {
                        Some(initial) if *initial != current => return Ok(false),
                        None => initial_ownership = Some(current),
                        _ => {}
                    }
                }
                let snapshot = crate::project::Project::open(&root)?;
                let disk_meta = snapshot.meta.clone();
                (seed, snapshot, disk_meta)
            };
            let prepared = crate::session::PreparedProjectRefresh::read(snapshot.clone(), &seed)?;
            after_prepare(&snapshot);
            let mut session = self.session();
            if guard_ownership && initial_ownership.as_ref() != Some(&session.project_ownership()) {
                return Ok(false);
            }
            if crate::project::Project::open(&root)?.meta != disk_meta {
                // Another handle changed project.toml while the files were read: retry with the
                // new metadata instead of installing the stale metadata.
                continue;
            }
            if session.apply_project_refresh(prepared, &seed) {
                Self::sync_opened_metadata(&mut session, &root, &disk_meta);
                return Ok(true);
            }
        }
        let mut session = self.session();
        if guard_ownership && initial_ownership.as_ref() != Some(&session.project_ownership()) {
            return Ok(false);
        }
        let project = crate::project::Project::open(&root)?;
        let seed = session.project_refresh_seed(&root);
        let prepared = crate::session::PreparedProjectRefresh::read(project, &seed)?;
        during_fallback();
        // Recheck metadata after the read and before changing the session, so a failed read leaves
        // the previous project and targets in place.
        let current = crate::project::Project::open(&root)?;
        let applied_meta = current.meta;
        let prepared = prepared.with_meta(applied_meta.clone());
        if !session.apply_project_refresh(prepared, &seed) {
            return Err(ToolError::internal("The project changed while its records were being read.").with_remediation("Try again."));
        }
        Self::sync_opened_metadata(&mut session, &root, &applied_meta);
        Ok(true)
    }

    /// Refresh the currently open project through [`Engine::open_project`]'s two-phase read and
    /// swap, without holding the session lock during file I/O. Does nothing when no project is
    /// open. Returns a timed-out error if the project keeps changing through every read.
    pub fn refresh_open_project(&self) -> Result<(), ToolError> {
        for _ in 0..PROJECT_REFRESH_TRIES {
            let (seed, project) = {
                let session = self.session();
                match &session.project {
                    Some(project) => (session.project_refresh_seed(&project.root), project.clone()),
                    None => return Ok(()),
                }
            };
            let prepared = crate::session::PreparedProjectRefresh::read(project, &seed)?;
            let mut session = self.session();
            if session.apply_project_refresh(prepared, &seed) {
                return Ok(());
            }
        }
        Err(project_refresh_busy())
    }

    /// One non-blocking attempt to refresh the currently open project through the same two-phase
    /// read and swap as [`Engine::refresh_open_project`]. Returns a timed-out error immediately
    /// when the session is busy or changes during preparation, leaving the caller to retry. When
    /// the session is free it still performs one synchronous project read.
    pub fn try_refresh_open_project(&self) -> Result<(), ToolError> {
        let (seed, project) = {
            let Some(session) = self.try_session() else { return Err(project_refresh_busy()) };
            match &session.project {
                Some(project) => (session.project_refresh_seed(&project.root), project.clone()),
                None => return Ok(()),
            }
        };
        let prepared = crate::session::PreparedProjectRefresh::read(project, &seed)?;
        let Some(mut session) = self.try_session() else { return Err(project_refresh_busy()) };
        if session.apply_project_refresh(prepared, &seed) { Ok(()) } else { Err(project_refresh_busy()) }
    }

    /// One non-blocking refresh attempt only while `root` is still the open project. Returns
    /// [`ProjectRefreshOutcome::NotOpen`] without touching the session when another project (or
    /// none) is open, leaving the target's findings on disk for when it is opened again.
    pub fn try_refresh_open_project_at(&self, root: &std::path::Path) -> Result<ProjectRefreshOutcome, ToolError> {
        self.try_refresh_open_project_at_observing(root, || {})
    }

    /// [`Engine::try_refresh_open_project_at`] with a hook after the read and before its apply, so
    /// a test can invalidate the prepared snapshot.
    fn try_refresh_open_project_at_observing(&self, root: &std::path::Path, after_prepare: impl FnOnce()) -> Result<ProjectRefreshOutcome, ToolError> {
        let root = crate::workspace::normalized(root);
        let (seed, project) = {
            let Some(session) = self.try_session() else { return Ok(ProjectRefreshOutcome::Busy) };
            match &session.project {
                Some(project) if crate::workspace::normalized(&project.root) == root => (session.project_refresh_seed(&project.root), project.clone()),
                _ => return Ok(ProjectRefreshOutcome::NotOpen),
            }
        };
        let prepared = crate::session::PreparedProjectRefresh::read(project, &seed)?;
        after_prepare();
        let Some(mut session) = self.try_session() else { return Ok(ProjectRefreshOutcome::Changed) };
        if session.project.as_ref().is_none_or(|project| crate::workspace::normalized(&project.root) != root) {
            return Ok(ProjectRefreshOutcome::NotOpen);
        }
        if session.apply_project_refresh(prepared, &seed) { Ok(ProjectRefreshOutcome::Refreshed) } else { Ok(ProjectRefreshOutcome::Changed) }
    }

    /// Load the asset keys this engine and the runs beside it spend from, and use them in
    /// `session` (this engine's, which the caller holds). Loads take turns, so keys read before a
    /// change can't land after it; tool calls don't wait for `read` (the keychain can be slow).
    pub fn load_asset_keys(
        &self,
        session: &mut Session,
        read: impl FnOnce() -> tools::asset_tools::AssetKeys,
    ) -> std::sync::Arc<tools::asset_tools::AssetKeys> {
        let turn = self.asset_keys.loading.lock().unwrap_or_else(PoisonError::into_inner);
        turn.label("Read the asset keys");
        let keys = std::sync::Arc::new(read());
        *self.asset_keys.keys.lock().unwrap_or_else(PoisonError::into_inner) = Some(keys.clone());
        session.ext.insert(keys.clone());
        keys
    }

    /// A run here (or beside this engine) loaded asset keys.
    pub fn asset_keys_loaded(&self) -> bool {
        self.asset_keys.keys.lock().unwrap_or_else(PoisonError::into_inner).is_some()
    }

    /// The engine this one works beside, if it was made with [`Engine::for_a_run`].
    pub fn app(&self) -> Option<std::sync::Arc<Engine>> {
        self.app.as_ref().and_then(std::sync::Weak::upgrade)
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Lock the session (recovering from a poisoned lock rather than cascading a panic).
    #[track_caller]
    pub fn session(&self) -> MutexGuard<'_, Session> {
        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        self.settle(&mut session);
        session
    }

    /// The root of the project open now, without waiting for a tool that holds the session (a long
    /// job can hold it for minutes). When the session is busy, this is the root it showed the last
    /// time it was locked. A project switched during one hold shows only at the next lock.
    pub fn shown_project_root(&self) -> Option<std::path::PathBuf> {
        match self.try_session() {
            Some(session) => session.project_root(),
            None => self.shown_root.lock().unwrap_or_else(PoisonError::into_inner).clone(),
        }
    }

    /// Try to lock without blocking (the UI uses this so a long tool never freezes a frame).
    #[track_caller]
    pub fn try_session(&self) -> Option<MutexGuard<'_, Session>> {
        let mut session = match self.session.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        self.settle(&mut session);
        Some(session)
    }

    /// Take pending sign-in evidence into `session`'s ledger when it belongs to the project open
    /// now (or to no project, with none open). Evidence for another project is already in that
    /// project's store, so it's dropped from memory here, not recorded in the wrong ledger.
    fn settle(&self, session: &mut Session) {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
        let open = session.project_root();
        *self.shown_root.lock().unwrap_or_else(PoisonError::into_inner) = open.clone();
        for (root, ev) in pending {
            if root == open
                && let Err(e) = session.record(ev)
            {
                log::warn!("couldn't record a stopped sign-in's evidence: {}", e.message);
            }
        }
    }

    pub fn availability(&self, spec: &ToolSpec, session: &Session) -> Availability {
        if let Some(no) = clean_room::availability(spec.id, self.registry.is_plugins(spec.id), session.clean_room()) {
            return no;
        }
        match spec.requires {
            Requires::Nothing => Availability::ok(),
            Requires::Target => {
                if session.active_id().is_some() {
                    Availability::ok()
                } else {
                    Availability::no("Nothing is open yet.", "Open a file, app or folder first.")
                }
            }
            Requires::Ghidra => {
                if !session.clean_room() {
                    let st = session.settings.ghidra_status();
                    if st.state.usable() {
                        Availability::ok()
                    } else {
                        // The verdict looked up once, so the words can't describe another state.
                        let (reason, remediation) = tools::deep::why_not_ghidra(&st);
                        Availability::no(reason, remediation)
                    }
                } else {
                    Availability::no("This needs Deep mode (with Ghidra), and you're in Clean room mode.", "Turn on Deep mode in the title bar or Settings.")
                }
            }
            Requires::Engine(id) => match session.settings.engine_path(id) {
                Some(_) => Availability::ok(),
                None => {
                    let (reason, remediation) = session.settings.engine_not_found(id);
                    Availability::no(reason, remediation)
                }
            },
            Requires::Os(hosts) => {
                if hosts.contains(&std::env::consts::OS) {
                    Availability::ok()
                } else {
                    let names = hosts.iter().map(|h| match *h {
                        "macos" => "macOS",
                        "windows" => "Windows",
                        "linux" => "Linux",
                        other => other,
                    });
                    let names = names.collect::<Vec<_>>().join(" or ");
                    Availability::no(
                        format!("This needs {names} and is not available on this host ({}).", craft_anything_evidence::host_triple()),
                        format!("Run it on {names}."),
                    )
                }
            }
        }
    }

    /// Run a tool by id. When a project is open, the call is appended to its journal.
    pub fn call(&self, id: &str, params: Value, opts: CallOptions<'_>) -> Result<ToolOutput, ToolError> {
        let started = std::time::Instant::now();
        let logged_params = journal::bounded(&params);
        let caller = opts.caller;
        let mut journal_at = JournalAt::Live;
        let result = self.call_inner(id, params, opts, &mut journal_at);
        let outcome = match &result {
            Ok(ToolOutput::Evidence(ev)) => serde_json::json!({"ok": true, "evidence_id": ev.id}),
            Ok(ToolOutput::Value(_)) => serde_json::json!({"ok": true}),
            Err(e) => serde_json::json!({"ok": false, "error_code": e.code, "error": e.message}),
        };
        let mut entry = serde_json::json!({"tool": id, "caller": caller, "params": logged_params, "duration_ms": started.elapsed().as_millis() as u64});
        if let (Some(m), serde_json::Value::Object(o)) = (entry.as_object_mut(), outcome) {
            m.extend(o);
        }
        match journal_at {
            JournalAt::Live => self.journal("tool_call", entry),
            // Written without the session: the call may have been stopped while another tool holds it.
            JournalAt::Project(Some(root)) => journal::append(&root, "tool_call", entry),
            JournalAt::Project(None) => {}
        }
        result
    }

    /// Append an entry to the open project's journal (no-op without a project). Never fails.
    pub fn journal(&self, kind: &str, entry: Value) {
        let root = self.session().project.as_ref().map(|p| p.root.clone());
        if let Some(root) = root {
            journal::append(&root, kind, entry);
        }
    }

    fn call_inner(&self, id: &str, params: Value, opts: CallOptions<'_>, journal_at: &mut JournalAt) -> Result<ToolOutput, ToolError> {
        let spec = *self.registry.get(id).ok_or_else(|| {
            ToolError::invalid(format!("No tool named {id}")).with_remediation("List tools with `craft-anything-cli commands` or the command palette.")
        })?;
        // Stop works while waiting for the session, and a holder that looks stuck is an error here,
        // not a wait forever. Tools are long jobs: the label says so (they have their own deadlines).
        let cancel = opts.cancel.clone();
        let mut session = match self.session.lock_unless(&|| cancel.is_cancelled()) {
            Ok(g) => {
                let mut g = g.unwrap_or_else(PoisonError::into_inner);
                self.settle(&mut g);
                g
            }
            Err(craft_anything_platform::sync::GaveUp::Stopped) => return Err(ToolError::cancelled()),
            Err(craft_anything_platform::sync::GaveUp::Stuck(why)) => {
                return Err(ToolError::new(ErrorCode::TimedOut, format!("{} couldn't start because another part of the app is stuck.", spec.title))
                    .with_remediation("Restart the app; your work is kept.")
                    .with_details(serde_json::json!({"lock": why})));
            }
        };
        session.label(spec.id);
        // Never waits: if the app's session is busy, this call goes by what it last saw, except for
        // approvals (below), which it can't then check.
        let followed = match self.app() {
            Some(app) => app.try_session().map(|app| session.follow(&app)).is_some(),
            None => true,
        };
        if let Some(keys) = self.asset_keys.keys.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            session.ext.insert(keys);
        }
        if session.clean_room() && !clean_room::allows(spec.id) {
            return Err(clean_room::refusal(spec.id, self.registry.is_plugins(spec.id)));
        }
        let avail = self.availability(&spec, &session);
        if !avail.available {
            let code = match spec.requires {
                Requires::Target => ErrorCode::NotFound,
                // A missing external engine (adb, frida, Ghidra…) is a provider problem, not a
                // capability the build lacks; agents branch on this to offer an install. The
                // handler says the same for Ghidra (`NotUsed::error_code`).
                Requires::Engine(_) | Requires::Ghidra => ErrorCode::EngineMissing,
                _ => ErrorCode::FeatureMissing,
            };
            let mut err = ToolError::new(code, avail.reason.unwrap_or_default());
            err.remediation = avail.remediation;
            if matches!(spec.requires, Requires::Os(_)) {
                err = err.with_details(serde_json::json!({"reason": "wrong_os", "tool": spec.id}));
            }
            return Err(err);
        }
        if spec.effects.needs_consent() && opts.consent != Consent::Granted {
            // Approvals last seen aren't approvals now: the person may have turned asking back on.
            let allowed = followed && (!session.settings.ask_before_running || session.project.as_ref().is_some_and(|p| p.is_allowed(spec.id)));
            if !allowed {
                return Err(ToolError::new(ErrorCode::ConsentRequired, format!("{} runs code or changes a device, so it needs your OK first.", spec.title))
                    .with_remediation("Approve it when asked, or allow it for this project in Settings.")
                    .with_details(serde_json::json!({"tool": spec.id})));
            }
        }
        // A model sometimes writes a number or a boolean as text (`"limit": "200"`): where the
        // tool's schema says the value is one, it's read as one rather than refused. A builder
        // used to retry the refused call until the run was out of room (#1825).
        let params = tool::params_as_schema(&self.registry.input_schema(&spec), params);
        let run = spec.run;
        let invoke = |session: &mut Session| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut ctx = Ctx { tool: spec.id, session, cancel: opts.cancel.clone(), progress: opts.progress, caller: opts.caller };
                run(&mut ctx, params)
            }))
        };
        if spec.id == tools::site_sign_in::SIGN_IN_TOOL {
            // Sign-in needs launch settings, not exclusive access to the person's live session.
            let mut isolated = Session::isolated(&session.config_dir());
            isolated.settings = session.settings.clone();
            isolated.deep_for_run = session.deep_for_run;
            // The window may stay open while the person opens another project: what it saved
            // belongs to the project it was started from.
            let started_in = session.project.clone();
            *journal_at = JournalAt::Project(started_in.as_ref().map(|p| p.root.clone()));
            drop(session);
            let output = Self::finished(spec.id, spec.title, invoke(&mut isolated))?;
            self.record_sign_in(spec.id, &output, started_in.as_ref(), &cancel)?;
            return Ok(output);
        }
        let mut output = Self::finished(spec.id, spec.title, invoke(&mut session))?;
        if let ToolOutput::Evidence(ev) = &mut output {
            // The record says it itself, since other tools and reports show it again later.
            ev.carries_target_content |= spec.effects.contains(Effects::CARRIES_TARGET_CONTENT);
            session.record((**ev).clone())?;
        }
        Ok(output)
    }

    /// A tool's own result, or its panic as an error (logged) instead of a crash.
    fn finished(id: &str, title: &str, result: std::thread::Result<Result<ToolOutput, ToolError>>) -> Result<ToolOutput, ToolError> {
        match result {
            Ok(r) => r,
            Err(panic) => {
                let what = panic.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_default();
                log::error!("tool {id} panicked: {what}");
                Err(ToolError::internal(format!("{title} hit a bug and stopped safely. Your work is kept. ({what})")))
            }
        }
    }

    /// Record a finished sign-in's evidence in the project it started in. The live session is
    /// waited for only until Stop; then, or when another project is open by now, the evidence goes
    /// straight to the starting project's store, so a saved profile is never left unrecorded.
    fn record_sign_in(&self, tool: &'static str, output: &ToolOutput, started_in: Option<&project::Project>, cancel: &CancelToken) -> Result<(), ToolError> {
        let ToolOutput::Evidence(ev) = output else { return Ok(()) };
        let root = started_in.map(|p| &p.root);
        if let Ok(guard) = self.session.lock_unless(&|| cancel.is_cancelled()) {
            let mut session = guard.unwrap_or_else(PoisonError::into_inner);
            self.settle(&mut session);
            session.label(tool);
            if session.project.as_ref().map(|p| &p.root) == root {
                return session.record((**ev).clone());
            }
            // Another project is open now: its ledger isn't where this belongs.
            return started_in.map_or(Ok(()), |project| project.store_evidence(ev));
        }
        // Stopped while another tool holds the session: keep it on disk now and in the ledger later.
        if let Some(project) = started_in {
            project.store_evidence(ev)?;
        }
        self.pending.lock().unwrap_or_else(PoisonError::into_inner).push((root.cloned(), (**ev).clone()));
        Ok(())
    }
}

/// Where [`Engine::call`] journals a call: the live session's project, or one fixed when the call
/// started (a sign-in that ran without holding the session).
enum JournalAt {
    Live,
    Project(Option<std::path::PathBuf>),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Replace only the browser callback; authorization and dispatch remain the real path.
    fn sign_in_engine(run: tool::ToolFn) -> std::sync::Arc<Engine> {
        let mut session = crate::testing::session();
        session.settings.engines.tools.chromium = Some(std::env::current_exe().unwrap());
        let mut specs = tools::all();
        specs.iter_mut().find(|s| s.id == tools::site_sign_in::SIGN_IN_TOOL).unwrap().run = run;
        std::sync::Arc::new(Engine {
            registry: Registry::new(specs),
            session: Mutex::new(session),
            pending: Mutex::new(Vec::new()),
            shown_root: Mutex::new(None),
            app: None,
            asset_keys: AssetKeysCell::default(),
        })
    }

    #[test]
    fn sign_in_wait_leaves_session_available_and_records_even_after_stop() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        use std::time::{Duration, Instant};
        fn waiting(ctx: &mut Ctx<'_>, _: Value) -> Result<ToolOutput, ToolError> {
            assert!(ctx.session.settings.deep_mode);
            assert!(ctx.session.settings.engines.tools.chromium.is_some());
            assert!(ctx.session.project.is_none());
            assert!(ctx.session.ext.get::<EngineRef>().is_none());
            ctx.report(None, "waiting for the person");
            assert!(ctx.cancel.is_cancelled());
            ctx.session.settings.deep_mode = false;
            let forget = tools::site_sign_in::specs().into_iter().find(|s| s.id == tools::site_sign_in::SIGN_OUT_TOOL).unwrap();
            (forget.run)(ctx, serde_json::json!({"url": "https://example.com"}))
        }
        let e = sign_in_engine(waiting);
        let config = e.session().config_dir();
        let release = Arc::new(AtomicBool::new(false));
        let gate = release.clone();
        let (started, entered) = mpsc::channel();
        let cancel = CancelToken::default();
        let stop = cancel.clone();
        let worker = e.clone();
        let sign_in = std::thread::spawn(move || {
            let progress = move |_: Progress| {
                started.send(()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !gate.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::park_timeout(Duration::from_millis(5));
                }
            };
            worker.call(
                tools::site_sign_in::SIGN_IN_TOOL,
                Value::Null,
                CallOptions::new(Caller::Cli).with_consent(Consent::Granted).with_cancel(cancel).with_progress(&progress),
            )
        });
        let waiting = entered.recv_timeout(Duration::from_secs(5));
        let worker = e.clone();
        let (sent, received) = mpsc::channel();
        let other = std::thread::spawn(move || {
            let result = worker.call("core_session_show", Value::Null, CallOptions::new(Caller::Cli));
            let _ = sent.send(result);
        });
        let concurrent = received.recv_timeout(Duration::from_secs(2));
        stop.cancel();
        release.store(true, Ordering::Release);
        let output = sign_in.join().unwrap().unwrap();
        other.join().unwrap();
        waiting.unwrap();
        concurrent.expect("another tool must complete before sign-in is released").unwrap();
        let ToolOutput::Evidence(ev) = output else { panic!("expected saved evidence") };
        let session = e.session();
        assert_eq!(session.config_dir(), config);
        assert!(session.settings.deep_mode, "the snapshot must not overwrite live settings");
        assert_eq!(session.ledger().filter(|record| record.id == ev.id).count(), 1);
    }

    /// A sign-in held at its window until `gate` opens; it then returns sign-out evidence.
    fn gated_sign_in(
        e: &std::sync::Arc<Engine>,
        cancel: CancelToken,
        gate: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> (std::thread::JoinHandle<Result<ToolOutput, ToolError>>, std::sync::mpsc::Receiver<()>) {
        let (started, entered) = std::sync::mpsc::channel();
        let worker = e.clone();
        let handle = std::thread::spawn(move || {
            let progress = move |_: Progress| {
                let _ = started.send(());
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !gate.load(std::sync::atomic::Ordering::Acquire) && std::time::Instant::now() < deadline {
                    std::thread::park_timeout(std::time::Duration::from_millis(5));
                }
            };
            worker.call(
                tools::site_sign_in::SIGN_IN_TOOL,
                Value::Null,
                CallOptions::new(Caller::Cli).with_consent(Consent::Granted).with_cancel(cancel).with_progress(&progress),
            )
        });
        (handle, entered)
    }

    fn signs_out(ctx: &mut Ctx<'_>, _: Value) -> Result<ToolOutput, ToolError> {
        ctx.report(None, "waiting for the person");
        let forget = tools::site_sign_in::specs().into_iter().find(|s| s.id == tools::site_sign_in::SIGN_OUT_TOOL).unwrap();
        (forget.run)(ctx, serde_json::json!({"url": "https://example.com"}))
    }

    fn journalled_sign_ins(root: &std::path::Path) -> usize {
        journal::days(root)
            .iter()
            .flat_map(|d| journal::read_day(root, d))
            .filter(|entry| entry.to_string().contains(tools::site_sign_in::SIGN_IN_TOOL))
            .count()
    }

    #[test]
    fn the_project_root_is_read_without_waiting_for_a_busy_session() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a"), "A", project::Purpose::default()).unwrap();
        let e = std::sync::Arc::new(Engine::new(crate::testing::session()));
        e.session().project = Some(a.clone());
        let held = e.session();
        let (tx, rx) = std::sync::mpsc::channel();
        let other = e.clone();
        std::thread::spawn(move || {
            let _ = tx.send(other.shown_project_root());
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        assert_eq!(got.expect("the read waited for the session").as_deref(), Some(a.root.as_path()));
    }

    /// A retry after another call switches projects reloads the saved grant for the requested project.
    #[test]
    fn opening_a_project_retries_with_saved_metadata_after_a_switch() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let b = project::Project::create(&dir.path().join("b.cany"), "B", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        let worker = engine.clone();
        let b_root = b.root.clone();
        let mut injected = false;
        engine
            .open_project_observing(a.clone(), move |_| {
                if injected {
                    return;
                }
                injected = true;
                let mut session = worker.session();
                {
                    let open = session.project_mut().unwrap();
                    open.meta.allowed_tools.push("run_program".into());
                    open.save_meta().unwrap();
                }
                let b = project::Project::open(&b_root).unwrap();
                session.open_project(b).unwrap();
            })
            .unwrap();
        let open = engine.session().project.clone().unwrap();
        assert_eq!(open.root, a.root);
        assert_eq!(open.meta.allowed_tools, ["run_program"]);
    }

    /// A permission grant saved to disk during contention survives retries and the lock fallback.
    #[test]
    fn opening_a_project_keeps_a_permission_grant_saved_during_contention() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        let worker = engine.clone();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_calls = calls.clone();
        engine
            .open_project_observing(a.clone(), move |_| {
                let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut session = worker.session();
                if call == 0 {
                    let open = session.project_mut().unwrap();
                    open.meta.allowed_tools.push("run_program".into());
                    open.save_meta().unwrap();
                } else {
                    let _ = session.project_mut();
                }
            })
            .unwrap();
        assert_eq!(hook_calls.load(std::sync::atomic::Ordering::SeqCst), 8, "all optimistic attempts were contended");
        let open = engine.session().project.clone().unwrap();
        assert_eq!(open.root, a.root);
        assert_eq!(open.meta.allowed_tools, ["run_program"]);
    }

    /// An unsaved live permission grant does not survive an open over disk metadata.
    #[test]
    fn opening_a_project_does_not_keep_an_unsaved_live_permission() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        let worker = engine.clone();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        engine
            .open_project_observing(a.clone(), move |_| {
                let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut session = worker.session();
                if call == 0 {
                    session.project_mut().unwrap().meta.allowed_tools.push("live_only".into());
                } else {
                    let _ = session.project_mut();
                }
            })
            .unwrap();
        assert!(engine.session().project.as_ref().unwrap().meta.allowed_tools.is_empty());
    }

    /// Metadata changed by another handle during the lock-held fallback read is synced.
    #[test]
    fn opening_a_project_fallback_syncs_metadata_changed_during_its_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        a.meta.allowed_tools.push("run_program".into());
        a.save_meta().unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        let worker = engine.clone();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_calls = calls.clone();
        let root = a.root.clone();
        let mut injected = false;
        let attached = engine
            .open_project_inner(
                a.clone(),
                true,
                None,
                move |_| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = worker.session().project_mut();
                },
                move || {
                    if injected {
                        return;
                    }
                    injected = true;
                    let mut current = project::Project::open(&root).unwrap();
                    current.meta.allowed_tools.clear();
                    current.save_meta().unwrap();
                },
            )
            .unwrap();
        assert!(attached);
        assert_eq!(hook_calls.load(std::sync::atomic::Ordering::SeqCst), 8);
        assert!(engine.session().project.as_ref().unwrap().meta.allowed_tools.is_empty(), "the fallback read installs the synced disk metadata");
    }

    /// A fallback open whose metadata disappears during its read keeps the previous project and
    /// targets in place.
    #[test]
    fn opening_a_project_fallback_keeps_the_previous_project_when_metadata_disappears() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        let target = crate::target::Target::from_bytes(dir.path().join("tool.bin"), "tool.bin".into(), b"\x7fELF\x02\x01".to_vec());
        let target_id = engine.session().add_target(target);
        let worker = engine.clone();
        let root = a.root.clone();
        let error = engine
            .open_project_inner(
                a.clone(),
                false,
                None,
                move |_| {
                    let _ = worker.session().project_mut();
                },
                move || std::fs::rename(root.join("project.toml"), root.join("project.toml.bak")).unwrap(),
            )
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
        let session = engine.session();
        assert_eq!(session.project_root(), Some(a.root));
        assert!(session.target(&target_id).is_some(), "the previous target stays open");
    }

    /// An open whose metadata disappears after its read leaves the previous project and targets
    /// untouched.
    #[test]
    fn opening_a_project_keeps_the_previous_project_when_metadata_disappears_during_the_read() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let engine = Engine::new(crate::testing::session());
        engine.open_project(a.clone()).unwrap();
        let target = crate::target::Target::from_bytes(dir.path().join("tool.bin"), "tool.bin".into(), b"\x7fELF\x02\x01".to_vec());
        let target_id = engine.session().add_target(target);
        let root = a.root.clone();
        let mut removed = false;
        let error = engine
            .open_project_observing(a.clone(), move |_| {
                if removed {
                    return;
                }
                removed = true;
                std::fs::rename(root.join("project.toml"), root.join("project.toml.bak")).unwrap();
            })
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
        let session = engine.session();
        assert_eq!(session.project_root(), Some(a.root));
        assert!(session.target(&target_id).is_some(), "the previous target stays open");
    }

    /// A disk-only metadata removal during the read is retried even without a session change.
    #[test]
    fn opening_a_project_retries_a_metadata_removal_saved_during_the_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        a.meta.allowed_tools.push("run_program".into());
        a.save_meta().unwrap();
        let stale = project::Project::open(&a.root).unwrap();
        let engine = Engine::new(crate::testing::session());
        let root = a.root.clone();
        let mut injected = false;
        engine
            .open_project_observing(stale, move |_| {
                if injected {
                    return;
                }
                injected = true;
                let mut current = project::Project::open(&root).unwrap();
                current.meta.allowed_tools.clear();
                current.save_meta().unwrap();
            })
            .unwrap();
        assert!(engine.session().project.as_ref().unwrap().meta.allowed_tools.is_empty());
    }

    /// A saved removal beats a stale live grant on a project opened during retries and fallback.
    #[test]
    fn opening_a_project_keeps_a_saved_removal_over_a_project_opened_during_the_operation() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        a.meta.allowed_tools.push("run_program".into());
        a.save_meta().unwrap();
        let stale = project::Project::open(&a.root).unwrap();

        // Retry path: the target opens in the session with a stale live grant while disk removes it.
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        let worker = engine.clone();
        let root = a.root.clone();
        let live = stale.clone();
        let mut injected = false;
        engine
            .open_project_observing(stale.clone(), move |_| {
                if injected {
                    return;
                }
                injected = true;
                let mut current = project::Project::open(&root).unwrap();
                current.meta.allowed_tools.clear();
                current.save_meta().unwrap();
                worker.session().open_project(live.clone()).unwrap();
            })
            .unwrap();
        assert!(engine.session().project.as_ref().unwrap().meta.allowed_tools.is_empty(), "disk removal wins over a project opened during the retry");

        // Fallback path: every optimistic attempt is stale until the locked fallback.
        a.meta.allowed_tools = vec!["run_program".into()];
        a.save_meta().unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        let worker = engine.clone();
        let root = a.root.clone();
        let live = project::Project::open(&a.root).unwrap();
        let stale = live.clone();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_calls = calls.clone();
        engine
            .open_project_observing(stale, move |_| {
                let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut session = worker.session();
                if call == 0 {
                    let mut current = project::Project::open(&root).unwrap();
                    current.meta.allowed_tools.clear();
                    current.save_meta().unwrap();
                    session.open_project(live.clone()).unwrap();
                } else {
                    let _ = session.project_mut();
                }
            })
            .unwrap();
        assert_eq!(hook_calls.load(std::sync::atomic::Ordering::SeqCst), 8);
        assert!(engine.session().project.as_ref().unwrap().meta.allowed_tools.is_empty(), "disk removal wins over a project opened during the fallback");
    }

    /// An unreadable project.toml fails the open instead of installing stale metadata.
    #[test]
    fn opening_a_project_fails_when_its_metadata_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        a.meta.allowed_tools.push("run_program".into());
        a.save_meta().unwrap();
        let engine = Engine::new(crate::testing::session());
        let root = a.root.clone();
        std::fs::remove_file(root.join("project.toml")).unwrap();

        let error = engine.open_project(a).unwrap_err();
        assert_eq!(error.code, ErrorCode::NotFound);
        assert!(error.message.contains(&root.display().to_string()), "{}", error.message);
        assert!(engine.session().project.is_none(), "stale metadata was not installed");
    }

    /// A saved allow-list removal during the read is observed on retry.
    #[test]
    fn opening_a_project_retry_observes_a_removal_saved_during_the_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        a.meta.allowed_tools.push("run_program".into());
        a.save_meta().unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        let worker = engine.clone();
        let mut injected = false;
        engine
            .open_project_observing(a.clone(), move |_| {
                if injected {
                    return;
                }
                injected = true;
                let mut session = worker.session();
                let open = session.project_mut().unwrap();
                open.meta.allowed_tools.clear();
                open.save_meta().unwrap();
            })
            .unwrap();
        assert!(engine.session().project.as_ref().unwrap().meta.allowed_tools.is_empty());
    }

    /// Metadata saved through a separate project handle is reloaded on retry.
    #[test]
    fn opening_a_project_retry_observes_metadata_saved_by_a_separate_handle() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let b = project::Project::create(&dir.path().join("b.cany"), "B", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        let worker = engine.clone();
        let a_root = a.root.clone();
        let b_root = b.root.clone();
        let mut injected = false;
        engine
            .open_project_observing(a.clone(), move |_| {
                if injected {
                    return;
                }
                injected = true;
                // A separate handle saves new metadata without touching this session's project.
                let mut external = project::Project::open(&a_root).unwrap();
                external.meta.allowed_tools.push("disk_only".into());
                external.save_meta().unwrap();
                let mut session = worker.session();
                let b = project::Project::open(&b_root).unwrap();
                session.open_project(b).unwrap();
            })
            .unwrap();
        let open = engine.session().project.clone().unwrap();
        assert_eq!(open.root, a.root);
        assert_eq!(open.meta.allowed_tools, ["disk_only"]);
    }

    /// Stale supplied metadata cannot overwrite newer saved metadata or removals.
    #[test]
    fn opening_a_project_uses_saved_metadata_over_a_stale_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let stale = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let mut current = stale.clone();
        current.meta.name = "Renamed on disk".into();
        current.meta.allowed_tools.push("run_program".into());
        current.save_meta().unwrap();
        let engine = Engine::new(crate::testing::session());
        engine.open_project(current.clone()).unwrap();

        // A snapshot from before the saved grant can't overwrite current disk metadata.
        engine.open_project(stale).unwrap();
        assert_eq!(engine.session().project.clone().unwrap().meta, current.meta);

        // The same check keeps a saved removal when a stale snapshot still grants the tool.
        let stale_grant = current.clone();
        current.meta.allowed_tools.clear();
        current.save_meta().unwrap();
        engine.open_project(stale_grant).unwrap();
        let open = engine.session().project.clone().unwrap();
        assert_eq!(open.meta, current.meta);
        assert!(open.meta.allowed_tools.is_empty());
    }

    /// Attach yields when targets change, another project opens, or its workspace is detached mid-read.
    #[test]
    fn attaching_a_project_yields_to_newer_desktop_ownership_changes() {
        let dir = tempfile::tempdir().unwrap();
        let build = project::Project::create(&dir.path().join("build.cany"), "Build", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        let worker = engine.clone();
        let target = crate::target::Target::from_bytes(dir.path().join("tool.bin"), "tool.bin".into(), b"\x7fELF\x02\x01".to_vec());
        let mut injected = false;
        let attached = engine
            .open_project_inner(
                build,
                true,
                None,
                move |_| {
                    if injected {
                        return;
                    }
                    injected = true;
                    let mut session = worker.session();
                    session.detach_workspace_investigation();
                    session.add_target(target.clone());
                },
                || {},
            )
            .unwrap();
        assert!(!attached, "attach yields to a detached target opened during its read");
        {
            let session = engine.session();
            assert!(session.project.is_none(), "the build investigation was not installed");
            assert_eq!(session.targets().count(), 1, "the separately opened target stays");
        }

        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let b = project::Project::create(&dir.path().join("b.cany"), "B", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        let worker = engine.clone();
        let b_for_hook = b.clone();
        let mut injected = false;
        let attached = engine
            .open_project_inner(
                a,
                true,
                None,
                move |_| {
                    if injected {
                        return;
                    }
                    injected = true;
                    worker.session().open_project(b_for_hook.clone()).unwrap();
                },
                || {},
            )
            .unwrap();
        assert!(!attached, "attach yields to another project opened during its read");
        assert_eq!(engine.session().project_root(), Some(b.root));

        let workspace = crate::workspace::Workspace::create(&dir.path().join("workspace"), "Arena", "Build it", crate::workspace::TargetRef::None).unwrap();
        let build = project::Project::create(&workspace.investigation_dir(), "Arena", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(build.clone()).unwrap();
        let worker = engine.clone();
        let mut injected = false;
        let attached = engine
            .open_project_inner(
                build,
                true,
                None,
                move |_| {
                    if injected {
                        return;
                    }
                    injected = true;
                    assert!(worker.session().detach_workspace_investigation());
                },
                || {},
            )
            .unwrap();
        assert!(!attached, "attach yields when its open workspace investigation is detached during the read");
        assert!(engine.session().project.is_none(), "the detached workspace is not reattached");
    }

    /// Attach yields when a desktop action replaces a target under the same id and selection.
    #[test]
    fn attaching_a_project_yields_to_a_same_id_target_replacement() {
        use crate::target::{RawSpec, Target, TargetKind};

        let dir = tempfile::tempdir().unwrap();
        let desktop = project::Project::create(&dir.path().join("desktop.cany"), "Desktop", project::Purpose::default()).unwrap();
        let build = project::Project::create(&dir.path().join("build.cany"), "Build", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(desktop.clone()).unwrap();
        let mut target = Target::from_bytes(dir.path().join("raw.bin"), "raw.bin".into(), vec![0x90, 0x90, 0xC3]);
        target.kind = TargetKind::RawBinary;
        target.raw = Some(RawSpec { architecture: "x86_64".into(), entry_point: 0x1000 });
        let id = engine.session().add_target(target);
        let mut replacement = engine.session().target(&id).unwrap().target.clone();
        replacement.raw = Some(RawSpec { architecture: "arm64".into(), entry_point: 0x1000 });
        let worker = engine.clone();
        let mut injected = false;
        let attached = engine
            .open_project_inner(
                build,
                true,
                None,
                move |_| {
                    if injected {
                        return;
                    }
                    injected = true;
                    worker.session().add_target(replacement.clone());
                },
                || {},
            )
            .unwrap();
        assert!(!attached, "attach yields to a same-id target replacement");
        let session = engine.session();
        assert_eq!(session.project_root(), Some(desktop.root.clone()));
        assert_eq!(session.target(&id).unwrap().target.raw.as_ref().map(|raw| raw.architecture.as_str()), Some("arm64"));
    }

    /// Attach yields when a desktop detach attempt happens before the target open that follows,
    /// even when no project was attached at the detach step.
    #[test]
    fn attaching_a_project_yields_to_a_detach_before_a_target_opens() {
        let dir = tempfile::tempdir().unwrap();
        let build = project::Project::create(&dir.path().join("build.cany"), "Build", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        let ownership = engine.attach_ownership();
        let worker = engine.clone();
        let mut injected = false;
        let attached = engine
            .open_project_inner(
                build,
                true,
                Some(ownership.0),
                move |_| {
                    if injected {
                        return;
                    }
                    injected = true;
                    assert!(!worker.session().detach_workspace_investigation(), "no build project is attached yet");
                },
                || {},
            )
            .unwrap();
        assert!(!attached, "a pending attach yields to the desktop detach attempt");
        let mut session = engine.session();
        assert!(session.project.is_none(), "the session stays free for the desktop target open");
        let target = crate::target::Target::from_bytes(dir.path().join("independent.bin"), "independent.bin".into(), b"independent".to_vec());
        let target_id = session.add_target(target);
        assert_eq!(session.project_root(), None);
        assert!(session.target(&target_id).is_some(), "the following target open stays outside any build project");
    }

    /// Attach yields to targetless project switches and ignores failed target closes.
    #[test]
    fn attaching_a_project_yields_after_a_targetless_project_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let b = project::Project::create(&dir.path().join("b.cany"), "B", project::Purpose::default()).unwrap();
        let build = project::Project::create(&dir.path().join("build.cany"), "Build", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        {
            let mut session = engine.session();
            let before = session.project_ownership();
            let missing: crate::target::TargetId = "t_missing".into();
            assert!(session.close_target(&missing).is_none());
            assert_eq!(session.project_ownership(), before, "a failed close must not look like a target change");
        }
        let worker = engine.clone();
        let b_for_hook = b.clone();
        let a_for_hook = a.clone();
        let mut injected = false;
        let attached = engine
            .open_project_inner(
                build,
                true,
                None,
                move |_| {
                    if injected {
                        return;
                    }
                    injected = true;
                    let mut session = worker.session();
                    session.open_project(b_for_hook.clone()).unwrap();
                    session.open_project(a_for_hook.clone()).unwrap();
                },
                || {},
            )
            .unwrap();
        assert!(!attached, "a project round trip during the read must yield attach");
        assert_eq!(engine.session().project_root(), Some(a.root));
    }

    /// Post-open metadata sync updates readable metadata and keeps the verified project when
    /// metadata cannot be read.
    #[test]
    fn opened_project_metadata_sync_updates_readable_metadata_and_keeps_on_read_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let root = a.root.clone();
        let mut session = crate::testing::session();
        session.open_project(a.clone()).unwrap();
        let applied = a.meta.clone();
        a.meta.allowed_tools.push("run_program".into());
        a.save_meta().unwrap();
        Engine::sync_opened_metadata(&mut session, &root, &applied);
        assert_eq!(session.project.as_ref().unwrap().meta.allowed_tools, ["run_program"]);

        let applied = session.project.as_ref().unwrap().meta.clone();
        std::fs::rename(root.join("project.toml"), root.join("project.toml.bak")).unwrap();
        Engine::sync_opened_metadata(&mut session, &root, &applied);
        let open = session.project.as_ref().expect("the verified project stays open");
        assert_eq!(open.root, root);
        assert_eq!(open.meta, applied);
    }

    /// Attach still retries metadata-only changes during the read.
    #[test]
    fn attaching_a_project_still_retries_a_metadata_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        let worker = engine.clone();
        let mut injected = false;
        let attached = engine
            .open_project_inner(
                a,
                true,
                None,
                move |_| {
                    if injected {
                        return;
                    }
                    injected = true;
                    let mut session = worker.session();
                    let open = session.project_mut().unwrap();
                    open.meta.allowed_tools.push("run_program".into());
                    open.save_meta().unwrap();
                },
                || {},
            )
            .unwrap();
        assert!(attached, "a metadata-only change still retries");
        assert_eq!(engine.session().project.as_ref().unwrap().meta.allowed_tools, ["run_program"]);
    }

    /// Nonblocking target refresh reports busy and changed outcomes accurately.
    #[test]
    fn try_refresh_open_project_at_reports_busy_and_changed_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        let worker = engine.clone();
        let outcome = engine
            .try_refresh_open_project_at_observing(&a.root, move || {
                let _ = worker.session().project_mut();
            })
            .unwrap();
        assert_eq!(outcome, ProjectRefreshOutcome::Changed);
        assert_eq!(engine.try_refresh_open_project_at(&a.root).unwrap(), ProjectRefreshOutcome::Refreshed);
        let held = engine.session();
        assert_eq!(engine.try_refresh_open_project_at(&a.root).unwrap(), ProjectRefreshOutcome::Busy);
        drop(held);
    }

    /// Repeated contention falls back to an in-lock open with saved metadata.
    #[test]
    fn opening_a_project_fallback_reloads_saved_metadata_after_contention() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a.cany"), "A", project::Purpose::default()).unwrap();
        let b = project::Project::create(&dir.path().join("b.cany"), "B", project::Purpose::default()).unwrap();
        let engine = std::sync::Arc::new(Engine::new(crate::testing::session()));
        engine.open_project(a.clone()).unwrap();
        let worker = engine.clone();
        let b_root = b.root.clone();
        let mut attempts = 0;
        engine
            .open_project_observing(a.clone(), move |_| {
                attempts += 1;
                let mut session = worker.session();
                if attempts == 1 {
                    {
                        let open = session.project_mut().unwrap();
                        open.meta.allowed_tools.push("fallback_tool".into());
                        open.save_meta().unwrap();
                    }
                    let b = project::Project::open(&b_root).unwrap();
                    session.open_project(b).unwrap();
                } else {
                    let _ = session.project_mut();
                }
            })
            .unwrap();
        let open = engine.session().project.clone().unwrap();
        assert_eq!(open.root, a.root);
        assert_eq!(open.meta.allowed_tools, ["fallback_tool"]);
    }

    /// Review of #1459: another project opened while the window is open doesn't get the sign-in's record.
    #[test]
    fn sign_in_records_in_the_project_it_started_in() {
        use std::sync::{Arc, atomic::AtomicBool};
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = project::Project::create(&dirs.0.path().join("a"), "A", project::Purpose::default()).unwrap();
        let b = project::Project::create(&dirs.1.path().join("b"), "B", project::Purpose::default()).unwrap();
        let e = sign_in_engine(signs_out);
        e.session().project = Some(a.clone());
        let gate = Arc::new(AtomicBool::new(false));
        let (sign_in, entered) = gated_sign_in(&e, CancelToken::default(), gate.clone());
        entered.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        e.session().project = Some(b.clone());
        gate.store(true, std::sync::atomic::Ordering::Release);
        let ToolOutput::Evidence(ev) = sign_in.join().unwrap().unwrap() else { panic!("expected evidence") };
        assert!(a.load_evidence(&ev.id).is_ok(), "the starting project keeps the record");
        assert!(b.load_evidence(&ev.id).is_err(), "the project opened meanwhile doesn't get it");
        assert!(e.session().evidence(&ev.id).is_none(), "nor its ledger");
        assert_eq!((journalled_sign_ins(&a.root), journalled_sign_ins(&b.root)), (1, 0));
    }

    /// Review of #1459: Stop ends the wait for a session another tool holds; the record is still kept.
    #[test]
    fn a_stopped_sign_in_does_not_wait_for_a_busy_session_and_keeps_its_record() {
        use std::sync::{Arc, atomic::AtomicBool};
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a"), "A", project::Purpose::default()).unwrap();
        for with_project in [true, false] {
            let e = sign_in_engine(signs_out);
            if with_project {
                e.session().project = Some(a.clone());
            }
            let gate = Arc::new(AtomicBool::new(false));
            let cancel = CancelToken::default();
            let (sign_in, entered) = gated_sign_in(&e, cancel.clone(), gate.clone());
            entered.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            let busy = e.session();
            cancel.cancel();
            gate.store(true, std::sync::atomic::Ordering::Release);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !sign_in.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let finished = sign_in.is_finished();
            drop(busy);
            assert!(finished, "a stopped sign-in must not wait for the session (project: {with_project})");
            let ToolOutput::Evidence(ev) = sign_in.join().unwrap().unwrap() else { panic!("expected evidence") };
            if with_project {
                assert!(a.load_evidence(&ev.id).is_ok(), "the saved profile's evidence is kept");
                assert_eq!(journalled_sign_ins(&a.root), 1);
            }
            // Once the other tool lets go, the ledger has it too, once.
            let session = e.session();
            assert_eq!(session.ledger().filter(|r| r.id == ev.id).count(), 1, "project: {with_project}");
        }
    }

    /// A stopped sign-in's evidence waits for the project it started in, never another one.
    #[test]
    fn pending_sign_in_evidence_reaches_only_its_own_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let a = project::Project::create(&dir.path().join("a"), "A", project::Purpose::default()).unwrap();
        let e = sign_in_engine(signs_out);
        let mut s = crate::testing::session();
        let ToolOutput::Evidence(ev) = signs_out(
            &mut Ctx { tool: tools::site_sign_in::SIGN_IN_TOOL, session: &mut s, cancel: CancelToken::default(), progress: &no_progress, caller: Caller::Cli },
            Value::Null,
        )
        .unwrap() else {
            panic!("expected evidence")
        };
        e.pending.lock().unwrap().push((Some(a.root.clone()), (*ev).clone()));
        assert!(e.session().evidence(&ev.id).is_none(), "no project is open: not this ledger");
        assert!(e.pending.lock().unwrap().is_empty(), "and it isn't kept waiting forever");
        e.session().project = Some(a.clone());
        e.pending.lock().unwrap().push((Some(a.root.clone()), (*ev).clone()));
        assert!(e.session().evidence(&ev.id).is_some(), "its own project is open: recorded");
    }

    /// #943 review: a run whose app session is busy can't see whether the person turned asking
    /// back on, so it doesn't run what needs consent on the approvals it last saw.
    #[test]
    fn a_run_asks_when_it_cant_read_the_apps_approvals() {
        let mut s = crate::testing::session();
        s.settings.ask_before_running = false;
        let app = Engine::shared(s, Vec::new());
        let run = app.for_a_run(crate::testing::session);
        let p = serde_json::json!({"program": std::env::temp_dir().join("no-such-program.exe")});
        let capture = || run.call("native_window_capture", p.clone(), CallOptions::new(Caller::Mcp));
        assert!(capture().unwrap_err().message.contains("isn't a program file"), "the app says not to ask: past consent");
        let busy = app.session();
        assert_eq!(capture().unwrap_err().code, ErrorCode::ConsentRequired, "the app's session is busy");
        drop(busy);
        assert!(capture().unwrap_err().message.contains("isn't a program file"), "and once it's free, as before");
    }

    #[test]
    fn isolated_sign_in_still_requires_consent_and_contains_panics() {
        fn broken(_: &mut Ctx<'_>, _: Value) -> Result<ToolOutput, ToolError> {
            panic!("stand-in browser bug");
        }
        let e = sign_in_engine(broken);
        let refused = e.call(tools::site_sign_in::SIGN_IN_TOOL, Value::Null, CallOptions::new(Caller::Cli)).unwrap_err();
        assert_eq!(refused.code, ErrorCode::ConsentRequired);
        let failed = e.call(tools::site_sign_in::SIGN_IN_TOOL, Value::Null, CallOptions::new(Caller::Cli).with_consent(Consent::Granted)).unwrap_err();
        assert_eq!(failed.code, ErrorCode::Internal);
        assert!(e.call("core_session_show", Value::Null, CallOptions::new(Caller::Cli)).is_ok());
    }

    #[test]
    fn unknown_tool_is_an_error_not_a_panic() {
        let e = Engine::new(crate::testing::session());
        let err = e.call("no_such_tool", Value::Null, CallOptions::new(Caller::Cli)).unwrap_err();
        assert_eq!(err.code, ErrorCode::BadInput);
    }

    /// #841: Try again repeated "install a browser" for a person who had set a path to theirs.
    #[test]
    fn a_tool_says_when_the_path_set_for_its_engine_is_not_there() {
        let mut session = crate::testing::session();
        session.settings.engines.tools.chromium = Some("/nowhere/brave".into());
        let e = Engine::new(session);
        let err = e.call("web_site_open", serde_json::json!({"url": "https://example.com"}), CallOptions::new(Caller::Cli)).unwrap_err();
        assert_eq!(err.code, ErrorCode::EngineMissing);
        assert!(err.message.contains("isn't there") && err.message.contains("brave"), "{}", err.message);
    }

    /// Two API-key builds in one session wrote into whichever project started last.
    #[test]
    fn runs_with_their_own_engines_keep_to_their_own_projects() {
        use crate::inbox::InboxDir;
        use crate::workspace::{TargetRef, Workspace};
        let d = tempfile::tempdir().unwrap();
        let app = Engine::shared(crate::testing::session(), Vec::new());
        let start = |name: &str| {
            let ws = Workspace::create(d.path(), name, "A game", TargetRef::None).unwrap();
            let run = app.for_a_run(crate::testing::session);
            run.session().ext.insert(std::sync::Arc::new(InboxDir(ws.inbox_dir())));
            (ws, run)
        };
        let ((ws_a, a), (ws_b, b)) = (start("A"), start("B"));
        for (run, who) in [(&a, "a"), (&b, "b")] {
            run.call(
                "build_file_write",
                serde_json::json!({"path": "app/who.txt", "content": who}),
                CallOptions::new(Caller::Mcp).with_consent(Consent::Granted),
            )
            .unwrap();
        }
        assert_eq!(std::fs::read_to_string(ws_a.app_dir().join("who.txt")).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(ws_b.app_dir().join("who.txt")).unwrap(), "b");
        assert!(app.session().ext.get::<InboxDir>().is_none(), "the app's session isn't pointed anywhere by them");
    }

    /// What the person changes in the app reaches a run that's working: settings, a removed key,
    /// and what they've allowed for its project.
    #[test]
    fn a_run_with_its_own_engine_takes_on_changes_made_in_the_app() {
        use crate::project::{Project, Purpose};
        use crate::tools::asset_tools::AssetKeys;
        let d = tempfile::tempdir().unwrap();
        let project = Project::create(d.path(), "A", Purpose::default()).unwrap();
        let app = Engine::shared(crate::testing::session(), Vec::new());
        let run = app.for_a_run(crate::testing::session);
        run.load_asset_keys(&mut run.session(), || AssetKeys([("fal".to_string(), "k-1".to_string())].into()));
        assert!(app.asset_keys_loaded(), "the app's engine goes by them too");
        assert!(std::sync::Arc::ptr_eq(&run.app().unwrap(), &app));
        let (mut with_app, mut with_run) = (project.clone(), project);
        with_app.meta.allowed_tools.clear();
        with_run.meta.allowed_tools.clear();
        app.session().project = Some(with_app);
        run.session().project = Some(with_run);

        let auto = !app.session().settings.auto_mode;
        {
            let mut s = app.session();
            s.settings.auto_mode = auto;
            app.load_asset_keys(&mut s, AssetKeys::default);
            s.project.as_mut().unwrap().meta.allowed_tools.push("some_tool".into());
        }
        let _ = run.call("core_session_show", Value::Null, CallOptions::new(Caller::Cli));
        let s = run.session();
        assert_eq!(s.settings.auto_mode, auto);
        assert_eq!(s.ext.get::<AssetKeys>().unwrap().get("fal"), None, "a removed key stops being spent");
        assert!(s.project.as_ref().unwrap().is_allowed("some_tool"));
    }

    /// A run keeps the mode it started in: Deep mode turned on in the app mustn't open the Deep
    /// tools to a Clean room run, nor Clean room close them on a Deep one midway.
    #[test]
    fn a_run_keeps_the_mode_it_started_in() {
        for deep in [false, true] {
            let mut s = crate::testing::session();
            s.settings.deep_mode = deep;
            let app = Engine::shared(s, Vec::new());
            let run = app.for_a_run(crate::testing::session);
            app.session().settings.deep_mode = !deep;
            let _ = run.call("core_session_show", Value::Null, CallOptions::new(Caller::Cli));
            let s = run.session();
            assert_eq!(s.settings.deep_mode, !deep, "the setting is still taken on");
            assert_eq!(s.clean_room(), !deep, "but not by the run");
        }
    }

    #[test]
    fn every_engine_a_tool_needs_is_in_the_engine_table() {
        let e = Engine::new(crate::testing::session());
        for spec in e.registry().all() {
            if let Requires::Engine(id) = spec.requires {
                assert!(craft_anything_engines::engine(id).is_some(), "{} needs unknown engine {id:?}", spec.id);
            }
        }
    }

    #[test]
    fn target_tools_explain_what_to_do() {
        let e = Engine::new(crate::testing::session());
        let err = e.call("native_cursor_show", Value::Null, CallOptions::new(Caller::Mcp)).unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);
        assert!(err.remediation.is_some());
    }

    #[test]
    fn higher_layers_add_tools_and_reach_the_engine() {
        fn whoami(ctx: &mut Ctx<'_>, _: Value) -> Result<ToolOutput, ToolError> {
            let alive = ctx.session.ext.get::<EngineRef>().and_then(|r| r.0.upgrade()).is_some();
            Ok(ToolOutput::Value(serde_json::json!({"engine": alive})))
        }
        let extra = ToolSpec {
            id: "test_whoami",
            title: "Who am I",
            summary: "Test tool.",
            beginner: "Test tool.",
            toolset: Toolset::Core,
            effects: Effects::READ_ONLY,
            requires: Requires::Nothing,
            input_schema: tool::empty_schema,
            run: whoami,
        };
        let e = Engine::shared(crate::testing::session(), vec![extra]);
        assert!(e.registry().get("core_target_triage").is_some(), "the engine's own tools are still there");
        let out = e.call("test_whoami", Value::Null, CallOptions::new(Caller::Cli)).unwrap().to_json();
        assert_eq!(out["result"]["engine"], true);
    }

    #[test]
    fn tools_defined_at_run_time_get_their_own_schema_group_and_id() {
        use registry::{RuntimeTool, custom_toolset};
        fn echo(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::Value(serde_json::json!({"tool": ctx.tool, "params": params})))
        }
        let group = custom_toolset("demo_plugin").unwrap();
        let tool = |id: &str, schema: Value| RuntimeTool {
            id: id.into(),
            title: format!("Demo {id}"),
            summary: "A demo tool.".into(),
            beginner: "A demo tool.".into(),
            toolset: group,
            effects: Effects::READ_ONLY,
            requires: Requires::Nothing,
            schema,
            run: echo,
        };
        let schema = serde_json::json!({"type": "object", "properties": {"word": {"type": "string"}}});
        let e = Engine::shared_with(
            crate::testing::session(),
            Vec::new(),
            vec![
                tool("demo_one", schema.clone()),
                tool("demo_two", schema.clone()),
                tool("Bad Id", schema.clone()),
                tool("core_target_triage", schema.clone()),
                tool("demo_three", serde_json::json!("not an object")),
            ],
        );
        let r = e.registry();
        assert!(r.get("demo_one").is_some() && r.get("demo_two").is_some());
        assert!(r.get("demo_three").is_none(), "a schema must be an object");
        assert_ne!(r.get("core_target_triage").map(|s| s.title), Some("Demo core_target_triage"), "an engine tool keeps its id");
        assert!(r.get("bad_id").is_none());
        // One function serves both; it knows which was called.
        let out = e.call("demo_two", serde_json::json!({"word": "hi"}), CallOptions::new(Caller::Cli)).unwrap().to_json();
        assert_eq!(out["result"]["tool"], "demo_two");
        let spec = *r.get("demo_one").unwrap();
        assert_eq!(r.mcp_descriptor(&spec)["inputSchema"], schema);
        assert!(r.toolsets().contains(&group) && r.toolset("demo_plugin") == Some(group));
        assert_eq!(serde_json::to_value(group).unwrap(), "demo_plugin");
        assert!(custom_toolset("No Spaces").is_none());
        assert_eq!(custom_toolset("core"), Some(Toolset::Core), "a built-in id is the built-in group");
        // A run-time tool's params follow the schema it was registered with, as a built-in tool's
        // do: its number written as text is read as a number, its text stays text (#1825).
        let numeric = tool("demo_four", serde_json::json!({"type": "object", "properties": {"count": {"type": "integer"}, "note": {"type": "string"}}}));
        let e = Engine::shared_with(crate::testing::session(), Vec::new(), vec![numeric]);
        let out = e.call("demo_four", serde_json::json!({"count": "200", "note": "200"}), CallOptions::new(Caller::Cli)).unwrap().to_json();
        assert_eq!(out["result"]["params"], serde_json::json!({"count": 200, "note": "200"}));
    }
}
