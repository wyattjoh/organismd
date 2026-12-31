import type { AppPage } from "./routes.ts";

// `bun run dev` shows every feature, on sample data. A build and the tests
// show only what organismd can fill.
const DEVELOPMENT = import.meta.env?.MODE === "development";

/**
 * Whether the Metrics page and cards show. organismd records no metrics yet,
 * so their figures are made up: set it to `true` once ORG-267 feeds them.
 */
export const SHOWS_METRICS = DEVELOPMENT;

/**
 * Whether the Logs page shows. organismd captures no log lines yet, so it
 * would stay empty: set it to `true` once ORG-194 does.
 */
export const SHOWS_LOGS = DEVELOPMENT;

/**
 * Whether an App's page can be opened.
 */
export const showsPage = (page: AppPage["_tag"]): boolean =>
  (page !== "AppMetrics" || SHOWS_METRICS) && (page !== "AppLogs" || SHOWS_LOGS);
