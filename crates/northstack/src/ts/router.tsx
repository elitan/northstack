// The folder router. Files in web/app/ become URLs, like Next.js:
//
//   app/page.tsx                 /
//   app/about/page.tsx           /about
//   app/notes/[id]/page.tsx      /notes/:id      (params.id)
//   app/(admin)/users/page.tsx   /users          ((group) folders don't appear in the URL)
//   app/layout.tsx               wraps every page below its folder
//   app/not-found.tsx            unknown URLs, notFound(), and NOT_FOUND from the API
//   app/error.tsx                any other error while rendering (gets { error, retry })
//   app/loading.tsx              shown while a page loads (after 100 ms; until then the old page stays)
//
// Plain <a href="/notes/1"> links navigate without a full page load.

import { QueryErrorResetBoundary } from "@tanstack/react-query";
import React, {
  Component,
  Suspense,
  createContext,
  startTransition,
  use,
  useContext,
  useEffect,
  useLayoutEffect,
  useState,
} from "react";
import { RpcClientError } from "./client";
import { announce, forgetFailedQueries, isStartingOver, queryClient, setArrivalHandler } from "./react";

type Comp = React.ComponentType<any>;
type PageModule = { default: Comp };
type Lazy = () => Promise<PageModule>;

/** Props every page receives. */
export type PageProps<Params extends Record<string, string> = Record<string, string>> = {
  params: Params;
  searchParams: Record<string, string | undefined>;
};

/** Props every layout receives. */
export type LayoutProps = { children: React.ReactNode; params: Record<string, string> };

/** Props of app/error.tsx. */
export type ErrorProps = { error: Error; retry: () => void };

const pageFiles = import.meta.glob("/app/**/page.tsx") as Record<string, Lazy>;
const layoutFiles = import.meta.glob("/app/**/layout.tsx", { eager: true }) as Record<string, { default: Comp }>;
const special = import.meta.glob(["/app/not-found.tsx", "/app/error.tsx", "/app/loading.tsx"], {
  eager: true,
}) as Record<string, { default: Comp }>;

// Each page's chunk is imported once. A failed import is kept until the user
// navigates or retries (rendering must see the same error), then forgotten.
const pageModules = new Map<Lazy, Promise<PageModule>>();
const failedPages = new Map<Lazy, unknown>(); // with their error
let clickedRetry: Lazy[] = []; // the user pressed "Try again" for these, and is still there

function importPage(page: Lazy): Promise<PageModule> {
  let module = pageModules.get(page);
  if (!module) {
    module = announce(
      page().catch(async (error) => {
        if (!(await reloadHelps(page))) throw error;
        location.reload();
        return forever;
      }),
    );
    module.catch((error) => failedPages.set(page, error));
    pageModules.set(page, module);
  }
  return module;
}

// It failed again after "Try again": a deploy removed the file, or Safari remembers
// that a file it imports failed. Only a new index.html helps, if there is one:
// without it the browser's own error page would replace ours.
async function reloadHelps(page: Lazy): Promise<boolean> {
  if (!clickedRetry.includes(page)) return false;
  const html = await fetch(location.href, { cache: "no-store", signal: AbortSignal.timeout(5000) }).catch(() => null);
  return !!html?.ok && clickedRetry.includes(page);
}

function forgetFailedPages(clicked = false): void {
  clickedRetry = clicked ? [...failedPages.keys()] : [];
  for (const page of failedPages.keys()) pageModules.delete(page);
  failedPages.clear();
}

type Route = { pattern: string[]; page: Lazy; layouts: Comp[] };

const isGroup = (dir: string) => /^\(.*\)$/.test(dir);

function layoutsFor(dirs: string[]): Comp[] {
  const chain: Comp[] = [];
  for (let i = 0; i <= dirs.length; i++) {
    const layout = layoutFiles[["/app", ...dirs.slice(0, i), "layout.tsx"].join("/")]?.default;
    if (layout) chain.push(layout);
  }
  return chain;
}

