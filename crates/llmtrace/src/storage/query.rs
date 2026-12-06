//! Allowlisted structured queries and schema discovery.
use super::*;

pub(super) const MAX_STRUCTURED_QUERY_FIELDS: usize = 64;
pub(super) const MAX_STRUCTURED_QUERY_FILTERS: usize = 32;
pub(super) const MAX_STRUCTURED_QUERY_ORDER_BY: usize = 8;
pub(super) const MAX_STRUCTURED_QUERY_GROUP_BY: usize = 8;
pub(super) const MAX_STRUCTURED_QUERY_AGGREGATES: usize = 16;
pub(super) const MAX_STRUCTURED_QUERY_IN_VALUES: usize = 64;
pub(super) const MAX_STRUCTURED_QUERY_FILTER_DEPTH: usize = 8;
pub(super) const MAX_STRUCTURED_QUERY_STRING_VALUE_BYTES: usize = 4 * 1024;
pub(super) const MAX_STRUCTURED_QUERY_JSON_VALUE_BYTES: usize = 16 * 1024;
pub(super) const MAX_AGGREGATE_ALIAS_BYTES: usize = 64;

#[derive(Debug, Clone, Deserialize)]
pub struct StructuredQuery {
    pub dataset: String,
    pub fields: Option<Vec<String>>,
    #[serde(default)]
    pub filters: Vec<QueryFilter>,
    #[serde(default)]
    pub filter_expr: Option<FilterExpr>,
    #[serde(default)]
    pub group_by: Vec<String>,
    #[serde(default)]
    pub aggregates: Vec<QueryAggregate>,
    #[serde(default)]
    pub order_by: Vec<QueryOrder>,
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FilterExpr {
    Condition(QueryFilter),
    And { items: Vec<FilterExpr> },
    Or { items: Vec<FilterExpr> },
    Not { item: Box<FilterExpr> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AggregateFn {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    P95,
}

impl AggregateFn {
    fn as_str(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Sum => "sum",
            Self::Avg => "avg",
            Self::Min => "min",
            Self::Max => "max",
            Self::P95 => "p95",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueryAggregate {
    #[serde(rename = "fn")]
    pub func: AggregateFn,
    pub field: Option<String>,
    pub alias: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum StructuredQueryError {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Execution(#[from] anyhow::Error),
}

impl StructuredQueryError {
    fn invalid(error: impl std::fmt::Display) -> Self {
        Self::Invalid(error.to_string())
    }

    fn execution(error: impl Into<anyhow::Error>) -> Self {
        Self::Execution(error.into())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueryFilter {
    pub field: String,
    pub op: QueryOp,
    pub value: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueryOrder {
    pub field: String,
    #[serde(default)]
    pub direction: SortDirection,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryOp {
    Eq,
    Ne,
    Contains,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    NotIn,
    IsNull,
    IsNotNull,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    Asc,
    #[default]
    Desc,
}

impl SortDirection {
    fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct DatasetSpec {
    name: &'static str,
    relation: &'static str,
    fields: &'static [FieldSpec],
    default_fields: &'static [&'static str],
    default_order: &'static [DefaultOrder],
}

#[derive(Debug, Clone, Copy)]
pub(super) struct FieldSpec {
    name: &'static str,
    filter: Option<FilterKind>,
}

const fn field(name: &'static str, filter: Option<FilterKind>) -> FieldSpec {
    FieldSpec { name, filter }
}

#[derive(Debug, Clone)]
pub(super) enum QueryField {
    Static(&'static FieldSpec),
    PluginMetadataPath { name: String, path: Vec<String> },
}

#[derive(Debug, Clone)]
pub(super) struct ResolvedAggregate {
    pub func: AggregateFn,
    pub field: Option<QueryField>,
    pub alias: String,
}

#[derive(Debug, Clone)]
pub(super) enum OrderTarget {
    Field(QueryField),
    Alias(String),
}

#[derive(Debug, Clone, Copy)]
pub(super) struct DefaultOrder {
    field: &'static str,
    direction: SortDirection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FilterKind {
    Text,
    Int,
    Bool,
    Timestamp,
    Uuid,
    Json,
    JsonPath,
    TextArray,
}

impl FilterKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Int => "int",
            Self::Bool => "bool",
            Self::Timestamp => "timestamp",
            Self::Uuid => "uuid",
            Self::Json => "json",
            Self::JsonPath => "json_path",
            Self::TextArray => "text_array",
        }
    }

    fn operators(self) -> &'static [&'static str] {
        match self {
            Self::Text => &[
                "eq",
                "ne",
                "contains",
                "gt",
                "gte",
                "lt",
                "lte",
                "in",
                "not_in",
                "is_null",
                "is_not_null",
            ],
            Self::Int | Self::Uuid => &[
                "eq",
                "ne",
                "gt",
                "gte",
                "lt",
                "lte",
                "in",
                "not_in",
                "is_null",
                "is_not_null",
            ],
            Self::Timestamp => &[
                "eq",
                "ne",
                "gt",
                "gte",
                "lt",
                "lte",
                "is_null",
                "is_not_null",
            ],
            Self::Bool => &["eq", "ne", "is_null", "is_not_null"],
            Self::Json | Self::JsonPath => &["eq", "ne", "contains", "is_null", "is_not_null"],
            Self::TextArray => &["contains", "is_null", "is_not_null"],
        }
    }
}

impl QueryField {
    fn name(&self) -> &str {
        match self {
            Self::Static(field) => field.name,
            Self::PluginMetadataPath { name, .. } => name,
        }
    }

    fn filter(&self) -> Option<FilterKind> {
        match self {
            Self::Static(field) => field.filter,
            Self::PluginMetadataPath { .. } => Some(FilterKind::JsonPath),
        }
    }

    fn append_sql(&self, builder: &mut QueryBuilder<'_, Postgres>) {
        match self {
            Self::Static(field) => {
                builder.push(field.name);
            }
            Self::PluginMetadataPath { path, .. } => {
                builder.push("(plugin_metadata #> ");
                builder.push_bind(path.clone());
                builder.push(")");
            }
        }
    }
}

impl ResolvedAggregate {
    fn append_sql(&self, builder: &mut QueryBuilder<'_, Postgres>) {
        match self.func {
            AggregateFn::Count => match &self.field {
                None => {
                    builder.push("COUNT(*)::bigint");
                }
                Some(field) => {
                    builder.push("COUNT(");
                    field.append_sql(builder);
                    builder.push(")::bigint");
                }
            },
            AggregateFn::Sum => {
                builder.push("SUM(");
                if let Some(field) = &self.field {
                    field.append_sql(builder);
                }
                builder.push(")::bigint");
            }
            AggregateFn::Avg => {
                builder.push("AVG(");
                if let Some(field) = &self.field {
                    field.append_sql(builder);
                }
                builder.push(")::double precision");
            }
            AggregateFn::Min => {
                builder.push("MIN(");
                if let Some(field) = &self.field {
                    field.append_sql(builder);
                }
                builder.push(")");
            }
            AggregateFn::Max => {
                builder.push("MAX(");
                if let Some(field) = &self.field {
                    field.append_sql(builder);
                }
                builder.push(")");
            }
            AggregateFn::P95 => {
                builder.push("(percentile_cont(0.95) WITHIN GROUP (ORDER BY ");
                if let Some(field) = &self.field {
                    field.append_sql(builder);
                }
                builder.push("))::bigint");
            }
        }
    }
}

pub fn structured_query_schema() -> Value {
    json!({
        "limits": {
            "max_fields": MAX_STRUCTURED_QUERY_FIELDS,
            "max_filters": MAX_STRUCTURED_QUERY_FILTERS,
            "max_order_by": MAX_STRUCTURED_QUERY_ORDER_BY,
            "max_group_by": MAX_STRUCTURED_QUERY_GROUP_BY,
            "max_aggregates": MAX_STRUCTURED_QUERY_AGGREGATES,
            "max_in_values": MAX_STRUCTURED_QUERY_IN_VALUES,
            "max_filter_depth": MAX_STRUCTURED_QUERY_FILTER_DEPTH,
            "max_limit": 500,
            "max_string_value_bytes": MAX_STRUCTURED_QUERY_STRING_VALUE_BYTES,
            "max_json_value_bytes": MAX_STRUCTURED_QUERY_JSON_VALUE_BYTES,
        },
        "sort_directions": ["asc", "desc"],
        "aggregates": {
            "functions": ["count", "sum", "avg", "min", "max", "p95"],
            "supports_group_by": true,
        },
        "supports_filter_expr": true,
        "plugin_metadata": {
            "dataset": "requests",
            "field_prefix": PLUGIN_METADATA_FIELD_PREFIX,
            "filter_kind": FilterKind::JsonPath.as_str(),
            "operators": FilterKind::JsonPath.operators(),
            "max_segments": MAX_PLUGIN_METADATA_PATH_SEGMENTS,
            "max_segment_bytes": MAX_PLUGIN_METADATA_PATH_SEGMENT_LEN,
            "segment_pattern": "[A-Za-z0-9_-]+",
        },
        "datasets": DATASETS
            .iter()
            .map(dataset_schema)
            .collect::<Vec<_>>(),
    })
}

pub(super) fn dataset_schema(dataset: &DatasetSpec) -> Value {
    json!({
        "name": dataset.name,
        "default_fields": dataset.default_fields,
        "default_order": dataset
            .default_order
            .iter()
            .map(default_order_schema)
            .collect::<Vec<_>>(),
        "fields": dataset
            .fields
            .iter()
            .map(field_schema)
            .collect::<Vec<_>>(),
    })
}

pub(super) fn field_schema(field: &FieldSpec) -> Value {
    json!({
        "name": field.name,
        "filter_kind": field.filter.map(|kind| kind.as_str()),
        "operators": field
            .filter
            .map(|kind| kind.operators())
            .unwrap_or_default(),
    })
}

pub(super) fn default_order_schema(order: &DefaultOrder) -> Value {
    json!({
        "field": order.field,
        "direction": order.direction.as_str(),
    })
}

static REQUEST_FIELDS: &[FieldSpec] = &[
    field("ttfb_ms", Some(FilterKind::Int)),
    field("input_tokens", Some(FilterKind::Int)),
    field("output_tokens", Some(FilterKind::Int)),
    field("cached_input_tokens", Some(FilterKind::Int)),
    field("cache_creation_input_tokens", Some(FilterKind::Int)),
    field("estimated_cost_microusd", Some(FilterKind::Int)),
    field("tool_call_count", Some(FilterKind::Int)),
    field("usage_complete", Some(FilterKind::Bool)),
    field("id", Some(FilterKind::Uuid)),
    field("started_at", Some(FilterKind::Timestamp)),
    field("completed_at", Some(FilterKind::Timestamp)),
    field("method", Some(FilterKind::Text)),
    field("original_uri", Some(FilterKind::Text)),
    field("upstream_url", Some(FilterKind::Text)),
    field("upstream_host", Some(FilterKind::Text)),
    field("status", Some(FilterKind::Int)),
    field("error", Some(FilterKind::Text)),
    field("request_kind", Some(FilterKind::Text)),
    field("model", Some(FilterKind::Text)),
    field("api_key_hash", Some(FilterKind::Text)),
    field("session_key", Some(FilterKind::Text)),
    field("session_id", Some(FilterKind::Uuid)),
    field("ttft_ms", Some(FilterKind::Int)),
    field("duration_ms", Some(FilterKind::Int)),
    field("bytes_in", Some(FilterKind::Int)),
    field("bytes_out", Some(FilterKind::Int)),
    field("request_headers", Some(FilterKind::Json)),
    field("response_headers", Some(FilterKind::Json)),
    field("request_body_bytes", Some(FilterKind::Int)),
    field("response_body_bytes", Some(FilterKind::Int)),
    field("request_body_truncated", Some(FilterKind::Bool)),
    field("response_body_truncated", Some(FilterKind::Bool)),
    field("content_type", Some(FilterKind::Text)),
    field("plugin_metadata", Some(FilterKind::Json)),
    field("tags", Some(FilterKind::TextArray)),
];

static SESSION_FIELDS: &[FieldSpec] = &[
    field("id", Some(FilterKind::Uuid)),
    field("session_key", Some(FilterKind::Text)),
    field("first_seen", Some(FilterKind::Timestamp)),
    field("last_seen", Some(FilterKind::Timestamp)),
    field("user_id", Some(FilterKind::Text)),
    field("user_name", Some(FilterKind::Text)),
    field("summary", Some(FilterKind::Json)),
];

static MESSAGE_FIELDS: &[FieldSpec] = &[
    field("id", Some(FilterKind::Int)),
    field("request_id", Some(FilterKind::Uuid)),
    field("session_id", Some(FilterKind::Uuid)),
    field("role", Some(FilterKind::Text)),
    field("content", Some(FilterKind::Text)),
    field("content_truncated", Some(FilterKind::Bool)),
    field("created_at", Some(FilterKind::Timestamp)),
];

static ROLLUP_FIELDS: &[FieldSpec] = &[
    field("bucket", Some(FilterKind::Timestamp)),
    field("last_seen", Some(FilterKind::Timestamp)),
    field("total", Some(FilterKind::Int)),
    field("errors", Some(FilterKind::Int)),
    field("captured_bytes", Some(FilterKind::Int)),
    field("duration_count", Some(FilterKind::Int)),
    field("duration_sum_ms", Some(FilterKind::Int)),
    field("ttft_count", Some(FilterKind::Int)),
    field("ttft_sum_ms", Some(FilterKind::Int)),
];

static DATASETS: &[DatasetSpec] = &[
    DatasetSpec {
        name: "requests",
        relation: "trace_requests",
        fields: REQUEST_FIELDS,
        default_fields: &[
            "id",
            "started_at",
            "method",
            "original_uri",
            "upstream_host",
            "status",
            "request_kind",
            "model",
            "duration_ms",
            "bytes_in",
            "bytes_out",
            "tags",
        ],
        default_order: &[DefaultOrder {
            field: "started_at",
            direction: SortDirection::Desc,
        }],
    },
    DatasetSpec {
        name: "sessions",
        relation: "trace_sessions",
        fields: SESSION_FIELDS,
        default_fields: &[
            "id",
            "session_key",
            "first_seen",
            "last_seen",
            "user_id",
            "user_name",
        ],
        default_order: &[DefaultOrder {
            field: "last_seen",
            direction: SortDirection::Desc,
        }],
    },
    DatasetSpec {
        name: "messages",
        relation: "trace_messages",
        fields: MESSAGE_FIELDS,
        default_fields: &[
            "id",
            "request_id",
            "session_id",
            "role",
            "content",
            "created_at",
        ],
        default_order: &[DefaultOrder {
            field: "created_at",
            direction: SortDirection::Desc,
        }],
    },
    DatasetSpec {
        name: "rollups_minute",
        relation: "trace_rollups_minute",
        fields: ROLLUP_FIELDS,
        default_fields: &[
            "bucket",
            "last_seen",
            "total",
            "errors",
            "captured_bytes",
            "duration_count",
            "duration_sum_ms",
            "ttft_count",
            "ttft_sum_ms",
        ],
        default_order: &[DefaultOrder {
            field: "bucket",
            direction: SortDirection::Desc,
        }],
    },
];

pub(super) struct BuiltStructuredQuery {
    pub(super) dataset: &'static DatasetSpec,
    pub(super) output_fields: Vec<String>,
    pub(super) limit: i64,
    pub(super) builder: QueryBuilder<'static, Postgres>,
}

pub(super) fn build_structured_query_sql(
    request: &StructuredQuery,
) -> Result<BuiltStructuredQuery, StructuredQueryError> {
    let dataset = dataset_spec(&request.dataset).map_err(StructuredQueryError::invalid)?;
    validate_structured_query_filters(&request.filters).map_err(StructuredQueryError::invalid)?;
    let mut filter_count = request.filters.len();
    if let Some(expr) = &request.filter_expr {
        validate_filter_expr(expr, 1, &mut filter_count).map_err(StructuredQueryError::invalid)?;
    }

    let is_aggregate = !request.group_by.is_empty() || !request.aggregates.is_empty();
    let limit = request.limit.unwrap_or(100).clamp(1, 500);

    let mut builder = QueryBuilder::<Postgres>::new("SELECT to_jsonb(q) FROM (SELECT ");
    let output_fields: Vec<String>;
    let order_targets: Vec<(OrderTarget, SortDirection)>;

    if is_aggregate {
        let grouped =
            resolve_group_by(dataset, &request.group_by).map_err(StructuredQueryError::invalid)?;
        let aggregates = resolve_aggregates(dataset, &request.aggregates)
            .map_err(StructuredQueryError::invalid)?;
        if grouped.is_empty() && aggregates.is_empty() {
            return Err(StructuredQueryError::invalid(
                "aggregate query requires at least one group_by field or aggregate",
            ));
        }

        let mut names = Vec::with_capacity(grouped.len() + aggregates.len());
        let mut col_index = 0;
        for field in &grouped {
            if col_index > 0 {
                builder.push(", ");
            }
            field.append_sql(&mut builder);
            builder.push(" AS ");
            append_identifier(&mut builder, field.name());
            names.push(field.name().to_string());
            col_index += 1;
        }
        for agg in &aggregates {
            if names.iter().any(|existing| existing == &agg.alias) {
                return Err(StructuredQueryError::invalid(format!(
                    "duplicate output column {}",
                    agg.alias
                )));
            }
            if col_index > 0 {
                builder.push(", ");
            }
            agg.append_sql(&mut builder);
            builder.push(" AS ");
            append_identifier(&mut builder, &agg.alias);
            names.push(agg.alias.clone());
            col_index += 1;
        }
        if names.len() > MAX_STRUCTURED_QUERY_FIELDS {
            return Err(StructuredQueryError::invalid(format!(
                "fields must contain at most {MAX_STRUCTURED_QUERY_FIELDS} entries"
            )));
        }

        output_fields = names;
        order_targets = resolve_aggregate_order(&grouped, &aggregates, &request.order_by)
            .map_err(StructuredQueryError::invalid)?;

        builder.push(" FROM ").push(dataset.relation);
        append_where_clause(
            &mut builder,
            dataset,
            &request.filters,
            &request.filter_expr,
        )
        .map_err(StructuredQueryError::invalid)?;

        if !grouped.is_empty() {
            builder.push(" GROUP BY ");
            for (index, field) in grouped.iter().enumerate() {
                if index > 0 {
                    builder.push(", ");
                }
                field.append_sql(&mut builder);
            }
        }
    } else {
        let selected = selected_fields(dataset, request.fields.as_deref())
            .map_err(StructuredQueryError::invalid)?;
        let order_by =
            selected_order(dataset, &request.order_by).map_err(StructuredQueryError::invalid)?;
        output_fields = selected.iter().map(|f| f.name().to_string()).collect();
        order_targets = order_by
            .into_iter()
            .map(|(f, d)| (OrderTarget::Field(f), d))
            .collect();

        for (index, field) in selected.iter().enumerate() {
            if index > 0 {
                builder.push(", ");
            }
            field.append_sql(&mut builder);
            builder.push(" AS ");
            append_identifier(&mut builder, field.name());
        }

        builder.push(" FROM ").push(dataset.relation);
        append_where_clause(
            &mut builder,
            dataset,
            &request.filters,
            &request.filter_expr,
        )
        .map_err(StructuredQueryError::invalid)?;
    }

    if !order_targets.is_empty() {
        builder.push(" ORDER BY ");
        for (index, (target, direction)) in order_targets.iter().enumerate() {
            if index > 0 {
                builder.push(", ");
            }
            match target {
                OrderTarget::Field(field) => field.append_sql(&mut builder),
                OrderTarget::Alias(alias) => append_identifier(&mut builder, alias),
            }
            builder.push(match direction {
                SortDirection::Asc => " ASC",
                SortDirection::Desc => " DESC",
            });
        }
    }

    builder.push(" LIMIT ");
    builder.push_bind(limit);
    builder.push(") q");

    Ok(BuiltStructuredQuery {
        dataset,
        output_fields,
        limit,
        builder,
    })
}

fn append_where_clause(
    builder: &mut QueryBuilder<'_, Postgres>,
    dataset: &'static DatasetSpec,
    filters: &[QueryFilter],
    filter_expr: &Option<FilterExpr>,
) -> anyhow::Result<()> {
    if filters.is_empty() && filter_expr.is_none() {
        return Ok(());
    }
    builder.push(" WHERE ");
    let mut emitted = false;
    for filter in filters {
        if emitted {
            builder.push(" AND ");
        }
        append_filter(builder, dataset, filter)?;
        emitted = true;
    }
    if let Some(expr) = filter_expr {
        if emitted {
            builder.push(" AND ");
        }
        append_filter_expr(builder, dataset, expr)?;
    }
    Ok(())
}

pub async fn run_structured_query(
    pool: &PgPool,
    request: StructuredQuery,
) -> Result<Value, StructuredQueryError> {
    let BuiltStructuredQuery {
        dataset,
        output_fields,
        limit,
        mut builder,
    } = build_structured_query_sql(&request)?;

    let mut tx = begin_api_read_tx(pool)
        .await
        .map_err(StructuredQueryError::execution)?;
    let rows: Vec<Value> = builder
        .build_query_scalar()
        .fetch_all(&mut *tx)
        .await
        .map_err(StructuredQueryError::execution)?;
    tx.commit().await.map_err(StructuredQueryError::execution)?;

    Ok(json!({
        "dataset": dataset.name,
        "fields": output_fields,
        "rows": rows,
        "limit": limit,
    }))
}

pub(super) fn dataset_spec(name: &str) -> anyhow::Result<&'static DatasetSpec> {
    DATASETS
        .iter()
        .find(|dataset| dataset.name == name)
        .ok_or_else(|| anyhow::anyhow!("unknown query dataset {name}"))
}

pub(super) fn selected_fields(
    dataset: &'static DatasetSpec,
    requested: Option<&[String]>,
) -> anyhow::Result<Vec<QueryField>> {
    let names: Vec<&str> = match requested {
        Some([]) => anyhow::bail!("fields must not be empty"),
        Some(fields) => {
            if fields.len() > MAX_STRUCTURED_QUERY_FIELDS {
                anyhow::bail!(
                    "fields must contain at most {} entries",
                    MAX_STRUCTURED_QUERY_FIELDS
                );
            }
            fields.iter().map(String::as_str).collect()
        }
        None => dataset.default_fields.to_vec(),
    };

    let mut selected = Vec::with_capacity(names.len());
    for name in names {
        let field = query_field(dataset, name)?;
        if selected
            .iter()
            .any(|selected_field: &QueryField| selected_field.name() == field.name())
        {
            continue;
        }
        selected.push(field);
    }

    if selected.is_empty() {
        anyhow::bail!("at least one field must be selected");
    }
    Ok(selected)
}

pub(super) fn resolve_group_by(
    dataset: &'static DatasetSpec,
    requested: &[String],
) -> anyhow::Result<Vec<QueryField>> {
    if requested.len() > MAX_STRUCTURED_QUERY_GROUP_BY {
        anyhow::bail!(
            "group_by must contain at most {} entries",
            MAX_STRUCTURED_QUERY_GROUP_BY
        );
    }
    let mut fields = Vec::with_capacity(requested.len());
    for name in requested {
        let field = query_field(dataset, name)?;
        if fields
            .iter()
            .any(|existing: &QueryField| existing.name() == field.name())
        {
            continue;
        }
        fields.push(field);
    }
    Ok(fields)
}

pub(super) fn resolve_aggregates(
    dataset: &'static DatasetSpec,
    requested: &[QueryAggregate],
) -> anyhow::Result<Vec<ResolvedAggregate>> {
    if requested.len() > MAX_STRUCTURED_QUERY_AGGREGATES {
        anyhow::bail!(
            "aggregates must contain at most {} entries",
            MAX_STRUCTURED_QUERY_AGGREGATES
        );
    }
    let mut resolved = Vec::with_capacity(requested.len());
    for agg in requested {
        let field = match &agg.field {
            Some(name) if name != "*" => Some(query_field(dataset, name)?),
            _ => None,
        };
        match agg.func {
            AggregateFn::Count => {}
            AggregateFn::Sum | AggregateFn::Avg | AggregateFn::P95 => {
                let Some(f) = &field else {
                    anyhow::bail!("aggregate {} requires a numeric field", agg.func.as_str());
                };
                if f.filter() != Some(FilterKind::Int) {
                    anyhow::bail!(
                        "aggregate {} requires an integer field, got {}",
                        agg.func.as_str(),
                        f.name()
                    );
                }
            }
            AggregateFn::Min | AggregateFn::Max => {
                let Some(f) = &field else {
                    anyhow::bail!("aggregate {} requires a field", agg.func.as_str());
                };
                if !matches!(
                    f.filter(),
                    Some(FilterKind::Int | FilterKind::Timestamp | FilterKind::Text)
                ) {
                    anyhow::bail!(
                        "aggregate {} is not supported for field {}",
                        agg.func.as_str(),
                        f.name()
                    );
                }
            }
        }
        let alias = match &agg.alias {
            Some(alias) => {
                validate_aggregate_alias(alias)?;
                alias.clone()
            }
            None => default_aggregate_alias(agg.func, field.as_ref()),
        };
        resolved.push(ResolvedAggregate {
            func: agg.func,
            field,
            alias,
        });
    }
    Ok(resolved)
}

fn validate_aggregate_alias(alias: &str) -> anyhow::Result<()> {
    if alias.is_empty() || alias.len() > MAX_AGGREGATE_ALIAS_BYTES {
        anyhow::bail!("aggregate alias must be 1..={MAX_AGGREGATE_ALIAS_BYTES} bytes");
    }
    let mut bytes = alias.bytes();
    let first = bytes.next().unwrap_or(b'0');
    if !(first.is_ascii_alphabetic() || first == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        anyhow::bail!(
            "aggregate alias {alias:?} must start with an ASCII letter or '_' and contain only ASCII letters, digits, or '_'"
        );
    }
    Ok(())
}

fn default_aggregate_alias(func: AggregateFn, field: Option<&QueryField>) -> String {
    match field {
        None => func.as_str().to_string(),
        Some(f) => {
            let clean: String = f
                .name()
                .bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() {
                        b as char
                    } else {
                        '_'
                    }
                })
                .collect();
            let combined = format!("{}_{}", func.as_str(), clean);
            crate::util::truncate_utf8_string(&combined, MAX_AGGREGATE_ALIAS_BYTES)
        }
    }
}

fn resolve_aggregate_order(
    grouped: &[QueryField],
    aggregates: &[ResolvedAggregate],
    requested: &[QueryOrder],
) -> anyhow::Result<Vec<(OrderTarget, SortDirection)>> {
    if requested.len() > MAX_STRUCTURED_QUERY_ORDER_BY {
        anyhow::bail!(
            "order_by must contain at most {} entries",
            MAX_STRUCTURED_QUERY_ORDER_BY
        );
    }
    if requested.is_empty() {
        if let Some(first_agg) = aggregates.first() {
            return Ok(vec![(
                OrderTarget::Alias(first_agg.alias.clone()),
                SortDirection::Desc,
            )]);
        }
        if let Some(first_group) = grouped.first() {
            return Ok(vec![(
                OrderTarget::Field(first_group.clone()),
                SortDirection::Asc,
            )]);
        }
        return Ok(Vec::new());
    }
    let mut targets = Vec::with_capacity(requested.len());
    for order in requested {
        if let Some(agg) = aggregates.iter().find(|a| a.alias == order.field) {
            targets.push((OrderTarget::Alias(agg.alias.clone()), order.direction));
        } else if let Some(group) = grouped.iter().find(|g| g.name() == order.field) {
            targets.push((OrderTarget::Field(group.clone()), order.direction));
        } else {
            anyhow::bail!(
                "order_by field {} must be in group_by or match an aggregate alias",
                order.field
            );
        }
    }
    Ok(targets)
}

pub(super) fn selected_order(
    dataset: &'static DatasetSpec,
    requested: &[QueryOrder],
) -> anyhow::Result<Vec<(QueryField, SortDirection)>> {
    if requested.len() > MAX_STRUCTURED_QUERY_ORDER_BY {
        anyhow::bail!(
            "order_by must contain at most {} entries",
            MAX_STRUCTURED_QUERY_ORDER_BY
        );
    }

    if requested.is_empty() {
        return dataset
            .default_order
            .iter()
            .map(|order| Ok((query_field(dataset, order.field)?, order.direction)))
            .collect();
    }

    requested
        .iter()
        .map(|order| Ok((query_field(dataset, &order.field)?, order.direction)))
        .collect()
}

pub(super) fn field_spec(
    dataset: &'static DatasetSpec,
    name: &str,
) -> anyhow::Result<&'static FieldSpec> {
    dataset
        .fields
        .iter()
        .find(|field| field.name == name)
        .ok_or_else(|| anyhow::anyhow!("field {name} is not allowed for dataset {}", dataset.name))
}

pub(super) fn query_field(dataset: &'static DatasetSpec, name: &str) -> anyhow::Result<QueryField> {
    if let Ok(field) = field_spec(dataset, name) {
        return Ok(QueryField::Static(field));
    }

    if dataset.name == "requests"
        && let Some(path) = plugin_metadata_path(name)?
    {
        return Ok(QueryField::PluginMetadataPath {
            name: name.to_string(),
            path,
        });
    }

    anyhow::bail!("field {name} is not allowed for dataset {}", dataset.name)
}

pub(super) fn validate_structured_query_filters(filters: &[QueryFilter]) -> anyhow::Result<()> {
    if filters.len() > MAX_STRUCTURED_QUERY_FILTERS {
        anyhow::bail!(
            "filters must contain at most {} entries",
            MAX_STRUCTURED_QUERY_FILTERS
        );
    }
    Ok(())
}

pub(super) fn validate_filter_expr(
    expr: &FilterExpr,
    depth: usize,
    total_leaves: &mut usize,
) -> anyhow::Result<()> {
    if depth > MAX_STRUCTURED_QUERY_FILTER_DEPTH {
        anyhow::bail!(
            "filter_expr nesting depth must be at most {}",
            MAX_STRUCTURED_QUERY_FILTER_DEPTH
        );
    }
    match expr {
        FilterExpr::Condition(_) => {
            *total_leaves += 1;
            if *total_leaves > MAX_STRUCTURED_QUERY_FILTERS {
                anyhow::bail!(
                    "filters must contain at most {} entries",
                    MAX_STRUCTURED_QUERY_FILTERS
                );
            }
            Ok(())
        }
        FilterExpr::And { items } | FilterExpr::Or { items } => {
            if items.is_empty() {
                anyhow::bail!("boolean filter group must not be empty");
            }
            for item in items {
                validate_filter_expr(item, depth + 1, total_leaves)?;
            }
            Ok(())
        }
        FilterExpr::Not { item } => validate_filter_expr(item, depth + 1, total_leaves),
    }
}

pub(super) fn append_filter_expr(
    builder: &mut QueryBuilder<'_, Postgres>,
    dataset: &'static DatasetSpec,
    expr: &FilterExpr,
) -> anyhow::Result<()> {
    match expr {
        FilterExpr::Condition(filter) => append_filter(builder, dataset, filter),
        FilterExpr::And { items } => {
            builder.push("(");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    builder.push(" AND ");
                }
                append_filter_expr(builder, dataset, item)?;
            }
            builder.push(")");
            Ok(())
        }
        FilterExpr::Or { items } => {
            builder.push("(");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    builder.push(" OR ");
                }
                append_filter_expr(builder, dataset, item)?;
            }
            builder.push(")");
            Ok(())
        }
        FilterExpr::Not { item } => {
            builder.push("(NOT ");
            append_filter_expr(builder, dataset, item)?;
            builder.push(")");
            Ok(())
        }
    }
}

pub(super) const PLUGIN_METADATA_FIELD_PREFIX: &str = "plugin_metadata.";
pub(super) const MAX_PLUGIN_METADATA_PATH_SEGMENTS: usize = 16;
pub(super) const MAX_PLUGIN_METADATA_PATH_SEGMENT_LEN: usize = 64;

pub(super) fn plugin_metadata_path(name: &str) -> anyhow::Result<Option<Vec<String>>> {
    let Some(path) = name.strip_prefix(PLUGIN_METADATA_FIELD_PREFIX) else {
        return Ok(None);
    };
    if path.is_empty() {
        anyhow::bail!("plugin_metadata path must not be empty");
    }

    let segments: Vec<String> = path.split('.').map(str::to_string).collect();
    if segments.len() > MAX_PLUGIN_METADATA_PATH_SEGMENTS {
        anyhow::bail!(
            "plugin_metadata path must have at most {} segments",
            MAX_PLUGIN_METADATA_PATH_SEGMENTS
        );
    }

    for segment in &segments {
        if !valid_plugin_metadata_path_segment(segment) {
            anyhow::bail!(
                "plugin_metadata path segment {segment:?} must contain only ASCII letters, digits, '_' or '-'"
            );
        }
    }

    Ok(Some(segments))
}

pub(super) fn valid_plugin_metadata_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= MAX_PLUGIN_METADATA_PATH_SEGMENT_LEN
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(super) fn append_identifier(builder: &mut QueryBuilder<'_, Postgres>, name: &str) {
    debug_assert!(!name.contains('"'));
    builder.push("\"").push(name).push("\"");
}

pub(super) fn append_filter(
    builder: &mut QueryBuilder<'_, Postgres>,
    dataset: &'static DatasetSpec,
    filter: &QueryFilter,
) -> anyhow::Result<()> {
    let field = query_field(dataset, &filter.field)?;
    let kind = field
        .filter()
        .ok_or_else(|| anyhow::anyhow!("field {} cannot be filtered", filter.field))?;

    match filter.op {
        QueryOp::IsNull => {
            append_null_filter(builder, &field, true);
            return Ok(());
        }
        QueryOp::IsNotNull => {
            append_null_filter(builder, &field, false);
            return Ok(());
        }
        QueryOp::Eq | QueryOp::Ne if filter.value.as_ref().is_some_and(Value::is_null) => {
            append_null_filter(builder, &field, matches!(filter.op, QueryOp::Eq));
            return Ok(());
        }
        _ => {}
    }

    let value = filter
        .value
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("filter {} requires a value", filter.field))?;

