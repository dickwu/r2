import type { QueryClient } from '@tanstack/react-query';
export interface SyncScope {
  provider: string;
  account_id: string;
  bucket: string;
  prefix: string;
  run_id: string;
}

export function matchesSyncRun(active: SyncScope | null, event: SyncScope): boolean {
  return (
    active !== null &&
    active.provider === event.provider &&
    active.account_id === event.account_id &&
    active.bucket === event.bucket &&
    active.prefix === event.prefix &&
    active.run_id === event.run_id
  );
}

interface MoveScope {
  sourceProvider: string;
  sourceAccountId: string;
  sourceBucket: string;
  sourceKey: string;
  destProvider: string;
  destAccountId: string;
  destBucket: string;
  destKey: string;
  deleteOriginal: boolean;
}

export function parentPrefix(path: string): string {
  const withoutTrailing = path.replace(/\/$/, '');
  const slash = withoutTrailing.lastIndexOf('/');
  return slash < 0 ? '' : withoutTrailing.slice(0, slash + 1);
}

/** Refresh only queries touched by this move: its folders, their ancestors and both buckets. */
export function affectedMoveQueries(task: MoveScope): string[][] {
  const result = new Map<string, string[]>();
  const add = (provider: string, account: string, bucket: string, key: string) => {
    let prefix = parentPrefix(key);
    for (;;) {
      const queryKey = ['folder-contents', provider, account, bucket, prefix];
      result.set(JSON.stringify(queryKey), queryKey);
      if (!prefix) break;
      prefix = parentPrefix(prefix);
    }
    for (const queryKey of bucketCacheQueries(provider, account, bucket))
      result.set(JSON.stringify(queryKey), queryKey);
  };
  if (task.deleteOriginal)
    add(task.sourceProvider, task.sourceAccountId, task.sourceBucket, task.sourceKey);
  add(task.destProvider, task.destAccountId, task.destBucket, task.destKey);
  return Array.from(result.values());
}

/** Queries read from the whole bucket's cache: any change to it makes them stale. */
export function bucketCacheQueries(provider: string, account: string, bucket: string): string[][] {
  return [
    ['bucket-summary', provider, account, bucket],
    ['bucket-search', provider, account, bucket],
  ];
}

/**
 * Cache events are only followed for the open bucket. So whatever was read from
 * the one being left has to be read again when it is opened the next time.
 */
export function leaveBucket(
  queryClient: QueryClient,
  provider: string,
  account: string,
  bucket: string
) {
  const read = [
    ['folder-contents', provider, account, bucket],
    ...bucketCacheQueries(provider, account, bucket),
  ];
  for (const queryKey of read) {
    // Cancelling restores the state from before the request, so mark it after that.
    void queryClient.cancelQueries({ queryKey });
    void queryClient.invalidateQueries({ queryKey, refetchType: 'none' });
  }
}

/** Queries to refresh after writes to the open bucket; none when no path changed. */
export function changedCacheQueries(
  provider: string,
  account: string,
  bucket: string,
  changes: { cacheUpdatedPaths: string[]; removedPaths: string[]; createdPaths: string[] }
): string[][] {
  const folders = new Set([
    ...changes.cacheUpdatedPaths,
    ...changes.removedPaths.map(parentPrefix),
    ...changes.createdPaths.map(parentPrefix),
  ]);
  if (folders.size === 0) return [];
  return [
    ...Array.from(folders, (path) => ['folder-contents', provider, account, bucket, path]),
    ...bucketCacheQueries(provider, account, bucket),
  ];
}

/** One refresh per affected query in a burst; a maximum delay prevents starvation. */
export function createFolderInvalidator(invalidate: (queryKey: string[]) => void, delayMs = 250) {
  const pending = new Map<string, string[]>();
  let timer: ReturnType<typeof setTimeout> | undefined;
  return {
    add(queryKeys: string[][]) {
      for (const queryKey of queryKeys) pending.set(JSON.stringify(queryKey), queryKey);
      if (timer) return;
      timer = setTimeout(() => {
        timer = undefined;
        const keys = Array.from(pending.values());
        pending.clear();
        keys.forEach(invalidate);
      }, delayMs);
    },
    dispose() {
      if (timer) clearTimeout(timer);
      timer = undefined;
      pending.clear();
    },
  };
}

/** Refreshes the queries that show a part of the cache which has changed. */
export function createCacheInvalidator(
  queryClient: QueryClient,
  delayMs?: number,
  maxRestMs = 5_000
) {
  const restUntil = new Map<string, number>();
  const invalidator = createFolderInvalidator((queryKey) => {
    if (queryKey[0] !== 'bucket-search') {
      void queryClient.invalidateQueries({ queryKey });
      return;
    }
    // A search reads every cached row of the bucket on the app's only database
    // connection, and cancelling its query does not stop it. So let a running one
    // end, then leave the connection to other work for up to four times as long.
    const key = JSON.stringify(queryKey);
    const startedAt = performance.now();
    const resting = startedAt < (restUntil.get(key) ?? 0);
    if (resting || queryClient.isFetching({ queryKey, type: 'active' }) > 0) {
      invalidator.add([queryKey]);
      return;
    }
    // Typing an abandoned search again would pick up its old run and keep its rows.
    queryClient.removeQueries({ queryKey, type: 'inactive' });
    void queryClient.invalidateQueries({ queryKey }).then(() => {
      const endedAt = performance.now();
      restUntil.set(key, endedAt + Math.min(4 * (endedAt - startedAt), maxRestMs));
    });
  }, delayMs);
  return invalidator;
}
