import { api } from "northstack";

export default function List() {
  return <h1>{`${api.notes.list.useQuery({}).notes.length} listed`}</h1>;
}