    match kind {
        FilterKind::Text => append_text_filter(builder, &field, filter.op, value),
        FilterKind::Int => append_int_filter(builder, &field, filter.op, value),
        FilterKind::Bool => append_bool_filter(builder, &field, filter.op, value),
        FilterKind::Timestamp => append_timestamp_filter(builder, &field, filter.op, value),
        FilterKind::Uuid => append_uuid_filter(builder, &field, filter.op, value),
        FilterKind::Json | FilterKind::JsonPath => {
            append_json_filter(builder, &field, filter.op, value)
        }
        FilterKind::TextArray => append_text_array_filter(builder, &field, filter.op, value),
    }
}

pub(super) fn append_null_filter(
    builder: &mut QueryBuilder<'_, Postgres>,
    field: &QueryField,
    is_null: bool,
) {
    match field {
        QueryField::PluginMetadataPath { .. } => {
            builder.push("(");
            field.append_sql(builder);
            builder.push(if is_null {
                " IS NULL OR "
            } else {
                " IS NOT NULL AND "
            });
            field.append_sql(builder);
            builder.push(if is_null {
                " = 'null'::jsonb"
            } else {
                " <> 'null'::jsonb"
            });
            builder.push(")");
        }
        QueryField::Static(_) => {
            field.append_sql(builder);
            builder.push(if is_null { " IS NULL" } else { " IS NOT NULL" });
        }
    }
}

