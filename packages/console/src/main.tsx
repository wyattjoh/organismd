import "./styles.css";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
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
 * The search params the console route keeps: the selected App.
 */
export type ConsoleSearch = {
  app: string | undefined;
};

/**
 * The console, `/`.
 */
export const consoleRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/",
  validateSearch: (search: Record<string, unknown>): ConsoleSearch => ({
    app: typeof search.app === "string" ? search.app : undefined,
  }),
  component: Console,
});

const router = createRouter({ routeTree: rootRoute.addChildren([consoleRoute]) });

declare module "@tanstack/react-router" {
  interface Register {
    router: typeof router;
  }
}

const queryClient = new QueryClient();

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <QueryClientProvider client={queryClient}>
      <Tooltip.Provider delayDuration={200}>
        <RouterProvider router={router} />
      </Tooltip.Provider>
    </QueryClientProvider>
  </StrictMode>,
);
