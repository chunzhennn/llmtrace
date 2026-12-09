//! Stateless Merkle prefix-chain and causal-anchor session stitching.
//!
//! Computes 128-bit rolling prefix hashes over normalized non-system messages,
//! plus causal anchors (`tool_call_id` / `tool_use_id` and OpenAI Responses
//! `previous_response_id` / `response.id`), to stitch multi-turn stateless API
//! requests into a single session and compute exact delta `session_messages`
//! offsets.
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::parsers::{self, ResponseDetails};
use crate::types::RequestKind;

pub const STATE_KIND_INPUT_PREFIX: i16 = 1;
pub const STATE_KIND_OUTPUT_PREFIX: i16 = 2;
pub const STATE_KIND_CAUSAL_ANCHOR: i16 = 3;

pub const SESSION_INFERRED_TAG: &str = "session_inferred";
pub const SESSION_UNLINKED_TAG: &str = "session_unlinked";

/// Sessions stay eligible for stateless stitching for 24 hours since last turn.
pub const ACTIVE_IDLE_WINDOW_SECS: i64 = 24 * 60 * 60;
/// Single-turn (`turn_depth == 1`) input-prefix merges are restricted to error retries
/// within 120 seconds so common greetings ("Hello") never merge unrelated conversations.
pub const ERROR_RETRY_WINDOW_SECS: i64 = 120;

const L1_SHARD_COUNT: usize = 16;
const L1_MAX_ENTRIES_PER_SHARD: usize = 4096;
const SCOPE_LOCK_COUNT: usize = 64;
const MAX_LOOKUP_PREFIXES: usize = 512;
const MAX_CAUSAL_ANCHORS: usize = 64;

const PREFIX_DOMAIN: &[u8] = b"llmtrace:prefix:v1\0";
const TOOL_ANCHOR_DOMAIN: &[u8] = b"llmtrace:anchor:tool_call:v1\0";
const RESPONSE_ANCHOR_DOMAIN: &[u8] = b"llmtrace:anchor:response_id:v1\0";

pub type Hash128 = [u8; 16];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupCandidate {
    pub state_hash: Hash128,
    pub state_kind: i16,
    /// 1-based normalized message depth for prefix candidates; 0 for causal anchors.
    pub depth: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    pub state_hash: Hash128,
    pub turn_depth: i32,
    pub state_kind: i16,
}

#[derive(Debug, Clone)]
pub struct StitchFingerprint {
    pub lookup_keys: Vec<LookupCandidate>,
    pub index_entries: Vec<IndexEntry>,
    pub request_turn_depth: usize,
    /// `prefix_to_raw_count[d - 1]` is the number of raw `ParsedMessage` items from
    /// `parsers::collect_request_messages` covered by normalized prefix depth `d`.
    pub prefix_to_raw_count: Vec<usize>,
}

impl StitchFingerprint {
    pub fn raw_count_for_depth(&self, depth: usize, max_request_messages: usize) -> usize {
        if depth == 0 {
            return 0;
        }
        self.prefix_to_raw_count
            .get(depth.saturating_sub(1))
            .copied()
            .unwrap_or(0)
            .min(max_request_messages)
    }
}