fn value_as_array<'a>(field: &str, value: &'a Value) -> anyhow::Result<&'a [Value]> {
    let items = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("field {field} requires a non-empty array of values"))?;
    if items.is_empty() {
        anyhow::bail!("field {field} list must not be empty");
    }
    if items.len() > MAX_STRUCTURED_QUERY_IN_VALUES {
        anyhow::bail!(
            "field {field} list must contain at most {} values",
            MAX_STRUCTURED_QUERY_IN_VALUES
        );
    }
    Ok(items)
}

pub(super) fn append_text_filter(
    builder: &mut QueryBuilder<'_, Postgres>,
    field: &QueryField,
    op: QueryOp,
    value: &Value,
) -> anyhow::Result<()> {
    match op {
        QueryOp::In | QueryOp::NotIn => {
            let items = value_as_array(field.name(), value)?;
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(value_as_string(field.name(), item)?);
            }
            field.append_sql(builder);
            builder.push(if matches!(op, QueryOp::In) {
                " = ANY("
            } else {
                " <> ALL("
            });
            builder.push_bind(values);
            builder.push(")");
            Ok(())
        }
        QueryOp::Eq | QueryOp::Ne | QueryOp::Gt | QueryOp::Gte | QueryOp::Lt | QueryOp::Lte => {
            let value = value_as_string(field.name(), value)?;
            field.append_sql(builder);
            builder.push(comparison_operator(op)?);
            builder.push_bind(value);
            Ok(())
        }
        QueryOp::Contains => {
            let value = value_as_string(field.name(), value)?;
            field.append_sql(builder);
            builder.push(" ILIKE ");
            builder.push_bind(format!("%{}%", escape_like(&value)));
            builder.push(" ESCAPE '\\'");
            Ok(())
        }
        QueryOp::IsNull | QueryOp::IsNotNull => unreachable!(),
    }
}

