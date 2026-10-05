// PROTOTYPE: the `/api/status` body, shared by the Worker and `vite dev`.
import * as Effect from "effect/Effect";
import * as Schema from "effect/Schema";
import { fixtureStatus } from "./fixture.ts";
import { Status } from "./status.ts";

/**
 * The fixture as anonymous viewers may see it: decoding through the public
 * schema drops every private field.
 */
export const publicStatus = Schema.decodeUnknownEffect(Status)(fixtureStatus).pipe(
  Effect.flatMap(Schema.encodeEffect(Status)),
);
