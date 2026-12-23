//! Move transfer worker - download to temp, upload to destination, optional delete

use crate::db::{self, MoveSession};
use crate::providers::conditional::Condition;
use log::{debug, error, info, warn};
use reqwest::Client;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};
use tokio::sync::{mpsc, oneshot};

use super::config::MoveConfig;
use super::finishing::{run_cache_operations, run_delete_original};
use super::planner::{
    head_identity_checked, plan_transfer, recovery_step, scope, verified_destination, RecoveryStep,
    TransferPlan, TRANSFER_MARKER,
};
use super::state::{update_move_status, update_move_status_with_progress};
use super::stream::{shared_http_client, stream_transfer_without_temp};
use super::types::{MoveProgress, MoveStatusChanged, MAX_CONCURRENT_MOVES};
use crate::db::move_sessions::{get_move_journal, save_move_journal, MoveJournal};
use crate::providers::s3_client::{describe_s3_error, s3_error_class, StorageErrorClass};

// Global cancel/pause registry for move tasks (using std::sync::Mutex for Send compatibility)
lazy_static::lazy_static! {
    pub(crate) static ref MOVE_CANCEL_REGISTRY: Mutex<HashMap<String, Arc<AtomicBool>>> =
        Mutex::new(HashMap::new());
    pub(crate) static ref MOVE_PAUSE_REGISTRY: Mutex<HashMap<String, Arc<AtomicBool>>> =
        Mutex::new(HashMap::new());
    static ref MOVE_CONFIG_REGISTRY: Mutex<HashMap<String, MoveConfig>> = Mutex::new(HashMap::new());
    static ref MOVE_QUEUE_SENDERS: Mutex<HashMap<String, mpsc::Sender<QueueSignal>>> =
        Mutex::new(HashMap::new());
}

enum QueueSignal {
    Continue,
    RunOnce { respond: oneshot::Sender<i64> },
}

fn config_key(provider: &str, account_id: &str, bucket: &str) -> String {
    format!("{}:{}:{}", provider, account_id, bucket)
}

pub(crate) fn register_move_config(
    provider: &str,
    account_id: &str,
    bucket: &str,
    config: MoveConfig,
) {
    let key = config_key(provider, account_id, bucket);
    let mut registry = MOVE_CONFIG_REGISTRY.lock().unwrap();
    registry.insert(key, config);
}

fn get_move_config(provider: &str, account_id: &str, bucket: &str) -> Option<MoveConfig> {
    let key = config_key(provider, account_id, bucket);
    let registry = MOVE_CONFIG_REGISTRY.lock().unwrap();
    registry.get(&key).cloned()
}

fn queue_key(source_bucket: &str, source_account_id: &str) -> String {
    format!("{}:{}", source_account_id, source_bucket)
}

fn get_or_create_queue_sender(
    app: &AppHandle,
    source_bucket: &str,
    source_account_id: &str,
) -> mpsc::Sender<QueueSignal> {
    let key = queue_key(source_bucket, source_account_id);
    let mut senders = MOVE_QUEUE_SENDERS.lock().unwrap();
    if let Some(sender) = senders.get(&key) {
        return sender.clone();
    }
    let (sender, receiver) = mpsc::channel(8);
    let app_clone = app.clone();
    let source_bucket = source_bucket.to_string();
    let source_account_id = source_account_id.to_string();
    tokio::spawn(async move {
        run_queue_worker(app_clone, source_bucket, source_account_id, receiver).await;
    });
    senders.insert(key, sender.clone());
    sender
}

/// Result of move_file_internal indicating upload completion
pub(super) struct MoveUploadResult {
    uploaded_size: u64,
    delete_original: bool,
}

fn check_control(cancelled: &AtomicBool, paused: &AtomicBool) -> Result<(), String> {
    if cancelled.load(Ordering::SeqCst) {
        return Err("cancelled: Move cancelled; source retained".into());
    }
    if paused.load(Ordering::SeqCst) {
        return Err("paused: Move paused; source retained".into());
    }
    Ok(())
}

/// Only a positive capability answer may take a Move off the relay. A probe that
/// fails (network, a 403 on the probe prefix, anything) is logged and counts as a
/// no; it never fails the Move.
async fn capability_confirmed(
    task_id: &str,
    config: &MoveConfig,
    conditions: &[Condition],
) -> bool {
    for &condition in conditions {
        match config.supports_condition(condition).await {
            Ok(true) => {}
            Ok(false) => return false,
            Err(error) => {
                warn!(
                    "move_capability_probe_failed: {} condition={:?} error={}",
                    task_id, condition, error
                );
                return false;
            }
        }
    }
    true
}

/// The plan a Move runs: the planner's, with a single server-side copy on an
/// endpoint that is neither native AWS nor R2 only once its conditions are
/// confirmed. Large objects on such endpoints relay, as in v0.3.5: multipart
/// copy there must first be validated on the exact deployment (review NEXT-02).
pub(super) async fn execution_plan(
    session: &MoveSession,
    source_config: &MoveConfig,
    dest_config: &MoveConfig,
    size: u64,
) -> Result<TransferPlan, String> {
    let plan = plan_transfer(
        source_config,
        dest_config,
        &session.source_key,
        &session.dest_key,
        size,
    )?;
    if plan != TransferPlan::SingleCopy {
        return Ok(plan);
    }
    // A relay that took over from a refused copy goes on with its saved parts;
    // a copy that works by now would leave them behind.
    let has_upload = db::get_move_upload_session(&session.id)
        .await
        .map_err(|e| e.to_string())?
        .is_some();
    let copies = !has_upload
        && (super::planner::native_aws(dest_config)
            || matches!(dest_config, MoveConfig::R2(_))
            || capability_confirmed(
                &session.id,
                dest_config,
                &[Condition::CopyCreate, Condition::CopySource],
            )
            .await);
    Ok(if copies {
        TransferPlan::SingleCopy
    } else {
        TransferPlan::Relay
    })
}

/// A server-side copy is signed with the destination's key alone, which often
/// may not read the source: another AWS account, or an R2 token for one bucket.
/// These two requests read it. A refusal of any other is about the destination.
pub(super) fn source_read_refused(error: &str, source: &MoveConfig, dest: &MoveConfig) -> bool {
    source.access_key_id() != dest.access_key_id()
        && ["CopyObject", "UploadPartCopy"]
            .iter()
            .any(|request| error.starts_with(&format!("needs_auth: {request}:")))
}

