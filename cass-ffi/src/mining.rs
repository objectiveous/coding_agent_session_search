//! Session quality scoring, token-budgeted redacted evidence packing, and
//! deterministic lesson extraction for `cass-ffi`.
//!
//! Every free-text field produced by this module passes through
//! `coding_agent_search::lessons_extraction::redact` (which invokes
//! `indexer::redact_secrets::redact_text` plus home-path, email, and opaque
//! digest stripping) before crossing the FFI boundary.

use std::collections::BTreeSet;
use std::path::Path;

use coding_agent_search::lessons::{
    LessonCandidate, LessonConfidence as CassLessonConfidence, LessonGraph,
    LessonKind as CassLessonKind, LessonStatus as CassLessonStatus,
};
use coding_agent_search::lessons_extraction::redact as cass_redact;
use coding_agent_search::model::types::{
    Message as CassMessage, MessageRole as CassMessageRole,
};
use coding_agent_search::storage::sqlite::FrankenStorage;
use coding_agent_search::ui::data as cass_ui_data;

use crate::storage_worker::list_sessions_inner;
use crate::types::{
    CassError, EvidenceExcerpt, EvidencePack, LessonCandidateRecord, LessonConfidence, LessonKind,
    LessonStatus, MessageRole, SessionFilter, SessionQualityScore,
};

const CHARS_PER_TOKEN: usize = 4;
const DEFAULT_MAX_TOKENS: u32 = 8_000;
const MAX_EXCERPT_CHARS: usize = 2_400;
const MAX_LESSON_SUMMARY_CHARS: usize = 360;

/// Redact `input` using CASS's redaction pass and accumulate the total count
/// of redacted spans into `total_redactions`.
fn redact_and_count(input: &str, total_redactions: &mut u32) -> String {
    let (redacted, report) = cass_redact(input);
    *total_redactions = total_redactions.saturating_add(report.total().min(u32::MAX as usize) as u32);
    redacted
}

fn estimate_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    text.chars().count().div_ceil(CHARS_PER_TOKEN).min(u32::MAX as usize) as u32
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (String::new(), !text.is_empty());
    }
    let mut iter = text.char_indices();
    match iter.nth(max_chars) {
        None => (text.to_string(), false),
        Some((byte_idx, _)) => {
            let mut out = text[..byte_idx].trim_end().to_string();
            out.push_str("…");
            (out, true)
        }
    }
}

fn map_role(role: &CassMessageRole) -> MessageRole {
    match role {
        CassMessageRole::User => MessageRole::User,
        CassMessageRole::Agent => MessageRole::Agent,
        CassMessageRole::Tool => MessageRole::Tool,
        CassMessageRole::System => MessageRole::System,
        CassMessageRole::Other(label) => MessageRole::Other {
            label: label.clone(),
        },
    }
}

fn contains_any_case_insensitive(haystack: &str, needles: &[&str]) -> bool {
    let lower = haystack.to_ascii_lowercase();
    needles.iter().any(|needle| lower.contains(needle))
}

fn count_tool_signals(messages: &[CassMessage]) -> u32 {
    let mut count: u32 = 0;
    for msg in messages {
        if matches!(msg.role, CassMessageRole::Tool) {
            count = count.saturating_add(1);
            continue;
        }
        if msg.content.contains("```bash")
            || msg.content.contains("```sh")
            || msg.content.contains("```zsh")
            || msg.content.contains("tool_use")
            || msg.content.contains("tool_result")
        {
            count = count.saturating_add(1);
        }
    }
    count
}

