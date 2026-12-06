//! Request listings, facets and typed request detail reads.
use super::*;

pub(super) const REQUEST_SUMMARY_COLUMNS: &str = "id, started_at, completed_at, method, original_uri, upstream_url, upstream_host, status, error, request_kind, model, api_key_hash, session_id, ttft_ms, duration_ms, bytes_in, bytes_out, request_body_truncated, response_body_truncated, plugin_metadata, tags, ttfb_ms, input_tokens, output_tokens, cached_input_tokens, cache_creation_input_tokens, usage_complete, estimated_cost_microusd, tool_call_count";

/// Single-scan CTE query returning all request facet distributions in one round trip.
pub(super) const REQUEST_FACETS_SINGLE_SCAN_SQL: &str = r#"
WITH windowed AS MATERIALIZED (
    SELECT model, upstream_host, request_kind, status, error
    FROM trace_requests
    WHERE started_at >= $1
)
SELECT jsonb_build_object(
    'models', COALESCE((
        SELECT jsonb_agg(jsonb_build_object('value', value, 'request_count', request_count))
        FROM (
            SELECT model AS value, COUNT(*)::bigint AS request_count
            FROM windowed
            WHERE model IS NOT NULL AND model <> ''
            GROUP BY model
            ORDER BY request_count DESC, value ASC
            LIMIT $2
        ) t
    ), '[]'::jsonb),
    'upstream_hosts', COALESCE((
        SELECT jsonb_agg(jsonb_build_object('value', value, 'request_count', request_count))
        FROM (
            SELECT upstream_host AS value, COUNT(*)::bigint AS request_count
            FROM windowed
            WHERE upstream_host IS NOT NULL AND upstream_host <> ''
            GROUP BY upstream_host
            ORDER BY request_count DESC, value ASC
            LIMIT $2
        ) t
    ), '[]'::jsonb),
    'request_kinds', COALESCE((
        SELECT jsonb_agg(jsonb_build_object('value', value, 'request_count', request_count))
        FROM (
            SELECT request_kind AS value, COUNT(*)::bigint AS request_count
            FROM windowed
            WHERE request_kind IS NOT NULL AND request_kind <> ''
            GROUP BY request_kind
            ORDER BY request_count DESC, value ASC
            LIMIT $2
        ) t
    ), '[]'::jsonb),
    'statuses', COALESCE((
        SELECT jsonb_agg(jsonb_build_object('value', value, 'request_count', request_count))
        FROM (
            SELECT status AS value, COUNT(*)::bigint AS request_count
            FROM windowed
            WHERE status IS NOT NULL
            GROUP BY status
            ORDER BY request_count DESC, value ASC
            LIMIT $2
        ) t
    ), '[]'::jsonb),
    'status_classes', COALESCE((
        SELECT jsonb_agg(jsonb_build_object('value', value, 'request_count', request_count))
        FROM (
            SELECT CASE
                       WHEN status IS NULL THEN 'no_status'
                       WHEN status BETWEEN 100 AND 199 THEN '1xx'
                       WHEN status BETWEEN 200 AND 299 THEN '2xx'
                       WHEN status BETWEEN 300 AND 399 THEN '3xx'
                       WHEN status BETWEEN 400 AND 499 THEN '4xx'
                       WHEN status BETWEEN 500 AND 599 THEN '5xx'
                       ELSE 'other'
                   END AS value,
                   COUNT(*)::bigint AS request_count
            FROM windowed
            GROUP BY 1
            ORDER BY request_count DESC, value ASC
            LIMIT $2
        ) t
    ), '[]'::jsonb),
    'error_states', COALESCE((
        SELECT jsonb_agg(jsonb_build_object('value', value, 'request_count', request_count))
        FROM (
            SELECT (error IS NOT NULL OR COALESCE(status >= 400, false)) AS value,
                   COUNT(*)::bigint AS request_count
            FROM windowed
            GROUP BY 1
            ORDER BY value DESC
        ) t
    ), '[]'::jsonb)
)
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestCursor {
    pub started_at: DateTime<Utc>,
    pub id: Uuid,
}

impl RequestCursor {
    pub fn encode(&self) -> String {
        format!("{}|{}", self.started_at.to_rfc3339(), self.id)
    }

    pub fn decode(raw: &str) -> Result<Self, String> {
        let Some((ts, id)) = raw.split_once('|') else {
            return Err("invalid cursor format".to_string());
        };
        let started_at = DateTime::parse_from_rfc3339(ts)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|_| "invalid cursor timestamp".to_string())?;
        let id = Uuid::parse_str(id).map_err(|_| "invalid cursor id".to_string())?;
        Ok(Self { started_at, id })
    }
}

