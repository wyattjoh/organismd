// Copying text the console shows, with a word on how it went.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { Command, Component, Subscription, UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";

/**
 * What a copy control hears: the click, how it went, and its word's time being up.
 */
export const CopyMessage = UiSchema.TaggedEnum({
  ClickedCopy: {},
  SucceededCopyText: {},
  FailedCopyText: {},
  ElapsedResult: {},
});

// Copies through a selection, which works where the clipboard API is missing
// (a page served over plain HTTP) or refused.
const copySelected = (text: string): boolean => {
  const field = document.createElement("textarea");
  field.value = text;
  field.style.position = "fixed";
  field.style.opacity = "0";
  const focused = document.activeElement;
  document.body.append(field);
  field.select();
  const copied = document.execCommand("copy");
  field.remove();
  if (focused instanceof HTMLElement) focused.focus();
  return copied;
};

/**
 * Writes text to the clipboard.
 */
export class CopyText extends Command.Service<CopyText>()(
  "@wyattjoh/organism-console/ui/copy/CopyText",
  {
    args: { text: Schema.String },
    success: CopyMessage,
  },
) {
  /** Uses the browser's own clipboard. */
  static readonly layer = this.toLayer(({ text }) =>
    Effect.tryPromise(() => navigator.clipboard.writeText(text)).pipe(
      Effect.catch(() => Effect.try(() => copySelected(text)).pipe(Effect.filterOrFail(Boolean))),
      Effect.match({
        onSuccess: () => CopyMessage.SucceededCopyText(),
        onFailure: () => CopyMessage.FailedCopyText(),
      }),
    ),
  );
}

const CopyModel = Schema.Struct({
  result: Schema.Literals(["idle", "copied", "failed"]),
  /** Counts results, so each is shown for its full time. */
  results: Schema.Number,
});

const WORDS = { idle: "Copy", copied: "Copied", failed: "Couldn't copy" };

const define = <Name extends string>(name: Name) =>
  Html.component({
    name,
    props: Schema.Struct({ text: Schema.String, label: Schema.String }),
    model: CopyModel,
    message: CopyMessage,
  });

const behaviour = {
  init: () => ({ result: "idle" as const, results: 0 }),
  subscriptions: ({ model }: { readonly model: typeof CopyModel.Type }) =>
    model.result === "idle"
      ? []
      : [
          Subscription.make("result", model.results, () =>
            Stream.fromEffect(Effect.as(Effect.sleep("2 seconds"), CopyMessage.ElapsedResult())),
          ),
        ],
};

/**
 * A button that copies `text`, named for the `label` it copies.
 */
export const CopyButtonNoDeps = define("CopyButton").make({
  ...behaviour,
  update: {
    ClickedCopy: ($) => $.run(CopyText.make({ text: $.props.text })),
    SucceededCopyText: ($) => $.evolve({ result: "copied", results: (n) => n + 1 }),
    FailedCopyText: ($) => $.evolve({ result: "failed", results: (n) => n + 1 }),
    ElapsedResult: ($) => $.evolve({ result: "idle" }),
  },
  view: (h, { result }) =>
    h.button
      .attrs({ type: "button", "aria-label": `Copy ${h.props.label}` })
      .on("click", CopyMessage.ClickedCopy())
      .class(
        "h-8 cursor-pointer rounded-[6px] border border-edge bg-canvas px-3 text-[12px] transition-colors hover:text-soft",
        result === "failed" ? "text-err" : "text-ink",
      )
      .children(h.span.attr("aria-live", "polite").children(WORDS[result])),
});

/**
 * {@link CopyButtonNoDeps} on the browser's clipboard.
 */
export const CopyButton = CopyButtonNoDeps.pipe(Component.provide(CopyText.layer));

/**
 * A long identifier cut to the room it has: its full text shows on hover,
 * and a click copies it.
 */
export const CopyValueNoDeps = define("CopyValue").make({
  ...behaviour,
  update: {
    ClickedCopy: ($) => $.run(CopyText.make({ text: $.props.text })),
    SucceededCopyText: ($) => $.evolve({ result: "copied", results: (n) => n + 1 }),
    FailedCopyText: ($) => $.evolve({ result: "failed", results: (n) => n + 1 }),
    ElapsedResult: ($) => $.evolve({ result: "idle" }),
  },
  view: (h, { result }) =>
    h.button
      .attrs({
        type: "button",
        title: `${h.props.text}\nClick to copy`,
        "aria-label": `Copy ${h.props.label} ${h.props.text}`,
      })
      .on("click", CopyMessage.ClickedCopy())
      .class(
        "max-w-[16ch] min-w-0 cursor-pointer truncate font-mono text-[12px] decoration-edge underline-offset-4 transition-colors hover:text-soft hover:underline",
        result === "failed" ? "text-err" : "text-ink",
      )
      .children(
        h.span
          .attr("aria-live", "polite")
          .children(result === "idle" ? h.props.text : WORDS[result]),
      ),
});

/**
 * {@link CopyValueNoDeps} on the browser's clipboard.
 */
export const CopyValue = CopyValueNoDeps.pipe(Component.provide(CopyText.layer));
