//! Live FFI round-trip tests for the cass-ffi bridge.
//!
//! No mocks: tests open a real `CassEngine` against a real fixture
//! (copied at test setup into a tempdir so the fixture itself stays
//! immutable). The fixture mirrors `tests/fixtures/search_demo_data/`
//! from upstream cass — a 6-message, 2-conversation SQLite DB plus a
//! Tantivy index under `index/v1/`.

use std::fs;
use std::path::Path;

use cass_ffi::{CassEngine, SearchOpts, SessionFilter, TimeFilter};

fn current_thread_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread runtime")
}

fn copy_fixture_to(temp_dir: &Path) {
    let fixture_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("search_demo_data");
    copy_dir_recursive(&fixture_root, temp_dir);
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("mkdir dst");
    for entry in fs::read_dir(src).expect("read_dir src") {
        let entry = entry.expect("dir entry");
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type().expect("file_type").is_dir() {
            copy_dir_recursive(&from, &to);
        } else {
            fs::copy(&from, &to).expect("copy file");
        }
    }
}

#[test]
fn open_returns_a_working_engine() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned())
        .expect("opening the demo fixture should succeed");
    drop(engine);
}

#[test]
fn lexical_search_returns_at_least_one_hit_for_known_term() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned())
        .expect("opening the demo fixture should succeed");

    // The fixture's first conversation contains an `aider` system message.
    // A lexical search for that term must round-trip through the FFI boundary
    // and come back as a non-empty Vec<SearchHit>.
    let runtime = current_thread_runtime();
    let hits = runtime
        .block_on(engine.search("aider".to_string(), SearchOpts::Lexical { limit: 10 }))
        .expect("lexical search should succeed");

    assert!(
        !hits.is_empty(),
        "expected at least one hit for 'aider' in the demo fixture, got 0"
    );
    let first = &hits[0];
    assert!(
        first.content.to_lowercase().contains("aider"),
        "first hit's content should contain the query term; got: {:?}",
        first.content
    );
    assert!(
        !first.source_path.is_empty(),
        "every hit should carry a source_path"
    );
}

#[test]
fn close_makes_subsequent_calls_fail_cleanly() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    engine.close().expect("close");

    let runtime = current_thread_runtime();
    let err = runtime
        .block_on(engine.search("aider".to_string(), SearchOpts::Lexical { limit: 10 }))
        .expect_err("search after close must fail, not succeed");
    assert_eq!(
        err.kind(),
        "engine-closed",
        "expected kind 'engine-closed', got: {:?}",
        err
    );
}

#[test]
fn list_workspaces_returns_indexed_workspaces_via_storage_actor() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    let runtime = current_thread_runtime();
    let workspaces = runtime
        .block_on(engine.list_workspaces())
        .expect("list_workspaces should succeed");

    // The fixture indexes at least one workspace (the aider transcript dir).
    assert!(
        !workspaces.is_empty(),
        "expected at least one workspace from the demo fixture, got 0"
    );
    let first = &workspaces[0];
    assert!(
        !first.path.is_empty(),
        "every Workspace should carry a non-empty path"
    );
}

#[test]
fn load_conversation_round_trips_via_storage_actor() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    let runtime = current_thread_runtime();

    // Use a real source_path produced by search() so the test exercises the
    // search → load_conversation flow end-to-end (the actual Flashbacks v1 + Session Replay path).
    let hits = runtime
        .block_on(engine.search("aider".to_string(), SearchOpts::Lexical { limit: 1 }))
        .expect("search");
    assert!(!hits.is_empty(), "fixture must yield at least one hit");
    let source_path = hits[0].source_path.clone();

    let conv = runtime
        .block_on(engine.load_conversation(source_path.clone()))
        .expect("load_conversation should succeed")
        .expect("conversation should exist for the search hit's source_path");

    assert_eq!(conv.source_path, source_path);
    assert!(
        !conv.messages.is_empty(),
        "loaded conversation should carry its messages"
    );
    assert!(
        !conv.agent_slug.is_empty(),
        "conversation should carry an agent_slug"
    );
}

#[test]
fn expand_around_returns_a_window_of_messages_via_storage_actor() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    let runtime = current_thread_runtime();

    // Resolve a real conversation_id from a search hit.
    let hits = runtime
        .block_on(engine.search("aider".to_string(), SearchOpts::Lexical { limit: 1 }))
        .expect("search");
    let source_path = hits[0].source_path.clone();
    let conv = runtime
        .block_on(engine.load_conversation(source_path))
        .expect("load_conversation")
        .expect("conversation present");
    let conversation_id = conv.id.expect("conversation id should be set after a load");
    let anchor_idx = conv.messages[0].idx;

    let window = runtime
        .block_on(engine.expand_around(conversation_id, anchor_idx, 0, 1))
        .expect("expand_around");
    assert!(
        !window.is_empty(),
        "expand_around should return at least the anchor message"
    );
    assert_eq!(
        window[0].idx, anchor_idx,
        "anchor message should appear first in the window"
    );
}

#[test]
fn list_workspaces_after_close_returns_engine_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    engine.close().expect("close");

    let runtime = current_thread_runtime();
    let err = runtime
        .block_on(engine.list_workspaces())
        .expect_err("list_workspaces after close must fail");
    assert_eq!(err.kind(), "engine-closed", "got: {:?}", err);
}

