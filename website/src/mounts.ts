import { Effect } from "effect";
import { Component, Mount } from "effect/ui";

/** Shows the page once the app has drawn the variant in the URL (see index.html). */
export const ShowPage = Mount.make("ShowPage", {}, () =>
  Effect.sync(() => {
    requestAnimationFrame(() => document.documentElement.classList.remove("switching"));
  }).pipe(Effect.as(Component.noop)),
);
