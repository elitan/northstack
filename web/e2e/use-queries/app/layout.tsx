import { useRealtime, type LayoutProps } from "northstack";

export default function Layout({ children }: LayoutProps) {
  useRealtime();
  return (
    <>
      <a href="/three">three</a> <a href="/stats">stats</a> <a href="/list">list</a>
      <main>{children}</main>
    </>
  );
}
