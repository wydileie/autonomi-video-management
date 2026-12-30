mod cleanup;
mod lease_worker;
mod recovery;
mod scheduling;

pub(crate) use cleanup::{approval_cleanup_loop, cleanup_expired_approvals};
pub(crate) use lease_worker::start_job_workers;
pub(crate) use recovery::recover_interrupted_jobs;
pub(crate) use scheduling::{
    fetch_job_dir, schedule_catalog_publish, schedule_processing_job, schedule_quote_job,
    schedule_upload_job,
};

#[cfg(all(test, feature = "db-tests"))]
use lease_worker::{acquire_next_job, mark_job_failed, mark_job_interrupted};
#[cfg(test)]
use recovery::{decode_requested_resolutions, recover_source_path};
#[cfg(test)]
use scheduling::job_retry_delay_seconds;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use std::{fs, path::PathBuf};

    use serde_json::json;
    use uuid::Uuid;

    use super::{decode_requested_resolutions, job_retry_delay_seconds, recover_source_path};

    #[test]
    fn durable_job_retry_backoff_caps() {
        assert_eq!(job_retry_delay_seconds(1), 30);
        assert_eq!(job_retry_delay_seconds(2), 60);
        assert_eq!(job_retry_delay_seconds(6), 900);
        assert_eq!(job_retry_delay_seconds(20), 900);
    }

    #[test]
    fn recovery_resolution_decode_accepts_arrays_and_legacy_strings() {
        assert_eq!(
            decode_requested_resolutions(Some(json!(["1080p", "720p", "bogus"]))),
            vec!["1080p".to_string(), "720p".to_string()]
        );
        assert_eq!(
            decode_requested_resolutions(Some(json!("480p,360p,unknown"))),
            vec!["480p".to_string(), "360p".to_string()]
        );
        assert!(decode_requested_resolutions(Some(json!({ "bad": true }))).is_empty());
    }

    #[test]
    fn recovery_source_path_prefers_existing_explicit_path_then_original_file() {
        let dir = std::env::temp_dir().join(format!("autvid_job_recover_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let explicit = dir.join("custom-source.mp4");
        let fallback = dir.join("original_upload.mp4");
        fs::write(&explicit, b"explicit").unwrap();
        fs::write(&fallback, b"fallback").unwrap();

        assert_eq!(
            recover_source_path(Some(&dir), Some(explicit.to_str().unwrap())),
            Some(explicit.clone())
        );

        assert_eq!(
            recover_source_path(Some(&dir), Some("/definitely/missing/source.mp4")),
            Some(fallback.clone())
        );

        assert_eq!(
            recover_source_path(Some(&PathBuf::from("/definitely/missing/job-dir")), None),
            None
        );

        let _ = fs::remove_dir_all(dir);
    }
}

#[cfg(all(test, feature = "db-tests"))]
mod db_tests {
    #![allow(clippy::unwrap_used)]
    use std::{
        fs,
        net::SocketAddr,
        path::PathBuf,
        sync::{atomic::AtomicU64, Arc},
    };

    use crate::timestamp::UtcTimestamp;
    use axum::http::HeaderValue;
    use serde_json::json;
    use sqlx::{
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
        Row, SqlitePool,
    };
    use time::Duration;
    use tokio::sync::{Mutex, Semaphore};
    use uuid::Uuid;

    use super::{
        acquire_next_job, mark_job_failed, mark_job_interrupted, recover_interrupted_jobs,
        schedule_processing_job, schedule_upload_job,
    };
    use crate::{
        antd_client::AntdRestClient, config::Config, db::ensure_schema, metrics::AdminMetrics,
        state::AppState, JOB_KIND_PROCESS_VIDEO, JOB_KIND_PUBLISH_CATALOG, JOB_KIND_UPLOAD_VIDEO,
        JOB_STATUS_FAILED, JOB_STATUS_QUEUED, JOB_STATUS_RUNNING, STATUS_ERROR, STATUS_PENDING,
    };

    struct TestDb {
        pool: SqlitePool,
        db_path: PathBuf,
    }

    impl TestDb {
        async fn new() -> Self {
            let db_path = std::env::temp_dir()
                .join(format!("autvid_test_{}.sqlite3", Uuid::new_v4().simple()));
            let connect_options = SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true)
                .foreign_keys(true);
            let pool = SqlitePoolOptions::new()
                .max_connections(5)
                .connect_with(connect_options)
                .await
                .expect("connect test database");
            ensure_schema(&pool).await.expect("run migrations");
            Self { pool, db_path }
        }

        async fn cleanup(self) {
            self.pool.close().await;
            for path in [
                self.db_path.clone(),
                self.db_path.with_extension("sqlite3-wal"),
                self.db_path.with_extension("sqlite3-shm"),
            ] {
                let _ = fs::remove_file(path);
            }
        }
    }

    fn test_config(catalog_state_path: PathBuf, upload_temp_dir: PathBuf) -> Config {
        Config {
            db_path: catalog_state_path.with_file_name("autvid.sqlite3"),
            antd_url: "http://127.0.0.1:9".to_string(),
            antd_internal_token: None,
            antd_payment_mode: "auto".to_string(),
            antd_metadata_payment_mode: "merkle".to_string(),
            admin_username: "admin".to_string(),
            admin_password: "password".to_string(),
            admin_auth_secret: "secret".to_string(),
            admin_auth_ttl_hours: 12,
            admin_auth_cookie_secure: false,
            catalog_state_path,
            catalog_bootstrap_address: None,
            all_catalog_bootstrap_address: None,
            cors_allowed_origins: vec![HeaderValue::from_static("http://localhost")],
            bind_addr: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
            admin_db_min_connections: 1,
            admin_db_max_connections: 5,
            admin_db_connect_timeout_seconds: 5.0,
            admin_request_timeout_seconds: 120.0,
            admin_upload_request_timeout_seconds: 3600.0,
            admin_shutdown_grace_seconds: 1.0,
            upload_temp_dir,
            upload_max_file_bytes: 20 * 1024 * 1024,
            upload_min_free_bytes: 0,
            upload_max_concurrent_saves: 1,
            upload_read_idle_timeout_seconds: 30.0,
            upload_ffprobe_timeout_seconds: 30.0,
            ffmpeg_bin: "ffmpeg".into(),
            ffprobe_bin: "ffprobe".into(),
            hls_segment_duration: 1.0,
            ffmpeg_threads: 1,
            ffmpeg_filter_threads: 1,
            ffmpeg_max_parallel_renditions: 1,
            ffmpeg_rendition_timeout_seconds: 3600.0,
            upload_max_duration_seconds: 3600.0,
            upload_max_source_pixels: 1920 * 1080,
            upload_max_source_long_edge: 1920,
            upload_quote_transcoded_overhead: 1.08,
            upload_quote_max_sample_bytes: 1024,
            final_quote_approval_ttl_seconds: 3600,
            approval_cleanup_interval_seconds: 300,
            antd_upload_verify: false,
            antd_upload_retries: 1,
            antd_upload_timeout_seconds: 30.0,
            antd_quote_concurrency: 1,
            antd_upload_concurrency: 1,
            antd_approve_on_startup: false,
            antd_require_cost_ready: false,
            antd_direct_upload_max_bytes: 1024,
            admin_job_workers: 1,
            admin_job_poll_interval_seconds: 1,
            admin_job_lease_seconds: 60,
            admin_job_max_attempts: 2,
            catalog_publish_job_max_attempts: 2,
        }
    }

    fn test_state(pool: SqlitePool, root_dir: &std::path::Path) -> AppState {
        let metrics = Arc::new(AdminMetrics::default());
        AppState {
            config: Arc::new(test_config(
                root_dir.join("catalog.json"),
                root_dir.join("processing"),
            )),
            pool,
            antd: AntdRestClient::new("http://127.0.0.1:9", 1.0, metrics.clone(), None).unwrap(),
            metrics,
            catalog_lock: Arc::new(Mutex::new(())),
            catalog_publish_lock: Arc::new(Mutex::new(())),
            catalog_publish_epoch: Arc::new(AtomicU64::new(0)),
            active_job: None,
            quote_semaphore: Arc::new(Semaphore::new(1)),
            upload_semaphore: Arc::new(Semaphore::new(1)),
            transcode_semaphore: Arc::new(Semaphore::new(1)),
            upload_save_semaphore: Arc::new(Semaphore::new(1)),
            shutdown: tokio_util::sync::CancellationToken::new(),
            job_notify_tx: tokio::sync::watch::channel(0).0,
        }
    }

    async fn insert_video(pool: &SqlitePool, status: &str, root_dir: &std::path::Path) -> Uuid {
        let video_id = Uuid::new_v4();
        let job_dir = root_dir.join(video_id.to_string());
        fs::create_dir_all(&job_dir).unwrap();
        let source_path = job_dir.join("original_smoke.mp4");
        fs::write(&source_path, b"source").unwrap();
        sqlx::query(
            r#"
            INSERT INTO videos
                (id, title, original_filename, status, job_dir, job_source_path, requested_resolutions)
            VALUES ($1, 'DB Test', 'source.mp4', $2, $3, $4, $5)
            "#,
        )
        .bind(video_id)
        .bind(status)
        .bind(job_dir.to_string_lossy().as_ref())
        .bind(source_path.to_string_lossy().as_ref())
        .bind(json!(["360p"]))
        .execute(pool)
        .await
        .unwrap();
        video_id
    }

    #[tokio::test]
    async fn db_admin_limits_login_and_authenticates_before_body_extraction() {
        let db = TestDb::new().await;
        let root = std::env::temp_dir().join(format!("autvid_route_limits_{}", Uuid::new_v4()));
        let mut state = test_state(db.pool.clone(), &root);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        Arc::make_mut(&mut state.config).bind_addr = address;
        let app = crate::routes::router(&state.config, state.clone()).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{address}");
        let response = client
            .post(format!("{base}/auth/login"))
            .header("content-type", "application/json")
            .body(vec![b' '; 65 * 1024])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
        let response = client
            .post(format!("{base}/videos/upload/quote"))
            .header("content-type", "application/json")
            .body(vec![b'!'; 65 * 1024])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        let response = client
            .post(format!("{base}/auth/login"))
            .header("host", "rebind.example")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FORBIDDEN);
        for _ in 0..19 {
            let response = client
                .post(format!("{base}/auth/login"))
                .header("content-type", "application/json")
                .body("invalid")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        }
        let delayed_at = std::time::Instant::now();
        let response = client
            .post(format!("{base}/auth/login"))
            .json(&json!({"username":"admin","password":"password"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert!(delayed_at.elapsed() >= std::time::Duration::from_secs(2));
        server.abort();
        let _ = server.await;
        let _ = fs::remove_dir_all(root);
        db.cleanup().await;
    }

    #[tokio::test]
    async fn db_job_queue_dedupes_and_leases_without_double_claiming() {
        let db = TestDb::new().await;
        let root_dir = std::env::temp_dir().join(format!("autvid_db_jobs_{}", Uuid::new_v4()));
        let state = test_state(db.pool.clone(), &root_dir);
        let video_id = insert_video(&state.pool, STATUS_PENDING, &root_dir).await;
        let video_id_text = video_id.to_string();

        schedule_processing_job(&state, &video_id_text)
            .await
            .unwrap();
        schedule_processing_job(&state, &video_id_text)
            .await
            .unwrap();
        schedule_upload_job(&state, &video_id_text).await.unwrap();
        schedule_upload_job(&state, &video_id_text).await.unwrap();

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM video_jobs WHERE video_id=$1")
            .bind(video_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(count, 2);

        let first = acquire_next_job(&state, "worker-a").await.unwrap().unwrap();
        let second = acquire_next_job(&state, "worker-b").await.unwrap().unwrap();
        let third = acquire_next_job(&state, "worker-c").await.unwrap();
        assert_ne!(first.id, second.id);
        assert!(third.is_none());

        let running_rows = sqlx::query(
            r#"
            SELECT job_kind, lease_owner, attempts
            FROM video_jobs
            WHERE status=$1
            ORDER BY job_kind
            "#,
        )
        .bind(JOB_STATUS_RUNNING)
        .fetch_all(&state.pool)
        .await
        .unwrap();
        let owners = running_rows
            .iter()
            .map(|row| row.try_get::<String, _>("lease_owner").unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        let kinds = running_rows
            .iter()
            .map(|row| row.try_get::<String, _>("job_kind").unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            owners,
            ["worker-a".to_string(), "worker-b".to_string()].into()
        );
        assert_eq!(
            kinds,
            [
                JOB_KIND_PROCESS_VIDEO.to_string(),
                JOB_KIND_UPLOAD_VIDEO.to_string()
            ]
            .into()
        );
        assert!(running_rows
            .iter()
            .all(|row| row.try_get::<i32, _>("attempts").unwrap() == 1));

        let _ = fs::remove_dir_all(root_dir);
        db.cleanup().await;
    }

    #[tokio::test]
    async fn db_expired_lease_can_be_reclaimed() {
        let db = TestDb::new().await;
        let root_dir = std::env::temp_dir().join(format!("autvid_db_jobs_{}", Uuid::new_v4()));
        let state = test_state(db.pool.clone(), &root_dir);
        let video_id = insert_video(&state.pool, STATUS_PENDING, &root_dir).await;

        schedule_processing_job(&state, &video_id.to_string())
            .await
            .unwrap();
        let first = acquire_next_job(&state, "worker-a").await.unwrap().unwrap();
        sqlx::query(
            r#"
            UPDATE video_jobs
            SET lease_expires_at=$2
            WHERE id=$1
            "#,
        )
        .bind(first.id)
        .bind(UtcTimestamp::now() + Duration::seconds(-1))
        .execute(&state.pool)
        .await
        .unwrap();

        let reclaimed = acquire_next_job(&state, "worker-b").await.unwrap().unwrap();
        assert_eq!(reclaimed.id, first.id);
        assert_eq!(reclaimed.attempts, 2);

        let owner: String = sqlx::query_scalar("SELECT lease_owner FROM video_jobs WHERE id=$1")
            .bind(first.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(owner, "worker-b");
        assert!(!super::lease_worker::renew_lease(&state, &first)
            .await
            .unwrap());
        super::lease_worker::mark_job_succeeded(&state, &first)
            .await
            .unwrap();
        super::lease_worker::mark_job_failed(&state, &first, "stale failure")
            .await
            .unwrap();
        let row = sqlx::query("SELECT status, lease_owner, attempts FROM video_jobs WHERE id=$1")
            .bind(first.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(row.try_get::<String, _>("lease_owner").unwrap(), "worker-b");
        assert_eq!(
            row.try_get::<String, _>("status").unwrap(),
            JOB_STATUS_RUNNING
        );
        assert_eq!(
            row.try_get::<i32, _>("attempts").unwrap(),
            reclaimed.attempts
        );
        assert!(super::lease_worker::renew_lease(&state, &reclaimed)
            .await
            .unwrap());

        let _ = fs::remove_dir_all(root_dir);
        db.cleanup().await;
    }

    #[tokio::test]
    async fn db_graceful_shutdown_requeues_active_lease() {
        let db = TestDb::new().await;
        let root_dir = std::env::temp_dir().join(format!("autvid_db_jobs_{}", Uuid::new_v4()));
        let state = test_state(db.pool.clone(), &root_dir);
        let video_id = insert_video(&state.pool, STATUS_PENDING, &root_dir).await;

        schedule_processing_job(&state, &video_id.to_string())
            .await
            .unwrap();
        let leased = acquire_next_job(&state, "worker-a").await.unwrap().unwrap();
        mark_job_interrupted(&state, leased.id, "worker-a")
            .await
            .unwrap();

        let row = sqlx::query(
            r#"
            SELECT status, lease_owner, lease_expires_at, last_error
            FROM video_jobs
            WHERE id=$1
            "#,
        )
        .bind(leased.id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(
            row.try_get::<String, _>("status").unwrap(),
            JOB_STATUS_QUEUED
        );
        assert!(row
            .try_get::<Option<String>, _>("lease_owner")
            .unwrap()
            .is_none());
        assert!(row
            .try_get::<Option<UtcTimestamp>, _>("lease_expires_at")
            .unwrap()
            .is_none());
        assert_eq!(
            row.try_get::<String, _>("last_error").unwrap(),
            "Interrupted by graceful shutdown; job was requeued."
        );

        let _ = fs::remove_dir_all(root_dir);
        db.cleanup().await;
    }

    #[tokio::test]
    async fn db_failed_jobs_retry_then_mark_video_terminal() {
        let db = TestDb::new().await;
        let root_dir = std::env::temp_dir().join(format!("autvid_db_jobs_{}", Uuid::new_v4()));
        let state = test_state(db.pool.clone(), &root_dir);
        let video_id = insert_video(&state.pool, STATUS_PENDING, &root_dir).await;

        schedule_processing_job(&state, &video_id.to_string())
            .await
            .unwrap();
        let first = acquire_next_job(&state, "worker-a").await.unwrap().unwrap();
        assert_eq!(first.max_attempts, 2);
        mark_job_failed(&state, &first, "temporary failure")
            .await
            .unwrap();

        let retry =
            sqlx::query("SELECT status, last_error, lease_owner FROM video_jobs WHERE id=$1")
                .bind(first.id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(
            retry.try_get::<String, _>("status").unwrap(),
            JOB_STATUS_QUEUED
        );
        assert_eq!(
            retry.try_get::<String, _>("last_error").unwrap(),
            "temporary failure"
        );
        assert!(retry
            .try_get::<Option<String>, _>("lease_owner")
            .unwrap()
            .is_none());

        sqlx::query("UPDATE video_jobs SET run_after=$2 WHERE id=$1")
            .bind(first.id)
            .bind(UtcTimestamp::now())
            .execute(&state.pool)
            .await
            .unwrap();
        let second = acquire_next_job(&state, "worker-b").await.unwrap().unwrap();
        assert_eq!(second.attempts, 2);
        mark_job_failed(&state, &second, "permanent failure")
            .await
            .unwrap();

        let final_status: String = sqlx::query_scalar("SELECT status FROM video_jobs WHERE id=$1")
            .bind(first.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(final_status, JOB_STATUS_FAILED);
        let video = sqlx::query("SELECT status, error_message FROM videos WHERE id=$1")
            .bind(video_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(video.try_get::<String, _>("status").unwrap(), STATUS_ERROR);
        assert_eq!(
            video.try_get::<String, _>("error_message").unwrap(),
            "permanent failure"
        );

        let _ = fs::remove_dir_all(root_dir);
        db.cleanup().await;
    }

    #[tokio::test]
    async fn db_requote_requires_gateway_confirmation_of_unpaid_revocation() {
        for unpaid in [Some(true), Some(false), None] {
            let db = TestDb::new().await;
            let root = std::env::temp_dir().join(format!("autvid_db_requote_{}", Uuid::new_v4()));
            let mut state = test_state(db.pool.clone(), &root);
            let video = insert_video(&state.pool, "uploading", &root).await;
            sqlx::query("UPDATE videos SET approved_quote_id='original-quote' WHERE id=$1")
                .bind(video)
                .execute(&state.pool)
                .await
                .unwrap();
            schedule_upload_job(&state, &video.to_string())
                .await
                .unwrap();
            let job = acquire_next_job(&state, "worker").await.unwrap().unwrap();
            let expected = format!("{}:worker:1", job.id);
            let app = axum::Router::new().route(
                "/v1/payments/approvals/original-quote/cancel-unpaid",
                axum::routing::post(move |headers: axum::http::HeaderMap| async move {
                    assert_eq!(headers["x-payment-lease"].to_str().unwrap(), expected);
                    if unpaid.is_none() {
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }
                    axum::Json(json!({"cancelled_unpaid": unpaid}))
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            state.antd = AntdRestClient::new(&url, 1.0, state.metrics.clone(), None).unwrap();
            mark_job_failed(&state, &job, "payment_recovery_required: approved storage started; approval_required: price increased").await.unwrap();
            let status: String = sqlx::query_scalar("SELECT status FROM videos WHERE id=$1")
                .bind(video)
                .fetch_one(&state.pool)
                .await
                .unwrap();
            assert_eq!(
                status,
                if unpaid == Some(true) {
                    "approval_required"
                } else {
                    "payment_recovery_required"
                }
            );
            server.abort();
            let _ = fs::remove_dir_all(root);
            db.cleanup().await;
        }
    }

    #[tokio::test]
    async fn db_exhausted_approved_upload_keeps_recovery_identity() {
        let db = TestDb::new().await;
        let root = std::env::temp_dir().join(format!("autvid_db_paid_{}", Uuid::new_v4()));
        let state = test_state(db.pool.clone(), &root);
        let video = insert_video(&state.pool, "uploading", &root).await;
        sqlx::query("UPDATE videos SET approved_quote_id='original-quote' WHERE id=$1")
            .bind(video)
            .execute(&state.pool)
            .await
            .unwrap();
        schedule_upload_job(&state, &video.to_string())
            .await
            .unwrap();
        sqlx::query("UPDATE video_jobs SET max_attempts=1 WHERE video_id=$1")
            .bind(video)
            .execute(&state.pool)
            .await
            .unwrap();
        let job = acquire_next_job(&state, "worker").await.unwrap().unwrap();
        mark_job_failed(&state, &job, "database busy after storing segment")
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT status FROM videos WHERE id=$1")
                .bind(video)
                .fetch_one(&state.pool)
                .await
                .unwrap(),
            "payment_recovery_required"
        );
        let error = crate::pipeline::paid_phase(async {
            Err(crate::pipeline::payment_api(
                "approval_required: catalog changed",
            ))
        })
        .await
        .unwrap_err();
        assert!(error.detail.starts_with("payment_recovery_required:"));
        let _ = fs::remove_dir_all(root);
        db.cleanup().await;
    }

    #[tokio::test]
    async fn db_catalog_file_only_exposes_committed_snapshots() {
        let db = TestDb::new().await;
        let root_dir = std::env::temp_dir().join(format!("autvid_db_catalog_{}", Uuid::new_v4()));
        let state = test_state(db.pool.clone(), &root_dir);
        fs::create_dir_all(&root_dir).unwrap();
        fs::write(&state.config.catalog_state_path, "old snapshot").unwrap();
        let snapshot = json!({"published_address":"committed-address", "all_address":"all-address",
            "published":{"videos":[]}, "all":{"videos":[]}})
        .to_string();
        let mut tx = crate::db::begin_immediate(&state.pool).await.unwrap();
        sqlx::query("INSERT INTO application_state(key,value) VALUES('catalog_snapshot',$1)")
            .bind(&snapshot)
            .execute(&mut *tx)
            .await
            .unwrap();
        // Deferred foreign keys permit writes but reject the COMMIT itself.
        sqlx::raw_sql("CREATE TABLE commit_guard (parent TEXT REFERENCES application_state(key) DEFERRABLE INITIALLY DEFERRED); INSERT INTO commit_guard VALUES('missing');")
            .execute(&mut *tx).await.unwrap();
        assert!(crate::catalog::payments::commit_snapshot(&state, tx)
            .await
            .is_err());
        assert_eq!(
            fs::read_to_string(&state.config.catalog_state_path).unwrap(),
            "old snapshot"
        );
        let mut tx = crate::db::begin_immediate(&state.pool).await.unwrap();
        sqlx::query("INSERT INTO application_state(key,value) VALUES('catalog_snapshot',$1)")
            .bind(&snapshot)
            .execute(&mut *tx)
            .await
            .unwrap();
        crate::catalog::payments::commit_snapshot(&state, tx)
            .await
            .unwrap();
        let file: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&state.config.catalog_state_path).unwrap())
                .unwrap();
        assert_eq!(file["published_catalog_address"], "committed-address");
        // A lagging file must not replace the newer database address during refresh.
        fs::write(
            &state.config.catalog_state_path,
            json!({"catalog_address":"stale-address"}).to_string(),
        )
        .unwrap();
        crate::catalog::refresh_local_catalog_from_db(&state, "test")
            .await
            .unwrap();
        let file: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&state.config.catalog_state_path).unwrap())
                .unwrap();
        assert_eq!(file["published_catalog_address"], "committed-address");
        let _ = fs::remove_dir_all(root_dir);
        db.cleanup().await;
    }

    #[tokio::test]
    async fn db_catalog_recovery_takes_precedence_over_nested_approval_error() {
        let db = TestDb::new().await;
        let root_dir = std::env::temp_dir().join(format!("autvid_db_jobs_{}", Uuid::new_v4()));
        let state = test_state(db.pool.clone(), &root_dir);
        sqlx::query("INSERT INTO catalog_approvals(id,plan,state,created_at) VALUES('quote','{}','uploading',$1)")
            .bind(UtcTimestamp::now()).execute(&state.pool).await.unwrap();
        sqlx::query("INSERT INTO video_jobs(id,job_kind,status,max_attempts,run_after,payment_quote_id) VALUES($1,'finalize_catalog','queued',2,$2,'quote')")
            .bind(Uuid::new_v4()).bind(UtcTimestamp::now()).execute(&state.pool).await.unwrap();
        let job = acquire_next_job(&state, "worker-a").await.unwrap().unwrap();
        mark_job_failed(&state, &job,
            "payment_recovery_required: budget changed after storage payment intent; approval_required: aggregate spending cap exceeded")
            .await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT state FROM catalog_approvals WHERE id='quote'")
                .fetch_one(&state.pool)
                .await
                .unwrap(),
            "payment_recovery_required"
        );
        // A new quote must not replace the original potentially paid operation.
        let error = crate::catalog::payments::prepare(&state).await.unwrap_err();
        assert!(error.detail.contains("resume or reconcile"));
        db.cleanup().await;
    }

    #[tokio::test]
    async fn db_recovery_requeues_running_jobs_and_pending_catalog_publish() {
        let db = TestDb::new().await;
        let root_dir = std::env::temp_dir().join(format!("autvid_db_jobs_{}", Uuid::new_v4()));
        fs::create_dir_all(&root_dir).unwrap();
        let state = test_state(db.pool.clone(), &root_dir);
        let video_id = insert_video(&state.pool, STATUS_PENDING, &root_dir).await;
        fs::write(
            &state.config.catalog_state_path,
            serde_json::to_string(&json!({
                "catalog_address": "",
                "publish_pending": true,
                "catalog": { "videos": [] }
            }))
            .unwrap(),
        )
        .unwrap();

        sqlx::query(
            r#"
            INSERT INTO video_jobs
                (id, job_kind, status, attempts, max_attempts, lease_owner, lease_expires_at, run_after)
            VALUES ($1, $2, $3, 1, 2, 'old-worker', $4, $5)
            "#,
        )
        .bind(Uuid::new_v4())
        .bind(JOB_KIND_PUBLISH_CATALOG)
        .bind(JOB_STATUS_RUNNING)
        .bind(UtcTimestamp::now() + Duration::seconds(-1))
        .bind(UtcTimestamp::now())
        .execute(&state.pool)
        .await
        .unwrap();

        recover_interrupted_jobs(state.clone()).await.unwrap();

        let running_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM video_jobs WHERE status=$1")
                .bind(JOB_STATUS_RUNNING)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(running_count, 0);
        let process_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM video_jobs WHERE job_kind=$1 AND video_id=$2 AND status=$3",
        )
        .bind(JOB_KIND_PROCESS_VIDEO)
        .bind(video_id)
        .bind(JOB_STATUS_QUEUED)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(process_count, 1);
        let catalog_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM video_jobs WHERE job_kind=$1 AND status=$2")
                .bind(JOB_KIND_PUBLISH_CATALOG)
                .bind(JOB_STATUS_QUEUED)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(catalog_count, 1);

        let _ = fs::remove_dir_all(root_dir);
        db.cleanup().await;
    }
}
