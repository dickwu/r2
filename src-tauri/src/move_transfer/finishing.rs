//! Post-upload finishing tasks (cache update, delete source)

use crate::commands::delete_cache::queue_cache_after_delete;
use crate::commands::upload_cache::{
    update_cache_after_upload, update_cache_after_write, CacheEventSink,
};
use crate::db::cache_scope::{existing_write_scope, in_optional_scope};
use crate::db::move_sessions::{get_move_journal, save_move_journal, SourceIdentity};
use crate::db::MoveSession;
use aws_sdk_s3::error::ProvideErrorMetadata;
use chrono::Utc;
use log::info;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tauri::AppHandle;

use super::config::MoveConfig;
use super::planner::{
    head_identity_checked, native_aws, storage_error, verified_destination, TRANSFER_MARKER,
};

#[derive(Debug, PartialEq, Eq)]
enum DeleteGuard<'a> {
    Version(&'a str),
    Etag(&'a str),
    Unverified,
}

fn delete_guard<'a>(config: &MoveConfig, source: &'a SourceIdentity) -> DeleteGuard<'a> {
    if let Some(version) = source.version_id.as_deref() {
        return DeleteGuard::Version(version);
    }
    if native_aws(config) {
        DeleteGuard::Etag(&source.etag)
    } else {
        DeleteGuard::Unverified
    }
}

fn check_control(cancelled: &AtomicBool, paused: &AtomicBool) -> Result<(), String> {
    if cancelled.load(Ordering::SeqCst) {
        return Err("cancelled: Copy verified; source retained".into());
    }
    if paused.load(Ordering::SeqCst) {
        return Err("paused: Copy verified; source retained".into());
    }
    Ok(())
}

/// Record the moved object in the destination account's cache. If that was not
/// filled through `dest_config`, its folder is only marked for listing again.
pub(crate) async fn run_cache_operations(
    app: &impl CacheEventSink,
    session: &MoveSession,
    dest_config: &MoveConfig,
    uploaded_size: u64,
) {
    info!(
        "finishing_cache_start: {} {}/{} key={} size={}",
        session.id, session.dest_account_id, session.dest_bucket, session.dest_key, uploaded_size
    );
    let scope = existing_write_scope(&dest_config.cache_config(&session.dest_account_id)).await;
    let last_modified = Utc::now().to_rfc3339();
    let update = update_cache_after_upload(
        app,
        &session.dest_bucket,
        &session.dest_account_id,
        &session.dest_key,
        uploaded_size as i64,
        &last_modified,
    );
    update_cache_after_write(scope, update).await;
    info!(
        "finishing_cache_done: {} {}/{} key={}",
        session.id, session.dest_account_id, session.dest_bucket, session.dest_key
    );
}

/// Drop the moved object from the source account's cache, under the same condition.
async fn forget_source(
    app: impl CacheEventSink + Send + Sync + 'static,
    session: &MoveSession,
    source_config: &MoveConfig,
) {
    let scope = existing_write_scope(&source_config.cache_config(&session.source_account_id)).await;
    let queued = queue_cache_after_delete(
        app,
        session.source_bucket.clone(),
        session.source_account_id.clone(),
        session.source_key.clone(),
    );
    in_optional_scope(scope, queued).await;
}

