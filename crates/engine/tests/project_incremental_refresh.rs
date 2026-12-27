use craft_anything_engine::project::{Project, Purpose, write_atomic};
use craft_anything_engine::session::{MAX_LOADED_EVIDENCE, PreparedProjectRefresh, Session};
use craft_anything_engine::tools::investigation_tools;
use craft_anything_engine::{Engine, ProjectRefreshOutcome};
use craft_anything_evidence::{Environment, Evidence, EvidenceBuilder, Subject};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

fn evidence(tag: usize, bytes: usize) -> Evidence {
    EvidenceBuilder::new("refresh-fixture", Subject::default(), Environment::builtin(true))
        .result(json!({"tag": tag, "payload": "x".repeat(bytes)}))
        .summary("old label")
        .build()
        .unwrap()
}

fn project(root: &Path) -> Project {
    Project::create(root, "Refresh fixture", Purpose::Education).unwrap()
}

fn evidence_path(project: &Project, id: &str) -> PathBuf {
    project.root.join("evidence").join(&id[3..5]).join(format!("{id}.json"))
}

fn payload_address(session: &Session, id: &str) -> *const u8 {
    session.evidence(id).unwrap().result["payload"].as_str().unwrap().as_ptr()
}

fn set_modified(path: &Path, modified: SystemTime) {
    std::fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(modified).unwrap();
}

#[test]
fn unchanged_refresh_reuses_large_evidence_and_still_loads_new_records() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let ids: Vec<_> = (0..16)
        .map(|tag| {
            let ev = evidence(tag, 512 * 1024);
            project.store_evidence(&ev).unwrap();
            ev.id
        })
        .collect();
    let mut session = Session::isolated(dir.path());
    let started = Instant::now();
    session.open_project(project.clone()).unwrap();
    let first = started.elapsed();
    let addresses: Vec<_> = ids.iter().map(|id| payload_address(&session, id)).collect();
    let started = Instant::now();
    for _ in 0..5 {
        session.open_project(project.clone()).unwrap();
    }
    eprintln!("refresh benchmark: 16 records / 8 MiB payload, first={first:?}, five unchanged={:?}", started.elapsed());
    for (id, address) in ids.iter().zip(&addresses) {
        assert_eq!(payload_address(&session, id), *address, "an unchanged refresh must reuse the verified payload allocation");
    }

    let added = evidence(16, 128);
    project.store_evidence(&added).unwrap();
    session.open_project(project).unwrap();
    assert_eq!(session.evidence(&added.id), Some(&added));
    assert_eq!(session.ledger_len(), ids.len() + 1);
    for (id, address) in ids.iter().zip(addresses) {
        assert_eq!(payload_address(&session, id), address, "new evidence must not reload the unchanged records beside it");
    }
}

#[test]
fn preserved_metadata_cannot_hide_changed_or_partially_written_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let mut ev = evidence(0, 256);
    project.store_evidence(&ev).unwrap();
    let path = evidence_path(&project, &ev.id);
    let metadata = std::fs::metadata(&path).unwrap();
    let modified = metadata.modified().unwrap();
    let mut session = Session::isolated(dir.path());
    session.open_project(project.clone()).unwrap();

    // Display fields are outside the canonical evidence id. Rewrites must still become visible,
    // even when a writer preserves both the byte count and the modification time.
    for (summary, replace) in [("new label", false), ("next name", true)] {
        ev.summary = summary.into();
        assert!(ev.verify());
        let bytes = serde_json::to_vec_pretty(&ev).unwrap();
        assert_eq!(bytes.len() as u64, metadata.len());
        if replace {
            write_atomic(&path, &bytes).unwrap();
        } else {
            std::fs::write(&path, &bytes).unwrap();
        }
        set_modified(&path, modified);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), modified);
        session.open_project(project.clone()).unwrap();
        assert_eq!(session.evidence(&ev.id), Some(&ev));
    }

    let valid = serde_json::to_vec_pretty(&ev).unwrap();
    let mut tampered = ev.clone();
    tampered.result["payload"] = json!("y".repeat(256));
    let tampered = serde_json::to_vec_pretty(&tampered).unwrap();
    assert_eq!(tampered.len(), valid.len());
    for bad in [tampered, valid[..valid.len() / 2].to_vec()] {
        std::fs::write(&path, bad).unwrap();
        set_modified(&path, modified);
        session.open_project(project.clone()).unwrap();
        assert_eq!(session.evidence(&ev.id), Some(&ev), "a bad disk record does not replace previously verified evidence");
        std::fs::write(&path, &valid).unwrap();
        set_modified(&path, modified);
        session.open_project(project.clone()).unwrap();
        assert_eq!(session.evidence(&ev.id), Some(&ev), "a failed read must be retried after repair");
    }
}

