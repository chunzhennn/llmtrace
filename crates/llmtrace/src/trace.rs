use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;

use crate::metrics::{RuntimeMetrics, TraceQueueMetrics};
use crate::parsers;
use crate::plugins::{HookInput, PluginEffects, PluginManager};
use crate::redaction;
use crate::session_stitch::{
    self, SESSION_INFERRED_TAG, SESSION_UNLINKED_TAG, SessionStitcher, StitchFingerprint,
    StitchIndexWrite,
};
use crate::storage::{self, TraceRecord};
use crate::types::{ParsedMessage, ToolCall};
use crate::types::{PluginHook, RequestKind};

mod durable;
pub(crate) mod journal;
mod memory;
use memory::{MemoryBudget, Reservation, event_bytes};

const MAX_SESSION_MESSAGES_PER_TRACE: usize = 128;
const MAX_SESSION_MESSAGE_ROLE_BYTES: usize = 64;
const MAX_SESSION_MESSAGE_CONTENT_BYTES: usize = 16 * 1024;
const MAX_TRACE_SESSION_KEY_BYTES: usize = 1024;
const MAX_TRACE_IDENTITY_BYTES: usize = 1024;
const MAX_TRACE_TAGS: usize = 64;
const MAX_TRACE_TAG_BYTES: usize = 128;
const SESSION_MESSAGES_TRUNCATED_TAG: &str = "session_messages_truncated";
const TRACE_ENRICHMENT_TRUNCATED_TAG: &str = "trace_enrichment_truncated";

#[derive(Debug, Serialize, Deserialize)]
pub struct TraceEvent {
    pub id: Uuid,
    pub started_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub method: String,
    pub original_uri: String,
    pub upstream_url: String,
    pub upstream_host: Option<String>,
    pub status: Option<i32>,
    pub error: Option<String>,
    pub request_kind: Option<RequestKind>,
    pub model: Option<String>,
    pub api_key_hash: Option<String>,
    #[serde(default)]
    pub credential_scope_hash: Option<String>,
    pub session_key: Option<String>,
    pub ttft_ms: Option<i64>,
    pub ttfb_ms: Option<i64>,
    pub response_chunk_timings: Vec<(usize, i64)>,
    pub duration_ms: Option<i64>,
    pub request_body_bytes: i64,
    pub response_body_bytes: i64,
    pub request_headers: Value,
    pub response_headers: Value,
    pub plugin_request_headers: Value,
    pub plugin_response_headers: Value,
    #[serde(skip)]
    pub request_body: Vec<u8>,
    #[serde(skip)]
    pub response_body: Vec<u8>,
    pub request_body_truncated: bool,
    pub response_body_truncated: bool,
    pub content_type: Option<String>,
    pub plugin_metadata: Value,
    pub tags: Vec<String>,
    pub messages: Vec<ParsedMessage>,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub run_plugins: bool,
}

impl TraceEvent {
    /// An empty event keyed by id/start time; callers override the fields they set.
    pub fn base(id: Uuid, started_at: DateTime<Utc>) -> Self {
        Self {
            id,
            started_at,
            completed_at: None,
            method: String::new(),
            original_uri: String::new(),
            upstream_url: String::new(),
            upstream_host: None,
            status: None,
            error: None,
            request_kind: None,
            model: None,
            api_key_hash: None,
            credential_scope_hash: None,
            session_key: None,
            ttft_ms: None,
            ttfb_ms: None,
            response_chunk_timings: Vec::new(),
            duration_ms: None,
            request_body_bytes: 0,
            response_body_bytes: 0,
            request_headers: json!({}),
            response_headers: json!({}),
            plugin_request_headers: json!({}),
            plugin_response_headers: json!({}),
            request_body: Vec::new(),
            response_body: Vec::new(),
            request_body_truncated: false,
            response_body_truncated: false,
            content_type: None,
            plugin_metadata: json!({}),
            tags: Vec::new(),
            messages: Vec::new(),
            user_id: None,
            user_name: None,
            run_plugins: false,
        }
    }
}

type BuiltTrace = (
    TraceRecord,
    Vec<ParsedMessage>,
    Option<String>,
    Option<String>,
);

pub(super) struct PreparedTrace {
    pub trace: TraceRecord,
    pub raw_messages: Vec<ParsedMessage>,
    pub request_message_count: usize,
    pub pre_populated_messages: usize,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub scope_hash: session_stitch::Hash128,
    pub has_explicit_session: bool,
    pub identity_truncated: bool,
    pub fingerprint: Option<StitchFingerprint>,
}

#[derive(Clone)]
pub struct TraceRecorder {
    sender: mpsc::Sender<QueuedTrace>,
    queue_capacity: usize,
    memory: Arc<MemoryBudget>,
    dropped: Arc<AtomicU64>,
    metrics: RuntimeMetrics,
    journal: Option<Arc<journal::Journal>>,
}

#[derive(Debug)]
struct QueuedTrace {
    event: TraceEvent,
    reservation: Reservation,
}

/// Owns the background dispatcher task so it can be drained on shutdown.
pub struct TracePipeline {
    handle: JoinHandle<()>,
}

impl TracePipeline {
    /// Waits for in-flight traces to finish once all recorders have been dropped.
    pub async fn drain(mut self) {
        if tokio::time::timeout(Duration::from_secs(10), &mut self.handle)
            .await
            .is_err()
        {
            tracing::warn!("trace pipeline drain timed out; journaled records remain for replay");
            self.handle.abort();
            let _ = (&mut self.handle).await;
        }
    }
}

impl Drop for TracePipeline {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl TraceRecorder {
    pub fn spawn(
        pool: PgPool,
        plugins: Arc<PluginManager>,
        archive: crate::config::ArchiveConfig,
        pricing: Arc<crate::pricing::PriceTable>,
        config: &crate::config::StorageConfig,
        metrics: RuntimeMetrics,
    ) -> anyhow::Result<(Self, TracePipeline)> {
        let queue_capacity = config.trace_queue_capacity.max(1);
        let worker_count = config.trace_worker_count.max(1);
        let memory = MemoryBudget::new(config.trace_queue_max_bytes);
        let (sender, receiver) = mpsc::channel(queue_capacity);

        let journal = if config.journal.enabled {
            Some(journal::Journal::open(
                &config.journal,
                &config.postgres_url,
            )?)
        } else {
            None
        };
        tracing::info!(
            queue_capacity,
            worker_count,
            journal_enabled = journal.is_some(),
            "trace pipeline started"
        );
        let stitcher = Arc::new(SessionStitcher::new());
        let handle = if let Some(journal) = &journal {
            tokio::spawn(durable::run(
                durable::Context {
                    pool,
                    plugins,
                    archive,
                    pricing,
                    memory: memory.clone(),
                    metrics: metrics.clone(),
                    journal: journal.clone(),
                    stitcher,
                },
                receiver,
                worker_count,
            ))
        } else {
            tokio::spawn(run_dispatcher(
                pool,
                plugins,
                archive,
                pricing,
                receiver,
                worker_count,
                queue_capacity,
                metrics.clone(),
                stitcher,
            ))
        };
        Ok((
            Self {
                sender,
                queue_capacity,
                memory,
                dropped: Arc::new(AtomicU64::new(0)),
                metrics,
                journal,
            },
            TracePipeline { handle },
        ))
    }