/// Copy on the server if the plan says so, and through the app, which reads the
/// source with its own key, where the storage refuses that. Such a refusal
/// leaves nothing in flight, and the relay continues a multipart upload that
/// was already started.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_plan(
    plan: TransferPlan,
    client: &Client,
    session: &MoveSession,
    source_config: &MoveConfig,
    dest_config: &MoveConfig,
    source_head: &aws_sdk_s3::operation::head_object::HeadObjectOutput,
    journal: &mut MoveJournal,
    app: Option<&AppHandle>,
    cancelled: &Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
) -> Result<u64, String> {
    if matches!(plan, TransferPlan::SingleCopy | TransferPlan::MultipartCopy) {
        let copied = Box::pin(super::server_copy::copy(
            plan,
            session,
            dest_config,
            source_head,
            journal,
            app,
            cancelled,
            paused,
        ))
        .await;
        match copied {
            Err(error) if source_read_refused(&error, source_config, dest_config) => {
                warn!("move_copy_refused: {} {}; relaying", session.id, error);
            }
            result => return result,
        }
    } else if plan != TransferPlan::Relay {
        return Err("conflict: Invalid transfer plan".into());
    }
    Box::pin(stream_transfer_without_temp(
        client,
        session,
        source_config,
        dest_config,
        app,
        cancelled,
        paused,
    ))
    .await
}

/// Forget the multipart upload of a move that needs it no longer. Aborting it is
/// best effort: a storage that cannot do that now keeps its parts for a while.
async fn abandon_upload(session: &MoveSession, dest_config: &MoveConfig) -> Result<(), String> {
    let saved = db::get_move_upload_session(&session.id)
        .await
        .map_err(|e| e.to_string())?;
    let Some((upload_id, _)) = saved else {
        return Ok(());
    };
    let client = dest_config.client().await?;
    let aborted = client
        .abort_multipart_upload()
        .bucket(dest_config.bucket())
        .key(&session.dest_key)
        .upload_id(upload_id)
        .send()
        .await;
    // The upload that made a finished copy does not exist any more.
    let left = aborted
        .err()
        .filter(|error| s3_error_class(error, true) != StorageErrorClass::NotFound);
    if let Some(error) = left {
        warn!(
            "move_upload_not_aborted: {} {}",
            session.id,
            describe_s3_error(&error)
        );
    }
    db::move_sessions::delete_move_upload(&session.id)
        .await
        .map_err(|e| e.to_string())
}

/// What has been copied or uploaded so far is of no use: the next attempt begins
/// a new upload.
pub(super) async fn start_over(
    session: &MoveSession,
    dest_config: &MoveConfig,
) -> Result<(), String> {
    abandon_upload(session, dest_config).await?;
    db::move_sessions::reset_move_progress(&session.id)
        .await
        .map_err(|e| e.to_string())
}