#[derive(Debug, Clone, Default)]
pub struct RequestListFilters {
    pub q: Option<String>,
    pub status: Option<i32>,
    pub status_class: Option<String>,
    pub has_error: Option<bool>,
    pub upstream_host: Option<String>,
    pub model: Option<String>,
    pub request_kind: Option<String>,
    pub session_id: Option<Uuid>,
    pub api_key_hash: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub min_duration_ms: Option<i64>,
    pub max_duration_ms: Option<i64>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub cursor: Option<RequestCursor>,
}

pub(crate) fn build_list_requests_query(
    filters: RequestListFilters,
    page: Page,
) -> QueryBuilder<'static, Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new("SELECT ");
    qb.push(REQUEST_SUMMARY_COLUMNS);
    qb.push(" FROM trace_requests");

    let mut has_where = false;
    let push_cond = |qb: &mut QueryBuilder<'static, Postgres>, has_where: &mut bool| {
        if *has_where {
            qb.push(" AND ");
        } else {
            qb.push(" WHERE ");
            *has_where = true;
        }
    };

    if let Some(q) = filters.q.map(|value| escape_like(&value)) {
        let pattern = format!("%{q}%");
        push_cond(&mut qb, &mut has_where);
        qb.push("(");
        for (idx, col) in [
            "original_uri",
            "upstream_url",
            "upstream_host",
            "model",
            "request_kind",
            "session_key",
            "error",
        ]
        .iter()
        .enumerate()
        {
            if idx > 0 {
                qb.push(" OR ");
            }
            qb.push(col);
            qb.push(" ILIKE ");
            qb.push_bind(pattern.clone());
            qb.push(r" ESCAPE '\'");
        }
        qb.push(")");
    }
    if let Some(status) = filters.status {
        push_cond(&mut qb, &mut has_where);
        qb.push("status = ").push_bind(status);
    }
    if let Some(upstream_host) = filters.upstream_host {
        push_cond(&mut qb, &mut has_where);
        qb.push("upstream_host = ").push_bind(upstream_host);
    }
    if let Some(model) = filters.model {
        push_cond(&mut qb, &mut has_where);
        qb.push("model = ").push_bind(model);
    }
    if let Some(request_kind) = filters.request_kind {
        push_cond(&mut qb, &mut has_where);
        qb.push("request_kind = ").push_bind(request_kind);
    }
    if let Some(session_id) = filters.session_id {
        push_cond(&mut qb, &mut has_where);
        qb.push("session_id = ").push_bind(session_id);
    }
    if let Some(api_key_hash) = filters.api_key_hash {
        push_cond(&mut qb, &mut has_where);
        qb.push("api_key_hash = ").push_bind(api_key_hash);
    }
    if let Some(since) = filters.since {
        push_cond(&mut qb, &mut has_where);
        qb.push("started_at >= ").push_bind(since);
    }
    if let Some(until) = filters.until {
        push_cond(&mut qb, &mut has_where);
        qb.push("started_at <= ").push_bind(until);
    }
    if let Some(min_duration_ms) = filters.min_duration_ms {
        push_cond(&mut qb, &mut has_where);
        qb.push("duration_ms >= ").push_bind(min_duration_ms);
    }
    if let Some(max_duration_ms) = filters.max_duration_ms {
        push_cond(&mut qb, &mut has_where);
        qb.push("duration_ms <= ").push_bind(max_duration_ms);
    }
    if let Some(has_error) = filters.has_error {
        push_cond(&mut qb, &mut has_where);
        if has_error {
            qb.push("(error IS NOT NULL OR status >= 400)");
        } else {
            qb.push("(error IS NULL AND (status IS NULL OR status < 400))");
        }
    }
    if let Some(status_class) = filters.status_class.as_deref() {
        push_cond(&mut qb, &mut has_where);
        match status_class {
            "no_status" => qb.push("status IS NULL"),
            "1xx" => qb.push("status BETWEEN 100 AND 199"),
            "2xx" => qb.push("status BETWEEN 200 AND 299"),
            "3xx" => qb.push("status BETWEEN 300 AND 399"),
            "4xx" => qb.push("status BETWEEN 400 AND 499"),
            "5xx" => qb.push("status BETWEEN 500 AND 599"),
            "other" => qb.push("(status IS NOT NULL AND (status < 100 OR status > 599))"),
            _ => qb.push("FALSE"),
        };
    }
    let has_cursor = filters.cursor.is_some();
    if let Some(cursor) = filters.cursor {
        push_cond(&mut qb, &mut has_where);
        qb.push("(started_at, id) < (")
            .push_bind(cursor.started_at)
            .push(", ")
            .push_bind(cursor.id)
            .push(")");
    }

    qb.push(" ORDER BY started_at DESC, id DESC LIMIT ")
        .push_bind(page.fetch_limit());
    if !has_cursor && page.offset > 0 {
        qb.push(" OFFSET ").push_bind(page.offset);
    }
    qb
}

