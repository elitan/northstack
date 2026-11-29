// Any other error while a page renders or loads data. "Try again" refetches.
import type { ErrorProps } from "northstack";
import { Button } from "@/components/ui/button";

export default function ErrorPage({ error, retry }: ErrorProps) {
  return (
    <div className="flex flex-col items-center gap-3 py-16 text-center">
      <h2 className="text-lg font-semibold">Something went wrong</h2>
      <p className="text-sm text-destructive">{error.message}</p>
      <Button variant="outline" onClick={retry}>
        Try again
      </Button>
    </div>
  );
}
