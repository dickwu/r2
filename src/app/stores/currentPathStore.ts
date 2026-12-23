import { listen } from '@tauri-apps/api/event';
import { create } from 'zustand';
import { useAccountStore } from '@/app/stores/accountStore';
import { useFolderSizeStore } from '@/app/stores/folderSizeStore';

/** What the backend changed in its cache of one bucket. */
export interface CacheEvent {
  account_id: string;
  bucket: string;
  /** In `cache-updated`. */
  affected_paths?: string[];
  /** In `paths-removed`. */
  removed_paths?: string[];
  /** In `paths-created`. */
  created_paths?: string[];
}

interface CurrentPathStore {
  currentPath: string;
  cacheUpdatedPaths: string[];
  removedPaths: string[];
  createdPaths: string[];
  setCurrentPath: (path: string) => void;
  goToParent: () => void;
  reset: () => void;
}

function getParentPath(path: string): string {
  if (!path) return '';
  const withoutTrailing = path.endsWith('/') ? path.slice(0, -1) : path;
  const lastSlash = withoutTrailing.lastIndexOf('/');
  if (lastSlash === -1) return '';
  return `${withoutTrailing.slice(0, lastSlash + 1)}`;
}

export const useCurrentPathStore = create<CurrentPathStore>((set, get) => ({
  currentPath: '',
  cacheUpdatedPaths: [],
  removedPaths: [],
  createdPaths: [],
  setCurrentPath: (path) => set({ currentPath: path }),
  goToParent: () => {
    const { currentPath } = get();
    set({ currentPath: getParentPath(currentPath) });
  },
  reset: () => set({ currentPath: '' }),
}));

export function receiveCacheEvent(event: CacheEvent) {
  // Uploads and moves go on after another bucket has been opened, and two buckets
  // can have a folder of the same name.
  const open = useAccountStore.getState().currentConfig;
  if (open?.account_id !== event.account_id || open.bucket !== event.bucket) return;

  if (event.affected_paths) {
    useCurrentPathStore.setState({ cacheUpdatedPaths: [...event.affected_paths] });
    useFolderSizeStore.getState().refreshMetadata(event.affected_paths);
  }
  if (event.created_paths) useCurrentPathStore.setState({ createdPaths: [...event.created_paths] });
  if (event.removed_paths) {
    useCurrentPathStore.setState({ removedPaths: [...event.removed_paths] });
    useFolderSizeStore.getState().forgetMetadata(event.removed_paths);
    const removed = new Set(event.removed_paths);
    const { currentPath, setCurrentPath } = useCurrentPathStore.getState();
    let nextPath = currentPath;
    while (nextPath && removed.has(nextPath)) nextPath = getParentPath(nextPath);
    if (nextPath !== currentPath) setCurrentPath(nextPath);
  }
}

if (typeof window !== 'undefined') {
  for (const name of ['cache-updated', 'paths-removed', 'paths-created'])
    void listen<CacheEvent>(name, (event) => receiveCacheEvent(event.payload));
}