/// What a move that knows of no copy finds at its destination: nothing, or an
/// object and whether that is its own copy after all, which is then recorded. A
/// request whose reply was lost can arrive after the move went on, and older
/// builds downgraded a missing completion to transferring. Our marker
/// identifies a candidate only; bytes still must be verified.
async fn find_own_copy(
    source_config: &MoveConfig,
    dest_config: &MoveConfig,
    session: &MoveSession,
    journal: &mut MoveJournal,
    cancelled: &AtomicBool,
    paused: &AtomicBool,
) -> Result<Option<bool>, String> {
    let found = super::stream::protocol::interruptible(
        cancelled,
        paused,
        head_identity_checked(dest_config, &session.dest_key, cancelled, paused),
    )
    .await??;
    let Some((identity, head)) = found else {
        return Ok(None);
    };
    let marker = head
        .metadata()
        .and_then(|metadata| metadata.get(TRANSFER_MARKER));
    if journal.stage != "transferring" || marker != Some(&session.id) {
        return Ok(Some(false));
    }
    // If the comparison is interrupted, the copy exists: cancelling the move now
    // is up to the user.
    journal.stage = "outcome_unknown".into();
    save_move_journal(journal)
        .await
        .map_err(|e| e.to_string())?;
    super::stream::reconcile_uploaded_destination(
        source_config,
        dest_config,
        session,
        journal,
        identity,
        &head,
        cancelled,
        paused,
    )
    .await?;
    abandon_upload(session, dest_config).await?;
    Ok(Some(true))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn move_file_internal(
    client: &Client,
    session: &MoveSession,
    source_config: &MoveConfig,
    dest_config: &MoveConfig,
    app: Option<&AppHandle>,
    cancelled: &Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
) -> Result<Option<MoveUploadResult>, String> {
    check_control(cancelled, paused)?;
    if source_config.bucket() != session.source_bucket
        || dest_config.bucket() != session.dest_bucket
    {
        return Err("conflict: Move configuration no longer matches its stored bucket".into());
    }
    let initial_plan = plan_transfer(
        source_config,
        dest_config,
        &session.source_key,
        &session.dest_key,
        0,
    )?;
    if initial_plan == TransferPlan::NoOp {
        return Ok(None);
    }
    if initial_plan == TransferPlan::RejectConflict {
        return Err("conflict: Source and destination may identify the same object under different credentials".into());
    }
    let source_scope = scope(source_config)?;
    let dest_scope = scope(dest_config)?;
    let mut stored = get_move_journal(&session.id)
        .await
        .map_err(|e| e.to_string())?;
    let mut copy_removed = false;
    if let Some(journal) = stored.clone() {
        if journal.source_scope != source_scope || journal.dest_scope != dest_scope {
            return Err(
                "conflict: Storage endpoint or tenant changed since this move began".into(),
            );
        }
        match recovery_step(&journal.stage) {
            RecoveryStep::Complete => return Ok(None),
            RecoveryStep::Transfer => {}
            RecoveryStep::ReconcileDestination => {
                let observed = super::stream::protocol::interruptible(
                    cancelled,
                    paused,
                    Box::pin(head_identity_checked(
                        dest_config,
                        &session.dest_key,
                        cancelled,
                        paused,
                    )),
                )
                .await??;
                if let Some((identity, head)) = observed {
                    verified_destination(
                        &journal,
                        &identity,
                        head.metadata()
                            .and_then(|m| m.get(TRANSFER_MARKER))
                            .map(String::as_str),
                    )?;
                    if journal.destination.is_none() {
                        Box::pin(super::planner::verify_unknown_content(
                            source_config,
                            dest_config,
                            &session.source_key,
                            &session.dest_key,
                            &journal.source,
                            &identity,
                            cancelled,
                            paused,
                        ))
                        .await?;
                    }
                    let mut reconciled = journal.clone();
                    reconciled.destination = Some(identity);
                    if reconciled.stage == "outcome_unknown" {
                        reconciled.stage = "copied".into();
                    }
                    save_move_journal(&reconciled)
                        .await
                        .map_err(|e| e.to_string())?;
                    abandon_upload(session, dest_config).await?;
                    return Ok(Some(MoveUploadResult {
                        uploaded_size: journal.source.size,
                        delete_original: session.delete_original,
                    }));
                }
                let mut recovered = journal.clone();
                if journal.stage != "outcome_unknown" || journal.destination.is_some() {
                    // The copy was made and somebody has removed it since.
                    copy_removed = true;
                }
                if copy_removed && journal.retry.attempt_count > 0 {
                    // Decided below, when it is known whether the source is left.
                } else if copy_removed {
                    start_over(session, dest_config).await?;
                    recovered.stage = "transferring".into();
                    recovered.destination = None;
                    recovered.metrics = Default::default();
                    save_move_journal(&recovered)
                        .await
                        .map_err(|e| e.to_string())?;
                } else if Box::pin(super::stream::recover_absent_destination(
                    source_config,
                    dest_config,
                    session,
                    &mut recovered,
                    cancelled,
                    paused,
                ))
                .await?
                {
                    return Ok(Some(MoveUploadResult {
                        uploaded_size: recovered.source.size,
                        delete_original: session.delete_original,
                    }));
                }
                stored = Some(recovered);
            }
            _ => {
                return Err(
                    "needs_action: Unrecognized move recovery phase; source retained".into(),
                );
            }
        }
    }
    if stored.is_none()
        && (session.progress >= 100
            || db::get_move_upload_session(&session.id)
                .await
                .map_err(|e| e.to_string())?
                .is_some())
    {
        return Err("needs_action: This older move has no frozen source identity; inspect its destination before starting a new move".into());
    }
    let (source_identity, source_head) = super::stream::protocol::interruptible(
        cancelled,
        paused,
        Box::pin(head_identity_checked(
            source_config,
            &session.source_key,
            cancelled,
            paused,
        )),
    )
    .await??
    .ok_or(if copy_removed {
        "not_found: Neither the source nor its copy exists any more; nothing is left to move"
    } else {
        "not_found: Move source does not exist"
    })?;
    if copy_removed && stored.as_ref().is_some_and(|j| j.retry.attempt_count > 0) {
        // An automatic retry must not bring the copy back: they may have wanted
        // it gone. When the user resumes the move, it starts over.
        return Err("needs_action: The finished copy was removed, and the source is still there. Resume the move to copy it again".into());
    }
    let mut journal = match stored {
        Some(journal) => {
            if journal.source != source_identity {
                return Err(
                    "conflict: Move source changed; existing uploaded parts cannot be reused"
                        .into(),
                );
            }
            journal
        }
        None => MoveJournal {
            task_id: session.id.clone(),
            stage: "transferring".into(),
            source: source_identity,
            source_scope: source_scope.clone(),
            dest_scope: dest_scope.clone(),
            destination: None,
            retry: Default::default(),
            metrics: Default::default(),
        },
    };
    let finished = |size| {
        Ok(Some(MoveUploadResult {
            uploaded_size: size,
            delete_original: session.delete_original,
        }))
    };
    match Box::pin(find_own_copy(source_config, dest_config, session, &mut journal, cancelled, paused)).await? {
        None => {}
        Some(true) => return finished(journal.source.size),
        Some(false) => return Err("conflict: Destination already exists; choose another name. Existing objects are never overwritten by a move.".into()),
    }
    save_move_journal(&journal)
        .await
        .map_err(|e| format!("Cannot persist source identity: {e}"))?;
    let plan = Box::pin(execution_plan(
        session,
        source_config,
        dest_config,
        journal.source.size,
    ))
    .await?;
    let uploaded_size = Box::pin(run_plan(
        plan,
        client,
        session,
        source_config,
        dest_config,
        &source_head,
        &mut journal,
        app,
        cancelled,
        paused,
    ))
    .await;
    // The protocol engine may have persisted a response identity. Reload it
    // before checking the currently visible destination.
    let mut journal = get_move_journal(&session.id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Missing move recovery journal")?;
    let uploaded_size = match uploaded_size {
        // What is in the way can be the copy that an earlier attempt of this move
        // has asked for.
        Err(error) if error.starts_with("conflict:") => {
            return match Box::pin(find_own_copy(
                source_config,
                dest_config,
                session,
                &mut journal,
                cancelled,
                paused,
            ))
            .await?
            {
                Some(true) => finished(journal.source.size),
                _ => Err(error),
            };
        }
        copied => copied?,
    };
    let (destination, head) = super::stream::protocol::interruptible(
        cancelled,
        paused,
        Box::pin(head_identity_checked(
            dest_config,
            &session.dest_key,
            cancelled,
            paused,
        )),
    )
    .await??
    .ok_or("outcome_unknown: Destination not visible after upload")?;
    verified_destination(
        &journal,
        &destination,
        head.metadata()
            .and_then(|m| m.get(TRANSFER_MARKER))
            .map(String::as_str),
    )?;
    if journal.destination.is_none() {
        Box::pin(super::planner::verify_unknown_content(
            source_config,
            dest_config,
            &session.source_key,
            &session.dest_key,
            &journal.source,
            &destination,
            cancelled,
            paused,
        ))
        .await?;
    }
    if uploaded_size != journal.source.size {
        return Err("conflict: Uploaded length differs from the frozen source".into());
    }
    journal.destination = Some(destination);
    journal.stage = "copied".into();
    save_move_journal(&journal)
        .await
        .map_err(|e| format!("Cannot persist verified destination: {e}"))?;
    check_control(cancelled, paused)?;
    Ok(Some(MoveUploadResult {
        uploaded_size,
        delete_original: session.delete_original,
    }))
}

/// Task statuses a failure message can lead with (`<status>: …`); anything
/// else is `error`.
pub(crate) const FAILURE_STATUSES: [&str; 7] = [
    "paused",
    "cancelled",
    "needs_auth",
    "conflict",
    "outcome_unknown",
    "needs_action",
    "delete_pending",
];

fn failure_status(error: &str) -> &'static str {
    for status in FAILURE_STATUSES {
        if error.starts_with(&format!("{status}:")) {
            return status;
        }
    }
    "error"
}

pub(crate) fn recovery_failure_status(error: &str, phase: Option<&str>) -> &'static str {
    let unknown = matches!(phase, Some("outcome_unknown" | "delete_unknown"));
    let copied = matches!(phase, Some("copied" | "delete_pending"));
    match failure_status(error) {
        // The copy may be there already, and only the user can say what to do
        // about it. Unlike the others, this status is resumed neither together
        // with other moves nor after a restart.
        "cancelled" if unknown || copied => "needs_action",
        "error" if unknown => "outcome_unknown",
        "error" if copied => "needs_action",
        // A paused move finds out by itself how far it got when it goes on.
        status => status,
    }
}