#[test]
fn a_local_record_with_the_same_id_does_not_impersonate_the_disk_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let ev = evidence(0, 64);
    project.store_evidence(&ev).unwrap();
    let mut session = Session::isolated(dir.path());
    session.open_project(project.clone()).unwrap();
    session.open_project(project.clone()).unwrap();
    let mut local = ev.clone();
    local.summary = "local display".into();
    assert!(local.verify());
    session.record(local.clone()).unwrap();
    assert_eq!(session.evidence(&ev.id), Some(&local));
    assert_eq!(project.load_evidence(&ev.id).unwrap(), ev, "storing an existing id keeps its file");
    session.open_project(project).unwrap();
    assert_eq!(session.evidence(&ev.id), Some(&ev), "refresh must restore the actual disk record");
}

#[test]
fn project_switches_and_a_cleared_ledger_require_their_own_records() {
    let dir = tempfile::tempdir().unwrap();
    let a = project(&dir.path().join("a.cany"));
    let b = project(&dir.path().join("b.cany"));
    let first = evidence(0, 64);
    let mut second = first.clone();
    second.summary = "other project".into();
    a.store_evidence(&first).unwrap();
    b.store_evidence(&second).unwrap();
    let mut session = Session::isolated(dir.path());
    session.open_project(a.clone()).unwrap();
    session.open_project(b).unwrap();
    assert_eq!(session.evidence(&first.id), Some(&second));
    session.open_project(a.clone()).unwrap();
    assert_eq!(session.evidence(&first.id), Some(&first));
    session.clear_ledger();
    session.open_project(a).unwrap();
    assert_eq!(session.evidence(&first.id), Some(&first));
}

#[test]
fn unchanged_records_still_consume_the_record_budget() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let mut oldest = None;
    for tag in 0..=MAX_LOADED_EVIDENCE {
        let ev = evidence(tag, 0);
        let path = evidence_path(&project, &ev.id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec_pretty(&ev).unwrap()).unwrap();
        set_modified(&path, SystemTime::UNIX_EPOCH + Duration::from_secs(tag as u64 + 1));
        if tag == 0 {
            oldest = Some(ev.id);
        }
    }
    let oldest = oldest.unwrap();
    let mut session = Session::isolated(dir.path());
    for _ in 0..2 {
        session.open_project(project.clone()).unwrap();
        assert_eq!(session.ledger_len(), MAX_LOADED_EVIDENCE);
        assert_eq!(session.unloaded_evidence(), 1);
        assert!(session.evidence(&oldest).is_none());
        assert_eq!(session.resolve_evidence(&oldest).unwrap().id, oldest, "older evidence remains available by id");
    }
}

#[test]
fn unchanged_records_still_consume_the_byte_budget() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let mut oldest = None;
    for tag in 0..3 {
        let ev = evidence(tag, 22 * 1024 * 1024);
        project.store_evidence(&ev).unwrap();
        set_modified(&evidence_path(&project, &ev.id), SystemTime::UNIX_EPOCH + Duration::from_secs(tag as u64 + 1));
        if tag == 0 {
            oldest = Some(ev.id);
        }
    }
    let oldest = oldest.unwrap();
    let mut session = Session::isolated(dir.path());
    for _ in 0..2 {
        session.open_project(project.clone()).unwrap();
        assert_eq!(session.ledger_len(), 2);
        assert_eq!(session.unloaded_evidence(), 1);
        assert!(session.evidence(&oldest).is_none());
    }
}