pub(super) fn append_int_filter(
    builder: &mut QueryBuilder<'_, Postgres>,
    field: &QueryField,
    op: QueryOp,
    value: &Value,
) -> anyhow::Result<()> {
    match op {
        QueryOp::In | QueryOp::NotIn => {
            let items = value_as_array(field.name(), value)?;
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(value_as_i64(field.name(), item)?);
            }
            field.append_sql(builder);
            builder.push(if matches!(op, QueryOp::In) {
                " = ANY("
            } else {
                " <> ALL("
            });
            builder.push_bind(values);
            builder.push(")");
            Ok(())
        }
        _ => {
            let value = value_as_i64(field.name(), value)?;
            field.append_sql(builder);
            builder.push(comparison_operator(op)?);
            builder.push_bind(value);
            Ok(())
        }
    }
}

pub(super) fn append_bool_filter(
    builder: &mut QueryBuilder<'_, Postgres>,
    field: &QueryField,
    op: QueryOp,
    value: &Value,
) -> anyhow::Result<()> {
    let value = value_as_bool(field.name(), value)?;
    match op {
        QueryOp::Eq | QueryOp::Ne => {
            field.append_sql(builder);
            builder.push(comparison_operator(op)?);
            builder.push_bind(value);
            Ok(())
        }
        _ => anyhow::bail!(
            "operator {:?} is not supported for boolean field {}",
            op,
            field.name()
        ),
    }
}