const routes: Route[] = Object.entries(pageFiles)
  .map(([file, page]) => {
    const dirs = file.replace(/^\/app\/?/, "").split("/").slice(0, -1);
    return { pattern: dirs.filter((d) => !isGroup(d)), page, layouts: layoutsFor(dirs) };
  })
  // Static segments win over parameters: /notes/new before /notes/[id].
  .sort((a, b) => {
    const score = (r: Route) => r.pattern.map((s) => (s.startsWith("[") ? "1" : "0")).join("");
    return score(a).localeCompare(score(b));
  });

function match(pathname: string): { route: Route; params: Record<string, string> } | null {
  let parts: string[];
  try {
    parts = pathname.split("/").filter(Boolean).map(decodeURIComponent);
  } catch {
    return null;
  }
  for (const route of routes) {
    if (route.pattern.length !== parts.length) continue;
    const params: Record<string, string> = {};
    const ok = route.pattern.every((seg, i) => {
      if (seg.startsWith("[")) {
        params[seg.slice(1, -1)] = parts[i]!; // same length as the pattern
        return true;
      }
      return seg === parts[i];
    });
    if (ok) return { route, params };
  }
  return null;
}

// Start on the first page's chunk now, not once React has rendered.
const firstPage = match(location.pathname)?.route.page;
if (firstPage) importPage(firstPage);

// --- location ----------------------------------------------------------------

/** Called after the URL changed. `toTop`: the new page starts at the top. */
type Listener = (toTop: boolean) => void;
const listeners = new Set<Listener>();
const notify = (toTop: boolean) => listeners.forEach((l) => l(toTop));
const subscribe = (l: Listener) => {
  const onPopState = () => l(false); // back/forward: the browser restores the scroll position
  listeners.add(l);
  addEventListener("popstate", onPopState);
  return () => {
    listeners.delete(l);
    removeEventListener("popstate", onPopState);
  };
};
const currentUrl = () => location.pathname + location.search;

function splitUrl(url: string): { pathname: string; search: string } {
  const i = url.indexOf("?");
  return i === -1 ? { pathname: url, search: "" } : { pathname: url.slice(0, i), search: url.slice(i) };
}

/** Go to another page without a full reload. `navigate("?q=milk")` changes only the search. */
export function navigate(href: string, options?: { replace?: boolean }): void {
  const url = new URL(href, location.href);
  if (url.origin !== location.origin) {
    location.href = url.href;
    return;
  }
  // Going to the current URL again (a double click) doesn't add a history entry, as in a browser.
  history[options?.replace || url.href === location.href ? "replaceState" : "pushState"](null, "", url);
  notify(!options?.replace && !url.hash);
}

const UrlContext = createContext<string | null>(null);

/** The current path, e.g. "/notes/1". */
export function usePathname(): string {
  return splitUrl(useContext(UrlContext) ?? currentUrl()).pathname;
}

/** The current search params (?q=milk). Change them with navigate("?q=..."). */
export function useSearchParams(): URLSearchParams {
  return new URLSearchParams(splitUrl(useContext(UrlContext) ?? currentUrl()).search);
}

const ParamsContext = createContext<Record<string, string>>({});

/** The current route's params, e.g. { id: "1" } for app/notes/[id]/page.tsx. */
export function useParams<P extends Record<string, string> = Record<string, string>>(): P {
  return useContext(ParamsContext) as P;
}

// --- errors --------------------------------------------------------------------

class NotFoundError extends Error {}

/** Show app/not-found.tsx instead of the current page. */
export function notFound(): never {
  throw new NotFoundError("not found");
}

const isNotFound = (e: unknown) =>
  e instanceof NotFoundError || (e instanceof RpcClientError && e.code === "NOT_FOUND");
