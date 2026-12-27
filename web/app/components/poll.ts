const last: Record<string, { waitingFor: string; since: number }> = {};

/**
 * The `refetchInterval` of a query whose data a background job completes: every
 * 250 ms at first, slower the longer it takes, and not at all after a minute,
 * in case the job failed. Starts over when `waitingFor` changes ("": nothing).
 */
export function pollWhile(query: string, waitingFor: string): number | false {
  if (last[query]?.waitingFor !== waitingFor) last[query] = { waitingFor, since: Date.now() };
  const waited = Date.now() - last[query].since;
  return waitingFor && waited < 60_000 ? Math.max(250, waited / 5) : false;
}

/** Names the notes whose words aren't counted yet; an edit counts as new. */
export const uncounted = (notes: { id: string; updatedAt: string; wordCount: number | null }[] = []) =>
  notes.flatMap((n) => (n.wordCount === null ? [n.id + n.updatedAt] : [])).join();