fn score_messages(
    conversation_id: i64,
    source_path: &str,
    messages: &[CassMessage],
) -> SessionQualityScore {
    let total_message_count = messages.len().min(u32::MAX as usize) as u32;
    let user_message_count = messages
        .iter()
        .filter(|m| matches!(m.role, CassMessageRole::User))
        .count()
        .min(u32::MAX as usize) as u32;
    let assistant_message_count = messages
        .iter()
        .filter(|m| matches!(m.role, CassMessageRole::Agent))
        .count()
        .min(u32::MAX as usize) as u32;
    let tool_call_count = count_tool_signals(messages);

    let total_chars: usize = messages.iter().map(|m| m.content.len()).sum();
    let has_code_block = messages.iter().any(|m| m.content.contains("```"));
    let has_error_or_fix = messages.iter().any(|m| {
        contains_any_case_insensitive(
            &m.content,
            &[
                "error:",
                "failed",
                "exception",
                "fixed",
                "resolved",
                "root cause",
                "workaround",
            ],
        )
    });
    let has_verification = messages.iter().any(|m| {
        contains_any_case_insensitive(
            &m.content,
            &[
                "passed",
                "test result: ok",
                "tests passed",
                "build succeeded",
                "verified",
                "cargo test",
                "swift test",
                "mise run test",
            ],
        )
    });

    let mut score: f64 = 0.0;
    let mut positive_signals = Vec::new();
    let mut missing_signals = Vec::new();

    if user_message_count >= 2 {
        score += 0.20;
        positive_signals.push("multi_turn_user_guidance".to_string());
    } else if user_message_count == 1 {
        score += 0.10;
        positive_signals.push("single_turn_user_prompt".to_string());
        missing_signals.push("multi_turn_user_guidance".to_string());
    } else {
        missing_signals.push("user_messages".to_string());
    }

    if assistant_message_count >= 1 {
        score += 0.15;
        positive_signals.push("assistant_response_present".to_string());
    } else {
        missing_signals.push("assistant_response".to_string());
    }

    if tool_call_count >= 2 {
        score += 0.20;
        positive_signals.push("tool_execution_evidence".to_string());
    } else if tool_call_count == 1 {
        score += 0.10;
        positive_signals.push("limited_tool_evidence".to_string());
        missing_signals.push("rich_tool_execution".to_string());
    } else {
        missing_signals.push("tool_execution_evidence".to_string());
    }

    if has_code_block {
        score += 0.15;
        positive_signals.push("code_or_command_blocks".to_string());
    } else {
        missing_signals.push("code_or_command_blocks".to_string());
    }

    if has_error_or_fix {
        score += 0.15;
        positive_signals.push("error_diagnosis_or_resolution".to_string());
    } else {
        missing_signals.push("error_diagnosis_or_resolution".to_string());
    }

    if has_verification {
        score += 0.10;
        positive_signals.push("verification_outcome".to_string());
    } else {
        missing_signals.push("verification_outcome".to_string());
    }

    if total_chars >= 400 {
        score += 0.05;
        positive_signals.push("substantive_transcript_length".to_string());
    } else {
        missing_signals.push("substantive_transcript_length".to_string());
    }

    let mut redaction_count = 0u32;
    let redacted_source_path = redact_and_count(source_path, &mut redaction_count);

    SessionQualityScore {
        conversation_id,
        source_path: redacted_source_path,
        score: score.clamp(0.0, 1.0),
        positive_signals,
        missing_signals,
        tool_call_count,
        user_message_count,
        assistant_message_count,
        total_message_count,
    }
}

pub(crate) fn score_sessions_inner(
    storage: &FrankenStorage,
    filter: SessionFilter,
) -> Result<Vec<SessionQualityScore>, CassError> {
    let sessions = list_sessions_inner(storage, filter)?;
    let mut scores = Vec::with_capacity(sessions.len());
    for summary in sessions {
        let messages = storage
            .fetch_messages(summary.id)
            .map_err(CassError::from)?;
        scores.push(score_messages(summary.id, &summary.source_path, &messages));
    }
    Ok(scores)
}

