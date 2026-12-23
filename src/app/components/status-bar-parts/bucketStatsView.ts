import { formatBytes } from '@/app/utils/formatBytes';
import { t as i18nT } from '@/i18n';
import type { BucketSummary } from '@/app/lib/r2cache';

export interface BucketStatsView {
  text: string;
  /** True while the background sync is still counting the bucket up. */
  live: boolean;
}

/**
 * Decide what the status-bar bucket summary should show.
 *
 * - While the background sync crawls a (big) bucket, surface the live running
 *   totals from the sync events so numbers appear immediately instead of
 *   after the full fetch + index completes.
 * - Once idle, show the cached summary; `~` marks partial (lazy-browsed)
 *   data that doesn't cover the whole bucket yet.
 * - A sync that has just finished without skipping a folder counted the whole
 *   bucket: show its totals until the summary is loaded, or the text would blink.
 */
export function computeBucketStatsView(args: {
  isSyncRunning: boolean;
  completedAt?: number | null;
  /** Set right after `completedAt`, but only by a sync that listed every folder. */
  lastSyncTime?: number | null;
  objectsFetched: number;
  bytesFetched: number;
  summary: BucketSummary | null | undefined;
}): BucketStatsView | null {
  const { isSyncRunning, objectsFetched, bytesFetched } = args;
  const { completedAt = null, lastSyncTime = null } = args;

  if (isSyncRunning) {
    if (objectsFetched <= 0) return null;
    return {
      text: i18nT('status.bucketLive', {
        count: objectsFetched,
        files: objectsFetched.toLocaleString(),
        size: formatBytes(bytesFetched),
      }),
      live: true,
    };
  }

  const countedAll = completedAt !== null && lastSyncTime !== null && lastSyncTime >= completedAt;
  const summary =
    args.summary ??
    (countedAll ? { totalFiles: objectsFetched, totalSize: bytesFetched, isComplete: true } : null);
  if (!summary) return null;

  // Nothing cached and no finished sync — hide rather than claim "0 files".
  if (!summary.isComplete && summary.totalFiles <= 0) return null;

  const prefix = summary.isComplete ? '' : '~';
  return {
    text: i18nT('status.bucket', {
      count: summary.totalFiles,
      files: `${prefix}${summary.totalFiles.toLocaleString()}`,
      size: formatBytes(summary.totalSize),
    }),
    live: false,
  };
}