fn retry_phase(error: &str, fallback: &str) -> String {
    error
        .split(':')
        .nth(1)
        .map(str::trim)
        .filter(|phase| !phase.is_empty() && !phase.contains(' '))
        .unwrap_or(fallback)
        .to_string()
}

/// When a queue run that started nothing should look again on its own: only
/// for a retry that is not due yet. With every slot busy the task that frees
/// one re-signals the queue, and that run starts whatever is due by then; a
/// wakeup for an already-due retry would fire at once, run the queue into
/// this same branch and spin until a slot frees. Journal retries also keep
/// their own per-task sleeper, and preflight retries a source wakeup.
fn retry_wakeup_after(slots_available: i64, next_attempt_at: Option<i64>, now: i64) -> Option<i64> {
    next_attempt_at.filter(|&next| slots_available > 0 && next > now)
}

fn schedule_retry_wakeup(app: AppHandle, session: &MoveSession, next_attempt_at: i64) {
    let task_id = session.id.clone();
    let source_bucket = session.source_bucket.clone();
    let source_account_id = session.source_account_id.clone();
    let delay = (next_attempt_at - chrono::Utc::now().timestamp()).max(0) as u64;
    tokio::spawn(async move {
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
        }
        let ready = match (
            db::move_sessions::get_move_session(&task_id).await,
            get_move_journal(&task_id).await,
        ) {
            (Ok(Some(session)), Ok(Some(journal))) => {
                session.status == "pending"
                    && journal.retry.next_attempt_at == Some(next_attempt_at)
                    && next_attempt_at <= chrono::Utc::now().timestamp()
            }
            _ => false,
        };
        if ready {
            schedule_queue_continuation(app, source_bucket, source_account_id);
        }
    });
}

fn schedule_retry_wakeup_for_source(
    app: AppHandle,
    source_bucket: String,
    source_account_id: String,
    next_attempt_at: i64,
) {
    let delay = (next_attempt_at - chrono::Utc::now().timestamp()).max(0) as u64;
    tokio::spawn(async move {
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
        }
        match db::move_sessions::get_next_move_retry_attempt_for_source(
            &source_bucket,
            &source_account_id,
        )
        .await
        {
            Ok(Some(next)) if next <= chrono::Utc::now().timestamp() => {
                schedule_queue_continuation(app, source_bucket, source_account_id);
            }
            _ => {}
        }
    });
}

/// The message of a move whose last request may or may not have taken effect.
pub(super) fn unknown_outcome_message(error: &str) -> String {
    let reason = error.strip_prefix("outcome_unknown: ").unwrap_or(error);
    format!(
        "outcome_unknown: {reason}. A remote mutation may have committed; its recovery record was retained."
    )
}

/// The message of a move that was cancelled when its copy may have been made.
pub(super) const CANCELLED_TOO_LATE: &str = "needs_action: The move was cancelled, but its copy may already be at the destination. Resume the move to finish it, or delete the task to leave everything as it is.";

fn is_transient(error: &str) -> bool {
    error.starts_with("transient:") || error.contains(": transient:")
}

/// A move is not tried again by itself if the user paused or cancelled it while
/// it was failing.
fn heed_controls(error: String, cancelled: &AtomicBool, paused: &AtomicBool) -> String {
    match check_control(cancelled, paused) {
        Err(stopped) if is_transient(&error) => stopped,
        _ => error,
    }
}

async fn report_failure(app: &AppHandle, session: &MoveSession, error: String) {
    let phase = get_move_journal(&session.id).await;
    let status = match &phase {
        Ok(journal) => recovery_failure_status(
            &error,
            journal.as_ref().map(|journal| journal.stage.as_str()),
        ),
        Err(_) => "needs_action",
    };
    let transient_retry = is_transient(&error);
    let journal_for_retry = phase.as_ref().ok().and_then(|journal| journal.as_ref());
    let error = match status {
        "outcome_unknown" => unknown_outcome_message(&error),
        "needs_action" if error.starts_with("cancelled:") => CANCELLED_TOO_LATE.into(),
        _ => error,
    };
    if transient_retry {
        let phase_name = journal_for_retry
            .map(|journal| retry_phase(&error, &journal.stage))
            .unwrap_or_else(|| retry_phase(&error, "preflight"));
        let scheduled = if journal_for_retry.is_some() {
            db::move_sessions::schedule_move_retry(&session.id, &phase_name, "transient").await
        } else {
            db::move_sessions::schedule_move_task_retry(&session.id, &phase_name, "transient").await
        };
        match scheduled {
            Ok(Some(next_attempt_at)) => {
                let message = format!("{error}; retry scheduled at {next_attempt_at}");
                update_move_status(app, &session.id, "pending", Some(message)).await;
                if journal_for_retry.is_some() {
                    schedule_retry_wakeup(app.clone(), session, next_attempt_at);
                } else {
                    schedule_retry_wakeup_for_source(
                        app.clone(),
                        session.source_bucket.clone(),
                        session.source_account_id.clone(),
                        next_attempt_at,
                    );
                }
                return;
            }
            Ok(None) => {}
            Err(schedule_error) => {
                update_move_status(
                    app,
                    &session.id,
                    "needs_action",
                    Some(format!(
                        "Cannot persist retry schedule: {schedule_error}; {error}"
                    )),
                )
                .await;
                return;
            }
        }
    }
    update_move_status(app, &session.id, status, Some(error)).await;
}

