import { api } from "northstack";

export default function Single() {
  return <h1>{api.notes.get.useQuery({ id: "1" }).title}</h1>;
}
