import react from "@vitejs/plugin-react";
import rsc from "@vitejs/plugin-rsc";
import { defineConfig } from "vite";

// React Router RSC wired directly on @vitejs/plugin-rsc, as Alchemy's
// example does: the Worker is the `rsc` environment, and it loads the `ssr`
// environment's `worker-ssr` input on demand.
export default defineConfig({
  plugins: [
    react(),
    rsc({
      serverHandler: false,
      entries: {
        client: "./react-router-vite/entry.browser.tsx",
        ssr: "./react-router-vite/entry.ssr.tsx",
        rsc: "./react-router-vite/entry.worker.tsx",
      },
    }),
  ],
  environments: {
    rsc: {
      build: {
        rollupOptions: { input: { "entry.worker": "./react-router-vite/entry.worker.tsx" } },
      },
    },
    ssr: {
      build: {
        rollupOptions: { input: { "worker-ssr": "./react-router-vite/worker-ssr.tsx" } },
      },
    },
  },
  optimizeDeps: {
    include: ["react-router", "react-router/internal/react-server-client"],
  },
});