    pub fn record(&self, event: TraceEvent) {
        let Some(reservation) = self.memory.reserve(event_bytes(&event)) else {
            self.metrics.trace_dropped_memory();
            self.warn_dropped("trace memory budget is full");
            return;
        };
        match self.sender.try_send(QueuedTrace { event, reservation }) {
            Ok(()) => {
                self.metrics.trace_enqueued();
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.metrics.trace_dropped_full();
                self.warn_dropped("trace queue is full");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.metrics.trace_dropped_closed();
                self.warn_dropped("trace pipeline is stopped");
            }
        }
    }

    pub fn queue_metrics(&self) -> TraceQueueMetrics {
        let mut metrics = TraceQueueMetrics::new(self.queue_capacity, self.sender.capacity());
        metrics.memory_limit_bytes = self.memory.limit as u64;
        metrics.memory_used_bytes = self.memory.used() as u64;
        metrics.journal = self
            .journal
            .as_ref()
            .map(|j| j.snapshot(self.memory.limit))
            .unwrap_or_default();
        metrics
    }

    fn warn_dropped(&self, reason: &str) {
        let count = self.dropped.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        // Avoid an unbounded warning stream on the live path during overload.
        // Exact counters remain available through /metrics and /api/stats.
        if count.is_power_of_two() {
            tracing::warn!(reason, dropped = count, "dropping trace events");
        }
    }
}

fn event_credential_scope(event: &TraceEvent) -> Option<String> {
    event
        .credential_scope_hash
        .as_ref()
        .or(event.api_key_hash.as_ref())
        .cloned()
        .or_else(|| redaction::credential_scope_from_headers(&event.plugin_request_headers))
}

#[allow(clippy::too_many_arguments)]
async fn run_dispatcher(
    pool: PgPool,
    plugins: Arc<PluginManager>,
    archive: crate::config::ArchiveConfig,
    pricing: Arc<crate::pricing::PriceTable>,
    mut receiver: mpsc::Receiver<QueuedTrace>,
    worker_count: usize,
    queue_capacity: usize,
    metrics: RuntimeMetrics,
    stitcher: Arc<SessionStitcher>,
) {
    let shard_count = worker_count.max(1);
    let shard_capacity = (queue_capacity / shard_count).clamp(8, 256);
    let mut workers = JoinSet::new();
    let mut shard_senders = Vec::with_capacity(shard_count);

    for _ in 0..shard_count {
        let (tx, mut rx) = mpsc::channel::<QueuedTrace>(shard_capacity);
        shard_senders.push(tx);
        let pool = pool.clone();
        let plugins = plugins.clone();
        let archive = archive.clone();
        let pricing = pricing.clone();
        let metrics = metrics.clone();
        let stitcher = stitcher.clone();
        workers.spawn(async move {
            while let Some(queued) = rx.recv().await {
                process_trace(
                    &pool,
                    plugins.clone(),
                    &archive,
                    &pricing,
                    queued.event,
                    &metrics,
                    &stitcher,
                )
                .await;
                // Include queued AND actively processed traces in the budget.
                drop(queued.reservation);
            }
        });
    }

    while let Some(queued) = receiver.recv().await {
        let cred_scope = event_credential_scope(&queued.event);
        let scope_hash =
            session_stitch::compute_scope_hash(&queued.event.upstream_url, cred_scope.as_deref());
        let shard = session_stitch::scope_shard(&scope_hash, shard_senders.len());
        if shard_senders[shard].send(queued).await.is_err() {
            tracing::warn!(shard, "trace shard worker closed unexpectedly");
        }
    }

    drop(shard_senders);
    while workers.join_next().await.is_some() {}
}

async fn process_trace(
    pool: &PgPool,
    plugins: Arc<PluginManager>,
    archive: &crate::config::ArchiveConfig,
    pricing: &crate::pricing::PriceTable,
    event: TraceEvent,
    metrics: &RuntimeMetrics,
    stitcher: &SessionStitcher,
) {
    let trace_id = event.id;
    let prepared = match build_priced_prepared_trace(event, plugins, pricing, metrics).await {
        Ok(prepared) => prepared,
        Err(error) => {
            tracing::error!(%trace_id, %error, "failed to build trace");
            return;
        }
    };
    let (trace, messages, user_id, user_name, stitch_write) =
        stitch_and_finalize(pool, stitcher, prepared).await;
    match storage::insert_trace_with_stitch(
        pool,
        archive,
        trace,
        messages,
        user_id,
        user_name,
        stitch_write.as_ref(),
    )
    .await
    {
        Ok(committed) => {
            if let (Some((session_id, session_key)), Some(write)) =
                (committed, stitch_write.as_ref())
            {
                stitcher.record_committed(write, session_id, &session_key);
            }
            metrics.trace_persisted();
        }
        Err(error) => {
            metrics.trace_persist_failed();
            tracing::error!(%trace_id, %error, "failed to persist trace");
        }
    }
}

pub(super) async fn build_priced_prepared_trace(
    event: TraceEvent,
    plugins: Arc<PluginManager>,
    pricing: &crate::pricing::PriceTable,
    metrics: &RuntimeMetrics,
) -> anyhow::Result<PreparedTrace> {
    let result = tokio::task::spawn_blocking(move || build_prepared_trace(event, &plugins))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
    let mut prepared = result.inspect_err(|_| metrics.trace_build_failed())?;
    if prepared.trace.usage_complete {
        prepared.trace.estimated_cost_microusd = prepared
            .trace
            .model
            .as_ref()
            .and_then(|model| pricing.get(model))
            .and_then(|price| price.estimate_microusd(&prepared.trace.usage));
    }
    Ok(prepared)
}

pub(super) async fn stitch_and_finalize(
    pool: &PgPool,
    stitcher: &SessionStitcher,
    mut prepared: PreparedTrace,
) -> (
    TraceRecord,
    Vec<ParsedMessage>,
    Option<String>,
    Option<String>,
    Option<StitchIndexWrite>,
) {
    let mut matched_raw_count = 0usize;
    let mut stitch_write = None;

    if let Some(fingerprint) = prepared.fingerprint.as_ref() {
        let now = prepared.trace.started_at;
        match stitcher
            .lookup_hits(pool, &prepared.scope_hash, fingerprint, now)
            .await
        {
            Ok(hits) => {
                if !prepared.has_explicit_session {
                    if let Some(resolution) = session_stitch::select_best_match(
                        fingerprint,
                        &hits,
                        now,
                        prepared.request_message_count,
                    ) {
                        prepared.trace.session_key = Some(resolution.session_key);
                        prepared
                            .trace
                            .tags
                            .retain(|tag| tag != SESSION_UNLINKED_TAG);
                        prepared.trace.tags.push(SESSION_INFERRED_TAG.to_string());
                        matched_raw_count = resolution.matched_raw_count;
                    }
                } else if let Some(expected_key) = prepared.trace.session_key.as_deref()
                    && let Some(hit) = hits.iter().find(|h| h.session_key == expected_key)
                {
                    matched_raw_count = session_stitch::deepest_prefix_raw_count_for_session(
                        fingerprint,
                        &hits,
                        hit.session_id,
                        now,
                        prepared.request_message_count,
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    trace_id = %prepared.trace.id,
                    %error,
                    "session stitch lookup failed; continuing without stitch match"
                );
            }
        }

        if !fingerprint.index_entries.is_empty() {
            let had_error = prepared.trace.error.is_some()
                || prepared.trace.status.is_some_and(|status| status >= 400);
            stitch_write = Some(StitchIndexWrite {
                scope_hash: prepared.scope_hash,
                entries: fingerprint.index_entries.clone(),
                had_error,
                last_seen: prepared
                    .trace
                    .completed_at
                    .unwrap_or(prepared.trace.started_at),
            });
        }
    }

    let (trace, messages, user_id, user_name) =
        finalize_prepared_trace(prepared, matched_raw_count);
    (trace, messages, user_id, user_name, stitch_write)
}

#[cfg(test)]
pub(crate) fn build_trace(
    event: TraceEvent,
    plugins: &PluginManager,
) -> anyhow::Result<BuiltTrace> {
    let prepared = build_prepared_trace(event, plugins)?;
    Ok(finalize_prepared_trace(prepared, 0))
}

fn finalize_prepared_trace(mut prepared: PreparedTrace, matched_raw_count: usize) -> BuiltTrace {
    let reused = if prepared.pre_populated_messages == 0 {
        matched_raw_count
            .min(prepared.request_message_count)
            .min(prepared.raw_messages.len())
    } else {
        0
    };
    prepared.trace.reused_message_count = i32::try_from(reused).unwrap_or(i32::MAX);
    let delta_messages = if reused > 0 {
        prepared.raw_messages.split_off(reused)
    } else {
        prepared.raw_messages
    };
    let (messages, messages_truncated) = bound_session_messages(delta_messages);
    prepared.trace.tags = bound_trace_tags(
        prepared.trace.tags,
        messages_truncated,
        prepared.identity_truncated,
    );
    (
        prepared.trace,
        messages,
        prepared.user_id,
        prepared.user_name,
    )
}

fn build_prepared_trace(
    event: TraceEvent,
    plugins: &PluginManager,
) -> anyhow::Result<PreparedTrace> {
    let parsed = parsers::parse_trace(
        &event.original_uri,
        &event.request_body,
        &event.response_body,
    );

    let mut metadata = object_or_empty(event.plugin_metadata);
    let mut tags = event.tags;
    let mut session_key = event.session_key;
    let mut user_id = event.user_id;
    let mut user_name = event.user_name;

    if event.run_plugins && plugins.has_plugins() {
        let start_effects = plugins.run_hook(
            PluginHook::RequestStart,
            HookInput {
                hook: PluginHook::RequestStart,
                trace_id: event.id.to_string(),
                method: event.method.clone(),
                uri: event.original_uri.clone(),
                upstream_url: event.upstream_url.clone(),
                headers: event.plugin_request_headers.clone(),
                body_utf8: String::from_utf8(event.request_body.clone()).ok(),
            },
        );
        merge_effects(
            &mut metadata,
            &mut tags,
            &mut session_key,
            &mut user_id,
            &mut user_name,
            start_effects,
        );
        if event.status.is_some() {
            let response_effects = plugins.run_hook(
                PluginHook::ResponseHeaders,
                HookInput {
                    hook: PluginHook::ResponseHeaders,
                    trace_id: event.id.to_string(),
                    method: event.method.clone(),
                    uri: event.original_uri.clone(),
                    upstream_url: event.upstream_url.clone(),
                    headers: event.plugin_response_headers.clone(),
                    body_utf8: None,
                },
            );
            let end_effects = plugins.run_hook(
                PluginHook::ResponseEnd,
                HookInput {
                    hook: PluginHook::ResponseEnd,
                    trace_id: event.id.to_string(),
                    method: event.method.clone(),
                    uri: event.original_uri.clone(),
                    upstream_url: event.upstream_url.clone(),
                    headers: event.plugin_response_headers.clone(),
                    body_utf8: String::from_utf8(event.response_body.clone()).ok(),
                },
            );
            merge_effects(
                &mut metadata,
                &mut tags,
                &mut session_key,
                &mut user_id,
                &mut user_name,
                response_effects,
            );
            merge_effects(
                &mut metadata,
                &mut tags,
                &mut session_key,
                &mut user_id,
                &mut user_name,
                end_effects,
            );
        }
    }

    let header_session_key = extract_header_session_hint(&event.plugin_request_headers)
        .or_else(|| extract_header_session_hint(&event.request_headers));
    let explicit_session_key = session_key
        .or(header_session_key)
        .or(parsed.session_key_hint);
    let has_explicit_session = explicit_session_key.is_some();
    if !has_explicit_session {
        tags.push(SESSION_UNLINKED_TAG.to_string());
    }
    let credential_scope = event
        .credential_scope_hash
        .as_ref()
        .or(event.api_key_hash.as_ref())
        .cloned()
        .or_else(|| redaction::credential_scope_from_headers(&event.plugin_request_headers));
    let scope_hash =
        session_stitch::compute_scope_hash(&event.upstream_url, credential_scope.as_deref());
    // A credential identifies an account, never a conversation. Scope client
    // hints by upstream and credential to avoid merging unrelated users.
    let session_key = Some(scoped_session_key(
        &event.upstream_url,
        credential_scope.as_deref(),
        explicit_session_key.as_deref(),
        event.id,
    ));
    if parsed.response.tool_calls_truncated {
        tags.push("tool_calls_truncated".to_string());
    }
    let ttft_ms = event.ttft_ms.or_else(|| {
        parsed.response.first_output_offset.and_then(|offset| {
            let index = event
                .response_chunk_timings
                .partition_point(|(end, _)| *end < offset);
            event
                .response_chunk_timings
                .get(index)
                .map(|(_, elapsed)| *elapsed)
        })
    });
    let (session_key, user_id, user_name, identity_truncated) =
        bound_trace_identity_fields(session_key, user_id, user_name);

    let request_kind = event.request_kind.unwrap_or(parsed.request_kind);
    let fingerprint = session_stitch::extract_stitch_fingerprint(
        request_kind,
        &event.request_body,
        &event.response_body,
        &parsed.response,
    );

    let pre_populated_messages = event.messages.len();
    let mut raw_messages = event.messages;
    raw_messages.extend(parsed.messages);
    let original_uri = redaction::redact_uri_query_values(&event.original_uri);
    let upstream_url = redaction::redact_uri_query_values(&event.upstream_url);
    let incomplete_stream = parsed.response.stream_complete == Some(false)
        && !event.response_body_truncated
        && event
            .status
            .is_some_and(|status| (200..300).contains(&status))
        && event
            .content_type
            .as_deref()
            .is_some_and(|value| value.starts_with("text/event-stream"))
        && matches!(
            parsed.request_kind,
            RequestKind::OpenAiChatCompletions
                | RequestKind::OpenAiResponses
                | RequestKind::AnthropicMessages
        );

    let trace = TraceRecord {
        id: event.id,
        started_at: event.started_at,
        completed_at: event.completed_at,
        method: event.method,
        original_uri,
        upstream_url,
        upstream_host: event.upstream_host,
        status: event.status,
        error: event
            .error
            .or(parsed.response.error)
            .or_else(|| {
                incomplete_stream
                    .then(|| "upstream stream ended without a terminal event".to_string())
            })
            .map(|error| strip_nul_bytes_owned(error).0)
            .filter(|error| !error.is_empty()),
        request_kind,
        model: event
            .model
            .or(parsed.model)
            .map(|model| strip_nul_bytes_owned(model).0)
            .filter(|model| !model.is_empty()),
        api_key_hash: event.api_key_hash,
        session_key,
        session_id: None,
        ttft_ms,
        ttfb_ms: event.ttfb_ms,
        usage: parsed.response.usage,
        usage_complete: parsed.response.usage_complete && !event.response_body_truncated,
        tool_calls: strip_tool_call_nul_bytes(parsed.response.tool_calls),
        estimated_cost_microusd: None,
        duration_ms: event.duration_ms,
        bytes_in: event.request_body_bytes,
        bytes_out: event.response_body_bytes,
        request_headers: event.request_headers,
        response_headers: event.response_headers,
        request_body: event.request_body,
        response_body: event.response_body,
        request_body_bytes: event.request_body_bytes,
        response_body_bytes: event.response_body_bytes,
        request_body_truncated: event.request_body_truncated,
        response_body_truncated: event.response_body_truncated,
        content_type: event.content_type,
        plugin_metadata: {
            let mut metadata = Value::Object(metadata);
            strip_nul_bytes_from_value(&mut metadata);
            metadata
        },
        tags,
        reused_message_count: 0,
    };

    Ok(PreparedTrace {
        trace,
        raw_messages,
        request_message_count: parsed.request_message_count,
        pre_populated_messages,
        user_id,
        user_name,
        scope_hash,
        has_explicit_session,
        identity_truncated,
        fingerprint,
    })
}

const SESSION_HINT_HEADERS: &[&str] = &[
    "x-llmtrace-session-id",
    "x-session-id",
    "session-id",
    "session_id",
    "x-claude-code-session-id",
    "thread-id",
    "x-conversation-id",
];

pub(crate) fn extract_header_session_hint(headers: &Value) -> Option<String> {
    let map = headers.as_object()?;
    for candidate in SESSION_HINT_HEADERS {
        if let Some(value) = map
            .get(*candidate)
            .or_else(|| {
                map.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(candidate))
                    .map(|(_, value)| value)
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && *value != "<non-utf8>")
        {
            return Some(value.to_string());
        }
    }
    None
}

pub(crate) fn scoped_session_key(
    upstream: &str,
    credential: Option<&str>,
    hint: Option<&str>,
    trace_id: Uuid,
) -> String {
    use sha2::{Digest, Sha256};
    let Some(hint) = hint.filter(|hint| !hint.is_empty()) else {
        return format!("request:{trace_id}");
    };
    let origin = url::Url::parse(upstream)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_default();
    let scope = serde_json::to_vec(&(origin, credential, hint)).unwrap_or_default();
    format!("session:{}", hex::encode(Sha256::digest(scope)))
}

fn bound_trace_identity_fields(
    session_key: Option<String>,
    user_id: Option<String>,
    user_name: Option<String>,
) -> (Option<String>, Option<String>, Option<String>, bool) {
    let (session_key, session_key_truncated) =
        bound_optional_text(session_key, MAX_TRACE_SESSION_KEY_BYTES);
    let (user_id, user_id_truncated) = bound_optional_text(user_id, MAX_TRACE_IDENTITY_BYTES);
    let (user_name, user_name_truncated) = bound_optional_text(user_name, MAX_TRACE_IDENTITY_BYTES);

    (
        session_key,
        user_id,
        user_name,
        session_key_truncated || user_id_truncated || user_name_truncated,
    )
}

fn bound_optional_text(value: Option<String>, max_bytes: usize) -> (Option<String>, bool) {
    let Some(value) = value else {
        return (None, false);
    };
    // Postgres text cannot hold NUL bytes, and JSON `\u0000` escapes decode
    // into them legally, so plugin-derived identity must be stripped before
    // it reaches a bind parameter. Stripping counts as modification so the
    // trace is tagged like a truncation.
    let (value, modified) = strip_nul_bytes_owned(value);
    if value.is_empty() {
        return (None, modified);
    }
    let (value, truncated) = truncate_utf8_owned(value, max_bytes);
    (Some(value), modified || truncated)
}

/// Removes NUL characters so the value can be bound to Postgres text (and,
/// after JSON escaping, survive the jsonb parser, which rejects `\u0000`).
fn strip_nul_bytes_owned(value: String) -> (String, bool) {
    if !value.contains('\0') {
        return (value, false);
    }
    (value.replace('\0', ""), true)
}

/// Strips NUL characters from tool call fields: they are serialized into a
/// jsonb column, whose parser rejects `\u0000` escapes wherever they appear,
/// so decoded NUL characters in captured arguments would fail persistence.
fn strip_tool_call_nul_bytes(tool_calls: Vec<ToolCall>) -> Vec<ToolCall> {
    tool_calls
        .into_iter()
        .map(|mut call| {
            call.id = strip_nul_bytes_owned(call.id).0;
            call.name = strip_nul_bytes_owned(call.name).0;
            call.arguments = strip_nul_bytes_owned(call.arguments).0;
            call
        })
        .collect()
}

/// Strips NUL characters from every string in a plugin metadata tree, object
/// keys included: the jsonb parser rejects `\u0000` escapes wherever they
/// appear, so a poisoned key or nested value would otherwise fail persistence.
fn strip_nul_bytes_from_value(value: &mut Value) {
    match value {
        Value::String(text) => {
            if text.contains('\0') {
                *text = text.replace('\0', "");
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_nul_bytes_from_value(item);
            }
        }
        Value::Object(map) => {
            let cleaned: Map<String, Value> = std::mem::take(map)
                .into_iter()
                .map(|(mut key, mut item)| {
                    strip_nul_bytes_from_value(&mut item);
                    if key.contains('\0') {
                        key = key.replace('\0', "");
                    }
                    (key, item)
                })
                .collect();
            *map = cleaned;
        }
        _ => {}
    }
}

fn bound_trace_tags(
    tags: Vec<String>,
    messages_truncated: bool,
    identity_truncated: bool,
) -> Vec<String> {
    let mut normalized = Vec::new();
    let mut tags_truncated = false;

    for tag in tags {
        if tag.is_empty() {
            continue;
        }
        let (tag, tag_stripped) = strip_nul_bytes_owned(tag);
        if tag.is_empty() {
            tags_truncated |= tag_stripped;
            continue;
        }
        let (tag, tag_truncated) = truncate_utf8_owned(tag, MAX_TRACE_TAG_BYTES);
        tags_truncated |= tag_stripped || tag_truncated;
        if !normalized.contains(&tag) {
            normalized.push(tag);
        }
    }

    let mut required = Vec::new();
    if messages_truncated {
        required.push(SESSION_MESSAGES_TRUNCATED_TAG);
    }
    let user_capacity_without_enrichment = MAX_TRACE_TAGS.saturating_sub(required.len());
    if identity_truncated || tags_truncated || normalized.len() > user_capacity_without_enrichment {
        required.push(TRACE_ENRICHMENT_TRUNCATED_TAG);
    }

    let user_capacity = MAX_TRACE_TAGS.saturating_sub(required.len());
    let mut bounded = Vec::with_capacity(MAX_TRACE_TAGS.min(normalized.len() + required.len()));
    for tag in normalized {
        if required.contains(&tag.as_str()) {
            continue;
        }
        if bounded.len() >= user_capacity {
            continue;
        }
        bounded.push(tag);
    }
    for tag in required {
        if !bounded.iter().any(|existing| existing == tag) {
            bounded.push(tag.to_string());
        }
    }

    bounded
}

fn bound_session_messages(mut messages: Vec<ParsedMessage>) -> (Vec<ParsedMessage>, bool) {
    let mut truncated = messages.len() > MAX_SESSION_MESSAGES_PER_TRACE;
    // Retain both initial context and the newest turn, including tool output.
    if truncated {
        let keep_start = MAX_SESSION_MESSAGES_PER_TRACE / 2;
        let keep_end = messages.len() - (MAX_SESSION_MESSAGES_PER_TRACE - keep_start);
        messages.drain(keep_start..keep_end);
    }
    let mut bounded = Vec::with_capacity(messages.len().min(MAX_SESSION_MESSAGES_PER_TRACE));

    for message in messages.into_iter().take(MAX_SESSION_MESSAGES_PER_TRACE) {
        // Postgres text cannot hold NUL bytes, and JSON `\u0000` escapes in
        // captured bodies decode into them legally, so parsed message fields
        // must be stripped before they reach a bind parameter. Stripping
        // counts as modification so the trace is tagged like a truncation.
        let (role, role_nul) = strip_nul_bytes_owned(message.role);
        let (content, content_nul) = strip_nul_bytes_owned(message.content);
        let (role, role_truncated) = truncate_utf8_owned(role, MAX_SESSION_MESSAGE_ROLE_BYTES);
        let (content, content_truncated) =
            truncate_utf8_owned(content, MAX_SESSION_MESSAGE_CONTENT_BYTES);
        truncated |= role_nul
            || content_nul
            || role_truncated
            || content_truncated
            || message.content_truncated;
        bounded.push(ParsedMessage {
            content_truncated: message.content_truncated || content_nul || content_truncated,
            role,
            content,
        });
    }

    (bounded, truncated)
}

fn truncate_utf8_owned(value: String, max_bytes: usize) -> (String, bool) {
    crate::util::truncate_utf8_owned(value, max_bytes)
}

fn merge_effects(
    metadata: &mut Map<String, Value>,
    tags: &mut Vec<String>,
    session_key: &mut Option<String>,
    user_id: &mut Option<String>,
    user_name: &mut Option<String>,
    effects: PluginEffects,
) {
    for (key, value) in effects.metadata {
        match (metadata.get_mut(&key), value) {
            (Some(Value::Object(existing)), Value::Object(fields)) => existing.extend(fields),
            (_, value) => {
                metadata.insert(key, value);
            }
        }
    }
    tags.extend(effects.tags);
    if !effects.warnings.is_empty() {
        metadata
            .entry("plugin_warnings".to_string())
            .or_insert_with(|| json!([]));
        if let Some(existing) = metadata
            .get_mut("plugin_warnings")
            .and_then(Value::as_array_mut)
        {
            existing.extend(effects.warnings.into_iter().map(Value::String));
        }
    }
    if session_key.is_none() {
        *session_key = effects.session_key;
    }
    if user_id.is_none() {
        *user_id = effects.user_id;
    }
    if user_name.is_none() {
        *user_name = effects.user_name;
    }
}

fn object_or_empty(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other if other.is_null() => Map::new(),
        other => {
            let mut map = Map::new();
            map.insert("value".to_string(), other);
            map
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_scope_is_independent_of_header_hash_storage() {
        use axum::http::{HeaderMap, HeaderValue};
        let plugins = PluginManager::load(
            &[],
            &Default::default(),
            &crate::metrics::RuntimeMetrics::default(),
        )
        .unwrap();
        let capture = |credential: &'static str, store_hash: bool, legacy: bool| {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", HeaderValue::from_static(credential));
            let redacted = redaction::redact_headers(
                &headers,
                &crate::config::RedactionConfig {
                    store_header_hash: store_hash,
                    ..Default::default()
                },
                "x-llmtrace-upstream",
            );
            let mut event = TraceEvent::base(Uuid::new_v4(), Utc::now());
            event.upstream_url = "https://llm.example/v1/responses".into();
            event.request_body =
                br#"{"metadata":{"session_id":"same-hint"},"input":"hello"}"#.to_vec();
            event.request_headers = redacted.json;
            event.api_key_hash = redacted.first_secret_hash;
            event.credential_scope_hash = redacted.credential_scope_hash;
            event.plugin_request_headers = redaction::headers_to_json(&headers);
            if legacy {
                let body = std::mem::take(&mut event.request_body);
                let mut persisted = serde_json::to_value(event).unwrap();
                persisted
                    .as_object_mut()
                    .unwrap()
                    .remove("credential_scope_hash");
                event = serde_json::from_value(persisted).unwrap();
                event.request_body = body;
            }
            build_trace(event, &plugins).unwrap().0
        };
        let stored = capture("Bearer alice", true, false);
        let hidden = capture("Bearer alice", false, false);
        let other = capture("Bearer bob", false, false);
        assert_eq!(stored.session_key, hidden.session_key);
        assert_ne!(hidden.session_key, other.session_key);
        assert!(hidden.api_key_hash.is_none());
        assert!(hidden.request_headers["authorization"]["sha256"].is_null());
        assert_eq!(
            hidden.session_key,
            capture("Bearer alice", false, true).session_key
        );
    }

    #[test]
    fn sessions_need_explicit_hints_and_are_scoped_to_upstream_and_credential() {
        let id = Uuid::new_v4();
        let key = scoped_session_key(
            "https://llm.example/v1",
            Some("alice"),
            Some("conversation"),
            id,
        );
        assert_eq!(
            key,
            scoped_session_key(
                "https://llm.example/v1/responses",
                Some("alice"),
                Some("conversation"),
                Uuid::new_v4()
            )
        );
        assert_ne!(
            key,
            scoped_session_key(
                "https://llm.example/v1",
                Some("bob"),
                Some("conversation"),
                id
            )
        );
        assert_ne!(
            key,
            scoped_session_key(
                "https://other.example/v1",
                Some("alice"),
                Some("conversation"),
                id
            )
        );
        assert_ne!(
            scoped_session_key("", Some("alice"), None, id),
            scoped_session_key("", Some("alice"), None, Uuid::new_v4())
        );
    }

    #[test]
    fn first_output_timing_uses_the_chunk_containing_the_complete_event() {
        let plugins = PluginManager::load(
            &[],
            &Default::default(),
            &crate::metrics::RuntimeMetrics::default(),
        )
        .unwrap();
        let mut event = TraceEvent::base(Uuid::new_v4(), Utc::now());
        event.original_uri = "/v1/chat/completions".into();
        event.response_body = b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_vec();
        event.ttfb_ms = Some(10);
        event.response_chunk_timings = vec![
            (50, 10),
            (event.response_body.len() - 5, 25),
            (event.response_body.len(), 80),
        ];
        let (trace, _, _, _) = build_trace(event, &plugins).unwrap();
        assert_eq!(trace.ttfb_ms, Some(10));
        assert_eq!(trace.ttft_ms, Some(80));
    }

    #[test]
    fn long_transcript_preview_keeps_the_latest_response() {
        let mut messages = (0..200)
            .map(|i| ParsedMessage {
                content_truncated: false,
                role: "user".into(),
                content: i.to_string(),
            })
            .collect::<Vec<_>>();
        messages.push(ParsedMessage {
            content_truncated: false,
            role: "assistant".into(),
            content: "latest reply".into(),
        });
        let (preview, truncated) = bound_session_messages(messages);
        assert!(truncated);
        assert_eq!(preview.first().unwrap().content, "0");
        assert_eq!(preview.last().unwrap().content, "latest reply");
    }

    #[test]
    fn missing_stream_terminator_is_an_error_only_when_capture_is_complete() {
        let plugins = PluginManager::load(
            &[],
            &Default::default(),
            &crate::metrics::RuntimeMetrics::default(),
        )
        .unwrap();
        for truncated in [false, true] {
            let mut event = TraceEvent::base(Uuid::new_v4(), Utc::now());
            event.original_uri = "/v1/responses".into();
            event.content_type = Some("text/event-stream".into());
            event.status = Some(200);
            event.response_body =
                b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n".to_vec();
            event.response_body_truncated = truncated;
            let (trace, _, _, _) = build_trace(event, &plugins).unwrap();
            assert_eq!(trace.error.is_some(), !truncated);
        }
    }

    #[test]
    fn trace_recorder_queue_metrics_reports_pending_events() {
        let (sender, _receiver) = mpsc::channel(2);
        let recorder = TraceRecorder {
            sender,
            queue_capacity: 2,
            memory: MemoryBudget::new(4096),
            dropped: Arc::new(AtomicU64::new(0)),
            metrics: RuntimeMetrics::default(),
            journal: None,
        };

        assert_eq!(recorder.queue_metrics().depth, 0);
        assert_eq!(recorder.queue_metrics().memory_used_bytes, 0);

        recorder.record(TraceEvent::base(Uuid::new_v4(), Utc::now()));

        assert_eq!(recorder.queue_metrics().depth, 1);
        assert!(recorder.queue_metrics().memory_used_bytes > 0);
        assert_eq!(recorder.queue_metrics().memory_limit_bytes, 4096);
    }

    #[test]
    fn bound_trace_identity_fields_drops_empty_and_truncates_values() {
        let session_key = Some("s".repeat(MAX_TRACE_SESSION_KEY_BYTES + 1));
        let user_id = Some(String::new());
        let user_name = Some(format!("{}é", "u".repeat(MAX_TRACE_IDENTITY_BYTES - 1)));

        let (session_key, user_id, user_name, truncated) =
            bound_trace_identity_fields(session_key, user_id, user_name);

        assert!(truncated);
        assert_eq!(session_key.unwrap().len(), MAX_TRACE_SESSION_KEY_BYTES);
        assert!(user_id.is_none());
        let user_name = user_name.unwrap();
        assert_eq!(user_name.len(), MAX_TRACE_IDENTITY_BYTES - 1);
        assert!(user_name.is_char_boundary(user_name.len()));
    }

    #[test]
    fn identity_fields_tags_model_and_metadata_lose_nul_bytes() {
        // Postgres text rejects 0x00 and jsonb rejects \u0000, so a plugin
        // returning JSON `\u0000` escapes must not poison persistence.
        let (session_key, user_id, user_name, truncated) = bound_trace_identity_fields(
            Some("sess\0ion".to_string()),
            Some("user\0\0id".to_string()),
            Some("name\0".to_string()),
        );
        assert_eq!(session_key.as_deref(), Some("session"));
        assert_eq!(user_id.as_deref(), Some("userid"));
        assert_eq!(user_name.as_deref(), Some("name"));
        assert!(truncated, "stripping counts as a modification");

        let (nul_only, truncated) = bound_optional_text(Some("\0".to_string()), 16);
        assert!(nul_only.is_none());
        assert!(truncated);

        let tags = bound_trace_tags(vec!["ta\0g".to_string(), "\0".to_string()], false, false);
        assert_eq!(tags, vec!["tag", TRACE_ENRICHMENT_TRUNCATED_TAG]);

        let mut metadata = json!({
            "litellm-user": {
                "user_email": "alice\0@example.com",
                "nested": {"bad\0key": ["arr\0ay", 7, null]},
            }
        });
        strip_nul_bytes_from_value(&mut metadata);
        assert_eq!(metadata["litellm-user"]["user_email"], "alice@example.com");
        assert_eq!(
            metadata["litellm-user"]["nested"]["badkey"],
            json!(["array", 7, null])
        );
    }

    #[test]
    fn queued_and_in_progress_events_share_the_memory_budget() {
        let event = || {
            let mut event = TraceEvent::base(Uuid::new_v4(), Utc::now());
            event.request_body = vec![0; 1024];
            event
        };
        let bytes = event_bytes(&event());
        let (sender, mut receiver) = mpsc::channel(8);
        let recorder = TraceRecorder {
            sender,
            queue_capacity: 8,
            memory: MemoryBudget::new(bytes * 2),
            dropped: Arc::new(AtomicU64::new(0)),
            metrics: RuntimeMetrics::default(),
            journal: None,
        };
        recorder.record(event());
        let processing = receiver.try_recv().unwrap();
        assert_eq!(recorder.queue_metrics().depth, 0);
        assert_eq!(recorder.memory.used(), bytes);
        recorder.record(event());
        recorder.record(event());
        assert_eq!(recorder.memory.used(), bytes * 2);
        assert_eq!(
            recorder.metrics.snapshot(recorder.queue_metrics())["trace_pipeline"]["dropped_memory"],
            1
        );
        drop(processing);
        recorder.record(event());
        assert_eq!(recorder.queue_metrics().depth, 2);
        drop(receiver);
        assert_eq!(recorder.memory.used(), 0);
    }

    #[test]
    fn rejected_queue_sends_release_their_memory_reservations() {
        let (sender, receiver) = mpsc::channel(1);
        let recorder = TraceRecorder {
            sender,
            queue_capacity: 1,
            memory: MemoryBudget::new(1024 * 1024),
            dropped: Arc::new(AtomicU64::new(0)),
            metrics: RuntimeMetrics::default(),
            journal: None,
        };
        let event = || TraceEvent::base(Uuid::new_v4(), Utc::now());
        recorder.record(event());
        let bytes = recorder.memory.used();
        recorder.record(event());
        assert_eq!(recorder.memory.used(), bytes);
        assert_eq!(
            recorder.metrics.snapshot(recorder.queue_metrics())["trace_pipeline"]["dropped_full"],
            1
        );
        drop(receiver);
        recorder.record(event());
        assert_eq!(recorder.memory.used(), 0);
        assert_eq!(
            recorder.metrics.snapshot(recorder.queue_metrics())["trace_pipeline"]["dropped_closed"],
            1
        );
    }

    #[test]
    fn bound_trace_tags_caps_deduplicates_and_preserves_required_markers() {
        let mut tags = (0..MAX_TRACE_TAGS)
            .map(|index| format!("tag-{index}"))
            .collect::<Vec<_>>();
        tags.push("tag-1".to_string());

        let bounded = bound_trace_tags(tags, true, false);

        assert_eq!(bounded.len(), MAX_TRACE_TAGS);
        assert_eq!(bounded.iter().filter(|tag| *tag == "tag-1").count(), 1);
        assert!(
            bounded
                .iter()
                .any(|tag| tag == SESSION_MESSAGES_TRUNCATED_TAG)
        );
        assert!(
            bounded
                .iter()
                .any(|tag| tag == TRACE_ENRICHMENT_TRUNCATED_TAG)
        );
    }

    #[test]
    fn bound_trace_tags_truncates_long_tag_on_utf8_boundary() {
        let tag = format!("{}é", "t".repeat(MAX_TRACE_TAG_BYTES - 1));

        let bounded = bound_trace_tags(vec![tag], false, false);

        assert_eq!(bounded[0].len(), MAX_TRACE_TAG_BYTES - 1);
        assert!(bounded[0].is_char_boundary(bounded[0].len()));
        assert!(
            bounded
                .iter()
                .any(|tag| tag == TRACE_ENRICHMENT_TRUNCATED_TAG)
        );
    }

    #[test]
    fn bound_session_messages_allows_small_messages() {
        let messages = vec![ParsedMessage {
            content_truncated: false,
            role: "user".to_string(),
            content: "hello".to_string(),
        }];

        let (bounded, truncated) = bound_session_messages(messages);

        assert!(!truncated);
        assert_eq!(bounded.len(), 1);
        assert_eq!(bounded[0].role, "user");
        assert_eq!(bounded[0].content, "hello");
        assert!(!bounded[0].content_truncated);
    }

    #[test]
    fn bound_session_messages_strips_nul_bytes_and_flags_truncation() {
        let messages = vec![ParsedMessage {
            content_truncated: false,
            role: "user\u{0}".to_string(),
            content: "class java.lang.NullPointerException\u{0} diagnostic".to_string(),
        }];

        let (bounded, truncated) = bound_session_messages(messages);

        assert!(truncated);
        assert_eq!(bounded.len(), 1);
        assert_eq!(bounded[0].role, "user");
        assert_eq!(
            bounded[0].content,
            "class java.lang.NullPointerException diagnostic"
        );
        assert!(bounded[0].content_truncated);
    }

    #[test]
    fn build_trace_strips_nul_bytes_decoded_from_captured_bodies() {
        let plugins = PluginManager::load(
            &[],
            &Default::default(),
            &crate::metrics::RuntimeMetrics::default(),
        )
        .unwrap();
        let mut event = TraceEvent::base(Uuid::new_v4(), Utc::now());
        event.original_uri = "/v1/chat/completions".to_string();
        event.upstream_url = "https://api.example.com/v1/chat/completions".to_string();
        event.status = Some(500);
        event.request_body = br#"{"model":"glm-5.3","messages":[{"role":"user","content":"gremlin POST \u001f\u0000 blob"}]}"#
            .to_vec();
        event.response_body = br#"{"error":{"message":"boom\u0000"},"choices":[{"message":{"role":"assistant","tool_calls":[{"id":"call-1","function":{"name":"grep","arguments":"{\"q\":\"a\u0000b\"}"}}]}}]}"#
            .to_vec();

        let (trace, messages, _, _) = build_trace(event, &plugins).unwrap();

        assert!(
            messages
                .iter()
                .all(|message| !message.role.contains('\0') && !message.content.contains('\0'))
        );
        assert!(
            messages.iter().any(
                |message| message.content.contains("gremlin POST") && message.content_truncated
            )
        );
        assert_eq!(trace.tool_calls.len(), 1);
        assert_eq!(trace.tool_calls[0].name, "grep");
        assert_eq!(trace.tool_calls[0].arguments, "{\"q\":\"ab\"}");
        assert_eq!(trace.error.as_deref(), Some("boom"));
        assert!(
            trace
                .tags
                .iter()
                .any(|tag| tag == SESSION_MESSAGES_TRUNCATED_TAG)
        );
    }

    #[test]
    fn build_trace_redacts_uri_query_values_before_persistence() {
        let plugins = PluginManager::load(
            &[],
            &Default::default(),
            &crate::metrics::RuntimeMetrics::default(),
        )
        .unwrap();
        let mut event = TraceEvent::base(Uuid::new_v4(), Utc::now());
        event.method = "GET".to_string();
        event.original_uri = "/v1/messages?api_key=sk-secret&debug=true".to_string();
        event.upstream_url =
            "https://api.example.com/v1/messages?api_key=sk-secret&debug=true".to_string();
        event.upstream_host = Some("api.example.com".to_string());

        let (trace, _, _, _) = build_trace(event, &plugins).unwrap();

        assert_eq!(
            trace.original_uri,
            "/v1/messages?api_key=REDACTED&debug=REDACTED"
        );
        assert_eq!(
            trace.upstream_url,
            "https://api.example.com/v1/messages?api_key=REDACTED&debug=REDACTED"
        );
    }

    #[test]
    fn bound_session_messages_caps_count_and_field_lengths() {
        let role = "r".repeat(MAX_SESSION_MESSAGE_ROLE_BYTES + 1);
        let content = "c".repeat(MAX_SESSION_MESSAGE_CONTENT_BYTES + 1);
        let messages = (0..=MAX_SESSION_MESSAGES_PER_TRACE)
            .map(|_| ParsedMessage {
                content_truncated: false,
                role: role.clone(),
                content: content.clone(),
            })
            .collect();

        let (bounded, truncated) = bound_session_messages(messages);

        assert!(truncated);
        assert_eq!(bounded.len(), MAX_SESSION_MESSAGES_PER_TRACE);
        assert_eq!(bounded[0].role.len(), MAX_SESSION_MESSAGE_ROLE_BYTES);
        assert_eq!(bounded[0].content.len(), MAX_SESSION_MESSAGE_CONTENT_BYTES);
        assert!(bounded[0].content_truncated);
    }

    #[test]
    fn preview_truncation_marks_only_shortened_content() {
        let (messages, incomplete) = bound_session_messages(vec![
            ParsedMessage {
                role: "user".into(),
                content: "x".repeat(MAX_SESSION_MESSAGE_CONTENT_BYTES),
                content_truncated: false,
            },
            ParsedMessage {
                role: "user".into(),
                content: "x".repeat(MAX_SESSION_MESSAGE_CONTENT_BYTES + 1),
                content_truncated: false,
            },
            ParsedMessage {
                role: "r".repeat(MAX_SESSION_MESSAGE_ROLE_BYTES + 1),
                content: "complete reply".into(),
                content_truncated: false,
            },
            ParsedMessage {
                role: "user".into(),
                content: "already shortened".into(),
                content_truncated: true,
            },
        ]);
        assert!(incomplete);
        assert_eq!(
            messages
                .iter()
                .map(|m| m.content_truncated)
                .collect::<Vec<_>>(),
            vec![false, true, false, true]
        );
    }

    #[test]
    fn bound_session_messages_truncates_on_utf8_boundaries() {
        let role = format!("{}é", "r".repeat(MAX_SESSION_MESSAGE_ROLE_BYTES - 1));
        let content = format!("{}é", "c".repeat(MAX_SESSION_MESSAGE_CONTENT_BYTES - 1));
        let messages = vec![ParsedMessage {
            content_truncated: false,
            role,
            content,
        }];

        let (bounded, truncated) = bound_session_messages(messages);

        assert!(truncated);
        assert_eq!(bounded[0].role.len(), MAX_SESSION_MESSAGE_ROLE_BYTES - 1);
        assert!(bounded[0].content_truncated);
        assert!(bounded[0].role.is_char_boundary(bounded[0].role.len()));
        assert_eq!(
            bounded[0].content.len(),
            MAX_SESSION_MESSAGE_CONTENT_BYTES - 1
        );
        assert!(
            bounded[0]
                .content
                .is_char_boundary(bounded[0].content.len())
        );
    }

    #[test]
    fn extract_header_session_hint_respects_priority_and_ignores_redacted_values() {
        let headers = json!({
            "x-conversation-id": "conv-1",
            "thread-id": "thread-1",
            "x-claude-code-session-id": "cc-1",
            "session_id": "snake-1",
            "session-id": "kebab-1",
            "x-session-id": "x-sess-1",
            "x-llmtrace-session-id": "llmtrace-1"
        });
        assert_eq!(
            extract_header_session_hint(&headers).as_deref(),
            Some("llmtrace-1")
        );

        let ws_headers = json!({
            "thread-id": "ws-thread-1",
            "session-id": "ws-sess-1"
        });
        assert_eq!(
            extract_header_session_hint(&ws_headers).as_deref(),
            Some("ws-sess-1")
        );

        let redacted_or_empty = json!({
            "x-session-id": {"redacted": true, "length": 10},
            "session_id": "   ",
            "x-claude-code-session-id": "claude-ok"
        });
        assert_eq!(
            extract_header_session_hint(&redacted_or_empty).as_deref(),
            Some("claude-ok")
        );
    }

    #[test]
    fn build_trace_session_key_precedence_and_websocket_headers() {
        let plugins = PluginManager::load(
            &[],
            &Default::default(),
            &crate::metrics::RuntimeMetrics::default(),
        )
        .unwrap();

        // 1. Pre-set/plugin session_key wins over header and body.
        let mut ev1 = TraceEvent::base(Uuid::new_v4(), Utc::now());
        ev1.upstream_url = "https://llm.example/v1/messages".into();
        ev1.session_key = Some("plugin-sess".into());
        ev1.plugin_request_headers = json!({"x-claude-code-session-id": "header-sess"});
        ev1.request_body = br#"{"metadata":{"session_id":"body-sess"}}"#.to_vec();
        let (trace1, _, _, _) = build_trace(ev1, &plugins).unwrap();
        assert_eq!(
            trace1.session_key.as_deref(),
            Some(
                scoped_session_key(
                    "https://llm.example/v1/messages",
                    None,
                    Some("plugin-sess"),
                    trace1.id
                )
                .as_str()
            )
        );
        assert!(!trace1.tags.iter().any(|t| t == "session_unlinked"));

        // 2. Header wins over body hint.
        let mut ev2 = TraceEvent::base(Uuid::new_v4(), Utc::now());
        ev2.upstream_url = "https://llm.example/v1/responses".into();
        ev2.plugin_request_headers = json!({"session_id": "header-sess"});
        ev2.request_body = br#"{"prompt_cache_key":"body-sess"}"#.to_vec();
        let (trace2, _, _, _) = build_trace(ev2, &plugins).unwrap();
        assert_eq!(
            trace2.session_key.as_deref(),
            Some(
                scoped_session_key(
                    "https://llm.example/v1/responses",
                    None,
                    Some("header-sess"),
                    trace2.id
                )
                .as_str()
            )
        );
        assert!(!trace2.tags.iter().any(|t| t == "session_unlinked"));

        // 3. WebSocket events only populate request_headers (not plugin_request_headers).
        let mut ev3 = TraceEvent::base(Uuid::new_v4(), Utc::now());
        ev3.upstream_url = "wss://llm.example/v1/responses".into();
        ev3.request_kind = Some(RequestKind::WebSocket);
        ev3.request_headers = json!({"session-id": "codex-ws-1", "thread-id": "codex-thread-1"});
        let (trace3, _, _, _) = build_trace(ev3, &plugins).unwrap();
        assert_eq!(
            trace3.session_key.as_deref(),
            Some(
                scoped_session_key(
                    "wss://llm.example/v1/responses",
                    None,
                    Some("codex-ws-1"),
                    trace3.id
                )
                .as_str()
            )
        );
        assert!(!trace3.tags.iter().any(|t| t == "session_unlinked"));
    }
}