pub(super) fn append_timestamp_filter(
    builder: &mut QueryBuilder<'_, Postgres>,
    field: &QueryField,
    op: QueryOp,
    value: &Value,
) -> anyhow::Result<()> {
    let value = value_as_timestamp(field.name(), value)?;
    field.append_sql(builder);
    builder.push(comparison_operator(op)?);
    builder.push_bind(value);
    Ok(())
}

pub(super) fn append_uuid_filter(
    builder: &mut QueryBuilder<'_, Postgres>,
    field: &QueryField,
    op: QueryOp,
    value: &Value,
) -> anyhow::Result<()> {
    match op {
        QueryOp::In | QueryOp::NotIn => {
            let items = value_as_array(field.name(), value)?;
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(value_as_uuid(field.name(), item)?);
            }
            field.append_sql(builder);
            builder.push(if matches!(op, QueryOp::In) {
                " = ANY("
            } else {
                " <> ALL("
            });
            builder.push_bind(values);
            builder.push(")");
            Ok(())
        }
        QueryOp::Eq | QueryOp::Ne | QueryOp::Gt | QueryOp::Gte | QueryOp::Lt | QueryOp::Lte => {
            let value = value_as_uuid(field.name(), value)?;
            field.append_sql(builder);
            builder.push(comparison_operator(op)?);
            builder.push_bind(value);
            Ok(())
        }
        _ => anyhow::bail!(
            "operator {:?} is not supported for uuid field {}",
            op,
            field.name()
        ),
    }
}

