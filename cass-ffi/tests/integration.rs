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

fn insert_rich_session_with_secrets(data_dir: &Path) -> String {
    use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let db_path = data_dir.join("agent_search.db");
    let storage = FrankenStorage::open(&db_path).expect("open FrankenStorage on fixture copy");

    let agent_id = storage
        .ensure_agent(&Agent {
            id: None,
            slug: "claude_code".to_string(),
            name: "Claude Code".to_string(),
            version: None,
            kind: AgentKind::Cli,
        })
        .expect("ensure_agent");

    let workspace_id = storage
        .ensure_workspace(
            Path::new("/Users/alice/Projects/OneWorkspace"),
            Some("OneWorkspace"),
        )
        .expect("ensure_workspace");

    let source_path = "/Users/alice/.claude/projects/one/session-mining-test.jsonl".to_string();
    let convo = Conversation {
        id: None,
        agent_slug: "claude_code".to_string(),
        workspace: Some(Path::new("/Users/alice/Projects/OneWorkspace").to_path_buf()),
        external_id: Some("mining-test-1".to_string()),
        title: Some("Fix build for /Users/alice/Projects/OneWorkspace (alice@example.com)".to_string()),
        source_path: Path::new(&source_path).to_path_buf(),
        started_at: Some(1_765_000_000_000),
        ended_at: Some(1_765_000_120_000),
        approx_tokens: Some(500),
        metadata_json: serde_json::json!({}),
        messages: vec![
            Message {
                id: None,
                idx: 0,
                role: MessageRole::User,
                author: Some("alice".to_string()),
                created_at: Some(1_765_000_000_000),
                content: "My build failed at /Users/alice/Projects/OneWorkspace with token ghp_1234567890abcdef1234567890abcdef1234 and contact alice@example.com. Please diagnose.".to_string(),
                extra_json: serde_json::json!({}),
                snippets: vec![],
            },
            Message {
                id: None,
                idx: 1,
                role: MessageRole::Tool,
                author: None,
                created_at: Some(1_765_000_030_000),
                content: "error: linker command failed; digest 0123456789abcdef0123456789abcdef01234567".to_string(),
                extra_json: serde_json::json!({}),
                snippets: vec![],
            },
            Message {
                id: None,
                idx: 2,
                role: MessageRole::User,
                author: Some("alice".to_string()),
                created_at: Some(1_765_000_060_000),
                content: "Try linking OpenDirectory and never patch vendored dependencies in place.".to_string(),
                extra_json: serde_json::json!({}),
                snippets: vec![],
            },
            Message {
                id: None,
                idx: 3,
                role: MessageRole::Agent,
                author: Some("claude".to_string()),
                created_at: Some(1_765_000_120_000),
                content: concat!(
                    "Root cause: sysinfo 0.40 on macOS requires OpenDirectory in OTHER_LDFLAGS.\n",
                    "Invariant: Always run mise run test Flashbacks before landing /Users/alice/Projects/OneWorkspace changes.\n",
                    "We abandoned the manual xcodebuild flag override because it didn't work in worktrees.\n",
                    "```bash\n",
                    "mise run cassffi-setup && mise run test Flashbacks\n",
                    "```\n",
                    "Verified: all tests passed with zero errors (API key sk-proj-ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890abcd)."
                )
                .to_string(),
                extra_json: serde_json::json!({}),
                snippets: vec![],
            },
        ],
        source_id: "local".to_string(),
        origin_host: None,
    };

    storage
        .insert_conversation_tree(agent_id, Some(workspace_id), &convo)
        .expect("insert_conversation_tree");
    storage.close().expect("close storage");
    source_path
}

#[test]
fn score_sessions_scores_fixture_and_rich_sessions() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());
    insert_rich_session_with_secrets(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    let runtime = current_thread_runtime();

    let scores = runtime
        .block_on(engine.score_sessions(SessionFilter {
            workspace_path: None,
            agent_slug: None,
            time_filter: None,
            limit: 10,
            offset: 0,
        }))
        .expect("score_sessions should succeed");

    assert_eq!(scores.len(), 3, "fixture (2) + inserted rich session (1)");
    for s in &scores {
        assert!(
            (0.0..=1.0).contains(&s.score),
            "score must be in 0..=1, got {}",
            s.score
        );
        assert!(
            !s.source_path.contains("/Users/alice"),
            "score source_path must redact home directory: {}",
            s.source_path
        );
    }

    // The newly inserted session (highest started_at) should be first and score high.
    let rich = &scores[0];
    assert_eq!(rich.user_message_count, 2);
    assert!(rich.tool_call_count >= 2);
    assert!(
        rich.score >= 0.85,
        "rich multi-turn verified session should score high, got {} (positive={:?}, missing={:?})",
        rich.score,
        rich.positive_signals,
        rich.missing_signals
    );
    assert!(rich.positive_signals.contains(&"multi_turn_user_guidance".to_string()));
    assert!(rich.positive_signals.contains(&"verification_outcome".to_string()));
}

