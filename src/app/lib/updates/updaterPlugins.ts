import type { FetchLike } from './releaseNotes';
import { RELEASES_URL } from './releaseNotes';

/**
 * Everything the updater needs from Tauri, behind one seam. The real plugins
 * load lazily (they touch `window.__TAURI__` on import); tests and the dev
 * simulator (`window.__r2UpdaterTest`, see devUpdaterSeam.ts) replace parts
 * with `setUpdaterPlugins`.
 */

export interface UpdaterPlugins {
  getVersion(): Promise<string>;
  fetch: FetchLike;
  openUrl(url: string): Promise<void>;
  releasesUrl: string;
}

const tauriPlugins: UpdaterPlugins = {
  getVersion: async () => (await import('@tauri-apps/api/app')).getVersion(),
  // plugin-http, not window.fetch: the webview origin is not allowed to read
  // r2.lifefarmer.ca without CORS in every build, and the http scope already allows https://*.
  fetch: async (url, init) => {
    const { fetch } = await import('@tauri-apps/plugin-http');
    return fetch(url, init);
  },
  openUrl: async (url) => (await import('@tauri-apps/plugin-opener')).openUrl(url),
  releasesUrl: RELEASES_URL,
};

let current: UpdaterPlugins = tauriPlugins;

export const updaterPlugins = (): UpdaterPlugins => current;

export const setUpdaterPlugins = (overrides: Partial<UpdaterPlugins>): void => {
  current = { ...current, ...overrides };
};

export const resetUpdaterPlugins = (): void => {
  current = tauriPlugins;
};