fn nest_json_path(path: &[String], leaf: Value) -> Value {
    let mut current = leaf;
    for segment in path.iter().rev() {
        let mut map = serde_json::Map::with_capacity(1);
        map.insert(segment.clone(), current);
        current = Value::Object(map);
    }
    current
}

pub(super) fn append_json_filter(
    builder: &mut QueryBuilder<'_, Postgres>,
    field: &QueryField,
    op: QueryOp,
    value: &Value,
) -> anyhow::Result<()> {
    validate_json_filter_value_size(field.name(), value)?;
    match op {
        QueryOp::Eq => {
            if let QueryField::PluginMetadataPath { path, .. } = field {
                // Push down a GIN-indexable `@>` containment predicate alongside exact
                // path equality so Postgres can use `idx_request_traces_plugin_metadata_gin`.
                let nested = nest_json_path(path, value.clone());
                builder.push("(plugin_metadata @> ");
                builder.push_bind(nested);
                builder.push(" AND ");
                field.append_sql(builder);
                builder.push(" = ");
                builder.push_bind(value.clone());
                builder.push(")");
            } else {
                field.append_sql(builder);
                builder.push(" = ");
                builder.push_bind(value.clone());
            }
            Ok(())
        }
        QueryOp::Ne => {
            field.append_sql(builder);
            builder.push(" <> ");
            builder.push_bind(value.clone());
            Ok(())
        }
        QueryOp::Contains => {
            if let QueryField::PluginMetadataPath { path, .. } = field {
                let nested = nest_json_path(path, value.clone());
                builder.push("plugin_metadata @> ");
                builder.push_bind(nested);
            } else {
                field.append_sql(builder);
                builder.push(" @> ");
                builder.push_bind(value.clone());
            }
            Ok(())
        }
        _ => anyhow::bail!(
            "operator {:?} is not supported for json field {}",
            op,
            field.name()
        ),
    }
}