/// Spawn a move task
pub(crate) async fn spawn_move_task(
    app: AppHandle,
    session: MoveSession,
    source_config: MoveConfig,
    dest_config: MoveConfig,
) {
    let task_id = session.id.clone();
    let source_bucket = session.source_bucket.clone();
    let source_account_id = session.source_account_id.clone();
    info!(
        "spawn_move_task: {} {} -> {} delete_original={} size={}",
        task_id, session.source_key, session.dest_key, session.delete_original, session.file_size
    );

    // Reuse any pre-existing flags set by pause/cancel commands to avoid races.
    let cancelled = {
        let mut cancel_registry = MOVE_CANCEL_REGISTRY.lock().unwrap();
        cancel_registry
            .entry(task_id.clone())
            .or_insert_with(|| Arc::new(AtomicBool::new(false)))
            .clone()
    };
    let paused = {
        let mut pause_registry = MOVE_PAUSE_REGISTRY.lock().unwrap();
        pause_registry
            .entry(task_id.clone())
            .or_insert_with(|| Arc::new(AtomicBool::new(false)))
            .clone()
    };

    let client = match shared_http_client() {
        Ok(c) => c,
        Err(e) => {
            update_move_status(&app, &task_id, "error", Some(e.to_string())).await;
            cleanup_registries(&task_id);
            schedule_queue_continuation(app, source_bucket, source_account_id);
            return;
        }
    };

    let result = Box::pin(move_file_internal(
        &client,
        &session,
        &source_config,
        &dest_config,
        Some(&app),
        &cancelled,
        &paused,
    ))
    .await;

    match result {
        Ok(Some(upload_result)) => {
            // Finishing shares the bounded worker lifetime. No unbounded detached
            // delete/cache futures can accumulate behind a slow endpoint.
            update_move_status_with_progress(&app, &session.id, "finishing", 100, None).await;
            let _ = app.emit(
                "move-progress",
                MoveProgress {
                    task_id: session.id.clone(),
                    phase: "uploading".into(),
                    percent: 100,
                    transferred_bytes: upload_result.uploaded_size,
                    total_bytes: upload_result.uploaded_size,
                    speed: 0.0,
                },
            );
            run_cache_operations(&app, &session, &dest_config, upload_result.uploaded_size).await;
            let finished = if upload_result.delete_original {
                run_delete_original(
                    &app,
                    &session,
                    &source_config,
                    &dest_config,
                    &cancelled,
                    &paused,
                )
                .await
            } else {
                async {
                    check_control(&cancelled, &paused)?;
                    let mut journal = get_move_journal(&session.id)
                        .await
                        .map_err(|e| e.to_string())?
                        .ok_or("Missing move journal")?;
                    journal.stage = "complete".into();
                    save_move_journal(&journal).await.map_err(|e| e.to_string())
                }
                .await
            };
            match finished {
                Ok(()) => {
                    let _ = db::move_sessions::clear_move_retry(&session.id).await;
                    let _ = db::move_sessions::clear_move_task_retry(&session.id).await;
                    update_move_status_with_progress(&app, &session.id, "success", 100, None).await
                }
                Err(error) => {
                    let error = heed_controls(error, &cancelled, &paused);
                    report_failure(&app, &session, error).await
                }
            }
        }
        Ok(None) => {
            let _ = db::move_sessions::clear_move_retry(&session.id).await;
            let _ = db::move_sessions::clear_move_task_retry(&session.id).await;
            update_move_status_with_progress(&app, &session.id, "success", 100, None).await
        }
        Err(error) => {
            error!("move_failed: {} error={}", task_id, error);
            let error = heed_controls(error, &cancelled, &paused);
            report_failure(&app, &session, error).await;
        }
    }
    cleanup_registries(&task_id);
    schedule_queue_continuation(app, source_bucket, source_account_id);
}

/// Cleanup registries for a task
fn cleanup_registries(task_id: &str) {
    {
        let mut cancel_registry = MOVE_CANCEL_REGISTRY.lock().unwrap();
        cancel_registry.remove(task_id);
    }
    {
        let mut pause_registry = MOVE_PAUSE_REGISTRY.lock().unwrap();
        pause_registry.remove(task_id);
    }
}

async fn run_queue_worker(
    app: AppHandle,
    source_bucket: String,
    source_account_id: String,
    mut receiver: mpsc::Receiver<QueueSignal>,
) {
    while let Some(signal) = receiver.recv().await {
        let mut responders = Vec::new();
        if let QueueSignal::RunOnce { respond } = signal {
            responders.push(respond);
        }
        while let Ok(next_signal) = receiver.try_recv() {
            if let QueueSignal::RunOnce { respond } = next_signal {
                responders.push(respond);
            }
        }
        let started = continue_move_queue(&app, &source_bucket, &source_account_id).await;
        for respond in responders {
            let _ = respond.send(started);
        }
    }
}

/// Schedule queue continuation for a source
fn schedule_queue_continuation(app: AppHandle, source_bucket: String, source_account_id: String) {
    let sender = get_or_create_queue_sender(&app, &source_bucket, &source_account_id);
    if sender.try_send(QueueSignal::Continue).is_err() {
        debug!(
            "schedule_queue_continuation: skip pending {}/{}",
            source_account_id, source_bucket
        );
    }
}

/// Request a single queue run and return number started
pub(crate) async fn request_queue_run(
    app: &AppHandle,
    source_bucket: &str,
    source_account_id: &str,
) -> i64 {
    let sender = get_or_create_queue_sender(app, source_bucket, source_account_id);
    let (respond, receiver) = oneshot::channel();
    if sender.send(QueueSignal::RunOnce { respond }).await.is_err() {
        return 0;
    }
    receiver.await.unwrap_or(0)
}

