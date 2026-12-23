//! Durable records of changes in the bucket. Each is kept until the change is
//! carried out and its local stage cleaned up, or until it is given up.
use super::*;
use crate::providers::conditional::Condition;
use aws_sdk_s3::operation::head_object::HeadObjectOutput;

#[derive(Serialize, Deserialize)]
struct NamespaceIntent {
    version: u32,
    key: String,
    operation: String,
    token: String,
    previous_etag: Option<String>,
    /// When that object was written, in seconds. The same content has the same
    /// ETag again when it comes back.
    #[serde(default)]
    previous_modified: Option<i64>,
}

/// What a look at its key tells about an interrupted change.
#[derive(PartialEq)]
enum Interrupted {
    CarriedOut,
    /// It was not carried out, or another client has changed the object since.
    /// The client never heard that it succeeded, so nobody goes on with it.
    GivenUp,
    /// Its DELETE may still arrive. The storage may not check that, so nothing
    /// new may be written before.
    Open,
}

impl NamespaceIntent {
    /// A change of the object that is at `key` now.
    fn new(
        key: &str,
        operation: &str,
        previous: Option<&HeadObjectOutput>,
    ) -> Result<Self, nfsstat3> {
        let previous_etag = previous
            .map(|head| head.e_tag().ok_or(nfsstat3::NFS3ERR_IO).map(str::to_string))
            .transpose()?;
        Ok(Self {
            version: 1,
            key: key.into(),
            operation: operation.into(),
            token: format!(
                "{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
            ),
            previous_etag,
            previous_modified: previous.and_then(modified),
        })
    }

    /// Whether this is the object that the change was meant for. An older record
    /// does not say when that was written.
    fn meant_for(&self, head: &HeadObjectOutput) -> bool {
        head.e_tag() == self.previous_etag.as_deref()
            && (self.previous_modified.is_none() || self.previous_modified == modified(head))
    }

    /// Whether this is the empty object that the change was to make.
    fn made(&self, head: &HeadObjectOutput) -> bool {
        head.content_length() == Some(0)
            && head
                .metadata()
                .and_then(|metadata| metadata.get("r2-namespace-operation"))
                == Some(&self.token)
    }

    /// Whether its request may still arrive. An hour is more than any network or
    /// storage holds one back. The token ends with the time of the change.
    fn may_arrive(&self) -> bool {
        let time = self.token.rsplit('-').next().map(str::parse);
        time.and_then(Result::ok).is_some_and(|nanos| {
            let age = chrono::Utc::now() - chrono::DateTime::from_timestamp_nanos(nanos);
            // Negative if the clock was ahead when the change was recorded.
            age.abs() < chrono::TimeDelta::hours(1)
        })
    }

    fn outcome(&self, head: Option<&HeadObjectOutput>) -> Interrupted {
        match (self.version, self.operation.as_str(), head) {
            (1, "empty", Some(head)) if self.made(head) => Interrupted::CarriedOut,
            // The storage checks its request, which cannot hit other content if
            // it arrives late.
            (1, "empty", _) => Interrupted::GivenUp,
            (1, "delete", None) => Interrupted::CarriedOut,
            (1, "delete", Some(head)) if !self.meant_for(head) || !self.may_arrive() => {
                Interrupted::GivenUp
            }
            // Also what this version of the app has not written.
            _ => Interrupted::Open,
        }
    }
}

fn modified(head: &HeadObjectOutput) -> Option<i64> {
    head.last_modified().map(|time| time.secs())
}

