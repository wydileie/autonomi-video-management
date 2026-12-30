#![allow(clippy::unwrap_used)]

#[test]
fn normalizes_cors_origin_without_paths_or_wildcards() {
    assert_eq!(
        autvid_common::normalize_cors_origin("http://localhost:5173/").unwrap(),
        "http://localhost:5173"
    );
    assert!(autvid_common::normalize_cors_origin("*").is_err());
    assert!(autvid_common::normalize_cors_origin("http://localhost/app").is_err());
}

#[test]
fn limits_auth_expiry_and_caps_quotes_at_the_payment_deadline() -> anyhow::Result<()> {
    use super::{quote_ttl_seconds, validate_auth_ttl, MAX_TTL_HOURS};
    validate_auth_ttl("TTL", MAX_TTL_HOURS)?;
    for invalid in [0, -1, MAX_TTL_HOURS + 1, i64::MAX] {
        assert!(validate_auth_ttl("TTL", invalid).is_err());
    }
    assert!(quote_ttl_seconds(0).is_err());
    assert_eq!(quote_ttl_seconds(14_400)?, 14_400);
    assert_eq!(quote_ttl_seconds(48 * 3600)?, 86_400);
    assert_eq!(quote_ttl_seconds(i64::MAX)?, 86_400);
    Ok(())
}