/// Continue processing the move queue by starting next pending tasks
async fn continue_move_queue(app: &AppHandle, source_bucket: &str, source_account_id: &str) -> i64 {
    debug!(
        "continue_move_queue: {}/{}",
        source_account_id, source_bucket
    );
    match get_pending_sessions_to_start(source_bucket, source_account_id).await {
        Ok((next_sessions, slots_available)) => {
            if next_sessions.is_empty() || slots_available <= 0 {
                // With no slot there is nothing to wake for: the task that
                // frees one re-signals the queue.
                let next_attempt_at = if slots_available > 0 {
                    db::move_sessions::get_next_move_retry_attempt_for_source(
                        source_bucket,
                        source_account_id,
                    )
                    .await
                    .unwrap_or_default()
                } else {
                    None
                };
                if let Some(next_attempt_at) = retry_wakeup_after(
                    slots_available,
                    next_attempt_at,
                    chrono::Utc::now().timestamp(),
                ) {
                    schedule_retry_wakeup_for_source(
                        app.clone(),
                        source_bucket.to_string(),
                        source_account_id.to_string(),
                        next_attempt_at,
                    );
                }
                debug!(
                    "continue_move_queue: no pending sessions for {}/{}",
                    source_account_id, source_bucket
                );
                return 0;
            }
            let mut started = 0;
            let mut blocked_missing_source = 0;
            let mut blocked_missing_dest = 0;
            for next_session in next_sessions {
                if started >= slots_available {
                    break;
                }
                if MOVE_CANCEL_REGISTRY
                    .lock()
                    .unwrap()
                    .contains_key(&next_session.id)
                {
                    continue;
                }
                let source_config = match get_move_config(
                    &next_session.source_provider,
                    &next_session.source_account_id,
                    &next_session.source_bucket,
                ) {
                    Some(cfg) => cfg,
                    None => {
                        blocked_missing_source += 1;
                        warn!(
                            "queue_blocked_missing_source: task={} {}/{} provider={}",
                            next_session.id,
                            next_session.source_account_id,
                            next_session.source_bucket,
                            next_session.source_provider
                        );
                        continue;
                    }
                };
                let dest_config = match get_move_config(
                    &next_session.dest_provider,
                    &next_session.dest_account_id,
                    &next_session.dest_bucket,
                ) {
                    Some(cfg) => cfg,
                    None => {
                        blocked_missing_dest += 1;
                        warn!(
                            "queue_blocked_missing_dest: task={} {}/{} provider={}",
                            next_session.id,
                            next_session.dest_account_id,
                            next_session.dest_bucket,
                            next_session.dest_provider
                        );
                        continue;
                    }
                };

                if let Err(e) = db::update_move_status(&next_session.id, "downloading", None).await
                {
                    error!(
                        "queue_start_failed_status_update: task={} error={}",
                        next_session.id, e
                    );
                    continue;
                }
                let _ = app.emit(
                    "move-status-changed",
                    MoveStatusChanged {
                        task_id: next_session.id.clone(),
                        status: "downloading".to_string(),
                        error: None,
                        scope: None,
                    },
                );

                let app_clone = app.clone();
                // Boxed so the task's state lives on the heap, not in the
                // frame of whichever worker first polls it.
                tokio::spawn(Box::pin(spawn_move_task(
                    app_clone,
                    next_session,
                    source_config,
                    dest_config,
                )));
                started += 1;
            }

            if blocked_missing_source > 0 || blocked_missing_dest > 0 {
                info!(
                    "queue_waiting_for_configs: {}/{} started={} blocked_source={} blocked_dest={}",
                    source_account_id,
                    source_bucket,
                    started,
                    blocked_missing_source,
                    blocked_missing_dest
                );
            }
            started
        }
        Err(err) => {
            error!(
                "continue_move_queue: failed for {}/{} error={}",
                source_account_id, source_bucket, err
            );
            0
        }
    }
}