const isUnauthorized = (e: unknown) => e instanceof RpcClientError && e.code === "UNAUTHORIZED";
const hasLoginRoute = routes.some((r) => r.pattern.length === 1 && r.pattern[0] === "login");

function RedirectToLogin() {
  const pathname = usePathname();
  useEffect(() => {
    if (pathname !== location.pathname) return; // already on the way to another page
    // The session is over: whoever logs in next must not see what it loaded.
    queryClient.removeQueries({ type: "inactive" });
    const next = location.pathname + location.search;
    const href = next && next !== "/" ? `/login?next=${encodeURIComponent(next)}` : "/login";
    navigate(href, { replace: true });
  }, [pathname]);
  return null;
}

const DefaultNotFound = () => <h1>Not found</h1>;
const DefaultError = ({ error, retry }: ErrorProps) => (
  <div>
    <h1>Something went wrong</h1>
    <p>{error.message}</p>
    <button onClick={retry}>Try again</button>
  </div>
);
const NotFoundPage = special["/app/not-found.tsx"]?.default ?? DefaultNotFound;
const ErrorPage = special["/app/error.tsx"]?.default ?? DefaultError;
const LoadingPage = special["/app/loading.tsx"]?.default ?? (() => null);

type BoundaryProps = {
  children: React.ReactNode;
  pathname: string;
  reset: () => void;
  /** Around the page: it has to wait. Keep what's on screen (true) or show loading.tsx? */
  hold?: (onScreen: boolean) => boolean;
  /** Around the layouts: one of them has to wait. */
  onWait?: () => void;
};
type BoundaryState = { error: unknown; pathname: string };

/** The error and loading states of the page, or of the layouts around it. */
class Boundary extends Component<BoundaryProps, BoundaryState> {
  state: BoundaryState = { error: null, pathname: this.props.pathname };
  onScreen = { current: false };
  // Not while the user is leaving: that would interrupt React's work on the next page.
  tryAgain = () => void (this.props.pathname === location.pathname && this.forceUpdate());
  static getDerivedStateFromError(error: unknown) {
    return { error };
  }
  static getDerivedStateFromProps({ pathname }: BoundaryProps, state: BoundaryState) {
    return pathname === state.pathname ? null : { error: null, pathname };
  }
  componentDidMount() {
    this.onScreen.current = true;
    addEventListener("online", this.onOnline);
  }
  componentWillUnmount() {
    removeEventListener("online", this.onOnline);
  }
  onOnline = () => {
    if ([...failedPages.values()].includes(this.state.error)) this.retry(false);
  };
  retry = (clicked: boolean) => {
    forgetFailedPages(clicked);
    this.props.reset();
    this.setState({ error: null });
  };
  render() {
    const { error } = this.state;
    if (error === null) {
      const { hold, onWait } = this.props;
      const fallback = hold ? <Fallback onScreen={this.onScreen} hold={hold} /> : <LayoutsFallback onWait={onWait} />;
      const shown = <>{fallback}<Waiting tryAgain={this.tryAgain} /></>;
      return <Suspense fallback={shown}>{this.props.children}</Suspense>;
    }
    if (isNotFound(error)) return <NotFoundPage />;
    if (isUnauthorized(error) && hasLoginRoute && this.props.pathname !== "/login") {
      return <RedirectToLogin />;
    }
    // An error page that retries by itself must not reload over and over.
    const retry = () => this.retry(!!navigator.userActivation?.isActive);
    return <ErrorPage error={error instanceof Error ? error : new Error(String(error))} retry={retry} />;
  }
}

// React holds content back until 300 ms after a fallback appeared, but only when
// it tries again by itself because a promise resolved. An ordinary update isn't
// held. So the boundaries that show loading.tsx update when something arrives.
const waiting = new Set<() => void>();
let arrivals = 0;
setArrivalHandler(() => {
  arrivals++;
  waiting.forEach((tryAgain) => tryAgain());
});