pub(super) async fn pending_operations(root: &Path) -> Result<Vec<stage::StageRecovery>, String> {
    let mut result = Vec::new();
    let mut entries = match tokio::fs::read_dir(root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(result),
        Err(error) => return Err(error.to_string()),
    };
    while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if (!name.starts_with("namespace-") && !name.starts_with("rename-"))
            || !name.ends_with(".json")
            || name.starts_with("rename-part-")
        {
            continue;
        }
        let record = async {
            let metadata = tokio::fs::symlink_metadata(entry.path())
                .await
                .map_err(|e| e.to_string())?;
            if !metadata.is_file()
                || metadata.file_type().is_symlink()
                || metadata.len() > 32 * 1024 * 1024
            {
                return Err("Invalid namespace recovery record".to_string());
            }
            let value: serde_json::Value = serde_json::from_slice(
                &tokio::fs::read(entry.path())
                    .await
                    .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            let key = value
                .get("key")
                .or_else(|| value.get("from"))
                .and_then(|value| value.as_str())
                .ok_or("Namespace record omitted its source key")?
                .to_string();
            Ok(stage::StageRecovery {
                key,
                size: 0,
                mtime_secs: 0,
                generation: 0,
                dirty: false,
                state: if name.starts_with("rename-") {
                    "rename_recovery".into()
                } else {
                    "namespace_recovery".into()
                },
                error: value
                    .get("last_error")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                path: entry.path(),
                snapshot: None,
                publication_guard: None,
                checkpoint_lsn: 0,
                wal_bytes: None,
                first_dirty_at: None,
            })
        }
        .await;
        match record {
            Ok(record) => result.push(record),
            Err(error) => {
                if tokio::fs::try_exists(entry.path()).await.unwrap_or(true) {
                    result.push(stage::unreadable_record(entry.path(), String::new(), error));
                }
            }
        }
    }
    Ok(result)
}

async fn read_intent(path: &Path) -> Result<Option<NamespaceIntent>, nfsstat3> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| nfsstat3::NFS3ERR_IO),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(nfsstat3::NFS3ERR_IO),
    }
}

/// How an interrupted change ended, for the status of the mount.
fn not_done(change: std::fmt::Arguments, given_up: bool, status: nfsstat3) -> String {
    if given_up {
        format!(
            "The interrupted {change} was given up: another client has changed it, or the storage refused it ({status:?})"
        )
    } else {
        format!("The interrupted {change} could not be finished yet ({status:?})")
    }
}

