import { useEffect, useState } from 'react';
import { queryOptions, useQuery } from '@tanstack/react-query';
import { useStorageNamespace } from '@/app/hooks/useStorageNamespace';
import { searchFiles, type StorageConfig } from '@/app/lib/r2cache';
import type { FileItem } from '@/app/utils/folderItems';

const SEARCH_DEBOUNCE_MS = 300;
const NO_RESULTS = { items: [] as FileItem[], totalCount: 0 };

type BucketScope = Pick<StorageConfig, 'provider' | 'accountId' | 'bucket'>;

/** Starts like `bucketCacheQueries`, so a change to the bucket's cache runs the search again. */
export function bucketSearchOptions(
  scope: BucketScope | null,
  namespace: string | null,
  searchQuery: string,
  lastSyncTime: number | null
) {
  return queryOptions({
    queryKey: [
      'bucket-search',
      scope?.provider,
      scope?.accountId,
      scope?.bucket,
      namespace,
      lastSyncTime,
      searchQuery,
    ],
    queryFn: async () => {
      const { files, totalCount } = await searchFiles(searchQuery);
      const items: FileItem[] = files.map((file) => ({
        key: file.key,
        name: file.key.slice(file.key.lastIndexOf('/') + 1),
        size: file.size,
        lastModified: file.lastModified,
        isFolder: false,
      }));
      return { items, totalCount };
    },
    retry: false,
    // Reads the local cache only, so it must not wait for a network connection.
    networkMode: 'always',
    // A result can hold every key of the bucket: keep only the one on screen, and do
    // not compare it with the previous one. An observer holds on to the last data it
    // had, so an empty search needs a result of its own.
    staleTime: 0,
    gcTime: 0,
    structuralSharing: false,
    initialData: searchQuery.trim() === '' ? NO_RESULTS : undefined,
  });
}

/** Search across the whole bucket, answered from the local cache. */
export function useBucketSearch(
  config: StorageConfig | null,
  searchQuery: string,
  isSynced: boolean,
  lastSyncTime: number | null
) {
  const namespace = useStorageNamespace(config);
  const canSearch = isSynced && namespace !== null && searchQuery.trim() !== '';
  const [settledQuery, setSettledQuery] = useState(searchQuery);
  useEffect(() => {
    const timer = setTimeout(() => setSettledQuery(searchQuery), SEARCH_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  }, [searchQuery]);

  const { data, error, isPending } = useQuery({
    ...bucketSearchOptions(config, namespace, searchQuery, lastSyncTime),
    enabled: canSearch && settledQuery === searchQuery,
  });
  useEffect(() => {
    if (error) console.error('Search error:', error);
  }, [error]);

  const { items, totalCount } = (canSearch && data) || NO_RESULTS;
  return {
    searchResults: items,
    searchTotalCount: totalCount,
    isSearching: canSearch && isPending,
  };
}
