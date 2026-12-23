import { describe, expect, test } from 'bun:test';
import {
  affectedMoveQueries,
  changedCacheQueries,
  createFolderInvalidator,
  matchesSyncRun,
  type SyncScope,
} from './syncScope';

describe('sync task scope', () => {
  const scope: SyncScope = {
    provider: 'minio',
    account_id: 'a',
    bucket: 'b',
    prefix: '',
    run_id: 'new',
  };
  test('accepts only the active provider/account/bucket/prefix/run', () => {
    expect(matchesSyncRun(scope, scope)).toBe(true);
    expect(matchesSyncRun(null, scope)).toBe(false);
    for (const field of Object.keys(scope))
      expect(matchesSyncRun(scope, { ...scope, [field]: 'old' })).toBe(false);
  });
  test('move refreshes both buckets, down to the touched folders, and no unrelated one', () => {
    const task = {
      sourceProvider: 'r2',
      sourceAccountId: 'a',
      sourceBucket: 'source',
      sourceKey: 'folder/x',
      destProvider: 'aws',
      destAccountId: 'b',
      destBucket: 'target',
      destKey: 'other/y',
      deleteOriginal: true,
    };
    const target = [
      ['folder-contents', 'aws', 'b', 'target', 'other/'],
      ['folder-contents', 'aws', 'b', 'target', ''],
      ['bucket-summary', 'aws', 'b', 'target'],
      ['bucket-search', 'aws', 'b', 'target'],
    ];
    expect(affectedMoveQueries(task)).toEqual([
      ['folder-contents', 'r2', 'a', 'source', 'folder/'],
      ['folder-contents', 'r2', 'a', 'source', ''],
      ['bucket-summary', 'r2', 'a', 'source'],
      ['bucket-search', 'r2', 'a', 'source'],
      ...target,
    ]);
    expect(affectedMoveQueries({ ...task, deleteOriginal: false })).toEqual(target);
  });
  test('a write refreshes the folders it touched, the totals and the search', () => {
    const changes = { cacheUpdatedPaths: ['a/'], removedPaths: ['a/b/'], createdPaths: ['c/'] };
    expect(changedCacheQueries('r2', 'acct', 'photos', changes)).toEqual([
      ['folder-contents', 'r2', 'acct', 'photos', 'a/'],
      ['folder-contents', 'r2', 'acct', 'photos', ''],
      ['bucket-summary', 'r2', 'acct', 'photos'],
      ['bucket-search', 'r2', 'acct', 'photos'],
    ]);
    const none = { cacheUpdatedPaths: [], removedPaths: [], createdPaths: [] };
    expect(changedCacheQueries('r2', 'acct', 'photos', none)).toEqual([]);
  });
  test('coalesces duplicate invalidations and cleanup discards queued work', async () => {
    const calls: string[][] = [];
    const invalidator = createFolderInvalidator((key) => calls.push(key), 5);
    invalidator.add([['one'], ['one']]);
    invalidator.add([['two'], ['one']]);
    await new Promise((resolve) => setTimeout(resolve, 15));
    expect(calls).toEqual([['one'], ['two']]);
    invalidator.add([['cancelled']]);
    invalidator.dispose();
    await new Promise((resolve) => setTimeout(resolve, 15));
    expect(calls).toHaveLength(2);
  });
});
