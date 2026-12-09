//! Archive framing, compression, persistence and filesystem access.
use super::*;

pub(super) const MAX_ARCHIVE_SEGMENT_DECODE_BYTES: usize = 2 * 1024 * 1024 * 1024;
pub(super) const ARCHIVE_DIRECTION_REQUEST_BODY: &str = "request_body";
pub(super) const ARCHIVE_DIRECTION_RESPONSE_BODY: &str = "response_body";
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PayloadDirection {
    RequestBody,
    ResponseBody,
}

impl PayloadDirection {
    fn as_str(self) -> &'static str {
        match self {
            Self::RequestBody => ARCHIVE_DIRECTION_REQUEST_BODY,
            Self::ResponseBody => ARCHIVE_DIRECTION_RESPONSE_BODY,
        }
    }
}

#[derive(Debug)]
pub(super) struct ArchiveRecordWrite {
    direction: PayloadDirection,
    content_type: Option<String>,
    pub(super) uncompressed_offset: i64,
    uncompressed_len: i64,
    pub(super) body_sha256: String,
}

#[cfg(test)]
pub(super) fn compress(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    compress_with_level(data, 3)
}

pub(super) fn compress_with_level(data: &[u8], level: i32) -> anyhow::Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    Ok(zstd::stream::encode_all(data, level)?)
}

/// Compresses a packed multi-turn session archive segment with Zstd Long Distance
/// Matching (LDM) and a 16 MiB window so repeated conversation prefixes across
/// turns compress down to near-delta size while remaining readable by standard
/// zstd decoders.
pub(super) fn compress_with_ldm(data: &[u8], level: i32) -> anyhow::Result<Vec<u8>> {
    use std::io::Write;
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), level)?;
    encoder.set_pledged_src_size(Some(data.len() as u64))?;
    encoder.window_log(24)?;
    encoder.long_distance_matching(true)?;
    encoder.write_all(data)?;
    Ok(encoder.finish()?)
}

pub fn decompress_with_limit(data: &[u8], limit: usize) -> anyhow::Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let read_limit = limit
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("body decompression limit is too large"))?;
    let mut decoder = zstd::stream::read::Decoder::new(data)?;
    let mut output = Vec::new();
    decoder
        .by_ref()
        .take(read_limit as u64)
        .read_to_end(&mut output)?;
    if output.len() > limit {
        anyhow::bail!("stored trace body exceeds decompression limit of {limit} bytes");
    }
    Ok(output)
}

pub(super) async fn prepare_trace_payloads(
    archive: &ArchiveConfig,
    trace: &mut TraceRecord,
) -> anyhow::Result<Vec<PreparedArchiveSegment>> {
    let id = trace.id;
    let request = std::mem::take(&mut trace.request_body);
    let response = std::mem::take(&mut trace.response_body);
    let content_type = trace.content_type.clone();
    let archive = archive.clone();
    tokio::task::spawn_blocking(move || {
        let prepared = vec![
            prepare_archive_record(id, PayloadDirection::RequestBody, None, &request)?,
            prepare_archive_record(id, PayloadDirection::ResponseBody, content_type, &response)?,
        ];
        drop(request);
        drop(response);
        let total = prepared
            .iter()
            .try_fold(0usize, |total, record| {
                total.checked_add(record.frame.len())
            })
            .ok_or_else(|| anyhow::anyhow!("archive segment append is too large"))?;
        if total > archive.segment_uncompressed_bytes {
            prepared
                .into_iter()
                .map(|record| prepare_archive_segment(vec![record], archive.compression_level))
                .collect()
        } else {
            Ok(vec![prepare_archive_segment(
                prepared,
                archive.compression_level,
            )?])
        }
    })
    .await?
}

pub(super) struct PreparedArchiveSegment {
    pub(super) compressed: Vec<u8>,
    checksum: String,
    pub(super) uncompressed_bytes: i64,
    pub(super) writes: Vec<ArchiveRecordWrite>,
}

