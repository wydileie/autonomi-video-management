//! Keep the existing SQLite TEXT ordering and catalog timestamp representation.
//! SQLx's default time encoder uses Z and strips trailing fractional zeros.
use sqlx::{encode::IsNull, error::BoxDynError, Database, Decode, Encode, Sqlite, Type};
use time::{Duration, OffsetDateTime, UtcOffset};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct UtcTimestamp(OffsetDateTime);

impl UtcTimestamp {
    pub(crate) fn now() -> Self {
        Self(OffsetDateTime::now_utc())
    }

    pub(crate) fn from_unix_timestamp(seconds: i64) -> Option<Self> {
        OffsetDateTime::from_unix_timestamp(seconds).ok().map(Self)
    }

    pub(crate) fn unix_timestamp(self) -> i64 {
        self.0.unix_timestamp()
    }

    pub(crate) fn to_rfc3339(self) -> String {
        let dt = self.0;
        let nanos = dt.nanosecond();
        let fraction = match nanos {
            0 => String::new(),
            n if n.is_multiple_of(1_000_000) => format!(".{:03}", n / 1_000_000),
            n if n.is_multiple_of(1_000) => format!(".{:06}", n / 1_000),
            n => format!(".{n:09}"),
        };
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}+00:00",
            dt.year(),
            u8::from(dt.month()),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second()
        )
    }
}

impl std::ops::Add<Duration> for UtcTimestamp {
    type Output = Self;
    fn add(self, rhs: Duration) -> Self {
        Self(self.0 + rhs)
    }
}

impl std::ops::Sub for UtcTimestamp {
    type Output = Duration;
    fn sub(self, rhs: Self) -> Duration {
        self.0 - rhs.0
    }
}

impl Type<Sqlite> for UtcTimestamp {
    fn type_info() -> <Sqlite as Database>::TypeInfo {
        <OffsetDateTime as Type<Sqlite>>::type_info()
    }
    fn compatible(ty: &<Sqlite as Database>::TypeInfo) -> bool {
        <OffsetDateTime as Type<Sqlite>>::compatible(ty)
    }
}

impl Decode<'_, Sqlite> for UtcTimestamp {
    fn decode(value: <Sqlite as Database>::ValueRef<'_>) -> Result<Self, BoxDynError> {
        <OffsetDateTime as Decode<Sqlite>>::decode(value)?
            .checked_to_offset(UtcOffset::UTC)
            .map(Self)
            .ok_or_else(|| "timestamp outside UTC range".into())
    }
}

impl Encode<'_, Sqlite> for UtcTimestamp {
    fn encode_by_ref(
        &self,
        buf: &mut <Sqlite as Database>::ArgumentBuffer,
    ) -> Result<IsNull, BoxDynError> {
        Encode::<Sqlite>::encode(self.to_rfc3339(), buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn legacy_sqlite_timestamps_round_trip_and_sort() -> Result<(), sqlx::Error> {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await?;
        for fraction in ["", ".100", ".120100", ".120100010"] {
            let legacy = format!("2026-12-30T12:34:56{fraction}+00:00");
            let ts: UtcTimestamp = sqlx::query_scalar("SELECT ?")
                .bind(&legacy)
                .fetch_one(&db)
                .await?;
            assert_eq!(ts.to_rfc3339(), legacy);
            let matches: bool = sqlx::query_scalar("SELECT ?1 = ?2 AND ?1 < ?3")
                .bind(&legacy)
                .bind(ts)
                .bind(ts + Duration::NANOSECOND)
                .fetch_one(&db)
                .await?;
            assert!(matches);
        }
        let default_ts: UtcTimestamp =
            sqlx::query_scalar("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', '2026-12-30 12:34:56.123')")
                .fetch_one(&db)
                .await?;
        assert_eq!(default_ts.to_rfc3339(), "2026-12-30T12:34:56.123+00:00");
        let epoch: UtcTimestamp = sqlx::query_scalar("SELECT '1970-01-01 00:00:00'")
            .fetch_one(&db)
            .await?;
        assert_eq!(epoch.unix_timestamp(), 0);
        let offset: UtcTimestamp = sqlx::query_scalar("SELECT '1970-01-01T01:00:00+01:00'")
            .fetch_one(&db)
            .await?;
        assert_eq!(offset, epoch);
        assert!(UtcTimestamp::from_unix_timestamp(i64::MAX).is_none());
        Ok(())
    }
}
