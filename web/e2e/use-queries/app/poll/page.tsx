import { api, useQueries } from "northstack";

/** The list polls forever, the stats until the total is 3, the note never. */
export default function Poll() {
  const [, stats, note] = useQueries(
    api.notes.list.query({}, { refetchInterval: 20 }),
    api.notes.stats.query(null, { refetchInterval: (data) => (data && data.total >= 3 ? false : 20) }),
    api.notes.get.query({ id: "1" }),
  );
  return <h1>{`${stats.total} in total, ${note.title}`}</h1>;
}
