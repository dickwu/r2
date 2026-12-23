import { useEffect, useMemo } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import { createCacheInvalidator } from '@/app/utils/syncScope';

export function useCacheInvalidator() {
  const queryClient = useQueryClient();
  const invalidator = useMemo(() => createCacheInvalidator(queryClient), [queryClient]);
  useEffect(() => () => invalidator.dispose(), [invalidator]);
  return invalidator;
}