#[derive(Debug, Clone)]
pub struct StitchHit {
    pub state_hash: Hash128,
    pub session_id: Uuid,
    pub session_key: String,
    pub turn_depth: i32,
    pub state_kind: i16,
    pub had_error: bool,
    pub last_seen: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StitchResolution {
    pub session_id: Uuid,
    pub session_key: String,
    pub matched_raw_count: usize,
}

#[derive(Debug, Clone)]
pub struct StitchIndexWrite {
    pub scope_hash: Hash128,
    pub entries: Vec<IndexEntry>,
    pub had_error: bool,
    pub last_seen: DateTime<Utc>,
}

/// Computes a 128-bit scope hash binding `(upstream_origin, credential_scope)`.
/// Mirrors `trace::scoped_session_key` isolation so two different accounts or
/// upstreams can never stitch across scope boundaries.
pub fn compute_scope_hash(upstream_url: &str, credential_scope: Option<&str>) -> Hash128 {
    let origin = url::Url::parse(upstream_url)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_default();
    let payload = serde_json::to_vec(&(origin, credential_scope)).unwrap_or_default();
    sha256_128(&[&payload])
}

/// Maps a scope hash deterministically to a worker shard index in `0..worker_count`.
pub fn scope_shard(scope_hash: &Hash128, worker_count: usize) -> usize {
    let count = worker_count.max(1);
    let prefix = u64::from_be_bytes(scope_hash[..8].try_into().unwrap());
    (prefix as usize) % count
}

/// Extracts Merkle prefix-chain hashes and causal anchors from a captured LLM turn.
pub fn extract_stitch_fingerprint(
    request_kind: RequestKind,
    request_body: &[u8],
    response_body: &[u8],
    response_details: &ResponseDetails,
) -> Option<StitchFingerprint> {
    if !matches!(
        request_kind,
        RequestKind::OpenAiChatCompletions
            | RequestKind::OpenAiResponses
            | RequestKind::AnthropicMessages
    ) {
        return None;
    }

    let request_json = serde_json::from_slice::<Value>(request_body).ok()?;
    let response_json = serde_json::from_slice::<Value>(response_body).ok();

    let mut canonical_request = Vec::new();
    let mut prefix_to_raw_count = Vec::new();
    let mut request_anchors: Vec<Hash128> = Vec::new();
    let mut seen_request_anchors: HashSet<Hash128> = HashSet::new();

    if let Some(prev_id) = request_json
        .get("previous_response_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let hash = response_id_anchor(prev_id);
        if seen_request_anchors.insert(hash) {
            request_anchors.push(hash);
        }
    }

    let mut raw_count = usize::from(
        parsers::stringify_content(
            request_json
                .get("system")
                .or_else(|| request_json.get("instructions")),
        )
        .is_some(),
    );

    if let Some(items) = request_json.get("messages").and_then(Value::as_array) {
        let mut seen_non_system = false;
        for item in items {
            let role = item
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user")
                .to_ascii_lowercase();
            let item_raw_count =
                usize::from(parsers::stringify_content(item.get("content")).is_some())
                    + item
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
            raw_count += item_raw_count;

            if !seen_non_system && matches!(role.as_str(), "system" | "developer") {
                continue;
            }
            seen_non_system = true;

            let canonical = normalize_chat_or_anthropic_message(&role, item);
            for (tool_id, _) in &canonical.tool_results {
                if request_anchors.len() < MAX_CAUSAL_ANCHORS {
                    let hash = tool_call_anchor(tool_id);
                    if seen_request_anchors.insert(hash) {
                        request_anchors.push(hash);
                    }
                }
            }
            canonical_request.push(canonical);
            prefix_to_raw_count.push(raw_count);
        }
    } else if request_kind == RequestKind::OpenAiResponses
        && let Some(input) = request_json.get("input")
    {
        collect_responses_canonical_input(
            input,
            &mut raw_count,
            &mut canonical_request,
            &mut prefix_to_raw_count,
            &mut request_anchors,
            &mut seen_request_anchors,
        );
    }

    if canonical_request.is_empty() && request_anchors.is_empty() {
        return None;
    }

    // Build rolling 128-bit Merkle prefix chain P_1 .. P_k.
    let mut prefix_hashes = Vec::with_capacity(canonical_request.len());
    let mut running = [0u8; 16];
    for message in &canonical_request {
        running = next_prefix_hash(&running, message);
        prefix_hashes.push(running);
    }

    let request_turn_depth = prefix_hashes.len();

    // Build lookup candidates: causal anchors + deepest rolling prefix hashes.
    let mut lookup_keys =
        Vec::with_capacity(request_anchors.len() + prefix_hashes.len().min(MAX_LOOKUP_PREFIXES));
    for anchor in request_anchors {
        lookup_keys.push(LookupCandidate {
            state_hash: anchor,
            state_kind: STATE_KIND_CAUSAL_ANCHOR,
            depth: 0,
        });
    }
    let start_idx = prefix_hashes.len().saturating_sub(MAX_LOOKUP_PREFIXES);
    for (offset, hash) in prefix_hashes[start_idx..].iter().enumerate() {
        lookup_keys.push(LookupCandidate {
            state_hash: *hash,
            state_kind: STATE_KIND_INPUT_PREFIX,
            depth: start_idx + offset + 1,
        });
    }

    // Build post-turn index entries: P_k (input_prefix), P_after (output_prefix), response anchors.
    let mut index_entries = Vec::new();
    if let Some(&last_input_hash) = prefix_hashes.last()
        && let Ok(depth_i32) = i32::try_from(request_turn_depth)
    {
        index_entries.push(IndexEntry {
            state_hash: last_input_hash,
            turn_depth: depth_i32,
            state_kind: STATE_KIND_INPUT_PREFIX,
        });
    }

    let response_msg = canonical_response_message(response_json.as_ref(), response_details);
    let post_depth = if let Some(resp) = response_msg {
        let after_hash = next_prefix_hash(&running, &resp);
        let depth = request_turn_depth + 1;
        if let Ok(depth_i32) = i32::try_from(depth) {
            index_entries.push(IndexEntry {
                state_hash: after_hash,
                turn_depth: depth_i32,
                state_kind: STATE_KIND_OUTPUT_PREFIX,
            });
        }
        depth
    } else {
        request_turn_depth
    };

    let post_depth_i32 = i32::try_from(post_depth).unwrap_or(i32::MAX);
    let mut anchor_count = 0usize;
    if let Some(resp_id) = response_details
        .response_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        index_entries.push(IndexEntry {
            state_hash: response_id_anchor(resp_id),
            turn_depth: post_depth_i32,
            state_kind: STATE_KIND_CAUSAL_ANCHOR,
        });
        anchor_count += 1;
    }
    for tool in &response_details.tool_calls {
        if anchor_count >= MAX_CAUSAL_ANCHORS {
            break;
        }
        let id = tool.id.trim();
        if !id.is_empty() {
            index_entries.push(IndexEntry {
                state_hash: tool_call_anchor(id),
                turn_depth: post_depth_i32,
                state_kind: STATE_KIND_CAUSAL_ANCHOR,
            });
            anchor_count += 1;
        }
    }

    let index_entries = deduplicate_index_entries(index_entries);

    Some(StitchFingerprint {
        lookup_keys,
        index_entries,
        request_turn_depth,
        prefix_to_raw_count,
    })
}

/// Evaluates hits against the active-window and single-turn false-positive guard,
/// returning the best matching session and its deepest overlapping prefix depth.
pub fn select_best_match(
    fingerprint: &StitchFingerprint,
    hits: &[StitchHit],
    now: DateTime<Utc>,
    max_request_messages: usize,
) -> Option<StitchResolution> {
    let hit_map: HashMap<Hash128, &StitchHit> =
        hits.iter().map(|hit| (hit.state_hash, hit)).collect();

    type MatchRank = (u8, i32, DateTime<Utc>);
    // Rank: (priority_tier, turn_depth, last_seen)
    // Tier 3: causal anchor
    // Tier 2: output_prefix
    // Tier 1: input_prefix (depth >= 2 or recent error retry at depth == 1)
    let mut best: Option<(MatchRank, &StitchHit)> = None;

    for candidate in &fingerprint.lookup_keys {
        let Some(hit) = hit_map.get(&candidate.state_hash).copied() else {
            continue;
        };
        if !hit_is_valid(hit, now) {
            continue;
        }
        let tier = match hit.state_kind {
            STATE_KIND_CAUSAL_ANCHOR => 3,
            STATE_KIND_OUTPUT_PREFIX => 2,
            STATE_KIND_INPUT_PREFIX => 1,
            _ => continue,
        };
        let rank = (tier, hit.turn_depth, hit.last_seen);
        if best.as_ref().is_none_or(|(best_rank, _)| rank > *best_rank) {
            best = Some((rank, hit));
        }
    }

    let (_, winner) = best?;
    let matched_depth =
        deepest_matching_prefix_depth(fingerprint, &hit_map, winner.session_id, now);
    let matched_raw_count = fingerprint.raw_count_for_depth(matched_depth, max_request_messages);

    Some(StitchResolution {
        session_id: winner.session_id,
        session_key: winner.session_key.clone(),
        matched_raw_count,
    })
}