pub(super) fn prepare_archive_segment(
    records: Vec<PreparedArchiveRecord>,
    level: i32,
) -> anyhow::Result<PreparedArchiveSegment> {
    let mut buffer = Vec::new();
    let mut writes = Vec::with_capacity(records.len());
    for record in records {
        let offset = usize_to_i64_checked(buffer.len(), "archive segment offset")?;
        if buffer.is_empty() {
            buffer = record.frame;
        } else {
            buffer.extend_from_slice(&record.frame);
        }
        writes.push(ArchiveRecordWrite {
            direction: record.direction,
            content_type: record.content_type,
            uncompressed_offset: offset,
            uncompressed_len: record.uncompressed_len,
            body_sha256: record.body_sha256,
        });
    }
    let uncompressed_bytes = usize_to_i64_checked(buffer.len(), "archive segment size")?;
    let compressed = compress_with_level(&buffer, level)?;
    let checksum = sha256_hex(&compressed);
    Ok(PreparedArchiveSegment {
        compressed,
        checksum,
        uncompressed_bytes,
        writes,
    })
}

pub(super) async fn archive_prepared_payloads(
    tx: &mut Transaction<'_, Postgres>,
    archive: &ArchiveConfig,
    trace: &TraceRecord,
    prepared: PreparedArchiveSegment,
    journal_id: Option<Uuid>,
) -> anyhow::Result<()> {
    let lock_key = trace
        .session_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| trace.id.to_string());
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key)
        .execute(&mut **tx)
        .await?;

    // Immutable segments: never rewrite bytes referenced by a committed trace.
    let segment_id = if let Some(journal_id) = journal_id {
        let mut digest = Sha256::new();
        digest.update(journal_id.as_bytes());
        digest.update(trace.id.as_bytes());
        digest.update(prepared.checksum.as_bytes());
        Uuid::from_bytes(digest.finalize()[..16].try_into().unwrap())
    } else {
        Uuid::new_v4()
    };
    let segment_index = next_archive_segment_index(tx, trace.session_id).await?;
    // Repeated transaction failures reuse the same immutable bytes instead of
    // leaving a fresh orphan file on every journal retry. The key is independent
    // of a session UUID that might itself have rolled back.
    let storage_key = if let Some(journal_id) = journal_id {
        format!(
            "journal/{journal_id}/{}/{}.zst",
            trace.id, prepared.checksum
        )
    } else {
        archive_storage_key(trace.session_id, segment_id, segment_index)
    };
    let PreparedArchiveSegment {
        compressed,
        checksum,
        uncompressed_bytes,
        writes,
    } = prepared;
    let level = archive.compression_level;
    let compressed_bytes = usize_to_i64_checked(compressed.len(), "archive compressed size")?;
    let record_count = i64::try_from(writes.len()).context("archive record count overflow")?;

    // The parent must exist before inserting a PostgreSQL blob (including fallback).
    upsert_archive_segment(
        tx,
        segment_id,
        trace.session_id,
        segment_index,
        uncompressed_bytes,
        compressed_bytes,
        record_count,
        level,
        archive.storage_backend.as_str(),
        &storage_key,
        &checksum,
    )
    .await?;
    let (backend, key) =
        persist_archive_segment(tx, archive, segment_id, &storage_key, compressed).await?;
    sqlx::query(
        "UPDATE payload_archive_segments SET storage_backend = $2, storage_key = $3 WHERE id = $1",
    )
    .bind(segment_id)
    .bind(backend)
    .bind(key)
    .execute(&mut **tx)
    .await?;
    seal_archive_segment(tx, segment_id).await?;

    for (index, write) in writes.into_iter().enumerate() {
        let record_index = i64::try_from(index).context("archive record index overflow")?;
        insert_archive_record(tx, trace, segment_id, record_index, write).await?;
    }

    Ok(())
}

pub(super) struct PreparedArchiveRecord {
    direction: PayloadDirection,
    content_type: Option<String>,
    uncompressed_len: i64,
    body_sha256: String,
    frame: Vec<u8>,
}

pub(super) fn prepare_archive_record(
    trace_id: Uuid,
    direction: PayloadDirection,
    content_type: Option<String>,
    body: &[u8],
) -> anyhow::Result<PreparedArchiveRecord> {
    let frame = encode_archive_frame(trace_id, direction, content_type.as_deref(), body)?;
    Ok(PreparedArchiveRecord {
        direction,
        content_type,
        uncompressed_len: usize_to_i64_checked(body.len(), "archive body size")?,
        body_sha256: sha256_hex(body),
        frame,
    })
}

