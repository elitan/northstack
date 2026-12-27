import type { ErrorProps } from "northstack";

export default ({ error, retry }: ErrorProps) => (
  <>
    <h1>Failed: {error.message}</h1>
    <button onClick={retry}>Try again</button>
  </>
);
