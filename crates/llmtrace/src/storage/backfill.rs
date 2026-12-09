//! Historical session backfill (`llmtrace --backfill-sessions`).
//!
//! Streams `session_unlinked` traces chronologically per credential scope,
//! applies Phase 1 (explicit header/body hints) and Phase 2 (Merkle prefix-chain
//! and causal-anchor stitching), atomically repoints `request_traces`,
//! `session_messages`, `payload_archive_records`, and `payload_archive_segments`,
//! populates `session_prefix_index`, and removes empty orphaned `request:*` sessions.
use super::*;
use crate::parsers;
use crate::session_stitch::{
    self, SESSION_INFERRED_TAG, SESSION_UNLINKED_TAG, SessionStitcher, StitchFingerprint,
    StitchHit, StitchIndexWrite,
};
use crate::trace;

const BACKFILL_BATCH_SIZE: i64 = 200;
const ORPHAN_DELETE_BATCH_SIZE: i64 = 5000;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BackfillSummary {
    pub scanned: u64,
    pub explicit_linked: u64,
    pub inferred_linked: u64,
    pub merged_into_existing: u64,
    pub orphaned_sessions_deleted: u64,
    pub errors: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BackfillDecision {
    Explicit {
        session_key: String,
        matched_raw_count: usize,
    },
    Inferred {
        session_key: String,
        matched_raw_count: usize,
    },
    StayUnlinked,
}

#[derive(sqlx::FromRow)]
struct BackfillTraceRow {
    id: Uuid,
    started_at: DateTime<Utc>,
    completed_at: Option<DateTime<Utc>>,
    original_uri: String,
    upstream_url: String,
    status: Option<i32>,
    error: Option<String>,
    request_kind: String,
    api_key_hash: Option<String>,
    session_key: Option<String>,
    session_id: Option<Uuid>,
    request_headers: Value,
    request_body_bytes: i64,
    response_body_bytes: i64,
    request_body_truncated: bool,
    response_body_truncated: bool,
    tags: Vec<String>,
    user_id: Option<String>,
    user_name: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_backfill_trace(
    trace_id: Uuid,
    upstream_url: &str,
    api_key_hash: Option<&str>,
    request_headers: &Value,
    request_body: &[u8],
    fingerprint: Option<&StitchFingerprint>,
    hits: &[StitchHit],
    started_at: DateTime<Utc>,
    request_message_count: usize,
) -> BackfillDecision {
    let header_hint = trace::extract_header_session_hint(request_headers);
    let body_hint = serde_json::from_slice::<Value>(request_body)
        .ok()
        .as_ref()
        .and_then(parsers::extract_session_key_hint);

    if let Some(explicit_hint) = header_hint.or(body_hint) {
        let session_key =
            trace::scoped_session_key(upstream_url, api_key_hash, Some(&explicit_hint), trace_id);
        let matched_raw_count = fingerprint
            .and_then(|fp| {
                hits.iter()
                    .find(|hit| hit.session_key == session_key)
                    .map(|hit| {
                        session_stitch::deepest_prefix_raw_count_for_session(
                            fp,
                            hits,
                            hit.session_id,
                            started_at,
                            request_message_count,
                        )
                    })
            })
            .unwrap_or(0);
        return BackfillDecision::Explicit {
            session_key,
            matched_raw_count,
        };
    }

    if let Some(fp) = fingerprint
        && let Some(resolution) =
            session_stitch::select_best_match(fp, hits, started_at, request_message_count)
    {
        return BackfillDecision::Inferred {
            session_key: resolution.session_key,
            matched_raw_count: resolution.matched_raw_count,
        };
    }

    BackfillDecision::StayUnlinked
}

pub(crate) fn updated_backfill_tags(existing: &[String], inferred: bool) -> Vec<String> {
    let mut tags: Vec<String> = existing
        .iter()
        .filter(|tag| tag.as_str() != SESSION_UNLINKED_TAG)
        .cloned()
        .collect();
    if inferred && !tags.iter().any(|tag| tag == SESSION_INFERRED_TAG) {
        tags.push(SESSION_INFERRED_TAG.to_string());
    }
    tags
}

pub async fn backfill_sessions(
    pool: &PgPool,
    archive: &ArchiveConfig,
) -> anyhow::Result<BackfillSummary> {
    let stitcher = SessionStitcher::new();
    let mut summary = BackfillSummary::default();

    let mut has_cursor = false;
    let mut cursor_key = String::new();
    let mut cursor_started_at = DateTime::<Utc>::UNIX_EPOCH;
    let mut cursor_id = Uuid::nil();

    loop {
        let batch = sqlx::query_as::<_, BackfillTraceRow>(
            r#"
            SELECT
                t.id,
                t.started_at,
                t.completed_at,
                t.original_uri,
                t.upstream_url,
                t.status,
                t.error,
                t.request_kind,
                t.api_key_hash,
                t.session_key,
                t.session_id,
                t.request_headers,
                t.request_body_bytes,
                t.response_body_bytes,
                t.request_body_truncated,
                t.response_body_truncated,
                t.tags,
                s.user_id,
                s.user_name
            FROM request_traces t
            LEFT JOIN trace_sessions s ON s.id = t.session_id
            WHERE 'session_unlinked' = ANY(t.tags)
              AND (
                  $1::boolean = false
                  OR (COALESCE(t.api_key_hash, ''), t.started_at, t.id) > ($2, $3, $4)
              )
            ORDER BY COALESCE(t.api_key_hash, '') ASC, t.started_at ASC, t.id ASC
            LIMIT $5
            "#,
        )
        .bind(has_cursor)
        .bind(&cursor_key)
        .bind(cursor_started_at)
        .bind(cursor_id)
        .bind(BACKFILL_BATCH_SIZE)
        .fetch_all(pool)
        .await?;

        if batch.is_empty() {
            break;
        }

        for row in batch {
            has_cursor = true;
            cursor_key = row.api_key_hash.clone().unwrap_or_default();
            cursor_started_at = row.started_at;
            cursor_id = row.id;
            summary.scanned += 1;

            if let Err(error) =
                process_backfill_row(pool, archive, &stitcher, row, &mut summary).await
            {
                summary.errors += 1;
                tracing::warn!(trace_id = %cursor_id, %error, "failed to backfill trace");
            }
        }

        if summary.scanned.is_multiple_of(1000) {
            tracing::info!(
                scanned = summary.scanned,
                explicit_linked = summary.explicit_linked,
                inferred_linked = summary.inferred_linked,
                merged_into_existing = summary.merged_into_existing,
                errors = summary.errors,
                "session backfill progress"
            );
        }
    }

    summary.orphaned_sessions_deleted = delete_orphaned_request_sessions(pool).await?;
    Ok(summary)
}

async fn process_backfill_row(
    pool: &PgPool,
    archive: &ArchiveConfig,
    stitcher: &SessionStitcher,
    row: BackfillTraceRow,
    summary: &mut BackfillSummary,
) -> anyhow::Result<()> {
    let request_kind = parse_request_kind(&row.request_kind);
    let (req_body, resp_body) = load_backfill_bodies(pool, archive, &row).await?;

    let (parsed_request_message_count, fingerprint) = {
        let uri = row.original_uri.clone();
        let req = req_body.clone();
        let resp = resp_body.clone();
        tokio::task::spawn_blocking(move || {
            let parsed = parsers::parse_trace(&uri, &req, &resp);
            let fp = session_stitch::extract_stitch_fingerprint(
                request_kind,
                &req,
                &resp,
                &parsed.response,
            );
            (parsed.request_message_count, fp)
        })
        .await?
    };

    let scope_hash =
        session_stitch::compute_scope_hash(&row.upstream_url, row.api_key_hash.as_deref());
    let hits = if let Some(fp) = fingerprint.as_ref() {
        stitcher
            .lookup_hits(pool, &scope_hash, fp, row.started_at)
            .await?
    } else {
        Vec::new()
    };

    let decision = classify_backfill_trace(
        row.id,
        &row.upstream_url,
        row.api_key_hash.as_deref(),
        &row.request_headers,
        &req_body,
        fingerprint.as_ref(),
        &hits,
        row.started_at,
        parsed_request_message_count,
    );

    let had_error = row.error.is_some() || row.status.is_some_and(|status| status >= 400);
    let last_seen = row.completed_at.unwrap_or(row.started_at);
    let stitch_write = fingerprint
        .filter(|fp| !fp.index_entries.is_empty())
        .map(|fp| StitchIndexWrite {
            scope_hash,
            entries: fp.index_entries,
            had_error,
            last_seen,
        });

    match decision {
        BackfillDecision::StayUnlinked => {
            // Still index Turn 1 so subsequent turns can stitch into it.
            if let (Some(session_id), Some(session_key), Some(write)) = (
                row.session_id,
                row.session_key.as_deref(),
                stitch_write.as_ref(),
            ) {
                let mut tx = pool.begin().await?;
                session_stitch::upsert_index_entries(&mut tx, write, session_id, row.id).await?;
                tx.commit().await?;
                stitcher.record_committed(write, session_id, session_key);
            }
            Ok(())
        }
        BackfillDecision::Explicit {
            session_key,
            matched_raw_count,
        } => {
            let moved = apply_session_reassignment(
                pool,
                &row,
                &session_key,
                false,
                matched_raw_count,
                stitch_write.as_ref(),
                stitcher,
            )
            .await?;
            summary.explicit_linked += 1;
            if moved {
                summary.merged_into_existing += 1;
            }
            Ok(())
        }
        BackfillDecision::Inferred {
            session_key,
            matched_raw_count,
        } => {
            let moved = apply_session_reassignment(
                pool,
                &row,
                &session_key,
                true,
                matched_raw_count,
                stitch_write.as_ref(),
                stitcher,
            )
            .await?;
            summary.inferred_linked += 1;
            if moved {
                summary.merged_into_existing += 1;
            }
            Ok(())
        }
    }
}

async fn apply_session_reassignment(
    pool: &PgPool,
    row: &BackfillTraceRow,
    target_session_key: &str,
    inferred: bool,
    matched_raw_count: usize,
    stitch_write: Option<&StitchIndexWrite>,
    stitcher: &SessionStitcher,
) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let target_session_id = ingest::upsert_session(
        &mut tx,
        target_session_key,
        row.user_id.clone(),
        row.user_name.clone(),
        row.started_at,
        row.completed_at.unwrap_or(row.started_at),
    )
    .await?;

    let new_tags = updated_backfill_tags(&row.tags, inferred);
    let reused_i32 = i32::try_from(matched_raw_count).unwrap_or(i32::MAX);

    sqlx::query(
        r#"
        UPDATE request_traces
        SET session_id = $2,
            session_key = $3,
            tags = $4,
            reused_message_count = GREATEST(reused_message_count, $5)
        WHERE id = $1
        "#,
    )
    .bind(row.id)
    .bind(target_session_id)
    .bind(target_session_key)
    .bind(&new_tags)
    .bind(reused_i32)
    .execute(&mut *tx)
    .await?;

    let moved = row.session_id != Some(target_session_id);
    if moved {
        sqlx::query("UPDATE session_messages SET session_id = $1 WHERE request_id = $2")
            .bind(target_session_id)
            .bind(row.id)
            .execute(&mut *tx)
            .await?;

        sqlx::query("UPDATE payload_archive_records SET session_id = $1 WHERE trace_id = $2")
            .bind(target_session_id)
            .bind(row.id)
            .execute(&mut *tx)
            .await?;

        // Lock target session's segment_index allocation and move segments that are
        // now exclusively owned by target_session_id without violating UNIQUE(session_id, segment_index).
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(target_session_id.to_string())
            .execute(&mut *tx)
            .await?;

        let movable_segments: Vec<Uuid> = sqlx::query_scalar(
            r#"
            SELECT DISTINCT s.id
            FROM payload_archive_segments s
            JOIN payload_archive_records r ON r.segment_id = s.id
            WHERE r.trace_id = $1
              AND s.session_id IS DISTINCT FROM $2
              AND NOT EXISTS (
                  SELECT 1
                  FROM payload_archive_records other
                  WHERE other.segment_id = s.id
                    AND other.session_id IS DISTINCT FROM $2
              )
            ORDER BY s.id
            "#,
        )
        .bind(row.id)
        .bind(target_session_id)
        .fetch_all(&mut *tx)
        .await?;

        for segment_id in movable_segments {
            let next_index = next_archive_segment_index(&mut tx, Some(target_session_id)).await?;
            sqlx::query(
                r#"
                UPDATE payload_archive_segments
                SET session_id = $1,
                    segment_index = $2,
                    updated_at = now()
                WHERE id = $3
                "#,
            )
            .bind(target_session_id)
            .bind(next_index)
            .bind(segment_id)
            .execute(&mut *tx)
            .await?;
        }
    }

    if let Some(write) = stitch_write {
        session_stitch::upsert_index_entries(&mut tx, write, target_session_id, row.id).await?;
    }

    tx.commit().await?;

    if let Some(write) = stitch_write {
        stitcher.record_committed(write, target_session_id, target_session_key);
    }

    Ok(moved)
}

async fn delete_orphaned_request_sessions(pool: &PgPool) -> anyhow::Result<u64> {
    let mut total = 0u64;
    loop {
        let removed = sqlx::query(
            r#"
            DELETE FROM trace_sessions
            WHERE id IN (
                SELECT s.id
                FROM trace_sessions s
                WHERE s.session_key LIKE 'request:%'
                  AND NOT EXISTS (
                      SELECT 1 FROM request_traces r WHERE r.session_id = s.id
                  )
                  AND NOT EXISTS (
                      SELECT 1 FROM payload_archive_segments seg WHERE seg.session_id = s.id
                  )
                LIMIT $1
            )
            "#,
        )
        .bind(ORPHAN_DELETE_BATCH_SIZE)
        .execute(pool)
        .await?
        .rows_affected();
        total += removed;
        if removed == 0 {
            break;
        }
    }
    Ok(total)
}

async fn load_backfill_bodies(
    pool: &PgPool,
    archive: &ArchiveConfig,
    row: &BackfillTraceRow,
) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let mut tx = pool.begin().await?;
    let meta = RequestMetadata {
        summary: RequestSummary {
            id: row.id,
            started_at: row.started_at,
            completed_at: row.completed_at,
            method: String::new(),
            original_uri: row.original_uri.clone(),
            upstream_url: row.upstream_url.clone(),
            upstream_host: None,
            status: row.status,
            error: row.error.clone(),
            request_kind: row.request_kind.clone(),
            model: None,
            api_key_hash: row.api_key_hash.clone(),
            session_id: row.session_id,
            ttft_ms: None,
            ttfb_ms: None,
            duration_ms: None,
            bytes_in: row.request_body_bytes,
            bytes_out: row.response_body_bytes,
            request_body_truncated: row.request_body_truncated,
            response_body_truncated: row.response_body_truncated,
            input_tokens: None,
            output_tokens: None,
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            usage_complete: false,
            estimated_cost_microusd: None,
            tool_call_count: 0,
            plugin_metadata: Value::Null,
            tags: row.tags.clone(),
        },
        session_key: row.session_key.clone(),
        request_headers: row.request_headers.clone(),
        response_headers: Value::Null,
        request_body_bytes: row.request_body_bytes,
        response_body_bytes: row.response_body_bytes,
        content_type: None,
        tool_calls: Value::Null,
    };
    let bodies = bodies::load_trace_bodies(&mut tx, archive, &meta).await?;
    tx.commit().await?;
    Ok((
        bodies.request.bytes.unwrap_or_default(),
        bodies.response.bytes.unwrap_or_default(),
    ))
}