pub(super) fn encode_archive_frame(
    trace_id: Uuid,
    direction: PayloadDirection,
    content_type: Option<&str>,
    body: &[u8],
) -> anyhow::Result<Vec<u8>> {
    let header = json!({
        "trace_id": trace_id,
        "direction": direction.as_str(),
        "content_type": content_type,
    });
    let header = serde_json::to_vec(&header)?;
    let header_len = u32::try_from(header.len()).context("archive frame header is too large")?;
    let body_len = u64::try_from(body.len()).context("archive frame body is too large")?;
    let mut frame = Vec::with_capacity(4 + header.len() + 8 + body.len());
    frame.extend_from_slice(&header_len.to_be_bytes());
    frame.extend_from_slice(&header);
    frame.extend_from_slice(&body_len.to_be_bytes());
    frame.extend_from_slice(body);
    Ok(frame)
}

pub(super) fn decode_archive_frame_body(segment: &[u8], offset: i64) -> anyhow::Result<Vec<u8>> {
    if offset < 0 {
        anyhow::bail!("archive frame offset must not be negative");
    }
    let mut cursor = usize::try_from(offset).context("archive frame offset is too large")?;
    let header_len_end = cursor
        .checked_add(4)
        .ok_or_else(|| anyhow::anyhow!("archive frame header length overflows"))?;
    let header_len_bytes = segment
        .get(cursor..header_len_end)
        .ok_or_else(|| anyhow::anyhow!("archive frame header length is out of bounds"))?;
    let header_len = u32::from_be_bytes(header_len_bytes.try_into().unwrap()) as usize;
    cursor = header_len_end;
    let header_end = cursor
        .checked_add(header_len)
        .ok_or_else(|| anyhow::anyhow!("archive frame header length overflows"))?;
    segment
        .get(cursor..header_end)
        .ok_or_else(|| anyhow::anyhow!("archive frame header is out of bounds"))?;
    cursor = header_end;
    let body_len_end = cursor
        .checked_add(8)
        .ok_or_else(|| anyhow::anyhow!("archive frame body length overflows"))?;
    let body_len_bytes = segment
        .get(cursor..body_len_end)
        .ok_or_else(|| anyhow::anyhow!("archive frame body length is out of bounds"))?;
    let body_len = u64::from_be_bytes(body_len_bytes.try_into().unwrap());
    let body_len = usize::try_from(body_len).context("archive frame body is too large")?;
    cursor = body_len_end;
    let body_end = cursor
        .checked_add(body_len)
        .ok_or_else(|| anyhow::anyhow!("archive frame body length overflows"))?;
    let body = segment
        .get(cursor..body_end)
        .ok_or_else(|| anyhow::anyhow!("archive frame body is out of bounds"))?;
    Ok(body.to_vec())
}

pub(super) async fn next_archive_segment_index(
    tx: &mut Transaction<'_, Postgres>,
    session_id: Option<Uuid>,
) -> anyhow::Result<i64> {
    let row = sqlx::query(
        r#"
        SELECT COALESCE(MAX(segment_index), -1)::bigint AS max_segment_index
        FROM payload_archive_segments
        WHERE (($1::uuid IS NULL AND session_id IS NULL) OR session_id = $1)
        "#,
    )
    .bind(session_id)
    .fetch_one(&mut **tx)
    .await?;
    let max_segment_index: i64 = row.get("max_segment_index");
    max_segment_index
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("archive segment index overflow"))
}

