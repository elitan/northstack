// Only typechecked: what `useQueries` returns for the client gen-ts generates.
import { api, useQueries, type ListNotesOutput, type Note, type NoteStats } from "northstack";

type Equal<A, B> = (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;
const isTrue = <T extends true>(_?: T) => {};

export function Types() {
  const all = useQueries(
    api.notes.list.query({ search: "milk" }, { refetchInterval: (data) => (data?.notes.length ? false : 250) }),
    api.notes.stats.query(null, { refetchInterval: 5000 }),
    api.notes.get.query({ id: "1" }),
  );
  isTrue<Equal<typeof all, [ListNotesOutput, NoteStats, Note]>>();

  const many = useQueries(...["1", "2"].map((id) => api.notes.get.query({ id })));
  isTrue<Equal<typeof many, Note[]>>();

  // @ts-expect-error the first result is the list, not the stats
  all[0].total;
  // @ts-expect-error two queries, so there is no third result
  useQueries(api.notes.stats.query(null), api.notes.list.query({}))[2];
  // @ts-expect-error the input has the wrong type
  useQueries(api.notes.get.query({ id: 1 }));
  // @ts-expect-error the interval's data is this query's own
  useQueries(api.notes.stats.query(null, { refetchInterval: (data) => (data?.notes ? 250 : false) }));
  // @ts-expect-error a mutation isn't a query
  useQueries(api.notes.create.query({ title: "x" }));
  // @ts-expect-error `useQuery` returns data, not a query
  useQueries(api.notes.stats.useQuery(null));
}
