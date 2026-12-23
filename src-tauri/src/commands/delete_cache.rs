use crate::commands::cache_events::{
    get_unique_parent_paths, CacheUpdatedEvent, PathsRemovedEvent,
};
use crate::commands::upload_cache::CacheEventSink;
use crate::db;
use crate::db::cache_scope::CacheScope;
use log::{error, info};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::sleep;

/// Deletes waiting to be applied, grouped by bucket, account and the cache
/// scope each was reported in (None when the caller had none).
type PendingDeletes = HashMap<(String, String, Option<CacheScope>), HashSet<String>>;

struct DeleteCacheQueueState {
    pending: PendingDeletes,
    scheduled: bool,
}

static DELETE_CACHE_QUEUE: OnceLock<Mutex<DeleteCacheQueueState>> = OnceLock::new();

fn delete_cache_queue() -> &'static Mutex<DeleteCacheQueueState> {
    DELETE_CACHE_QUEUE.get_or_init(|| {
        Mutex::new(DeleteCacheQueueState {
            pending: HashMap::new(),
            scheduled: false,
        })
    })
}

/// Update cache after a single file deletion.
/// Handles file cache, directory tree updates, and emits appropriate events.
pub(crate) async fn update_cache_after_delete(
    app: &impl CacheEventSink,
    bucket: &str,
    account_id: &str,
    key: &str,
) -> Result<(), String> {
    if db::cache_scope::current_scope().is_none() {
        // This write has no scope (e.g. a Move with another token than the
        // cached one): its rows cannot be attributed to this namespace.
        db::file_cache::relist_unscoped_writes(bucket, account_id, &[key])
            .await
            .map_err(|e| e.to_string())?;
        app.emit_cache_event(
            "cache-updated",
            bucket,
            account_id,
            CacheUpdatedEvent {
                action: "delete".into(),
                affected_paths: get_unique_parent_paths(&[key.to_string()]),
            },
        );
        return Ok(());
    }

    let mutation_token = db::begin_local_cache_mutation(bucket, account_id)
        .await
        .map_err(|e| format!("Failed to start cache mutation: {}", e))?;
    let mutation_result = async {
        let file_size = db::delete_cached_file(bucket, account_id, key)
            .await
            .map_err(|e| format!("Failed to update file cache: {}", e))?;
        let removed_paths = if let Some(file_size) = file_size {
            db::update_directory_tree_for_delete(bucket, account_id, key, file_size)
                .await
                .map_err(|e| format!("Failed to update directory tree: {}", e))?
        } else {
            Vec::new()
        };
        let affected_paths = get_unique_parent_paths(&[key.to_string()]);
        let _ =
            db::prefix_sync::touch_prefix_sync_times_if_exists(bucket, account_id, &affected_paths)
                .await;
        Ok::<_, String>((removed_paths, affected_paths))
    }
    .await;
    let finish_result = db::finish_local_cache_mutation(bucket, account_id, &mutation_token)
        .await
        .map_err(|e| format!("Failed to finish cache mutation: {}", e));
    let (removed_paths, affected_paths) = match mutation_result {
        Ok(value) => {
            finish_result?;
            value
        }
        Err(error) => {
            let _ = finish_result;
            return Err(error);
        }
    };

    if !removed_paths.is_empty() {
        app.emit_cache_event(
            "paths-removed",
            bucket,
            account_id,
            PathsRemovedEvent { removed_paths },
        );
    }

    app.emit_cache_event(
        "cache-updated",
        bucket,
        account_id,
        CacheUpdatedEvent {
            action: "delete".to_string(),
            affected_paths,
        },
    );

    Ok(())
}