pub(super) async fn seal_archive_segment(
    tx: &mut Transaction<'_, Postgres>,
    segment_id: Uuid,
) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        UPDATE payload_archive_segments
        SET sealed = true,
            sealed_at = COALESCE(sealed_at, now()),
            updated_at = now()
        WHERE id = $1
        "#,
    )
    .bind(segment_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(super) async fn persist_archive_segment(
    tx: &mut Transaction<'_, Postgres>,
    archive: &ArchiveConfig,
    segment_id: Uuid,
    preferred_storage_key: &str,
    compressed: Vec<u8>,
) -> anyhow::Result<(String, String)> {
    let compressed = if archive.storage_backend == ArchiveStorageBackend::Filesystem {
        let root = archive.filesystem_root.clone();
        let key = preferred_storage_key.to_string();
        let (result, compressed) = tokio::task::spawn_blocking(move || {
            let result = write_archive_file(&root, &key, segment_id, &compressed);
            (result, compressed)
        })
        .await?;
        match result {
            Ok(()) => {
                sqlx::query("DELETE FROM payload_archive_segment_blobs WHERE segment_id = $1")
                    .bind(segment_id)
                    .execute(&mut **tx)
                    .await?;
                return Ok((
                    ArchiveStorageBackend::Filesystem.as_str().to_string(),
                    preferred_storage_key.to_string(),
                ));
            }
            Err(error) => {
                tracing::warn!(
                    %segment_id,
                    error = %error,
                    "filesystem archive write failed; falling back to postgres"
                );
            }
        }
        compressed
    } else {
        compressed
    };

    sqlx::query(
        r#"
        INSERT INTO payload_archive_segment_blobs (segment_id, compressed_payload)
        VALUES ($1, $2)
        ON CONFLICT (segment_id) DO UPDATE
        SET compressed_payload = EXCLUDED.compressed_payload
        "#,
    )
    .bind(segment_id)
    .bind(compressed)
    .execute(&mut **tx)
    .await?;
    Ok((
        ArchiveStorageBackend::Postgres.as_str().to_string(),
        segment_id.to_string(),
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn upsert_archive_segment(
    tx: &mut Transaction<'_, Postgres>,
    segment_id: Uuid,
    session_id: Option<Uuid>,
    segment_index: i64,
    uncompressed_bytes: i64,
    compressed_bytes: i64,
    record_count: i64,
    compression_level: i32,
    storage_backend: &str,
    storage_key: &str,
    checksum_sha256: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        INSERT INTO payload_archive_segments (
            id, session_id, segment_index, uncompressed_bytes, compressed_bytes, record_count,
            compression_codec, compression_level, storage_backend, storage_key, checksum_sha256,
            sealed
        )
        VALUES ($1,$2,$3,$4,$5,$6,'zstd',$7,$8,$9,$10,false)
        ON CONFLICT (id) DO UPDATE
        SET updated_at = now(),
            uncompressed_bytes = EXCLUDED.uncompressed_bytes,
            compressed_bytes = EXCLUDED.compressed_bytes,
            record_count = EXCLUDED.record_count,
            compression_codec = EXCLUDED.compression_codec,
            compression_level = EXCLUDED.compression_level,
            storage_backend = EXCLUDED.storage_backend,
            storage_key = EXCLUDED.storage_key,
            checksum_sha256 = EXCLUDED.checksum_sha256,
            sealed = false,
            sealed_at = NULL
        "#,
    )
    .bind(segment_id)
    .bind(session_id)
    .bind(segment_index)
    .bind(uncompressed_bytes)
    .bind(compressed_bytes)
    .bind(record_count)
    .bind(compression_level)
    .bind(storage_backend)
    .bind(storage_key)
    .bind(checksum_sha256)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(super) async fn insert_archive_record(
    tx: &mut Transaction<'_, Postgres>,
    trace: &TraceRecord,
    segment_id: Uuid,
    record_index: i64,
    write: ArchiveRecordWrite,
) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        INSERT INTO payload_archive_records (
            id, trace_id, session_id, segment_id, record_index, direction, content_type,
            uncompressed_offset, uncompressed_len, body_sha256, complete
        )
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(trace.id)
    .bind(trace.session_id)
    .bind(segment_id)
    .bind(record_index)
    .bind(write.direction.as_str())
    .bind(&write.content_type)
    .bind(write.uncompressed_offset)
    .bind(write.uncompressed_len)
    .bind(&write.body_sha256)
    .bind(match write.direction {
        PayloadDirection::RequestBody => !trace.request_body_truncated,
        PayloadDirection::ResponseBody => !trace.response_body_truncated,
    })
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(super) fn archive_storage_key(
    session_id: Option<Uuid>,
    segment_id: Uuid,
    segment_index: i64,
) -> String {
    let owner = session_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| format!("unscoped/{segment_id}"));
    format!("{owner}/{segment_index:020}-{segment_id}.zst")
}

pub(super) fn write_archive_file(
    root: &Path,
    storage_key: &str,
    segment_id: Uuid,
    compressed: &[u8],
) -> io::Result<()> {
    use std::io::Write;
    let path = archive_file_path(root, storage_key)?;
    let mut directories = fs::DirBuilder::new();
    directories.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        directories.mode(0o700);
    }
    if let Some(parent) = path.parent() {
        directories.create(parent)?;
    }
    let tmp_path = path.with_extension(format!("zst.tmp-{segment_id}"));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp_path)?;
    file.write_all(compressed)?;
    file.sync_all()?;
    fs::rename(tmp_path, &path)?;
    // Database commit must never acknowledge an archive still only in page cache.
    // Sync ancestors as recursive directory creation can introduce several levels.
    let parent = fs::canonicalize(path.parent().unwrap_or_else(|| Path::new(".")))?;
    for directory in parent.ancestors() {
        fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}

pub(super) fn read_archive_file(root: &Path, storage_key: &str) -> io::Result<Vec<u8>> {
    fs::read(archive_file_path(root, storage_key)?)
}

pub(super) fn archive_file_path(root: &Path, storage_key: &str) -> io::Result<PathBuf> {
    let key = Path::new(storage_key);
    if key.is_absolute()
        || key.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "archive storage key must be a relative path without parent components",
        ));
    }
    Ok(root.join(key))
}

