import { api } from "northstack";

export default function Stats() {
  return <h1>{`${api.notes.stats.useQuery(null).total} in total`}</h1>;
}
