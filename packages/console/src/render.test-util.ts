// Renders the console's views to HTML in tests, as a browser first draws them.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import type * as Scope from "effect/Scope";
import { UiSchema, type View } from "effect/ui";
import { Html, HtmlServer } from "effect/ui/html";

const Message = UiSchema.TaggedEnum({ Sent: {} });

/**
 * What a view under test sends for everything.
 */
export const sent = Message.Sent();

/**
 * Renders a view function's markup.
 */
export const renderView = (
  view: (h: Html.H<typeof Message.Type>) => View.Input<typeof Message.Type, Scope.Scope>,
): Promise<string> => {
  const Host = Html.component({
    name: "Host",
    props: Schema.Struct({}),
    model: Schema.Struct({}),
    message: Message,
  }).make({
    init: () => ({}),
    update: { Sent: ($) => $.model },
    view: (h) => h.div(view(h)),
  });
  return Effect.runPromise(
    Effect.scoped(Effect.map(HtmlServer.renderToHtml(Host, {}), ({ html }) => html)),
  );
};