pub(super) fn archive_decode_limit(uncompressed_bytes: i64) -> anyhow::Result<usize> {
    if uncompressed_bytes < 0 {
        anyhow::bail!("archive segment size must not be negative");
    }
    let limit = usize::try_from(uncompressed_bytes).context("archive segment size is too large")?;
    if limit > MAX_ARCHIVE_SEGMENT_DECODE_BYTES {
        anyhow::bail!(
            "archive segment exceeds decode limit of {MAX_ARCHIVE_SEGMENT_DECODE_BYTES} bytes"
        );
    }
    Ok(limit)
}

pub(super) fn usize_to_i64_checked(value: usize, label: &str) -> anyhow::Result<i64> {
    i64::try_from(value).with_context(|| format!("{label} exceeds i64 range"))
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    crate::redaction::sha256_hex(bytes)
}

const COMPACT_TARGET_UNCOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
const COMPACT_MAX_SESSIONS_PER_PASS: i64 = 8;

pub(super) fn pack_records_with_ldm(
    records: Vec<PreparedArchiveRecord>,
    level: i32,
) -> anyhow::Result<PreparedArchiveSegment> {
    let mut buffer = Vec::new();
    let mut writes = Vec::with_capacity(records.len());
    for record in records {
        let offset = usize_to_i64_checked(buffer.len(), "archive segment offset")?;
        if buffer.is_empty() {
            buffer = record.frame;
        } else {
            buffer.extend_from_slice(&record.frame);
        }
        writes.push(ArchiveRecordWrite {
            direction: record.direction,
            content_type: record.content_type,
            uncompressed_offset: offset,
            uncompressed_len: record.uncompressed_len,
            body_sha256: record.body_sha256,
        });
    }
    let uncompressed_bytes = usize_to_i64_checked(buffer.len(), "archive segment size")?;
    let compressed = compress_with_ldm(&buffer, level)?;
    let checksum = sha256_hex(&compressed);
    Ok(PreparedArchiveSegment {
        compressed,
        checksum,
        uncompressed_bytes,
        writes,
    })
}

#[derive(sqlx::FromRow)]
struct CompactSourceSegment {
    id: Uuid,
    uncompressed_bytes: i64,
    storage_backend: String,
    storage_key: String,
    checksum_sha256: String,
    compressed_payload: Option<Vec<u8>>,
}

#[derive(sqlx::FromRow)]
struct CompactSourceRecord {
    id: Uuid,
    trace_id: Uuid,
    segment_id: Uuid,
    direction: String,
    content_type: Option<String>,
    uncompressed_offset: i64,
    uncompressed_len: i64,
    body_sha256: String,
}

