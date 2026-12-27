import { api, useQueries } from "northstack";

export default function Twice() {
  const [a, b] = useQueries(api.notes.stats.query(null), api.notes.stats.query(null));
  return <h1>{`${a.total} and ${b.total}`}</h1>;
}
