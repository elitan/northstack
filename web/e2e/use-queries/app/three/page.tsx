import { api, useQueries } from "northstack";

declare global {
  var renders: number;
}

export default function Three() {
  globalThis.renders = (globalThis.renders ?? 0) + 1;
  const [{ notes }, stats, note] = useQueries(
    api.notes.list.query({}),
    api.notes.stats.query(null),
    api.notes.get.query({ id: "1" }),
  );
  return <h1>{`${notes.length} listed, ${stats.total} in total, ${note.title}`}</h1>;
}