impl S3NfsFs {
    /// The end of a change of the bucket: its record goes, and its names are free.
    pub(super) async fn forget_change(&self, record: &Path) -> Result<(), nfsstat3> {
        tokio::fs::remove_file(record)
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        self.inner
            .recovery_errors
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(record);
        self.inner
            .pending_renames
            .write()
            .map_err(|_| nfsstat3::NFS3ERR_IO)?
            .remove(record);
        stage::sync_parent(record)
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)
    }

    pub(super) async fn object_head(
        &self,
        key: &str,
    ) -> Result<Option<HeadObjectOutput>, nfsstat3> {
        let request = self
            .inner
            .client
            .head_object()
            .bucket(&self.inner.bucket)
            .key(key);
        let scope = self.storage_scope(key);
        let context =
            self.read_operation_context(OperationKind::Head, &scope, "", Duration::from_secs(30));
        match execute_storage_operation(&context, || {
            let request = request.clone();
            async move {
                request
                    .send()
                    .await
                    .map_err(|error| AttemptError::from_sdk(&error))
            }
        })
        .await
        {
            Ok(head) => {
                self.io_succeeded();
                Ok(Some(head))
            }
            Err(error) if matches!(error.class(), StorageErrorClass::NotFound) => {
                self.io_succeeded();
                Ok(None)
            }
            Err(error) => Err(self.map_operation_error("HEAD", error)),
        }
    }

    pub(super) async fn put_empty_object(&self, key: &str, replace: bool) -> Result<(), nfsstat3> {
        let created = self.ensure_key_settled(key).await?;
        let head = self.object_head(key).await?;
        if !replace && head.is_some() {
            return if created {
                Ok(())
            } else {
                Err(nfsstat3::NFS3ERR_EXIST)
            };
        }
        let condition = match head {
            Some(_) => Condition::PutMatch,
            None => Condition::PutCreate,
        };
        if !self.condition_supported(condition).await? {
            return Err(nfsstat3::NFS3ERR_NOTSUPP);
        }
        let intent = NamespaceIntent::new(key, "empty", head.as_ref())?;
        let path = self.namespace_journal_path(key);
        stage::write_json_atomic(&path, &intent)
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        self.apply_namespace_intent(&path, &intent, true)
            .await
            .map_err(ChangeError::status)
    }

    /// Ends an interrupted change of `key`, so that the next one can follow.
    /// Returns whether it created the file that is there now. This fails while a
    /// delete is open.
    pub(super) async fn settle_change(&self, key: &str) -> Result<bool, nfsstat3> {
        let path = self.namespace_journal_path(key);
        let Some(intent) = read_intent(&path).await? else {
            return Ok(false);
        };
        // The name of the record is only a hash of the key.
        if intent.key != key {
            return Err(nfsstat3::NFS3ERR_IO);
        }
        let head = self.object_head(key).await?;
        self.settle_intent(&path, &intent, head).await
    }

    async fn settle_intent(
        &self,
        record: &Path,
        intent: &NamespaceIntent,
        head: Option<HeadObjectOutput>,
    ) -> Result<bool, nfsstat3> {
        match intent.outcome(head.as_ref()) {
            Interrupted::CarriedOut => self.finish_change(record, &intent.key).await?,
            Interrupted::GivenUp => self.forget_change(record).await?,
            Interrupted::Open => return Err(nfsstat3::NFS3ERR_IO),
        }
        Ok(intent.previous_etag.is_none() && head.is_some_and(|head| intent.made(&head)))
    }

    /// Ends the interrupted changes that are not open any more. Otherwise the
    /// mount would report them, and refuse writes to their files, until the
    /// client changes these names again.
    pub(super) async fn settle_interrupted_changes(&self) {
        let records = pending_operations(&self.inner.staging_root).await;
        for record in records.unwrap_or_default() {
            if record.state != "namespace_recovery" {
                continue;
            }
            if self.ensure_writable().is_err() {
                return;
            }
            let Ok(Some(intent)) = read_intent(&record.path).await else {
                continue;
            };
            // Without the fence, which would hold up everybody who uses the file
            // while the storage is slow.
            let Ok(head) = self.object_head(&intent.key).await else {
                continue;
            };
            if intent.outcome(head.as_ref()) == Interrupted::Open {
                continue;
            }
            let _namespace = self.inner.namespace.read().await;
            let _fence = self.fence_exact_key(&intent.key).await;
            // The mount may have closed meanwhile, and the next one has its own
            // fences.
            if self.ensure_writable().is_err() {
                return;
            }
            let _ = self.settle_change(&intent.key).await;
        }
    }

    async fn interrupted_delete(&self, key: &str) -> Result<Option<NamespaceIntent>, nfsstat3> {
        let intent = read_intent(&self.namespace_journal_path(key)).await?;
        Ok(intent.filter(|intent| intent.key == key && intent.operation == "delete"))
    }

    pub(super) async fn delete_is_interrupted(&self, key: &str) -> Result<bool, nfsstat3> {
        Ok(self.interrupted_delete(key).await?.is_some())
    }

    /// Repeating a delete whose outcome is unknown settles it.
    pub(super) async fn delete_object(&self, key: &str) -> Result<(), nfsstat3> {
        let path = self.namespace_journal_path(key);
        let earlier = self.interrupted_delete(key).await?;
        if earlier.is_none() {
            self.ensure_key_settled(key).await?;
        }
        let Some(head) = self.object_head(key).await? else {
            return match earlier {
                Some(_) => self.finish_change(&path, key).await,
                None => Ok(()),
            };
        };
        // If this one fails, the request of the earlier one may still arrive.
        let open = earlier.is_some_and(|it| it.outcome(Some(&head)) == Interrupted::Open);
        let intent = NamespaceIntent::new(key, "delete", Some(&head))?;
        stage::write_json_atomic(&path, &intent)
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        self.apply_namespace_intent(&path, &intent, !open)
            .await
            .map_err(ChangeError::status)
    }

    /// Runs `intent` to completion: the conditional remote operation unless
    /// it already happened, the durable discard of the key's stage, then the
    /// journal at `path` goes. It stops at the first failure with the journal
    /// in place: the key stays refused (`ensure_key_settled`), writes to the
    /// file and the flusher refuse it too, and health reports the change as
    /// retained for recovery, until `settle_change` can end it or the next
    /// start goes on with a delete. A stage the discard could not settle stays
    /// whole and readable until then.
    ///
    /// An intent that the storage refuses goes at once. So does a `fresh` one
    /// that was certainly not carried out: the client hears of a failure, so the
    /// next start must not carry it out after all.
    async fn apply_namespace_intent(
        &self,
        path: &Path,
        intent: &NamespaceIntent,
        fresh: bool,
    ) -> Result<(), ChangeError> {
        let applied = match (
            intent.version,
            intent.operation.as_str(),
            &intent.previous_etag,
        ) {
            (1, "empty", _) => self.apply_empty_object(intent).await,
            (1, "delete", Some(etag)) => self.apply_delete(intent, etag).await,
            // Not written by this version of the app, which leaves it alone.
            _ => return Err(ChangeError::NotNow(nfsstat3::NFS3ERR_NOTSUPP)),
        };
        if let Err(error) = applied {
            if error.is_refusal() || fresh && matches!(error, ChangeError::NotNow(_)) {
                self.forget_change(path).await?;
            }
            return Err(error);
        }
        Ok(self.finish_change(path, &intent.key).await?)
    }

    /// The end of a change of `key` that has been carried out.
    async fn finish_change(&self, record: &Path, key: &str) -> Result<(), nfsstat3> {
        let id = self
            .inner
            .inodes
            .read()
            .map_err(|_| nfsstat3::NFS3ERR_IO)?
            .by_key
            .get(key)
            .copied();
        if let Some(id) = id {
            // Cached chunks belong to the object just deleted or replaced,
            // whatever becomes of the stage.
            self.inner.read_cache.forget_file(id);
            // The client hears that the old content is gone only once the
            // stage's discard is durable; until then the intent stays on
            // disk and the stage is retained whole.
            self.discard_stage_durably(id).await?;
        }
        self.forget_change(record).await
    }

    async fn apply_delete(&self, intent: &NamespaceIntent, etag: &str) -> Result<(), ChangeError> {
        let checked = self.deletes_are_checked().await;
        let head = self.object_head(&intent.key).await?;
        self.delete_unchanged(&intent.key, head, etag, checked)
            .await
    }

    async fn apply_empty_object(&self, intent: &NamespaceIntent) -> Result<(), ChangeError> {
        let request = self
            .inner
            .client
            .put_object()
            .bucket(&self.inner.bucket)
            .key(&intent.key)
            .metadata("r2-namespace-operation", &intent.token)
            .body(ByteStream::from_static(b""));
        let request = if let Some(etag) = &intent.previous_etag {
            request.if_match(etag)
        } else {
            request.if_none_match("*")
        };
        request
            .send()
            .await
            .map_err(|e| ChangeError::from_sdk(&e))?;
        Ok(())
    }

    async fn resume_namespace_record(&self, record: &stage::StageRecovery) -> Result<(), String> {
        let bytes = tokio::fs::read(&record.path)
            .await
            .map_err(|e| e.to_string())?;
        if record.state == "namespace_recovery" {
            let intent: NamespaceIntent = serde_json::from_slice(&bytes)
                .map_err(|e| format!("Incomplete namespace identity: {e}"))?;
            let _fence = self.fence_exact_key(&intent.key).await;
            let change = match (intent.operation.as_str(), &intent.previous_etag) {
                ("delete", _) => "deletion",
                (_, None) => "creation",
                _ => "truncation",
            };
            let resumed = match self.object_head(&intent.key).await {
                Err(status) => Err(ChangeError::NotNow(status)),
                // Only a start goes on with a delete by itself.
                Ok(head) if intent.outcome(head.as_ref()) == Interrupted::Open => {
                    self.apply_namespace_intent(&record.path, &intent, false)
                        .await
                }
                Ok(head) => {
                    let settled = self.settle_intent(&record.path, &intent, head).await;
                    settled.map(drop).map_err(ChangeError::NotNow)
                }
            };
            resumed.map_err(|error| {
                not_done(
                    format_args!("{change} of \"{}\"", intent.key),
                    error.is_refusal(),
                    error.status(),
                )
            })?;
        } else {
            let journal: RenameJournal =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let from_fence = if journal.from.ends_with('/') {
                FencePath::prefix(normalize_dir_key(&journal.from))
            } else {
                FencePath::exact(journal.from.clone())
            };
            let to_fence = if journal.to.ends_with('/') {
                FencePath::prefix(normalize_dir_key(&journal.to))
            } else {
                FencePath::exact(journal.to.clone())
            };
            let _fence = self.fence_paths(vec![from_fence, to_fence]).await;
            let pairs = journal
                .objects
                .iter()
                .map(|o| (o.from.clone(), o.to.clone()))
                .collect();
            let renamed = self.rename_objects(&journal.from, &journal.to, pairs).await;
            let renamed = match renamed {
                Ok(renamed) => renamed,
                Err(status) => {
                    let given_up = !tokio::fs::try_exists(&record.path).await.unwrap_or(true);
                    let change = format_args!("rename of \"{}\"", journal.from);
                    return Err(not_done(change, given_up, status));
                }
            };
            for object in &renamed.objects {
                let source = (object.phase == "deleted").then_some(&object.from);
                for key in source.into_iter().chain([&object.to]) {
                    let id = self
                        .inner
                        .inodes
                        .read()
                        .map_err(|_| "Inode registry unavailable")?
                        .by_key
                        .get(key)
                        .copied();
                    if let Some(id) = id {
                        self.discard_stage_durably(id)
                            .await
                            .map_err(|e| format!("Cannot discard the old copy of {key}: {e:?}"))?;
                    }
                }
            }
            self.forget_change(&record.path)
                .await
                .map_err(|e| format!("Cannot remove the record of a finished rename: {e:?}"))?;
            if let Some(status) = renamed.left {
                return Err(format!(
                    "\"{}\" was renamed, but not every original could be deleted ({status:?})",
                    journal.from
                ));
            }
        }
        Ok(())
    }

    pub async fn resume_namespace_operations(&self) -> Result<(), String> {
        self.inner
            .recovery_errors
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        for record in pending_operations(&self.inner.staging_root).await? {
            let result = if record.state == "unreadable" {
                Err(record
                    .error
                    .clone()
                    .unwrap_or_else(|| "Unreadable namespace record".into()))
            } else {
                self.resume_namespace_record(&record).await
            };
            if let Err(error) = result {
                self.inner
                    .recovery_errors
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(record.path.clone(), error.clone());
                // A rename that is over leaves no record, and blocks nothing. The
                // record of any other change is named after its key, and is found
                // by whoever changes that.
                let blocks = record.state == "rename_recovery"
                    && tokio::fs::try_exists(&record.path).await.unwrap_or(true);
                if blocks {
                    self.inner
                        .pending_renames
                        .write()
                        .map_err(|_| "Recovery registry unavailable")?
                        .entry(record.path.clone())
                        .or_insert((record.key.clone(), record.key.clone()));
                }
                if let Ok(bytes) = tokio::fs::read(&record.path).await {
                    if let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                        if !value.is_object() {
                            continue;
                        }
                        value["last_error"] = serde_json::Value::String(error);
                        if let Err(error) = stage::write_json_atomic(&record.path, &value).await {
                            self.io_failed(format!("Unable to save recovery diagnostics: {error}"));
                        }
                    }
                }
            }
        }
        self.invalidate_all_dirs();
        Ok(())
    }
}