#[test]
fn external_investigation_rewrites_remain_visible_with_identical_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let path = project.root.join("investigation/state.json");
    let state = |revision, statement| {
        serde_json::to_vec(&json!({"revision": revision, "findings": [{"id": "fnd_1", "statement": statement, "evidence_ids": [], "confidence": "observed"}]}))
            .unwrap()
    };
    write_atomic(&path, &state(1, "first")).unwrap();
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let mut session = Session::isolated(dir.path());
    session.open_project(project.clone()).unwrap();
    session.open_project(project.clone()).unwrap();
    assert_eq!(investigation_tools::cached(&session).findings[0].statement, "first");
    write_atomic(&path, &state(2, "later")).unwrap();
    set_modified(&path, modified);
    session.open_project(project.clone()).unwrap();
    assert_eq!(investigation_tools::cached(&session).revision, 2);
    assert_eq!(investigation_tools::cached(&session).findings[0].statement, "later");
    std::fs::write(&path, b"{").unwrap();
    session.open_project(project.clone()).unwrap();
    assert!(investigation_tools::cached(&session).findings.is_empty(), "a corrupt state is not a cache hit");
    write_atomic(&path, &state(3, "fixed")).unwrap();
    session.open_project(project).unwrap();
    assert_eq!(investigation_tools::cached(&session).findings[0].statement, "fixed");
}

/// Preparation reads project files without waiting for the session lock.
#[test]
fn preparing_a_refresh_reads_and_hashes_while_the_session_lock_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let ev = evidence(0, 512 * 1024);
    project.store_evidence(&ev).unwrap();
    let state = serde_json::to_vec(&json!({"revision": 7, "findings": []})).unwrap();
    write_atomic(&project.root.join("investigation/state.json"), &state).unwrap();
    let engine = Engine::new(Session::isolated(dir.path()));
    let seed = engine.session().project_refresh_seed(&project.root);
    // Hold the session for the entire file read and digest; preparation must still finish.
    let locked = engine.session();
    let (tx, rx) = std::sync::mpsc::channel();
    let root = project.clone();
    let handle = std::thread::spawn(move || {
        let prepared = PreparedProjectRefresh::read(root, &seed);
        tx.send((seed, prepared)).unwrap();
    });
    let (seed, prepared) = rx.recv_timeout(Duration::from_secs(10)).expect("reading and hashing must not wait for the session lock");
    drop(locked);
    handle.join().unwrap();
    let prepared = prepared.expect("sending the prepared refresh");
    let mut session = engine.session();
    assert!(session.apply_project_refresh(prepared, &seed));
    assert_eq!(session.evidence(&ev.id), Some(&ev));
    assert_eq!(investigation_tools::cached(&session).revision, 7);
}

/// A deadline-aware refresh stops before reading files once its deadline has passed.
#[test]
fn prepared_refresh_stops_at_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let ev = evidence(0, 64);
    project.store_evidence(&ev).unwrap();
    let unknowns = project.root.join("unknowns");
    std::fs::remove_dir_all(&unknowns).unwrap();
    std::fs::write(&unknowns, b"not a directory").unwrap();
    let session = Session::isolated(dir.path());
    let seed = session.project_refresh_seed(&project.root);
    let error = match PreparedProjectRefresh::read_until(project.clone(), &seed, Instant::now()) {
        Ok(_) => panic!("an expired deadline must refuse the refresh"),
        Err(error) => error,
    };
    assert_eq!(error.code, craft_anything_evidence::ErrorCode::TimedOut, "the deadline is checked before file reads");
    std::fs::remove_file(&unknowns).unwrap();
    std::fs::create_dir_all(&unknowns).unwrap();
    assert!(PreparedProjectRefresh::read_until(project, &seed, Instant::now() + Duration::from_secs(5)).is_ok());
}

