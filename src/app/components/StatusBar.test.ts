import { describe, expect, test } from 'bun:test';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import StatusBar from './StatusBar';

/** The sync label, the first entry of the bar, as the user reads it. */
function syncLabel(sync: { isSyncing: boolean; lastSyncTime: number | null }): string {
  const html = renderToStaticMarkup(
    createElement(
      QueryClientProvider,
      { client: new QueryClient() },
      createElement(StatusBar, {
        totalItemsCount: 3,
        searchQuery: '',
        hasConfig: true,
        storageConfig: null,
        ...sync,
      })
    )
  );
  return /<span class="dot"><\/span>([^<]*)</.exec(html)?.[1] ?? html;
}

describe('StatusBar sync label', () => {
  test('is idle before the first sync', () => {
    expect(syncLabel({ isSyncing: false, lastSyncTime: null })).toBe('Idle');
  });

  test('says so while a sync runs, even after an earlier one finished', () => {
    expect(syncLabel({ isSyncing: true, lastSyncTime: null })).toBe('Syncing…');
    expect(syncLabel({ isSyncing: true, lastSyncTime: Date.now() })).toBe('Syncing…');
  });

  test('shows how long ago the last sync finished', () => {
    const minutesAgo = (minutes: number) => Date.now() - minutes * 60_000 - 1_000;
    expect(syncLabel({ isSyncing: false, lastSyncTime: Date.now() })).toBe('Synced just now');
    expect(syncLabel({ isSyncing: false, lastSyncTime: minutesAgo(5) })).toBe('Synced 5 min ago');
    expect(syncLabel({ isSyncing: false, lastSyncTime: minutesAgo(120) })).toBe('Synced 2 hr ago');
  });
});
