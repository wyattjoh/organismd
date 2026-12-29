import type { Html } from "effect/ui/html";
import type { Variant } from "./routes.ts";

// PROTOTYPE: flips between the three homepages. Delete with the losing variants.
export const showSwitcher = import.meta.env.DEV || import.meta.env.VITE_PROTOTYPE === "1";

const names: Record<Variant, string> = { A: "The dish", B: "Picture book", C: "Sticker sheet" };
const order = ["A", "B", "C"] as const;

export const step = (variant: Variant, by: 1 | -1): Variant =>
  order[(order.indexOf(variant) + by + order.length) % order.length]!;

export const PrototypeSwitcher = <M>(
  h: Html.H<M>,
  options: { readonly variant: Variant; readonly turned: (by: 1 | -1) => M },
) =>
  h.nav.class("switcher").attr("aria-label", "Prototype variants").children(
    h.button
      .attrs({ type: "button", "aria-label": "Previous variant" })
      .on("click", options.turned(-1))
      .children("←"),
    h.span.attr("aria-live", "polite").children(`${options.variant} (${names[options.variant]})`),
    h.button
      .attrs({ type: "button", "aria-label": "Next variant" })
      .on("click", options.turned(1))
      .children("→"),
  );