/// Internal queue helper - returns pending candidates plus available worker slots.
pub(crate) async fn get_pending_sessions_to_start(
    source_bucket: &str,
    source_account_id: &str,
) -> Result<(Vec<MoveSession>, i64), String> {
    let active_count = db::count_active_moves(source_bucket, source_account_id)
        .await
        .map_err(|e| format!("Failed to count active moves: {}", e))?;

    let slots_available = MAX_CONCURRENT_MOVES - active_count;
    info!(
        "queue_check: {}/{} active={} slots={}",
        source_account_id, source_bucket, active_count, slots_available
    );
    if slots_available <= 0 {
        debug!(
            "queue_check: no slots for {}/{}",
            source_account_id, source_bucket
        );
        return Ok((Vec::new(), 0));
    }

    // Scan ahead so tasks waiting for different destination account configs do not block
    // other ready tasks at the front of the queue.
    let scan_limit = std::cmp::max(slots_available * 20, slots_available);
    let pending = db::get_pending_moves_for_source(source_bucket, source_account_id, scan_limit)
        .await
        .map_err(|e| format!("Failed to get pending moves: {}", e))?;

    if !pending.is_empty() {
        let ids: Vec<&str> = pending.iter().map(|s| s.id.as_str()).collect();
        debug!(
            "queue_pick: {}/{} picked {} (slots={}) [{}]",
            source_account_id,
            source_bucket,
            pending.len(),
            slots_available,
            ids.join(", ")
        );
    }

    Ok((pending, slots_available))
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn a_move_that_was_stopped_while_it_failed_is_not_tried_again() {
        let [off, on] = [false, true].map(AtomicBool::new);
        for busy in [
            "transient: HTTP 409",
            "outcome_unknown: transient: HTTP 503",
        ] {
            let error = |cancelled, paused| heed_controls(busy.into(), cancelled, paused);
            assert_eq!(error(&off, &off), busy);
            assert!(error(&on, &off).starts_with("cancelled:"));
            assert!(error(&off, &on).starts_with("paused:"));
        }
        // What is not tried again anyway keeps its reason.
        let conflict = "conflict: Destination exists";
        assert_eq!(heed_controls(conflict.into(), &on, &on), conflict);
    }

    #[test]
    fn cancellation_does_not_turn_an_unknown_commit_into_a_finished_task() {
        for (phase, cancelled, failed) in [
            ("transferring", "cancelled", "error"),
            ("outcome_unknown", "needs_action", "outcome_unknown"),
            ("copied", "needs_action", "needs_action"),
            ("delete_pending", "needs_action", "needs_action"),
            ("delete_unknown", "needs_action", "outcome_unknown"),
        ] {
            for (error, status) in [
                ("cancelled: Move cancelled", cancelled),
                ("paused: Move paused", "paused"),
                ("Cannot persist deletion", failed),
                ("conflict: Source changed", "conflict"),
            ] {
                assert_eq!(recovery_failure_status(error, Some(phase)), status);
            }
        }
    }

    #[test]
    fn a_due_retry_never_wakes_the_queue_while_every_slot_is_busy() {
        use super::retry_wakeup_after;
        let now = 1_700_000_000;
        // Every slot busy: the task that frees one re-signals the queue, and
        // a wakeup for an already-due retry would fire at once, run the
        // queue into the same branch and spin until then.
        assert_eq!(retry_wakeup_after(0, Some(now - 60), now), None);
        assert_eq!(retry_wakeup_after(0, Some(now), now), None);
        assert_eq!(retry_wakeup_after(0, Some(now + 60), now), None);
        // With a slot free, a due retry was picked by the pending query
        // already; only a retry not due yet is worth a timed wakeup.
        assert_eq!(retry_wakeup_after(1, Some(now - 60), now), None);
        assert_eq!(retry_wakeup_after(1, Some(now), now), None);
        assert_eq!(retry_wakeup_after(1, Some(now + 60), now), Some(now + 60));
        assert_eq!(retry_wakeup_after(1, None, now), None);
    }

    #[tokio::test]
    async fn a_busy_queue_schedules_nothing_and_starts_the_due_retry_once_a_slot_frees() {
        use super::*;
        use crate::db::move_sessions::MoveRetrySchedule;
        use crate::move_transfer::stream::tests::{journal_fixture, test_db_guard};
        let _guard = test_db_guard().await;
        // journal_fixture opens the shared test database; this queue is a
        // source of its own so no other test's tasks count as active.
        let (template, mut journal) = journal_fixture("queue-spin", 8).await;
        let source_bucket = "queue-spin-bucket";
        let session = |id: String, status: &str| MoveSession {
            id,
            source_bucket: source_bucket.into(),
            status: status.into(),
            ..template.clone()
        };
        for slot in 0..MAX_CONCURRENT_MOVES {
            db::move_sessions::create_move_session(&session(
                format!("{}-running-{slot}", template.id),
                "uploading",
            ))
            .await
            .unwrap();
        }
        let pending = session(format!("{}-pending", template.id), "pending");
        db::move_sessions::create_move_session(&pending)
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp();
        journal.task_id = pending.id.clone();
        journal.stage = "transferring".into();
        journal.retry = MoveRetrySchedule {
            next_attempt_at: Some(now - 60),
            attempt_count: 1,
            last_error_class: Some("transient".into()),
            phase: Some("GET".into()),
        };
        save_move_journal(&journal).await.unwrap();

        // Every slot busy and a retry long due: nothing to start, and the
        // queue must not wake itself for the retry.
        let (sessions, slots) =
            get_pending_sessions_to_start(source_bucket, &template.source_account_id)
                .await
                .unwrap();
        assert!(sessions.is_empty());
        assert_eq!(slots, 0);
        let next = db::move_sessions::get_next_move_retry_attempt_for_source(
            source_bucket,
            &template.source_account_id,
        )
        .await
        .unwrap();
        assert_eq!(next, Some(now - 60));
        assert_eq!(
            retry_wakeup_after(slots, next, chrono::Utc::now().timestamp()),
            None
        );

        // A slot frees: the run its task signals starts the due retry.
        db::update_move_status(&format!("{}-running-0", template.id), "success", None)
            .await
            .unwrap();
        let (sessions, slots) =
            get_pending_sessions_to_start(source_bucket, &template.source_account_id)
                .await
                .unwrap();
        assert_eq!(
            sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            [pending.id.as_str()]
        );
        assert_eq!(slots, 1);

        // A retry not due yet is waited for at its time.
        journal.retry.next_attempt_at = Some(now + 60);
        save_move_journal(&journal).await.unwrap();
        let (sessions, slots) =
            get_pending_sessions_to_start(source_bucket, &template.source_account_id)
                .await
                .unwrap();
        assert!(sessions.is_empty());
        assert_eq!(slots, 1);
        let next = db::move_sessions::get_next_move_retry_attempt_for_source(
            source_bucket,
            &template.source_account_id,
        )
        .await
        .unwrap();
        assert_eq!(
            retry_wakeup_after(slots, next, chrono::Utc::now().timestamp()),
            Some(now + 60)
        );
    }

    #[tokio::test]
    async fn a_transferring_move_verifies_bytes_before_adopting_its_destination() {
        use super::*;
        use crate::move_transfer::stream::tests::{fixture_config, journal_fixture, test_db_guard};
        use crate::test_s3::{serve, Response};
        let _guard = test_db_guard().await;
        for (our_marker, changed) in [(true, false), (true, true), (false, false)] {
            let (session, mut journal) = journal_fixture("legacy-multipart", 8).await;
            journal.stage = "transferring".into();
            save_move_journal(&journal).await.unwrap();
            let marker = if our_marker {
                session.id.clone()
            } else {
                "foreign-task".into()
            };
            let fixture = serve(move |request| {
                let marker = marker.clone();
                async move {
                    if request.method == "HEAD" {
                        return Response::empty(200)
                            .header("etag", "\"destination\"")
                            .header("content-length", 8)
                            .header("x-amz-meta-r2-move-task", marker);
                    }
                    let source = request.path.split('?').next().unwrap().ends_with("/source");
                    Response::xml(
                        200,
                        if changed && !source {
                            "modified"
                        } else {
                            "original"
                        },
                    )
                    .header(
                        "etag",
                        if source {
                            "\"source\""
                        } else {
                            "\"destination\""
                        },
                    )
                }
            })
            .await;
            let config = fixture_config(&fixture.endpoint);
            let result = find_own_copy(
                &config,
                &config,
                &session,
                &mut journal,
                &AtomicBool::new(false),
                &AtomicBool::new(false),
            )
            .await;
            if !our_marker {
                assert_eq!(result, Ok(Some(false)));
                assert_eq!(journal.stage, "transferring");
                assert_eq!(fixture.requests.lock().unwrap().len(), 1);
            } else if changed {
                assert!(result.unwrap_err().starts_with("conflict:"));
                assert_eq!(
                    get_move_journal(&session.id).await.unwrap().unwrap().stage,
                    "outcome_unknown"
                );
            } else {
                assert_eq!(result, Ok(Some(true)));
                assert_eq!(
                    get_move_journal(&session.id).await.unwrap().unwrap().stage,
                    "copied"
                );
            }
            assert!(fixture
                .requests
                .lock()
                .unwrap()
                .iter()
                .all(|request| !matches!(request.method.as_str(), "PUT" | "POST")));
        }
    }

    #[test]
    fn a_failed_copy_capability_probe_relays_the_move_instead_of_failing_it() {
        // Runs on a worker of the runtime the app installs for Tauri. An
        // unoptimised relay Move, SDK calls included, needs more than tokio's
        // default 2 MiB worker stack (it overflowed a real dev-build move), so
        // this also guards the larger stack crate::build_async_runtime sets.
        let runtime = crate::build_async_runtime().unwrap();
        runtime
            .block_on(runtime.spawn(copy_probe_denied_move_relays()))
            .unwrap();
    }

    async fn copy_probe_denied_move_relays() {
        use super::*;
        use crate::move_transfer::stream::tests::{fixture_config, journal_fixture, test_db_guard};
        use crate::test_s3::{serve, Response};
        let _guard = test_db_guard().await;
        // journal_fixture also opens the shared test database; the Move under
        // test is a fresh one without a journal.
        let (template, _) = journal_fixture("copy-probe-denied", 8).await;
        let session = MoveSession {
            id: format!("{}-fresh", template.id),
            progress: 0,
            status: "pending".into(),
            ..template
        };
        db::move_sessions::create_move_session(&session)
            .await
            .unwrap();
        let written = Arc::new(AtomicBool::new(false));
        let fixture = serve({
            let written = written.clone();
            let marker = session.id.clone();
            move |request| {
                let written = written.clone();
                let marker = marker.clone();
                async move {
                    let path = request.path.split('?').next().unwrap().to_string();
                    if path.contains("/.r2-operation-checks/") {
                        // The deployment denies CopyObject on the probe prefix;
                        // every other probe step behaves like S3.
                        if request.headers.contains_key("x-amz-copy-source") {
                            return Response::xml(
                                403,
                                "<Error><Code>AccessDenied</Code><Message>Copy denied</Message></Error>",
                            );
                        }
                        return match request.method.as_str() {
                            "PUT" if request.headers.contains_key("if-none-match") => {
                                Response::xml(
                                    412,
                                    "<Error><Code>PreconditionFailed</Code><Message>exists</Message></Error>",
                                )
                            }
                            "PUT" => Response::empty(200).header("etag", "\"probe\""),
                            "HEAD" => Response::empty(200)
                                .header("etag", "\"probe\"")
                                .header("content-length", 8),
                            _ => Response::empty(204),
                        };
                    }
                    if path.ends_with("/source") {
                        return Response::xml(200, "original").header("etag", "\"source\"");
                    }
                    if request.method == "PUT" {
                        written.store(true, Ordering::SeqCst);
                        return Response::empty(200).header("etag", "\"destination\"");
                    }
                    if written.load(Ordering::SeqCst) {
                        Response::empty(200)
                            .header("etag", "\"destination\"")
                            .header("content-length", 8)
                            .header("x-amz-meta-r2-move-task", marker)
                    } else {
                        Response::empty(404)
                    }
                }
            }
        })
        .await;
        let config = fixture_config(&fixture.endpoint);
        let moved = move_file_internal(
            &shared_http_client().unwrap(),
            &session,
            &config,
            &config,
            None,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap()
        .expect("the move copies its source");
        assert_eq!(moved.uploaded_size, 8);
        let journal = get_move_journal(&session.id).await.unwrap().unwrap();
        assert_eq!(journal.stage, "copied");
        assert_eq!(journal.destination.unwrap().etag, "\"destination\"");
        let requests = fixture.requests.lock().unwrap();
        let relayed: Vec<_> = requests
            .iter()
            .filter(|request| request.method == "PUT" && request.path.contains("/destination"))
            .collect();
        assert_eq!(relayed.len(), 1);
        assert_eq!(relayed[0].body, b"original");
        assert_eq!(
            relayed[0].headers.get("if-none-match").map(String::as_str),
            Some("*")
        );
        assert!(!requests.iter().any(|request| {
            request.headers.contains_key("x-amz-copy-source")
                && !request.path.contains("/.r2-operation-checks/")
        }));
    }

    #[tokio::test]
    async fn large_compatible_moves_relay_even_where_part_copy_conditions_hold() {
        use super::*;
        use crate::move_transfer::planner::SINGLE_COPY_LIMIT;
        use crate::move_transfer::stream::tests::fixture_config;
        use crate::test_s3::{serve, Response};
        // An endpoint that enforces every condition the capability probes try.
        let fixture = serve(|request| async move {
            let refused = || {
                Response::xml(
                    412,
                    "<Error><Code>PreconditionFailed</Code><Message>condition</Message></Error>",
                )
            };
            let conditional = request.headers.contains_key("x-amz-copy-source")
                || request.headers.contains_key("if-none-match");
            match request.method.as_str() {
                "PUT" if conditional => refused(),
                "PUT" if request.path.contains("uploadId=") => {
                    Response::empty(200).header("etag", "\"part\"")
                }
                "PUT" => Response::empty(200).header("etag", "\"probe\""),
                "POST" if request.path.contains("uploadId=") => refused(),
                "POST" => Response::xml(
                    200,
                    "<InitiateMultipartUploadResult><UploadId>probe-upload</UploadId></InitiateMultipartUploadResult>",
                ),
                "GET" => Response::xml(
                    200,
                    "<ListPartsResult><IsTruncated>false</IsTruncated></ListPartsResult>",
                ),
                "HEAD" => Response::empty(200)
                    .header("etag", "\"probe\"")
                    .header("content-length", 8),
                _ => Response::empty(204),
            }
        })
        .await;
        let config = fixture_config(&fixture.endpoint);
        let session = MoveSession {
            id: "compatible-large-move".into(),
            source_key: "source".into(),
            dest_key: "destination".into(),
            source_bucket: "bucket".into(),
            source_account_id: "account".into(),
            source_provider: "minio".into(),
            dest_bucket: "bucket".into(),
            dest_account_id: "account".into(),
            dest_provider: "minio".into(),
            delete_original: true,
            file_size: 0,
            progress: 0,
            status: "pending".into(),
            error: None,
            created_at: 0,
            updated_at: 0,
        };
        // Compatible multipart copy is not validated on any deployment yet
        // (review NEXT-02), so a large object relays as in v0.3.5, without
        // probing at all.
        assert_eq!(
            execution_plan(&session, &config, &config, SINGLE_COPY_LIMIT + 1)
                .await
                .unwrap(),
            TransferPlan::Relay
        );
        assert!(fixture.requests.lock().unwrap().is_empty());
        // A confirmed single conditional copy is still used.
        assert_eq!(
            execution_plan(&session, &config, &config, SINGLE_COPY_LIMIT)
                .await
                .unwrap(),
            TransferPlan::SingleCopy
        );
        // Native AWS keeps its conditional multipart copy.
        let aws = |bucket: &str| {
            MoveConfig::Aws(crate::providers::aws::AwsConfig {
                bucket: bucket.into(),
                access_key_id: "a".into(),
                secret_access_key: "s".into(),
                region: "us-east-1".into(),
                endpoint_scheme: None,
                endpoint_host: None,
                force_path_style: false,
            })
        };
        assert_eq!(
            execution_plan(&session, &aws("a"), &aws("b"), SINGLE_COPY_LIMIT + 1)
                .await
                .unwrap(),
            TransferPlan::MultipartCopy
        );
    }
}
