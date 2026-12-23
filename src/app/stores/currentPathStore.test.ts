import { afterEach, beforeEach, expect, test } from 'bun:test';
import { useAccountStore, type CurrentConfig } from './accountStore';
import { receiveCacheEvent, useCurrentPathStore } from './currentPathStore';
import { useFolderSizeStore } from './folderSizeStore';

const before = useAccountStore.getState().currentConfig;
const { refreshMetadata } = useFolderSizeStore.getState();
const backups = { account_id: 'acct', bucket: 'backups' };
let refreshedSizes: string[];
const trip = { size: 7, fileCount: 1, totalFileCount: 1, lastModified: null };

beforeEach(() => {
  refreshedSizes = [];
  useFolderSizeStore.setState({
    refreshMetadata: (keys) => void refreshedSizes.push(...keys),
    metadata: { 'trip/': trip, 'trip/2026/': trip },
    sizes: { 'trip/': 7, 'trip/2026/': 7 },
  });
  useAccountStore.setState({ currentConfig: { provider: 'minio', ...backups } as CurrentConfig });
  useCurrentPathStore.setState({
    currentPath: 'trip/2026/',
    cacheUpdatedPaths: [],
    removedPaths: [],
    createdPaths: [],
  });
});
afterEach(() => {
  useFolderSizeStore.setState({ refreshMetadata });
  useFolderSizeStore.getState().clearSizes();
  useAccountStore.setState({ currentConfig: before });
  useCurrentPathStore.getState().reset();
});

test('a folder that disappears from the open bucket is left for its nearest parent', () => {
  receiveCacheEvent({ ...backups, removed_paths: ['trip/2026/', 'trip/'] });
  expect(useCurrentPathStore.getState().currentPath).toBe('');

  useCurrentPathStore.setState({ currentPath: 'trip/2026/' });
  receiveCacheEvent({ ...backups, removed_paths: ['trip/2026/'] });
  expect(useCurrentPathStore.getState().currentPath).toBe('trip/');
});

test('a folder that disappears takes its size along, so nothing scans the bucket for it', () => {
  receiveCacheEvent({ ...backups, removed_paths: ['trip/2026/'] });
  const { metadata, sizes } = useFolderSizeStore.getState();
  expect(metadata).toEqual({ 'trip/': trip });
  expect(sizes).toEqual({ 'trip/': 7 });
});

test('changes in the open bucket reach the views that show it', () => {
  receiveCacheEvent({ ...backups, affected_paths: ['', 'trip/'] });
  receiveCacheEvent({ ...backups, created_paths: ['new/'] });
  receiveCacheEvent({ ...backups, removed_paths: ['old/'] });
  expect(useCurrentPathStore.getState()).toMatchObject({
    currentPath: 'trip/2026/',
    cacheUpdatedPaths: ['', 'trip/'],
    createdPaths: ['new/'],
    removedPaths: ['old/'],
  });
  expect(refreshedSizes).toEqual(['', 'trip/']);
});

test('a move that empties a folder elsewhere leaves the open folder of the same name alone', () => {
  for (const other of [
    { ...backups, bucket: 'photos' },
    { ...backups, account_id: 'other' },
  ]) {
    receiveCacheEvent({ ...other, removed_paths: ['trip/2026/', 'trip/'] });
    receiveCacheEvent({ ...other, affected_paths: ['trip/'] });
    receiveCacheEvent({ ...other, created_paths: ['trip/'] });
  }
  expect(useCurrentPathStore.getState()).toMatchObject({
    currentPath: 'trip/2026/',
    cacheUpdatedPaths: [],
    createdPaths: [],
    removedPaths: [],
  });
  expect(refreshedSizes).toEqual([]);
  expect(Object.keys(useFolderSizeStore.getState().metadata)).toEqual(['trip/', 'trip/2026/']);
});
