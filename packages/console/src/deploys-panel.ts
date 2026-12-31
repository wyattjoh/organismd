// An App's Deploys page: what organismd recorded of each deploy, newest
// first, followed live.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { Subscription, UiSchema } from "effect/ui";
import { Html } from "effect/ui/html";
import { DeploysState, Live } from "./data.ts";
import { commitUrl, type Deploy } from "./deploys.ts";
import { CopyValue } from "./ui/copy.ts";
import { Tag } from "./ui/ui.ts";
import { shortName } from "./worker-picker.ts";

const date = (time: number) =>
  new Date(time).toLocaleString("en-US", {
    month: "short",
    day: "numeric",
    year: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  });

// Stacked while the panel is narrow, one line of columns once it isn't.
const COLUMNS =
  "grid grid-cols-[minmax(0,1fr)_auto] gap-x-4 gap-y-2 px-5 @3xl:grid-cols-[11rem_9rem_6rem_minmax(0,1fr)_6rem] @3xl:items-baseline";

const Commit = <M>(h: Html.H<M>, source: Deploy["source"]) => {
  if (source === undefined) return h.span.class("text-muted").children("No commit");
  const short = source.commit.slice(0, 7);
  const href = commitUrl(source);
  return href === undefined
    ? h.span.attr("title", source.commit).class("font-mono text-[12px]").children(short)
    : h.a
        .attrs({ href, rel: "noreferrer", title: source.commit })
        .class(
          "font-mono text-[12px] underline decoration-edge underline-offset-4 transition-colors hover:text-soft",
        )
        .children(short);
};

const Changed = <M>(h: Html.H<M>, app: string, changed: Deploy["changed"]) => {
  if (changed.length === 0) return h.span.class("text-muted").children("No Worker changed");
  return h.ul.class("flex min-w-0 flex-wrap gap-x-3 gap-y-1").children(
    changed.map(({ script, removed }) =>
      h.li
        .key(script)
        .attr("title", script)
        .class("max-w-full break-words", removed && "text-muted")
        .children(
          shortName(app, { role: "member", script }),
          removed && h.span.class("text-warn").children(" (removed)"),
        ),
    ),
  );
};

const Row = <M>(h: Html.H<M>, app: string, deploy: Deploy, key: string) =>
  h.li
    .key(key)
    .class("border-t border-hair py-3 text-[14px]")
    .children(
      h.div
        .class(COLUMNS)
        .children(
          h.time
            .attr("datetime", new Date(deploy.time).toISOString())
            .class("tabular-nums")
            .children(date(deploy.time)),
          h.div
            .class("flex min-w-0 justify-end @3xl:justify-start")
            .children(CopyValue(h, { key, props: { text: deploy.version, label: "Version" } })),
          h.span
            .class(
              "col-span-2 min-w-0 truncate @3xl:col-span-1",
              deploy.stage === undefined && "text-muted",
            )
            .children(deploy.stage ?? "No stage"),
          h.div.class("min-w-0").children(Changed(h, app, deploy.changed)),
          h.div.class("flex justify-end @3xl:justify-start").children(Commit(h, deploy.source)),
        ),
      deploy.recovered &&
        h.p
          .class("mt-2 flex flex-wrap items-center gap-2 px-5 text-[12px] text-muted")
          .children(
            Tag(h, "amber").children("Recovered"),
            "organismd restarted before recording this deploy, so this is when it was found.",
          ),
    );

const Notice = <M>(h: Html.H<M>, text: string) =>
  h.p.class("p-5 text-[14px] text-muted").children(text);

/**
 * The history, or why there is none to show; `null` until one arrives.
 */
export const DeploysView = <M>(
  h: Html.H<M>,
  { app, deploys: history }: { app: string; deploys: DeploysState | null },
) => {
  if (history === null) return Notice(h, "Loading deploys…");
  if (history.state === "unsupported") {
    return Notice(
      h,
      "This organismd doesn't record deploys. Upgrade it to see this App's history.",
    );
  }
  if (history.state === "failed") return Notice(h, "Couldn't read deploy history. Retrying.");
  if (history.deploys.length === 0) {
    return Notice(h, "No deploys recorded yet. History starts with this App's next deploy.");
  }
  // Entries keep their rows as newer ones arrive above them.
  const seen = new Map<string, number>();
  return h.div.class("@container").children(
    h.div
      .attr("aria-hidden", "true")
      .class(COLUMNS, "h-11 !hidden content-center text-[14px] text-muted @3xl:!grid")
      .children(["Time", "Version", "Stage", "Changed Workers", "Commit"].map((l) => h.span(l))),
    h.ol
      .attr("aria-label", "Deploys, newest first")
      .class("@max-3xl:[&>li:first-child]:border-t-0")
      .children(
        history.deploys.map((deploy) => {
          const id = `${deploy.time} ${deploy.version}`;
          const nth = seen.get(id) ?? 0;
          seen.set(id, nth + 1);
          return Row(h, app, deploy, `${id} ${nth}`);
        }),
      ),
  );
};

const DeploysMessage = UiSchema.TaggedEnum({ ReceivedDeploys: { history: DeploysState } });

/**
 * Follows one App's history for as long as it is shown. Key it by the App.
 */
export const AppDeploys = Html.component({
  name: "AppDeploys",
  props: Schema.Struct({ app: Schema.String }),
  model: Schema.Struct({ history: Schema.NullOr(DeploysState) }),
  message: DeploysMessage,
}).make({
  init: () => ({ history: null }),
  update: { ReceivedDeploys: (_, { history }) => ({ history }) },
  subscriptions: ({ props }) => [
    Subscription.make("deploys", props.app, (app) =>
      Stream.unwrap(Effect.map(Live, (live) => live.deploys(app))).pipe(
        Stream.map((history) => DeploysMessage.ReceivedDeploys({ history })),
      ),
    ),
  ],
  view: (h, { history }) => DeploysView(h, { app: h.props.app, deploys: history }),
});

/**
 * The Deploys page.
 */
export const DeploysPanel = <M>(h: Html.H<M>, app: string) =>
  h.section
    .attr("aria-label", "Deploys")
    .class("min-w-0 overflow-hidden rounded-[12px] border border-hair bg-panel")
    .children(
      h.h2.class("sr-only").children("Deploys"),
      AppDeploys(h, { key: app, props: { app } }),
    );