/// Computes the deepest overlapping prefix depth within a specific already-known
/// session (used for explicit-hint sessions to compute delta `session_messages`).
pub fn deepest_prefix_raw_count_for_session(
    fingerprint: &StitchFingerprint,
    hits: &[StitchHit],
    session_id: Uuid,
    now: DateTime<Utc>,
    max_request_messages: usize,
) -> usize {
    let hit_map: HashMap<Hash128, &StitchHit> =
        hits.iter().map(|hit| (hit.state_hash, hit)).collect();
    let depth = deepest_matching_prefix_depth(fingerprint, &hit_map, session_id, now);
    fingerprint.raw_count_for_depth(depth, max_request_messages)
}

fn deepest_matching_prefix_depth(
    fingerprint: &StitchFingerprint,
    hit_map: &HashMap<Hash128, &StitchHit>,
    session_id: Uuid,
    now: DateTime<Utc>,
) -> usize {
    let mut deepest = 0usize;
    for candidate in &fingerprint.lookup_keys {
        if candidate.depth == 0 || candidate.depth <= deepest {
            continue;
        }
        let Some(hit) = hit_map.get(&candidate.state_hash).copied() else {
            continue;
        };
        if hit.session_id == session_id && hit_within_idle_window(hit, now) {
            deepest = candidate.depth;
        }
    }
    deepest
}

fn hit_within_idle_window(hit: &StitchHit, now: DateTime<Utc>) -> bool {
    let age_secs = now.signed_duration_since(hit.last_seen).num_seconds();
    (-60..=ACTIVE_IDLE_WINDOW_SECS).contains(&age_secs)
}

fn hit_is_valid(hit: &StitchHit, now: DateTime<Utc>) -> bool {
    if !hit_within_idle_window(hit, now) {
        return false;
    }
    match hit.state_kind {
        STATE_KIND_CAUSAL_ANCHOR | STATE_KIND_OUTPUT_PREFIX => true,
        STATE_KIND_INPUT_PREFIX => {
            if hit.turn_depth >= 2 {
                true
            } else if hit.turn_depth == 1 && hit.had_error {
                let age_secs = now.signed_duration_since(hit.last_seen).num_seconds().abs();
                age_secs <= ERROR_RETRY_WINDOW_SECS
            } else {
                false
            }
        }
        _ => false,
    }
}

/// Deduplicates index entries by `state_hash`, keeping highest-priority / highest-depth
/// so Postgres `INSERT ... ON CONFLICT DO UPDATE` never receives duplicate keys in one batch.
pub fn deduplicate_index_entries(entries: Vec<IndexEntry>) -> Vec<IndexEntry> {
    let mut map: HashMap<Hash128, IndexEntry> = HashMap::with_capacity(entries.len());
    for entry in entries {
        map.entry(entry.state_hash)
            .and_modify(|existing| {
                let new_rank = (entry.state_kind, entry.turn_depth);
                let old_rank = (existing.state_kind, existing.turn_depth);
                if new_rank > old_rank {
                    *existing = entry.clone();
                }
            })
            .or_insert(entry);
    }
    map.into_values().collect()
}

/// Sharded L1 bounded LRU cache + per-scope async locks + L2 Postgres index backing
/// real-time session stitching across pipeline workers.
pub struct SessionStitcher {
    shards: Vec<Mutex<L1Shard>>,
    scope_locks: Vec<Arc<AsyncMutex<()>>>,
}

#[derive(Default)]
struct L1Shard {
    entries: HashMap<(Hash128, Hash128), StitchHit>,
    order: VecDeque<(Hash128, Hash128)>,
}

impl L1Shard {
    fn get(&self, key: &(Hash128, Hash128)) -> Option<StitchHit> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: (Hash128, Hash128), value: StitchHit) {
        let existed = self.entries.insert(key, value).is_some();
        if !existed {
            self.order.push_back(key);
            while self.entries.len() > L1_MAX_ENTRIES_PER_SHARD {
                if let Some(oldest) = self.order.pop_front() {
                    self.entries.remove(&oldest);
                } else {
                    break;
                }
            }
        }
    }
}

impl Default for SessionStitcher {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionStitcher {
    pub fn new() -> Self {
        let shards = (0..L1_SHARD_COUNT)
            .map(|_| Mutex::new(L1Shard::default()))
            .collect();
        let scope_locks = (0..SCOPE_LOCK_COUNT)
            .map(|_| Arc::new(AsyncMutex::new(())))
            .collect();
        Self {
            shards,
            scope_locks,
        }
    }

    /// Acquires a per-scope async guard so concurrent durable replay workers
    /// never race on Turn N and Turn N+1 of the same account.
    pub async fn lock_scope(&self, scope_hash: &Hash128) -> tokio::sync::OwnedMutexGuard<()> {
        let idx = scope_shard(scope_hash, self.scope_locks.len());
        self.scope_locks[idx].clone().lock_owned().await
    }