pub(crate) fn pack_session_evidence_inner(
    storage: &FrankenStorage,
    source_path: String,
    max_tokens: u32,
) -> Result<EvidencePack, CassError> {
    let view = cass_ui_data::load_conversation(storage, &source_path)
        .map_err(CassError::from)?
        .ok_or_else(|| {
            CassError::not_found(format!("no indexed conversation found at {source_path}"))
        })?;

    let budget_tokens = if max_tokens == 0 {
        DEFAULT_MAX_TOKENS
    } else {
        max_tokens
    };

    let mut redaction_count: u32 = 0;
    let redacted_source_path =
        redact_and_count(&view.convo.source_path.to_string_lossy(), &mut redaction_count);
    let redacted_title = view
        .convo
        .title
        .as_deref()
        .map(|t| redact_and_count(t, &mut redaction_count));
    let redacted_workspace = view
        .workspace
        .as_ref()
        .map(|w| redact_and_count(&w.path.to_string_lossy(), &mut redaction_count));

    let mut source_refs_set = BTreeSet::new();
    source_refs_set.insert(format!("session:{redacted_source_path}"));
    if let Some(id) = view.convo.id {
        source_refs_set.insert(format!("conversation:{id}"));
    }

    // Prioritize high-signal indices: first user message, last agent message,
    // error/tool messages, then remaining messages in chronological order.
    let msg_count = view.messages.len();
    let mut priority_order: Vec<usize> = Vec::with_capacity(msg_count);
    let mut seen = vec![false; msg_count];

    let push_idx = |idx: usize, seen: &mut [bool], order: &mut Vec<usize>| {
        if idx < seen.len() && !seen[idx] {
            seen[idx] = true;
            order.push(idx);
        }
    };

    if let Some(first_user) = view
        .messages
        .iter()
        .position(|m| matches!(m.role, CassMessageRole::User))
    {
        push_idx(first_user, &mut seen, &mut priority_order);
    }
    if let Some(last_agent) = view
        .messages
        .iter()
        .rposition(|m| matches!(m.role, CassMessageRole::Agent))
    {
        push_idx(last_agent, &mut seen, &mut priority_order);
    }
    for (idx, msg) in view.messages.iter().enumerate() {
        if matches!(msg.role, CassMessageRole::Tool)
            || msg.content.contains("```")
            || contains_any_case_insensitive(
                &msg.content,
                &["error:", "failed", "fixed", "invariant", "never ", "always "],
            )
        {
            push_idx(idx, &mut seen, &mut priority_order);
        }
    }
    for idx in 0..msg_count {
        push_idx(idx, &mut seen, &mut priority_order);
    }

    let mut chosen: Vec<(usize, EvidenceExcerpt)> = Vec::new();
    let mut used_tokens: u32 = 0;
    let mut truncated = false;

    for idx in priority_order {
        let msg = &view.messages[idx];
        let redacted_raw = redact_and_count(&msg.content, &mut redaction_count);
        let (capped, was_capped) = truncate_chars(&redacted_raw, MAX_EXCERPT_CHARS);
        let mut excerpt_text = capped;
        let mut excerpt_tokens = estimate_tokens(&excerpt_text);

        if used_tokens.saturating_add(excerpt_tokens) > budget_tokens {
            let remaining = budget_tokens.saturating_sub(used_tokens);
            if remaining < 16 {
                truncated = true;
                continue;
            }
            let max_chars = (remaining as usize).saturating_mul(CHARS_PER_TOKEN);
            let (fit, _) = truncate_chars(&excerpt_text, max_chars);
            excerpt_text = fit;
            excerpt_tokens = estimate_tokens(&excerpt_text);
            truncated = true;
        } else if was_capped {
            truncated = true;
        }

        if excerpt_text.trim().is_empty() {
            continue;
        }

        used_tokens = used_tokens.saturating_add(excerpt_tokens);
        chosen.push((
            idx,
            EvidenceExcerpt {
                message_idx: msg.idx,
                role: map_role(&msg.role),
                created_at_ms: msg.created_at,
                content: excerpt_text,
                approx_tokens: excerpt_tokens,
            },
        ));

        if used_tokens >= budget_tokens {
            if chosen.len() < msg_count {
                truncated = true;
            }
            break;
        }
    }

    // Return excerpts in chronological message order for readability.
    chosen.sort_by_key(|(idx, _)| *idx);
    let redacted_excerpts: Vec<EvidenceExcerpt> = chosen.into_iter().map(|(_, e)| e).collect();

    Ok(EvidencePack {
        conversation_id: view.convo.id,
        source_path: redacted_source_path,
        title: redacted_title,
        agent_slug: view.convo.agent_slug,
        workspace_path: redacted_workspace,
        redacted_excerpts,
        source_refs: source_refs_set.into_iter().collect(),
        approx_tokens: used_tokens,
        redaction_count,
        truncated,
    })
}

fn project_name_from_workspace(workspace: Option<&str>) -> String {
    workspace
        .and_then(|w| Path::new(w).file_name())
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("workspace")
        .to_string()
}

