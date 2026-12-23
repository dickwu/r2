use super::super::stage_wal;
use super::*;
use crate::move_transfer::test_store::{Rules, TestStore};
use crate::test_s3::{serve, Request, Response};

fn filesystem(client: Client, label: &str) -> S3NfsFs {
    let fs = S3NfsFs::new(
        client,
        "photos".into(),
        false,
        std::env::temp_dir().join(format!(
            "r2-nfs-protocol-{label}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        )),
    );
    // The fixture implements the native AWS conditional-operation contract.
    fs.configure_transfer(crate::move_transfer::config::MoveConfig::Aws(
        crate::providers::aws::AwsConfig {
            bucket: "photos".into(),
            access_key_id: "fixture".into(),
            secret_access_key: "fixture-secret".into(),
            region: "us-east-1".into(),
            endpoint_scheme: None,
            endpoint_host: None,
            force_path_style: true,
        },
    ));
    fs
}
/// Over an endpoint whose conditional operations have to be tried out first.
fn compatible_filesystem(fixture: &crate::test_s3::Fixture, label: &str) -> S3NfsFs {
    let native = filesystem(fixture.client.clone(), label);
    let fs = S3NfsFs::new(
        fixture.client.clone(),
        "photos".into(),
        false,
        native.staging_root().into(),
    );
    fs.configure_transfer(crate::move_transfer::config::MoveConfig::Minio(
        crate::providers::minio::MinioConfig {
            bucket: "photos".into(),
            access_key_id: "fixture".into(),
            secret_access_key: "fixture-secret".into(),
            endpoint_scheme: "http".into(),
            endpoint_host: fixture.endpoint.trim_start_matches("http://").into(),
            force_path_style: true,
        },
    ));
    fs
}
async fn intern(fs: &S3NfsFs, key: &str) -> fileid3 {
    let id = fs
        .intern_child(key, ROOT_ID, EntryKind::File, 0, 0)
        .unwrap();
    fs.inner.dirs.write().unwrap().insert(
        ROOT_ID,
        DirListing::complete(Arc::new(vec![DirChild {
            fileid: id,
            name: key.into(),
        }])),
    );
    // This fixture begins with a newly created, empty local stage.
    let mut stage = fs.reset_stage(id, &fs.inode(id).unwrap()).await.unwrap();
    stage.publication_guard = Some(stage::PublicationGuard::Absent);
    drop(stage);
    id
}

#[tokio::test]
async fn failed_head_never_reaches_zero_byte_put() {
    let fixture = serve(|request| async move {
        if request.method == "HEAD" {
            Response::empty(503)
        } else {
            Response::empty(200)
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "head-error");
    let name: filename3 = b"existing".as_slice().into();
    assert!(fs.create(ROOT_ID, &name, sattr3::default()).await.is_err());
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.method == "HEAD")
            .count(),
        3,
        "transient HEAD failures should retry in the common executor"
    );
    assert!(
        requests.iter().all(|request| request.method == "HEAD"),
        "a failed existence probe must never reach zero-byte PUT"
    );
}

#[tokio::test]
async fn editing_a_cached_zero_byte_inode_preserves_new_remote_content() {
    let fixture = serve(|request| async move {
        if request.method == "HEAD" {
            Response::empty(200)
                .header("content-length", 4)
                .header("etag", "\"version\"")
        } else {
            Response::xml(200, "tail").header("etag", "\"version\"")
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "stale-size");
    let id = fs
        .intern_child("note", ROOT_ID, EntryKind::File, 0, 0)
        .unwrap();
    fs.write(id, 1, b"X").await.unwrap();
    assert_eq!(fs.read(id, 0, 100).await.unwrap().0, b"tXil");
    assert!(fixture.requests.lock().unwrap().iter().any(|r| {
        r.method == "GET"
            && r.headers
                .get("if-match")
                .is_some_and(|value| value == "\"version\"")
    }));
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn a_lost_put_response_requires_matching_content_not_only_saved_metadata() {
    for changed in [false, true] {
        let fixture = serve(move |request| async move {
            if request.method == "HEAD" {
                Response::empty(200)
                    .header("content-length", 4)
                    .header("etag", "\"remote\"")
                    .header("x-amz-meta-r2-stage-snapshot", "payload.snapshot")
            } else {
                Response::xml(200, if changed { "else" } else { "ours" })
                    .header("etag", "\"remote\"")
            }
        })
        .await;
        let fs = filesystem(fixture.client.clone(), "unknown-snapshot");
        tokio::fs::create_dir_all(fs.staging_root()).await.unwrap();
        let snapshot = UploadSnapshot {
            path: fs.staging_root().join("payload.snapshot"),
            size: 4,
            generation: 1,
            publication_guard: None,
        };
        tokio::fs::write(&snapshot.path, b"ours").await.unwrap();
        assert_eq!(fs.snapshot_published("key", &snapshot).await, !changed);
        assert!(snapshot.path.exists());
        let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
    }
}

#[tokio::test]
async fn an_external_version_change_retires_the_old_nfs_handle() {
    let changed = Arc::new(AtomicBool::new(false));
    let fixture = serve({
        let changed = changed.clone();
        move |request| {
            let changed = changed.clone();
            async move {
                let (etag, body) = if changed.load(Ordering::SeqCst) {
                    ("\"new\"", "new!")
                } else {
                    ("\"old\"", "old!")
                };
                if request.method == "HEAD" {
                    Response::empty(200)
                        .header("content-length", 4)
                        .header("etag", etag)
                } else {
                    Response::xml(206, body)
                        .header("content-range", "bytes 0-3/4")
                        .header("etag", etag)
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "read-version");
    let old = fs
        .intern_child("note", ROOT_ID, EntryKind::File, 4, 0)
        .unwrap();
    assert_eq!(fs.read(old, 0, 4).await.unwrap().0, b"old!");
    changed.store(true, Ordering::SeqCst);
    fs.inner
        .read_identities
        .lock()
        .await
        .get_mut(&old)
        .unwrap()
        .observed_at = Instant::now() - DIR_CACHE_TTL;
    assert!(matches!(
        fs.read(old, 0, 4).await,
        Err(nfsstat3::NFS3ERR_STALE)
    ));
    let new = *fs.inner.inodes.read().unwrap().by_key.get("note").unwrap();
    assert_ne!(new, old);
    assert!(matches!(
        fs.getattr(old).await,
        Err(nfsstat3::NFS3ERR_STALE)
    ));
    assert_eq!(fs.read(new, 0, 4).await.unwrap().0, b"new!");
}

#[tokio::test]
async fn no_handle_outlives_the_mount_that_issued_it() {
    let fixture = serve(|_| async { Response::empty(404) }).await;
    let fs = filesystem(fixture.client.clone(), "handles");
    let child = fs
        .intern_child("note", ROOT_ID, EntryKind::File, 0, 0)
        .unwrap();
    let current = u64::from_le_bytes(fs.serverid());
    let handle = |generation: u64, id: fileid3| nfs_fh3 {
        data: [generation.to_le_bytes(), id.to_le_bytes()].concat(),
    };

    // This mount's own handles round-trip.
    for id in [ROOT_ID, child] {
        assert!(matches!(fs.fh_to_id(&fs.id_to_fh(id)), Ok(found) if found == id));
    }
    // Ids are handed out per mount, so an earlier mount's handle may name
    // another file now and its root another bucket's root. A Windows drive
    // letter a crash left mapped sends exactly such a cached root handle,
    // without a MOUNT call, should a later mount reuse its address. None is
    // accepted, the root's included; one from a later mount (after a clock
    // step) is no handle.
    for id in [ROOT_ID, child] {
        assert!(matches!(
            fs.fh_to_id(&handle(current - 1, id)),
            Err(nfsstat3::NFS3ERR_STALE)
        ));
        assert!(matches!(
            fs.fh_to_id(&handle(current + 1, id)),
            Err(nfsstat3::NFS3ERR_BADHANDLE)
        ));
    }
    // Only the 16-byte layout is a handle, however much of the root's it shares.
    let root = fs.id_to_fh(ROOT_ID).data;
    for data in [
        root[..8].to_vec(),
        root[..15].to_vec(),
        root.iter().copied().chain([0]).collect(),
        Vec::new(),
    ] {
        assert!(matches!(
            fs.fh_to_id(&nfs_fh3 { data }),
            Err(nfsstat3::NFS3ERR_BADHANDLE)
        ));
    }
}

#[tokio::test]
async fn a_later_mount_in_the_same_process_refuses_every_handle_of_an_earlier_one() {
    let fixture = serve(|_| async { Response::empty(404) }).await;
    let earlier = filesystem(fixture.client.clone(), "handles-earlier");
    let later = filesystem(fixture.client.clone(), "handles-later");
    // Ids restart in every mount, so the same id names a different file in each.
    let child = earlier
        .intern_child("earlier.txt", ROOT_ID, EntryKind::File, 0, 0)
        .unwrap();
    assert_eq!(
        later
            .intern_child("later.txt", ROOT_ID, EntryKind::File, 0, 0)
            .unwrap(),
        child
    );

    // The root's handle as much as the file's: the earlier root may be
    // another bucket's.
    for id in [ROOT_ID, child] {
        assert!(matches!(
            later.fh_to_id(&earlier.id_to_fh(id)),
            Err(nfsstat3::NFS3ERR_STALE)
        ));
        assert!(matches!(later.fh_to_id(&later.id_to_fh(id)), Ok(found) if found == id));
    }
    // Each mount has a generation of its own, later than any before it.
    assert!(u64::from_le_bytes(earlier.serverid()) < u64::from_le_bytes(later.serverid()));
}

#[test]
fn handle_generations_are_unique_and_increase_for_every_caller() {
    const THREADS: usize = 8;
    const CALLS: usize = 1000;
    // The counter is process-wide and other tests advance it at the same
    // time, so only what holds under that is asserted: no generation is
    // handed out twice, and each caller's next one is larger than its last.
    let callers: Vec<_> = (0..THREADS)
        .map(|_| {
            std::thread::spawn(|| {
                (0..CALLS)
                    .map(|_| next_handle_generation())
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let sequences: Vec<Vec<u64>> = callers
        .into_iter()
        .map(|caller| caller.join().unwrap())
        .collect();
    for sequence in &sequences {
        assert!(sequence.windows(2).all(|pair| pair[0] < pair[1]));
    }
    let mut all = sequences.concat();
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), THREADS * CALLS);
}

#[tokio::test]
async fn a_name_the_windows_client_may_have_mangled_names_nothing() {
    // The bucket holds whatever is asked for, `??.pdf` included: a macOS or
    // Linux client may name a file that.
    let fixture = serve(|request| async move {
        if request.method == "HEAD" {
            Response::empty(200)
                .header("content-length", 1)
                .header("etag", "\"object\"")
        } else {
            directory_response(&[], &[], None)
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "mangled-names");
    let mangled: filename3 = b"??.pdf".as_slice().into();
    let intact: filename3 = b"note.pdf".as_slice().into();

    // From the Windows client `?` stands for a lost character, so the name is
    // neither stored nor even looked for.
    assert!(matches!(
        S3NfsFs::child_name_with(&mangled, true),
        Err(nfsstat3::NFS3ERR_INVAL)
    ));
    assert!(matches!(
        fs.lookup_with(ROOT_ID, &mangled, true).await,
        Err(nfsstat3::NFS3ERR_NOENT)
    ));
    assert!(fixture.requests.lock().unwrap().is_empty());
    // A name without one is unaffected.
    assert_eq!(S3NfsFs::child_name_with(&intact, true).unwrap(), "note.pdf");
    let note = fs.lookup_with(ROOT_ID, &intact, true).await.unwrap();
    assert_eq!(fs.inode(note).unwrap().key, "note.pdf");
    // From any other client `?` is an ordinary character.
    assert_eq!(S3NfsFs::child_name_with(&mangled, false).unwrap(), "??.pdf");
    let object = fs.lookup_with(ROOT_ID, &mangled, false).await.unwrap();
    assert_eq!(fs.inode(object).unwrap().key, "??.pdf");
    // Even with that object known, the Windows client's `??.pdf` is not it.
    assert!(matches!(
        fs.lookup_with(ROOT_ID, &mangled, true).await,
        Err(nfsstat3::NFS3ERR_NOENT)
    ));
    // The filesystem serves the client of the platform it was built for.
    assert_eq!(fs.child_name(&mangled).is_err(), cfg!(windows));
    assert_eq!(fs.lookup(ROOT_ID, &mangled).await.is_err(), cfg!(windows));
}

#[tokio::test]
async fn storage_health_recovers_after_successful_io() {
    let offline = Arc::new(AtomicBool::new(true));
    let fixture = serve({
        let offline = offline.clone();
        move |_| {
            let offline = offline.clone();
            async move {
                if offline.load(Ordering::SeqCst) {
                    Response::empty(403)
                } else {
                    Response::empty(200)
                        .header("content-length", 0)
                        .header("etag", "\"empty\"")
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "health");
    assert!(fs.object_head("key").await.is_err());
    assert!(fs.health_snapshot().await.last_error.is_some());
    offline.store(false, Ordering::SeqCst);
    assert!(fs.object_head("key").await.unwrap().is_some());
    let health = fs.health_snapshot().await;
    assert!(health.last_error.is_none());
    assert!(health.last_successful_io.is_some());
}

#[tokio::test]
async fn chunk_read_retries_a_transient_get_inside_the_same_identity() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fixture = serve({
        let attempts = attempts.clone();
        move |request| {
            let attempts = attempts.clone();
            async move {
                if request.method == "HEAD" {
                    Response::empty(200)
                        .header("content-length", 4)
                        .header("etag", "\"retry\"")
                } else if request.method == "GET" {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        Response::empty(503)
                    } else {
                        Response::xml(206, "data")
                            .header("content-range", "bytes 0-3/4")
                            .header("etag", "\"retry\"")
                    }
                } else {
                    Response::empty(400)
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "read-get-retry");
    let id = fs
        .intern_child("note", ROOT_ID, EntryKind::File, 4, 0)
        .unwrap();

    assert_eq!(fs.read(id, 0, 4).await.unwrap().0, b"data");
    assert_eq!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == "GET")
            .count(),
        2
    );
}

#[tokio::test]
async fn chunk_read_does_not_retry_authorization_failures() {
    let fixture = serve(|request| async move {
        if request.method == "HEAD" {
            Response::empty(200)
                .header("content-length", 4)
                .header("etag", "\"auth\"")
        } else if request.method == "GET" {
            Response::empty(403)
        } else {
            Response::empty(400)
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "read-get-auth");
    let id = fs
        .intern_child("note", ROOT_ID, EntryKind::File, 4, 0)
        .unwrap();

    assert!(matches!(
        fs.read(id, 0, 4).await,
        Err(nfsstat3::NFS3ERR_ACCES)
    ));
    assert_eq!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == "GET")
            .count(),
        1
    );
}

#[tokio::test]
async fn chunk_read_rejects_identity_header_mismatch_without_retry() {
    let fixture = serve(|request| async move {
        if request.method == "HEAD" {
            Response::empty(200)
                .header("content-length", 1)
                .header("etag", "\"short\"")
        } else if request.method == "GET" {
            Response {
                status: 206,
                headers: Vec::new(),
                body: b"x".to_vec(),
            }
            .header("content-range", "bytes 0-1/1")
            .header("content-length", "1")
            .header("etag", "\"short\"")
        } else {
            Response::empty(400)
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "read-get-header-mismatch");
    let id = fs
        .intern_child("note", ROOT_ID, EntryKind::File, 1, 0)
        .unwrap();

    assert!(matches!(fs.read(id, 0, 1).await, Err(nfsstat3::NFS3ERR_IO)));
    assert_eq!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == "GET")
            .count(),
        1
    );
}

#[tokio::test]
async fn stage_prime_retries_interrupted_body_without_applying_partial_bytes() {
    let gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fixture = serve({
        let gets = gets.clone();
        move |request| {
            let gets = gets.clone();
            async move {
                if request.method == "HEAD" {
                    return Response::empty(200)
                        .header("content-length", 4)
                        .header("etag", "\"stage\"");
                }
                if request.method == "GET" {
                    if gets.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Response {
                            status: 200,
                            headers: vec![
                                ("content-length".into(), "4".into()),
                                ("etag".into(), "\"stage\"".into()),
                            ],
                            body: b"da".to_vec(),
                        };
                    }
                    return Response::xml(200, "data").header("etag", "\"stage\"");
                }
                Response::empty(400)
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "stage-get-body-retry");
    let id = fs
        .intern_child("note", ROOT_ID, EntryKind::File, 4, 0)
        .unwrap();

    fs.write(id, 1, b"X").await.unwrap();
    assert_eq!(fs.read(id, 0, 4).await.unwrap().0, b"dXta");
    assert_eq!(gets.load(Ordering::SeqCst), 2);
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn stage_prime_does_not_retry_authorization_failures() {
    let fixture = serve(|request| async move {
        if request.method == "HEAD" {
            Response::empty(200)
                .header("content-length", 4)
                .header("etag", "\"stage-auth\"")
        } else if request.method == "GET" {
            Response::empty(403)
        } else {
            Response::empty(400)
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "stage-get-auth");
    let id = fs
        .intern_child("note", ROOT_ID, EntryKind::File, 4, 0)
        .unwrap();

    assert!(matches!(
        fs.write(id, 1, b"X").await,
        Err(nfsstat3::NFS3ERR_ACCES)
    ));
    assert_eq!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == "GET")
            .count(),
        1
    );
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn relay_rename_upload_part_retries_transient_upload_and_honors_cancel_before_get() {
    const PART: u64 = 5 * 1024 * 1024;
    let puts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fixture = serve({
        let puts = puts.clone();
        move |request| {
            let puts = puts.clone();
            async move {
                if request.method == "GET" {
                    return Response {
                        status: 206,
                        headers: vec![
                            ("content-length".into(), PART.to_string()),
                            (
                                "content-range".into(),
                                format!("bytes 0-{}/{}", PART - 1, PART),
                            ),
                            ("etag".into(), "\"relay-source\"".into()),
                        ],
                        body: vec![b'r'; PART as usize],
                    };
                }
                if request.method == "PUT" {
                    if puts.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Response::xml(
                            503,
                            "<Error><Code>ServiceUnavailable</Code></Error>",
                        );
                    }
                    // S3 returns a part's ETag as a response header, not a body.
                    return Response::empty(200).header("etag", "\"relay-part\"");
                }
                Response::empty(400)
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "relay-upload-part-retry");
    let object = RenameObject {
        from: "source".into(),
        to: "target".into(),
        source_etag: "\"relay-source\"".into(),
        size: PART,
        destination_etag: None,
        phase: "pending".into(),
        replaced_etag: None,
        source_version: None,
    };
    let plan = crate::move_transfer::stream::MultipartPlan::new(
        fs.inner.transfer_config.get().unwrap(),
        PART,
        Some(PART),
    )
    .unwrap();
    assert_eq!(
        fs.copy_rename_part(&object, "upload", "", false, 1, &plan)
            .await
            .unwrap(),
        (1, "\"relay-part\"".into())
    );
    assert_eq!(puts.load(Ordering::SeqCst), 2);

    let cancelled = filesystem(fixture.client.clone(), "relay-upload-part-cancel");
    cancelled.abort_storage_operations();
    assert!(cancelled
        .copy_rename_part(&object, "upload", "", false, 1, &plan)
        .await
        .is_err());
    let get_count = fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.method == "GET")
        .count();
    assert_eq!(get_count, 1, "cancelled retry must not start another GET");
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
    let _ = tokio::fs::remove_dir_all(cancelled.staging_root()).await;
}

#[tokio::test]
async fn namespace_recovery_reconciles_a_committed_put_after_a_lost_response() {
    let committed = Arc::new(std::sync::Mutex::new(None::<String>));
    let fixture = serve({
        let committed = committed.clone();
        move |request| {
            let committed = committed.clone();
            async move {
                if request.method == "HEAD" {
                    return match committed.lock().unwrap().clone() {
                        Some(token) => Response::empty(200)
                            .header("content-length", 0)
                            .header("etag", "\"empty\"")
                            .header("x-amz-meta-r2-namespace-operation", token),
                        None => Response::empty(404),
                    };
                }
                if request.method == "PUT" {
                    *committed.lock().unwrap() = request
                        .headers
                        .get("x-amz-meta-r2-namespace-operation")
                        .cloned();
                    return Response::xml(500, "<Error><Code>InternalError</Code></Error>");
                }
                Response::empty(400)
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "namespace-response-loss");
    tokio::fs::create_dir_all(fs.staging_root()).await.unwrap();
    assert!(fs.put_empty_object("new", false).await.is_err());
    assert_eq!(
        fs.pending_upload_count().await,
        1,
        "namespace-only recovery prevents cleanup"
    );
    assert_eq!(fs.drain(1, 1).await, 1);
    fs.resume_namespace_operations().await.unwrap();
    assert_eq!(fs.pending_upload_count().await, 0);
    assert_eq!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == "PUT")
            .count(),
        1
    );
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn nfs_directory_listing_rejects_nonadjacent_cursor_cycles() {
    let pages = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fixture=serve({let pages=pages.clone();move |_|{let pages=pages.clone();async move {
        let index=pages.fetch_add(1,Ordering::SeqCst); let token=if index.is_multiple_of(2) {"a"} else {"b"};
        Response::xml(200,&format!("<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>{token}</NextContinuationToken><Contents><Key>file{index}</Key><Size>1</Size></Contents></ListBucketResult>"))
    }}}).await;
    let fs = filesystem(fixture.client.clone(), "cursor-cycle");
    assert!(
        tokio::time::timeout(Duration::from_secs(3), fs.children_of(ROOT_ID, ""))
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(pages.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn large_native_rename_uses_conditional_server_parts_without_downloads() {
    let copies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fixture=serve({let copies=copies.clone();move |request|{let copies=copies.clone();async move {
        if request.method=="HEAD" {return Response::empty(200).header("content-length",6*1024u64.pow(3)).header("etag","\"source\"");}
        if request.method=="GET" {return Response::xml(200,"<ListPartsResult><IsTruncated>false</IsTruncated></ListPartsResult>");}
        if request.method=="POST" && request.path.contains("uploads") {return Response::xml(200,"<InitiateMultipartUploadResult><UploadId>large-upload</UploadId></InitiateMultipartUploadResult>");}
        if request.method=="PUT" {assert_eq!(request.headers.get("x-amz-copy-source-if-match").map(String::as_str),Some("\"source\""));copies.fetch_add(1,Ordering::SeqCst);return Response::xml(200,"<CopyPartResult><ETag>&quot;part&quot;</ETag></CopyPartResult>");}
        assert_eq!(request.headers.get("if-none-match").map(String::as_str),Some("*"));
        Response::xml(200,"<CompleteMultipartUploadResult><ETag>&quot;large-result&quot;</ETag></CompleteMultipartUploadResult>")
    }}}).await;
    let fs = filesystem(fixture.client.clone(), "large-copy");
    tokio::fs::create_dir_all(fs.staging_root()).await.unwrap();
    let object = RenameObject {
        from: "large-source".into(),
        to: "large-destination".into(),
        source_etag: "\"source\"".into(),
        size: 6 * 1024u64.pow(3),
        destination_etag: None,
        phase: "pending".into(),
        replaced_etag: None,
        source_version: None,
    };
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(120),
            fs.copy_in_parts(&object, "large-operation")
        )
        .await
        .unwrap()
        .unwrap(),
        "\"large-result\""
    );
    assert_eq!(copies.load(Ordering::SeqCst), 308);
    assert!(!fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.method == "GET" && r.headers.contains_key("range")));
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[test]
#[ignore = "child process driver invoked only by acknowledged_writes_survive_process_death"]
fn crash_child_driver() {
    let root = PathBuf::from(std::env::var_os("R2_AUDIT_CRASH_ROOT").expect("isolated crash root"));
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let client = crate::providers::s3_client::create_s3_client(
            &crate::providers::s3_client::S3ClientConfig {
                access_key_id: "fixture",
                secret_access_key: "fixture",
                region: "us-east-1",
                endpoint_url: Some("http://127.0.0.1:1"),
                force_path_style: true,
            },
        )
        .unwrap();
        let fs = S3NfsFs::new(client, "photos".into(), false, root.clone());
        super::super::recovery::save_mount_manifest(
            &root,
            super::super::manager::MountProvider::Aws,
            "crash-account",
            "photos",
            "crash-scope",
        )
        .unwrap();
        let id = intern(&fs, "folder/持久写入.txt").await;
        fs.write(id, 0, b"acknowledged durable contents")
            .await
            .unwrap();
        tokio::fs::write(root.join("acknowledged"), b"ready")
            .await
            .unwrap();
        std::future::pending::<()>().await;
    });
}

#[tokio::test]
async fn acknowledged_writes_survive_process_death() {
    let root = std::env::temp_dir().join(format!(
        "r2-process-crash-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    ));
    tokio::fs::create_dir_all(&root).await.unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "mount::nfs_fs::protocol_tests::crash_child_driver",
            "--nocapture",
        ])
        .env("R2_AUDIT_CRASH_ROOT", &root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let ready = tokio::time::timeout(Duration::from_secs(15), async {
        while !root.join("acknowledged").exists() {
            if child.try_wait().unwrap().is_some() {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    })
    .await
    .unwrap_or(false);
    let _ = child.kill();
    let _ = child.wait();
    assert!(ready, "crash child did not acknowledge its write");
    super::super::recovery::validate_identity(
        &root,
        super::super::manager::MountProvider::Aws,
        "crash-account",
        "photos",
        "crash-scope",
    )
    .unwrap();
    let fixture = serve(|_| async { Response::empty(500) }).await;
    let fs = S3NfsFs::new(fixture.client.clone(), "photos".into(), false, root.clone());
    assert_eq!(fs.restore_stages().await.unwrap(), 1);
    let id = *fs
        .inner
        .inodes
        .read()
        .unwrap()
        .by_key
        .get("folder/持久写入.txt")
        .unwrap();
    assert_eq!(
        fs.read(id, 0, 100).await.unwrap().0,
        b"acknowledged durable contents"
    );
    assert!(
        fixture.requests.lock().unwrap().is_empty(),
        "local recovery must not guess a remote destination"
    );
    drop(fs);
    tokio::fs::remove_dir_all(root).await.unwrap();
}

#[tokio::test]
async fn delete_waits_for_the_actual_in_flight_put() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let exists = Arc::new(AtomicBool::new(false));
    let fixture = serve({
        let started = started.clone();
        let release = release.clone();
        let exists = exists.clone();
        move |request| {
            let started = started.clone();
            let release = release.clone();
            let exists = exists.clone();
            async move {
                match request.method.as_str() {
                    "PUT" => {
                        started.notify_one();
                        release.notified().await;
                        exists.store(true, Ordering::SeqCst);
                        Response::empty(200).header("etag", "\"written\"")
                    }
                    "DELETE" => {
                        exists.store(false, Ordering::SeqCst);
                        Response::empty(204)
                    }
                    "HEAD" if exists.load(Ordering::SeqCst) => Response::empty(200)
                        .header("etag", "\"written\"")
                        .header("content-length", 13),
                    _ => Response::empty(404),
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "delete-put");
    let id = intern(&fs, "note").await;
    fs.write(id, 0, b"durable bytes").await.unwrap();
    let flush = tokio::spawn({
        let fs = fs.clone();
        async move { fs.drain(1, 1).await }
    });
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    let removal = tokio::spawn({
        let fs = fs.clone();
        async move {
            let name: filename3 = b"note".as_slice().into();
            fs.remove(ROOT_ID, &name).await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!removal.is_finished());
    assert!(!fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.method == "DELETE"));
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), flush)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), removal)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!exists.load(Ordering::SeqCst));
    assert_eq!(fs.pending_upload_count().await, 0);
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn a_drain_timeout_keeps_its_publisher_owned_until_it_settles() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let exists = Arc::new(AtomicBool::new(false));
    let fixture = serve({
        let started = started.clone();
        let release = release.clone();
        let exists = exists.clone();
        move |request| {
            let started = started.clone();
            let release = release.clone();
            let exists = exists.clone();
            async move {
                match request.method.as_str() {
                    "PUT" => {
                        started.notify_one();
                        release.notified().await;
                        exists.store(true, Ordering::SeqCst);
                        Response::empty(200).header("etag", "\"written\"")
                    }
                    "HEAD" if exists.load(Ordering::SeqCst) => Response::empty(200)
                        .header("content-length", 4)
                        .header("etag", "\"written\""),
                    "DELETE" => {
                        exists.store(false, Ordering::SeqCst);
                        Response::empty(204)
                    }
                    _ => Response::empty(404),
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "drain-timeout");
    let id = intern(&fs, "note").await;
    fs.write(id, 0, b"data").await.unwrap();
    let waiter = tokio::spawn({
        let fs = fs.clone();
        async move { tokio::time::timeout(Duration::from_millis(100), fs.drain(1, 1)).await }
    });
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    assert!(waiter.await.unwrap().is_err());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), fs.wait_for_flushes())
            .await
            .is_err()
    );
    let removal = tokio::spawn({
        let fs = fs.clone();
        async move {
            let name: filename3 = b"note".as_slice().into();
            fs.remove(ROOT_ID, &name).await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!removal.is_finished());
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), removal)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!exists.load(Ordering::SeqCst));
    assert_eq!(fs.pending_upload_count().await, 0);
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn quota_rejection_does_not_acknowledge_or_replace_staged_bytes() {
    let fixture = serve(|_| async { Response::empty(404) }).await;
    let fs = filesystem(fixture.client.clone(), "quota");
    let id = intern(&fs, "note").await;
    fs.configure_quota(8_210).await;
    fs.write(id, 0, b"four").await.unwrap();
    assert!(matches!(
        fs.write(id, 0, b"too long").await,
        Err(nfsstat3::NFS3ERR_NOSPC)
    ));
    assert_eq!(fs.read(id, 0, 100).await.unwrap().0, b"four");
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn repeated_drain_rounds_do_not_retry_an_auth_failure() {
    let puts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fixture = serve({
        let puts = puts.clone();
        move |request| {
            let puts = puts.clone();
            async move {
                if request.method == "PUT" {
                    puts.fetch_add(1, Ordering::SeqCst);
                }
                Response::xml(403, "<Error><Code>AccessDenied</Code></Error>")
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "auth-budget");
    let id = intern(&fs, "note").await;
    fs.write(id, 0, b"data").await.unwrap();
    assert_eq!(fs.drain(3, 3).await, 1);
    assert_eq!(fs.drain(3, 3).await, 1);
    assert_eq!(puts.load(Ordering::SeqCst), 1);
    assert!(fs.health_snapshot().await.last_error.is_some());
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn rename_failure_before_copy_does_not_freeze_the_destination_stage() {
    let fixture = serve(|request| async move {
        if request.method == "PUT" && request.path.starts_with("/photos/a") {
            Response::xml(403, "<Error><Code>AccessDenied</Code></Error>")
        } else if request.method == "PUT" {
            Response::empty(200).header("etag", "\"b\"")
        } else {
            Response::empty(404)
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "rename-before-copy");
    let a = intern(&fs, "a").await;
    let b = intern(&fs, "b").await;
    fs.inner.dirs.write().unwrap().insert(
        ROOT_ID,
        DirListing::complete(Arc::new(vec![
            DirChild {
                fileid: a,
                name: "a".into(),
            },
            DirChild {
                fileid: b,
                name: "b".into(),
            },
        ])),
    );
    fs.write(a, 0, b"AAAA").await.unwrap();
    fs.write(b, 0, b"BBBB").await.unwrap();
    let a_name: filename3 = b"a".as_slice().into();
    let b_name: filename3 = b"b".as_slice().into();
    assert!(fs.rename(ROOT_ID, &a_name, ROOT_ID, &b_name).await.is_err());
    assert!(!tokio::fs::try_exists(fs.rename_journal_path("a", "b"))
        .await
        .unwrap());
    assert_ne!(fs.stage_guard(b).await.unwrap().state, FlushState::Paused);
    assert_eq!(fs.read(b, 0, 100).await.unwrap().0, b"BBBB");
    {
        let _namespace = fs.inner.namespace.write().await;
        fs.flush_stage_blocking(b).await.unwrap();
    }
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn uncertain_put_recovery_replays_only_with_its_original_condition() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fixture = serve({
        let attempts = attempts.clone();
        move |request| {
            let attempts = attempts.clone();
            async move {
                if request.method == "PUT" {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        return Response::xml(500, "<Error><Code>InternalError</Code></Error>");
                    }
                    if request.headers.get("if-none-match").map(String::as_str) != Some("*") {
                        return Response::xml(400, "<Error><Code>InvalidRequest</Code></Error>");
                    }
                    return Response::empty(200).header("etag", "\"committed\"");
                }
                Response::empty(404)
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "unknown-put-retry");
    let id = intern(&fs, "note").await;
    fs.write(id, 0, b"data").await.unwrap();
    let root = fs.staging_root().to_path_buf();
    let config = fs.inner.transfer_config.get().unwrap().clone();
    assert_eq!(fs.drain(1, 1).await, 1);
    drop(fs);
    let restored = S3NfsFs::new(fixture.client.clone(), "photos".into(), false, root.clone());
    restored.configure_transfer(config);
    restored.restore_stages().await.unwrap();
    assert_eq!(
        restored.drain(1, 1).await,
        0,
        "an uncertain PUT must not be a permanent latch"
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "PUT")
        .all(|r| r.headers.get("if-none-match").map(String::as_str) == Some("*")));
    drop(restored);
    let _ = tokio::fs::remove_dir_all(root).await;
}

#[tokio::test]
async fn transient_capability_failure_schedules_recovery_without_remounting() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fixture = serve({
        let attempts = attempts.clone();
        move |request| {
            let attempts = attempts.clone();
            async move {
                if request.path.contains(".r2-operation-checks/") {
                    if request.method == "PUT"
                        && !request.headers.contains_key("if-none-match")
                        && attempts.fetch_add(1, Ordering::SeqCst) == 0
                    {
                        return Response::xml(503, "<Error><Code>SlowDown</Code></Error>");
                    }
                    if request.headers.contains_key("if-none-match") {
                        return Response::xml(
                            412,
                            "<Error><Code>PreconditionFailed</Code></Error>",
                        );
                    }
                    return Response::empty(if request.method == "DELETE" { 204 } else { 200 })
                        .header("etag", "\"probe\"")
                        .header(
                            "content-length",
                            if request.method == "HEAD" { 8 } else { 0 },
                        );
                }
                if request.method == "PUT" {
                    Response::empty(200).header("etag", "\"saved\"")
                } else {
                    Response::empty(404)
                }
            }
        }
    })
    .await;
    let native = filesystem(fixture.client.clone(), "probe-recovery");
    let fs = S3NfsFs::new(
        fixture.client.clone(),
        "photos".into(),
        false,
        native.staging_root().into(),
    );
    fs.configure_transfer(crate::move_transfer::config::MoveConfig::Minio(
        crate::providers::minio::MinioConfig {
            bucket: "photos".into(),
            access_key_id: "fixture".into(),
            secret_access_key: "fixture-secret".into(),
            endpoint_scheme: "http".into(),
            endpoint_host: fixture.endpoint.trim_start_matches("http://").into(),
            force_path_style: true,
        },
    ));
    let id = intern(&fs, "note").await;
    fs.write(id, 0, b"data").await.unwrap();
    assert_eq!(fs.drain(1, 1).await, 1);
    {
        let mut stage = fs.stage_guard(id).await.unwrap();
        assert!(
            matches!(stage.state, FlushState::Failed { .. }),
            "temporary capability failure must remain retryable"
        );
        stage.state = FlushState::Failed {
            retry_after: Instant::now(),
        };
    }
    assert_eq!(fs.drain(1, 1).await, 0);
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn unsupported_rename_is_rejected_before_it_can_freeze_staged_files() {
    let fixture = serve(|request| async move {
        if request.path.contains(".r2-operation-checks/") {
            if request.headers.contains_key("x-amz-copy-source") {
                return Response::xml(
                    200,
                    "<CopyObjectResult><ETag>&quot;copied&quot;</ETag></CopyObjectResult>",
                );
            }
            if request.method == "POST" {
                // A copy in parts does not look at what it replaces either.
                return Response::xml(
                    200,
                    if request.path.contains("uploadId=") {
                        "<CompleteMultipartUploadResult><ETag>&quot;copied&quot;</ETag></CompleteMultipartUploadResult>"
                    } else {
                        "<InitiateMultipartUploadResult><UploadId>probe</UploadId></InitiateMultipartUploadResult>"
                    },
                );
            }
            if request.headers.contains_key("if-match")
                || request.headers.contains_key("if-none-match")
            {
                return Response::xml(412, "<Error><Code>PreconditionFailed</Code></Error>");
            }
            return Response::empty(if request.method == "DELETE" { 204 } else { 200 })
                .header("etag", "\"probe\"")
                .header(
                    "content-length",
                    if request.method == "HEAD" { 8 } else { 0 },
                );
        }
        if request.method == "HEAD" && request.path.split('?').next() == Some("/photos/a") {
            return Response::empty(200)
                .header("etag", "\"source\"")
                .header("content-length", 1);
        }
        if request.method == "PUT" {
            return Response::empty(200).header("etag", "\"source\"");
        }
        Response::empty(404)
    })
    .await;
    let fs = compatible_filesystem(&fixture, "unsupported-rename");
    let a = intern(&fs, "a").await;
    let b = intern(&fs, "b").await;
    fs.inner.dirs.write().unwrap().insert(
        ROOT_ID,
        DirListing::complete(Arc::new(vec![
            DirChild {
                fileid: a,
                name: "a".into(),
            },
            DirChild {
                fileid: b,
                name: "b".into(),
            },
        ])),
    );
    fs.write(a, 0, b"A").await.unwrap();
    fs.write(b, 0, b"B").await.unwrap();
    let result = fs
        .rename(
            ROOT_ID,
            &b"a".as_slice().into(),
            ROOT_ID,
            &b"b".as_slice().into(),
        )
        .await;
    assert!(
        matches!(result, Err(nfsstat3::NFS3ERR_NOTSUPP)),
        "result={result:?}, requests={:?}",
        fixture.requests.lock().unwrap()
    );
    assert!(!fs.rename_journal_path("a", "b").exists());
    assert!(fs.ensure_rename_available("a").is_ok());
    assert!(fs.ensure_rename_available("b").is_ok());
    assert_ne!(fs.stage_guard(b).await.unwrap().state, FlushState::Paused);
    {
        let _namespace = fs.inner.namespace.write().await;
        fs.flush_stage_blocking(b).await.unwrap();
    }
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn uncertain_large_copy_completes_existing_parts_without_recopying() {
    let size = 6 * 1024u64.pow(3);
    let parts=(1..=308).map(|number|{let (_,length)=stage::part_range(size,number-1);format!("<Part><PartNumber>{number}</PartNumber><ETag>&quot;p{number}&quot;</ETag><Size>{length}</Size></Part>")}).collect::<String>();
    let fixture=serve(move |request|{let parts=parts.clone();async move {
        if request.method=="HEAD" && request.path.contains("destination") {return Response::empty(404);}
        if request.method=="HEAD" {return Response::empty(200).header("content-length",size).header("etag","\"source\"");}
        if request.method=="GET" {return Response::xml(200,&format!("<ListPartsResult><IsTruncated>false</IsTruncated>{parts}</ListPartsResult>"));}
        if request.method=="POST" && request.headers.get("if-none-match").map(String::as_str)==Some("*") {return Response::xml(200,"<CompleteMultipartUploadResult><ETag>&quot;done&quot;</ETag></CompleteMultipartUploadResult>");}
        Response::empty(500)
    }}).await;
    let fs = filesystem(fixture.client.clone(), "large-complete-recovery");
    tokio::fs::create_dir_all(fs.staging_root()).await.unwrap();
    let object = RenameObject {
        from: "source".into(),
        to: "destination".into(),
        source_etag: "\"source\"".into(),
        size,
        destination_etag: None,
        phase: "copying".into(),
        replaced_etag: None,
        source_version: None,
    };
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    object.to.hash(&mut hash);
    let path = fs
        .staging_root()
        .join(format!("rename-part-recovery-{:016x}.json", hash.finish()));
    let part_size = stage::planned_part_size(size);
    let journal = stage::MultipartJournal {
        upload_id: Some("already-uploaded".into()),
        part_size,
        parts: (1..=308)
            .map(|number| (number, format!("\"p{number}\"")))
            .collect(),
        completing: true,
        precondition: Some(stage::PublicationGuard::Absent),
        ..Default::default()
    };
    stage::write_json_atomic(&path, &journal).await.unwrap();
    assert_eq!(
        fs.copy_in_parts(&object, "recovery").await.unwrap(),
        "\"done\""
    );
    assert!(!fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|request| request.method == "PUT"));
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn recovery_of_healthy_writes_is_not_blocked_by_an_unrelated_bad_manifest() {
    let fixture = serve(|request| async move {
        if request.method == "PUT" {
            Response::empty(200).header("etag", "\"saved\"")
        } else {
            Response::empty(404)
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "partial-stage-recovery");
    let id = intern(&fs, "healthy").await;
    fs.write(id, 0, b"data").await.unwrap();
    let root = fs.staging_root().to_path_buf();
    let config = fs.inner.transfer_config.get().unwrap().clone();
    drop(fs);
    tokio::fs::write(root.join("broken.stage.json"), b"{")
        .await
        .unwrap();
    let restored = S3NfsFs::new(fixture.client.clone(), "photos".into(), false, root.clone());
    restored.configure_transfer(config);
    assert_eq!(restored.restore_stages().await.unwrap(), 1);
    assert_eq!(
        restored.drain(1, 1).await,
        1,
        "the bad record remains visible while the healthy write uploads"
    );
    assert!(restored.health_snapshot().await.last_error.is_some());
    assert!(root.join("broken.stage.json").exists());
    assert_eq!(fixture.requests.lock().unwrap().iter().filter(|request|request.method=="PUT" && request.path.starts_with("/photos/healthy")).count(),1);
    drop(restored);
    let _ = tokio::fs::remove_dir_all(root).await;
}

#[tokio::test]
async fn an_unreadable_write_intent_quarantines_only_its_own_stage() {
    for malformed in [true, false] {
        let fixture = serve(|request| async move {
            if request.method == "PUT" {
                Response::empty(200).header("etag", "\"saved\"")
            } else {
                Response::empty(404)
            }
        })
        .await;
        let fs = filesystem(fixture.client.clone(), "partial-write-recovery");
        let good = intern(&fs, "healthy").await;
        let bad = intern(&fs, "interrupted").await;
        fs.write(good, 0, b"good").await.unwrap();
        fs.write(bad, 0, b"data").await.unwrap();
        let root = fs.staging_root().to_path_buf();
        let config = fs.inner.transfer_config.get().unwrap().clone();
        let path = fs.stage_guard(bad).await.unwrap().path().to_path_buf();
        drop(fs);
        let wal = path.with_extension("write.json");
        if malformed {
            tokio::fs::write(&wal, b"{").await.unwrap();
        } else {
            let state: serde_json::Value = serde_json::from_slice(
                &tokio::fs::read(path.with_extension("stage.json"))
                    .await
                    .unwrap(),
            )
            .unwrap();
            // A valid JSON record whose write cannot be replayed; the on-disk
            // file still has the manifest's size, so a length check cannot help.
            stage::write_json_atomic(&wal, &serde_json::json!({"state":state,"change":{"Write":{"offset":u64::MAX,"data":[1]}}})).await.unwrap();
        }
        let restored = S3NfsFs::new(fixture.client.clone(), "photos".into(), false, root.clone());
        restored.configure_transfer(config);
        assert_eq!(restored.restore_stages().await.unwrap(), 1);
        assert_eq!(restored.drain(1, 1).await, 1);
        assert!(wal.exists());
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"data");
        assert!(restored.ensure_rename_available("interrupted").is_err());
        let puts: Vec<_> = fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "PUT")
            .map(|r| r.path.clone())
            .collect();
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0].split('?').next(), Some("/photos/healthy"));
        drop(restored);
        let _ = tokio::fs::remove_dir_all(root).await;
    }
}

#[tokio::test]
async fn multipart_recovery_can_retry_definite_failure_and_recreate_expired_upload() {
    for expired in [false, true] {
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fixture = serve({
            let completed = completed.clone();
            move |request| {
                let completed = completed.clone();
                async move {
                    if request.method == "HEAD" { return Response::empty(404); }
                    if request.method == "GET" {
                        if expired && completed.load(Ordering::SeqCst) > 0 {
                            return Response::xml(404, "<Error><Code>NoSuchUpload</Code></Error>");
                        }
                        return Response::xml(200, "<ListPartsResult><IsTruncated>false</IsTruncated><Part><PartNumber>1</PartNumber><ETag>&quot;part&quot;</ETag><Size>4</Size></Part></ListPartsResult>");
                    }
                    if request.method == "POST" && request.path.contains("uploads") {
                        return Response::xml(200, "<InitiateMultipartUploadResult><UploadId>new-upload</UploadId></InitiateMultipartUploadResult>");
                    }
                    if request.method == "POST" {
                        assert_eq!(request.headers.get("if-none-match").map(String::as_str), Some("*"));
                        if completed.fetch_add(1, Ordering::SeqCst) == 0 {
                            return if expired { Response::xml(500,"<Error><Code>InternalError</Code></Error>") } else { Response::xml(403,"<Error><Code>AccessDenied</Code></Error>") };
                        }
                        return Response::xml(200, "<CompleteMultipartUploadResult><ETag>&quot;done&quot;</ETag></CompleteMultipartUploadResult>");
                    }
                    Response::empty(200).header("etag", "\"part\"")
                }
            }
        }).await;
        let fs = filesystem(fixture.client.clone(), "multipart-retry");
        let id = intern(&fs, "note").await;
        fs.write(id, 0, b"data").await.unwrap();
        let snapshot = fs
            .stage_guard(id)
            .await
            .unwrap()
            .upload_snapshot()
            .await
            .unwrap();
        let mut journal = snapshot.journal().await.unwrap();
        journal.upload_id = Some("old-upload".into());
        snapshot.save_journal(&journal).await.unwrap();
        assert!(fs
            .upload_stage_multipart("note", &snapshot, None, 1)
            .await
            .is_err());
        assert_eq!(snapshot.journal().await.unwrap().completing, expired);
        fs.upload_stage_multipart("note", &snapshot, None, 1)
            .await
            .unwrap();
        let journal = snapshot.journal().await.unwrap();
        assert_eq!(journal.published_etag.as_deref(), Some("\"done\""));
        assert_eq!(
            journal.upload_id.as_deref(),
            Some(if expired { "new-upload" } else { "old-upload" })
        );
        {
            let requests = fixture.requests.lock().unwrap();
            assert_eq!(
                requests.iter().filter(|r| r.method == "PUT").count(),
                usize::from(expired)
            );
        }
        let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
    }
}

#[tokio::test]
async fn uncertain_snapshot_recovery_never_overwrites_a_foreign_target() {
    let fixture = serve(|_| async move {
        Response::empty(200)
            .header("etag", "\"foreign\"")
            .header("content-length", 4)
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "foreign-target-recovery");
    let id = intern(&fs, "note").await;
    fs.write(id, 0, b"data").await.unwrap();
    let snapshot = fs
        .stage_guard(id)
        .await
        .unwrap()
        .upload_snapshot()
        .await
        .unwrap();
    let mut journal = snapshot.journal().await.unwrap();
    journal.completing = true;
    snapshot.save_journal(&journal).await.unwrap();
    assert!(fs
        .upload_stage_file("note", &snapshot, None, 1)
        .await
        .is_err());
    assert!(snapshot.path.exists());
    assert!(fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.method == "HEAD"));
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn an_unfinished_delete_does_not_block_unrelated_recovered_uploads() {
    let fixture = serve(|request| async move {
        let etag = match request.path.split('?').next() {
            Some("/photos/conflict") => "\"changed\"",
            _ => "\"old\"",
        };
        match request.method.as_str() {
            "HEAD" if request.path.starts_with("/photos/healthy") => Response::empty(404),
            "HEAD" => Response::empty(200)
                .header("content-length", 4)
                .header("last-modified", "Thu, 01 Oct 2026 12:00:00 GMT")
                .header("etag", etag),
            "PUT" => Response::empty(200).header("etag", "\"saved\""),
            _ => Response::xml(503, "<Error><Code>SlowDown</Code></Error>"),
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "partial-namespace-recovery");
    let id = intern(&fs, "healthy").await;
    fs.write(id, 0, b"data").await.unwrap();
    let [conflict, unanswered] = ["conflict", "unanswered"].map(|key| {
        let path = fs.namespace_journal_path(key);
        // As 0.3.33 wrote it, without the time of the object.
        let now = chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let intent = serde_json::json!({
            "version": 1,
            "key": key,
            "operation": "delete",
            "token": format!("1-{now}"),
            "previous_etag": "\"old\"",
        });
        std::fs::write(&path, intent.to_string()).unwrap();
        path
    });
    let root = fs.staging_root().to_path_buf();
    let config = fs.inner.transfer_config.get().unwrap().clone();
    drop(fs);
    let restored = S3NfsFs::new(fixture.client.clone(), "photos".into(), false, root.clone());
    restored.configure_transfer(config);
    assert_eq!(restored.restore_stages().await.unwrap(), 1);
    assert_eq!(restored.drain(1, 1).await, 1);
    assert!(
        !conflict.exists(),
        "another client's file is not to be deleted"
    );
    assert!(unanswered.exists());
    assert!(fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.method == "DELETE")
        .all(|request| request.path.starts_with("/photos/unanswered")));
    assert!(restored.health_snapshot().await.last_error.is_some());
    drop(restored);
    let _ = tokio::fs::remove_dir_all(root).await;
}

#[tokio::test]
async fn uploading_a_snapshot_does_not_mix_later_writes() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let fixture = serve({
        let started = started.clone();
        let release = release.clone();
        move |_| {
            let started = started.clone();
            let release = release.clone();
            async move {
                started.notify_one();
                release.notified().await;
                Response::empty(200).header("etag", "\"original\"")
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "snapshot");
    let id = intern(&fs, "note").await;
    fs.write(id, 0, b"OLD-CONTENT").await.unwrap();
    let flush = tokio::spawn({
        let fs = fs.clone();
        async move { fs.drain(1, 1).await }
    });
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    fs.write(id, 0, b"NEW-CONTENT").await.unwrap();
    release.notify_one();
    let pending = tokio::time::timeout(Duration::from_secs(3), flush)
        .await
        .unwrap()
        .unwrap();
    {
        let requests = fixture.requests.lock().unwrap();
        assert!(requests[0].body.windows(11).any(|b| b == b"OLD-CONTENT"));
        assert!(!requests[0].body.windows(11).any(|b| b == b"NEW-CONTENT"));
    }
    assert_eq!(
        pending, 1,
        "a newer durable generation must remain pending after the older snapshot commits"
    );
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn unordered_copy_failure_keeps_the_successful_key_in_its_journal() {
    let b_finished = Arc::new(tokio::sync::Notify::new());
    let fixture = serve({
        let b_finished = b_finished.clone();
        move |request| {
            let b_finished = b_finished.clone();
            async move {
                if request.method == "HEAD" {
                    return Response::empty(200)
                        .header("etag", "\"source\"")
                        .header("content-length", 1);
                }
                if request
                    .headers
                    .get("x-amz-copy-source")
                    .is_some_and(|s| s.ends_with("/A"))
                {
                    b_finished.notified().await;
                    return Response::xml(503, "<Error><Code>ServiceUnavailable</Code></Error>");
                }
                b_finished.notify_one();
                Response::xml(
                    200,
                    "<CopyObjectResult><ETag>&quot;copied-B&quot;</ETag></CopyObjectResult>",
                )
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "unordered");
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        fs.rename_objects(
            "from/",
            "to/",
            vec![
                ("from/A".into(), "to/A".into()),
                ("from/B".into(), "to/B".into()),
            ],
        ),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    let journal: RenameJournal = serde_json::from_slice(
        &tokio::fs::read(fs.rename_journal_path("from/", "to/"))
            .await
            .unwrap(),
    )
    .unwrap();
    let b = journal.objects.iter().find(|o| o.from == "from/B").unwrap();
    assert_eq!(b.to, "to/B");
    assert_eq!(b.phase, "copied");
    assert_eq!(b.destination_etag.as_deref(), Some("\"copied-B\""));
    assert!(!fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.method == "DELETE"));
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

fn directory_response(keys: &[&str], prefixes: &[&str], next: Option<&str>) -> Response {
    let mut body = format!(
        "<ListBucketResult><IsTruncated>{}</IsTruncated>",
        next.is_some()
    );
    for key in keys {
        body.push_str(&format!(
            "<Contents><Key>{key}</Key><Size>1</Size></Contents>"
        ));
    }
    for prefix in prefixes {
        body.push_str(&format!(
            "<CommonPrefixes><Prefix>{prefix}</Prefix></CommonPrefixes>"
        ));
    }
    if let Some(token) = next {
        body.push_str(&format!(
            "<NextContinuationToken>{token}</NextContinuationToken>"
        ));
    }
    body.push_str("</ListBucketResult>");
    Response::xml(200, &body)
}

fn directory_names(page: &ReadDirResult) -> Vec<String> {
    page.entries
        .iter()
        .map(|entry| String::from_utf8(entry.name.as_ref().to_vec()).unwrap())
        .collect()
}

#[tokio::test]
async fn first_readdir_returns_before_the_next_provider_page_is_requested() {
    let second_entered = Arc::new(tokio::sync::Notify::new());
    let release_second = Arc::new(tokio::sync::Notify::new());
    let fixture = serve({
        let second_entered = second_entered.clone();
        let release_second = release_second.clone();
        move |request| {
            let second_entered = second_entered.clone();
            let release_second = release_second.clone();
            async move {
                if request.path.contains("continuation-token=next") {
                    second_entered.notify_one();
                    release_second.notified().await;
                    directory_response(&["gamma"], &[], None)
                } else {
                    directory_response(&["alpha", "beta"], &[], Some("next"))
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "incremental-first-page");
    let first = tokio::time::timeout(Duration::from_secs(2), fs.readdir(ROOT_ID, 0, 100))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(directory_names(&first), ["alpha"]);
    assert!(!first.end);
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    let second = tokio::spawn({
        let fs = fs.clone();
        let cookie = first.entries[0].fileid;
        async move { fs.readdir(ROOT_ID, cookie, 100).await }
    });
    second_entered.notified().await;
    assert!(!second.is_finished());
    release_second.notify_one();
    let last = second.await.unwrap().unwrap();
    assert_eq!(directory_names(&last), ["beta", "gamma"]);
    assert!(last.end);
}

#[tokio::test]
async fn incremental_readdir_cookies_cover_a_stable_directory_exactly_once() {
    let fixture = serve(|request| async move {
        if request.path.contains("continuation-token=p2") {
            directory_response(&["e", "f"], &[], None)
        } else if request.path.contains("continuation-token=p1") {
            directory_response(&["c", "d"], &[], Some("p2"))
        } else {
            directory_response(&["a", "b"], &[], Some("p1"))
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "incremental-cookies");
    let mut cookie = 0;
    let mut names = Vec::new();
    let mut ids = std::collections::HashSet::new();
    loop {
        // A zero entry limit still has to make progress.
        let page = fs.readdir(ROOT_ID, cookie, 0).await.unwrap();
        assert_eq!(page.entries.len(), 1);
        cookie = page.entries[0].fileid;
        assert!(ids.insert(cookie));
        names.extend(directory_names(&page));
        if page.end {
            break;
        }
    }
    assert_eq!(names, ["a", "b", "c", "d", "e", "f"]);
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
    let eof = fs.readdir(ROOT_ID, cookie, 1).await.unwrap();
    assert!(eof.end && eof.entries.is_empty());
    let warm = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
    assert_eq!(directory_names(&warm), names);
    assert!(warm.end);
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn a_later_directory_prefix_wins_before_any_colliding_name_is_emitted() {
    let fixture = serve(|request| async move {
        if request.path.contains("continuation-token=p2") {
            directory_response(&["b"], &["a/"], None)
        } else if request.path.contains("continuation-token=p1") {
            directory_response(&["a#", "a."], &[], Some("p2"))
        } else {
            directory_response(&["0", "a", "a!"], &[], Some("p1"))
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "delimiter-collision");
    let first = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
    assert_eq!(directory_names(&first), ["0"]);
    assert!(!first.end);
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    let rest = fs
        .readdir(ROOT_ID, first.entries[0].fileid, 100)
        .await
        .unwrap();
    assert_eq!(directory_names(&rest), ["a", "a!", "a#", "a.", "b"]);
    assert!(matches!(rest.entries[0].attr.ftype, ftype3::NF3DIR));
    assert!(rest.end);
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn a_directory_without_a_same_named_file_can_sort_before_prior_page_files() {
    let fixture = serve(|request| async move {
        if request.path.contains("continuation-token=next") {
            directory_response(&["b"], &["a/"], None)
        } else {
            directory_response(&["a!", "a#"], &[], Some("next"))
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "implicit-delimiter-collision");
    let page = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
    assert_eq!(directory_names(&page), ["a", "a!", "a#", "b"]);
    assert!(page.end);
    assert_eq!(
        fixture.requests.lock().unwrap().len(),
        2,
        "the ambiguous first provider page needs lookahead"
    );
}

#[tokio::test]
async fn partial_directory_cache_does_not_establish_lookup_absence() {
    let fixture = serve(|request| async move {
        if request.path.contains("continuation-token=next") {
            directory_response(&["later"], &[], None)
        } else {
            directory_response(&["a", "b"], &[], Some("next"))
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "partial-lookup");
    let first = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
    assert!(!first.end);
    let later = fs.lookup_child(ROOT_ID, "", "later").await.unwrap();
    assert!(later.is_some());
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    assert!(fs.readdir(ROOT_ID, 0, 100).await.unwrap().end);
}

#[tokio::test]
async fn lookup_of_published_partial_child_does_not_fetch_the_rest_of_the_directory() {
    let second_entered = Arc::new(tokio::sync::Notify::new());
    let release_second = Arc::new(tokio::sync::Notify::new());
    let fixture = serve({
        let second_entered = second_entered.clone();
        let release_second = release_second.clone();
        move |request| {
            let second_entered = second_entered.clone();
            let release_second = release_second.clone();
            async move {
                if request.path.contains("continuation-token=next") {
                    second_entered.notify_one();
                    release_second.notified().await;
                    directory_response(&["omega"], &[], None)
                } else {
                    directory_response(&["alpha", "beta"], &[], Some("next"))
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "partial-positive-lookup");
    let page = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
    assert_eq!(directory_names(&page), ["alpha"]);
    assert!(!page.end);

    let alpha: filename3 = b"alpha".as_slice().into();
    let looked_up = tokio::time::timeout(Duration::from_secs(2), fs.lookup(ROOT_ID, &alpha))
        .await
        .unwrap()
        .unwrap();

    assert_eq!(looked_up, page.entries[0].fileid);
    {
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            !requests
                .iter()
                .any(|request| request.path.contains("continuation-token=next")),
            "exact lookup must not fetch unrelated directory pages"
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(50), second_entered.notified())
            .await
            .is_err()
    );
    release_second.notify_waiters();
}

#[tokio::test]
async fn exact_lookup_probes_directory_before_colliding_file_and_singleflights() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let fixture = serve({
        let entered = entered.clone();
        let release = release.clone();
        move |request| {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                if request.method == "GET" && request.path.contains("list-type") {
                    if request.path.contains("prefix=photos%2F") {
                        entered.notify_one();
                        release.acquire().await.unwrap().forget();
                        return directory_response(&["photos/inside.jpg"], &[], None);
                    }
                    directory_response(&["photos", "zeta"], &[], Some("next"))
                } else if request.method == "HEAD" {
                    Response::empty(200)
                        .header("content-length", 3)
                        .header("etag", "\"file\"")
                } else {
                    Response::empty(400)
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "exact-directory-singleflight");
    let first = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
    assert!(!first.end);

    let a = tokio::spawn({
        let fs = fs.clone();
        async move { fs.lookup_child(ROOT_ID, "", "photos").await }
    });
    entered.notified().await;
    let b = tokio::spawn({
        let fs = fs.clone();
        async move { fs.lookup_child(ROOT_ID, "", "photos").await }
    });
    release.add_permits(1);

    let a = a.await.unwrap().unwrap().unwrap();
    let b = b.await.unwrap().unwrap().unwrap();
    assert_eq!(a.0, b.0);
    assert_eq!(a.1.kind, EntryKind::Dir);

    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path.contains("prefix=photos%2F"))
            .count(),
        1
    );
    assert!(
        !requests
            .iter()
            .any(|request| request.method == "HEAD" && request.path.ends_with("/photos")),
        "directory wins without also probing the colliding object"
    );
}

#[tokio::test]
async fn no_listing_rename_allows_concurrent_target_exact_lookup_after_fence_release() {
    let copy_entered = Arc::new(tokio::sync::Notify::new());
    let release_copy = Arc::new(tokio::sync::Notify::new());
    let copied = Arc::new(std::sync::Mutex::new(None::<String>));
    let removed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fixture = serve({
        let copy_entered = copy_entered.clone();
        let release_copy = release_copy.clone();
        let copied = copied.clone();
        let removed = removed.clone();
        move |request| {
            let copy_entered = copy_entered.clone();
            let release_copy = release_copy.clone();
            let copied = copied.clone();
            let removed = removed.clone();
            async move {
                if request.path.contains(".r2-operation-checks/") {
                    if request.method == "DELETE" && request.headers.contains_key("if-match") {
                        return Response::xml(
                            412,
                            "<Error><Code>PreconditionFailed</Code></Error>",
                        );
                    }
                    return Response::empty(if request.method == "DELETE" { 204 } else { 200 })
                        .header("etag", "\"probe\"")
                        .header(
                            "content-length",
                            if request.method == "HEAD" { 8 } else { 0 },
                        );
                }
                if request.method == "GET" && request.path.contains("list-type") {
                    return directory_response(&[], &[], None);
                }
                let key = request
                    .path
                    .split('?')
                    .next()
                    .unwrap_or_default()
                    .trim_start_matches("/photos/")
                    .to_string();
                match request.method.as_str() {
                    "HEAD" if key == "source" && !removed.load(Ordering::SeqCst) => {
                        Response::empty(200)
                            .header("content-length", 1)
                            .header("etag", "\"source\"")
                    }
                    "HEAD" if key == "target" => {
                        if let Some(token) = copied.lock().unwrap().clone() {
                            Response::empty(200)
                                .header("content-length", 1)
                                .header("etag", "\"copied\"")
                                .header("x-amz-meta-r2-rename-operation", token)
                        } else {
                            Response::empty(404)
                        }
                    }
                    "HEAD" => Response::empty(404),
                    "PUT"
                        if key == "target" && request.headers.contains_key("x-amz-copy-source") =>
                    {
                        copy_entered.notify_one();
                        release_copy.notified().await;
                        *copied.lock().unwrap() = request
                            .headers
                            .get("x-amz-meta-r2-rename-operation")
                            .cloned();
                        Response::xml(
                            200,
                            "<CopyObjectResult><ETag>&quot;copied&quot;</ETag></CopyObjectResult>",
                        )
                    }
                    "DELETE" if key == "source" => {
                        removed.store(true, Ordering::SeqCst);
                        Response::empty(204)
                    }
                    _ => Response::empty(400),
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "no-listing-rename-lookup");
    let source_name: filename3 = b"source".as_slice().into();
    let target_name: filename3 = b"target".as_slice().into();
    let source_id = fs.lookup(ROOT_ID, &source_name).await.unwrap();
    assert_eq!(fs.inode(source_id).unwrap().key, "source");

    let rename = tokio::spawn({
        let fs = fs.clone();
        let source_name = source_name.clone();
        let target_name = target_name.clone();
        async move {
            fs.rename(ROOT_ID, &source_name, ROOT_ID, &target_name)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), copy_entered.notified())
        .await
        .expect("rename should reach the slow copy without deadlocking on its own exact lookup");

    let target_lookup = tokio::spawn({
        let fs = fs.clone();
        let target_name = target_name.clone();
        async move { fs.lookup(ROOT_ID, &target_name).await }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), async {
            while !target_lookup.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_err(),
        "target exact lookup should wait on the rename fence while copy is in flight"
    );
    release_copy.notify_one();

    let rename_result = tokio::time::timeout(Duration::from_secs(2), rename)
        .await
        .unwrap()
        .unwrap();
    if let Err(status) = rename_result {
        eprintln!(
            "rename failed with {status:?}; requests: {:?}",
            fixture.requests.lock().unwrap()
        );
        panic!("rename failed");
    }
    let target_id = tokio::time::timeout(Duration::from_secs(2), target_lookup)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(target_id, source_id);
    assert_eq!(fs.inode(target_id).unwrap().key, "target");
    assert!(fixture.requests.lock().unwrap().iter().any(|request| {
        request.method == "PUT"
            && request.path.starts_with("/photos/target")
            && request.headers.contains_key("x-amz-copy-source")
    }));
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn exact_lookup_negative_cache_is_generation_scoped() {
    let found = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fixture = serve({
        let found = found.clone();
        move |request| {
            let found = found.clone();
            async move {
                if request.method == "GET" && request.path.contains("list-type") {
                    if request.path.contains("prefix=missing%2F") {
                        return Response::xml(
                            200,
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
                        );
                    }
                    return directory_response(&[], &[], None);
                }
                if request.method == "HEAD" && request.path.starts_with("/photos/missing") {
                    if found.load(Ordering::SeqCst) {
                        Response::empty(200)
                            .header("content-length", 1)
                            .header("etag", "\"found\"")
                    } else {
                        Response::empty(404)
                    }
                } else {
                    Response::empty(400)
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "negative-generation");
    assert!(fs
        .lookup_child(ROOT_ID, "", "missing")
        .await
        .unwrap()
        .is_none());
    assert!(fs
        .lookup_child(ROOT_ID, "", "missing")
        .await
        .unwrap()
        .is_none());

    found.store(true, Ordering::SeqCst);
    fs.invalidate_dir(ROOT_ID);
    assert!(fs
        .lookup_child(ROOT_ID, "", "missing")
        .await
        .unwrap()
        .is_some());

    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.path.contains("prefix=missing%2F"))
            .count(),
        2,
        "the second miss should use the generation-bound negative cache before invalidation"
    );
}

#[tokio::test]
async fn concurrent_first_readdir_requests_share_one_provider_page() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let fixture = serve({
        let entered = entered.clone();
        let release = release.clone();
        move |_| {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                entered.notify_one();
                release.notified().await;
                directory_response(&["a", "b"], &[], Some("next"))
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "readdir-singleflight");
    let a = tokio::spawn({
        let fs = fs.clone();
        async move { fs.readdir(ROOT_ID, 0, 100).await }
    });
    entered.notified().await;
    let b = tokio::spawn({
        let fs = fs.clone();
        async move { fs.readdir(ROOT_ID, 0, 100).await }
    });
    release.notify_one();
    let a = a.await.unwrap().unwrap();
    let b = b.await.unwrap().unwrap();
    assert_eq!(directory_names(&a), ["a"]);
    assert_eq!(directory_names(&b), ["a"]);
    assert_eq!(a.entries[0].fileid, b.entries[0].fileid);
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn canceling_a_page_fetch_keeps_the_previous_cursor_for_retry() {
    let second_entered = Arc::new(tokio::sync::Notify::new());
    let release_second = Arc::new(tokio::sync::Notify::new());
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fixture = serve({
        let entered = second_entered.clone();
        let release = release_second.clone();
        let attempts = attempts.clone();
        move |request| {
            let entered = entered.clone();
            let release = release.clone();
            let attempts = attempts.clone();
            async move {
                if request.path.contains("continuation-token=next") {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        entered.notify_one();
                        release.notified().await;
                    }
                    directory_response(&["c"], &[], None)
                } else {
                    directory_response(&["a", "b"], &[], Some("next"))
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "cancel-directory-fetch");
    let first = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
    let cookie = first.entries[0].fileid;
    let pending = tokio::spawn({
        let fs = fs.clone();
        async move { fs.readdir(ROOT_ID, cookie, 100).await }
    });
    second_entered.notified().await;
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    release_second.notify_one();
    let resumed = fs.readdir(ROOT_ID, cookie, 100).await.unwrap();
    assert_eq!(directory_names(&resumed), ["b", "c"]);
    assert!(resumed.end);
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.path.contains("continuation-token=next"))
            .count(),
        2
    );
}

#[tokio::test]
async fn invalidation_rejects_the_inflight_generation_without_restarting_other_directories() {
    for invalidate_same in [true, false] {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let fixture = serve({
            let entered = entered.clone();
            let release = release.clone();
            move |_| {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    directory_response(&["a", "b"], &[], Some("next"))
                }
            }
        })
        .await;
        let fs = filesystem(fixture.client.clone(), "directory-epoch");
        let other = fs
            .intern_child("other/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
            .unwrap();
        let pending = tokio::spawn({
            let fs = fs.clone();
            async move { fs.readdir(ROOT_ID, 0, 100).await }
        });
        entered.notified().await;
        fs.invalidate_dir(if invalidate_same { ROOT_ID } else { other });
        release.notify_one();
        let result = pending.await.unwrap();
        if invalidate_same {
            assert!(matches!(result, Err(nfsstat3::NFS3ERR_BAD_COOKIE)));
            assert!(!fs.inner.dirs.read().unwrap().contains_key(&ROOT_ID));
        } else {
            assert_eq!(directory_names(&result.unwrap()), ["a"]);
        }
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn stale_and_foreign_directory_cookies_are_rejected_explicitly() {
    let fixture = serve(|_| async { directory_response(&["a", "b"], &[], None) }).await;
    let fs = filesystem(fixture.client.clone(), "stale-directory-cookie");
    let first = fs.readdir(ROOT_ID, 0, 1).await.unwrap();
    let cookie = first.entries[0].fileid;
    let other = fs
        .intern_child("other/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    assert!(matches!(
        fs.readdir(other, cookie, 100).await,
        Err(nfsstat3::NFS3ERR_BAD_COOKIE)
    ));
    fs.invalidate_dir(ROOT_ID);
    assert!(matches!(
        fs.readdir(ROOT_ID, cookie, 100).await,
        Err(nfsstat3::NFS3ERR_BAD_COOKIE)
    ));
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    assert_eq!(
        directory_names(&fs.readdir(ROOT_ID, 0, 100).await.unwrap()),
        ["a", "b"]
    );
}

#[tokio::test]
async fn a_malformed_later_page_preserves_partial_rows_and_reports_an_error() {
    for malformed in ["missing", "repeated", "regressed"] {
        let fixture = serve(move |request| async move {
            if !request.path.contains("continuation-token=next") {
                return directory_response(&["a", "b"], &[], Some("next"));
            }
            match malformed {
                "missing" => Response::xml(200, "<ListBucketResult><IsTruncated>true</IsTruncated><Contents><Key>c</Key><Size>1</Size></Contents></ListBucketResult>"),
                "repeated" => directory_response(&["c"], &[], Some("next")),
                _ => directory_response(&["a"], &[], None),
            }
        }).await;
        let fs = filesystem(fixture.client.clone(), "malformed-directory-page");
        let first = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
        assert_eq!(directory_names(&first), ["a"]);
        assert!(matches!(
            fs.readdir(ROOT_ID, first.entries[0].fileid, 100).await,
            Err(nfsstat3::NFS3ERR_IO)
        ));
        let retained = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
        assert_eq!(directory_names(&retained), ["a"]);
        assert!(!retained.end);
        assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn complete_directory_lookup_yields_between_pages_to_a_waiting_readdir() {
    let first_entered = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let release_last = Arc::new(tokio::sync::Notify::new());
    let fixture = serve({
        let entered = first_entered.clone();
        let first = release_first.clone();
        let last = release_last.clone();
        move |request| {
            let entered = entered.clone();
            let first = first.clone();
            let last = last.clone();
            async move {
                if request.path.contains("continuation-token=next") {
                    last.notified().await;
                    directory_response(&["c"], &[], None)
                } else {
                    entered.notify_one();
                    first.notified().await;
                    directory_response(&["a", "b"], &[], Some("next"))
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "directory-page-fairness");
    let complete = tokio::spawn({
        let fs = fs.clone();
        async move { fs.children_of(ROOT_ID, "").await }
    });
    first_entered.notified().await;
    let readdir = tokio::spawn({
        let fs = fs.clone();
        async move { fs.readdir(ROOT_ID, 0, 100).await }
    });
    tokio::task::yield_now().await;
    release_first.notify_one();
    let page = tokio::time::timeout(Duration::from_secs(2), readdir)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(directory_names(&page), ["a"]);
    assert!(!page.end);
    assert!(!complete.is_finished());
    release_last.notify_one();
    assert_eq!(complete.await.unwrap().unwrap().len(), 3);
}

#[tokio::test]
async fn empty_s3_path_components_are_skipped_without_losing_the_provider_cursor() {
    for dir_key in ["", "a/"] {
        let fixture = serve(move |request| async move {
            if request.path.contains("continuation-token=next") {
                directory_response(&[&format!("{dir_key}b"), &format!("{dir_key}c")], &[], None)
            } else {
                directory_response(
                    &[&format!("{dir_key}!")],
                    &[&format!("{dir_key}/")],
                    Some("next"),
                )
            }
        })
        .await;
        let fs = filesystem(fixture.client.clone(), "empty-directory-component");
        let dirid = if dir_key.is_empty() {
            ROOT_ID
        } else {
            fs.intern_child(dir_key, ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
                .unwrap()
        };
        let first = fs.readdir(dirid, 0, 100).await.unwrap();
        assert_eq!(directory_names(&first), ["!"]);
        assert!(!first.end);
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);
        let last = fs
            .readdir(dirid, first.entries[0].fileid, 100)
            .await
            .unwrap();
        assert_eq!(directory_names(&last), ["b", "c"]);
        assert!(last.end);
        assert!(fixture
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .path
            .contains("continuation-token=next"));
        assert_eq!(fs.children_of(dirid, dir_key).await.unwrap().len(), 3);
    }
}

#[tokio::test]
async fn a_skipped_empty_prefix_still_sets_the_raw_pagination_watermark() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fixture = serve({
        let calls = calls.clone();
        move |_| {
            let calls = calls.clone();
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    directory_response(&[], &["/"], Some("next"))
                } else {
                    // This is not an empty directory: the provider has regressed
                    // behind the continuation despite returning no visible names.
                    directory_response(&[], &["/"], None)
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "empty-prefix-watermark");
    assert!(matches!(
        fs.readdir(ROOT_ID, 0, 100).await,
        Err(nfsstat3::NFS3ERR_IO)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn renaming_a_directory_preserves_an_unrelated_directorys_active_cookies() {
    let copy_entered = Arc::new(tokio::sync::Notify::new());
    let copy_permits = Arc::new(Semaphore::new(0));
    let copied = Arc::new(std::sync::Mutex::new(HashMap::<String, String>::new()));
    let removed = Arc::new(std::sync::Mutex::new(
        std::collections::HashSet::<String>::new(),
    ));
    let fixture = serve({
        let copy_entered = copy_entered.clone();
        let copy_permits = copy_permits.clone();
        let copied = copied.clone();
        let removed = removed.clone();
        move |request| {
            let copy_entered = copy_entered.clone();
            let copy_permits = copy_permits.clone();
            let copied = copied.clone();
            let removed = removed.clone();
            async move {
                let url = reqwest::Url::parse(&format!("http://fixture{}", request.path)).unwrap();
                let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
                let key = url
                    .path()
                    .strip_prefix("/photos/")
                    .unwrap_or_default()
                    .to_string();
                if request.method == "GET" && query.contains_key("list-type") {
                    return match query.get("prefix").map(String::as_str).unwrap_or_default() {
                        "" => directory_response(&[], &["A/", "B/"], None),
                        "A/" if query.contains_key("delimiter") => {
                            directory_response(&["A/x"], &["A/sub/"], None)
                        }
                        "A/" => directory_response(&["A/sub/y", "A/x"], &[], None),
                        "A/sub/" => directory_response(&["A/sub/y"], &[], None),
                        "B/" if query.contains_key("continuation-token") => {
                            directory_response(&["B/c"], &[], None)
                        }
                        "B/" => directory_response(&["B/a", "B/b"], &[], Some("b-next")),
                        _ => Response::empty(400),
                    };
                }
                match request.method.as_str() {
                    "HEAD" => {
                        if matches!(key.as_str(), "A/x" | "A/sub/y")
                            && !removed.lock().unwrap().contains(&key)
                        {
                            Response::empty(200)
                                .header("content-length", 1)
                                .header("etag", "\"source\"")
                        } else if matches!(key.as_str(), "B/a" | "B/b" | "B/c") {
                            Response::empty(200)
                                .header("content-length", 1)
                                .header("etag", "\"b-object\"")
                        } else if let Some(token) = copied.lock().unwrap().get(&key) {
                            Response::empty(200)
                                .header("content-length", 1)
                                .header("etag", "\"copied\"")
                                .header("x-amz-meta-r2-rename-operation", token)
                        } else {
                            Response::empty(404)
                        }
                    }
                    "PUT" if request.headers.contains_key("x-amz-copy-source") => {
                        copy_entered.notify_one();
                        copy_permits.acquire().await.unwrap().forget();
                        copied.lock().unwrap().insert(
                            key,
                            request
                                .headers
                                .get("x-amz-meta-r2-rename-operation")
                                .unwrap()
                                .clone(),
                        );
                        Response::xml(
                            200,
                            "<CopyObjectResult><ETag>&quot;copied&quot;</ETag></CopyObjectResult>",
                        )
                    }
                    "PUT" if key == "B/a" => Response::empty(200).header("etag", "\"b-stage\""),
                    "GET" if key == "B/a" => Response {
                        status: 206,
                        headers: Vec::new(),
                        body: b"b".to_vec(),
                    }
                    .header("content-range", "bytes 0-0/1")
                    .header("content-length", "1")
                    .header("etag", "\"b-object\""),
                    "DELETE" => {
                        assert_eq!(
                            request.headers.get("if-match").map(String::as_str),
                            Some("\"source\"")
                        );
                        removed.lock().unwrap().insert(key);
                        Response::empty(204)
                    }
                    _ => Response::empty(400),
                }
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "rename-directory-cookie-scope");
    let root = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
    let a = root.entries[0].fileid;
    let b = root.entries[1].fileid;
    let a_page = fs.readdir(a, 0, 1).await.unwrap();
    let sub = a_page.entries[0].fileid;
    let sub_page = fs.readdir(sub, 0, 1).await.unwrap();
    let first_b = fs.readdir(b, 0, 100).await.unwrap();
    assert_eq!(directory_names(&first_b), ["a"]);
    let rename = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(
                ROOT_ID,
                &b"A".as_slice().into(),
                ROOT_ID,
                &b"C".as_slice().into(),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), copy_entered.notified())
        .await
        .unwrap();
    let b_file = first_b.entries[0].fileid;
    let middle_b = fs.readdir(b, b_file, 1).await.unwrap();
    assert_eq!(directory_names(&middle_b), ["b"]);
    assert!(!middle_b.end);
    assert_eq!(fs.read(b_file, 0, 1).await.unwrap().0, b"b");
    fs.write(b_file, 0, b"Z").await.unwrap();
    let _pending = tokio::time::timeout(Duration::from_secs(3), fs.drain(1, 1))
        .await
        .expect("unrelated subtree flush should not wait for A rename");
    assert!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.method == "PUT" && request.path.starts_with("/photos/B/a")),
        "unrelated subtree writeback must be allowed while A rename is stalled"
    );
    let mut late_child = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.create(a, &b"late".as_slice().into(), sattr3::default())
                .await
        }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut late_child)
            .await
            .is_err(),
        "new children under A must wait behind A's rename prefix fence"
    );
    assert!(
        !fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.path.contains("A/late")),
        "blocked late child must not publish before the rename fence releases"
    );
    late_child.abort();
    copy_permits.add_permits(2);
    tokio::time::timeout(Duration::from_secs(3), rename)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let last_b = fs
        .readdir(b, middle_b.entries[0].fileid, 100)
        .await
        .unwrap();
    assert_eq!(directory_names(&last_b), ["c"]);
    assert!(last_b.end);
    assert_eq!(fs.inode(a).unwrap().key, "C/");
    assert_eq!(fs.inode(sub).unwrap().key, "C/sub/");
    assert!(matches!(
        fs.readdir(a, sub, 100).await,
        Err(nfsstat3::NFS3ERR_BAD_COOKIE)
    ));
    assert!(matches!(
        fs.readdir(sub, sub_page.entries[0].fileid, 100).await,
        Err(nfsstat3::NFS3ERR_BAD_COOKIE)
    ));
    assert!(matches!(
        fs.readdir(ROOT_ID, a, 100).await,
        Err(nfsstat3::NFS3ERR_BAD_COOKIE)
    ));
    assert_eq!(removed.lock().unwrap().len(), 2);
    assert_eq!(copied.lock().unwrap().len(), 2);
    let b_requests = fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.path.contains("prefix=B%2F"))
        .count();
    assert_eq!(
        b_requests, 2,
        "unrelated listing must not restart after rename"
    );
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn wait_for_mutations_waits_for_scoped_fence_participants() {
    let fixture = serve(|_| async { Response::empty(500) }).await;
    let fs = filesystem(fixture.client.clone(), "wait-scoped-fence");
    let held = fs.fence_exact_key("busy").await;
    let mut waiter = tokio::spawn({
        let fs = fs.clone();
        async move { fs.wait_for_mutations().await }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut waiter)
            .await
            .is_err(),
        "wait_for_mutations must wait for scoped fence participants outside the namespace lock"
    );
    drop(held);
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .unwrap()
        .unwrap();
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

#[tokio::test]
async fn pending_rename_record_blocks_source_and_target_prefix_operations() {
    let fixture = serve(|_| async { Response::empty(500) }).await;
    let fs = filesystem(fixture.client.clone(), "pending-rename-prefix");
    let source_dir = fs
        .intern_child("A/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    let source_file = fs
        .intern_child("A/file", source_dir, EntryKind::File, 1, 0)
        .unwrap();
    let target_file = fs
        .intern_child("C/file", ROOT_ID, EntryKind::File, 1, 0)
        .unwrap();
    let record = fs.rename_journal_path("A/", "C/");
    fs.inner
        .pending_renames
        .write()
        .unwrap()
        .insert(record, ("A/".into(), "C/".into()));

    assert!(matches!(
        fs.read(source_file, 0, 1).await,
        Err(nfsstat3::NFS3ERR_IO)
    ));
    assert!(matches!(
        fs.write(target_file, 0, b"x").await,
        Err(nfsstat3::NFS3ERR_IO)
    ));
    assert!(matches!(
        fs.create(source_dir, &b"late".as_slice().into(), sattr3::default())
            .await,
        Err(nfsstat3::NFS3ERR_IO)
    ));
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// Objects behind a fixture, for tests that assert on the namespace a race
/// leaves behind rather than on the requests it sent. Every condition the
/// mount relies on is enforced the way S3 enforces it, at the moment the
/// request is applied — after any delay a test adds in front of it.
#[derive(Default)]
struct ModelBucket {
    objects: BTreeMap<String, ModelObject>,
    versions: u64,
}

struct ModelObject {
    body: Vec<u8>,
    etag: String,
    metadata: Vec<(String, String)>,
}

impl ModelBucket {
    fn with(objects: &[(&str, &[u8])]) -> Arc<std::sync::Mutex<Self>> {
        let mut bucket = Self::default();
        for (key, body) in objects {
            bucket.store(key, body.to_vec(), Vec::new());
        }
        Arc::new(std::sync::Mutex::new(bucket))
    }

    fn store(&mut self, key: &str, body: Vec<u8>, metadata: Vec<(String, String)>) -> String {
        self.versions += 1;
        let etag = format!("\"model-{}\"", self.versions);
        self.objects.insert(
            key.to_string(),
            ModelObject {
                body,
                etag: etag.clone(),
                metadata,
            },
        );
        etag
    }

    fn keys(&self) -> Vec<String> {
        self.objects.keys().cloned().collect()
    }

    fn body(&self, key: &str) -> Option<&[u8]> {
        self.objects.get(key).map(|object| object.body.as_slice())
    }

    fn respond(&mut self, request: &Request) -> Response {
        let url = reqwest::Url::parse(&format!("http://fixture{}", request.path)).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        let key = urlencoding::decode(
            url.path()
                .trim_start_matches("/photos")
                .trim_start_matches('/'),
        )
        .unwrap()
        .into_owned();
        let precondition_failed =
            || Response::xml(412, "<Error><Code>PreconditionFailed</Code></Error>");
        let current = self.objects.get(&key).map(|object| object.etag.clone());
        match request.method.as_str() {
            "GET" if query.contains_key("list-type") => self.list(&query),
            "HEAD" | "GET" => {
                let Some(object) = self.objects.get(&key) else {
                    return if request.method == "HEAD" {
                        Response::empty(404)
                    } else {
                        Response::xml(404, "<Error><Code>NoSuchKey</Code></Error>")
                    };
                };
                if request
                    .headers
                    .get("if-match")
                    .is_some_and(|expected| *expected != object.etag)
                {
                    return precondition_failed();
                }
                let total = object.body.len();
                let range = request
                    .headers
                    .get("range")
                    .and_then(|range| range.strip_prefix("bytes="))
                    .and_then(|range| range.split_once('-'))
                    .map(|(start, end)| {
                        let start: usize = start.parse().unwrap();
                        let end = end.parse::<usize>().unwrap().min(total.max(1) - 1);
                        (start, end)
                    });
                let mut response = match (request.method.as_str(), range) {
                    ("HEAD", _) => Response::empty(200).header("content-length", total),
                    (_, Some((start, end))) => Response {
                        status: 206,
                        headers: Vec::new(),
                        body: object.body[start..=end].to_vec(),
                    }
                    .header("content-range", format!("bytes {start}-{end}/{total}")),
                    _ => Response {
                        status: 200,
                        headers: Vec::new(),
                        body: object.body.clone(),
                    },
                }
                .header("etag", &object.etag);
                for (name, value) in &object.metadata {
                    response = response.header(&format!("x-amz-meta-{name}"), value);
                }
                response
            }
            "PUT" if query.contains_key("uploadId") => Response::empty(400),
            "PUT" => {
                let copied = if let Some(source) = request.headers.get("x-amz-copy-source") {
                    let source = urlencoding::decode(
                        source.trim_start_matches('/').trim_start_matches("photos/"),
                    )
                    .unwrap()
                    .into_owned();
                    let Some(source) = self.objects.get(&source) else {
                        return Response::xml(404, "<Error><Code>NoSuchKey</Code></Error>");
                    };
                    if request
                        .headers
                        .get("x-amz-copy-source-if-match")
                        .is_some_and(|expected| *expected != source.etag)
                    {
                        return precondition_failed();
                    }
                    Some(source.body.clone())
                } else {
                    None
                };
                let exclusive = request
                    .headers
                    .get("if-none-match")
                    .is_some_and(|value| value == "*");
                if (exclusive && current.is_some())
                    || request
                        .headers
                        .get("if-match")
                        .is_some_and(|expected| current.as_ref() != Some(expected))
                {
                    return precondition_failed();
                }
                let is_copy = copied.is_some();
                let metadata = request
                    .headers
                    .iter()
                    .filter_map(|(name, value)| {
                        name.strip_prefix("x-amz-meta-")
                            .map(|name| (name.to_string(), value.clone()))
                    })
                    .collect();
                let etag = self.store(
                    &key,
                    copied.unwrap_or_else(|| aws_chunked_payload(request)),
                    metadata,
                );
                if is_copy {
                    Response::xml(
                        200,
                        &format!(
                            "<CopyObjectResult><ETag>{}</ETag></CopyObjectResult>",
                            etag.replace('"', "&quot;")
                        ),
                    )
                } else {
                    Response::empty(200).header("etag", etag)
                }
            }
            "DELETE" => {
                if request
                    .headers
                    .get("if-match")
                    .is_some_and(|expected| current.as_ref() != Some(expected))
                {
                    return precondition_failed();
                }
                self.objects.remove(&key);
                Response::empty(204)
            }
            _ => Response::empty(400),
        }
    }

    fn list(&self, query: &HashMap<String, String>) -> Response {
        let prefix = query.get("prefix").cloned().unwrap_or_default();
        let delimiter = query.get("delimiter");
        let max_keys = query
            .get("max-keys")
            .and_then(|value| value.parse().ok())
            .unwrap_or(1000usize);
        let mut entries = BTreeMap::new();
        for (key, object) in self
            .objects
            .range(prefix.clone()..)
            .take_while(|(key, _)| key.starts_with(&prefix))
        {
            let common = delimiter.and_then(|delimiter| {
                key[prefix.len()..]
                    .find(delimiter.as_str())
                    .map(|index| key[..prefix.len() + index + delimiter.len()].to_string())
            });
            match common {
                Some(common) => entries.entry(common).or_insert(None),
                None => entries.entry(key.clone()).or_insert(Some(object)),
            };
        }
        let after = query.get("continuation-token");
        let page: Vec<_> = entries
            .iter()
            .filter(|(key, _)| after.is_none_or(|after| key.as_str() > after.as_str()))
            .take(max_keys + 1)
            .collect();
        let truncated = page.len() > max_keys;
        let page = &page[..page.len().min(max_keys)];
        let mut body = format!("<ListBucketResult><IsTruncated>{truncated}</IsTruncated>");
        for (key, object) in page {
            if let Some(object) = object {
                body.push_str(&format!(
                    "<Contents><Key>{key}</Key><Size>{}</Size><ETag>{}</ETag></Contents>",
                    object.body.len(),
                    object.etag.replace('"', "&quot;")
                ));
            }
        }
        for (key, object) in page {
            if object.is_none() {
                body.push_str(&format!(
                    "<CommonPrefixes><Prefix>{key}</Prefix></CommonPrefixes>"
                ));
            }
        }
        if truncated {
            if let Some((last, _)) = page.last() {
                body.push_str(&format!(
                    "<NextContinuationToken>{last}</NextContinuationToken>"
                ));
            }
        }
        body.push_str("</ListBucketResult>");
        Response::xml(200, &body)
    }
}

/// The bytes a PUT stores. The SDK may frame a streamed body with
/// `aws-chunked` content encoding and a trailing checksum.
fn aws_chunked_payload(request: &Request) -> Vec<u8> {
    let framed = request
        .headers
        .get("content-encoding")
        .is_some_and(|value| value.contains("aws-chunked"))
        || request.headers.contains_key("x-amz-decoded-content-length");
    if !framed {
        return request.body.clone();
    }
    let mut payload = Vec::new();
    let mut rest = request.body.as_slice();
    while let Some(end) = rest.windows(2).position(|pair| pair == b"\r\n") {
        let header = std::str::from_utf8(&rest[..end]).unwrap();
        let size = usize::from_str_radix(header.split(';').next().unwrap().trim(), 16).unwrap();
        rest = &rest[end + 2..];
        if size == 0 {
            break;
        }
        payload.extend_from_slice(&rest[..size]);
        rest = &rest[(size + 2).min(rest.len())..];
    }
    payload
}

/// A staged upload that is still in flight when a rename of its key (or onto
/// its key) is issued must settle before the rename copies or deletes
/// anything: a late PUT landing after the rename's DELETE would bring the
/// moved-away source back, and one landing after the copy would overwrite
/// the renamed content with the replaced file's bytes.
#[tokio::test]
async fn a_late_staged_put_cannot_resurrect_a_rename_source_or_its_replaced_target() {
    for replace_target in [false, true] {
        let bucket = if replace_target {
            ModelBucket::with(&[("src", b"renamed bytes")])
        } else {
            ModelBucket::with(&[])
        };
        let put_entered = Arc::new(tokio::sync::Notify::new());
        let release_put = Arc::new(tokio::sync::Notify::new());
        let held = Arc::new(AtomicBool::new(false));
        let fixture = serve({
            let bucket = bucket.clone();
            let put_entered = put_entered.clone();
            let release_put = release_put.clone();
            let held = held.clone();
            move |request| {
                let bucket = bucket.clone();
                let put_entered = put_entered.clone();
                let release_put = release_put.clone();
                let held = held.clone();
                async move {
                    // Only the publication of the staged bytes is delayed.
                    if request.headers.contains_key("x-amz-meta-r2-stage-snapshot")
                        && !held.swap(true, Ordering::SeqCst)
                    {
                        put_entered.notify_one();
                        release_put.notified().await;
                    }
                    bucket.lock().unwrap().respond(&request)
                }
            }
        })
        .await;
        let fs = filesystem(fixture.client.clone(), "late-put-rename");
        let staged_key = if replace_target { "dst" } else { "src" };
        let staged = intern(&fs, staged_key).await;
        fs.write(staged, 0, b"late staged bytes").await.unwrap();
        if replace_target {
            let source = fs
                .intern_child("src", ROOT_ID, EntryKind::File, 13, 0)
                .unwrap();
            fs.inner.dirs.write().unwrap().insert(
                ROOT_ID,
                DirListing::complete(Arc::new(vec![
                    DirChild {
                        fileid: staged,
                        name: "dst".into(),
                    },
                    DirChild {
                        fileid: source,
                        name: "src".into(),
                    },
                ])),
            );
        }

        let flush = tokio::spawn({
            let fs = fs.clone();
            async move { fs.drain(1, 1).await }
        });
        tokio::time::timeout(Duration::from_secs(3), put_entered.notified())
            .await
            .unwrap();
        let mut rename = tokio::spawn({
            let fs = fs.clone();
            async move {
                fs.rename(
                    ROOT_ID,
                    &b"src".as_slice().into(),
                    ROOT_ID,
                    &b"dst".as_slice().into(),
                )
                .await
            }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut rename)
                .await
                .is_err(),
            "the rename must wait for the in-flight publication of {staged_key}"
        );
        assert!(!fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.headers.contains_key("x-amz-copy-source")));
        release_put.notify_one();
        tokio::time::timeout(Duration::from_secs(3), flush)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), rename)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        {
            let bucket = bucket.lock().unwrap();
            assert_eq!(bucket.keys(), ["dst"], "nothing may come back at src");
            let expected: &[u8] = if replace_target {
                b"renamed bytes"
            } else {
                b"late staged bytes"
            };
            assert_eq!(bucket.body("dst"), Some(expected));
        }
        assert_eq!(fs.pending_upload_count().await, 0);
        let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
    }
}

/// A fixture over `bucket` that announces every server-side copy on
/// `copy_entered` and holds it until `release_copy` grants it a permit.
async fn copy_gated_fixture(
    bucket: Arc<std::sync::Mutex<ModelBucket>>,
    copy_entered: Arc<tokio::sync::Notify>,
    release_copy: Arc<tokio::sync::Semaphore>,
) -> crate::test_s3::Fixture {
    serve(move |request| {
        let bucket = bucket.clone();
        let copy_entered = copy_entered.clone();
        let release_copy = release_copy.clone();
        async move {
            if request.headers.contains_key("x-amz-copy-source") {
                copy_entered.notify_one();
                release_copy.acquire().await.unwrap().forget();
            }
            bucket.lock().unwrap().respond(&request)
        }
    })
    .await
}

/// `rm d/x` resolved to the file's id while `mv d/x t/y` held the fence.
/// Once the rename finishes that id names `t/y`, so a REMOVE that acts on the
/// id instead of the name would delete the file the user just moved.
#[tokio::test]
async fn remove_racing_a_rename_never_deletes_the_renamed_file() {
    let bucket = ModelBucket::with(&[("d/x", b"payload"), ("t/", b"")]);
    let copy_entered = Arc::new(tokio::sync::Notify::new());
    let release_copy = Arc::new(tokio::sync::Semaphore::new(0));
    let fixture =
        copy_gated_fixture(bucket.clone(), copy_entered.clone(), release_copy.clone()).await;
    let fs = filesystem(fixture.client.clone(), "remove-racing-rename");
    let d = fs
        .intern_child("d/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    let t = fs
        .intern_child("t/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    // A complete listing lets REMOVE resolve `x` without waiting on anything.
    let listed = fs.readdir(d, 0, 100).await.unwrap();
    assert_eq!(directory_names(&listed), ["x"]);
    let x = listed.entries[0].fileid;

    let rename = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(d, &b"x".as_slice().into(), t, &b"y".as_slice().into())
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), copy_entered.notified())
        .await
        .unwrap();
    let mut removal = tokio::spawn({
        let fs = fs.clone();
        async move { fs.remove(d, &b"x".as_slice().into()).await }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut removal)
            .await
            .is_err(),
        "REMOVE must wait for the rename that holds d/x"
    );
    release_copy.add_permits(1);
    tokio::time::timeout(Duration::from_secs(3), rename)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let removed = tokio::time::timeout(Duration::from_secs(3), removal)
        .await
        .unwrap()
        .unwrap();

    {
        let bucket = bucket.lock().unwrap();
        assert_eq!(
            bucket.keys(),
            ["t/", "t/y"],
            "the renamed file must survive"
        );
        assert_eq!(bucket.body("t/y"), Some(b"payload".as_slice()));
    }
    assert!(
        matches!(removed, Err(nfsstat3::NFS3ERR_NOENT)),
        "d/x no longer exists, so REMOVE must report it missing: {removed:?}"
    );
    assert_eq!(fs.inode(x).unwrap().key, "t/y");
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// A CREATE and a MKDIR inside A waited behind `mv A C` with keys built from
/// A's old path. Publishing those keys once the rename finished would bring
/// A back as a second directory next to C.
#[tokio::test]
async fn create_and_mkdir_inside_a_directory_being_renamed_land_in_its_new_path() {
    let bucket = ModelBucket::with(&[("A/x", b"x")]);
    let copy_entered = Arc::new(tokio::sync::Notify::new());
    let release_copy = Arc::new(tokio::sync::Semaphore::new(0));
    let fixture =
        copy_gated_fixture(bucket.clone(), copy_entered.clone(), release_copy.clone()).await;
    let fs = filesystem(fixture.client.clone(), "create-in-renamed-directory");
    let a = fs
        .intern_child("A/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();

    let rename = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(
                ROOT_ID,
                &b"A".as_slice().into(),
                ROOT_ID,
                &b"C".as_slice().into(),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), copy_entered.notified())
        .await
        .unwrap();
    let mut created = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.create(a, &b"late".as_slice().into(), sattr3::default())
                .await
        }
    });
    let mut made = tokio::spawn({
        let fs = fs.clone();
        async move { fs.mkdir(a, &b"sub".as_slice().into()).await }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut created)
            .await
            .is_err()
    );
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut made)
        .await
        .is_err());
    release_copy.add_permits(1);
    tokio::time::timeout(Duration::from_secs(3), rename)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (created, _) = tokio::time::timeout(Duration::from_secs(3), created)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let (made, _) = tokio::time::timeout(Duration::from_secs(3), made)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    assert_eq!(
        bucket.lock().unwrap().keys(),
        ["C/late", "C/sub/", "C/x"],
        "nothing may be published under the old path A/"
    );
    assert_eq!(fs.inode(created).unwrap().key, "C/late");
    assert_eq!(fs.inode(made).unwrap().key, "C/sub/");
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// A WRITE that waited behind `mv A C` must hold its fence on the key it
/// actually writes, C/f, so a rename or delete of C/f waits for it, and its
/// bytes must be published there.
#[tokio::test]
async fn a_write_racing_a_directory_rename_is_fenced_on_the_renamed_key() {
    let bucket = ModelBucket::with(&[("A/f", b"old!")]);
    let copy_entered = Arc::new(tokio::sync::Notify::new());
    let release_copy = Arc::new(tokio::sync::Semaphore::new(0));
    let read_entered = Arc::new(tokio::sync::Notify::new());
    let release_read = Arc::new(tokio::sync::Semaphore::new(0));
    let read_held = Arc::new(AtomicBool::new(false));
    let fixture = serve({
        let bucket = bucket.clone();
        let copy_entered = copy_entered.clone();
        let release_copy = release_copy.clone();
        let read_entered = read_entered.clone();
        let release_read = release_read.clone();
        let read_held = read_held.clone();
        move |request| {
            let bucket = bucket.clone();
            let copy_entered = copy_entered.clone();
            let release_copy = release_copy.clone();
            let read_entered = read_entered.clone();
            let release_read = release_read.clone();
            let read_held = read_held.clone();
            async move {
                if request.headers.contains_key("x-amz-copy-source") {
                    copy_entered.notify_one();
                    release_copy.acquire().await.unwrap().forget();
                }
                // The write primes its stage from the renamed object.
                if request.method == "GET"
                    && request.path.starts_with("/photos/C/f")
                    && !read_held.swap(true, Ordering::SeqCst)
                {
                    read_entered.notify_one();
                    release_read.acquire().await.unwrap().forget();
                }
                bucket.lock().unwrap().respond(&request)
            }
        }
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "write-racing-rename");
    let a = fs
        .intern_child("A/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    let f = fs.intern_child("A/f", a, EntryKind::File, 4, 0).unwrap();

    let rename = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(
                ROOT_ID,
                &b"A".as_slice().into(),
                ROOT_ID,
                &b"C".as_slice().into(),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(30), copy_entered.notified())
        .await
        .unwrap();
    let write = tokio::spawn({
        let fs = fs.clone();
        async move { fs.write(f, 0, b"new").await }
    });
    release_copy.add_permits(1);
    tokio::time::timeout(Duration::from_secs(30), rename)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), read_entered.notified())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), fs.fence_exact_key("C/f"))
            .await
            .is_err(),
        "the write must hold its fence on C/f, the key it is writing"
    );
    release_read.add_permits(1);
    tokio::time::timeout(Duration::from_secs(3), write)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), fs.drain(1, 1))
            .await
            .unwrap(),
        0
    );

    {
        let bucket = bucket.lock().unwrap();
        assert_eq!(bucket.keys(), ["C/f"]);
        assert_eq!(bucket.body("C/f"), Some(b"new!".as_slice()));
    }
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// Renames that waited behind `mv A C` with A's old path in their source or
/// target must follow A to C: the source is no longer at A/x, and a target
/// under A/ would bring A back.
#[tokio::test]
async fn renames_waiting_behind_a_directory_rename_follow_it_to_its_new_path() {
    let bucket = ModelBucket::with(&[("A/x", b"x-bytes"), ("D/f", b"f-bytes")]);
    let copy_entered = Arc::new(tokio::sync::Notify::new());
    let release_copy = Arc::new(tokio::sync::Semaphore::new(0));
    let fixture =
        copy_gated_fixture(bucket.clone(), copy_entered.clone(), release_copy.clone()).await;
    let fs = filesystem(fixture.client.clone(), "rename-behind-directory-rename");
    let a = fs
        .intern_child("A/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    let d = fs
        .intern_child("D/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    // Cached listings resolve both sources before their fences are waited on.
    let x = fs.readdir(a, 0, 100).await.unwrap().entries[0].fileid;
    let f = fs.readdir(d, 0, 100).await.unwrap().entries[0].fileid;

    let directory = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(
                ROOT_ID,
                &b"A".as_slice().into(),
                ROOT_ID,
                &b"C".as_slice().into(),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), copy_entered.notified())
        .await
        .unwrap();
    let mut out_of_a = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(a, &b"x".as_slice().into(), d, &b"y".as_slice().into())
                .await
        }
    });
    let mut into_a = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(d, &b"f".as_slice().into(), a, &b"g".as_slice().into())
                .await
        }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut out_of_a)
            .await
            .is_err()
    );
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut into_a)
        .await
        .is_err());
    // One copy for the directory's object, then one per file rename.
    release_copy.add_permits(3);
    let mut results = Vec::new();
    for rename in [directory, out_of_a, into_a] {
        results.push(
            tokio::time::timeout(Duration::from_secs(3), rename)
                .await
                .unwrap()
                .unwrap(),
        );
    }

    assert_eq!(
        bucket.lock().unwrap().keys(),
        ["C/g", "D/y"],
        "both files must have followed A to C"
    );
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(fs.inode(x).unwrap().key, "D/y");
    assert_eq!(fs.inode(f).unwrap().key, "C/g");
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// Unmount refuses new writes before its final drain, and that drain must
/// still publish what was acknowledged: a staged file past the single-PUT
/// limit needs ListParts and UploadPart, which a cancelled request executor
/// refuses outright, leaving the file staged.
#[tokio::test]
async fn a_drain_after_writes_stop_still_publishes_a_multipart_stage() {
    const SIZE: u64 = stage::MULTIPART_THRESHOLD + 1;
    let fixture = serve(|request| async move {
        if request.method == "GET" && request.path.contains("uploadId=resumed") {
            // Five full parts reached the provider before the unmount began;
            // the one-byte tail did not.
            let mut body = String::from("<ListPartsResult><IsTruncated>false</IsTruncated>");
            for number in 1..=5 {
                body.push_str(&format!(
                    "<Part><PartNumber>{number}</PartNumber><ETag>&quot;part-{number}&quot;</ETag><Size>{}</Size></Part>",
                    stage::PART_SIZE
                ));
            }
            body.push_str("</ListPartsResult>");
            return Response::xml(200, &body);
        }
        if request.method == "PUT" && request.path.contains("partNumber=6") {
            return Response::empty(200).header("etag", "\"part-6\"");
        }
        if request.method == "POST" && request.path.contains("uploadId=resumed") {
            return Response::xml(
                200,
                "<CompleteMultipartUploadResult><ETag>&quot;large&quot;</ETag></CompleteMultipartUploadResult>",
            );
        }
        Response::empty(404)
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "drain-after-stop");
    let id = intern(&fs, "large").await;
    fs.setattr(
        id,
        sattr3 {
            size: set_size3::size(SIZE),
            ..sattr3::default()
        },
    )
    .await
    .unwrap();
    let snapshot = fs
        .stage_guard(id)
        .await
        .unwrap()
        .upload_snapshot()
        .await
        .unwrap();
    let mut journal = snapshot.journal().await.unwrap();
    journal.upload_id = Some("resumed".into());
    snapshot.save_journal(&journal).await.unwrap();

    fs.stop_accepting_writes();
    assert!(
        matches!(fs.write(id, 0, b"late").await, Err(nfsstat3::NFS3ERR_IO)),
        "writes stop being accepted"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), fs.drain(1, 1))
            .await
            .unwrap(),
        0,
        "the staged file must be published"
    );
    {
        let requests = fixture.requests.lock().unwrap();
        assert!(requests
            .iter()
            .any(|r| r.method == "PUT" && r.path.contains("partNumber=6")));
        assert!(requests
            .iter()
            .any(|r| r.method == "POST" && r.path.contains("uploadId=resumed")));
    }
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// Retiring a handle whose object changed re-interns its key under `inodes`
/// and then invalidates the parent listing under `dirs`; a directory page
/// takes `dirs` and then `inodes`. Holding `inodes` while waiting for `dirs`
/// deadlocks the two on std locks, blocking runtime workers until the whole
/// mount stops answering.
///
/// A worker blocked on a std lock can also leave the runtime's timers
/// undriven, so everything that must happen while `dirs` is held runs on a
/// plain thread with its own deadline, and `dirs` is always released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retiring_a_changed_handle_never_holds_inodes_while_waiting_for_dirs() {
    const BOUND: Duration = Duration::from_secs(10);
    let fixture = serve(|_| async {
        Response::empty(200)
            .header("content-length", 4)
            .header("etag", "\"new\"")
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "inode-directory-lock-order");
    let old = fs
        .intern_child("note", ROOT_ID, EntryKind::File, 4, 0)
        .unwrap();
    fs.inner.read_identities.lock().await.insert(
        old,
        ReadIdentity {
            etag: "\"old\"".into(),
            version_id: None,
            size: 4,
            observed_at: Instant::now() - DIR_CACHE_TTL,
        },
    );
    let generation = fs.inner.directory_generation.load(Ordering::SeqCst);

    // Holds `dirs` the way a directory page does before it takes `inodes`,
    // and checks `inodes` once the retire is waiting for `dirs`.
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn({
        let fs = fs.clone();
        move || {
            let dirs = fs.inner.dirs.write().unwrap();
            held_tx.send(()).unwrap();
            // `invalidate_dir` bumps the generation just before it waits
            // for `dirs`.
            let deadline = std::time::Instant::now() + BOUND;
            while fs.inner.directory_generation.load(Ordering::SeqCst) == generation
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            let reached = fs.inner.directory_generation.load(Ordering::SeqCst) != generation;
            let inodes_free = fs.inner.inodes.try_write().is_ok();
            drop(dirs);
            (reached, inodes_free)
        }
    });
    held_rx.recv_timeout(BOUND).unwrap();
    let retire = tokio::spawn({
        let fs = fs.clone();
        async move { fs.read_identity(old, "note").await }
    });
    // Blocks this (non-worker) thread for at most the holder's deadline.
    let (reached, inodes_free) = holder.join().unwrap();

    assert!(reached, "the handle was never retired");
    assert!(inodes_free, "`inodes` was held while waiting for `dirs`");
    assert!(matches!(
        tokio::time::timeout(BOUND, retire).await.unwrap().unwrap(),
        Err(nfsstat3::NFS3ERR_STALE)
    ));
}

/// A root whose name `x` is missing until `created` is set — by another
/// client, so nothing on this mount invalidates the directory. Its first
/// listing page is partial and already shows `x`: `z` is held back as the
/// lookahead for the page after it.
async fn externally_created_child_fixture(created: Arc<AtomicBool>) -> crate::test_s3::Fixture {
    serve(move |request| {
        let created = created.clone();
        async move {
            if request.method == "GET" && request.path.contains("list-type") {
                if request.path.contains("prefix=x%2F") {
                    return directory_response(&[], &[], None);
                }
                return directory_response(&["a", "x", "z"], &[], Some("next"));
            }
            if request.method == "HEAD"
                && request.path.starts_with("/photos/x")
                && created.load(Ordering::SeqCst)
            {
                return Response::empty(200)
                    .header("content-length", 1)
                    .header("etag", "\"x\"");
            }
            Response::empty(404)
        }
    })
    .await
}

/// LOOKUP cached `x` as missing while the directory had no listing; `x` was
/// then created elsewhere and a READDIR listed it. That listing was given the
/// generation the miss had been recorded under, so the next LOOKUP answered
/// NOENT for a name the client had just been shown.
#[tokio::test]
async fn a_listing_made_after_a_cached_miss_is_not_contradicted_by_it() {
    let created = Arc::new(AtomicBool::new(false));
    let fixture = externally_created_child_fixture(created.clone()).await;
    let fs = filesystem(fixture.client.clone(), "listing-after-miss");
    assert!(fs.lookup_child(ROOT_ID, "", "x").await.unwrap().is_none());
    created.store(true, Ordering::SeqCst);

    let page = fs.readdir(ROOT_ID, 0, 100).await.unwrap();
    assert_eq!(directory_names(&page), ["a", "x"]);
    assert!(!page.end);
    assert!(
        fs.lookup_child(ROOT_ID, "", "x").await.unwrap().is_some(),
        "the listing that shows `x` is newer than the cached miss"
    );
}

/// The same miss must not answer a LOOKUP that began before the listing
/// existed but waited — here behind a fence on `x` — until after it was
/// made: whatever that LOOKUP checks or records belongs to the listing's
/// generation, not the older one it started with.
#[tokio::test]
async fn a_lookup_that_waited_out_a_new_listing_does_not_answer_from_an_older_miss() {
    let created = Arc::new(AtomicBool::new(false));
    let fixture = externally_created_child_fixture(created.clone()).await;
    let fs = filesystem(fixture.client.clone(), "lookup-across-listing");
    assert!(fs.lookup_child(ROOT_ID, "", "x").await.unwrap().is_none());
    created.store(true, Ordering::SeqCst);

    let held = fs.fence_exact_key("x").await;
    let mut lookup = tokio::spawn({
        let fs = fs.clone();
        async move { fs.lookup_child(ROOT_ID, "", "x").await }
    });
    // The lookup reads its generation, then parks on the fence.
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut lookup)
        .await
        .is_err());
    let page = tokio::time::timeout(Duration::from_secs(3), fs.readdir(ROOT_ID, 0, 100))
        .await
        .expect("READDIR must not wait for the fence on `x`")
        .unwrap();
    assert_eq!(directory_names(&page), ["a", "x"]);
    drop(held);
    let found = tokio::time::timeout(Duration::from_secs(3), lookup)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        found.is_some(),
        "a listing that shows `x` outranks the older miss"
    );
}

/// Every rename keeps a journal on disk until it finishes. Health must not
/// report that journal as an interrupted change while the rename that owns
/// it is still running, or every rename flips the mount to Degraded; a
/// journal no live operation owns must still be reported.
#[tokio::test]
async fn health_reports_interrupted_renames_but_not_running_ones() {
    let bucket = ModelBucket::with(&[("a", b"a-bytes")]);
    let copy_entered = Arc::new(tokio::sync::Notify::new());
    let release_copy = Arc::new(tokio::sync::Semaphore::new(0));
    let fixture =
        copy_gated_fixture(bucket.clone(), copy_entered.clone(), release_copy.clone()).await;
    let fs = filesystem(fixture.client.clone(), "rename-health");
    let rename = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(
                ROOT_ID,
                &b"a".as_slice().into(),
                ROOT_ID,
                &b"b".as_slice().into(),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), copy_entered.notified())
        .await
        .unwrap();
    let running = tokio::time::timeout(Duration::from_secs(3), fs.health_snapshot())
        .await
        .unwrap();
    release_copy.add_permits(1);
    tokio::time::timeout(Duration::from_secs(3), rename)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(running.pending_uploads, 1, "the running rename is pending");
    assert_eq!(
        running.last_error, None,
        "a running rename is not interrupted"
    );

    stage::write_json_atomic(
        &fs.rename_journal_path("old", "new"),
        &serde_json::json!({"from": "old", "to": "new", "token": "left", "objects": []}),
    )
    .await
    .unwrap();
    let interrupted = tokio::time::timeout(Duration::from_secs(3), fs.health_snapshot())
        .await
        .unwrap();
    assert_eq!(
        interrupted.last_error.as_deref(),
        Some("Interrupted file changes are retained for recovery")
    );
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// A directory rename looks for the stages under its prefix. A stage
/// elsewhere can stay locked for a whole download while it is primed, and
/// the rename must not wait for it.
#[tokio::test]
async fn finding_the_stages_under_a_prefix_skips_busy_stages_elsewhere() {
    let fixture = serve(|_| async { Response::empty(404) }).await;
    let fs = filesystem(fixture.client.clone(), "stages-under-prefix");
    let a = fs
        .intern_child("A/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    let b = fs
        .intern_child("B/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    let inside = fs.intern_child("A/x", a, EntryKind::File, 0, 0).unwrap();
    let outside = fs.intern_child("B/y", b, EntryKind::File, 0, 0).unwrap();
    drop(
        fs.reset_stage(inside, &fs.inode(inside).unwrap())
            .await
            .unwrap(),
    );
    let busy = fs
        .reset_stage(outside, &fs.inode(outside).unwrap())
        .await
        .unwrap();

    let under = tokio::time::timeout(Duration::from_secs(1), fs.stages_under("A/"))
        .await
        .expect("the busy stage under B/ must not be waited for");
    assert_eq!(under, [inside]);
    drop(busy);
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// With no listing cached, REMOVE and RENAME find their source by an exact
/// lookup that itself waits behind `mv A C` and then looks under A/. A miss
/// there says nothing about the directory's new path: both must follow A to
/// C, as they did when 0.3.5 serialised them with the rename.
#[tokio::test]
async fn a_remove_and_a_rename_resolved_during_a_directory_rename_follow_it() {
    let bucket = ModelBucket::with(&[("A/x", b"x"), ("A/z", b"z")]);
    let copy_entered = Arc::new(tokio::sync::Notify::new());
    let release_copy = Arc::new(tokio::sync::Semaphore::new(0));
    let fixture =
        copy_gated_fixture(bucket.clone(), copy_entered.clone(), release_copy.clone()).await;
    let fs = filesystem(fixture.client.clone(), "resolve-during-directory-rename");
    let a = fs
        .intern_child("A/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    let d = fs
        .intern_child("D/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();

    let directory = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(
                ROOT_ID,
                &b"A".as_slice().into(),
                ROOT_ID,
                &b"C".as_slice().into(),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), copy_entered.notified())
        .await
        .unwrap();
    let mut removal = tokio::spawn({
        let fs = fs.clone();
        async move { fs.remove(a, &b"x".as_slice().into()).await }
    });
    let mut moved = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(a, &b"z".as_slice().into(), d, &b"w".as_slice().into())
                .await
        }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut removal)
            .await
            .is_err()
    );
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut moved)
        .await
        .is_err());
    // Two copies for the directory's objects, then one for the file rename.
    release_copy.add_permits(3);
    let mut results = Vec::new();
    for task in [directory, removal, moved] {
        results.push(
            tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap(),
        );
    }

    assert_eq!(
        bucket.lock().unwrap().keys(),
        ["D/w"],
        "C/x must be removed and C/z moved"
    );
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// LOOKUP with no listing cached probes the exact name under a shared fence,
/// so behind `mv A C` it waits — and must then look in C/, where the file
/// now is, rather than answer NOENT from A/.
#[tokio::test]
async fn a_lookup_during_a_directory_rename_finds_the_file_at_its_new_path() {
    let bucket = ModelBucket::with(&[("A/x", b"x")]);
    let copy_entered = Arc::new(tokio::sync::Notify::new());
    let release_copy = Arc::new(tokio::sync::Semaphore::new(0));
    let fixture =
        copy_gated_fixture(bucket.clone(), copy_entered.clone(), release_copy.clone()).await;
    let fs = filesystem(fixture.client.clone(), "lookup-during-directory-rename");
    let a = fs
        .intern_child("A/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();

    let directory = tokio::spawn({
        let fs = fs.clone();
        async move {
            fs.rename(
                ROOT_ID,
                &b"A".as_slice().into(),
                ROOT_ID,
                &b"C".as_slice().into(),
            )
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), copy_entered.notified())
        .await
        .unwrap();
    let mut lookup = tokio::spawn({
        let fs = fs.clone();
        async move { fs.lookup(a, &b"x".as_slice().into()).await }
    });
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut lookup)
        .await
        .is_err());
    release_copy.add_permits(1);
    tokio::time::timeout(Duration::from_secs(3), directory)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let found = tokio::time::timeout(Duration::from_secs(3), lookup)
        .await
        .unwrap()
        .unwrap();

    let id = found.expect("x moved with its directory; it did not disappear");
    assert_eq!(fs.inode(id).unwrap().key, "C/x");
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// A root listed over pages whose second page reaches `x` only once
/// `created` is set, as the last name (the lookahead) when `x_last`.
async fn later_page_child_fixture(
    created: Arc<AtomicBool>,
    x_last: bool,
) -> crate::test_s3::Fixture {
    serve(move |request| {
        let created = created.clone();
        async move {
            if request.method == "GET" && request.path.contains("list-type") {
                if request.path.contains("prefix=x%2F") {
                    return directory_response(&[], &[], None);
                }
                if request.path.contains("continuation-token=p2") {
                    let page: &[&str] = match (created.load(Ordering::SeqCst), x_last) {
                        (true, true) => &["c", "x"],
                        (true, false) => &["c", "x", "z"],
                        (false, _) => &["c", "z"],
                    };
                    return directory_response(page, &[], Some("p3"));
                }
                return directory_response(&["a", "b"], &[], Some("p2"));
            }
            if request.method == "HEAD"
                && request.path.starts_with("/photos/x")
                && created.load(Ordering::SeqCst)
            {
                return Response::empty(200)
                    .header("content-length", 1)
                    .header("etag", "\"x\"");
            }
            Response::empty(404)
        }
    })
    .await
}

/// A listing's generation is fixed before its pages arrive. A LOOKUP that
/// probed `x` while the listing had not reached it recorded its miss under
/// that generation; once `x` is created and a later page of the same listing
/// shows it, that older miss must not answer for it.
#[tokio::test]
async fn a_miss_probed_before_a_later_page_does_not_hide_the_name_it_shows() {
    let created = Arc::new(AtomicBool::new(false));
    let fixture = later_page_child_fixture(created.clone(), false).await;
    let fs = filesystem(fixture.client.clone(), "miss-before-later-page");

    // The lookup starts with no listing and parks on the fence on `x`.
    let held = fs.fence_exact_key("x").await;
    let mut parked = tokio::spawn({
        let fs = fs.clone();
        async move { fs.lookup_child(ROOT_ID, "", "x").await }
    });
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut parked)
        .await
        .is_err());
    let first = tokio::time::timeout(Duration::from_secs(3), fs.readdir(ROOT_ID, 0, 100))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(directory_names(&first), ["a"]);
    drop(held);
    // It probes under the listing's generation; `x` does not exist yet.
    let missed = tokio::time::timeout(Duration::from_secs(3), parked)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(missed.is_none());

    created.store(true, Ordering::SeqCst);
    let second = tokio::time::timeout(
        Duration::from_secs(3),
        fs.readdir(ROOT_ID, first.entries[0].fileid, 100),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(directory_names(&second), ["b", "c", "x"]);
    assert!(!second.end);
    let found = tokio::time::timeout(Duration::from_secs(3), fs.lookup_child(ROOT_ID, "", "x"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        found.is_some(),
        "the page that shows `x` is newer than the miss"
    );
}

/// The same holds while `x` is still the held-back last name of the page
/// that returned it: a lookup that began before the listing and resumes
/// now must not answer from the older miss either.
#[tokio::test]
async fn a_miss_probed_before_a_later_page_does_not_hide_a_held_back_name() {
    let created = Arc::new(AtomicBool::new(false));
    let fixture = later_page_child_fixture(created.clone(), true).await;
    let fs = filesystem(fixture.client.clone(), "miss-before-held-back-name");
    let before_listing = fs.inner.directory_generation.load(Ordering::SeqCst);

    let first = tokio::time::timeout(Duration::from_secs(3), fs.readdir(ROOT_ID, 0, 100))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(directory_names(&first), ["a"]);
    // A lookup that read its generation before the listing existed, resumed
    // while the listing had not reached `x`: `x` does not exist yet.
    let missed = tokio::time::timeout(
        Duration::from_secs(3),
        fs.lookup_exact_child(ROOT_ID, "", "x", before_listing, true, true),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(missed.is_none());

    created.store(true, Ordering::SeqCst);
    let second = tokio::time::timeout(
        Duration::from_secs(3),
        fs.readdir(ROOT_ID, first.entries[0].fileid, 100),
    )
    .await
    .unwrap()
    .unwrap();
    // `x` came back last, so the listing holds it until the next page.
    assert_eq!(directory_names(&second), ["b", "c"]);
    let found = tokio::time::timeout(
        Duration::from_secs(3),
        fs.lookup_exact_child(ROOT_ID, "", "x", before_listing, true, true),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        found.is_some(),
        "the page that returned `x` is newer than the miss"
    );
}

/// A lookup that built its directory key before `mv A C` finished probes
/// A/x after the rename and misses; its retry under C/ reads the same
/// generation, and must not be answered by a miss recorded for the old path.
#[tokio::test]
async fn a_miss_recorded_for_a_directorys_old_path_never_answers_for_its_new_one() {
    let fixture = serve(|request| async move {
        if request.method == "GET" && request.path.contains("list-type") {
            return directory_response(&[], &[], None);
        }
        if request.method == "HEAD" && request.path.starts_with("/photos/C/x") {
            return Response::empty(200)
                .header("content-length", 1)
                .header("etag", "\"x\"");
        }
        Response::empty(404)
    })
    .await;
    let fs = filesystem(fixture.client.clone(), "old-path-miss");
    let a = fs
        .intern_child("C/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    let stale = tokio::time::timeout(Duration::from_secs(3), fs.lookup_child(a, "A/", "x"))
        .await
        .unwrap()
        .unwrap();
    assert!(stale.is_none());
    let found = tokio::time::timeout(Duration::from_secs(3), fs.lookup_child(a, "C/", "x"))
        .await
        .unwrap()
        .unwrap();
    let (_, inode) = found.expect("the miss was recorded for A/x, not C/x");
    assert_eq!(inode.key, "C/x");
}

/// Finding the stages under a prefix skips those whose inode lies outside
/// it, relying on a stage's key matching its inode's. Should the two ever
/// disagree, a stage keyed under the prefix must still be found when it can
/// be checked without waiting: missed by a directory rename, it would
/// later publish under the old path.
#[tokio::test]
async fn a_stage_keyed_under_the_prefix_is_found_even_if_its_inode_is_not() {
    let fixture = serve(|_| async { Response::empty(404) }).await;
    let fs = filesystem(fixture.client.clone(), "stage-key-guard");
    let b = fs
        .intern_child("B/", ROOT_ID, EntryKind::Dir, DIR_SIZE, 0)
        .unwrap();
    let id = fs.intern_child("B/y", b, EntryKind::File, 0, 0).unwrap();
    let mut stage = fs.reset_stage(id, &fs.inode(id).unwrap()).await.unwrap();
    stage.key = "A/y".into();
    drop(stage);

    let under = tokio::time::timeout(Duration::from_secs(1), fs.stages_under("A/"))
        .await
        .unwrap();
    assert_eq!(under, [id]);
    let _ = tokio::fs::remove_dir_all(fs.staging_root()).await;
}

/// A fixture over `bucket` with nothing held back: every request is applied
/// the moment it arrives.
async fn model_fixture(bucket: Arc<std::sync::Mutex<ModelBucket>>) -> crate::test_s3::Fixture {
    serve(move |request| {
        let bucket = bucket.clone();
        async move { bucket.lock().unwrap().respond(&request) }
    })
    .await
}

/// `note`, which the bucket holds, with content staged on top of it: written
/// and uploaded, then written again. Returns its id and its stage's data
/// path.
async fn staged_over_uploaded(
    fs: &S3NfsFs,
    bucket: &Arc<std::sync::Mutex<ModelBucket>>,
) -> (fileid3, PathBuf) {
    let id = fs
        .intern_child("note", ROOT_ID, EntryKind::File, 3, 0)
        .unwrap();
    fs.inner.dirs.write().unwrap().insert(
        ROOT_ID,
        DirListing::complete(Arc::new(vec![DirChild {
            fileid: id,
            name: "note".into(),
        }])),
    );
    fs.write(id, 0, b"uploaded").await.unwrap();
    assert_eq!(fs.drain(1, 1).await, 0);
    assert_eq!(
        bucket.lock().unwrap().body("note"),
        Some(b"uploaded".as_slice())
    );
    fs.write(id, 0, b"staged, newer").await.unwrap();
    let path = fs.stage_guard(id).await.unwrap().path().to_path_buf();
    (id, path)
}

/// Uploads of a staged file to `key` so far: PUTs without the metadata that
/// marks a namespace operation's empty object.
fn stage_uploads_of(fixture: &crate::test_s3::Fixture, key: &str) -> usize {
    let path = format!("/photos/{key}");
    fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|request| {
            request.method == "PUT"
                && request.path.split('?').next() == Some(path.as_str())
                && !request
                    .headers
                    .contains_key("x-amz-meta-r2-namespace-operation")
        })
        .count()
}

/// The mount as the next start rebuilds it from the same staging folder:
/// the in-memory WAL state goes as a restart drops it, then recovery runs.
async fn restarted(fs: S3NfsFs, client: Client, wal: &Path) -> S3NfsFs {
    let root = fs.staging_root().to_path_buf();
    let config = fs.inner.transfer_config.get().unwrap().clone();
    drop(fs);
    stage_wal::forget_append_state(wal).await;
    let restored = S3NfsFs::new(client, "photos".into(), false, root);
    restored.configure_transfer(config);
    restored.restore_stages().await.unwrap();
    restored
}

/// What must hold after a REMOVE or a truncating CREATE whose namespace
/// operation went through but whose discard could not be recorded: the
/// staged content is retained whole, nothing publishes it, and once the
/// disk has room again the next start settles it without bringing the file
/// back.
async fn assert_retained_until_recovery_settles(
    fs: S3NfsFs,
    fixture: &crate::test_s3::Fixture,
    bucket: &Arc<std::sync::Mutex<ModelBucket>>,
    id: fileid3,
    wal: &Path,
    remote: Option<&[u8]>,
) {
    assert_eq!(bucket.lock().unwrap().body("note"), remote);
    assert_eq!(fs.read(id, 0, 64).await.unwrap().0, b"staged, newer");
    let journal = fs.namespace_journal_path("note");
    assert!(
        journal.exists(),
        "the intent journal must outlive the failure"
    );
    // Two things are pending: the retained stage and the intent covering it.
    let health = fs.health_snapshot().await;
    assert_eq!(health.pending_uploads, 2);
    assert_eq!(
        health.last_error.as_deref(),
        Some("Interrupted file changes are retained for recovery")
    );
    assert_eq!(fs.drain(1, 1).await, 2);
    assert_eq!(stage_uploads_of(fixture, "note"), 1);
    let root = fs.staging_root().to_path_buf();

    // A restart while the disk is still full: the intent replays, its
    // discard fails once more, and the file stays retained and unpublished.
    let restored = restarted(fs, fixture.client.clone(), wal).await;
    assert!(journal.exists());
    assert!(restored.health_snapshot().await.last_error.is_some());
    assert_eq!(restored.drain(1, 1).await, 2);
    assert_eq!(stage_uploads_of(fixture, "note"), 1);
    assert_eq!(bucket.lock().unwrap().body("note"), remote);

    // Room again: the discard goes through and nothing is left to restore.
    let restored = restarted(restored, fixture.client.clone(), wal).await;
    assert!(!journal.exists());
    assert_eq!(restored.pending_upload_count().await, 0);
    assert!(
        stage::recovery_entries(&root)
            .await
            .unwrap()
            .iter()
            .all(|entry| entry.key != "note"),
        "the deleted content came back as a stage"
    );
    assert_eq!(restored.drain(1, 1).await, 0);
    assert_eq!(stage_uploads_of(fixture, "note"), 1);
    assert_eq!(bucket.lock().unwrap().body("note"), remote);
    drop(restored);
    let _ = tokio::fs::remove_dir_all(root).await;
}

/// REMOVE of a file the bucket holds deletes the object and then discards
/// the stage. The client may be told the file is gone only once that
/// discard is durable: acknowledged with the record unwritten and the data
/// file still there, the deleted content would be restored at the next
/// start.
#[tokio::test]
async fn a_remove_whose_discard_cannot_be_recorded_is_refused_and_never_resurrects_the_file() {
    let bucket = ModelBucket::with(&[("note", b"old")]);
    let fixture = model_fixture(bucket.clone()).await;
    let fs = filesystem(fixture.client.clone(), "remove-discard-not-durable");
    let (id, data) = staged_over_uploaded(&fs, &bucket).await;
    let wal = stage_wal::wal_path(&data);
    // A full disk: no discard record can be written — not by the durable
    // attempt, not by a best-effort retry — and the data file the WAL
    // replays into cannot be unlinked either.
    stage::fail_next_discards(&data, 2);
    stage::fail_removal_of(&data);

    let removed = fs.remove(ROOT_ID, &b"note".as_slice().into()).await;
    assert!(
        matches!(removed, Err(nfsstat3::NFS3ERR_IO)),
        "a REMOVE whose discard could not be recorded was acknowledged: {removed:?}"
    );
    assert_retained_until_recovery_settles(fs, &fixture, &bucket, id, &wal, None).await;
}

/// A truncating CREATE over a file the bucket holds replaces the object
/// with an empty one and then discards the stage, under the same rule as
/// REMOVE: the old content is reported gone only once the discard is
/// durable.
#[tokio::test]
async fn a_truncating_create_whose_discard_cannot_be_recorded_is_refused_and_never_resurrects_the_file(
) {
    let bucket = ModelBucket::with(&[("note", b"old")]);
    let fixture = model_fixture(bucket.clone()).await;
    let fs = filesystem(fixture.client.clone(), "truncate-discard-not-durable");
    let (id, data) = staged_over_uploaded(&fs, &bucket).await;
    let wal = stage_wal::wal_path(&data);
    stage::fail_next_discards(&data, 2);
    stage::fail_removal_of(&data);

    let created = fs
        .create(
            ROOT_ID,
            &b"note".as_slice().into(),
            sattr3 {
                size: set_size3::size(0),
                ..sattr3::default()
            },
        )
        .await;
    assert!(
        matches!(created, Err(nfsstat3::NFS3ERR_IO)),
        "a truncating CREATE whose discard could not be recorded was acknowledged: {created:?}"
    );
    assert_retained_until_recovery_settles(fs, &fixture, &bucket, id, &wal, Some(b"")).await;
}

/// Takes its local files away with it.
struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A mount of the bucket `photos`.
struct Mounted {
    fs: S3NfsFs,
    client: Client,
    config: crate::move_transfer::config::MoveConfig,
    folder: Folder,
}
impl std::ops::Deref for Mounted {
    type Target = S3NfsFs;
    fn deref(&self) -> &S3NfsFs {
        &self.fs
    }
}
impl Mounted {
    async fn new(
        label: &str,
        store: &TestStore,
        config: crate::move_transfer::config::MoveConfig,
        files: &[(&str, &str)],
    ) -> Self {
        for (name, body) in files {
            store.put(&format!("/photos/{name}"), body);
        }
        let client = store.fixture.client.clone();
        let folder = Folder(filesystem(client.clone(), label).staging_root().into());
        tokio::fs::create_dir_all(&folder.0).await.unwrap();
        Self::start(client, config, folder).await
    }

    async fn start(
        client: Client,
        config: crate::move_transfer::config::MoveConfig,
        folder: Folder,
    ) -> Self {
        let fs = S3NfsFs::new(client.clone(), "photos".into(), false, folder.0.clone());
        fs.configure_transfer(config.clone());
        fs.restore_stages().await.unwrap();
        Self {
            fs,
            client,
            config,
            folder,
        }
    }

    /// The mount after the app was killed and started again.
    async fn restarted(self) -> Self {
        drop(self.fs);
        Self::start(self.client, self.config, self.folder).await
    }

    async fn id(&self, name: &str) -> fileid3 {
        self.id_in(ROOT_ID, name).await
    }

    async fn id_in(&self, folder: fileid3, name: &str) -> fileid3 {
        self.lookup(folder, &name.as_bytes().into()).await.unwrap()
    }

    /// What the start of the mount could not finish.
    fn recovery_messages(&self) -> Vec<String> {
        let errors = self.inner.recovery_errors.lock().unwrap();
        errors.values().cloned().collect()
    }

    async fn text(&self, name: &str) -> String {
        let id = self.id(name).await;
        String::from_utf8(self.read(id, 0, 100).await.unwrap().0).unwrap()
    }
}

/// A mount of a store that behaves like MinIO: it checks the conditions of a
/// write, but not those of a DELETE or a CopyObject.
async fn minio_mount(label: &str, files: &[(&str, &str)], versioned: bool) -> (TestStore, Mounted) {
    let store = TestStore::start(Rules {
        overwriting_copies: true,
        versioned,
        ..Rules::default()
    })
    .await;
    let config = store.config("photos", "fixture");
    let fs = Mounted::new(label, &store, config, files).await;
    (store, fs)
}

/// A mount of a store that behaves like R2: a copy checks its target by headers
/// of its own, and a DELETE checks nothing.
async fn r2_mount(label: &str, files: &[(&str, &str)]) -> (TestStore, Mounted) {
    let store = TestStore::start(Rules {
        r2_copies: true,
        ..Rules::default()
    })
    .await;
    let config = crate::move_transfer::config::MoveConfig::R2(crate::r2::R2Config {
        account_id: label.into(),
        bucket: "photos".into(),
        access_key_id: "fixture".into(),
        secret_access_key: "fixture-secret".into(),
    });
    use crate::providers::conditional::{assume, Condition::*};
    let scope = config.capability_scope().unwrap();
    for (condition, checked) in [(PutCreate, true), (PutMatch, true), (DeleteMatch, false)] {
        assume("photos", &scope, condition, checked);
    }
    let fs = Mounted::new(label, &store, config, files).await;
    (store, fs)
}

async fn rename_in_root(fs: &S3NfsFs, from: &str, to: &str) -> Result<(), nfsstat3> {
    let (from, to) = (from.as_bytes().into(), to.as_bytes().into());
    fs.rename(ROOT_ID, &from, ROOT_ID, &to).await
}

#[tokio::test]
async fn files_can_be_renamed_and_deleted_on_storage_like_minio() {
    let files = [
        ("a", "a-bytes"),
        ("b", "b-bytes"),
        ("empty", ""),
        ("note", "old"),
        ("note.tmp", "saved"),
    ];
    for versioned in [false, true] {
        let (store, fs) = minio_mount("minio", &files, versioned).await;
        fs.remove(ROOT_ID, &b"a".as_slice().into()).await.unwrap();
        rename_in_root(&fs, "b", "moved").await.unwrap();
        rename_in_root(&fs, "empty", "moved-empty").await.unwrap();
        // How most programs save a file.
        rename_in_root(&fs, "note.tmp", "note").await.unwrap();

        for (name, _) in files.iter().filter(|(name, _)| *name != "note") {
            assert_eq!(store.body(&format!("/photos/{name}")), None, "{name}");
        }
        for (name, body) in [("moved", "b-bytes"), ("moved-empty", ""), ("note", "saved")] {
            let path = format!("/photos/{name}");
            assert_eq!(store.body(&path).as_deref(), Some(body), "{name}");
            let expires = (
                "expires".to_string(),
                "Thu, 01 Jan 2099 00:00:00 GMT".to_string(),
            );
            assert!(store.get(&path).unwrap().headers.contains(&expires));
        }
        assert_eq!(store.open_uploads(), 0);
    }
}

#[tokio::test]
async fn what_another_client_writes_meanwhile_survives_on_storage_like_minio() {
    let files = [
        ("a", "a-bytes"),
        ("b", "b-bytes"),
        ("c", "c-bytes"),
        ("d", "d-bytes"),
        ("e", "e-bytes"),
    ];
    let (store, fs) = minio_mount("minio-race", &files, false).await;
    store.before_requests(|request, objects| {
        let path = request.path.split('?').next().unwrap();
        let written = match request.method.as_str() {
            // While the mount finds out what the storage checks.
            "DELETE" if path.contains("/.r2-operation-checks/") => "/photos/a",
            // Right before the copy of `b` is published.
            "POST" if path == "/photos/taken" && request.path.contains("uploadId=") => path,
            // After the copy of `c`, while the mount looks at it once more.
            "HEAD" if path == "/photos/moved" && objects.contains_key(path) => "/photos/c",
            // The same, but the copy itself is replaced or deleted.
            "HEAD" if path == "/photos/replaced" && objects.contains_key(path) => path,
            "HEAD" if path == "/photos/gone" => {
                objects.remove(path);
                return;
            }
            _ => return,
        };
        let mut object = objects["/photos/b"].clone();
        object.body = b"newer".to_vec();
        objects.insert(written.to_string(), object);
    });

    let removed = fs.remove(ROOT_ID, &b"a".as_slice().into()).await;
    assert!(matches!(removed, Err(nfsstat3::NFS3ERR_IO)), "{removed:?}");
    rename_in_root(&fs, "b", "taken").await.unwrap_err();
    rename_in_root(&fs, "c", "moved").await.unwrap_err();
    rename_in_root(&fs, "d", "replaced").await.unwrap_err();
    rename_in_root(&fs, "e", "gone").await.unwrap_err();
    for (name, body) in [
        ("a", "newer"),
        ("b", "b-bytes"),
        ("taken", "newer"),
        ("c", "newer"),
        ("moved", "c-bytes"),
        ("d", "d-bytes"),
        ("replaced", "newer"),
        ("e", "e-bytes"),
    ] {
        let stored = store.body(&format!("/photos/{name}"));
        assert_eq!(stored.as_deref(), Some(body), "{name}");
    }
}

/// Overwrites the start of a file in the mount and uploads the change.
async fn edit(fs: &Mounted, name: &str, text: &str) {
    let id = fs.id(name).await;
    fs.write(id, 0, text.as_bytes()).await.unwrap();
    assert_eq!(fs.drain(1, 1).await, 0, "the change was not uploaded");
}

#[tokio::test]
async fn a_local_copy_that_outlives_a_rename_can_still_be_uploaded() {
    let (store, fs) = minio_mount("outlived", &[("note", "old")], false).await;
    let id = fs
        .lookup(ROOT_ID, &b"note".as_slice().into())
        .await
        .unwrap();
    fs.write(id, 0, b"1").await.unwrap();
    // Uploaded, but still being read when the local copy should have gone.
    store.put("/photos/note", "1ld");
    let head = fs.object_head("note").await.unwrap().unwrap();
    {
        let mut stage = fs.stage_guard(id).await.unwrap();
        stage.dirty = false;
        stage.publication_guard = Some(stage::PublicationGuard::Match {
            etag: head.e_tag().unwrap().into(),
        });
    }
    rename_in_root(&fs, "note", "moved").await.unwrap();
    edit(&fs, "moved", "22").await;
    assert_eq!(store.body("/photos/moved").as_deref(), Some("22d"));
}

fn refused_deletes(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
    let probe = request.path.contains("/.r2-operation-checks/");
    (request.method == "DELETE" && !probe).then_some((403, "AccessDenied"))
}

/// These were certainly not carried out, but may work later.
fn conflicting_deletes(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
    refused_deletes(request).map(|_| (409, "OperationAborted"))
}

#[tokio::test]
async fn a_refused_delete_leaves_the_file_usable() {
    for (conflict, failure) in [
        (false, refused_deletes as fn(&_) -> _),
        (true, conflicting_deletes),
    ] {
        let (store, fs) = minio_mount("refused-delete", &[("a", "a-bytes")], false).await;
        let name = b"a".as_slice().into();
        store.fail(Some(failure));
        let refused = fs.remove(ROOT_ID, &name).await.unwrap_err();
        assert_eq!(matches!(refused, nfsstat3::NFS3ERR_ACCES), !conflict);
        assert!(!fs.namespace_journal_path("a").exists());

        edit(&fs, "a", "A").await;
        assert_eq!(store.body("/photos/a").as_deref(), Some("A-bytes"));
        store.fail(None);
        fs.remove(ROOT_ID, &name).await.unwrap();
        assert_eq!(store.body("/photos/a"), None);
    }
}

#[tokio::test]
async fn a_rename_that_loses_its_target_to_another_client_leaves_both_names_usable() {
    let files = [("a", "a-bytes"), ("b", "b-bytes")];
    let (store, fs) = minio_mount("lost-target", &files, false).await;
    store.before_requests(|request, objects| {
        let published = request.method == "POST" && request.path.contains("uploadId=");
        if published && request.path.starts_with("/photos/taken?") {
            objects.insert("/photos/taken".into(), objects["/photos/b"].clone());
        }
    });
    rename_in_root(&fs, "a", "taken").await.unwrap_err();
    assert!(!fs.rename_journal_path("a", "taken").exists());
    assert_eq!(store.open_uploads(), 0);

    edit(&fs, "a", "A").await;
    edit(&fs, "taken", "B").await;
    rename_in_root(&fs, "a", "free").await.unwrap();
    for (name, body) in [("free", "A-bytes"), ("taken", "B-bytes")] {
        let stored = store.body(&format!("/photos/{name}"));
        assert_eq!(stored.as_deref(), Some(body), "{name}");
    }
}

#[tokio::test]
async fn a_rename_whose_source_may_not_be_deleted_ends_as_a_copy() {
    let files = [("a", "a-bytes"), ("b", "b-bytes")];
    let (store, fs) = minio_mount("kept-source", &files, false).await;
    let a = fs.id("a").await;
    // `b` has a change that is not uploaded yet, which the rename makes obsolete.
    let b = fs.lookup(ROOT_ID, &b"b".as_slice().into()).await.unwrap();
    fs.write(b, 0, b"B").await.unwrap();
    store.fail(Some(refused_deletes));
    let refused = rename_in_root(&fs, "a", "b").await;
    assert!(
        matches!(refused, Err(nfsstat3::NFS3ERR_ACCES)),
        "{refused:?}"
    );
    assert!(!fs.rename_journal_path("a", "b").exists());
    assert_eq!(store.body("/photos/b").as_deref(), Some("a-bytes"));

    let b = fs.lookup(ROOT_ID, &b"b".as_slice().into()).await.unwrap();
    assert_eq!(fs.read(b, 0, 100).await.unwrap().0, b"a-bytes");
    // A program that has `a` open goes on with that.
    fs.write(a, 0, b"1").await.unwrap();
    edit(&fs, "b", "2").await;
    assert_eq!(store.body("/photos/a").as_deref(), Some("1-bytes"));
    assert_eq!(store.body("/photos/b").as_deref(), Some("2-bytes"));
}

fn unpublished_copies(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
    (request.method == "POST" && request.path.starts_with("/photos/b?uploadId"))
        .then_some((503, "ServiceUnavailable"))
}

#[tokio::test]
async fn a_recovery_that_the_storage_refuses_blocks_no_names() {
    for taken in [true, false] {
        let files = [("a", "a-bytes"), ("b", "old")];
        let (store, fs) = minio_mount("refused-recovery", &files, false).await;
        store.fail(Some(unpublished_copies));
        rename_in_root(&fs, "a", "b").await.unwrap_err();
        assert!(fs.rename_journal_path("a", "b").exists());

        store.fail((!taken).then_some(refused_deletes));
        if taken {
            store.put("/photos/b", "theirs");
        }
        fs.resume_namespace_operations().await.unwrap();
        let health = fs.health_snapshot().await;
        assert_eq!(health.pending_uploads, 0);
        let error = health.last_error.unwrap();
        assert_eq!(error.contains("could be deleted"), !taken, "{error}");
        store.fail(None);
        edit(&fs, "a", "1").await;
        edit(&fs, "b", "2").await;
        assert_eq!(store.body("/photos/a").as_deref(), Some("1-bytes"));
        let b = if taken { "2heirs" } else { "2-bytes" };
        assert_eq!(store.body("/photos/b").as_deref(), Some(b));
    }
}

#[tokio::test]
async fn an_interrupted_rename_gives_way_to_another_client() {
    for step in ["uploads", "uploadId"] {
        let files = [("a", "a-bytes"), ("b", "b-bytes")];
        let (store, fs) = minio_mount("interrupted", &files, false).await;
        store.fail(Some(if step == "uploads" {
            |request| {
                (request.method == "POST" && request.path.starts_with("/photos/b?uploads"))
                    .then_some((503, "ServiceUnavailable"))
            }
        } else {
            unpublished_copies
        }));
        rename_in_root(&fs, "a", "b").await.unwrap_err();
        assert!(fs.rename_journal_path("a", "b").exists(), "{step}");

        store.fail(None);
        store.put("/photos/b", "theirs");
        rename_in_root(&fs, "a", "b").await.unwrap_err();
        assert!(!fs.rename_journal_path("a", "b").exists(), "{step}");
        assert_eq!(store.open_uploads(), 0, "{step}");
        edit(&fs, "a", "A").await;
        edit(&fs, "b", "T").await;
        assert_eq!(store.body("/photos/a").as_deref(), Some("A-bytes"));
        assert_eq!(store.body("/photos/b").as_deref(), Some("Theirs"));
    }
}

/// A mount whose only entry is the folder `from` with this many files.
async fn folder_mount(label: &str, files: usize) -> (TestStore, Mounted) {
    let (store, fs) = minio_mount(label, &[], false).await;
    store.put("/photos/from/", "");
    for number in 0..files {
        store.put(&format!("/photos/from/{number:02}"), &number.to_string());
    }
    fs.invalidate_all_dirs();
    (store, fs)
}

fn folder_contents(store: &TestStore, folder: &str) -> Vec<Option<String>> {
    let file = |number| store.body(&format!("/photos/{folder}/{number:02}"));
    std::iter::once(store.body(&format!("/photos/{folder}/")))
        .chain((0..20).map(file))
        .collect()
}

fn folder_of_twenty() -> Vec<Option<String>> {
    std::iter::once(Some(String::new()))
        .chain((0..20).map(|number| Some(number.to_string())))
        .collect()
}

#[tokio::test]
async fn the_journal_of_a_folder_is_ahead_of_every_step_but_rarely_written() {
    let (store, fs) = folder_mount("folder-journal", 20).await;
    let path = fs.rename_journal_path("from/", "to/");
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    store.before_requests({
        let seen = seen.clone();
        move |request, _| {
            let phase = match request.method.as_str() {
                "POST" if request.path.starts_with("/photos/to/") => "copying",
                "DELETE" if request.path.starts_with("/photos/from/") => "deleting",
                _ => return,
            };
            let saved = std::fs::read_to_string(&path).unwrap();
            let journal: RenameJournal = serde_json::from_str(&saved).unwrap();
            assert_eq!(journal.objects.len(), 21);
            let key = request.path.split('?').next().unwrap().to_string();
            let object = journal
                .objects
                .iter()
                .find(|object| {
                    [&object.from, &object.to]
                        .iter()
                        .any(|k| key == format!("/photos/{k}"))
                })
                .unwrap();
            assert_eq!(object.phase, phase, "{key}");
            assert_eq!(object.destination_etag.is_some(), phase == "deleting");
            let mut seen = seen.lock().unwrap();
            if seen.last() != Some(&saved) {
                seen.push(saved);
            }
        }
    });
    let started = Instant::now();
    rename_in_root(&fs, "from", "to").await.unwrap();
    let seconds = started.elapsed().as_secs() as usize;
    assert_eq!(folder_contents(&store, "to"), folder_of_twenty());
    assert_eq!(folder_contents(&store, "from"), vec![None; 21]);
    // One before the copies, one before the deletes, and one a second.
    let versions = seen.lock().unwrap().len();
    assert!(
        (2..=2 + seconds).contains(&versions),
        "{versions} versions in {seconds} s"
    );
}

#[tokio::test]
async fn an_interrupted_folder_rename_can_be_repeated_to_its_end() {
    fn seventh_copy(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        (request.method == "POST" && request.path.starts_with("/photos/to/07?"))
            .then_some((503, "ServiceUnavailable"))
    }
    fn seventh_delete(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        (request.method == "DELETE" && request.path.starts_with("/photos/from/07"))
            .then_some((503, "ServiceUnavailable"))
    }
    let (store, fs) = folder_mount("folder-interrupted", 20).await;
    for failure in [seventh_copy, seventh_delete] {
        store.fail(Some(failure));
        rename_in_root(&fs, "from", "to").await.unwrap_err();
        assert!(fs.rename_journal_path("from/", "to/").exists());
        assert_eq!(store.body("/photos/from/07").as_deref(), Some("7"));
    }
    store.fail(None);
    rename_in_root(&fs, "from", "to").await.unwrap();
    assert!(!fs.rename_journal_path("from/", "to/").exists());
    assert_eq!(folder_contents(&store, "to"), folder_of_twenty());
    assert_eq!(folder_contents(&store, "from"), vec![None; 21]);
    assert_eq!(store.open_uploads(), 0);
}

#[tokio::test]
async fn a_folder_stays_usable_when_the_storage_refuses_its_rename() {
    fn refused_copy(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        (request.method == "POST" && request.path.starts_with("/photos/to/07"))
            .then_some((403, "AccessDenied"))
    }
    for (label, failure) in [
        ("folder-refused-copy", refused_copy as fn(&_) -> _),
        ("folder-refused-delete", refused_deletes),
    ] {
        let (store, fs) = folder_mount(label, 20).await;
        store.fail(Some(failure));
        let refused = rename_in_root(&fs, "from", "to").await;
        assert!(
            matches!(refused, Err(nfsstat3::NFS3ERR_ACCES)),
            "{refused:?}"
        );
        assert!(!fs.rename_journal_path("from/", "to/").exists());
        assert_eq!(folder_contents(&store, "from"), folder_of_twenty());
        assert_eq!(store.open_uploads(), 0);

        store.fail(None);
        rename_in_root(&fs, "from", "other").await.unwrap();
        assert_eq!(folder_contents(&store, "other"), folder_of_twenty());
        assert_eq!(folder_contents(&store, "from"), vec![None; 21]);
    }
}

#[tokio::test]
async fn files_can_be_renamed_and_deleted_on_storage_like_r2() {
    let files = [("a", "a-bytes"), ("b", "b-bytes"), ("c", ""), ("d", "old")];
    let (store, fs) = r2_mount("r2", &files).await;
    fs.remove(ROOT_ID, &b"a".as_slice().into()).await.unwrap();
    rename_in_root(&fs, "b", "d").await.unwrap();
    rename_in_root(&fs, "c", "moved").await.unwrap();
    for name in ["a", "b", "c"] {
        assert_eq!(store.body(&format!("/photos/{name}")), None, "{name}");
    }
    assert_eq!(store.body("/photos/d").as_deref(), Some("b-bytes"));
    assert_eq!(store.body("/photos/moved").as_deref(), Some(""));

    // Another client is faster, right before the copy.
    store.before_requests(|request, objects| {
        if request.headers.contains_key("x-amz-copy-source") {
            let path = request.path.split('?').next().unwrap();
            let mut object = objects["/photos/d"].clone();
            object.body = b"theirs".to_vec();
            objects.insert(path.into(), object);
        }
    });
    rename_in_root(&fs, "d", "taken").await.unwrap_err();
    rename_in_root(&fs, "d", "moved").await.unwrap_err();
    assert_eq!(store.body("/photos/d").as_deref(), Some("b-bytes"));
    for name in ["taken", "moved"] {
        let stored = store.body(&format!("/photos/{name}"));
        assert_eq!(stored.as_deref(), Some("theirs"), "{name}");
    }
}

#[tokio::test]
async fn a_rename_that_is_given_up_leaves_the_changes_of_its_target() {
    for restarts in [false, true] {
        let files = [("a", "a-bytes"), ("b", "b-bytes")];
        let (store, mut fs) = minio_mount("given-up", &files, false).await;
        let b = fs.id("b").await;
        fs.write(b, 0, b"B").await.unwrap();
        store.fail(Some(unpublished_copies));
        rename_in_root(&fs, "a", "b").await.unwrap_err();
        assert!(fs.rename_journal_path("a", "b").exists());

        store.fail(None);
        store.put("/photos/a", "theirs");
        if restarts {
            fs = fs.restarted().await;
        } else {
            rename_in_root(&fs, "a", "b").await.unwrap_err();
        }
        assert!(!fs.rename_journal_path("a", "b").exists());
        assert_eq!(fs.drain(1, 1).await, 0, "restarts: {restarts}");
        assert_eq!(store.body("/photos/b").as_deref(), Some("B-bytes"));
        assert_eq!(store.open_uploads(), 0);
    }
}

#[tokio::test]
async fn a_rename_ends_only_when_the_changes_of_its_target_are_gone() {
    let files = [("a", "a-bytes"), ("b", "b-bytes")];
    let (store, fs) = minio_mount("kept-journal", &files, false).await;
    let b = fs.id("b").await;
    fs.write(b, 0, b"B").await.unwrap();
    let path = fs.stage_guard(b).await.unwrap().path().to_path_buf();
    stage::fail_next_discards(&path, 1);
    rename_in_root(&fs, "a", "b").await.unwrap_err();
    assert!(fs.rename_journal_path("a", "b").exists());

    let fs = fs.restarted().await;
    assert!(!fs.rename_journal_path("a", "b").exists());
    assert_eq!(fs.drain(1, 1).await, 0);
    assert_eq!(fs.text("b").await, "a-bytes");
    assert_eq!(store.body("/photos/a"), None);
}

/// Lets another client write this file once every copy to `to` is made.
fn write_after_the_copies(store: &TestStore, path: &'static str) {
    let written = AtomicBool::new(false);
    store.before_requests(move |_, objects| {
        let copied = |number| objects.contains_key(&format!("/photos/to/{number:02}"));
        if (0..20).all(copied) && !written.swap(true, Ordering::SeqCst) {
            let mut object = objects["/photos/to/00"].clone();
            object.body = b"theirs".to_vec();
            objects.insert(path.into(), object);
        }
    });
}

#[tokio::test]
async fn a_folder_rename_leaves_only_what_it_may_not_delete() {
    fn seventh_delete(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        (request.method == "DELETE" && request.path.starts_with("/photos/from/07"))
            .then_some((403, "AccessDenied"))
    }
    for changed in [true, false] {
        let (store, fs) = folder_mount("folder-one-left", 20).await;
        if changed {
            write_after_the_copies(&store, "/photos/from/07");
        } else {
            store.fail(Some(seventh_delete));
        }
        let from = fs.id("from").await;
        let (moved, stays) = (fs.id_in(from, "05").await, fs.id_in(from, "07").await);
        assert_eq!(fs.readdir(from, 0, 100).await.unwrap().entries.len(), 20);
        let (to, _) = fs.mkdir(ROOT_ID, &b"to".as_slice().into()).await.unwrap();
        assert_eq!(fs.readdir(to, 0, 100).await.unwrap().entries.len(), 0);
        let refused = rename_in_root(&fs, "from", "to").await.unwrap_err();
        assert_eq!(matches!(refused, nfsstat3::NFS3ERR_ACCES), !changed);
        // The client goes on with the folder it knows.
        let listed = fs.readdir(from, 0, 100).await.unwrap().entries;
        let names: Vec<_> = listed.iter().map(|entry| entry.name.to_vec()).collect();
        assert_eq!(names, [b"07"]);
        assert_eq!(fs.readdir(to, 0, 100).await.unwrap().entries.len(), 20);
        let read = fs.read(moved, 0, 100).await;
        assert!(matches!(read, Err(nfsstat3::NFS3ERR_STALE)), "{read:?}");
        let bytes = fs.read(stays, 0, 100).await.unwrap().0;
        assert_eq!(bytes, if changed { b"theirs".as_slice() } else { b"7" });
        let deleted = fs.remove(from, &b"05".as_slice().into()).await;
        assert!(matches!(deleted, Err(nfsstat3::NFS3ERR_NOENT)));
        assert!(!fs.rename_journal_path("from/", "to/").exists());
        assert_eq!(folder_contents(&store, "to"), folder_of_twenty());
        let mut left = vec![None; 21];
        left[8] = Some(if changed { "theirs" } else { "7" }.to_string());
        assert_eq!(folder_contents(&store, "from"), left);

        store.fail(None);
        rename_in_root(&fs, "to", "other").await.unwrap();
        rename_in_root(&fs, "from", "to").await.unwrap();
        assert_eq!(folder_contents(&store, "other"), folder_of_twenty());
        assert_eq!(folder_contents(&store, "to"), left);
    }
}

#[tokio::test]
async fn a_crash_during_the_deletes_leaves_a_folder_rename_that_can_end() {
    let (store, fs) = folder_mount("folder-stale-journal", 20).await;
    let path = fs.rename_journal_path("from/", "to/");
    keep_journal(&store, &path, |request| {
        request.method == "DELETE" && request.path.starts_with("/photos/from/")
    });
    rename_in_root(&fs, "from", "to").await.unwrap();
    put_journal_back(&path);
    store.before_requests(|_, _| ());
    store.put("/photos/to/03", "theirs");

    let fs = fs.restarted().await;
    assert!(!path.exists());
    assert_eq!(fs.recovery_messages(), Vec::<String>::new());
    assert_eq!(store.body("/photos/to/03").as_deref(), Some("theirs"));
    let to = fs.id("to").await;
    fs.lookup(to, &b"05".as_slice().into()).await.unwrap();
}

#[tokio::test]
async fn a_copy_that_was_made_unheard_ends_the_rename() {
    for (restarts, changed) in [(false, false), (true, false), (false, true), (true, true)] {
        let files = [("a", "a-bytes"), ("b", "b-bytes")];
        let (store, mut fs) = minio_mount("unheard-copy", &files, false).await;
        store.lose_replies(Some(unpublished_copies));
        rename_in_root(&fs, "a", "b").await.unwrap_err();
        assert!(fs.rename_journal_path("a", "b").exists());
        assert_eq!(store.body("/photos/b").as_deref(), Some("a-bytes"));

        store.lose_replies(None);
        if changed {
            store.put("/photos/a", "theirs");
        }
        if restarts {
            fs = fs.restarted().await;
        } else {
            assert_eq!(rename_in_root(&fs, "a", "b").await.is_err(), changed);
        }
        assert!(!fs.rename_journal_path("a", "b").exists());
        assert_eq!(copies_in_parts(&fs), 0);
        assert_eq!(fs.text("b").await, "a-bytes");
        assert_eq!(store.body("/photos/a"), changed.then(|| "theirs".into()));
    }
}

#[tokio::test]
async fn a_copy_that_arrives_while_the_rename_is_repeated_ends_it() {
    let files = [("a", "a-bytes"), ("b", "b-bytes")];
    let (store, fs) = minio_mount("late-copy", &files, false).await;
    let b = fs.id("b").await;
    fs.write(b, 0, b"B").await.unwrap();
    store.fail(Some(unpublished_copies));
    rename_in_root(&fs, "a", "b").await.unwrap_err();
    store.fail(None);
    let journal = fs.rename_journal_path("a", "b");
    store.before_requests({
        let journal = journal.clone();
        move |request, objects| {
            if request.method == "POST" && request.path.starts_with("/photos/b?uploadId") {
                let journal = std::fs::read(&journal).unwrap();
                let journal: RenameJournal = serde_json::from_slice(&journal).unwrap();
                let mut object = objects["/photos/a"].clone();
                let marker = "x-amz-meta-r2-rename-operation".to_string();
                object.headers.push((marker, journal.token));
                objects.insert("/photos/b".into(), object);
            }
        }
    });
    rename_in_root(&fs, "a", "b").await.unwrap();
    assert!(!journal.exists());
    assert_eq!(fs.drain(1, 1).await, 0);
    assert_eq!(fs.text("b").await, "a-bytes");
    assert_eq!(store.body("/photos/a"), None);
    assert_eq!(store.open_uploads(), 0);
}

/// The records of copies in parts that are still on disk.
fn copies_in_parts(fs: &S3NfsFs) -> usize {
    let files = std::fs::read_dir(fs.staging_root()).unwrap();
    let names = files.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    names
        .filter(|name| name.starts_with("rename-part-"))
        .count()
}

/// Keeps a copy of a journal as it is when the first of these requests arrives,
/// and puts it back later: the app was killed, and nothing was saved since.
fn keep_journal(store: &TestStore, path: &Path, when: fn(&crate::test_s3::Request) -> bool) {
    let path = path.to_path_buf();
    store.before_requests(move |request, _| {
        let kept = path.with_extension("kept");
        if when(request) && !kept.exists() {
            std::fs::copy(&path, kept).unwrap();
        }
    });
}
fn put_journal_back(path: &Path) {
    std::fs::rename(path.with_extension("kept"), path).unwrap();
}

#[tokio::test]
async fn a_folder_rename_that_is_given_up_after_a_crash_leaves_no_parts() {
    fn unavailable(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        (request.method == "POST" && request.path.starts_with("/photos/to/1"))
            .then_some((503, "ServiceUnavailable"))
            .filter(|_| request.path.contains("uploadId="))
    }
    let (store, fs) = folder_mount("folder-parts", 20).await;
    let path = fs.rename_journal_path("from/", "to/");
    keep_journal(&store, &path, |request| {
        request.method == "POST" && request.path.starts_with("/photos/to/")
    });
    store.fail(Some(unavailable));
    rename_in_root(&fs, "from", "to").await.unwrap_err();
    assert!(store.open_uploads() > 0);
    put_journal_back(&path);
    store.fail(None);
    store.before_requests(|_, _| ());
    // The first of these ends the rename before it gets to the open uploads.
    for file in 0..10 {
        store.put(&format!("/photos/to/{file:02}"), "theirs");
    }

    let fs = fs.restarted().await;
    assert!(!path.exists());
    assert_eq!(store.open_uploads(), 0);
    assert_eq!(copies_in_parts(&fs), 0);
    let messages = fs.recovery_messages();
    assert!(messages[0].contains("rename of \"from/\" was given up"));
}

#[tokio::test]
async fn a_busy_storage_does_not_end_a_folder_rename() {
    fn busy(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        (request.method == "POST" && request.path.starts_with("/photos/to/07?uploadId"))
            .then_some((409, "ConditionalRequestConflict"))
    }
    let (store, fs) = folder_mount("folder-busy", 20).await;
    store.fail(Some(busy));
    rename_in_root(&fs, "from", "to").await.unwrap_err();
    store.fail(None);
    rename_in_root(&fs, "from", "to").await.unwrap();
    assert_eq!(folder_contents(&store, "to"), folder_of_twenty());
}

#[tokio::test]
async fn a_delete_without_an_answer_blocks_the_name_only_until_it_is_settled() {
    fn unavailable(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        refused_deletes(request).map(|_| (503, "SlowDown"))
    }
    let name = b"a".as_slice().into();
    for carried_out in [false, true] {
        let (store, fs) = minio_mount("unheard-delete", &[("a", "a-bytes")], false).await;
        if carried_out {
            store.lose_replies(Some(unavailable));
        } else {
            store.fail(Some(unavailable));
        }
        fs.remove(ROOT_ID, &name).await.unwrap_err();
        assert!(fs.namespace_journal_path("a").exists());
        store.fail(None);
        store.lose_replies(None);
        fs.invalidate_dir(ROOT_ID);
        if !carried_out {
            // Only the client can want the file deleted after all.
            let created = fs.create(ROOT_ID, &name, sattr3::default()).await;
            created.unwrap_err();
            rename_in_root(&fs, "a", "b").await.unwrap_err();
            assert_eq!(store.body("/photos/a").as_deref(), Some("a-bytes"));
        }
        fs.remove(ROOT_ID, &name).await.unwrap();
        assert_eq!(store.body("/photos/a"), None);
        assert!(!fs.namespace_journal_path("a").exists());
        fs.create(ROOT_ID, &name, sattr3::default()).await.unwrap();
    }

    // The name is used for something else instead, also after a start of the app
    // without a connection to the storage.
    fn offline(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        request
            .path
            .starts_with("/photos/a")
            .then_some((400, "NoConnection"))
    }
    for restarts in [false, true] {
        for change in ["create", "create exclusively", "rename", "mkdir"] {
            let files = [("a", "a-bytes"), ("b", "b-bytes")];
            let (store, mut fs) = minio_mount("unheard-delete", &files, false).await;
            let key = if change == "mkdir" { "a/" } else { "a" };
            if change == "mkdir" {
                fs.remove(ROOT_ID, &name).await.unwrap();
                fs.mkdir(ROOT_ID, &name).await.unwrap();
            }
            store.lose_replies(Some(unavailable));
            fs.remove(ROOT_ID, &name).await.unwrap_err();
            store.lose_replies(None);
            if restarts {
                store.fail(Some(offline));
                fs = fs.restarted().await;
                assert_eq!(fs.recovery_messages().len(), 1);
                store.fail(None);
            }
            assert!(fs.namespace_journal_path(key).exists());
            match change {
                "create" => drop(fs.create(ROOT_ID, &name, sattr3::default()).await.unwrap()),
                "create exclusively" => drop(fs.create_exclusive(ROOT_ID, &name).await.unwrap()),
                "rename" => rename_in_root(&fs, "b", "a").await.unwrap(),
                _ => drop(fs.mkdir(ROOT_ID, &name).await.unwrap()),
            }
            assert!(!fs.namespace_journal_path(key).exists());
            assert_eq!(fs.recovery_messages(), Vec::<String>::new());
            if key == "a" {
                edit(&fs, "a", "text").await;
            }
        }
    }

    // Another client creates the name again.
    for change in ["remove", "create", "rename"] {
        let files = [("a", "a-bytes"), ("b", "b-bytes")];
        let (store, fs) = minio_mount("unheard-delete", &files, false).await;
        store.lose_replies(Some(unavailable));
        fs.remove(ROOT_ID, &name).await.unwrap_err();
        store.lose_replies(None);
        store.put("/photos/a", "theirs");
        fs.invalidate_dir(ROOT_ID);
        let body = match change {
            // As long as the mount does not list the new file.
            "remove" => {
                fs.repeat_delete(ROOT_ID, "a").await.unwrap();
                "theirs"
            }
            "create" => {
                fs.create(ROOT_ID, &name, sattr3::default()).await.unwrap();
                "theirs"
            }
            _ => {
                rename_in_root(&fs, "b", "a").await.unwrap();
                "b-bytes"
            }
        };
        assert_eq!(store.body("/photos/a").as_deref(), Some(body), "{change}");
        assert!(!fs.namespace_journal_path("a").exists());
    }

    // Another client writes the file before the delete can be repeated.
    let (store, fs) = minio_mount("unheard-delete", &[("a", "a-bytes")], false).await;
    store.fail(Some(unavailable));
    fs.remove(ROOT_ID, &name).await.unwrap_err();
    store.fail(None);
    store.put("/photos/a", "theirs");
    let fs = fs.restarted().await;
    assert!(!fs.namespace_journal_path("a").exists());
    assert_eq!(fs.text("a").await, "theirs");
    assert_eq!(fs.recovery_messages(), Vec::<String>::new());
}

#[tokio::test]
async fn a_repeated_delete_that_fails_leaves_the_first_one_open() {
    fn unanswered_deletes(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        refused_deletes(request).map(|_| (503, "SlowDown"))
    }
    let (store, fs) = minio_mount("repeated-delete", &[("a", "a-bytes")], false).await;
    let name = b"a".as_slice().into();
    for failure in [unanswered_deletes, conflicting_deletes] {
        store.fail(Some(failure));
        fs.remove(ROOT_ID, &name).await.unwrap_err();
        // The first request may still arrive.
        assert!(fs.namespace_journal_path("a").exists());
    }
    // The first one was for another file, which is gone.
    store.put("/photos/a", "theirs");
    fs.remove(ROOT_ID, &name).await.unwrap_err();
    assert!(!fs.namespace_journal_path("a").exists());

    store.fail(None);
    fs.remove(ROOT_ID, &name).await.unwrap();
    assert_eq!(store.body("/photos/a"), None);
}

#[tokio::test]
async fn an_old_delete_without_an_answer_is_given_up() {
    let hours_ago = |hours| {
        let time = chrono::Utc::now() - chrono::TimeDelta::hours(hours);
        time.timestamp_nanos_opt().unwrap()
    };
    // The clock may also have been ahead when the record was written.
    for (restarts, hours) in [(true, 2), (false, 2), (true, -24), (false, -24)] {
        let (store, mut fs) = minio_mount("old-delete", &[("a", "a-bytes")], false).await;
        let head = fs.object_head("a").await.unwrap().unwrap();
        let intent = serde_json::json!({
            "version": 1,
            "key": "a",
            "operation": "delete",
            "token": format!("1-{}", hours_ago(hours)),
            "previous_etag": head.e_tag(),
        });
        let record = fs.namespace_journal_path("a");
        std::fs::write(&record, intent.to_string()).unwrap();
        if restarts {
            fs = fs.restarted().await;
        } else {
            fs.settle_interrupted_changes().await;
        }
        // Whoever kept the file after that failure still has it.
        assert_eq!(store.body("/photos/a").as_deref(), Some("a-bytes"));
        assert!(!record.exists());
        assert_eq!(fs.recovery_messages(), Vec::<String>::new());
        edit(&fs, "a", "A").await;
    }
}

#[tokio::test]
async fn a_delete_does_not_depend_on_the_time_of_the_file() {
    let (store, fs) = minio_mount("other-times", &[("a", "a-bytes")], false).await;
    // Storage that answers every look with another time.
    store.before_requests(|request, objects| {
        for object in objects.values_mut().filter(|_| request.method == "HEAD") {
            object.written += 1;
        }
    });
    let name = b"a".as_slice().into();
    fs.remove(ROOT_ID, &name).await.unwrap();
    assert_eq!(store.body("/photos/a"), None);
}

#[tokio::test]
async fn a_file_that_could_not_be_emptied_can_be_emptied_or_deleted() {
    fn unavailable(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        (request.method == "PUT" && request.path.starts_with("/photos/a"))
            .then_some((500, "InternalError"))
    }
    let name = b"a".as_slice().into();
    let empty = || sattr3 {
        size: set_size3::size(0),
        ..sattr3::default()
    };
    for change in ["empty", "delete", "rename"] {
        let files = [("a", "a-bytes")];
        let (store, fs) = minio_mount("unheard-truncation", &files, false).await;
        store.fail(Some(unavailable));
        fs.create(ROOT_ID, &name, empty()).await.unwrap_err();
        assert!(fs.namespace_journal_path("a").exists());
        // Only emptying it again may empty the file now that the client heard of
        // a failure.
        store.fail(Some(refused_deletes));
        fs.remove(ROOT_ID, &name).await.unwrap_err();
        store.fail(None);
        assert_eq!(store.body("/photos/a").as_deref(), Some("a-bytes"));
        let left = match change {
            "empty" => {
                fs.create(ROOT_ID, &name, empty()).await.unwrap();
                Some("")
            }
            "delete" => {
                fs.remove(ROOT_ID, &name).await.unwrap();
                None
            }
            _ => {
                rename_in_root(&fs, "a", "b").await.unwrap();
                assert_eq!(store.body("/photos/b").as_deref(), Some("a-bytes"));
                None
            }
        };
        assert_eq!(store.body("/photos/a").as_deref(), left, "{change}");
        assert!(!fs.namespace_journal_path("a").exists());
    }

    // It was emptied without an answer, which makes no new file of it.
    let (store, fs) = minio_mount("unheard-truncation", &[("a", "a-bytes")], false).await;
    store.lose_replies(Some(unavailable));
    fs.create(ROOT_ID, &name, empty()).await.unwrap_err();
    store.lose_replies(None);
    let taken = fs.create_exclusive(ROOT_ID, &name).await;
    assert!(matches!(taken, Err(nfsstat3::NFS3ERR_EXIST)), "{taken:?}");
}

#[tokio::test]
async fn an_interrupted_change_that_is_over_does_not_wait_for_the_client() {
    fn unavailable(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        let changes = matches!(request.method.as_str(), "PUT" | "DELETE");
        (changes && request.path.starts_with("/photos/a")).then_some((503, "SlowDown"))
    }
    fn offline(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        let looks = request.method == "HEAD" && request.path.starts_with("/photos/a");
        looks.then_some((400, "NoConnection"))
    }
    let name = b"a".as_slice().into();
    let cases = [false, true].map(|carried_out| [(carried_out, false), (carried_out, true)]);
    for change in ["delete", "empty", "create"] {
        for (carried_out, restarts) in cases.concat() {
            let case = format!("{change}, carried out: {carried_out}, restarts: {restarts}");
            let files = [("a", "a-bytes")];
            let files = if change == "create" { &[][..] } else { &files };
            let (store, mut fs) = minio_mount("over", files, false).await;
            if carried_out {
                if change != "create" {
                    // What is not uploaded yet goes together with the file.
                    let id = fs.id("a").await;
                    fs.write(id, 0, b"newer").await.unwrap();
                }
                store.lose_replies(Some(unavailable));
            } else {
                store.fail(Some(unavailable));
            }
            let size = match change {
                "empty" => set_size3::size(0),
                _ => set_size3::Void,
            };
            let attributes = sattr3 {
                size,
                ..sattr3::default()
            };
            if change == "delete" {
                fs.remove(ROOT_ID, &name).await.unwrap_err();
            } else {
                let created = fs.create(ROOT_ID, &name, attributes).await;
                created.unwrap_err();
            }
            let record = fs.namespace_journal_path("a");
            assert!(fs.health_snapshot().await.last_error.is_some());

            store.lose_replies(None);
            store.fail(Some(offline));
            fs.settle_interrupted_changes().await;
            assert!(record.exists(), "{case}");

            store.fail(None);
            let mut left = store.body("/photos/a");
            if restarts {
                fs = fs.restarted().await;
                if change == "delete" {
                    left = None;
                }
            } else {
                fs.settle_interrupted_changes().await;
            }
            // The client heard that it failed, so the file is not emptied later.
            assert_eq!(store.body("/photos/a"), left, "{case}");
            if change == "delete" && !carried_out && !restarts {
                // It may still arrive, and would delete whatever is there by then.
                assert!(record.exists());
                store.put("/photos/a", "theirs");
                fs.settle_interrupted_changes().await;
            }
            assert!(!record.exists(), "{case}");
            assert_eq!(fs.recovery_messages(), Vec::<String>::new(), "{case}");
            let health = fs.health_snapshot().await;
            assert_eq!(health.pending_uploads, 0, "{case}");
            assert_eq!(health.last_error, None, "{case}");
            fs.invalidate_dir(ROOT_ID);
            if store.body("/photos/a").is_some() {
                edit(&fs, "a", "text").await;
            }
        }
    }
}

#[tokio::test]
async fn an_interrupted_delete_spares_the_same_content_when_it_comes_back() {
    fn unavailable(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        (request.method == "DELETE" && request.path.starts_with("/photos/d/a"))
            .then_some((503, "SlowDown"))
    }
    let files = [("d/a", "a-bytes"), ("new/a", "a-bytes")];
    for restarts in [true, false] {
        // A copy keeps the ETag there. On MinIO it is made of parts, and does not.
        let (store, mut fs) = r2_mount("same-content", &files).await;
        let folder = fs.id("d").await;
        store.lose_replies(Some(unavailable));
        let file = b"a".as_slice().into();
        fs.remove(folder, &file).await.unwrap_err();
        store.lose_replies(None);
        fs.invalidate_dir(folder);
        fs.invalidate_dir(ROOT_ID);
        rename_in_root(&fs, "new", "d").await.unwrap();

        if restarts {
            fs = fs.restarted().await;
        } else {
            fs.settle_interrupted_changes().await;
        }
        assert_eq!(store.body("/photos/d/a").as_deref(), Some("a-bytes"));
        assert!(!fs.namespace_journal_path("d/a").exists());
    }
}

#[tokio::test]
async fn a_closed_mount_leaves_its_records_to_the_next_one() {
    let (store, fs) = minio_mount("closed", &[("a", "a-bytes")], false).await;
    store.lose_replies(Some(|request| {
        refused_deletes(request).map(|_| (503, "SlowDown"))
    }));
    let name = b"a".as_slice().into();
    fs.remove(ROOT_ID, &name).await.unwrap_err();
    store.lose_replies(None);
    store.answer_late(
        |request| request.method == "HEAD" && request.path.starts_with("/photos/a"),
        Duration::from_millis(300),
    );
    let requests = store.requests("/photos/a").len();
    let settling = {
        let fs = fs.fs.clone();
        tokio::spawn(async move { fs.settle_interrupted_changes().await })
    };
    while store.requests("/photos/a").len() == requests {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    fs.stop_accepting_writes();
    fs.wait_for_mutations().await;
    settling.await.unwrap();
    assert!(fs.namespace_journal_path("a").exists());
}

#[tokio::test]
async fn a_change_that_is_still_running_is_left_alone() {
    let (store, fs) = minio_mount("running", &[], false).await;
    store.answer_late(
        |request| request.method == "PUT" && request.path.starts_with("/photos/a"),
        Duration::from_millis(300),
    );
    let creating = {
        let fs = fs.fs.clone();
        let name: filename3 = b"a".as_slice().into();
        tokio::spawn(async move { fs.create(ROOT_ID, &name, sattr3::default()).await })
    };
    let record = fs.namespace_journal_path("a");
    while !record.exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    fs.settle_interrupted_changes().await;
    creating.await.unwrap().unwrap();
    assert!(!record.exists());
    assert_eq!(store.body("/photos/a").as_deref(), Some(""));
}

#[tokio::test]
async fn an_unfinished_change_of_one_name_blocks_no_other() {
    // Requests for the folder itself, or for the file in it.
    fn folder_unheard(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        let own = request.path.split('?').next() == Some("/photos/d/");
        (own && request.method == "PUT").then_some((503, "SlowDown"))
    }
    fn folder_offline(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        let own = request.path.split('?').next() == Some("/photos/d/");
        (own && request.method != "GET").then_some((400, "NoConnection"))
    }
    fn file_unheard(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        let own = request.path.starts_with("/photos/d/a");
        (own && request.method == "DELETE").then_some((503, "SlowDown"))
    }
    fn file_offline(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        let own = request.path.starts_with("/photos/d/a");
        own.then_some((400, "NoConnection"))
    }
    let (folder, file): (filename3, filename3) = (b"d".as_slice().into(), b"a".as_slice().into());

    // After a start of the app without a connection to the storage.
    let (store, fs) = minio_mount("one-name", &[], false).await;
    store.lose_replies(Some(folder_unheard));
    fs.mkdir(ROOT_ID, &folder).await.unwrap_err();
    store.lose_replies(None);
    store.fail(Some(folder_offline));
    let fs = fs.restarted().await;
    assert_eq!(fs.recovery_messages().len(), 1);
    let id = fs.id("d").await;
    let created = fs.create(id, &file, sattr3::default()).await;
    let (id, _) = created.unwrap();
    fs.write(id, 0, b"text").await.unwrap();
    assert_eq!(fs.read(id, 0, 9).await.unwrap().0, b"text");
    store.fail(None);
    fs.settle_interrupted_changes().await;
    assert_eq!(fs.recovery_messages(), Vec::<String>::new());
    assert_eq!(fs.drain(1, 1).await, 0);
    assert_eq!(store.body("/photos/d/a").as_deref(), Some("text"));

    let files = [("d/a", "a-bytes"), ("d/b", "b-bytes")];
    let (store, fs) = minio_mount("one-name", &files, false).await;
    let id = fs.id("d").await;
    store.lose_replies(Some(file_unheard));
    fs.remove(id, &file).await.unwrap_err();
    store.lose_replies(None);
    store.fail(Some(file_offline));
    let fs = fs.restarted().await;
    assert_eq!(fs.recovery_messages().len(), 1);
    store.fail(None);
    rename_in_root(&fs, "d", "e").await.unwrap();
    assert_eq!(store.body("/photos/e/a"), None);
    assert_eq!(store.body("/photos/e/b").as_deref(), Some("b-bytes"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_finished_rename_frees_its_names_even_if_its_folder_cannot_be_synced() {
    use std::os::unix::fs::PermissionsExt;
    let (_store, fs) = minio_mount("unsynced", &[], false).await;
    let record = fs.rename_journal_path("a", "b");
    tokio::fs::write(&record, b"{}").await.unwrap();
    let names = ("a".to_string(), "b".to_string());
    let renames = &fs.inner.pending_renames;
    renames.write().unwrap().insert(record.clone(), names);
    let permissions = |mode| {
        let folder = fs.staging_root().to_path_buf();
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    // Its entries can be removed, but it cannot be opened.
    permissions(0o300);
    let forgotten = fs.forget_change(&record).await;
    permissions(0o700);
    forgotten.unwrap_err();
    assert!(!record.exists());
    assert!(fs.ensure_rename_available("a").is_ok());
}

#[tokio::test]
async fn a_key_that_stops_working_does_not_end_a_folder_rename_halfway() {
    static REVOKED: AtomicBool = AtomicBool::new(false);
    fn rejected_looks(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        let fails = REVOKED.load(Ordering::SeqCst) && request.method == "HEAD";
        fails.then_some((403, "InvalidAccessKeyId"))
    }
    fn unreadable_copies(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        rejected_looks(request).filter(|_| request.path.starts_with("/photos/to/"))
    }
    fn rejected_deletes(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        let fails = REVOKED.load(Ordering::SeqCst) && request.method == "DELETE";
        fails.then_some((403, "InvalidAccessKeyId"))
    }
    for rejected in [rejected_looks, unreadable_copies, rejected_deletes] {
        REVOKED.store(false, Ordering::SeqCst);
        let (store, fs) = folder_mount("folder-revoked", 20).await;
        store.before_requests(|request, objects| {
            // Once the first files are gone.
            let left = objects
                .keys()
                .filter(|key| key.starts_with("/photos/from/"));
            if request.path.starts_with("/photos/from/") && left.count() < 15 {
                REVOKED.store(true, Ordering::SeqCst);
            }
        });
        store.fail(Some(rejected));
        rename_in_root(&fs, "from", "to").await.unwrap_err();
        assert!(REVOKED.load(Ordering::SeqCst));
        assert!(fs.rename_journal_path("from/", "to/").exists());
        store.fail(None);
        rename_in_root(&fs, "from", "to").await.unwrap();
        assert_eq!(folder_contents(&store, "from"), vec![None; 21]);
        assert_eq!(folder_contents(&store, "to"), folder_of_twenty());
    }
}

#[tokio::test]
async fn a_file_that_could_not_be_created_can_be_created_again() {
    fn unavailable(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        (request.method == "PUT" && request.path.starts_with("/photos/new"))
            .then_some((503, "SlowDown"))
    }
    for carried_out in [false, true] {
        let (store, fs) = minio_mount("unheard-create", &[], false).await;
        if carried_out {
            store.lose_replies(Some(unavailable));
        } else {
            store.fail(Some(unavailable));
        }
        let (file, folder) = (b"new".as_slice().into(), b"new-folder".as_slice().into());
        let failed = fs.create(ROOT_ID, &file, sattr3::default()).await;
        failed.unwrap_err();
        fs.mkdir(ROOT_ID, &folder).await.unwrap_err();
        store.fail(None);
        store.lose_replies(None);
        let created = fs.create(ROOT_ID, &file, sattr3::default()).await;
        created.unwrap();
        fs.mkdir(ROOT_ID, &folder).await.unwrap();
        assert_eq!(store.body("/photos/new-folder/").as_deref(), Some(""));
        edit(&fs, "new", "text").await;
        assert_eq!(store.body("/photos/new").as_deref(), Some("text"));
    }

    // Another client creates the file before that.
    let (store, fs) = minio_mount("unheard-create", &[], false).await;
    let name = b"new".as_slice().into();
    store.fail(Some(unavailable));
    let failed = fs.create(ROOT_ID, &name, sattr3::default()).await;
    failed.unwrap_err();
    store.fail(None);
    store.put("/photos/new", "theirs");
    let taken = fs.create_exclusive(ROOT_ID, &name).await;
    assert!(matches!(taken, Err(nfsstat3::NFS3ERR_EXIST)), "{taken:?}");
    assert_eq!(store.body("/photos/new").as_deref(), Some("theirs"));
    fs.create(ROOT_ID, &name, sattr3::default()).await.unwrap();
    assert_eq!(fs.text("new").await, "theirs");
}

#[tokio::test]
async fn a_delete_asks_for_the_same_object_when_the_storage_cannot_be_tried_out() {
    fn no_probes(request: &crate::test_s3::Request) -> Option<(u16, &'static str)> {
        let probe = request.path.contains("/.r2-operation-checks/");
        probe.then_some((403, "AccessDenied"))
    }
    let store = TestStore::start(Rules {
        conditional_delete: true,
        ..Rules::default()
    })
    .await;
    let config = store.config("photos", "fixture");
    let fs = Mounted::new("no-probes", &store, config, &[("a", "a-bytes")]).await;
    store.fail(Some(no_probes));
    store.before_requests(|request, objects| {
        if request.method == "DELETE" && request.path.starts_with("/photos/a") {
            objects.get_mut("/photos/a").unwrap().body = b"theirs".to_vec();
        }
    });
    let name = b"a".as_slice().into();
    fs.remove(ROOT_ID, &name).await.unwrap_err();
    assert_eq!(store.body("/photos/a").as_deref(), Some("theirs"));
}
