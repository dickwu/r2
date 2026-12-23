# Sync Structure

How a bucket's contents get into the local SQLite cache, and from there into the UI. The cache lets
folders open at once, backs search, and gives every folder a size and file count.

It is scoped per **account + bucket** and never mixes data across accounts. Changing an account's
endpoint or credentials starts that account's cache over.

## Opening a folder

`useR2Files` (and `useFolderColumns` for the column view) call `loadFolderItems` in
`src/app/utils/folderItems.ts`:

1. `get_prefix_cache_page` returns the cached rows, up to 1,000 at a time, when the cache is known to
   be complete for that folder: its own last listing finished, or a finished whole-bucket sync covers
   it.
2. Unless those rows are fresh, `list_prefix_stream` lists the prefix from the provider and sends each
   page as a `folder-page` event. Fresh means listed or synced less than 60 seconds ago, with no
   change to the folder since.
3. A listing that finishes replaces the folder's cached rows and marks them complete, unless something
   was changed in the folder through the app meanwhile. The next open then lists it again.

## Syncing the whole bucket

`useFilesSync` calls `start_background_sync` when a bucket opens and on refresh:

1. All objects are listed into `cached_files_staging`. RustFS is walked prefix by prefix, the other
   providers with one flat listing. On RustFS a prefix below the root that cannot be listed is
   skipped and recorded; any other listing failure fails the sync.
2. One transaction replays the writes made in the app during the scan, swaps the result into
   `cached_files`, rebuilds `directory_tree`, and updates `sync_meta`. Folders re-listed during the
   scan keep their newer rows.
3. Progress goes to `syncStore.backgroundSync`, which `SyncBanner`, `BucketStats` and the search
   notice in `page.tsx` show.

Until that transaction commits, the UI keeps reading the previous contents. Every run has an id:
leaving the bucket cancels the run, and events from an older run are ignored. An endpoint gets at most
four listings at a time and a background sync at most three of them, so opening a folder does not wait
for a sync.

## Changes made in the app

Uploads, saves, deletes, renames and moves update the cached rows and `directory_tree` themselves
(`update_cache_after_*` in `src-tauri/src/commands/{upload,delete,move}_cache.rs`). A Move
task does so too, unless the account's cache was filled with another of its tokens: then it only
marks the touched folders for re-listing. None of these may restart a whole-bucket
sync. A write during a sync is also journaled, so step 2 above cannot undo it.

## Events

| Event                       | Meaning                                                       |
| --------------------------- | ------------------------------------------------------------- |
| `folder-page`               | One page of an opened folder's listing                        |
| `background-sync-progress`  | Objects and bytes listed so far, at most one event per 150 ms |
| `background-sync-complete`  | Final totals and any skipped prefixes                         |
| `background-sync-cancelled` | The run was stopped; the previous contents stay               |
| `background-sync-error`     | The run failed; the previous contents stay                    |
| `cache-updated`             | The app changed cached rows: the folders to show again        |
| `paths-created`             | Folders that such a change added                              |
| `paths-removed`             | Folders that such a change emptied; an open one is left       |

The last three name their account and bucket. A transfer may go on after another bucket has been
opened, so `currentPathStore` ignores the events of any bucket but the open one.

## Tables

| Table                      | Holds                                                                                     |
| -------------------------- | ----------------------------------------------------------------------------------------- |
| `cached_files`             | One row per object                                                                        |
| `cached_files_staging`     | The objects the running whole-bucket sync has listed so far                               |
| `directory_tree`           | Size and file count per folder                                                            |
| `sync_meta`                | When the last completed whole-bucket sync started, and its file count                     |
| `sync_mutation_journal`    | Writes made in the app while a sync runs                                                  |
| `cache_scopes`             | The account configuration the cache belongs to, so late results of an old one are refused |
| `bucket_content_revisions` | A counter per bucket that changes with its cached contents                                |

The code is in `src-tauri/src/commands/lazy_sync.rs`, `src-tauri/src/db/file_cache.rs` and
`src-tauri/src/db/cache_scope.rs`.

## Data flow

```mermaid
flowchart TD
  Open[Open a folder] --> Cached[get_prefix_cache_page]
  Cached -->|complete| UI[Folder view]
  Cached -->|not fresh| Stream[list_prefix_stream]
  Stream -->|folder-page| UI
  Stream --> Files[(cached_files)]
  Bucket[Open or refresh a bucket] --> Sync[start_background_sync]
  Sync --> Staging[(cached_files_staging)]
  Staging -->|one transaction| Files
  Staging -->|one transaction| Tree[(directory_tree)]
  Sync -->|background-sync-*| Store[syncStore.backgroundSync]
  Write[Upload, save, delete, rename, move] --> Files
  Write --> Tree
  Files --> Cached
  Tree --> Sizes[Folder sizes and bucket stats]
```

## Moving data between accounts

Sync only caches one account and bucket at a time. To move or copy objects between accounts, use Batch
Move and Move Tasks, which have their own queue and progress UI.

## Old pipeline

`syncBucket`, the `sync_bucket` and `sync_*_bucket` commands, and the `sync-phase`, `sync-progress` and
`indexing-progress` events are left over from an earlier design and have no caller. Do not build on
them.