#[test]
fn list_sessions_returns_all_fixture_sessions_with_metadata() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    let runtime = current_thread_runtime();
    let sessions = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: None,
            time_filter: None,
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions should succeed");

    assert_eq!(sessions.len(), 2, "demo fixture has 2 conversations");
    // Ordered by started_at DESC: conversation 2 (1764621401399) then conversation 1 (1764619673394).
    assert_eq!(sessions[0].id, 2);
    assert_eq!(sessions[0].source_id, "local");
    assert_eq!(sessions[0].agent_slug, "aider");
    assert_eq!(
        sessions[0].workspace_path.as_deref(),
        Some("/data/projects/coding_agent_session_search/tests/fixtures/aider")
    );
    assert_eq!(sessions[0].started_at_ms, Some(1764621401399));
    assert_eq!(sessions[0].ended_at_ms, Some(1764621401399));
    assert_eq!(sessions[0].message_count, 4);
    assert!(!sessions[0].source_path.is_empty());

    assert_eq!(sessions[1].id, 1);
    assert_eq!(
        sessions[1].workspace_path.as_deref(),
        Some("/data/projects/coding_agent_session_search")
    );
    assert_eq!(sessions[1].started_at_ms, Some(1764619673394));
    assert_eq!(sessions[1].message_count, 2);
}

#[test]
fn list_sessions_filters_by_workspace_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    let runtime = current_thread_runtime();

    let root_ws = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: Some("/data/projects/coding_agent_session_search".to_string()),
            agent_slug: None,
            time_filter: None,
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions root workspace");
    assert_eq!(root_ws.len(), 1);
    assert_eq!(root_ws[0].id, 1);

    // Trailing slash normalizes to the same workspace path.
    let root_ws_slash = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: Some("/data/projects/coding_agent_session_search/".to_string()),
            agent_slug: None,
            time_filter: None,
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions root workspace with trailing slash");
    assert_eq!(root_ws_slash.len(), 1);
    assert_eq!(root_ws_slash[0].id, 1);

    let aider_ws = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: Some(
                "/data/projects/coding_agent_session_search/tests/fixtures/aider".to_string(),
            ),
            agent_slug: None,
            time_filter: None,
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions aider workspace");
    assert_eq!(aider_ws.len(), 1);
    assert_eq!(aider_ws[0].id, 2);

    let missing_ws = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: Some("/nonexistent/workspace".to_string()),
            agent_slug: None,
            time_filter: None,
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions missing workspace");
    assert!(missing_ws.is_empty());
}

#[test]
fn list_sessions_filters_by_after_ms_and_before_ms() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    let runtime = current_thread_runtime();

    // Midpoint between conversation 1 (1764619673394) and conversation 2 (1764621401399).
    let midpoint = 1764620000000;

    let only_newer = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: None,
            time_filter: Some(TimeFilter {
                after_ms: Some(midpoint),
                before_ms: None,
            }),
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions after midpoint");
    assert_eq!(only_newer.len(), 1);
    assert_eq!(only_newer[0].id, 2);

    let only_older = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: None,
            time_filter: Some(TimeFilter {
                after_ms: None,
                before_ms: Some(midpoint),
            }),
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions before midpoint");
    assert_eq!(only_older.len(), 1);
    assert_eq!(only_older[0].id, 1);

    let inclusive_both = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: None,
            time_filter: Some(TimeFilter {
                after_ms: Some(1764619673394),
                before_ms: Some(1764621401399),
            }),
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions inclusive window");
    assert_eq!(inclusive_both.len(), 2);

    let empty_future = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: None,
            time_filter: Some(TimeFilter {
                after_ms: Some(1764621401400),
                before_ms: None,
            }),
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions future window");
    assert!(empty_future.is_empty());
}

#[test]
fn list_sessions_filters_by_agent_slug_and_paginates() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    let runtime = current_thread_runtime();

    let by_agent = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: Some("aider".to_string()),
            time_filter: None,
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions by agent");
    assert_eq!(by_agent.len(), 2);

    let wrong_agent = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: Some("claude_code".to_string()),
            time_filter: None,
            limit: 10,
            offset: 0,
        }))
        .expect("list_sessions wrong agent");
    assert!(wrong_agent.is_empty());

    let page_one = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: None,
            time_filter: None,
            limit: 1,
            offset: 0,
        }))
        .expect("page 1");
    assert_eq!(page_one.len(), 1);
    assert_eq!(page_one[0].id, 2);

    let page_two = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: None,
            time_filter: None,
            limit: 1,
            offset: 1,
        }))
        .expect("page 2");
    assert_eq!(page_two.len(), 1);
    assert_eq!(page_two[0].id, 1);

    let zero_limit = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: None,
            time_filter: None,
            limit: 0,
            offset: 0,
        }))
        .expect("zero limit");
    assert!(zero_limit.is_empty());
}

#[test]
fn list_sessions_after_close_returns_engine_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    engine.close().expect("close");

    let runtime = current_thread_runtime();
    let err = runtime
        .block_on(engine.list_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: None,
            time_filter: None,
            limit: 10,
            offset: 0,
        }))
        .expect_err("list_sessions after close must fail");
    assert_eq!(err.kind(), "engine-closed", "got: {:?}", err);
}
