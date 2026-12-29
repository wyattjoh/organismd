import { Effect } from "effect";
import { Command, Component } from "effect/ui";

/**
 * Swaps dark and light, and remembers the choice for index.html to apply before
 * the next visit's first paint. The theme lives on `<html>`, not in the Model,
 * so the prerendered page fits either one.
 */
export const SwapTheme = Command.make("SwapTheme", {}, () =>
  Effect.sync(() => {
    const root = document.documentElement;
    const light = root.dataset.theme !== "light";
    if (light) root.dataset.theme = "light";
    else delete root.dataset.theme;
    document
      .querySelector("meta[name=theme-color]")
      ?.setAttribute("content", light ? "#f3f2f6" : "#0c0c0f");
    try {
      localStorage.setItem("theme", light ? "light" : "dark");
    } catch {
      // Storage may be blocked. The theme then lasts until the page closes.
    }
  }).pipe(Effect.as(Component.noop)),
);
