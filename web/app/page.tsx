// "/": the notes list. Filters live in the URL (?q=milk&status=done), so they
// survive reloads and can be shared.
import { useEffect, useState } from "react";
import { api, navigate, useQueries, type NotePriority, type PageProps } from "northstack";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Select } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { cn } from "@/lib/utils";
import { pollWhile, uncounted } from "./components/poll";
import { PrioritySelect } from "./components/priority";

export default function NotesPage({ searchParams }: PageProps) {
  const status = searchParams.status;
  // Both load at once. Word counts are filled in by a background job: poll for a while.
  const [{ notes }, stats] = useQueries(
    api.notes.list.query(
      { search: searchParams.q, done: status === undefined ? undefined : status === "done" },
      { refetchInterval: (data) => pollWhile("list", uncounted(data?.notes)) },
    ),
    api.notes.stats.query(null, {
      refetchInterval: (data) => pollWhile("stats", data?.uncounted ? `${data.uncounted} of ${data.total}` : ""),
    }),
  );

  return (
    <div className="space-y-6">
      <title>Notes · northstack</title>
      <div className="space-y-1">
        <h1 className="text-2xl font-semibold tracking-tight">Notes</h1>
        <p className="text-sm text-muted-foreground">
          {stats.total} notes · {stats.done} done · {stats.words} words
        </p>
      </div>

      <CreateNote />
      <Filters q={searchParams.q ?? ""} status={status ?? "all"} />

      {notes.length > 0 ? (
        <ul className="divide-y divide-border overflow-hidden rounded-lg border border-border bg-card shadow-xs">
          {notes.map((note) => (
            <li
              key={note.id}
              className={cn(
                "flex items-center gap-3 px-4 py-3 transition-colors hover:bg-muted/50",
                note.done && "done",
              )}
            >
              <ToggleDone id={note.id} done={note.done} />
              <a
                href={`/notes/${note.id}`}
                className={cn(
                  "min-w-0 flex-1 truncate text-sm font-medium text-foreground hover:underline",
                  note.done && "text-muted-foreground line-through",
                )}
              >
                {note.title}
              </a>
              {note.priority !== "normal" && (
                <Badge variant={note.priority === "high" ? "destructive" : "secondary"}>
                  {note.priority}
                </Badge>
              )}
              <span className="shrink-0 text-xs tabular-nums text-muted-foreground">
                {note.wordCount === null ? "not counted yet" : `${note.wordCount} words`}
              </span>
            </li>
          ))}
        </ul>
      ) : (
        <Card>
          <CardContent className="py-8 text-center text-sm text-muted-foreground">
            No notes match.
          </CardContent>
        </Card>
      )}
    </div>
  );
}

/** Set one search param, keeping the others: "?q=milk" -> "?q=milk&status=done". */
function withParam(name: string, value: string | undefined): string {
  const params = new URLSearchParams(location.search);
  if (value) params.set(name, value);
  else params.delete(name);
  const qs = params.toString();
  return qs ? `?${qs}` : location.pathname;
}

function Filters({ q, status }: { q: string; status: string }) {
  // Keep typing snappy: local state, then update the URL after a pause.
  const [text, setText] = useState(q);
  const [prevQ, setPrevQ] = useState(q);
  if (q !== prevQ) {
    setPrevQ(q);
    if (text.trim() !== q) setText(q);
  }
  useEffect(() => {
    if (text.trim() === q) return;
    const id = setTimeout(() => navigate(withParam("q", text.trim() || undefined), { replace: true }), 250);
    return () => clearTimeout(id);
  }, [text, q]);

  return (
    <div className="flex items-center gap-2">
      <Input
        placeholder="Search…"
        value={text}
        onChange={(e) => setText(e.target.value)}
        aria-label="Search notes"
        className="flex-1"
      />
      <Select
        value={status}
        onChange={(e) => navigate(withParam("status", e.target.value === "all" ? undefined : e.target.value))}
        aria-label="Filter"
      >
        <option value="all">All</option>
        <option value="open">Open</option>
        <option value="done">Done</option>
      </Select>
    </div>
  );
}

function CreateNote() {
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const [priority, setPriority] = useState<NotePriority>("normal");
  const create = api.notes.create.useMutation({
    onSuccess: () => {
      setTitle("");
      setBody("");
      setPriority("normal");
    },
  });

  return (
    <Card>
      <CardContent className="pt-5">
        <form
          className="space-y-3"
          onSubmit={(e) => {
            e.preventDefault();
            create.mutate({ title, body, priority });
          }}
        >
          <Input
            placeholder="Title"
            value={title}
            onChange={(e) => setTitle(e.target.value)}
            aria-label="Title"
          />
          <Textarea
            placeholder="Write something…"
            value={body}
            onChange={(e) => setBody(e.target.value)}
            aria-label="Body"
          />
          <div className="flex flex-wrap items-center gap-2">
            <PrioritySelect value={priority} onChange={setPriority} />
            <Button type="submit" disabled={create.isPending}>
              {create.isPending ? "Saving…" : "Add note"}
            </Button>
            {create.error && <span className="text-sm text-destructive">{create.error.message}</span>}
          </div>
        </form>
      </CardContent>
    </Card>
  );
}

function ToggleDone({ id, done }: { id: string; done: boolean }) {
  const update = api.notes.update.useMutation();
  // Optimistic: show the requested state while the update is in flight.
  const checked = update.isPending && update.variables?.done !== undefined ? update.variables.done : done;
  return (
    <input
      type="checkbox"
      checked={checked}
      onChange={(e) => update.mutate({ id, done: e.target.checked })}
      aria-label="Done"
      className="size-4 cursor-pointer rounded border-input accent-primary"
    />
  );
}
