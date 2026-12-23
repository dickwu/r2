import { useEffect, useState } from 'react';

const CLOCK_TICK_MS = 30_000;

/** The current time, read again every 30 s so that relative times on screen do not go stale. */
export function useClock(): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), CLOCK_TICK_MS);
    return () => clearInterval(id);
  }, []);
  return now;
}