struct CompactedChunk {
    source_segment_ids: Vec<Uuid>,
    expected_record_ids: Vec<Uuid>,
    packed_segment: PreparedArchiveSegment,
    repointed_records: Vec<(Uuid, i64, i64)>,
}

/// Compacts quiet sessions' small per-request archive segments into packed
/// multi-record Zstd-LDM segments (up to ~16 MiB uncompressed), atomically
/// repointing `payload_archive_records` and deleting superseded segments (which
/// triggers `queue_deleted_archive_file` for post-commit file cleanup).
pub(super) async fn compact_session_archives(
    pool: &PgPool,
    archive: &ArchiveConfig,
    deadline: std::time::Instant,
) -> anyhow::Result<u64> {
    if !archive.compact_sessions {
        return Ok(0);
    }
    let target_bytes = archive
        .segment_uncompressed_bytes
        .clamp(1024, COMPACT_TARGET_UNCOMPRESSED_BYTES);
    let candidate_max_bytes = i64::try_from(target_bytes / 2).unwrap_or(i64::MAX);

    let session_ids: Vec<Uuid> = sqlx::query_scalar(
        r#"
        SELECT session_id
        FROM payload_archive_segments
        WHERE session_id IS NOT NULL
          AND sealed = true
          AND uncompressed_bytes <= $1
          AND updated_at <= now() - interval '2 minutes'
        GROUP BY session_id
        HAVING COUNT(*) >= 2
        ORDER BY MIN(created_at) ASC
        LIMIT $2
        "#,
    )
    .bind(candidate_max_bytes)
    .bind(COMPACT_MAX_SESSIONS_PER_PASS)
    .fetch_all(pool)
    .await?;

    let mut compacted_segments = 0u64;
    for session_id in session_ids {
        if std::time::Instant::now() >= deadline {
            break;
        }
        match compact_one_session(
            pool,
            archive,
            session_id,
            target_bytes,
            candidate_max_bytes,
            deadline,
        )
        .await
        {
            Ok(count) => compacted_segments += count,
            Err(error) => {
                tracing::warn!(%session_id, %error, "session archive compaction failed; will retry");
            }
        }
    }
    Ok(compacted_segments)
}

async fn compact_one_session(
    pool: &PgPool,
    archive: &ArchiveConfig,
    session_id: Uuid,
    target_bytes: usize,
    candidate_max_bytes: i64,
    deadline: std::time::Instant,
) -> anyhow::Result<u64> {
    let segments = sqlx::query_as::<_, CompactSourceSegment>(
        r#"
        SELECT s.id, s.uncompressed_bytes, s.storage_backend, s.storage_key,
               s.checksum_sha256, b.compressed_payload
        FROM payload_archive_segments s
        LEFT JOIN payload_archive_segment_blobs b ON b.segment_id = s.id
        WHERE s.session_id = $1
          AND s.sealed = true
          AND s.uncompressed_bytes <= $2
          AND s.updated_at <= now() - interval '2 minutes'
        ORDER BY s.segment_index ASC, s.id ASC
        "#,
    )
    .bind(session_id)
    .bind(candidate_max_bytes)
    .fetch_all(pool)
    .await?;

    if segments.len() < 2 {
        return Ok(0);
    }

    let segment_ids: Vec<Uuid> = segments.iter().map(|s| s.id).collect();
    let records = sqlx::query_as::<_, CompactSourceRecord>(
        r#"
        SELECT r.id, r.trace_id, r.segment_id, r.direction, r.content_type,
               r.uncompressed_offset, r.uncompressed_len, r.body_sha256
        FROM payload_archive_records r
        JOIN payload_archive_segments s ON s.id = r.segment_id
        WHERE r.segment_id = ANY($1)
        ORDER BY s.segment_index ASC, r.record_index ASC, r.id ASC
        "#,
    )
    .bind(&segment_ids)
    .fetch_all(pool)
    .await?;

    let mut records_by_segment: std::collections::HashMap<Uuid, Vec<CompactSourceRecord>> =
        std::collections::HashMap::new();
    for record in records {
        records_by_segment
            .entry(record.segment_id)
            .or_default()
            .push(record);
    }

    // Partition consecutive segments into <= target_bytes chunks with >= 2 segments each.
    let mut chunks: Vec<(Vec<CompactSourceSegment>, Vec<CompactSourceRecord>)> = Vec::new();
    let mut cur_segs = Vec::new();
    let mut cur_recs = Vec::new();
    let mut cur_bytes = 0usize;

    for seg in segments {
        let seg_bytes = usize::try_from(seg.uncompressed_bytes.max(0)).unwrap_or(usize::MAX);
        let seg_recs = records_by_segment.remove(&seg.id).unwrap_or_default();
        if seg_recs.is_empty() {
            continue;
        }
        if !cur_segs.is_empty() && cur_bytes.saturating_add(seg_bytes) > target_bytes {
            if cur_segs.len() >= 2 {
                chunks.push((std::mem::take(&mut cur_segs), std::mem::take(&mut cur_recs)));
            } else {
                cur_segs.clear();
                cur_recs.clear();
            }
            cur_bytes = 0;
        }
        cur_bytes = cur_bytes.saturating_add(seg_bytes);
        cur_segs.push(seg);
        cur_recs.extend(seg_recs);
    }
    if cur_segs.len() >= 2 {
        chunks.push((cur_segs, cur_recs));
    }

    let mut compacted = 0u64;
    for (chunk_segs, chunk_recs) in chunks {
        if std::time::Instant::now() >= deadline {
            break;
        }
        let archive_clone = archive.clone();
        let built = tokio::task::spawn_blocking(move || {
            build_compacted_chunk(&archive_clone, chunk_segs, chunk_recs)
        })
        .await??;

        let replaced = commit_compacted_chunk(pool, archive, session_id, built).await?;
        compacted += replaced;
    }

    Ok(compacted)
}