/// Update cache after batch file deletion.
/// Handles file cache, directory tree updates, and emits appropriate events.
pub(crate) async fn update_cache_after_batch_delete(
    app: &impl CacheEventSink,
    bucket: &str,
    account_id: &str,
    deleted_keys: &[String],
) -> Result<(), String> {
    if deleted_keys.is_empty() {
        return Ok(());
    }

    if db::cache_scope::current_scope().is_none() {
        // This write has no scope (e.g. a Move with another token than the
        // cached one): its rows cannot be attributed to this namespace.
        let keys: Vec<&str> = deleted_keys.iter().map(String::as_str).collect();
        db::file_cache::relist_unscoped_writes(bucket, account_id, &keys)
            .await
            .map_err(|e| e.to_string())?;
        app.emit_cache_event(
            "cache-updated",
            bucket,
            account_id,
            CacheUpdatedEvent {
                action: "delete".into(),
                affected_paths: get_unique_parent_paths(deleted_keys),
            },
        );
        return Ok(());
    }

    let mutation_token = db::begin_local_cache_mutation(bucket, account_id)
        .await
        .map_err(|e| format!("Failed to start cache mutation: {}", e))?;
    let mutation_result = async {
        let file_sizes = db::delete_cached_files_batch(bucket, account_id, deleted_keys)
            .await
            .map_err(|e| format!("Failed to update file cache: {}", e))?;
        let deleted_entries: Vec<(String, i64)> = deleted_keys
            .iter()
            .filter_map(|key| file_sizes.get(key).map(|size| (key.clone(), *size)))
            .collect();
        let all_removed_paths =
            match db::update_directory_tree_for_delete_batch(bucket, account_id, &deleted_entries)
                .await
            {
                Ok(paths) => paths,
                Err(e) => {
                    error!("delete_cache_batch: dir_tree update failed: {}", e);
                    Vec::new()
                }
            };
        let affected_paths = get_unique_parent_paths(deleted_keys);
        let _ =
            db::prefix_sync::touch_prefix_sync_times_if_exists(bucket, account_id, &affected_paths)
                .await;
        Ok::<_, String>((all_removed_paths, affected_paths))
    }
    .await;
    let finish_result = db::finish_local_cache_mutation(bucket, account_id, &mutation_token)
        .await
        .map_err(|e| format!("Failed to finish cache mutation: {}", e));
    let (all_removed_paths, affected_paths) = match mutation_result {
        Ok(value) => {
            finish_result?;
            value
        }
        Err(error) => {
            let _ = finish_result;
            return Err(error);
        }
    };

    if !all_removed_paths.is_empty() {
        app.emit_cache_event(
            "paths-removed",
            bucket,
            account_id,
            PathsRemovedEvent {
                removed_paths: all_removed_paths,
            },
        );
    }

    app.emit_cache_event(
        "cache-updated",
        bucket,
        account_id,
        CacheUpdatedEvent {
            action: "delete".to_string(),
            affected_paths,
        },
    );

    Ok(())
}

/// Queue cache updates for deletes to avoid duplicated directory calculations.
/// A key written again before its delete has reached the cache keeps its row.
pub(crate) async fn drop_pending_delete(bucket: &str, account_id: &str, key: &str) {
    let mut state = delete_cache_queue().lock().await;
    for ((pending_bucket, pending_account, _), keys) in &mut state.pending {
        if pending_bucket == bucket && pending_account == account_id {
            keys.remove(key);
        }
    }
}

pub(crate) async fn queue_cache_after_delete(
    app: impl CacheEventSink + Send + Sync + 'static,
    bucket: String,
    account_id: String,
    key: String,
) {
    // The flush runs on another task: carry the caller's scope over to it.
    let scope = db::cache_scope::current_scope();
    let should_schedule = {
        let queue = delete_cache_queue();
        let mut state = queue.lock().await;
        state
            .pending
            .entry((bucket.clone(), account_id.clone(), scope))
            .or_insert_with(HashSet::new)
            .insert(key);
        if state.scheduled {
            false
        } else {
            state.scheduled = true;
            true
        }
    };

    if !should_schedule {
        return;
    }

    tokio::spawn(async move {
        sleep(Duration::from_millis(300)).await;
        let batch = {
            let queue = delete_cache_queue();
            let mut state = queue.lock().await;
            state.scheduled = false;
            std::mem::take(&mut state.pending)
        };

        for ((bucket, account_id, scope), keys) in batch {
            let key_list: Vec<String> = keys.into_iter().collect();
            info!(
                "delete_cache_batch: flushing {} keys for {}/{}",
                key_list.len(),
                account_id,
                bucket
            );
            let update = update_cache_after_batch_delete(&app, &bucket, &account_id, &key_list);
            if let Err(e) = db::cache_scope::in_optional_scope(scope, update).await {
                error!(
                    "delete_cache_batch: failed for {}/{}: {}",
                    account_id, bucket, e
                );
            }
        }
    });
}
