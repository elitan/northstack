// "/notes/:id": one note. An unknown id (NOT_FOUND from the API) shows
// app/not-found.tsx automatically.
import { useState } from "react";
import { api, navigate, notFound, type Note, type PageProps } from "northstack";
import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { pollWhile, uncounted } from "../../components/poll";
import { PrioritySelect } from "../../components/priority";

export default function NotePage({ params }: PageProps<{ id: string }>) {
  if (!/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(params.id)) notFound();
  const note = api.notes.get.useQuery(
    { id: params.id },
    // Word count resets when the body changes: poll while the background job runs.
    { refetchInterval: (data) => pollWhile("note", uncounted(data && [data])) },
  );
  return (
    <div className="space-y-4">
      <title>{`${note.title} · northstack`}</title>
      <a href="/" className="inline-flex items-center text-sm text-muted-foreground hover:text-foreground">
        ← All notes
      </a>
      {/* key: reset the form when navigating to another note */}
      <EditNote key={note.id} note={note} />
    </div>
  );
}

function EditNote({ note }: { note: Note }) {
  const [title, setTitle] = useState(note.title);
  const [body, setBody] = useState(note.body);
  const [priority, setPriority] = useState(note.priority);
  const dirty = title !== note.title || body !== note.body || priority !== note.priority;

  const save = api.notes.update.useMutation();
  // Leave first, so the deleted note isn't refetched.
  const remove = api.notes.delete.useMutation({ onSuccess: () => navigate("/") });

  return (
    <Card>
      <CardContent className="pt-6">
        <form
          className="space-y-4"
          onSubmit={(e) => {
            e.preventDefault();
            save.mutate({ id: note.id, title, body: body !== note.body ? body : undefined, priority });
          }}
        >
          <Input value={title} onChange={(e) => setTitle(e.target.value)} aria-label="Title" />
          <Textarea value={body} onChange={(e) => setBody(e.target.value)} aria-label="Body" rows={8} />
          <p className="text-xs text-muted-foreground">
            {note.wordCount === null ? "Words not counted yet" : `${note.wordCount} words`} · updated{" "}
            {new Date(note.updatedAt).toLocaleString()}
          </p>
          <div className="flex flex-wrap items-center gap-2">
            <PrioritySelect value={priority} onChange={setPriority} />
            <Button type="submit" disabled={!dirty || save.isPending}>
              {save.isPending ? "Saving…" : "Save"}
            </Button>
            <Button
              type="button"
              variant="destructive"
              disabled={remove.isPending}
              onClick={() => remove.mutate({ id: note.id })}
            >
              {remove.isPending ? "Deleting…" : "Delete"}
            </Button>
            {save.isSuccess && !dirty && <span className="text-sm text-muted-foreground">Saved</span>}
            {(save.error ?? remove.error) && (
              <span className="text-sm text-destructive">{(save.error ?? remove.error)?.message}</span>
            )}
          </div>
        </form>
      </CardContent>
    </Card>
  );
}
