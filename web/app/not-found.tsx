// Unknown URLs, notFound(), and NOT_FOUND errors from the API.
export default function NotFound() {
  return (
    <div className="flex flex-col items-center gap-3 py-16 text-center">
      <title>Not found · northstack</title>
      <h2 className="text-lg font-semibold">Not found</h2>
      <p className="text-sm text-muted-foreground">The page or item you're looking for doesn't exist.</p>
      <a
        href="/"
        className="inline-flex h-9 items-center justify-center rounded-md border border-input bg-background px-4 text-sm font-medium shadow-xs hover:bg-accent hover:text-accent-foreground"
      >
        Back to notes
      </a>
    </div>
  );
}