/// A prepared refresh is refused after local session state changes.
#[test]
fn a_prepared_refresh_is_refused_after_the_session_changes() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let first = evidence(0, 64);
    project.store_evidence(&first).unwrap();
    let mut session = Session::isolated(dir.path());
    session.open_project(project.clone()).unwrap();
    let seed = session.project_refresh_seed(&project.root);
    let prepared = PreparedProjectRefresh::read(project.clone(), &seed).unwrap();
    let local = evidence(1, 64);
    session.record(local.clone()).unwrap();

    assert!(!session.apply_project_refresh(prepared, &seed), "a stale prepared refresh must not swap in");
    assert_eq!(session.evidence(&local.id), Some(&local), "the newer local record survives the refused swap");

    let seed = session.project_refresh_seed(&project.root);
    let prepared = PreparedProjectRefresh::read(project, &seed).unwrap();
    assert!(session.apply_project_refresh(prepared, &seed));
    assert_eq!(session.evidence(&local.id), Some(&local));
    assert_eq!(session.evidence(&first.id), Some(&first));
}

/// Mutable project metadata access invalidates a prepared refresh.
#[test]
fn a_project_meta_change_through_project_mut_refuses_a_prepared_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let mut session = Session::isolated(dir.path());
    session.open_project(project.clone()).unwrap();
    let seed = session.project_refresh_seed(&project.root);
    let prepared = PreparedProjectRefresh::read(project.clone(), &seed).unwrap();
    session.project_mut().unwrap().meta.allowed_tools.push("run_program".into());

    assert!(!session.apply_project_refresh(prepared, &seed));
    assert_eq!(session.project.as_ref().unwrap().meta.allowed_tools, ["run_program"]);

    let seed = session.project_refresh_seed(&project.root);
    let current = session.project.clone().unwrap();
    let prepared = PreparedProjectRefresh::read(current, &seed).unwrap();
    assert!(session.apply_project_refresh(prepared, &seed));
    assert_eq!(session.project.as_ref().unwrap().meta.allowed_tools, ["run_program"]);
}

/// Recording an unknown invalidates a prepared refresh.
#[test]
fn an_unknown_change_refuses_a_prepared_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let mut session = Session::isolated(dir.path());
    session.open_project(project.clone()).unwrap();
    let seed = session.project_refresh_seed(&project.root);
    let prepared = PreparedProjectRefresh::read(project.clone(), &seed).unwrap();
    let unknown = craft_anything_evidence::Unknown::new("What does the save file hold?", "storage", craft_anything_evidence::Severity::Medium);
    session.put_unknown(unknown.clone()).unwrap();

    assert!(!session.apply_project_refresh(prepared, &seed));
    assert_eq!(session.unknown(&unknown.id), Some(&unknown));

    let seed = session.project_refresh_seed(&project.root);
    let current = session.project.clone().unwrap();
    let prepared = PreparedProjectRefresh::read(current, &seed).unwrap();
    assert!(session.apply_project_refresh(prepared, &seed));
    assert_eq!(session.unknown(&unknown.id), Some(&unknown));
}

/// Mutable unknown access invalidates a prepared refresh.
#[test]
fn an_unknown_mut_refuses_a_prepared_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let mut session = Session::isolated(dir.path());
    session.open_project(project.clone()).unwrap();
    let unknown = craft_anything_evidence::Unknown::new("What does the save file hold?", "storage", craft_anything_evidence::Severity::Medium);
    session.put_unknown(unknown.clone()).unwrap();
    let seed = session.project_refresh_seed(&project.root);
    let prepared = PreparedProjectRefresh::read(project, &seed).unwrap();

    session.unknown_mut(&unknown.id).unwrap().question = "An updated question".into();
    assert!(!session.apply_project_refresh(prepared, &seed));
    assert_eq!(session.unknown(&unknown.id).unwrap().question, "An updated question");
}

