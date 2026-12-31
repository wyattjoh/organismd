// An App's JSON pages: its status and committed config as the console received
// them, highlighted and ready to copy.
import type { Html } from "effect/ui/html";
import { configNotice, type ConfigState } from "./data.ts";
import type { AppStatus } from "./status.ts";
import { CopyButton } from "./ui/copy.ts";

type Token = readonly [text: string, colour: string | undefined];

// Keys, strings, literals and numbers, in the order of `COLOURS`; whatever
// lies between is punctuation.
const PATTERN =
  /("(?:[^"\\]|\\.)*")(?=\s*:)|("(?:[^"\\]|\\.)*")|\b(true|false|null)\b|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)/g;
const COLOURS = ["text-soft", "text-ink", "text-info", "text-warn"];

/**
 * Splits formatted JSON into coloured tokens, which join back into the same
 * text.
 */
export const highlightJson = (json: string): readonly Token[] => {
  const tokens: Token[] = [];
  let end = 0;
  for (const match of json.matchAll(PATTERN)) {
    if (match.index > end) tokens.push([json.slice(end, match.index), undefined]);
    tokens.push([match[0], COLOURS[match.slice(1).findIndex((group) => group !== undefined)]]);
    end = match.index + match[0].length;
  }
  if (end < json.length) tokens.push([json.slice(end), undefined]);
  return tokens;
};

/**
 * One value as highlighted JSON, with a button to copy it.
 */
export const JsonBlock = <M>(h: Html.H<M>, { label, value }: { label: string; value: unknown }) => {
  const json = JSON.stringify(value, null, 2);
  return h.section
    .attr("aria-label", label)
    .class("relative min-w-0 rounded-[12px] border border-hair bg-panel")
    .children(
      h.div
        .class("absolute top-3 right-3 z-10")
        .children(CopyButton(h, { key: label, props: { text: json, label } })),
      h.pre
        .attr("tabindex", "0")
        .class("overflow-x-auto p-5 -outline-offset-2 font-mono text-[12px] leading-5 text-muted")
        .children(
          h.code(
            highlightJson(json).map(([text, colour]) =>
              colour === undefined ? text : h.span.class(colour).children(text),
            ),
          ),
        ),
    );
};

/**
 * What an App's JSON pages show.
 */
export type JsonView = "status" | "config";

/**
 * An App's status or committed config as JSON, or why there is no config.
 */
export const AppJson = <M>(
  h: Html.H<M>,
  { view, app, config }: { view: JsonView; app: AppStatus; config: ConfigState },
) => {
  if (view === "status") return JsonBlock(h, { label: "App status", value: app });
  const notice = configNotice(config, {
    loading: "Loading committed config…",
    failed: "Couldn't read committed config",
    none: "No committed config for this App.",
  });
  if (notice) {
    return h.p
      .class("text-[14px]", notice.failed ? "text-err" : "text-muted")
      .children(notice.text);
  }
  return JsonBlock(h, {
    label: "Committed config",
    value: config._tag === "Ready" ? config.data : null,
  });
};