fn build_compacted_chunk(
    archive: &ArchiveConfig,
    segments: Vec<CompactSourceSegment>,
    records: Vec<CompactSourceRecord>,
) -> anyhow::Result<CompactedChunk> {
    let mut decoded_segments: std::collections::HashMap<Uuid, Vec<u8>> =
        std::collections::HashMap::with_capacity(segments.len());
    let source_segment_ids: Vec<Uuid> = segments.iter().map(|s| s.id).collect();

    for segment in segments {
        let compressed = match segment.storage_backend.as_str() {
            "filesystem" => read_archive_file(&archive.filesystem_root, &segment.storage_key)?,
            "postgres" => segment
                .compressed_payload
                .context("archive blob is missing during compaction")?,
            other => anyhow::bail!("unknown archive storage backend {other:?}"),
        };
        anyhow::ensure!(
            sha256_hex(&compressed) == segment.checksum_sha256,
            "archive checksum mismatch during compaction"
        );
        let raw = decompress_with_limit(
            &compressed,
            archive_decode_limit(segment.uncompressed_bytes)?,
        )?;
        decoded_segments.insert(segment.id, raw);
    }

    let mut prepared_records = Vec::with_capacity(records.len());
    let mut expected_record_ids = Vec::with_capacity(records.len());
    for record in &records {
        let raw = decoded_segments
            .get(&record.segment_id)
            .context("missing decoded source segment")?;
        let body = decode_archive_frame_body(raw, record.uncompressed_offset)?;
        anyhow::ensure!(
            body.len() as i64 == record.uncompressed_len,
            "archive body length mismatch during compaction"
        );
        anyhow::ensure!(
            sha256_hex(&body) == record.body_sha256,
            "archive body checksum mismatch during compaction"
        );
        let direction = match record.direction.as_str() {
            ARCHIVE_DIRECTION_REQUEST_BODY => PayloadDirection::RequestBody,
            ARCHIVE_DIRECTION_RESPONSE_BODY => PayloadDirection::ResponseBody,
            other => anyhow::bail!("unknown archive record direction {other:?}"),
        };
        prepared_records.push(prepare_archive_record(
            record.trace_id,
            direction,
            record.content_type.clone(),
            &body,
        )?);
        expected_record_ids.push(record.id);
    }

    let packed_segment = pack_records_with_ldm(prepared_records, archive.compression_level)?;
    let mut repointed_records = Vec::with_capacity(expected_record_ids.len());
    for (index, (record_id, write)) in expected_record_ids
        .iter()
        .zip(packed_segment.writes.iter())
        .enumerate()
    {
        let record_index = i64::try_from(index).context("compacted record index overflow")?;
        repointed_records.push((*record_id, record_index, write.uncompressed_offset));
    }

    Ok(CompactedChunk {
        source_segment_ids,
        expected_record_ids,
        packed_segment,
        repointed_records,
    })
}

