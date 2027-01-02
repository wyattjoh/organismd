// A Worker on Cloudflare, as far as the copier meets one: its classes write, and count what runs.
import { DurableObject } from "cloudflare:workers";

let constructed = 0;
let handled = 0;

const stored = (Base) =>
  class extends Base {
    constructor(ctx, env) {
      super(ctx, env);
      this.ctx = ctx;
      constructed += 1;
    }

    async fetch(request) {
      handled += 1;
      const url = new URL(request.url);
      const time = Number(url.searchParams.get("time"));
      return Response.json((await this[url.pathname.slice(1)](time)) ?? null);
    }

    async alarm(info) {
      handled += 1;
      const fired = (await this.ctx.storage.get("fired")) ?? [];
      await this.ctx.storage.put("fired", [...fired, info.scheduledTime]);
    }

    id() {
      return this.ctx.id.toString();
    }

    async seed() {
      const { sql } = this.ctx.storage;
      sql.exec("CREATE TABLE notes(id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT, raw BLOB)");
      sql.exec("CREATE INDEX notes_body ON notes(body)");
      sql.exec("INSERT INTO notes(body, raw) VALUES ('first', x'00ff'), (NULL, x'')");
      await this.ctx.storage.put({ greeting: "hi", count: 3, map: new Map([["k", 1n]]) });
    }

    large() {
      const { sql } = this.ctx.storage;
      sql.exec("CREATE TABLE large(id INTEGER PRIMARY KEY, raw BLOB)");
      for (let i = 0; i < 640; i++) {
        sql.exec("INSERT INTO large VALUES (?, zeroblob(1048576))", i);
      }
    }

    async setAlarm(time) {
      await this.ctx.storage.setAlarm(time);
    }

    async dump() {
      const { sql } = this.ctx.storage;
      const tables = sql.exec("SELECT name FROM sqlite_master WHERE name = 'notes'").toArray();
      const notes = tables.length
        ? sql.exec("SELECT id, body, hex(raw) AS raw FROM notes ORDER BY id").toArray()
        : [];
      const entries = [...(await this.ctx.storage.list())].filter(([key]) => key !== "fired");
      return {
        notes,
        keys: entries.map(([key, value]) => [key, String(value instanceof Map ? [...value] : value)]),
        alarm: await this.ctx.storage.getAlarm(),
        fired: (await this.ctx.storage.get("fired")) ?? [],
      };
    }
  };

export class Room extends stored(DurableObject) {}
// A class as older Workers write them, which takes no RPC.
export class Lobby extends stored(class {}) {}

export default {
  fetch(request, env) {
    const url = new URL(request.url);
    const [, binding, name, method] = url.pathname.split("/");
    if (binding === "count") return Response.json({ constructed, handled });
    if (binding === "log") {
      console.log("THE-APP-LOGS");
      return Response.json(null);
    }
    const object = env[binding].get(env[binding].idFromName(decodeURIComponent(name)));
    return object.fetch(new Request(`http://object/${method}${url.search}`));
  },
};
