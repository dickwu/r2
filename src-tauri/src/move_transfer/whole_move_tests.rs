//! Whole moves against an in-memory S3 endpoint: from the copy to the deleted source.

use super::{
    config::MoveConfig,
    finishing::delete_source,
    planner::{head_identity, scope, TransferPlan, SINGLE_COPY_LIMIT, TRANSFER_MARKER},
    server_copy,
    stream::{
        copy_timeout, recover_absent_destination, shared_http_client, stream_multipart,
        tests::test_db_guard,
    },
    test_store::{Rules, TestStore},
    worker::{
        execution_plan, move_file_internal, recovery_failure_status, run_plan, source_read_refused,
        unknown_outcome_message,
    },
};
use crate::db::{
    self,
    move_sessions::{get_move_journal, save_move_journal, MoveJournal},
    MoveSession,
};
use aws_sdk_s3::operation::head_object::HeadObjectOutput;
use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const SOURCE: &str = "/photos/a.txt";
const DEST: &str = "/archive/a.txt";

/// An unoptimised move needs the larger stack of the app's own runtime.
fn run(test: impl Future<Output = ()> + Send + 'static) {
    let runtime = crate::build_async_runtime().unwrap();
    runtime.block_on(runtime.spawn(test)).unwrap();
}

fn off() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

/// `a.txt`, on its way from the bucket `photos` to `archive`.
struct Move {
    session: MoveSession,
    source: MoveConfig,
    dest: MoveConfig,
}