/** On screen together with loading.tsx. */
function Waiting({ tryAgain }: { tryAgain: () => void }) {
  const before = arrivals;
  useLayoutEffect(() => {
    waiting.add(tryAgain);
    if (arrivals !== before) tryAgain(); // it arrived while React was rendering
    return () => void waiting.delete(tryAgain);
  }, [tryAgain]);
  return null;
}

const forever = new Promise<never>(() => {});

// A page on screen that has to wait (say, for a query with new input) shows
// loading.tsx here. A page that isn't on screen yet must not: once React has
// shown a fallback, it holds the finished content back until 300 ms have passed.
// Suspending the fallback too makes React keep what's on screen instead, and
// useNavigation shows loading.tsx if it takes long. (Thrown, not use(): React
// must give this render up and start again when the page's own promise resolves.)
function Fallback({ onScreen, hold }: { onScreen: { current: boolean }; hold: (onScreen: boolean) => boolean }) {
  if (!isStartingOver() && !layoutsHidden && hold(onScreen.current)) throw forever;
  return <LoadingPage />;
}

let layoutsHidden = false;

// Layouts that load data keep what's on screen while they wait, except after a
// session change: that's the previous user's or organization's. While they're
// hidden, the page in them must not be held: React would never try it again.
function LayoutsFallback({ onWait }: { onWait?: () => void }) {
  useLayoutEffect(() => {
    layoutsHidden = true;
    return () => void (layoutsHidden = false);
  }, []);
  onWait?.();
  if (!isStartingOver() && !layoutsHidden) throw forever;
  return <LoadingPage />;
}

// --- rendering -------------------------------------------------------------------

/** How long a navigation keeps the old page before loading.tsx replaces it. */
const HOLD_MS = 100;

function RoutePage({ page, ...props }: { page: Lazy } & PageProps) {
  const Page = use(importPage(page)).default;
  return <Page {...props} />;
}

/** Runs `onShow` when `path` appears, before the effects of the page after it (so autoFocus can still scroll). */
function OnShow({ path, onShow }: { path: string; onShow: (path: string) => void }) {
  useLayoutEffect(() => onShow(path), [path, onShow]);
  return null;
}

/** Rendered last: what comes before it is done, or waits in a <Suspense> of the app's own. */
function End({ onEnd }: { onEnd: () => void }) {
  onEnd();
  return null;
}

