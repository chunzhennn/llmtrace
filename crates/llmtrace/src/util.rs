//! Shared low-level helpers used across proxy, auth, trace, and storage modules.

use std::future::Future;
use std::time::Duration;

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Return the longest valid UTF-8 prefix of `value` with at most `max_bytes` bytes.
pub fn truncate_utf8_prefix(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let end = value.floor_char_boundary(max_bytes);
    &value[..end]
}

/// Truncate `value` to at most `max_bytes` bytes on a UTF-8 char boundary.
pub fn truncate_utf8_string(value: &str, max_bytes: usize) -> String {
    truncate_utf8_prefix(value, max_bytes).to_string()
}

/// Truncate an owned `String` in place to at most `max_bytes` bytes, returning `(value, truncated)`.
pub fn truncate_utf8_owned(mut value: String, max_bytes: usize) -> (String, bool) {
    if value.len() <= max_bytes {
        return (value, false);
    }
    let end = value.floor_char_boundary(max_bytes);
    value.truncate(end);
    (value, true)
}

/// Constant-time comparison of arbitrary byte slices using fixed-size SHA-256 digests
/// so slice length differences do not cause early returns.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    bool::from(Sha256::digest(left).ct_eq(&Sha256::digest(right)))
}

/// Run an async fallible operation with an explicit timeout and contextual error message.
pub async fn with_timeout<T, F>(
    operation: &str,
    timeout_duration: Duration,
    future: F,
) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
{
    match tokio::time::timeout(timeout_duration, future).await {
        Ok(result) => result,
        Err(_) => anyhow::bail!(
            "{operation} timed out after {} ms",
            timeout_duration.as_millis()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_truncation_respects_char_boundaries() {
        assert_eq!(truncate_utf8_prefix("hello", 10), "hello");
        assert_eq!(truncate_utf8_prefix("a🙂b", 2), "a");
        assert_eq!(truncate_utf8_prefix("a🙂b", 5), "a🙂");
        assert_eq!(
            truncate_utf8_owned("中文test".to_string(), 4),
            ("中".to_string(), true)
        );
        assert_eq!(
            truncate_utf8_owned("ok".to_string(), 4),
            ("ok".to_string(), false)
        );
    }

    #[test]
    fn constant_time_eq_handles_equal_and_unequal_lengths() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"short"));
    }
}
