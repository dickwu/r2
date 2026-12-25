/**
 * Transfers in flight. The status bar's "N transfers active" uses this count.
 */

type Status = { status: string };

const UPLOAD_ACTIVE = new Set(['uploading', 'queued', 'pending']);
const DOWNLOAD_ACTIVE = new Set(['downloading', 'pending']);
const MOVE_ACTIVE = new Set(['downloading', 'uploading', 'finishing', 'deleting', 'pending']);

export const countActiveTransfers = (
  uploads: readonly Status[],
  downloads: readonly Status[],
  moves: readonly Status[]
): number =>
  uploads.filter((t) => UPLOAD_ACTIVE.has(t.status)).length +
  downloads.filter((t) => DOWNLOAD_ACTIVE.has(t.status)).length +
  moves.filter((t) => MOVE_ACTIVE.has(t.status)).length;