pub async fn list_requests(pool: &PgPool, filters: RequestListFilters) -> anyhow::Result<Value> {
    let page = Page::from_query(filters.limit, filters.offset);
    let mut qb = build_list_requests_query(filters, page);
    let mut tx = begin_api_read_tx(pool).await?;
    let rows = qb
        .build_query_as::<RequestSummary>()
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;

    let has_more = rows.len() > page.limit as usize;
    let items: Vec<_> = rows.into_iter().take(page.limit as usize).collect();
    let next_cursor = if has_more {
        items.last().map(|item| {
            RequestCursor {
                started_at: item.started_at,
                id: item.id,
            }
            .encode()
        })
    } else {
        None
    };
    let mut page_json = serde_json::to_value(page.info(has_more))?;
    if let Some(obj) = page_json.as_object_mut() {
        obj.insert("next_cursor".to_string(), json!(next_cursor));
    }
    Ok(json!({
        "items": items,
        "page": page_json,
    }))
}

pub async fn list_session_requests(
    pool: &PgPool,
    session_id: Uuid,
    limit: Option<i64>,
    offset: Option<i64>,
) -> anyhow::Result<Option<Value>> {
    let page = Page::from_query(limit, offset);
    let mut tx = begin_api_read_tx(pool).await?;
    let session_exists = sqlx::query("SELECT 1 FROM trace_sessions WHERE id = $1")
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
    if !session_exists {
        tx.commit().await?;
        return Ok(None);
    }

    let sql = format!(
        "SELECT {REQUEST_SUMMARY_COLUMNS} FROM trace_requests WHERE session_id = $1 ORDER BY started_at DESC, id DESC LIMIT $2 OFFSET $3"
    );
    let rows = sqlx::query_as::<_, RequestSummary>(&sql)
        .bind(session_id)
        .bind(page.fetch_limit())
        .bind(page.offset)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;

    let has_more = rows.len() > page.limit as usize;
    let items: Vec<_> = rows.into_iter().take(page.limit as usize).collect();

    Ok(Some(json!({
        "session_id": session_id,
        "items": items,
        "page": page.info(has_more),
    })))
}

pub async fn recent_error_requests(
    pool: &PgPool,
    since_hours: Option<i64>,
    limit: Option<i64>,
) -> anyhow::Result<Value> {
    let window = RECENT_ERROR_WINDOW.resolve(since_hours, limit);
    let cutoff = window.cutoff(Utc::now());
    let sql = format!(
        "SELECT {REQUEST_SUMMARY_COLUMNS} FROM trace_requests WHERE started_at >= $1 AND (error IS NOT NULL OR status >= 400) ORDER BY started_at DESC, id DESC LIMIT $2"
    );
    let mut tx = begin_api_read_tx(pool).await?;
    let rows = sqlx::query_as::<_, RequestSummary>(&sql)
        .bind(cutoff)
        .bind(window.fetch_limit())
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;

    let has_more = rows.len() > window.limit as usize;
    let items: Vec<_> = rows.into_iter().take(window.limit as usize).collect();

    Ok(json!({
        "window": window.metadata(cutoff),
        "items": items,
        "page": {
            "limit": window.limit,
            "has_more": has_more,
        },
    }))
}

