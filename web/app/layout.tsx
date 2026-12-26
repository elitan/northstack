// The root layout: wraps every page. Pages render inside {children}.
import "./styles.css";
import { usePathname, useRealtime, type LayoutProps } from "northstack";
import { cn } from "@/lib/utils";

export default function RootLayout({ children }: LayoutProps) {
  const realtime = useRealtime();
  const pathname = usePathname();
  const navClass = (href: string) =>
    cn(
      "rounded-md px-2.5 py-1.5 text-sm font-medium transition-colors",
      pathname === href
        ? "bg-accent text-accent-foreground"
        : "text-muted-foreground hover:bg-accent/60 hover:text-foreground",
    );

  return (
    <div className="min-h-screen bg-background text-foreground" data-realtime={realtime}>
      <header className="sticky top-0 z-10 border-b border-border bg-background/85 backdrop-blur">
        <nav className="mx-auto flex h-14 max-w-2xl items-center gap-1 px-4">
          <a href="/" className="mr-4 font-semibold tracking-tight text-foreground">
            northstack
          </a>
          <a href="/" className={navClass("/")}>
            Notes
          </a>
          <a href="/about" className={navClass("/about")}>
            About
          </a>
        </nav>
      </header>
      <main className="mx-auto max-w-2xl px-4 py-8">{children}</main>
    </div>
  );
}
