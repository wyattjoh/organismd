import "./styles.css";
import {
  createRootRoute,
  createRoute,
  createRouter,
  Outlet,
  RouterProvider,
} from "@tanstack/react-router";
import { Tooltip } from "radix-ui";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { Console } from "./console.tsx";

const rootRoute = createRootRoute({ component: Outlet });

/**
 * The search params the console route keeps: the selected App and Worker.
 */
export type ConsoleSearch = {
  app: string | undefined;
  worker: string | undefined;
};

/**
 * The console, `/`.
 */
export const consoleRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/",
  validateSearch: (search: Record<string, unknown>): ConsoleSearch => ({
    app: typeof search.app === "string" ? search.app : undefined,
    worker: typeof search.worker === "string" ? search.worker : undefined,
  }),
  component: Console,
});

const router = createRouter({ routeTree: rootRoute.addChildren([consoleRoute]) });

declare module "@tanstack/react-router" {
  interface Register {
    router: typeof router;
  }
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <Tooltip.Provider delayDuration={200}>
      <RouterProvider router={router} />
    </Tooltip.Provider>
  </StrictMode>,
);