pub async fn slow_requests(
    pool: &PgPool,
    since_hours: Option<i64>,
    min_duration_ms: Option<i64>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> anyhow::Result<Value> {
    let window = LookbackWindow::from_query(since_hours);
    let page = Page::from_query(limit.or(Some(50)), offset);
    let min_duration_ms = min_duration_ms.unwrap_or(1000).max(0);
    let cutoff = window.cutoff(Utc::now());
    let sql = format!(
        "SELECT {REQUEST_SUMMARY_COLUMNS} FROM trace_requests WHERE started_at >= $1 AND duration_ms >= $2 ORDER BY duration_ms DESC, started_at DESC, id DESC LIMIT $3 OFFSET $4"
    );
    let mut tx = begin_api_read_tx(pool).await?;
    let rows = sqlx::query_as::<_, RequestSummary>(&sql)
        .bind(cutoff)
        .bind(min_duration_ms)
        .bind(page.fetch_limit())
        .bind(page.offset)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;

    let has_more = rows.len() > page.limit as usize;
    let items: Vec<_> = rows.into_iter().take(page.limit as usize).collect();

    Ok(json!({
        "window": {
            "since_hours": window.since_hours,
            "started_at_gte": cutoff,
            "min_duration_ms": min_duration_ms,
        },
        "items": items,
        "page": page.info(has_more),
    }))
}

pub async fn request_facets(
    pool: &PgPool,
    since_hours: Option<i64>,
    limit: Option<i64>,
) -> anyhow::Result<Value> {
    let window = REQUEST_FACET_WINDOW.resolve(since_hours, limit);
    let cutoff = window.cutoff(Utc::now());
    let mut tx = begin_api_read_tx(pool).await?;
    let facets: Value = sqlx::query_scalar(REQUEST_FACETS_SINGLE_SCAN_SQL)
        .bind(cutoff)
        .bind(window.limit)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;

    Ok(json!({
        "window": window.metadata(cutoff),
        "facets": facets,
    }))
}

pub async fn get_request(
    pool: &PgPool,
    id: Uuid,
    archive: &ArchiveConfig,
    include_bodies: bool,
) -> anyhow::Result<Option<Value>> {
    let mut tx = begin_api_snapshot_tx(pool).await?;
    let request = sqlx::query_as::<_, RequestMetadata>(&format!(
        "SELECT {REQUEST_METADATA_COLUMNS} FROM request_traces WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(mut request) = request else {
        return Ok(None);
    };
    let bodies = if include_bodies {
        Some(bodies::load_trace_bodies(&mut tx, archive, &request).await?)
    } else {
        None
    };
    tx.commit().await?;
    let (request_body, response_body, request_body_status, response_body_status) = match bodies {
        Some(bodies) => {
            request.summary.request_body_truncated = bodies.request.truncated;
            request.summary.response_body_truncated = bodies.response.truncated;
            (
                bodies.request.text(),
                bodies.response.text(),
                Some(bodies.request.status),
                Some(bodies.response.status),
            )
        }
        None => (String::new(), String::new(), None, None),
    };
    Ok(Some(serde_json::to_value(RequestDetail {
        request,
        bodies_included: include_bodies,
        request_body,
        response_body,
        request_body_status,
        response_body_status,
    })?))
}

pub async fn get_request_bodies(
    pool: &PgPool,
    id: Uuid,
    archive: &ArchiveConfig,
) -> anyhow::Result<Option<Value>> {
    let mut tx = begin_api_snapshot_tx(pool).await?;
    let request = sqlx::query_as::<_, RequestMetadata>(&format!(
        "SELECT {REQUEST_METADATA_COLUMNS} FROM request_traces WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(request) = request else {
        return Ok(None);
    };
    let bodies = bodies::load_trace_bodies(&mut tx, archive, &request).await?;
    tx.commit().await?;
    Ok(Some(json!({
        "id": id,
        "bodies_included": true,
        "request_body": bodies.request.text(),
        "response_body": bodies.response.text(),
        "request_body_truncated": bodies.request.truncated,
        "response_body_truncated": bodies.response.truncated,
        "request_body_status": bodies.request.status,
        "response_body_status": bodies.response.status,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_requests_query_only_emits_active_predicates_and_expanded_search() {
        let qb = build_list_requests_query(
            RequestListFilters {
                q: Some("claude".to_string()),
                has_error: Some(true),
                ..Default::default()
            },
            Page::from_query(Some(25), Some(0)),
        );
        let sql = qb.sql();
        assert!(sql.contains("original_uri ILIKE"));
        assert!(sql.contains("session_key ILIKE"));
        assert!(sql.contains("error ILIKE"));
        assert!(sql.contains("(error IS NOT NULL OR status >= 400)"));
        assert!(!sql.contains("upstream_host ="));
        assert!(!sql.contains("OFFSET"));
    }

    #[test]
    fn request_cursor_round_trips_and_emits_keyset_predicate() {
        let cursor = RequestCursor {
            started_at: Utc::now(),
            id: Uuid::new_v4(),
        };
        let decoded = RequestCursor::decode(&cursor.encode()).unwrap();
        assert_eq!(decoded.id, cursor.id);
        let qb = build_list_requests_query(
            RequestListFilters {
                cursor: Some(decoded),
                ..Default::default()
            },
            Page::from_query(Some(25), Some(50)),
        );
        let sql = qb.sql();
        assert!(sql.contains("(started_at, id) <"));
        assert!(!sql.contains("OFFSET"));
    }
}
