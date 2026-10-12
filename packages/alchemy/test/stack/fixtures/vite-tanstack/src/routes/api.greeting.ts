import { createFileRoute } from "@tanstack/react-router";
import { env } from "../env.ts";

// PUT /api/greeting stores the body through the private backend.
export const Route = createFileRoute("/api/greeting")({
  server: {
    handlers: {
      PUT: async ({ request }) =>
        env.BACKEND.fetch("https://backend/", { method: "PUT", body: await request.text() }),
    },
  },
});
