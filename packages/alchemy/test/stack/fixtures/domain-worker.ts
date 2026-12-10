// A minimal Domain model hosted on Durable Objects, as `@alchemy.run/domain`
// lays one out on Cloudflare: one aggregate and a view of every counter's
// total, hosted as routes of the model's one class, with a dotted name
// (`Shop.Domain`). The view isn't keyed by the aggregate it reads, so bumping
// its `VERSION` rebuilds its new generation from the history.
import * as Cloudflare from "@alchemy.run/cloudflare";
import * as Domain from "@alchemy.run/domain";
import * as DomainCloudflare from "@alchemy.run/domain/Cloudflare";
import * as Effect from "effect/Effect";
import { HttpServerRequest } from "effect/http/HttpServerRequest";
import * as HttpServerResponse from "effect/http/HttpServerResponse";
import * as Layer from "effect/Layer";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";

const VERSION = 1;

const CounterId = Schema.String;

class Added extends Domain.Event("Added", { amount: Schema.Int }) {}

class Add extends Domain.Command("Add", {
  input: { counterId: CounterId, amount: Schema.Int },
  events: [Added],
}) {}

class Counter extends Domain.Aggregate("Counter", {
  id: CounterId,
  state: Schema.Struct({ total: Schema.Int }),
  initial: { total: 0 },
  commands: [Add],
  keyOf: (command) => command.counterId,
  decide: { Add: (_counter, command) => [new Added({ amount: command.amount })] },
  evolve: { Added: (counter, event) => ({ total: counter.total + event.amount }) },
}) {}

/** Every counter's total, times the view's version, so a rebuild shows. */
class Totals extends Domain.View("Totals", {
  from: [Counter],
  key: Schema.String,
  version: VERSION,
  state: Schema.Struct({ sum: Schema.Int }),
  initial: { sum: 0 },
  keyOf: { Added: () => "all" },
  evolve: { Added: (totals, event) => ({ sum: totals.sum + event.amount * VERSION }) },
}) {}

class Shop extends Domain.Model("Shop", { aggregates: [Counter], views: [Totals] }) {}

const ShopLive = Shop.layer(Layer.empty).pipe(
  Layer.provide(DomainCloudflare.layerDurableObjects()),
);

export default Cloudflare.Worker(
  "Api",
  { main: import.meta.url, compatibility: { date: "2026-09-01" } },
  Effect.gen(function* () {
    const counters = yield* Counter;
    const totals = yield* Totals;
    return {
      fetch: Effect.gen(function* () {
        const request = yield* HttpServerRequest;
        const url = new URL(request.url, "http://localhost");
        if (url.pathname === "/add") {
          const receipt = yield* counters.send(new Add({ counterId: "a", amount: 1 }));
          return yield* HttpServerResponse.json({
            stream: receipt.stream,
            version: receipt.version,
          });
        }
        if (url.pathname === "/total") {
          const stream = url.searchParams.get("stream");
          const version = Number(url.searchParams.get("version"));
          const total = yield* totals.get("all", {
            ...(stream === null ? {} : { atLeast: { stream, version } }),
            timeout: "60 seconds",
          });
          return yield* HttpServerResponse.json({
            version: VERSION,
            sum: Option.match(total, { onNone: () => 0, onSome: (state) => state.sum }),
          });
        }
        return HttpServerResponse.text("not found", { status: 404 });
      }).pipe(
        Effect.catchCause((cause) =>
          Effect.succeed(HttpServerResponse.text(`failed: ${cause}`, { status: 500 })),
        ),
      ),
    };
  }).pipe(Effect.provide(ShopLive)),
);
