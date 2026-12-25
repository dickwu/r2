import { create } from 'zustand';
import { logSession } from '@/app/lib/diagnostics/sessionLog';
import { fetchReleaseFeed, type ReleaseFeed } from '@/app/lib/updates/releaseNotes';
import { takeUpgradedFrom } from '@/app/lib/updates/updatePrefs';
import { updaterPlugins } from '@/app/lib/updates/updaterPlugins';

/**
 * Mac App Store edition: the App Store delivers updates, so there is no
 * self-updater. This store only knows the running version, the release notes
 * feed, and whether this launch is the first one after an upgrade.
 */

export type FeedStatus = 'idle' | 'loading' | 'ready' | 'failed';

interface UpdateState {
  currentVersion: string | null;
  releaseNotesOpen: boolean;
  feed: ReleaseFeed | null;
  feedStatus: FeedStatus;
  /** Set on the first launch after an upgrade. */
  whatsNew: { from: string; to: string } | null;

  init(): Promise<void>;
  loadFeed(options?: { force?: boolean }): Promise<ReleaseFeed | null>;
  openReleaseNotes(): void;
  closeReleaseNotes(): void;
  dismissWhatsNew(): void;
}

let initStarted = false;
let feedRequest: Promise<ReleaseFeed | null> | null = null;

const initialState = {
  currentVersion: null,
  releaseNotesOpen: false,
  feed: null,
  feedStatus: 'idle' as FeedStatus,
  whatsNew: null,
};

export const useUpdateStore = create<UpdateState>((set, get) => ({
  ...initialState,

  init: async () => {
    if (initStarted) return;
    initStarted = true;
    let version: string | null = null;
    try {
      version = await updaterPlugins().getVersion();
    } catch {
      // Not running inside Tauri (plain `next dev` in a browser).
    }
    if (!version) return;
    const from = takeUpgradedFrom(version);
    set({ currentVersion: version, whatsNew: from ? { from, to: version } : null });
    if (from) {
      logSession('app', 'info', `Updated from v${from} to v${version}`);
      void get().loadFeed();
    }
  },

  loadFeed: async ({ force = false } = {}) => {
    const { feed, feedStatus } = get();
    if (feedRequest) return feedRequest;
    if (feedStatus === 'ready' && !force) return feed;
    set({ feedStatus: 'loading' });
    const plugins = updaterPlugins();
    feedRequest = fetchReleaseFeed(plugins.fetch, plugins.releasesUrl).then((loaded) => {
      feedRequest = null;
      if (loaded) set({ feed: loaded, feedStatus: 'ready' });
      else set({ feedStatus: feed ? 'ready' : 'failed' });
      return loaded ?? feed;
    });
    return feedRequest;
  },

  openReleaseNotes: () => {
    set({ releaseNotesOpen: true });
    void get().loadFeed();
  },
  closeReleaseNotes: () => set({ releaseNotesOpen: false }),
  dismissWhatsNew: () => set({ whatsNew: null }),
}));

/** Tests only: back to a fresh launch. */
export const resetUpdateStoreForTests = (): void => {
  initStarted = false;
  feedRequest = null;
  useUpdateStore.setState(initialState);
};