fn parse_request_kind(kind: &str) -> RequestKind {
    match kind {
        "openai_chat_completions" => RequestKind::OpenAiChatCompletions,
        "openai_responses" => RequestKind::OpenAiResponses,
        "anthropic_messages" => RequestKind::AnthropicMessages,
        "websocket" => RequestKind::WebSocket,
        "generic_json" => RequestKind::GenericJson,
        _ => RequestKind::GenericHttp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backfill_prefers_explicit_header_over_body_and_prefix_stitch() {
        let now = Utc::now();
        let req = br#"{"model":"claude-sonnet-4","max_tokens":16,"metadata":{"user_id":"{\"session_id\":\"body-sess\"}"},"messages":[{"role":"user","content":"hi"}]}"#;
        let headers = json!({"x-claude-code-session-id": "header-sess"});
        let trace_id = Uuid::new_v4();

        let decision = classify_backfill_trace(
            trace_id,
            "https://api.anthropic.com/v1/messages",
            Some("key-hash"),
            &headers,
            req,
            None,
            &[],
            now,
            1,
        );

        let expected = trace::scoped_session_key(
            "https://api.anthropic.com/v1/messages",
            Some("key-hash"),
            Some("header-sess"),
            trace_id,
        );
        assert_eq!(
            decision,
            BackfillDecision::Explicit {
                session_key: expected,
                matched_raw_count: 0,
            }
        );
    }

    #[test]
    fn backfill_extracts_body_prompt_cache_key_when_headers_absent() {
        let now = Utc::now();
        let req = br#"{"model":"deepseek-v3","prompt_cache_key":"cache-42","input":"hello"}"#;
        let trace_id = Uuid::new_v4();

        let decision = classify_backfill_trace(
            trace_id,
            "https://api.example/v1/responses",
            Some("key-hash"),
            &json!({}),
            req,
            None,
            &[],
            now,
            1,
        );

        let expected = trace::scoped_session_key(
            "https://api.example/v1/responses",
            Some("key-hash"),
            Some("cache-42"),
            trace_id,
        );
        assert_eq!(
            decision,
            BackfillDecision::Explicit {
                session_key: expected,
                matched_raw_count: 0,
            }
        );
    }

    #[test]
    fn backfill_stitches_stateless_chat_completions_via_prefix_chain() {
        let now = Utc::now();
        let req1 = br#"{"model":"gpt-4o","messages":[{"role":"user","content":"turn 1"}]}"#;
        let resp1 = br#"{"choices":[{"message":{"role":"assistant","content":"reply 1"}}]}"#;
        let p1 = parsers::parse_trace("/v1/chat/completions", req1, resp1);
        let fp1 =
            session_stitch::extract_stitch_fingerprint(p1.request_kind, req1, resp1, &p1.response)
                .unwrap();

        let s1 = Uuid::new_v4();
        let hits: Vec<StitchHit> = fp1
            .index_entries
            .iter()
            .map(|entry| StitchHit {
                state_hash: entry.state_hash,
                session_id: s1,
                session_key: "request:turn-1".to_string(),
                turn_depth: entry.turn_depth,
                state_kind: entry.state_kind,
                had_error: false,
                last_seen: now,
            })
            .collect();

        let req2 = br#"{"model":"gpt-4o","messages":[{"role":"user","content":"turn 1"},{"role":"assistant","content":"reply 1"},{"role":"user","content":"turn 2"}]}"#;
        let p2 = parsers::parse_trace("/v1/chat/completions", req2, b"{}");
        let fp2 =
            session_stitch::extract_stitch_fingerprint(p2.request_kind, req2, b"{}", &p2.response)
                .unwrap();

        let decision = classify_backfill_trace(
            Uuid::new_v4(),
            "https://api.example/v1/chat/completions",
            Some("key-hash"),
            &json!({}),
            req2,
            Some(&fp2),
            &hits,
            now + ChronoDuration::seconds(10),
            p2.request_message_count,
        );

        assert_eq!(
            decision,
            BackfillDecision::Inferred {
                session_key: "request:turn-1".to_string(),
                matched_raw_count: 2,
            }
        );
    }

    #[test]
    fn updated_backfill_tags_replaces_unlinked_and_avoids_duplicates() {
        let original = vec!["session_unlinked".to_string(), "custom".to_string()];
        assert_eq!(
            updated_backfill_tags(&original, false),
            vec!["custom".to_string()]
        );
        assert_eq!(
            updated_backfill_tags(&original, true),
            vec!["custom".to_string(), "session_inferred".to_string()]
        );
        assert_eq!(
            updated_backfill_tags(&["session_inferred".to_string()], true),
            vec!["session_inferred".to_string()]
        );
    }
}