/// Following changed permissions invalidates a prepared refresh; unchanged permissions do not.
#[test]
fn a_followed_permission_change_refuses_a_prepared_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let mut run = Session::isolated(dir.path());
    run.open_project(project.clone()).unwrap();
    let mut app = Session::isolated(dir.path());
    app.open_project(project.clone()).unwrap();

    let seed = run.project_refresh_seed(&project.root);
    let prepared = PreparedProjectRefresh::read(project.clone(), &seed).unwrap();
    run.follow(&app);
    assert!(run.apply_project_refresh(prepared, &seed), "following unchanged permissions keeps the snapshot valid");

    let seed = run.project_refresh_seed(&project.root);
    let prepared = PreparedProjectRefresh::read(project, &seed).unwrap();
    app.project_mut().unwrap().meta.allowed_tools.push("run_program".into());
    run.follow(&app);
    assert!(!run.apply_project_refresh(prepared, &seed));
    assert_eq!(run.project.as_ref().unwrap().meta.allowed_tools, ["run_program"]);
}

/// Opening installs saved supplied metadata including removals; another root keeps supplied metadata.
#[test]
fn engine_open_installs_supplied_metadata_even_when_live_permissions_differ() {
    let dir = tempfile::tempdir().unwrap();
    let first = project(&dir.path().join("project.cany"));
    let engine = Engine::new(Session::isolated(dir.path()));
    engine.open_project(first.clone()).unwrap();
    engine.session().project_mut().unwrap().meta.allowed_tools.push("run_program".into());

    // Same root: the supplied project's saved metadata, including an allow-list removal,
    // wins when nothing changes during the read; a stale live grant is not carried over.
    let mut supplied = first;
    supplied.meta.name = "Renamed on disk".into();
    supplied.meta.allowed_tools.clear();
    supplied.save_meta().unwrap();
    engine.open_project(supplied).unwrap();
    let open = engine.session().project.clone().unwrap();
    assert_eq!(open.meta.name, "Renamed on disk");
    assert!(open.meta.allowed_tools.is_empty());

    // Another root: keep the supplied project's metadata rather than the currently open one.
    let mut other = project(&dir.path().join("other.cany"));
    other.meta.allowed_tools.push("other_tool".into());
    other.save_meta().unwrap();
    engine.open_project(other).unwrap();
    assert_eq!(engine.session().project.as_ref().unwrap().meta.allowed_tools, ["other_tool"]);
}

/// Non-blocking refresh times out while locked and succeeds once free.
#[test]
fn try_refresh_open_project_returns_while_another_thread_holds_the_session() {
    use std::sync::{Arc, mpsc};

    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let engine = Arc::new(Engine::new(Session::isolated(dir.path())));
    engine.open_project(project.clone()).unwrap();
    let locked = engine.session();
    let (tx, rx) = mpsc::channel();
    let worker = engine.clone();
    let handle = std::thread::spawn(move || {
        tx.send(worker.try_refresh_open_project()).unwrap();
    });
    let result = rx.recv_timeout(Duration::from_secs(5)).expect("a non-blocking refresh must return while another thread holds the session");
    assert_eq!(result.unwrap_err().code, craft_anything_evidence::ErrorCode::TimedOut);
    drop(locked);
    handle.join().unwrap();

    // Once the lock is free, the same attempt refreshes newly stored evidence.
    let added = evidence(1, 32);
    project.store_evidence(&added).unwrap();
    engine.try_refresh_open_project().expect("a free session refreshes the project");
    assert_eq!(engine.session().evidence(&added.id), Some(&added));
}

