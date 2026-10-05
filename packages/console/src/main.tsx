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
import { ConsolePrototype, VARIANT_KEYS, type VariantKey } from "./prototype/console-prototype.tsx";

const rootRoute = createRootRoute({ component: Outlet });

/**
 * The search params the console route keeps: the prototype variant and the
 * selected App.
 */
export type ConsoleSearch = {
  variant: VariantKey;
  app: string | undefined;
};

/**
 * The console, `/`.
 */
export const consoleRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: "/",
  validateSearch: (search: Record<string, unknown>): ConsoleSearch => ({
    variant: VARIANT_KEYS.includes(search.variant as VariantKey)
      ? (search.variant as VariantKey)
      : VARIANT_KEYS[0]!,
    app: typeof search.app === "string" ? search.app : undefined,
  }),
  component: ConsolePrototype,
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