impl Move {
    async fn new(store: &TestStore, source_key: &str, dest_key: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        db::init_test_db().await;
        let session = MoveSession {
            id: format!("whole-move-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
            source_key: "a.txt".into(),
            dest_key: "a.txt".into(),
            source_bucket: "photos".into(),
            source_account_id: "account".into(),
            source_provider: "minio".into(),
            dest_bucket: "archive".into(),
            dest_account_id: "account".into(),
            dest_provider: "minio".into(),
            delete_original: true,
            file_size: 8,
            progress: 0,
            status: "pending".into(),
            error: None,
            created_at: 0,
            updated_at: 0,
        };
        db::move_sessions::create_move_session(&session)
            .await
            .unwrap();
        store.put(SOURCE, "original");
        Self {
            session,
            source: store.config("photos", source_key),
            dest: store.config("archive", dest_key),
        }
    }

    async fn copy(&self) -> Result<(), String> {
        self.copy_unless(&off(), &off()).await
    }

    async fn copy_unless(
        &self,
        cancelled: &Arc<AtomicBool>,
        paused: &Arc<AtomicBool>,
    ) -> Result<(), String> {
        let client = shared_http_client().unwrap();
        move_file_internal(
            &client,
            &self.session,
            &self.source,
            &self.dest,
            None,
            cancelled,
            paused,
        )
        .await
        .map(|copied| assert!(copied.is_some()))
    }

    /// The header that tells the copy of this move from any other object.
    fn marker(&self) -> (String, String) {
        (
            format!("x-amz-meta-{TRANSFER_MARKER}"),
            self.session.id.clone(),
        )
    }

    /// An open upload to the destination that this move knows of.
    async fn open_upload(&self) {
        let client = self.dest.client().await.unwrap();
        let request = client.create_multipart_upload().bucket("archive");
        let upload = request.key("a.txt").send().await.unwrap();
        let id = upload.upload_id().unwrap();
        db::save_move_upload_session(&self.session.id, id, 5 << 20)
            .await
            .unwrap();
    }

    async fn knows_an_upload(&self) -> bool {
        let upload = db::get_move_upload_session(&self.session.id).await;
        upload.unwrap().is_some()
    }

    /// The storage copies the object in parts, as it does with large ones.
    async fn copy_in_parts(
        &self,
        head: &HeadObjectOutput,
        journal: &mut MoveJournal,
    ) -> Result<u64, String> {
        let plan = TransferPlan::MultipartCopy;
        let (session, dest) = (&self.session, &self.dest);
        server_copy::copy(plan, session, dest, head, journal, None, &off(), &off()).await
    }

    /// The app copies the object in parts.
    async fn relay_in_parts(
        &self,
        head: &HeadObjectOutput,
        journal: &mut MoveJournal,
    ) -> Result<u64, String> {
        stream_multipart(
            &shared_http_client().unwrap(),
            &self.source.client().await.unwrap(),
            &self.dest.client().await.unwrap(),
            &self.source,
            &self.dest,
            head,
            &self.session,
            journal,
            None,
            &off(),
            &off(),
        )
        .await
    }

    /// The status of this move in the list, after the message that ended it.
    async fn list_as(&self, error: &str) {
        let status = recovery_failure_status(error, Some(&self.journal().await.stage));
        db::update_move_status(&self.session.id, status, Some(error))
            .await
            .unwrap();
    }

    async fn listed(&self) -> String {
        let session = db::move_sessions::get_move_session(&self.session.id).await;
        session.unwrap().unwrap().status
    }

    async fn delete(&self) -> Result<(), String> {
        delete_source(&self.session, &self.source, &self.dest, &off(), &off()).await
    }

    async fn journal(&self) -> MoveJournal {
        get_move_journal(&self.session.id).await.unwrap().unwrap()
    }

    /// The journal of a move that is about to transfer, and the HEAD it froze.
    async fn begin(&self) -> (MoveJournal, HeadObjectOutput) {
        let (source, head) = head_identity(&self.source, "a.txt").await.unwrap().unwrap();
        let journal = MoveJournal {
            task_id: self.session.id.clone(),
            stage: "transferring".into(),
            source,
            source_scope: scope(&self.source).unwrap(),
            dest_scope: scope(&self.dest).unwrap(),
            destination: None,
            retry: Default::default(),
            metrics: Default::default(),
        };
        save_move_journal(&journal).await.unwrap();
        (journal, head)
    }
}

fn unreadable_source() -> Rules {
    Rules {
        unreadable: Some(("dest-key", "photos")),
        ..Rules::default()
    }
}

#[test]
fn a_copy_that_may_not_read_the_source_goes_through_the_app() {
    run(async {
        let _guard = test_db_guard().await;
        for plan in [TransferPlan::SingleCopy, TransferPlan::MultipartCopy] {
            let store = TestStore::start(unreadable_source()).await;
            let task = Move::new(&store, "source-key", "dest-key").await;
            let (mut journal, head) = task.begin().await;
            let copied = run_plan(
                plan,
                &shared_http_client().unwrap(),
                &task.session,
                &task.source,
                &task.dest,
                &head,
                &mut journal,
                None,
                &off(),
                &off(),
            )
            .await;
            assert_eq!(copied, Ok(8));
            let copy = store.get(DEST).unwrap();
            assert_eq!(copy.body, b"original");
            for (name, value) in [
                ("expires", "Thu, 01 Jan 2099 00:00:00 GMT"),
                ("content-type", "text/plain"),
                (
                    &format!("x-amz-meta-{TRANSFER_MARKER}"),
                    task.session.id.as_str(),
                ),
            ] {
                assert!(
                    copy.headers.contains(&(name.into(), value.into())),
                    "{name}: {:?}",
                    copy.headers
                );
            }
            assert!(store.requests(SOURCE).contains(&"GET source-key".into()));
        }
    });
}

#[test]
fn the_app_finishes_the_upload_of_a_refused_part_copy() {
    run(async {
        let _guard = test_db_guard().await;
        let store = TestStore::start(unreadable_source()).await;
        let task = Move::new(&store, "source-key", "dest-key").await;
        let (mut journal, head) = task.begin().await;
        let refused = task.copy_in_parts(&head, &mut journal).await.unwrap_err();
        assert!(source_read_refused(&refused, &task.source, &task.dest));
        assert_eq!(store.open_uploads(), 1);
        assert_eq!(task.relay_in_parts(&head, &mut journal).await, Ok(8));
        assert_eq!(store.body(DEST).as_deref(), Some("original"));
        assert_eq!(store.open_uploads(), 0);
        let started = store.requests(DEST);
        assert_eq!(
            started.iter().filter(|r| r.starts_with("POST")).count(),
            2,
            "one upload is created and completed: {started:?}"
        );
    });
}

#[tokio::test]
async fn only_a_refused_read_with_another_key_takes_the_app_route() {
    let store = TestStore::start(Rules::default()).await;
    let (source, dest) = (
        store.config("photos", "one"),
        store.config("archive", "two"),
    );
    for error in ["needs_auth: CopyObject: x", "needs_auth: UploadPartCopy: x"] {
        assert!(source_read_refused(error, &source, &dest));
        // The app would read with the same key.
        assert!(!source_read_refused(
            error,
            &source,
            &store.config("archive", "one")
        ));
    }
    for error in [
        "needs_auth: CreateMultipartUpload: x",
        "needs_auth: ListParts: x",
        "conflict: CopyObject: x",
        "outcome_unknown: CopyObject: x",
    ] {
        assert!(!source_read_refused(error, &source, &dest), "{error}");
    }
}

#[test]
fn an_upload_through_the_app_is_not_abandoned_for_a_copy() {
    run(async {
        let _guard = test_db_guard().await;
        let store = TestStore::start(Rules::default()).await;
        let task = Move::new(&store, "key", "key").await;
        let plan = || execution_plan(&task.session, &task.source, &task.dest, 8);
        db::save_move_upload_session(&task.session.id, "upload", 5 << 20)
            .await
            .unwrap();
        assert_eq!(plan().await, Ok(TransferPlan::Relay));
        let asked = store.fixture.requests.lock().unwrap().len();
        assert_eq!(asked, 0, "what the storage can do does not matter");
        db::move_sessions::delete_move_upload(&task.session.id)
            .await
            .unwrap();
        assert_eq!(plan().await, Ok(TransferPlan::SingleCopy));
    });
}

#[test]
fn a_copy_in_parts_whose_upload_expired_starts_again() {
    run(async {
        let _guard = test_db_guard().await;
        let store = TestStore::start(Rules::default()).await;
        let task = Move::new(&store, "key", "key").await;
        let (mut journal, head) = task.begin().await;
        db::save_move_upload_session(&task.session.id, "expired", 5 << 20)
            .await
            .unwrap();
        for expired in [true, false] {
            let copied = server_copy::copy(
                TransferPlan::MultipartCopy,
                &task.session,
                &task.dest,
                &head,
                &mut journal,
                None,
                &off(),
                &off(),
            )
            .await;
            if expired {
                let error = copied.unwrap_err();
                assert!(error.starts_with("transient:"), "{error}");
                assert!(!task.knows_an_upload().await);
            } else {
                assert_eq!(copied, Ok(8));
            }
        }
        assert_eq!(store.body(DEST).as_deref(), Some("original"));
    });
}

#[test]
fn a_move_deletes_its_source_whatever_the_storage_can_check() {
    run(async {
        let _guard = test_db_guard().await;
        for (conditional_delete, versioned) in
            [(true, false), (false, false), (true, true), (false, true)]
        {
            let store = TestStore::start(Rules {
                conditional_delete,
                versioned,
                ..Rules::default()
            })
            .await;
            let task = Move::new(&store, "key", "key").await;
            task.copy().await.unwrap();
            let arrived = Arc::new(Mutex::new(Vec::new()));
            store.before_requests({
                let arrived = arrived.clone();
                move |request, _| {
                    let path = request.path.split('?').next().unwrap();
                    let name = format!("{} {path}", request.method);
                    arrived.lock().unwrap().push((name, Instant::now()));
                }
            });
            let late = Duration::from_millis(200);
            store.answer_late(
                |request| request.method == "HEAD" && request.path.starts_with(DEST),
                late,
            );
            task.delete().await.unwrap();
            assert_eq!(store.body(SOURCE), None);
            assert_eq!(store.body(DEST).as_deref(), Some("original"));
            assert_eq!(task.journal().await.stage, "complete");
            // Both files are looked at right before, and the source last: what
            // is written to it after that look can be lost.
            let arrived = arrived.lock().unwrap();
            let last = &arrived[arrived.len() - 3..];
            assert_eq!(last[0].0, format!("HEAD {DEST}"));
            assert_eq!(last[1].0, format!("HEAD {SOURCE}"));
            assert_eq!(last[2].0, format!("DELETE {SOURCE}"));
            assert!(last[1].1 - last[0].1 >= late);
        }
    });
}

#[test]
fn a_source_written_right_before_its_deletion_is_kept() {
    run(async {
        let _guard = test_db_guard().await;
        // Without an answer to the question what the storage can do, too.
        for (conditional_delete, answers) in [(true, true), (true, false), (false, true)] {
            let store = TestStore::start(Rules {
                conditional_delete,
                ..Rules::default()
            })
            .await;
            let task = Move::new(&store, "key", "key").await;
            task.copy().await.unwrap();
            if !answers {
                store.fail(Some(|request| {
                    let probe = request.path.contains("/.r2-operation-checks/");
                    probe.then_some((403, "AccessDenied"))
                }));
            }
            store.before_requests(move |request, objects| {
                // While the storage can still tell, or else the app.
                let last_chance = if conditional_delete {
                    ("DELETE", SOURCE)
                } else {
                    ("HEAD", DEST)
                };
                let path = request.path.split('?').next().unwrap();
                if (request.method.as_str(), path) == last_chance {
                    objects.get_mut(SOURCE).unwrap().body = b"newer".to_vec();
                }
            });
            let error = task.delete().await.unwrap_err();
            assert!(error.starts_with("conflict:"), "{error}");
            assert_eq!(store.body(SOURCE).as_deref(), Some("newer"));
            assert_eq!(task.journal().await.stage, "delete_pending");
        }
    });
}

#[test]
fn a_deletion_that_was_carried_out_unheard_ends_the_move() {
    run(async {
        let _guard = test_db_guard().await;
        let store = TestStore::start(Rules::default()).await;
        let task = Move::new(&store, "key", "key").await;
        task.copy().await.unwrap();
        store.lose_replies(Some(|request| {
            let source = request.path.split('?').next() == Some(SOURCE);
            (source && request.method == "DELETE").then_some((500, "InternalError"))
        }));
        let error = task.delete().await.unwrap_err();
        assert!(error.starts_with("outcome_unknown:"), "{error}");
        assert_eq!(store.body(SOURCE), None);
        store.lose_replies(None);

        task.copy().await.unwrap();
        task.delete().await.unwrap();
        assert_eq!(task.journal().await.stage, "complete");
        assert_eq!(store.body(DEST).as_deref(), Some("original"));
    });
}

#[test]
fn a_copy_removed_while_the_storage_is_examined_keeps_the_source() {
    run(async {
        let _guard = test_db_guard().await;
        let store = TestStore::start(Rules::default()).await;
        let task = Move::new(&store, "key", "key").await;
        task.copy().await.unwrap();
        // The question whether DELETE checks conditions can take a minute.
        store.before_requests(|request, objects| {
            if request.method == "DELETE" && request.path.contains(".r2-operation-checks") {
                objects.remove(DEST);
            }
        });
        let error = task.delete().await.unwrap_err();
        assert!(error.starts_with("conflict:"), "{error}");
        assert_eq!(store.body(DEST), None);
        assert_eq!(store.body(SOURCE).as_deref(), Some("original"));
    });
}

#[test]
fn an_automatic_retry_leaves_a_removed_copy_to_the_user() {
    run(async {
        let _guard = test_db_guard().await;
        let store = TestStore::start(Rules::default()).await;
        let task = Move::new(&store, "key", "key").await;
        task.copy().await.unwrap();
        let mut journal = task.journal().await;
        journal.stage = "delete_pending".into();
        journal.retry.attempt_count = 1;
        save_move_journal(&journal).await.unwrap();
        store.remove(DEST);

        store.fail(Some(|request| {
            let source = request.path.split('?').next() == Some(SOURCE);
            source.then_some((403, "AccessDenied"))
        }));
        let error = task.copy().await.unwrap_err();
        assert!(error.starts_with("needs_auth:"), "{error}");
        store.fail(None);
        let error = task.copy().await.unwrap_err();
        assert!(error.starts_with("needs_action:"), "{error}");
        assert_eq!(
            recovery_failure_status(&error, Some("delete_pending")),
            "needs_action"
        );
        assert_eq!(store.body(DEST), None);

        // What a resume by the user does first.
        db::move_sessions::clear_move_retry(&task.session.id)
            .await
            .unwrap();
        task.copy().await.unwrap();
        assert_eq!(store.body(DEST).as_deref(), Some("original"));

        // The source can be gone too, if its deletion was carried out unheard.
        let mut journal = task.journal().await;
        journal.stage = "delete_unknown".into();
        journal.retry.attempt_count = 1;
        save_move_journal(&journal).await.unwrap();
        store.remove(DEST);
        store.remove(SOURCE);
        let error = task.copy().await.unwrap_err();
        assert!(error.contains("Neither the source nor its copy"), "{error}");
    });
}

#[test]
fn resuming_a_move_whose_copy_was_removed_starts_over() {
    run(async {
        let _guard = test_db_guard().await;
        // A copy that was acknowledged but not looked at yet has the last one.
        for stage in [
            "copied",
            "delete_pending",
            "delete_unknown",
            "outcome_unknown",
        ] {
            let store = TestStore::start(Rules::default()).await;
            let task = Move::new(&store, "key", "key").await;
            task.copy().await.unwrap();
            let mut journal = task.journal().await;
            journal.stage = stage.into();
            save_move_journal(&journal).await.unwrap();
            task.open_upload().await;
            db::update_move_progress(&task.session.id, 100)
                .await
                .unwrap();
            store.remove(DEST);

            task.copy().await.unwrap();
            assert_eq!(store.body(DEST).as_deref(), Some("original"));
            assert_eq!(task.journal().await.stage, "copied");
            assert!(!task.knows_an_upload().await);
            assert_eq!(store.open_uploads(), 0);
            let stored = db::move_sessions::get_move_session(&task.session.id).await;
            assert_eq!(stored.unwrap().unwrap().progress, 0);
            task.delete().await.unwrap();
            assert_eq!(store.body(SOURCE), None);
        }
    });
}

#[test]
fn resuming_a_move_whose_source_changed_or_vanished_too_keeps_what_is_there() {
    run(async {
        let _guard = test_db_guard().await;
        for changed in [true, false] {
            let store = TestStore::start(Rules::default()).await;
            let task = Move::new(&store, "key", "key").await;
            task.copy().await.unwrap();
            store.remove(DEST);
            store.remove(SOURCE);
            if changed {
                store.put(SOURCE, "newer");
            }
            let error = task.copy().await.unwrap_err();
            let status = recovery_failure_status(&error, Some(&task.journal().await.stage));
            if changed {
                assert_eq!(status, "conflict", "{error}");
                assert_eq!(store.body(SOURCE).as_deref(), Some("newer"));
            } else {
                // Resuming again cannot help, so it must not ask for that.
                assert_eq!(status, "error", "{error}");
                assert!(error.contains("Neither the source nor its copy"), "{error}");
            }
            assert_eq!(store.body(DEST), None);
        }
    });
}

/// The one request that creates the copy of a small file.
fn lost_copy(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
    (request.method == "PUT" && request.path.starts_with(DEST)).then_some((500, "InternalError"))
}

#[test]
fn a_move_whose_copy_got_lost_can_be_resumed() {
    run(async {
        let _guard = test_db_guard().await;
        // Copied by the storage, and through the app.
        for overwriting_copies in [false, true] {
            let store = TestStore::start(Rules {
                overwriting_copies,
                ..Rules::default()
            })
            .await;
            let task = Move::new(&store, "key", "key").await;
            store.fail(Some(lost_copy));
            let error = task.copy().await.unwrap_err();
            assert!(error.starts_with("outcome_unknown:"), "{error}");
            assert_eq!(task.journal().await.stage, "outcome_unknown");
            assert_eq!(store.body(DEST), None);

            store.fail(None);
            task.copy().await.unwrap();
            task.delete().await.unwrap();
            assert_eq!(store.body(DEST).as_deref(), Some("original"));
            assert_eq!(store.body(SOURCE), None);
        }
    });
}

#[test]
fn a_lost_copy_that_arrives_after_all_is_accepted() {
    run(async {
        let _guard = test_db_guard().await;
        for overwriting_copies in [false, true] {
            let store = TestStore::start(Rules {
                overwriting_copies,
                ..Rules::default()
            })
            .await;
            let task = Move::new(&store, "key", "key").await;
            store.fail(Some(lost_copy));
            task.copy().await.unwrap_err();

            // It is carried out right before the one that a resume sends.
            store.fail(None);
            let marker = task.marker();
            store.before_requests(move |request, objects| {
                if lost_copy(request).is_some() && !objects.contains_key(DEST) {
                    let mut copy = objects[SOURCE].clone();
                    copy.headers.push(marker.clone());
                    objects.insert(DEST.into(), copy);
                }
            });
            task.copy().await.unwrap();
            task.delete().await.unwrap();
            assert_eq!(store.body(DEST).as_deref(), Some("original"));
            assert_eq!(store.body(SOURCE), None);
        }
    });
}

#[test]
fn a_file_that_appears_at_the_destination_is_not_taken_for_the_copy() {
    run(async {
        let _guard = test_db_guard().await;
        for overwriting_copies in [false, true] {
            let store = TestStore::start(Rules {
                overwriting_copies,
                ..Rules::default()
            })
            .await;
            let task = Move::new(&store, "key", "key").await;
            store.before_requests(|request, objects| {
                if lost_copy(request).is_some() && !objects.contains_key(DEST) {
                    let theirs = objects[SOURCE].clone();
                    objects.insert(DEST.into(), theirs);
                }
            });
            let error = task.copy().await.unwrap_err();
            assert!(error.starts_with("conflict:"), "{error}");
            assert_eq!(store.body(SOURCE).as_deref(), Some("original"));
        }
    });
}

#[test]
fn a_destination_that_is_being_written_is_tried_again() {
    run(async {
        let _guard = test_db_guard().await;
        for overwriting_copies in [false, true] {
            let store = TestStore::start(Rules {
                overwriting_copies,
                ..Rules::default()
            })
            .await;
            let task = Move::new(&store, "key", "key").await;
            store.fail(Some(|request| {
                lost_copy(request).map(|_| (409, "ConditionalRequestConflict"))
            }));
            let error = task.copy().await.unwrap_err();
            assert!(error.starts_with("transient:"), "{error}");
            store.fail(None);
            task.copy().await.unwrap();
        }
    });
}

fn completion(request: &crate::test_s3::Request) -> bool {
    request.method == "POST" && request.path.contains("uploadId=")
}

/// S3 wants every part again if the key was written while it put them together.
#[test]
fn parts_that_met_another_write_are_sent_again() {
    run(async {
        let _guard = test_db_guard().await;
        for by_the_app in [false, true] {
            let store = TestStore::start(Rules::default()).await;
            let task = Move::new(&store, "key", "key").await;
            let (mut journal, head) = task.begin().await;
            store.fail(Some(|request| {
                completion(request).then_some((409, "ConditionalRequestConflict"))
            }));
            let copied = if by_the_app {
                task.relay_in_parts(&head, &mut journal).await
            } else {
                task.copy_in_parts(&head, &mut journal).await
            };
            assert!(copied.unwrap_err().starts_with("transient:"));
            assert_eq!(task.journal().await.stage, "transferring");
            assert_eq!(store.open_uploads(), 0);
            assert!(!task.knows_an_upload().await);
            store.fail(None);
            task.copy().await.unwrap();
        }
    });
}

#[test]
fn a_copy_may_take_longer_than_any_other_answer() {
    run(async {
        let _guard = test_db_guard().await;
        let copy_at_once = async {
            let (_store, task) = slow_copies().await;
            task.copy().await.unwrap();
        };
        let copy_in_parts = async {
            let (_store, task) = slow_copies().await;
            let (mut journal, head) = task.begin().await;
            assert_eq!(task.copy_in_parts(&head, &mut journal).await, Ok(8));
        };
        let relay_in_parts = async {
            let (_store, task) = slow_copies().await;
            let (mut journal, head) = task.begin().await;
            assert_eq!(task.relay_in_parts(&head, &mut journal).await, Ok(8));
        };
        tokio::join!(copy_at_once, copy_in_parts, relay_in_parts);
        // Putting together more than a single copy may hold moves no bytes.
        assert_eq!(copy_timeout(u64::MAX), copy_timeout(SINGLE_COPY_LIMIT));
    });
}

/// A move whose storage takes longer to copy than its client waits for an answer.
async fn slow_copies() -> (TestStore, Move) {
    use crate::providers::s3_client::TEST_FIRST_BYTE_TIMEOUT;
    let store = TestStore::start(Rules::default()).await;
    let task = Move::new(&store, "key", "key").await;
    let patience = Duration::from_secs(2);
    let client = TEST_FIRST_BYTE_TIMEOUT.scope(patience, task.dest.client());
    client.await.unwrap();
    // Every later call gets the same client.
    let client = task.dest.client().await.unwrap();
    let timeouts = client.config().timeout_config().unwrap();
    assert_eq!(timeouts.read_timeout(), Some(patience));
    store.answer_late(
        |request| completion(request) || request.headers.contains_key("x-amz-copy-source"),
        Duration::from_secs(3),
    );
    (store, task)
}

#[test]
fn a_move_stopped_during_its_copy_waits_for_the_user() {
    run(async {
        let _guard = test_db_guard().await;
        for overwriting_copies in [false, true] {
            for (cancels, status) in [(false, "paused"), (true, "needs_action")] {
                let store = TestStore::start(Rules {
                    overwriting_copies,
                    ..Rules::default()
                })
                .await;
                let task = Move::new(&store, "key", "key").await;
                let stop = off();
                store.keep_silent(Some(|request| lost_copy(request).is_some()));
                store.before_requests({
                    let stop = stop.clone();
                    move |request, _| {
                        if lost_copy(request).is_some() {
                            stop.store(true, Ordering::SeqCst);
                        }
                    }
                });
                let go_on = off();
                let (cancelled, paused) = if cancels {
                    (&stop, &go_on)
                } else {
                    (&go_on, &stop)
                };
                let error = task.copy_unless(cancelled, paused).await.unwrap_err();
                task.list_as(&error).await;
                assert_eq!(task.listed().await, status);
                // A cancelled move is neither resumed with others nor by a restart.
                db::move_sessions::pause_stale_moves_on_startup()
                    .await
                    .unwrap();
                db::resume_all_moves("photos", "account").await.unwrap();
                let resumed = if cancels { status } else { "pending" };
                assert_eq!(task.listed().await, resumed);

                store.keep_silent(None);
                task.copy().await.unwrap();
                task.delete().await.unwrap();
                assert_eq!(store.body(DEST).as_deref(), Some("original"));
                assert_eq!(store.body(SOURCE), None);
            }
        }
    });
}

#[test]
fn a_move_stopped_while_it_checks_its_copy_waits_for_the_user() {
    run(async {
        let _guard = test_db_guard().await;
        let store = TestStore::start(Rules::default()).await;
        let task = Move::new(&store, "key", "key").await;
        task.copy().await.unwrap();
        // The copy arrived after the move had gone on.
        let mut journal = task.journal().await;
        journal.stage = "transferring".into();
        journal.destination = None;
        save_move_journal(&journal).await.unwrap();
        for (cancels, status) in [(false, "paused"), (true, "needs_action")] {
            let stop = off();
            store.before_requests({
                let stop = stop.clone();
                move |request, _| {
                    if request.method == "GET" {
                        stop.store(true, Ordering::SeqCst);
                    }
                }
            });
            let go_on = off();
            let (cancelled, paused) = if cancels {
                (&stop, &go_on)
            } else {
                (&go_on, &stop)
            };
            let error = task.copy_unless(cancelled, paused).await.unwrap_err();
            task.list_as(&error).await;
            assert_eq!(task.listed().await, status);
        }
        store.before_requests(|_, _| {});
        task.copy().await.unwrap();
        task.delete().await.unwrap();
    });
}

#[test]
fn an_upload_that_is_not_needed_any_more_is_aborted() {
    run(async {
        let _guard = test_db_guard().await;
        for (stage, abort_fails) in [
            ("transferring", false),
            ("outcome_unknown", false),
            ("transferring", true),
        ] {
            let store = TestStore::start(Rules::default()).await;
            let task = Move::new(&store, "key", "key").await;
            task.copy().await.unwrap();
            let mut journal = task.journal().await;
            journal.stage = stage.into();
            journal.destination = None;
            save_move_journal(&journal).await.unwrap();
            task.open_upload().await;
            if abort_fails {
                store.fail(Some(|request| {
                    (request.method == "DELETE").then_some((503, "ServiceUnavailable"))
                }));
            }

            task.copy().await.unwrap();
            assert_eq!(store.open_uploads(), usize::from(abort_fails), "{stage}");
            assert!(!task.knows_an_upload().await);
        }
    });
}

#[test]
fn a_copy_whose_source_is_gone_is_named() {
    run(async {
        let _guard = test_db_guard().await;
        let store = TestStore::start(Rules::default()).await;
        let task = Move::new(&store, "key", "key").await;
        store.lose_replies(Some(lost_copy));
        task.copy().await.unwrap_err();
        store.lose_replies(None);
        store.remove(SOURCE);
        let error = task.copy().await.unwrap_err();
        assert!(error.contains("source no longer exists"), "{error}");
        assert_eq!(store.body(DEST).as_deref(), Some("original"));
    });
}

#[test]
fn an_upload_whose_publication_got_lost_is_published_again() {
    run(async {
        let _guard = test_db_guard().await;
        let store = TestStore::start(Rules::default()).await;
        let task = Move::new(&store, "key", "key").await;
        let (mut journal, head) = task.begin().await;
        store.fail(Some(|request| {
            (request.method == "POST" && request.path.contains("uploadId="))
                .then_some((500, "InternalError"))
        }));
        for lost in [true, false] {
            let (http, client) = (
                shared_http_client().unwrap(),
                task.dest.client().await.unwrap(),
            );
            let copied = stream_multipart(
                &http,
                &client,
                &client,
                &task.source,
                &task.dest,
                &head,
                &task.session,
                &mut journal,
                None,
                &off(),
                &off(),
            )
            .await;
            assert_eq!(copied.is_err(), lost, "{copied:?}");
            if lost {
                assert_eq!(journal.stage, "outcome_unknown");
                store.fail(None);
                let adopted = recover_absent_destination(
                    &task.source,
                    &task.dest,
                    &task.session,
                    &mut journal,
                    &off(),
                    &off(),
                )
                .await;
                assert_eq!(adopted, Ok(false));
                assert_eq!(task.journal().await.stage, "transferring");
            }
        }
        assert_eq!(store.body(DEST).as_deref(), Some("original"));
        assert_eq!(store.open_uploads(), 0);
        let requests = store.requests(DEST);
        assert_eq!(
            requests.iter().filter(|r| r.starts_with("PUT")).count(),
            1,
            "the part is uploaded once: {requests:?}"
        );
    });
}

#[test]
fn an_unknown_outcome_is_named_once() {
    for error in [
        "outcome_unknown: CopyObject: timeout",
        "CopyObject: timeout",
    ] {
        let message = unknown_outcome_message(error);
        assert!(message.starts_with("outcome_unknown: CopyObject: timeout. "));
    }
}