/// Target-specific refresh skips another open project and leaves it untouched.
#[test]
fn try_refresh_open_project_at_ignores_another_open_project() {
    let dir = tempfile::tempdir().unwrap();
    let a = project(&dir.path().join("a.cany"));
    let b = project(&dir.path().join("b.cany"));
    let engine = Engine::new(Session::isolated(dir.path()));
    engine.open_project(a.clone()).unwrap();
    let in_a = evidence(0, 32);
    let in_b = evidence(1, 32);
    a.store_evidence(&in_a).unwrap();
    b.store_evidence(&in_b).unwrap();

    assert_eq!(engine.try_refresh_open_project_at(&b.root).unwrap(), ProjectRefreshOutcome::NotOpen);
    let session = engine.session();
    assert_eq!(session.project_root(), Some(a.root.clone()));
    assert!(session.evidence(&in_a.id).is_none());
    assert!(session.evidence(&in_b.id).is_none());
    drop(session);

    assert_eq!(engine.try_refresh_open_project_at(&a.root).unwrap(), ProjectRefreshOutcome::Refreshed);
    assert_eq!(engine.session().evidence(&in_a.id), Some(&in_a));
}

/// Adding, switching, or closing targets invalidates a prepared project switch.
#[test]
fn target_changes_refuse_a_prepared_project_switch() {
    use craft_anything_engine::target::Target;

    let dir = tempfile::tempdir().unwrap();
    let a = project(&dir.path().join("a.cany"));
    let b = project(&dir.path().join("b.cany"));
    let mut session = Session::isolated(dir.path());
    session.open_project(a.clone()).unwrap();
    let target = |name: &str, tag: u8| Target::from_bytes(dir.path().join(name), name.into(), vec![0x7f, b'E', b'L', b'F', 2, 1, tag]);

    let seed = session.project_refresh_seed(&b.root);
    let prepared = PreparedProjectRefresh::read(b.clone(), &seed).unwrap();
    let first = session.add_target(target("first.bin", 1));
    assert!(!session.apply_project_refresh(prepared, &seed), "adding a target during a switch must refuse it");
    assert_eq!(session.project_root(), Some(a.root.clone()));
    assert!(session.target(&first).is_some(), "the target added meanwhile survives");

    let second = session.add_target(target("second.bin", 2));
    let seed = session.project_refresh_seed(&b.root);
    let prepared = PreparedProjectRefresh::read(b.clone(), &seed).unwrap();
    session.set_active(&first).unwrap();
    assert!(!session.apply_project_refresh(prepared, &seed), "switching targets during a project switch must refuse it");
    assert_eq!(session.active_id(), Some(&first));

    let seed = session.project_refresh_seed(&b.root);
    let prepared = PreparedProjectRefresh::read(b.clone(), &seed).unwrap();
    session.close_target(&first);
    assert!(!session.apply_project_refresh(prepared, &seed), "closing a target during a project switch must refuse it");
    assert_eq!(session.project_root(), Some(a.root));
    assert!(session.target(&first).is_none());
    assert!(session.target(&second).is_some());

    let mut fresh = Session::isolated(dir.path());
    let seed = fresh.project_refresh_seed(&b.root);
    let prepared = PreparedProjectRefresh::read(b, &seed).unwrap();
    let third = fresh.add_target(target("third.bin", 3));
    assert!(!fresh.apply_project_refresh(prepared, &seed), "adding the first target during a first open must refuse it");
    assert!(fresh.project.is_none());
    assert!(fresh.target(&third).is_some());
}

/// Engine open and refresh load current project records.
#[test]
fn engine_open_and_refresh_keep_the_project_current() {
    let dir = tempfile::tempdir().unwrap();
    let project = project(&dir.path().join("project.cany"));
    let first = evidence(0, 64);
    project.store_evidence(&first).unwrap();
    let engine = Engine::new(Session::isolated(dir.path()));
    engine.refresh_open_project().unwrap();
    engine.open_project(project.clone()).unwrap();
    assert_eq!(engine.session().evidence(&first.id), Some(&first));

    let second = evidence(1, 64);
    project.store_evidence(&second).unwrap();
    engine.refresh_open_project().unwrap();
    assert_eq!(engine.session().evidence(&second.id), Some(&second));
}
