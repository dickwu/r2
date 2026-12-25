import { afterEach, beforeEach, describe, expect, test } from 'bun:test';
import { resetUpdaterPlugins, setUpdaterPlugins } from '@/app/lib/updates/updaterPlugins';
import { setPrefStorage, type PrefStorage } from '@/app/lib/updates/updatePrefs';
import type { FetchLike } from '@/app/lib/updates/releaseNotes';
import { resetUpdateStoreForTests, useUpdateStore } from './updateStore';

const state = () => useUpdateStore.getState();

const prefs = new Map<string, string>();
const storage: PrefStorage = {
  getItem: (k) => prefs.get(k) ?? null,
  setItem: (k, v) => void prefs.set(k, v),
  removeItem: (k) => void prefs.delete(k),
};

const feedJson = {
  releases: [
    {
      version: '0.3.18',
      date: null,
      draft: true,
      title: 'Updates',
      summary: 's',
      notes: { new: ['Notes in the dialog.'] },
    },
    {
      version: '0.3.17',
      date: '2026-10-26',
      title: 'Editor',
      summary: 's',
      notes: { new: ['Editor.'] },
    },
  ],
};
const feedFetch: FetchLike = async () => ({ ok: true, status: 200, json: async () => feedJson });

const usePlugins = (version: string) => {
  setUpdaterPlugins({
    getVersion: async () => version,
    fetch: feedFetch,
    releasesUrl: 'https://feed.test/releases.json',
  });
};

describe('updateStore (Mac App Store edition)', () => {
  beforeEach(() => {
    prefs.clear();
    setPrefStorage(storage);
    resetUpdateStoreForTests();
  });
  afterEach(() => {
    resetUpdaterPlugins();
    setPrefStorage(null);
  });

  test("reads the running version on a fresh install without a What's new notice", async () => {
    usePlugins('0.3.17');
    await state().init();
    expect(state().currentVersion).toBe('0.3.17');
    expect(state().whatsNew).toBeNull();
  });

  test("What's new after an upgrade loads the feed's notes", async () => {
    usePlugins('0.3.17');
    await state().init();
    resetUpdateStoreForTests();
    usePlugins('0.3.18');
    await state().init();
    expect(state().whatsNew).toEqual({ from: '0.3.17', to: '0.3.18' });
    await state().loadFeed();
    expect(state().feedStatus).toBe('ready');
    state().dismissWhatsNew();
    expect(state().whatsNew).toBeNull();
  });

  test('release notes open and close', async () => {
    usePlugins('0.3.18');
    await state().init();
    state().openReleaseNotes();
    expect(state().releaseNotesOpen).toBe(true);
    await state().loadFeed();
    expect(state().feed?.releases.length).toBe(2);
    state().closeReleaseNotes();
    expect(state().releaseNotesOpen).toBe(false);
  });
});