/// Resume only source deletion after checking the durable destination receipt.
/// There is no unconditional DELETE fallback for an unverified provider.
pub(crate) async fn run_delete_original(
    app: &AppHandle,
    session: &MoveSession,
    source_config: &MoveConfig,
    dest_config: &MoveConfig,
    cancelled: &Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
) -> Result<(), String> {
    check_control(cancelled, paused)?;
    let mut journal = get_move_journal(&session.id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Missing move journal; source retained")?;
    journal
        .metrics
        .verification_started_at_ms
        .get_or_insert_with(|| chrono::Utc::now().timestamp_millis());
    save_move_journal(&journal)
        .await
        .map_err(|e| format!("Cannot persist verification metrics: {e}"))?;
    let (destination, head) = super::stream::protocol::interruptible(
        cancelled,
        paused,
        head_identity_checked(dest_config, &session.dest_key, cancelled, paused),
    )
    .await??
    .ok_or("conflict: Verified destination disappeared; source retained")?;
    verified_destination(
        &journal,
        &destination,
        head.metadata()
            .and_then(|m| m.get(TRANSFER_MARKER))
            .map(String::as_str),
    )?;
    let source = super::stream::protocol::interruptible(
        cancelled,
        paused,
        head_identity_checked(source_config, &session.source_key, cancelled, paused),
    )
    .await??;
    journal.metrics.verification_completed_at_ms = Some(chrono::Utc::now().timestamp_millis());
    if let Some((identity, _)) = source {
        if identity != journal.source {
            return Err(
                "conflict: Source changed after copying; the current source has been retained"
                    .into(),
            );
        }
        journal
            .metrics
            .delete_started_at_ms
            .get_or_insert_with(|| chrono::Utc::now().timestamp_millis());
        journal.stage = "delete_pending".into();
        save_move_journal(&journal)
            .await
            .map_err(|e| format!("Cannot persist pending deletion: {e}"))?;
        let mut guard = delete_guard(source_config, &journal.source);
        if guard == DeleteGuard::Unverified
            && source_config
                .supports_condition(crate::providers::conditional::Condition::DeleteMatch)
                .await?
        {
            guard = DeleteGuard::Etag(&journal.source.etag);
        }
        if guard == DeleteGuard::Unverified {
            return Err("needs_action: Copy verified and source retained: conditional deletion has not been verified for this provider. Remove the source separately after review.".into());
        }
        check_control(cancelled, paused)?;
        let client = source_config.client().await?;
        let request = client
            .delete_object()
            .bucket(source_config.bucket())
            .key(&session.source_key);
        let request = match guard {
            DeleteGuard::Version(version) => request.version_id(version),
            DeleteGuard::Etag(etag) => request.if_match(etag),
            DeleteGuard::Unverified => unreachable!(),
        };
        journal.stage = "delete_unknown".into();
        save_move_journal(&journal)
            .await
            .map_err(|e| format!("Cannot persist deletion intent: {e}"))?;
        check_control(cancelled, paused)?;
        if let Err(error) =
            super::stream::protocol::interruptible(cancelled, paused, request.send()).await?
        {
            let reason = storage_error(
                "DeleteObject",
                error.as_service_error().and_then(|e| e.code()),
                error.raw_response().map(|r| r.status().as_u16()),
                &error,
                true,
            );
            if reason.starts_with("outcome_unknown:") {
                return Err(reason);
            }
            journal.stage = "delete_pending".into();
            save_move_journal(&journal)
                .await
                .map_err(|e| e.to_string())?;
            return Err(
                if reason.starts_with("needs_auth:") || reason.starts_with("conflict:") {
                    reason
                } else {
                    format!("delete_pending: {reason}")
                },
            );
        }
        // Deleting a pinned version must never delete another version that
        // became current. Exposing an older version is visible to the user.
        if journal.source.version_id.is_some()
            && super::stream::protocol::interruptible(
                cancelled,
                paused,
                head_identity_checked(source_config, &session.source_key, cancelled, paused),
            )
            .await??
            .is_some()
        {
            journal.stage = "delete_pending".into();
            save_move_journal(&journal)
                .await
                .map_err(|e| e.to_string())?;
            return Err("needs_action: Copied source version was removed; a different version remains at the source key and has been retained".into());
        }
    }
    journal.metrics.delete_completed_at_ms = Some(chrono::Utc::now().timestamp_millis());
    journal.stage = "complete".into();
    save_move_journal(&journal)
        .await
        .map_err(|e| format!("Cannot persist completed deletion: {e}"))?;
    forget_source(app.clone(), session, source_config).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::upload_cache::RecordedCacheEvents;
    use crate::db::cache_scope::{in_scope, CacheScope};
    use crate::db::{self, minio_accounts::create_minio_account};
    use crate::providers::minio::MinioConfig;

    async fn cached_account(host: &str) -> (String, MoveConfig, CacheScope) {
        db::init_test_db().await;
        let account = create_minio_account(None, "key", "secret", "http", host, true)
            .await
            .unwrap()
            .id;
        let config = MoveConfig::Minio(MinioConfig {
            bucket: String::new(),
            access_key_id: "key".into(),
            secret_access_key: "secret".into(),
            endpoint_scheme: "http".into(),
            endpoint_host: host.into(),
            force_path_style: true,
        });
        let scope = CacheScope::capture(&config.cache_config(&account))
            .await
            .unwrap();
        (account, config, scope)
    }

    fn finished(account: &str, source: (&str, &str), dest: (&str, &str)) -> MoveSession {
        MoveSession {
            id: "finished-move".into(),
            source_key: source.1.into(),
            dest_key: dest.1.into(),
            source_bucket: source.0.into(),
            source_account_id: account.into(),
            source_provider: "minio".into(),
            dest_bucket: dest.0.into(),
            dest_account_id: account.into(),
            dest_provider: "minio".into(),
            delete_original: true,
            file_size: 0,
            progress: 100,
            status: "finishing".into(),
            error: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    /// What a search for ".jpg" and the status bar show for one bucket.
    async fn shown(scope: &CacheScope, bucket: &str) -> (Vec<String>, i64, i64) {
        let account = &scope.account_id;
        in_scope(scope.clone(), async {
            let search = db::search_cached_files(bucket, account, ".jpg")
                .await
                .unwrap();
            let totals = db::get_bucket_summary(bucket, account).await.unwrap();
            let keys = search.files.into_iter().map(|file| file.key).collect();
            (keys, totals.total_files, totals.total_size)
        })
        .await
    }

    #[tokio::test]
    async fn a_finished_move_updates_the_cached_rows_and_totals() {
        let (account, config, scope) = cached_account("finished-move.test").await;
        let events = RecordedCacheEvents::default();
        let session = finished(
            &account,
            ("photos", "trip/beach.jpg"),
            ("archive", "2026/beach.jpg"),
        );
        run_cache_operations(&events, &session, &config, 7).await;

        assert_eq!(
            shown(&scope, "archive").await,
            (vec!["2026/beach.jpg".to_string()], 1, 7)
        );
        // Another bucket may be open by now.
        let (event, payload) = events.0.into_inner().unwrap().remove(0);
        assert_eq!(event, "cache-updated");
        assert_eq!(payload["bucket"], "archive");
        assert_eq!(payload["account_id"], account.as_str());
    }

    #[tokio::test]
    async fn a_moved_source_leaves_the_cache_unless_its_key_is_written_again() {
        let (account, config, scope) = cached_account("moved-source.test").await;
        let write = |key: &'static str, size: u64| {
            let session = finished(&account, ("inbox", key), ("photos", key));
            let config = &config;
            async move {
                run_cache_operations(&RecordedCacheEvents::default(), &session, config, size).await
            }
        };
        write("beach.jpg", 7).await;
        write("current.jpg", 5).await;
        for key in ["beach.jpg", "current.jpg"] {
            let session = finished(&account, ("photos", key), ("archive", key));
            forget_source(RecordedCacheEvents::default(), &session, &config).await;
        }
        // The deletes reach the cache together, a moment later.
        write("current.jpg", 9).await;

        for _ in 0..60 {
            if shown(&scope, "photos").await.0.len() < 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(
            shown(&scope, "photos").await,
            (vec!["current.jpg".to_string()], 1, 9)
        );
    }

    #[test]
    fn unversioned_custom_provider_cannot_fall_back_to_unconditional_delete() {
        let config = MoveConfig::R2(crate::r2::R2Config {
            account_id: "account".into(),
            bucket: "bucket".into(),
            access_key_id: "key".into(),
            secret_access_key: "secret".into(),
        });
        let mut identity = SourceIdentity {
            size: 1,
            etag: "etag".into(),
            version_id: None,
        };
        assert_eq!(delete_guard(&config, &identity), DeleteGuard::Unverified);
        identity.version_id = Some("immutable-version".into());
        assert_eq!(
            delete_guard(&config, &identity),
            DeleteGuard::Version("immutable-version")
        );
    }
    #[test]
    fn native_aws_deletion_is_conditional() {
        let config = MoveConfig::Aws(crate::providers::aws::AwsConfig {
            bucket: "bucket".into(),
            access_key_id: "key".into(),
            secret_access_key: "secret".into(),
            region: "us-east-1".into(),
            endpoint_scheme: None,
            endpoint_host: None,
            force_path_style: false,
        });
        let identity = SourceIdentity {
            size: 1,
            etag: "etag".into(),
            version_id: None,
        };
        assert_eq!(delete_guard(&config, &identity), DeleteGuard::Etag("etag"));
    }
}
