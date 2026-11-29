// "/about": a static page, no data.
export default function About() {
  return (
    <div className="space-y-3">
      <title>About · northstack</title>
      <h1 className="text-2xl font-semibold tracking-tight">About</h1>
      <p className="text-sm text-muted-foreground leading-relaxed">
        A static page. Add a folder with a{" "}
        <code className="rounded bg-muted px-1.5 py-0.5 font-mono text-xs text-foreground">page.tsx</code> under{" "}
        <code className="rounded bg-muted px-1.5 py-0.5 font-mono text-xs text-foreground">web/app/</code> and it
        becomes a URL.
      </p>
    </div>
  );
}