    fn shard_for(&self, scope_hash: &Hash128) -> &Mutex<L1Shard> {
        &self.shards[scope_shard(scope_hash, self.shards.len())]
    }

    /// Looks up all candidates in L1 first; queries Postgres L2 only when L1
    /// does not already hold an optimal hit.
    pub async fn lookup_hits(
        &self,
        pool: &PgPool,
        scope_hash: &Hash128,
        fingerprint: &StitchFingerprint,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Vec<StitchHit>> {
        if fingerprint.lookup_keys.is_empty() {
            return Ok(Vec::new());
        }

        let mut hits: Vec<StitchHit> = Vec::new();
        let mut l1_has_optimal = false;
        let mut l1_seen: HashSet<Hash128> = HashSet::new();

        {
            let guard = self
                .shard_for(scope_hash)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for candidate in &fingerprint.lookup_keys {
                if let Some(hit) = guard.get(&(*scope_hash, candidate.state_hash))
                    && l1_seen.insert(hit.state_hash)
                {
                    if hit_is_valid(&hit, now)
                        && (hit.state_kind == STATE_KIND_CAUSAL_ANCHOR
                            || (hit.state_kind == STATE_KIND_OUTPUT_PREFIX
                                && candidate.depth
                                    >= fingerprint.request_turn_depth.saturating_sub(1)))
                    {
                        l1_has_optimal = true;
                    }
                    hits.push(hit);
                }
            }
        }

        if l1_has_optimal {
            return Ok(hits);
        }

        let hashes: Vec<&[u8]> = fingerprint
            .lookup_keys
            .iter()
            .map(|c| c.state_hash.as_slice())
            .collect();
        let cutoff = now - ChronoDuration::seconds(ACTIVE_IDLE_WINDOW_SECS);
        let rows = sqlx::query(
            r#"
            SELECT p.state_hash, p.session_id, s.session_key,
                   p.turn_depth, p.state_kind, p.had_error, p.last_seen
            FROM session_prefix_index p
            JOIN trace_sessions s ON s.id = p.session_id
            WHERE p.scope_hash = $1
              AND p.state_hash = ANY($2::bytea[])
              AND p.last_seen >= $3
            "#,
        )
        .bind(scope_hash.as_slice())
        .bind(&hashes)
        .bind(cutoff)
        .fetch_all(pool)
        .await?;

        let mut l2_hits = Vec::with_capacity(rows.len());
        for row in rows {
            let state_bytes: Vec<u8> = row.try_get("state_hash")?;
            let Ok(state_hash): Result<Hash128, _> = state_bytes.try_into() else {
                continue;
            };
            let hit = StitchHit {
                state_hash,
                session_id: row.try_get("session_id")?,
                session_key: row.try_get("session_key")?,
                turn_depth: row.try_get("turn_depth")?,
                state_kind: row.try_get("state_kind")?,
                had_error: row.try_get("had_error")?,
                last_seen: row.try_get("last_seen")?,
            };
            l2_hits.push(hit);
        }

        if !l2_hits.is_empty() {
            let mut guard = self
                .shard_for(scope_hash)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for hit in &l2_hits {
                guard.insert((*scope_hash, hit.state_hash), hit.clone());
            }
            for hit in l2_hits {
                if l1_seen.insert(hit.state_hash) {
                    hits.push(hit);
                }
            }
        }

        Ok(hits)
    }

    /// Populates L1 cache after a trace transaction has committed.
    pub fn record_committed(&self, write: &StitchIndexWrite, session_id: Uuid, session_key: &str) {
        let mut guard = self
            .shard_for(&write.scope_hash)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for entry in &write.entries {
            guard.insert(
                (write.scope_hash, entry.state_hash),
                StitchHit {
                    state_hash: entry.state_hash,
                    session_id,
                    session_key: session_key.to_string(),
                    turn_depth: entry.turn_depth,
                    state_kind: entry.state_kind,
                    had_error: write.had_error,
                    last_seen: write.last_seen,
                },
            );
        }
    }
}

/// Persists post-turn prefix/anchor entries inside the active trace transaction.
pub async fn upsert_index_entries(
    tx: &mut Transaction<'_, Postgres>,
    write: &StitchIndexWrite,
    session_id: Uuid,
    trace_id: Uuid,
) -> anyhow::Result<()> {
    if write.entries.is_empty() {
        return Ok(());
    }
    let state_hashes: Vec<&[u8]> = write
        .entries
        .iter()
        .map(|entry| entry.state_hash.as_slice())
        .collect();
    let turn_depths: Vec<i32> = write.entries.iter().map(|entry| entry.turn_depth).collect();
    let state_kinds: Vec<i16> = write.entries.iter().map(|entry| entry.state_kind).collect();

    sqlx::query(
        r#"
        INSERT INTO session_prefix_index (
            scope_hash, state_hash, session_id, trace_id, turn_depth, state_kind, had_error, last_seen
        )
        SELECT $1, e.state_hash, $2, $3, e.turn_depth, e.state_kind, $4, $5
        FROM UNNEST($6::bytea[], $7::int4[], $8::int2[]) AS e(state_hash, turn_depth, state_kind)
        ON CONFLICT (scope_hash, state_hash) DO UPDATE
        SET session_id = EXCLUDED.session_id,
            trace_id = EXCLUDED.trace_id,
            turn_depth = EXCLUDED.turn_depth,
            state_kind = EXCLUDED.state_kind,
            had_error = EXCLUDED.had_error,
            last_seen = GREATEST(session_prefix_index.last_seen, EXCLUDED.last_seen)
        "#,
    )
    .bind(write.scope_hash.as_slice())
    .bind(session_id)
    .bind(trace_id)
    .bind(write.had_error)
    .bind(write.last_seen)
    .bind(&state_hashes)
    .bind(&turn_depths)
    .bind(&state_kinds)
    .execute(&mut **tx)
    .await?;

    Ok(())
}

// --- Internal normalization & hashing helpers ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CanonicalMessage {
    role: String,
    text: String,
    tool_calls: Vec<(String, String, String)>,
    tool_results: Vec<(String, String)>,
}

fn normalize_chat_or_anthropic_message(role: &str, item: &Value) -> CanonicalMessage {
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut tool_results = Vec::new();

    if let Some(content) = item.get("content") {
        extract_normalized_content(content, &mut text_parts, &mut tool_calls, &mut tool_results);
    }

    // OpenAI Chat Completions `tool_calls` array on assistant messages.
    if let Some(calls) = item.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let id = call
                .get("id")
                .or_else(|| call.get("call_id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            let func = call.get("function").unwrap_or(call);
            let name = func
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            let args = func
                .get("arguments")
                .and_then(Value::as_str)
                .map(canonicalize_arguments)
                .unwrap_or_default();
            tool_calls.push((id, name, args));
        }
    }

    // OpenAI Chat Completions `role: "tool"` with `tool_call_id`.
    if let Some(tool_call_id) = item
        .get("tool_call_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let content_text = text_parts.join("\n");
        text_parts.clear();
        tool_results.push((tool_call_id.to_string(), content_text));
    }

    CanonicalMessage {
        role: role.to_string(),
        text: text_parts.join("\n"),
        tool_calls,
        tool_results,
    }
}

fn extract_normalized_content(
    content: &Value,
    text_parts: &mut Vec<String>,
    tool_calls: &mut Vec<(String, String, String)>,
    tool_results: &mut Vec<(String, String)>,
) {
    match content {
        Value::String(s) => {
            if !s.is_empty() {
                text_parts.push(s.clone());
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                match block {
                    Value::String(s) => {
                        if !s.is_empty() {
                            text_parts.push(s.clone());
                        }
                    }
                    Value::Object(map) => {
                        let block_type = map.get("type").and_then(Value::as_str).unwrap_or("");
                        // Ignore volatile/thinking/reasoning blocks and volatile fields like
                        // `cache_control`, `status`, `annotations`, `refusal`, `signature`.
                        if matches!(
                            block_type,
                            "thinking" | "redacted_thinking" | "reasoning" | "reasoning_content"
                        ) {
                            continue;
                        }
                        match block_type {
                            "tool_use" | "server_tool_use" => {
                                let id = map
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .trim()
                                    .to_string();
                                let name = map
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .trim()
                                    .to_string();
                                let args = map
                                    .get("input")
                                    .map(canonical_json_string)
                                    .unwrap_or_default();
                                tool_calls.push((id, name, args));
                            }
                            "tool_result" => {
                                let id = map
                                    .get("tool_use_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .trim()
                                    .to_string();
                                let mut nested_text = Vec::new();
                                let mut nested_calls = Vec::new();
                                let mut nested_results = Vec::new();
                                if let Some(inner) = map.get("content") {
                                    extract_normalized_content(
                                        inner,
                                        &mut nested_text,
                                        &mut nested_calls,
                                        &mut nested_results,
                                    );
                                }
                                tool_results.push((id, nested_text.join("\n")));
                            }
                            "image_url" | "input_image" | "image" => {
                                let marker = block
                                    .pointer("/image_url/url")
                                    .or_else(|| map.get("image_url"))
                                    .or_else(|| block.pointer("/source/data"))
                                    .and_then(Value::as_str)
                                    .map(|data| hex::encode(sha256_128(&[data.as_bytes()])))
                                    .unwrap_or_else(|| "image".to_string());
                                text_parts.push(format!("[image:{marker}]"));
                            }
                            _ => {
                                if let Some(t) = map.get("text").and_then(Value::as_str)
                                    && !t.is_empty()
                                {
                                    text_parts.push(t.to_string());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn collect_responses_canonical_input(
    input: &Value,
    raw_count: &mut usize,
    canonical_request: &mut Vec<CanonicalMessage>,
    prefix_to_raw_count: &mut Vec<usize>,
    request_anchors: &mut Vec<Hash128>,
    seen_request_anchors: &mut HashSet<Hash128>,
) {
    let items: Vec<&Value> = match input {
        Value::Array(items) => items.iter().collect(),
        Value::String(_) | Value::Object(_) => vec![input],
        _ => return,
    };
    let mut seen_non_system = false;

    for item in items {
        match item {
            Value::String(s) => {
                *raw_count += 1;
                seen_non_system = true;
                canonical_request.push(CanonicalMessage {
                    role: "user".to_string(),
                    text: s.clone(),
                    ..Default::default()
                });
                prefix_to_raw_count.push(*raw_count);
            }
            Value::Object(map) => {
                let item_type = map.get("type").and_then(Value::as_str).unwrap_or("");
                if item_type == "reasoning" {
                    // Responses API reasoning items are volatile and not emitted as messages.
                    continue;
                }
                if item_type == "function_call" {
                    *raw_count += 1;
                    seen_non_system = true;
                    let id = map
                        .get("call_id")
                        .or_else(|| map.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let name = map
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let args = map
                        .get("arguments")
                        .and_then(Value::as_str)
                        .map(canonicalize_arguments)
                        .unwrap_or_default();
                    if let Some(last) = canonical_request.last_mut()
                        && last.role == "assistant"
                    {
                        last.tool_calls.push((id, name, args));
                        if let Some(last_raw) = prefix_to_raw_count.last_mut() {
                            *last_raw = *raw_count;
                        }
                    } else {
                        canonical_request.push(CanonicalMessage {
                            role: "assistant".to_string(),
                            tool_calls: vec![(id, name, args)],
                            ..Default::default()
                        });
                        prefix_to_raw_count.push(*raw_count);
                    }
                    continue;
                }
                if item_type == "function_call_output" {
                    *raw_count += 1;
                    seen_non_system = true;
                    let call_id = map
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if !call_id.is_empty() && request_anchors.len() < MAX_CAUSAL_ANCHORS {
                        let hash = tool_call_anchor(&call_id);
                        if seen_request_anchors.insert(hash) {
                            request_anchors.push(hash);
                        }
                    }
                    let output = map
                        .get("output")
                        .map(|val| match val {
                            Value::String(s) => s.clone(),
                            other => canonical_json_string(other),
                        })
                        .unwrap_or_default();
                    canonical_request.push(CanonicalMessage {
                        role: "tool".to_string(),
                        tool_results: vec![(call_id, output)],
                        ..Default::default()
                    });
                    prefix_to_raw_count.push(*raw_count);
                    continue;
                }

                // Regular message item in Responses `input`.
                let emitted_raw = parsers::stringify_content(item.get("content"))
                    .is_some_and(|c| !c.is_empty())
                    || item.get("text").and_then(Value::as_str).is_some();
                if emitted_raw {
                    *raw_count += 1;
                }
                let role = map
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("user")
                    .to_ascii_lowercase();
                if !seen_non_system && matches!(role.as_str(), "system" | "developer") {
                    continue;
                }
                seen_non_system = true;
                let mut msg = normalize_chat_or_anthropic_message(&role, item);
                if msg.text.is_empty()
                    && let Some(t) = map.get("text").and_then(Value::as_str)
                {
                    msg.text = t.to_string();
                }
                canonical_request.push(msg);
                prefix_to_raw_count.push(*raw_count);
            }
            _ => {}
        }
    }
}

fn canonical_response_message(
    response_json: Option<&Value>,
    response_details: &ResponseDetails,
) -> Option<CanonicalMessage> {
    let text = if !response_details.text.is_empty() {
        response_details.text.clone()
    } else if let Some(json) = response_json {
        extract_json_response_text(json)
    } else {
        String::new()
    };

    let tool_calls: Vec<(String, String, String)> = response_details
        .tool_calls
        .iter()
        .map(|tc| {
            (
                tc.id.trim().to_string(),
                tc.name.trim().to_string(),
                canonicalize_arguments(&tc.arguments),
            )
        })
        .collect();

    if text.is_empty() && tool_calls.is_empty() {
        return None;
    }

    Some(CanonicalMessage {
        role: "assistant".to_string(),
        text,
        tool_calls,
        tool_results: Vec::new(),
    })
}

fn extract_json_response_text(value: &Value) -> String {
    if let Some(content) = value
        .pointer("/choices/0/message/content")
        .and_then(|v| parsers::stringify_content(Some(v)))
    {
        return content;
    }
    if let Some(content) = value.get("output_text").and_then(Value::as_str) {
        return content.to_string();
    }
    if let Some(items) = value.get("output").and_then(Value::as_array) {
        return items
            .iter()
            .filter_map(|item| item.get("content").and_then(Value::as_array))
            .flatten()
            .filter_map(|part| {
                let kind = part.get("type").and_then(Value::as_str);
                if kind.is_some_and(|k| k != "output_text" && k != "text") {
                    return None;
                }
                part.get("text").and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("");
    }
    if let Some(items) = value.get("content").and_then(Value::as_array) {
        return items
            .iter()
            .filter(|item| {
                let kind = item.get("type").and_then(Value::as_str);
                !matches!(kind, Some("thinking" | "redacted_thinking" | "reasoning"))
            })
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("");
    }
    String::new()
}

fn canonicalize_arguments(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => canonical_json_string(&value),
        Err(_) => trimmed.to_string(),
    }
}

fn canonical_json_string(value: &Value) -> String {
    let normalized = sort_json_keys(value);
    serde_json::to_string(&normalized).unwrap_or_default()
}

fn sort_json_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, sort_json_keys(v))).collect();
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

fn next_prefix_hash(prev: &Hash128, message: &CanonicalMessage) -> Hash128 {
    let mut hasher = Sha256::new();
    hasher.update(PREFIX_DOMAIN);
    hasher.update(prev);
    hasher.update(message.role.as_bytes());
    hasher.update([0]);
    hasher.update(message.text.as_bytes());
    hasher.update([0]);
    for (id, name, args) in &message.tool_calls {
        hasher.update(b"tc:");
        hasher.update(id.as_bytes());
        hasher.update([0]);
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update(args.as_bytes());
        hasher.update([0]);
    }
    for (id, result) in &message.tool_results {
        hasher.update(b"tr:");
        hasher.update(id.as_bytes());
        hasher.update([0]);
        hasher.update(result.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    digest[..16].try_into().unwrap()
}

fn tool_call_anchor(tool_call_id: &str) -> Hash128 {
    sha256_128(&[TOOL_ANCHOR_DOMAIN, tool_call_id.as_bytes()])
}

fn response_id_anchor(response_id: &str) -> Hash128 {
    sha256_128(&[RESPONSE_ANCHOR_DOMAIN, response_id.as_bytes()])
}

fn sha256_128(parts: &[&[u8]]) -> Hash128 {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    let digest = hasher.finalize();
    digest[..16].try_into().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsers::parse_trace;

    fn make_hits(
        fp: &StitchFingerprint,
        session_id: Uuid,
        session_key: &str,
        _trace_id: Uuid,
        had_error: bool,
        last_seen: DateTime<Utc>,
    ) -> Vec<StitchHit> {
        fp.index_entries
            .iter()
            .map(|entry| StitchHit {
                state_hash: entry.state_hash,
                session_id,
                session_key: session_key.to_string(),
                turn_depth: entry.turn_depth,
                state_kind: entry.state_kind,
                had_error,
                last_seen,
            })
            .collect()
    }

    #[test]
    fn chat_completions_merkle_prefix_stitches_multi_turn_and_computes_delta() {
        let now = Utc::now();
        let req1 = br#"{"model":"gpt-4o","messages":[{"role":"system","content":"be terse"},{"role":"user","content":"step 1"}]}"#;
        let resp1 = br#"{"choices":[{"message":{"role":"assistant","content":"done 1"}}]}"#;
        let parsed1 = parse_trace("/v1/chat/completions", req1, resp1);
        let fp1 = extract_stitch_fingerprint(parsed1.request_kind, req1, resp1, &parsed1.response)
            .unwrap();

        let s1 = Uuid::new_v4();
        let t1 = Uuid::new_v4();
        let hits1 = make_hits(&fp1, s1, "request:t1", t1, false, now);

        // Turn 2 adds a new user turn and slightly changes the system prompt and volatile fields.
        let req2 = br#"{"model":"gpt-4o","messages":[{"role":"system","content":"be terse (updated timestamp)"},{"role":"user","content":"step 1"},{"role":"assistant","content":"done 1","reasoning_content":"hidden chain of thought","refusal":null},{"role":"user","content":"step 2"}]}"#;
        let resp2 = br#"{"choices":[{"message":{"role":"assistant","content":"done 2"}}]}"#;
        let parsed2 = parse_trace("/v1/chat/completions", req2, resp2);
        let fp2 = extract_stitch_fingerprint(parsed2.request_kind, req2, resp2, &parsed2.response)
            .unwrap();

        let resolution = select_best_match(
            &fp2,
            &hits1,
            now + ChronoDuration::seconds(5),
            parsed2.request_message_count,
        )
        .expect("turn 2 should stitch to turn 1");

        assert_eq!(resolution.session_id, s1);
        assert_eq!(resolution.session_key, "request:t1");
        // Raw request messages in turn 2: [system, user("step 1"), assistant("done 1"), user("step 2")]
        // First 3 raw messages are reused; only user("step 2") + assistant("done 2") are delta.
        assert_eq!(resolution.matched_raw_count, 3);
        let delta = &parsed2.messages[resolution.matched_raw_count..];
        assert_eq!(delta.len(), 2);
        assert_eq!(delta[0].role, "user");
        assert_eq!(delta[0].content, "step 2");
        assert_eq!(delta[1].role, "assistant");
        assert_eq!(delta[1].content, "done 2");
    }

    #[test]
    fn tool_call_streaming_response_matches_subsequent_turn_via_prefix_and_anchor() {
        let now = Utc::now();
        let req1 = br#"{"model":"glm-5","messages":[{"role":"user","content":"list files"}]}"#;
        let resp1 = b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_abc\",\"type\":\"function\",\"function\":{\"name\":\"ls\",\"arguments\":\"{\\\"b\\\":2,\\\"a\\\":1}\"}}]}}]}\n\ndata: [DONE]\n\n";
        let parsed1 = parse_trace("/v1/chat/completions", req1, resp1);
        let fp1 = extract_stitch_fingerprint(parsed1.request_kind, req1, resp1, &parsed1.response)
            .unwrap();

        let s1 = Uuid::new_v4();
        let hits1 = make_hits(&fp1, s1, "request:t1", Uuid::new_v4(), false, now);

        // Turn 2 replays assistant tool call with reordered JSON keys + tool result referencing call_abc.
        let req2 = br#"{"model":"glm-5","messages":[{"role":"user","content":"list files"},{"role":"assistant","content":null,"tool_calls":[{"id":"call_abc","type":"function","function":{"name":"ls","arguments":"{\"a\":1, \"b\":2}"}}]},{"role":"tool","tool_call_id":"call_abc","content":"Cargo.toml"}]}"#;
        let resp2 =
            br#"{"choices":[{"message":{"role":"assistant","content":"Found Cargo.toml"}}]}"#;
        let parsed2 = parse_trace("/v1/chat/completions", req2, resp2);
        let fp2 = extract_stitch_fingerprint(parsed2.request_kind, req2, resp2, &parsed2.response)
            .unwrap();

        let res = select_best_match(
            &fp2,
            &hits1,
            now + ChronoDuration::seconds(2),
            parsed2.request_message_count,
        )
        .expect("turn 2 should match via tool_call_id anchor and canonicalized prefix");
        assert_eq!(res.session_id, s1);
        // Raw request messages: [user, tool_call, tool]; prefix covers [user, tool_call] = 2.
        assert_eq!(res.matched_raw_count, 2);
    }

    #[test]
    fn responses_api_previous_response_id_stitches_without_dropping_new_input() {
        let now = Utc::now();
        let req1 = br#"{"model":"gpt-5","input":"initial question"}"#;
        let resp1 = br#"{"id":"resp_001","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"initial answer"}]}]}"#;
        let parsed1 = parse_trace("/v1/responses", req1, resp1);
        assert_eq!(parsed1.response.response_id.as_deref(), Some("resp_001"));
        let fp1 = extract_stitch_fingerprint(parsed1.request_kind, req1, resp1, &parsed1.response)
            .unwrap();

        let s1 = Uuid::new_v4();
        let hits1 = make_hits(&fp1, s1, "request:r1", Uuid::new_v4(), false, now);

        // Turn 2 sends only the new prompt + previous_response_id (server-side history).
        let req2 = br#"{"model":"gpt-5","previous_response_id":"resp_001","input":"follow up"}"#;
        let resp2 = br#"{"id":"resp_002","output_text":"follow up answer"}"#;
        let parsed2 = parse_trace("/v1/responses", req2, resp2);
        let fp2 = extract_stitch_fingerprint(parsed2.request_kind, req2, resp2, &parsed2.response)
            .unwrap();

        let res = select_best_match(
            &fp2,
            &hits1,
            now + ChronoDuration::seconds(10),
            parsed2.request_message_count,
        )
        .expect("turn 2 should stitch via previous_response_id");
        assert_eq!(res.session_id, s1);
        // No input messages were resent, so matched_raw_count must be 0.
        assert_eq!(res.matched_raw_count, 0);
    }

    #[test]
    fn single_turn_input_prefix_false_positive_guard_blocks_unrelated_greetings() {
        let now = Utc::now();
        let req = br#"{"model":"gpt-4o","messages":[{"role":"user","content":"Hello"}]}"#;
        let resp_ok = br#"{"choices":[{"message":{"role":"assistant","content":"Hi!"}}]}"#;
        let parsed_ok = parse_trace("/v1/chat/completions", req, resp_ok);
        let fp1 =
            extract_stitch_fingerprint(parsed_ok.request_kind, req, resp_ok, &parsed_ok.response)
                .unwrap();

        let s1 = Uuid::new_v4();
        // Successful Turn 1: another fresh "Hello" must NOT merge.
        let hits_ok = make_hits(&fp1, s1, "request:ok", Uuid::new_v4(), false, now);
        assert!(
            select_best_match(
                &fp1,
                &hits_ok,
                now + ChronoDuration::seconds(10),
                parsed_ok.request_message_count
            )
            .is_none(),
            "identical depth-1 greeting after success must not merge"
        );

        // Failed Turn 1 retried within 120s SHOULD merge.
        let hits_err = make_hits(&fp1, s1, "request:err", Uuid::new_v4(), true, now);
        let retry = select_best_match(
            &fp1,
            &hits_err,
            now + ChronoDuration::seconds(30),
            parsed_ok.request_message_count,
        );
        assert!(retry.is_some(), "error retry within 120s should merge");

        // Failed Turn 1 retried after 121s must NOT merge.
        let late_retry = select_best_match(
            &fp1,
            &hits_err,
            now + ChronoDuration::seconds(121),
            parsed_ok.request_message_count,
        );
        assert!(
            late_retry.is_none(),
            "error retry after 120s must not merge"
        );
    }

    #[test]
    fn idle_window_expires_after_24_hours() {
        let now = Utc::now();
        let req1 = br#"{"model":"gpt-4o","messages":[{"role":"user","content":"q1"}]}"#;
        let resp1 = br#"{"choices":[{"message":{"role":"assistant","content":"a1"}}]}"#;
        let p1 = parse_trace("/v1/chat/completions", req1, resp1);
        let fp1 = extract_stitch_fingerprint(p1.request_kind, req1, resp1, &p1.response).unwrap();
        let hits = make_hits(
            &fp1,
            Uuid::new_v4(),
            "request:1",
            Uuid::new_v4(),
            false,
            now,
        );

        let req2 = br#"{"model":"gpt-4o","messages":[{"role":"user","content":"q1"},{"role":"assistant","content":"a1"},{"role":"user","content":"q2"}]}"#;
        let p2 = parse_trace("/v1/chat/completions", req2, b"{}");
        let fp2 = extract_stitch_fingerprint(p2.request_kind, req2, b"{}", &p2.response).unwrap();

        assert!(
            select_best_match(
                &fp2,
                &hits,
                now + ChronoDuration::seconds(ACTIVE_IDLE_WINDOW_SECS + 1),
                p2.request_message_count
            )
            .is_none()
        );
    }

    #[test]
    fn anthropic_cache_control_and_thinking_blocks_do_not_break_prefix_match() {
        let now = Utc::now();
        let req1 = br#"{"model":"claude-sonnet-4","max_tokens":100,"system":"sys","messages":[{"role":"user","content":[{"type":"text","text":"explain rust","cache_control":{"type":"ephemeral"}}]}]}"#;
        let resp1 = br#"{"content":[{"type":"thinking","thinking":"hmm...","signature":"sig1"},{"type":"text","text":"Rust is fast."}]}"#;
        let p1 = parse_trace("/v1/messages", req1, resp1);
        let fp1 = extract_stitch_fingerprint(p1.request_kind, req1, resp1, &p1.response).unwrap();
        let s1 = Uuid::new_v4();
        let hits = make_hits(&fp1, s1, "request:c1", Uuid::new_v4(), false, now);

        let req2 = br#"{"model":"claude-sonnet-4","max_tokens":100,"system":"sys","messages":[{"role":"user","content":"explain rust"},{"role":"assistant","content":[{"type":"text","text":"Rust is fast.","cache_control":{"type":"ephemeral"}}]},{"role":"user","content":"tell me more"}]}"#;
        let p2 = parse_trace("/v1/messages", req2, b"{}");
        let fp2 = extract_stitch_fingerprint(p2.request_kind, req2, b"{}", &p2.response).unwrap();

        let res = select_best_match(
            &fp2,
            &hits,
            now + ChronoDuration::seconds(5),
            p2.request_message_count,
        )
        .expect("anthropic turn 2 should match regardless of cache_control and thinking");
        assert_eq!(res.session_id, s1);
        assert_eq!(res.matched_raw_count, 3);
    }

    #[test]
    fn scope_hash_isolates_credentials_and_upstreams() {
        let a = compute_scope_hash("https://api.example/v1/chat/completions", Some("key-a"));
        let a2 = compute_scope_hash("https://api.example/v1/responses", Some("key-a"));
        let b = compute_scope_hash("https://api.example/v1/chat/completions", Some("key-b"));
        let c = compute_scope_hash("https://other.example/v1/chat/completions", Some("key-a"));
        assert_eq!(a, a2);
        assert_ne!(a, b);
        assert_ne!(a, c);
    }
}
