import {
  QueryClient,
  useMutation as useTanstackMutation,
  useQueryErrorResetBoundary,
  useSuspenseQueries,
  useSuspenseQuery,
} from "@tanstack/react-query";
import { call, type Input, type MutationName, type Output, type QueryName, RpcClientError } from "./client";

/** One cache for the whole app. */
export const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 10_000,
      // Don't retry errors the server meant (validation, not found, auth).
      retry: (count, error) => count < 2 && (!(error instanceof RpcClientError) || error.code === "INTERNAL"),
    },
  },
});

/** Refetch every query on the page (after a change the page didn't make itself). */
export function refresh(): Promise<void> {
  return queryClient.invalidateQueries();
}

/**
 * Internal: forget the queries whose first load failed. The router does this when
 * the user leaves the page: a kept error would be thrown again on the next visit,
 * without asking the server. (Not earlier: rendering must see the same error, or
 * a page that keeps failing would ask forever.)
 */
export function forgetFailedQueries(): void {
  queryClient.removeQueries({
    type: "inactive",
    predicate: ({ state }) => state.status === "error" && state.data === undefined,
  });
}

const SESSION_MUTATIONS = new Set([
  "auth.login",
  "auth.signup",
  "auth.logout",
  "auth.resetPassword",
  "orgs.create",
  "orgs.setActive",
  "orgs.acceptInvite",
  "orgs.removeMember",
]);

let onSessionChange: (() => void) | null = null;

/** Internal hook registered by `realtime.ts` to reopen the SSE stream as the new user or organization. */
export function setSessionChangeHandler(fn: () => void): void {
  onSessionChange = fn;
}

// The browser's other tabs share the session, so they start over too.
const otherTabs = typeof BroadcastChannel === "undefined" ? null : new BroadcastChannel("northstack-session");
otherTabs?.addEventListener("message", startOver);

let startingOver: Promise<void> | null = null;

/** Internal: the page's queries are loading for the first time since the session changed. */
export const isStartingOver = () => startingOver !== null;

function startOver(): void {
  onSessionChange?.();
  // Both also drop the answers of requests in flight.
  queryClient.removeQueries({ type: "inactive" });
  const done = queryClient.resetQueries().finally(() => {
    if (startingOver === done) startingOver = null;
  });
  startingOver = done;
}

/**
 * Forget all loaded data, because another user or organization is active now.
 * What's on the page loads again, here and in the browser's other tabs. The
 * built-in `auth.*` and `orgs.*` mutations do this by themselves; call it after
 * your own login, logout or switch succeeded, before you navigate.
 */
export function sessionChanged(): void {
  otherTabs?.postMessage(null);
  startOver();
}

function changesSession(name: string, input: unknown): boolean {
  if (name === "orgs.removeMember") {
    // Only leaving yourself does, not removing somebody else.
    const me = queryClient.getQueryData<{ user: { id: string } } | null>(["auth", "me", null]);
    if (me && me.user.id !== (input as { userId: string }).userId) return false;
  }
  return SESSION_MUTATIONS.has(name);
}

let onArrival = () => {};

/** Internal hook registered by the router: something a component on the page waited for has arrived, or failed. */
export function setArrivalHandler(fn: () => void): void {
  onArrival = fn;
}

/** Internal: tell the router when this promise, which a component is about to wait for, is done. */
export function announce<T>(thrown: T): T {
  const arrived = () => onArrival();
  if (thrown instanceof Promise) thrown.then(arrived, arrived);
  return thrown;
}

type QueryOptions<K extends QueryName> = {
  /** Poll: refetch every N ms (or decide from the current data; false stops). */
  refetchInterval?: number | false | ((data: Output<K> | undefined) => number | false);
};

/** One query for `useQueries`, made by `api.x.y.query(input)`. */
type QueryRequest<T> = {
  queryKey: unknown[];
  queryFn: (context: { signal: AbortSignal }) => Promise<T>;
  refetchInterval: number | false | undefined | ((query: { state: { data: T | undefined } }) => number | false);
};

/**
 * Helpers for one query procedure, generated into `api`:
 *
 * ```ts
 * const notes = api.notes.list.useQuery({ search });   // the data, never undefined
 * ```
 */