pub(super) fn append_text_array_filter(
    builder: &mut QueryBuilder<'_, Postgres>,
    field: &QueryField,
    op: QueryOp,
    value: &Value,
) -> anyhow::Result<()> {
    let value = value_as_string(field.name(), value)?;
    match op {
        QueryOp::Contains => {
            builder.push_bind(value);
            builder.push(" = ANY(");
            field.append_sql(builder);
            builder.push(")");
            Ok(())
        }
        _ => anyhow::bail!(
            "operator {:?} is not supported for text array field {}",
            op,
            field.name()
        ),
    }
}

pub(super) fn comparison_operator(op: QueryOp) -> anyhow::Result<&'static str> {
    match op {
        QueryOp::Eq => Ok(" = "),
        QueryOp::Ne => Ok(" <> "),
        QueryOp::Gt => Ok(" > "),
        QueryOp::Gte => Ok(" >= "),
        QueryOp::Lt => Ok(" < "),
        QueryOp::Lte => Ok(" <= "),
        QueryOp::Contains | QueryOp::In | QueryOp::NotIn | QueryOp::IsNull | QueryOp::IsNotNull => {
            anyhow::bail!("operator {:?} is not a scalar comparison", op)
        }
    }
}

pub(super) fn value_as_string(field: &str, value: &Value) -> anyhow::Result<String> {
    let value = value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("field {field} requires a string value"))?;
    if value.len() > MAX_STRUCTURED_QUERY_STRING_VALUE_BYTES {
        anyhow::bail!(
            "field {field} string value must be at most {} bytes",
            MAX_STRUCTURED_QUERY_STRING_VALUE_BYTES
        );
    }
    Ok(value)
}

