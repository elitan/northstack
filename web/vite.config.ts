import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

// In development, Vite serves the UI with hot reload and proxies API calls to
// the Rust server on :3000. In production the Rust binary serves web/dist.
// The Rust server's port; `just dev` exports PORT from .env. (Declared here
// so the config doesn't need @types/node.)
declare const process: { env: Record<string, string | undefined> };
const api = `http://localhost:${process.env.PORT ?? 3000}`;

export default defineConfig({
  // `import { api, navigate } from "northstack"`: the generated client and router.
  // `import { Button } from "@/components/ui/button"`: shadcn/ui primitives.
  resolve: {
    alias: [
      { find: "northstack", replacement: "/northstack/index.ts" },
      { find: /^@\/(.*)/, replacement: "/$1" },
    ],
  },
  plugins: [
    tailwindcss(),
    react(),
  ],
  server: {
    strictPort: true,
    port: 5173,
    proxy: {
      "/rpc": api,
      "/events": api,
      "/files": api,
      "/auth": api,
      "/_admin": api,
      "/healthz": api,
    },
  },
  build: { outDir: "dist", emptyOutDir: true },
});