function useNavigation() {
  // The page on screen (null until the first one is ready). It changes in a
  // transition, so React keeps the old page until the new one has its code and data.
  const [url, setUrl] = useState(() => (firstPage ? null : currentUrl()));
  // The page loading.tsx stands in for, until `url` catches up.
  const [loadingUrl, setLoadingUrl] = useState<string | null>(currentUrl);
  const [nav] = useState(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let holdUntil: number | null = null; // null: the hold is over, or there is none
    let blocked = false; // React can't get to the new page, or can't finish it
    let rendering = false; // React has started on the new page, and it hasn't had to wait
    let shownPath: string | null = null;
    let scrollToTop = false;

    const startTimer = (ms: number) => {
      clearTimeout(timer);
      timer = setTimeout(() => {
        holdUntil = null;
        // A transition waits for every async React action in progress (a form
        // action, say), and starts over whenever a store the old page reads
        // changes. The user shouldn't wait: change the page without one.
        if (blocked) showPage();
        else setLoadingUrl(currentUrl());
      }, ms);
    };
    const showPage = () => {
      setUrl(currentUrl());
      setLoadingUrl(null);
    };
    const go = () => startTransition(showPage);
    return {
      // The hold only runs out while the page waits: showing loading.tsx while
      // React renders the page would interrupt that and start it over.
      onRender: () => {
        clearTimeout(timer);
        if (holdUntil === null) return;
        blocked = rendering && performance.now() > holdUntil; // started over, and out of time
        if (blocked) startTimer(0);
        rendering = true;
      },
      /** The page has to wait. Returns false if it's on screen already, or it's too late to keep the old one. */
      hold: (onScreen: boolean) => {
        if (onScreen) return false;
        if (holdUntil !== null) {
          blocked = rendering = false;
          startTimer(holdUntil - performance.now());
        }
        return !blocked;
      },
      /** React got as far as it can, or a layout has to wait: the next render isn't React starting over. */
      onWait: () => {
        if (holdUntil !== null) blocked = rendering = false;
      },
      /** `path` is on screen now, as the page or as loading.tsx. */
      onShow: (path: string) => {
        shownPath = path;
        if (scrollToTop) scrollTo(0, 0);
        scrollToTop = false;
      },
      start: () => {
        go();
        const unsubscribe = subscribe((toTop) => {
          const samePath = location.pathname === shownPath;
          if (toTop && samePath) scrollTo(0, 0);
          scrollToTop = toTop && !samePath;
          forgetFailedPages();
          if (!samePath) forgetFailedQueries();
          // New search params keep the page, however long they take. A page left
          // in a mutation's onSuccess goes at once: its queries refetch next, and
          // may be about something that was just deleted.
          holdUntil = samePath ? null : performance.now() + (queryClient.isMutating() ? 0 : HOLD_MS);
          blocked = !samePath;
          rendering = false;
          if (samePath) clearTimeout(timer);
          else startTimer(HOLD_MS);
          go();
        });
        return () => {
          clearTimeout(timer);
          unsubscribe();
        };
      },
    };
  });
  useLayoutEffect(nav.start, [nav]);
  nav.onRender();

  const loading = loadingUrl !== null && loadingUrl !== url;
  return { url: loading ? loadingUrl : url!, loading, nav };
}

function Router() {
  const { url, loading, nav } = useNavigation();
  const { pathname, search } = splitUrl(url);
  const m = match(pathname);
  const params = m?.params ?? {};
  const searchParams = Object.fromEntries(new URLSearchParams(search));

  // A const: the render function below runs later, after `node` has been wrapped in layouts.
  const page = loading ? (
    <LoadingPage />
  ) : (
    <QueryErrorResetBoundary>
      {({ reset }) => (
        <Boundary key={pathname} pathname={pathname} reset={reset} hold={nav.hold}>
          {m ? <RoutePage page={m.route.page} params={params} searchParams={searchParams} /> : <NotFoundPage />}
        </Boundary>
      )}
    </QueryErrorResetBoundary>
  );
  // React gets to the page once its layouts have their data. Load its code meanwhile.
  const onLayoutWait = () => {
    nav.onWait();
    if (m) importPage(m.route.page);
  };
  let node: React.ReactNode = page;
  for (const Layout of [...(m?.route.layouts ?? layoutsFor([]))].reverse()) {
    node = <Layout params={params}>{node}</Layout>;
  }
  return (
    <UrlContext.Provider value={url}>
      <ParamsContext.Provider value={params}>
        <OnShow path={pathname} onShow={nav.onShow} />
        <QueryErrorResetBoundary>
          {({ reset }) => (
            <Boundary pathname={pathname} reset={reset} onWait={onLayoutWait}>
              {node}
            </Boundary>
          )}
        </QueryErrorResetBoundary>
        <End onEnd={nav.onWait} />
      </ParamsContext.Provider>
    </UrlContext.Provider>
  );
}

/** Clicks on same-origin <a href> navigate in the app instead of reloading. */
function interceptLinks() {
  document.addEventListener("click", (e) => {
    const a = (e.target as Element | null)?.closest?.("a");
    if (!a || !a.href || a.target || a.hasAttribute("download") || a.origin !== location.origin) return;
    if (a.pathname === location.pathname && a.search === location.search && a.hash) return;
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    navigate(a.href);
  });
}

export { Router, interceptLinks };