#[test]
fn pack_session_evidence_enforces_budget_and_redacts_secrets_and_home_paths() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());
    let source_path = insert_rich_session_with_secrets(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    let runtime = current_thread_runtime();

    let pack = runtime
        .block_on(engine.pack_session_evidence(source_path.clone(), 4_000))
        .expect("pack_session_evidence should succeed");

    assert!(!pack.redacted_excerpts.is_empty());
    assert!(pack.redaction_count > 0, "expected redactions to be counted");
    assert!(
        !pack.source_path.contains("/Users/alice"),
        "source_path leaked home dir: {}",
        pack.source_path
    );
    if let Some(title) = &pack.title {
        assert!(!title.contains("/Users/alice"), "title leaked home dir: {title}");
        assert!(!title.contains("alice@example.com"), "title leaked email: {title}");
    }
    if let Some(ws) = &pack.workspace_path {
        assert!(!ws.contains("/Users/alice"), "workspace leaked home dir: {ws}");
    }

    let combined: String = pack
        .redacted_excerpts
        .iter()
        .map(|e| e.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!combined.contains("ghp_1234567890"), "GitHub token leaked: {combined}");
    assert!(!combined.contains("sk-proj-ABCDEF"), "OpenAI key leaked: {combined}");
    assert!(!combined.contains("/Users/alice"), "home path leaked: {combined}");
    assert!(!combined.contains("alice@example.com"), "email leaked: {combined}");
    assert!(
        !combined.contains("0123456789abcdef0123456789abcdef01234567"),
        "long hex digest leaked: {combined}"
    );

    // Tight budget must truncate and stay bounded.
    let tight = runtime
        .block_on(engine.pack_session_evidence(source_path, 60))
        .expect("tight pack_session_evidence should succeed");
    assert!(tight.truncated, "tight 60-token budget should mark truncated=true");
    assert!(
        tight.approx_tokens <= 65,
        "tight budget exceeded: approx_tokens={}",
        tight.approx_tokens
    );
}

#[test]
fn extract_deterministic_lessons_produces_redacted_deduplicated_candidates() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());
    insert_rich_session_with_secrets(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    let runtime = current_thread_runtime();

    let lessons = runtime
        .block_on(engine.extract_deterministic_lessons(
            SessionFilter {
                workspace_path: None,
                agent_slug: None,
                time_filter: None,
                limit: 10,
                offset: 0,
            },
            0.7,
        ))
        .expect("extract_deterministic_lessons should succeed");

    assert!(
        !lessons.is_empty(),
        "expected deterministic lessons from rich session"
    );

    let has_recipe = lessons
        .iter()
        .any(|l| l.kind == cass_ffi::LessonKind::CommandRecipe);
    let has_invariant = lessons
        .iter()
        .any(|l| l.kind == cass_ffi::LessonKind::Invariant);
    let has_gotcha = lessons
        .iter()
        .any(|l| l.kind == cass_ffi::LessonKind::Gotcha);
    assert!(has_recipe, "expected CommandRecipe lesson, got: {lessons:?}");
    assert!(has_invariant, "expected Invariant lesson, got: {lessons:?}");
    assert!(has_gotcha, "expected Gotcha lesson, got: {lessons:?}");

    for lesson in &lessons {
        assert!(!lesson.lesson_id.is_empty());
        assert!(!lesson.summary.contains("/Users/alice"), "leaked home dir: {}", lesson.summary);
        assert!(!lesson.summary.contains("ghp_1234567890"), "leaked token: {}", lesson.summary);
        assert!(!lesson.summary.contains("sk-proj-ABCDEF"), "leaked key: {}", lesson.summary);
        assert!(!lesson.summary.contains("alice@example.com"), "leaked email: {}", lesson.summary);
        for r in &lesson.source_refs {
            assert!(!r.contains("/Users/alice"), "leaked home dir in source_ref: {r}");
        }
    }
}

#[test]
fn mining_methods_after_close_return_engine_closed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    copy_fixture_to(tmp.path());

    let engine = CassEngine::open(tmp.path().to_string_lossy().into_owned()).expect("open");
    engine.close().expect("close");

    let runtime = current_thread_runtime();
    let e1 = runtime
        .block_on(engine.score_sessions(SessionFilter {
            limit: 5,
            ..Default::default()
        }))
        .expect_err("score_sessions after close must fail");
    assert_eq!(e1.kind(), "engine-closed");

    let e2 = runtime
        .block_on(engine.pack_session_evidence("/tmp/none".to_string(), 1000))
        .expect_err("pack_session_evidence after close must fail");
    assert_eq!(e2.kind(), "engine-closed");

    let e3 = runtime
        .block_on(engine.extract_deterministic_lessons(
            SessionFilter {
                limit: 5,
                ..Default::default()
            },
            0.5,
        ))
        .expect_err("extract_deterministic_lessons after close must fail");
    assert_eq!(e3.kind(), "engine-closed");
}