async fn commit_compacted_chunk(
    pool: &PgPool,
    archive: &ArchiveConfig,
    session_id: Uuid,
    chunk: CompactedChunk,
) -> anyhow::Result<u64> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(session_id.to_string())
        .execute(&mut *tx)
        .await?;

    // Ensure no source segment or record was deleted or altered while compressing outside the lock.
    let current_record_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM payload_archive_records WHERE segment_id = ANY($1) ORDER BY id",
    )
    .bind(&chunk.source_segment_ids)
    .fetch_all(&mut *tx)
    .await?;

    let mut expected_sorted = chunk.expected_record_ids.clone();
    expected_sorted.sort_unstable();
    if current_record_ids != expected_sorted {
        tx.rollback().await?;
        return Ok(0);
    }

    let new_segment_id = Uuid::new_v4();
    let new_segment_index = next_archive_segment_index(&mut tx, Some(session_id)).await?;
    let storage_key = archive_storage_key(Some(session_id), new_segment_id, new_segment_index);
    let compressed_bytes = usize_to_i64_checked(
        chunk.packed_segment.compressed.len(),
        "archive compressed size",
    )?;
    let record_count = i64::try_from(chunk.packed_segment.writes.len())
        .context("archive record count overflow")?;

    upsert_archive_segment(
        &mut tx,
        new_segment_id,
        Some(session_id),
        new_segment_index,
        chunk.packed_segment.uncompressed_bytes,
        compressed_bytes,
        record_count,
        archive.compression_level,
        archive.storage_backend.as_str(),
        &storage_key,
        &chunk.packed_segment.checksum,
    )
    .await?;

    let (backend, key) = persist_archive_segment(
        &mut tx,
        archive,
        new_segment_id,
        &storage_key,
        chunk.packed_segment.compressed,
    )
    .await?;
    sqlx::query(
        "UPDATE payload_archive_segments SET storage_backend = $2, storage_key = $3 WHERE id = $1",
    )
    .bind(new_segment_id)
    .bind(backend)
    .bind(key)
    .execute(&mut *tx)
    .await?;
    seal_archive_segment(&mut tx, new_segment_id).await?;

    let mut rec_ids = Vec::with_capacity(chunk.repointed_records.len());
    let mut rec_indices = Vec::with_capacity(chunk.repointed_records.len());
    let mut rec_offsets = Vec::with_capacity(chunk.repointed_records.len());
    for (id, idx, offset) in chunk.repointed_records {
        rec_ids.push(id);
        rec_indices.push(idx);
        rec_offsets.push(offset);
    }
    sqlx::query(
        r#"
        UPDATE payload_archive_records AS r
        SET segment_id = $1,
            record_index = u.record_index,
            uncompressed_offset = u.uncompressed_offset
        FROM UNNEST($2::uuid[], $3::bigint[], $4::bigint[]) AS u(id, record_index, uncompressed_offset)
        WHERE r.id = u.id
        "#,
    )
    .bind(new_segment_id)
    .bind(&rec_ids)
    .bind(&rec_indices)
    .bind(&rec_offsets)
    .execute(&mut *tx)
    .await?;

    // Deleting the superseded segments triggers `queue_deleted_archive_file` for filesystem files
    // and cascades `payload_archive_segment_blobs` rows for postgres blobs.
    let removed = sqlx::query(
        r#"
        DELETE FROM payload_archive_segments
        WHERE id = ANY($1)
          AND NOT EXISTS (
              SELECT 1 FROM payload_archive_records r WHERE r.segment_id = payload_archive_segments.id
          )
        "#,
    )
    .bind(&chunk.source_segment_ids)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    tx.commit().await?;
    Ok(removed)
}
