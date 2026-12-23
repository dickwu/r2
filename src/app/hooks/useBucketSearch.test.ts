import { expect, mock, test } from 'bun:test';
import { onlineManager, QueryClient, QueryObserver } from '@tanstack/react-query';
import * as core from '@tauri-apps/api/core';
import { bucketCacheQueries, createCacheInvalidator } from '@/app/utils/syncScope';

let cached: string[] = [];
let searchMs = 0;
let searches: { start: number; end: number }[] = [];
// The mock outlives this file, so every other command keeps its real behavior.
const realInvoke = core.invoke;
void mock.module('@tauri-apps/api/core', () => ({
  ...core,
  invoke: async (command: string, args?: core.InvokeArgs, options?: core.InvokeOptions) => {
    if (command !== 'search_cached_files') return realInvoke(command, args, options);
    if ((args as { query: string }).query === 'never answered') await new Promise(() => {});
    const files = cached.map((key) => ({ key, size: 1, lastModified: '2026-12-22T00:00:00Z' }));
    const start = performance.now();
    await sleep(searchMs);
    searches.push({ start, end: performance.now() });
    return { files, totalCount: files.length };
  },
}));

const last = <T>(list: T[]) => list[list.length - 1];
const sleep = (ms: number) => new Promise((next) => setTimeout(next, ms));
const until = async (done: () => boolean) => {
  for (let i = 0; i < 200 && !done(); i++) await sleep(5);
};

const scope = { provider: 'minio' as const, accountId: 'acct', bucket: 'photos' };

/** A search on screen, and what useR2Files does when the backend reports a change to the cache. */
async function openSearch(maxRestMs?: number) {
  cached = ['trip/a.txt', 'trip/b.txt'];
  searchMs = 0;
  searches = [];
  const { bucketSearchOptions } = await import('./useBucketSearch');
  const options = (text: string, bucket = 'photos') =>
    bucketSearchOptions({ ...scope, bucket }, 'namespace', text, 1_000);
  const client = new QueryClient();
  const observer = new QueryObserver(client, options('trip'));
  const shown: (string[] | undefined)[] = [];
  const stop = observer.subscribe((result) => {
    shown.push(result.data?.items.map((item) => item.key));
  });
  await until(() => last(shown) !== undefined);
  const invalidator = createCacheInvalidator(client, 1, maxRestMs);
  return {
    shown,
    observer,
    options,
    changeCache(keys: string[], bucket = 'photos') {
      cached = keys;
      invalidator.add(bucketCacheQueries('minio', 'acct', bucket));
    },
    close() {
      stop();
      invalidator.dispose();
    },
  };
}

test('a deleted file leaves the search results, which stay on screen until then', async () => {
  const { shown, changeCache, close } = await openSearch();
  expect(last(shown)).toEqual(['trip/a.txt', 'trip/b.txt']);

  shown.length = 0;
  changeCache(['trip/b.txt']);
  await until(() => last(shown)?.length === 1);

  expect(last(shown)).toEqual(['trip/b.txt']);
  expect(shown).not.toContain(undefined);
  close();
});

test('a burst of changes leaves the database free for most of the time', async () => {
  const { shown, changeCache, close } = await openSearch();
  searchMs = 20;
  searches = [];
  for (let i = 1; i <= 40; i++) {
    changeCache([`trip/${i}.txt`]);
    await sleep(5);
  }
  await until(() => last(shown)?.[0] === 'trip/40.txt');

  expect(last(shown)).toEqual(['trip/40.txt']);
  expect(searches.length).toBeGreaterThan(1);
  searches.slice(1).forEach(({ start }, i) => {
    const previous = searches[i];
    expect(start - previous.end).toBeGreaterThan(2 * (previous.end - previous.start));
  });
  close();
});

test('one slow search holds up neither the next refresh for long nor another bucket', async () => {
  const { shown, observer, options, changeCache, close } = await openSearch(300);
  const refresh = async (key: string, bucket?: string) => {
    const start = performance.now();
    changeCache([key], bucket);
    await until(() => last(shown)?.[0] === key);
    return performance.now() - start;
  };
  searchMs = 200;
  await refresh('trip/1.txt');
  searchMs = 0;
  expect(await refresh('trip/2.txt')).toBeLessThan(600);

  searchMs = 200;
  await refresh('trip/3.txt');
  searchMs = 0;
  observer.setOptions(options('trip', 'backups'));
  await sleep(20);
  expect(await refresh('trip/4.txt', 'backups')).toBeLessThan(200);
  close();
});

test('a change in a bucket without a search leaves the rest of the open one alone', async () => {
  const { shown, changeCache, close } = await openSearch(300);
  searchMs = 200;
  changeCache(['trip/1.txt']);
  await until(() => last(shown)?.[0] === 'trip/1.txt');
  searchMs = 0;
  changeCache(['trip/2.txt'], 'backups');
  await sleep(50);
  changeCache(['trip/3.txt']);
  await sleep(100);
  expect(last(shown)).toEqual(['trip/1.txt']);

  await until(() => last(shown)?.[0] === 'trip/3.txt');
  close();
});

test('a search typed again while its abandoned run goes on shows the current files', async () => {
  const { shown, observer, options, changeCache, close } = await openSearch();
  searchMs = 100;
  observer.setOptions(options('beach'));
  await sleep(20);
  observer.setOptions({ ...options(''), enabled: false });
  changeCache(['trip/b.txt']);
  await sleep(20);
  shown.length = 0;
  observer.setOptions(options('beach'));
  await until(() => last(shown)?.length === 1);

  expect(last(shown)).toEqual(['trip/b.txt']);
  close();
});

test('an abandoned search that never ends does not hold up the next one', async () => {
  const { shown, observer, options, changeCache, close } = await openSearch();
  observer.setOptions(options('never answered'));
  await sleep(5);
  observer.setOptions(options('trip/'));
  await until(() => last(shown) !== undefined);

  changeCache(['trip/b.txt']);
  await until(() => last(shown)?.length === 1);

  expect(last(shown)).toEqual(['trip/b.txt']);
  close();
});

test('clearing the search lets go of its results', async () => {
  const { observer, options, close } = await openSearch();
  observer.setOptions({ ...options(' '), enabled: false });
  let kept: unknown;
  observer.setOptions({
    ...options('next'),
    placeholderData: (previous) => {
      kept = previous;
      return undefined;
    },
  });

  expect(kept).toEqual({ items: [], totalCount: 0 });
  close();
});

test('search works offline, because it only reads the local cache', async () => {
  onlineManager.setOnline(false);
  try {
    const { shown, close } = await openSearch();
    expect(last(shown)).toEqual(['trip/a.txt', 'trip/b.txt']);
    close();
  } finally {
    onlineManager.setOnline(true);
  }
});

test('another bucket, account, provider or storage namespace keeps its own results', async () => {
  const { bucketSearchOptions } = await import('./useBucketSearch');
  const key = (change: object, namespace = 'namespace') =>
    JSON.stringify(bucketSearchOptions({ ...scope, ...change }, namespace, 'trip', 1).queryKey);
  const keys = [
    key({}),
    key({ bucket: 'backups' }),
    key({ accountId: 'other' }),
    key({ provider: 'rustfs' }),
    key({}, 'new secret key'),
  ];
  expect(new Set(keys).size).toBe(keys.length);
});