pub(super) fn validate_json_filter_value_size(field: &str, value: &Value) -> anyhow::Result<()> {
    let value_len = serde_json::to_vec(value)?.len();
    if value_len > MAX_STRUCTURED_QUERY_JSON_VALUE_BYTES {
        anyhow::bail!(
            "field {field} JSON value must be at most {} bytes",
            MAX_STRUCTURED_QUERY_JSON_VALUE_BYTES
        );
    }
    Ok(())
}

pub(super) fn value_as_i64(field: &str, value: &Value) -> anyhow::Result<i64> {
    value
        .as_i64()
        .ok_or_else(|| anyhow::anyhow!("field {field} requires an integer value"))
}

pub(super) fn value_as_bool(field: &str, value: &Value) -> anyhow::Result<bool> {
    value
        .as_bool()
        .ok_or_else(|| anyhow::anyhow!("field {field} requires a boolean value"))
}

pub(super) fn value_as_timestamp(field: &str, value: &Value) -> anyhow::Result<DateTime<Utc>> {
    let value = value_as_string(field, value)?;
    Ok(DateTime::parse_from_rfc3339(&value)
        .map_err(|_| anyhow::anyhow!("field {field} requires an RFC3339 timestamp"))?
        .with_timezone(&Utc))
}

pub(super) fn value_as_uuid(field: &str, value: &Value) -> anyhow::Result<Uuid> {
    let value = value_as_string(field, value)?;
    Uuid::parse_str(&value).map_err(|_| anyhow::anyhow!("field {field} requires a UUID value"))
}

#[cfg(test)]
mod tests;