fn classify_line_to_lesson(line: &str) -> Option<(CassLessonKind, CassLessonConfidence, &'static str)> {
    let lower = line.to_ascii_lowercase();
    if contains_any_case_insensitive(
        &lower,
        &[
            "security",
            "vulnerability",
            "injection",
            "credential",
            "secret leak",
            "sandbox escape",
        ],
    ) {
        return Some((
            CassLessonKind::SecurityWarning,
            CassLessonConfidence::High,
            "security",
        ));
    }
    if contains_any_case_insensitive(
        &lower,
        &[
            "never ",
            "must not",
            "invariant:",
            "always run ",
            "do not ",
        ],
    ) {
        return Some((
            CassLessonKind::Invariant,
            CassLessonConfidence::Medium,
            "invariant",
        ));
    }
    if contains_any_case_insensitive(
        &lower,
        &[
            "gotcha",
            "pitfall",
            "caveat",
            "watch out",
            "workaround",
            "root cause",
        ],
    ) {
        return Some((
            CassLessonKind::Gotcha,
            CassLessonConfidence::Medium,
            "gotcha",
        ));
    }
    if contains_any_case_insensitive(
        &lower,
        &[
            "reverted",
            "abandoned",
            "dead end",
            "did not work",
            "didn't work",
            "doesn't work",
            "rolled back",
        ],
    ) {
        return Some((
            CassLessonKind::FailedApproach,
            CassLessonConfidence::Medium,
            "failed-approach",
        ));
    }
    if contains_any_case_insensitive(
        &lower,
        &[
            "decided to ",
            "fixed by ",
            "resolved by ",
            "solution:",
            "instead of ",
        ],
    ) {
        return Some((
            CassLessonKind::ReusableDecision,
            CassLessonConfidence::Medium,
            "decision",
        ));
    }
    None
}

fn extract_shell_recipes(content: &str) -> Vec<String> {
    let mut recipes = Vec::new();
    let mut in_shell_block = false;
    let mut current = Vec::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if !in_shell_block {
            if trimmed.starts_with("```bash")
                || trimmed.starts_with("```sh")
                || trimmed.starts_with("```zsh")
                || trimmed.starts_with("```shell")
            {
                in_shell_block = true;
                current.clear();
            }
        } else if trimmed.starts_with("```") {
            in_shell_block = false;
            let joined = current
                .iter()
                .map(|l: &String| l.trim())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect::<Vec<_>>()
                .join(" && ");
            if joined.len() >= 12 {
                recipes.push(joined);
            }
            current.clear();
        } else {
            current.push(line.to_string());
        }
    }
    recipes
}

fn map_lesson_kind(kind: CassLessonKind) -> LessonKind {
    match kind {
        CassLessonKind::ReusableDecision => LessonKind::ReusableDecision,
        CassLessonKind::FailedApproach => LessonKind::FailedApproach,
        CassLessonKind::CommandRecipe => LessonKind::CommandRecipe,
        CassLessonKind::Invariant => LessonKind::Invariant,
        CassLessonKind::Gotcha => LessonKind::Gotcha,
        CassLessonKind::SecurityWarning => LessonKind::SecurityWarning,
    }
}

fn map_lesson_confidence(conf: CassLessonConfidence) -> LessonConfidence {
    match conf {
        CassLessonConfidence::Low => LessonConfidence::Low,
        CassLessonConfidence::Medium => LessonConfidence::Medium,
        CassLessonConfidence::High => LessonConfidence::High,
    }
}

fn map_lesson_status(status: CassLessonStatus) -> LessonStatus {
    match status {
        CassLessonStatus::Active => LessonStatus::Active,
        CassLessonStatus::Superseded => LessonStatus::Superseded,
        CassLessonStatus::Outdated => LessonStatus::Outdated,
    }
}

