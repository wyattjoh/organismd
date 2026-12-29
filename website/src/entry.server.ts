/// <reference types="effect/ui/html/HtmlServerViteDocument" />

import { layerHttp } from "effect/ui/html/HtmlServerHttp";
import { document } from "virtual:effect/ui/document";
import { App } from "./App.ts";
import { docPath, pages } from "./docs-nav.ts";
import { AppRoute } from "./routes.ts";

export const prerender = ["/", ...pages.map(({ slug }) => docPath(slug)), "/404"];

export default layerHttp(App, { routes: AppRoute, document, base: import.meta.env.BASE_URL });
