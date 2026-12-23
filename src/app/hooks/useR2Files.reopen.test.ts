import { afterAll, afterEach, beforeAll, describe, expect, mock, test } from 'bun:test';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import * as core from '@tauri-apps/api/core';
import * as event from '@tauri-apps/api/event';
import { createElement, useEffect } from 'react';
import { createRoot } from 'react-dom/client';
import type { StorageConfig } from '@/app/lib/r2cache';
import type { FolderPage } from '@/app/utils/folderItems';

/** The names in each `bucket/prefix`, and the folders whose second page never arrives. */
let stored: Record<string, string[]> = {};
const stuck = new Set<string>();

// The mocks outlive this file, so everything else keeps its real behavior.
const realInvoke = core.invoke;
const realListen = event.listen;
let testing = false;
void mock.module('@tauri-apps/api/core', () => ({
  ...core,
  invoke: async (command: string, args?: core.InvokeArgs, options?: core.InvokeOptions) => {
    if (command !== 'get_prefix_cache_page') return realInvoke(command, args, options);
    const { input } = args as unknown as { input: FolderPage };
    const folder = input.bucket + '/' + input.prefix;
    const complete = !stuck.has(folder);
    if (!complete && input.page_index > 0) await new Promise(() => {});
    const names = complete ? stored[folder] : stored[folder].slice(0, 1);
    return {
      ...input,
      files: names.map((name) => ({ key: input.prefix + name, name, size: 1, last_modified: '' })),
      folders: [],
      from_cache: true,
      next_cursor: complete ? null : 'more',
      complete,
      freshness: 'fresh',
    };
  },
}));
void mock.module('@tauri-apps/api/event', () => ({
  ...event,
  listen: (...args: Parameters<typeof realListen>) =>
    testing ? Promise.resolve(() => {}) : realListen(...args),
}));

/** What React needs of a page to run a component that renders nothing. */
const page = { HTMLIFrameElement: class {} };
const emptyElement = () =>
  ({
    nodeType: 1,
    tagName: 'DIV',
    addEventListener() {},
    ownerDocument: { nodeType: 9, defaultView: page, addEventListener() {} },
  }) as unknown as HTMLElement;
const opened: (() => void)[] = [];
beforeAll(() => {
  testing = true;
  Object.assign(globalThis, { window: page });
});
// A list that stays open follows the stores into the next test file, where React has no page.
afterEach(async () => {
  for (const close of opened.splice(0)) close();
  // React still has tasks to run, at least one in each turn of the event loop.
  for (let turn = 0; turn < 10; turn++) await new Promise((next) => setImmediate(next));
});
afterAll(() => {
  testing = false;
  Reflect.deleteProperty(globalThis, 'window');
});

/** Opens one folder at a time in the file list and waits until it shows these names. */
async function browse(contents: Record<string, string[]>) {
  const { useR2Files } = await import('./useR2Files');
  stored = contents;
  let shown: string[] = [];
  let folder = '';
  const FileList = ({ bucket, prefix }: { bucket: string; prefix: string }) => {
    const config = {
      provider: 'r2',
      accountId: 'acct',
      bucket,
      accessKeyId: 'key',
      secretAccessKey: 'secret',
    } as StorageConfig;
    shown = useR2Files(config, prefix).items.map((item) => item.name);
    // Runs after the effect that reads a stale listing again.
    useEffect(() => void (folder = bucket + '/' + prefix));
    return null;
  };
  const client = new QueryClient();
  const root = createRoot(emptyElement());
  opened.push(() => {
    root.unmount();
    client.clear();
  });
  return async (names: string[], bucket: string, prefix = '') => {
    const list = createElement(FileList, { bucket, prefix });
    root.render(createElement(QueryClientProvider, { client }, list));
    const done = () =>
      folder === bucket + '/' + prefix &&
      String(shown) === String(names) &&
      (stuck.size > 0 || client.isFetching() === 0);
    for (let wait = 0; wait < 200 && !done(); wait++) {
      await new Promise((next) => setTimeout(next, 10));
    }
    expect(shown).toEqual(names);
  };
}

describe('opening a folder again', () => {
  test('shows what changed in its bucket while another one was open', async () => {
    const show = await browse({ 'photos/': ['old.txt'], 'backups/': [] });
    await show(['old.txt'], 'photos');
    await show([], 'backups');
    stored['photos/'] = ['new.txt', 'old.txt'];
    await show(['new.txt', 'old.txt'], 'photos');
  });

  test('completes a listing that was left halfway', async () => {
    const all = ['1.txt', '2.txt', '3.txt'];
    for (const [bucket, prefix] of [
      ['photos', 'trip/'],
      ['backups', ''],
    ]) {
      const show = await browse({ 'photos/': all, 'photos/trip/': [], 'backups/': [] });
      stuck.add('photos/');
      await show(['1.txt'], 'photos');
      await show([], bucket, prefix);
      stuck.delete('photos/');
      await show(all, 'photos');
    }
  });

  test('does not read a complete listing of the open bucket again within 30 seconds', async () => {
    const show = await browse({ 'photos/': ['old.txt'], 'photos/trip/': [] });
    await show(['old.txt'], 'photos');
    await show([], 'photos', 'trip/');
    stored['photos/'] = ['not read'];
    await show(['old.txt'], 'photos');
  });
});