pub(crate) fn extract_deterministic_lessons_inner(
    storage: &FrankenStorage,
    filter: SessionFilter,
    min_quality: f64,
) -> Result<Vec<LessonCandidateRecord>, CassError> {
    let threshold = min_quality.clamp(0.0, 1.0);
    let sessions = list_sessions_inner(storage, filter)?;

    let mut candidates: Vec<LessonCandidate> = Vec::new();
    let mut redactions_by_key: std::collections::HashMap<String, u32> =
        std::collections::HashMap::new();

    for summary in sessions {
        let messages = storage
            .fetch_messages(summary.id)
            .map_err(CassError::from)?;
        let quality = score_messages(summary.id, &summary.source_path, &messages);
        if quality.score < threshold {
            continue;
        }

        let mut session_redactions: u32 = 0;
        let project_raw = project_name_from_workspace(summary.workspace_path.as_deref());
        let project = redact_and_count(&project_raw, &mut session_redactions);
        let redacted_source_path = redact_and_count(&summary.source_path, &mut session_redactions);
        let source_ref = format!("session:{redacted_source_path}");
        let applies_to: Vec<String> = summary
            .workspace_path
            .as_deref()
            .map(|w| vec![redact_and_count(w, &mut session_redactions)])
            .unwrap_or_default();
        let freshness_ms = summary
            .ended_at_ms
            .or(summary.started_at_ms)
            .unwrap_or(0)
            .max(0) as u64;

        for msg in &messages {
            // 1. Command recipes from fenced shell blocks.
            for recipe in extract_shell_recipes(&msg.content) {
                let mut local_redactions = session_redactions;
                let redacted = redact_and_count(&recipe, &mut local_redactions);
                let (capped, _) = truncate_chars(&redacted, MAX_LESSON_SUMMARY_CHARS);
                if capped.trim().is_empty() {
                    continue;
                }
                let candidate = LessonCandidate {
                    topic: "command-recipe".to_string(),
                    project: project.clone(),
                    kind: CassLessonKind::CommandRecipe,
                    source_refs: vec![source_ref.clone()],
                    confidence: CassLessonConfidence::Medium,
                    freshness_ms,
                    outdated: false,
                    applies_to: applies_to.clone(),
                    redacted_summary: capped.clone(),
                };
                let key = coding_agent_search::lessons::stable_lesson_id(
                    &candidate.topic,
                    &candidate.project,
                    candidate.kind,
                    &candidate.redacted_summary,
                );
                let entry = redactions_by_key.entry(key).or_insert(0);
                *entry = (*entry).max(local_redactions);
                candidates.push(candidate);
            }

            // 2. Line-level deterministic lesson cues (invariants, gotchas,
            //    failed approaches, reusable decisions, security warnings).
            for raw_line in msg.content.lines() {
                let trimmed = raw_line.trim().trim_start_matches(['-', '*', '>', ' ']);
                if trimmed.len() < 24 {
                    continue;
                }
                let Some((kind, confidence, topic)) = classify_line_to_lesson(trimmed) else {
                    continue;
                };
                let mut local_redactions = session_redactions;
                let redacted = redact_and_count(trimmed, &mut local_redactions);
                let (capped, _) = truncate_chars(&redacted, MAX_LESSON_SUMMARY_CHARS);
                if capped.trim().is_empty() {
                    continue;
                }
                let candidate = LessonCandidate {
                    topic: topic.to_string(),
                    project: project.clone(),
                    kind,
                    source_refs: vec![source_ref.clone()],
                    confidence,
                    freshness_ms,
                    outdated: false,
                    applies_to: applies_to.clone(),
                    redacted_summary: capped,
                };
                let key = coding_agent_search::lessons::stable_lesson_id(
                    &candidate.topic,
                    &candidate.project,
                    candidate.kind,
                    &candidate.redacted_summary,
                );
                let entry = redactions_by_key.entry(key).or_insert(0);
                *entry = (*entry).max(local_redactions);
                candidates.push(candidate);
            }
        }
    }

    let graph = LessonGraph::build(candidates);
    let records = graph
        .lessons
        .into_iter()
        .map(|rec| {
            let redaction_count = redactions_by_key.get(&rec.lesson_id).copied().unwrap_or(0);
            LessonCandidateRecord {
                lesson_id: rec.lesson_id,
                topic: rec.topic,
                project: rec.project,
                kind: map_lesson_kind(rec.kind),
                confidence: map_lesson_confidence(rec.confidence),
                status: map_lesson_status(rec.status),
                freshness_ms: rec.freshness_ms,
                source_refs: rec.source_refs,
                applies_to: rec.applies_to,
                summary: rec.summary,
                redaction_count,
            }
        })
        .collect();

    Ok(records)
}