export function query<K extends QueryName>(name: K) {
  // `as string`: with no queries at all, K is `never` and has no methods.
  const path = (name as string).split(".");
  const request = (input: Input<K>, options?: QueryOptions<K>): QueryRequest<Output<K>> => {
    const interval = options?.refetchInterval;
    return {
      queryKey: [...path, input ?? null],
      queryFn: ({ signal }) => call(name, input, { signal }),
      refetchInterval: typeof interval === "function" ? (q) => interval(q.state.data) : interval,
    };
  };
  return {
    name,
    /**
     * Read data in a page or component. Suspends until it's loaded (the
     * page's loading.tsx shows meanwhile) and returns it, never undefined.
     * Errors go to the page's error.tsx; NOT_FOUND shows not-found.tsx.
     */
    useQuery: (input: Input<K>, options?: QueryOptions<K>): Output<K> => {
      try {
        return useSuspenseQuery(request(input, options)).data;
      } catch (thrown) {
        throw announce(thrown);
      }
    },
    /** The same query for `useQueries`, which loads several at once. */
    query: request,
    /** Call the procedure directly, outside React. */
    call: (input: Input<K>) => call(name, input),
  };
}

/**
 * Read several queries at once. Separate `useQuery` calls in one component
 * load one after another, a round trip each, because the first suspends:
 *
 * ```ts
 * const [note, stats] = useQueries(api.notes.get.query({ id }), api.notes.stats.query(null));
 * ```
 *
 * Suspends until all have loaded, then returns their data in order, never
 * undefined. The first one to fail shows its error at once. Errors, polling
 * and refetching work as with `useQuery`.
 */
export function useQueries<T extends unknown[]>(...queries: { [I in keyof T]: QueryRequest<T[I]> }): T {
  const { isReset } = useQueryErrorResetBoundary();
  const withoutData = () =>
    queries
      .map(({ queryKey }) => queryClient.getQueryCache().find({ queryKey }))
      .filter((query) => query !== undefined && query.state.data === undefined);
  // On its own, useSuspenseQueries throws an error only once every query has
  // answered. So look for one first (not after "Try again", which refetches it),
  // and suspend on a promise that also ends at the first failure.
  const failed = isReset() ? undefined : withoutData().find((query) => query?.state.status === "error");
  if (failed) throw failed.state.error;
  try {
    return useSuspenseQueries({ queries }).map((result) => result.data) as T;
  } catch (thrown) {
    throw thrown instanceof Promise ? announce(Promise.all(withoutData().map((query) => query?.promise))) : thrown;
  }
}

/**
 * Helpers for one mutation procedure, generated into `api`:
 *
 * ```ts
 * const create = api.notes.create.useMutation();
 * create.mutate({ title });        // create.isPending, create.error, create.data
 * ```
 *
 * After a mutation succeeds, every query on the page refetches, so it shows
 * fresh data without listing what changed. `onSuccess` runs first: navigate
 * away there (e.g. after a delete) and the old page isn't refetched.
 * Mutations that change the session (`auth.login`, `orgs.setActive`, ...) forget
 * all loaded data instead, before `onSuccess`: see `sessionChanged`.
 */
export function mutation<K extends MutationName>(name: K) {
  return {
    name,
    useMutation: (options?: { onSuccess?: (data: Output<K>, input: Input<K>) => unknown }) =>
      useTanstackMutation<Output<K>, RpcClientError, Input<K>>({
        mutationFn: (input) => call(name, input),
        onSuccess: async (data, input) => {
          const newSession = changesSession(name, input);
          if (newSession) sessionChanged();
          await options?.onSuccess?.(data, input);
          if (!newSession) await queryClient.invalidateQueries();
        },
      }),
    /** Call it directly (e.g. from an event handler), then refetch queries. */
    call: async (input: Input<K>): Promise<Output<K>> => {
      const out = await call(name, input);
      if (changesSession(name, input)) sessionChanged();
      else await queryClient.invalidateQueries();
      return out;
    },
  };
}

/** True if the error is an RPC error with the given code, e.g. `isRpcError(e, "CONFLICT")`. */
export function isRpcError(error: unknown, code?: RpcClientError["code"]): error is RpcClientError {
  return error instanceof RpcClientError && (code === undefined || error.code === code);
}
