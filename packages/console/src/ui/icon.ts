// Small line icons, drawn on a 24 by 24 grid in the colour of the text.
import type { Html } from "effect/ui/html";

const ART = {
  "arrow-right": "M5 12h14M13 6l6 6-6 6",
  "arrow-up": "M12 19V5M6 11l6-6 6 6",
  "arrow-down": "M12 5v14M6 13l6 6 6-6",
  sort: "M8 20V4M4 8l4-4 4 4M16 4v16M12 16l4 4 4-4",
  chevron: "M6 9l6 6 6-6",
  back: "M15 6l-6 6 6 6",
  menu: "M4 7h16M4 12h16M4 17h16",
  apps: "M4 4h6v6H4zM14 4h6v6h-6zM4 14h6v6H4zM14 14h6v6h-6z",
  overview: "M3 9h6v6H3zM15 3h6v6h-6zM15 15h6v6h-6zM9 12h3M15 6h-3v12h3",
  deploys: "M12 7v5l3 2M4 12a8 8 0 1 0 2.5-5.8M4 4v4h4",
  logs: "M4 6h16M4 12h16M4 18h10",
  metrics: "M4 4v16h16M8 14l4-5 3 3 5-6",
  instances: "M4 4h16v6H4zM4 14h16v6H4zM8 7v.1M8 17v.1",
  json: "M9 4C5 4 8 11 4 12c4 1 1 8 5 8M15 4c4 0 1 7 5 8-4 1-1 8-5 8",
  config: "M6 3h8l4 4v14H6zM9 12h6M9 16h6",
  warning: "M12 4 2.5 20h19zM12 10v4.5M12 17.4v.1",
} as const;

/**
 * What an {@link Icon} can draw.
 */
export type IconId = keyof typeof ART;

/**
 * A decorative icon; the caller sizes it with a class.
 */
export const Icon = <M>(h: Html.H<M>, id: IconId) =>
  h.svg
    .attrs({
      viewBox: "0 0 24 24",
      fill: "none",
      stroke: "currentColor",
      "stroke-width": "2",
      "stroke-linecap": "round",
      "stroke-linejoin": "round",
      "aria-hidden": "true",
    })
    .children(h.path.attr("d", ART[id]));
