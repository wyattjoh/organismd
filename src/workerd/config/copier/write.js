// What an import adds to the copier: it writes a class's objects, after it tried their schemas and
// key-value entries on an object of its own. An export's Config doesn't hold this module.
import {
  Copier as Exporter,
  ask,
  binding,
  failed,
  folded,
  listed,
  ordered,
  quote,
  reason,
  route,
  shown,
  virtualTable,
} from "./copier.js";
import { MARK, Refused, decode, unbase64 } from "./codec.js";

// SQLite's limit on bound values as workerd sets it. A row may have one value more: its rowid.
const BOUND_VALUES = 100;
// How much later than asked for workerd may set an alarm that is overdue.
const ALARM_SLACK_MS = 5_000;
const MAX_TIME = 8.64e15;
const MIB = 2 ** 20;
// How much an external-content FTS5 table may index, and the memory in MB it takes: without any, and
// for each MiB. organismd's `src/objects/memory.rs` has the same.
const MAX_EXTERNAL = 64 * MIB;
const BASE_MB = 160;
const EXTERNAL_MB = 33;

// How SQLite itself begins the statement it keeps for each type.
const STATEMENTS = {
  table: /^CREATE (?:VIRTUAL )?TABLE /,
  index: /^CREATE (?:UNIQUE )?INDEX /,
  view: /^CREATE VIEW /,
  trigger: /^CREATE TRIGGER /,
};
// An FTS5 setting is set as a command is run, such as "delete-all", so these are all that may be.
const SETTINGS = new Set([
  "pgsz",
  "hashsize",
  "automerge",
  "usermerge",
  "crisismerge",
  "deletemerge",
  "rank",
  "secure-delete",
  "insttoken",
]);
// A constraint the source didn't hold its rows to must not fail here. The others are at their
// defaults, unless a refused statement changed them on the rehearsal's connection.
const PRAGMAS = [
  "foreign_keys=OFF",
  "ignore_check_constraints=ON",
  "legacy_alter_table=OFF",
  "recursive_triggers=OFF",
  "reverse_unordered_selects=OFF",
  "case_sensitive_like=OFF",
];

const utf8 = new TextEncoder();
const ROLLBACK = Symbol("rollback");
const refuse = (why) => {
  throw new Refused(why);
};

export default {
  fetch(request, env) {
    if (request.method === "POST" && new URL(request.url).pathname === "/rehearse") {
      // Always the same object, as each that is opened leaves a record in the bucket.
      const id = env.REHEARSALS.idFromName("rehearsal");
      return ask(env.REHEARSALS.get(id), id, request);
    }
    return route(request, env, /^\/(?:inspect|export|clear|write)\/([0-9a-f]{64})$/);
  },
};

export class Copier extends Exporter {
  constructor(ctx, env) {
    super(ctx, env);
    this.rehearses = false;
  }

  async fetch(request) {
    const { pathname } = new URL(request.url);
    try {
      if (pathname.startsWith("/clear/")) await this.clear();
      else if (this.rehearses || pathname.startsWith("/write/")) await this.steps(request);
      else if (pathname.startsWith("/inspect/")) return Response.json(await this.inspect());
      else return super.fetch(request);
      // An answer says that the bucket has it.
      await this.storage.sync();
      return Response.json({});
    } catch (error) {
      await drain(request);
      return failed(this.ctx.id, error);
    }
  }

  /**
   * Whether the object is empty, and the ID of the import that marked it. What can't be read isn't
   * empty: an object of the App's that no export takes must not keep a failed import from ending.
   * Only a mark that can't be read is an error, since nothing tells then whose the object is.
   */
  async inspect() {
    const [copy] = await this.mark();
    // An App may have used the key for a value of its own.
    if (typeof copy === "string") return { empty: false, import: copy };
    try {
      return { empty: (await this.contents()).empty };
    } catch (error) {
      if (error instanceof Refused) return { empty: false };
      throw error;
    }
  }

  /** Empties the object, its alarm and mark included. */
  async clear() {
    await this.storage.deleteAlarm();
    // At an older compatibility date this leaves the alarm, hence the line before.
    await this.storage.deleteAll();
    this.held = null;
    if (!(await this.contents()).empty) refuse("it still holds data after it was emptied");
  }

  /**
   * Runs the request's steps, each a line, in one transaction. workerd resets an object whose
   * transaction takes over 30 seconds, and the sender's pauses count.
   */
  async steps(request) {
    if (this.sqlite) {
      // Within a transaction foreign_keys has no effect.
      await this.storage.sync();
      for (const pragma of PRAGMAS) this.storage.sql.exec(`PRAGMA ${pragma}`);
    }
    try {
      await this.storage.transaction(async () => {
        let tables;
        let begun = this.rehearses;
        for await (const line of lines(request.body)) {
          const step = parsed(line);
          if (step.step !== "begin" && !begun) {
            if (!(await this.mark()).length) refuse("no import of it has begun");
          }
          begun = true;
          switch (step.step) {
            case "begin":
              tables = undefined;
              await this.begin(step);
              break;
            case "rows":
              // Reading the schema takes a few statements for each table.
              tables ??= new Map(this.schema().tables.map((table) => [table.name, table]));
              await this.rows(step, tables.get(step.table));
              break;
            case "kv":
              await this.entries(step);
              break;
            case "finish":
              await this.finish(step);
              break;
            default:
              refuse(`unknown step ${shown(String(step.step))}`);
          }
        }
        if (this.rehearses) throw ROLLBACK;
      });
    } catch (error) {
      if (error !== ROLLBACK) throw error;
    }
  }

  /**
   * Marks the object and creates its tables, and the indexes of those in `early`. `text` is the
   * size of its rows, and `external` the most that may be if an FTS5 table has external content.
   */
  async begin({ import: copy, schema, early, text, external: most }) {
    if (!(await this.contents()).empty) refuse("it holds data");
    if (typeof copy !== "string" || !copy) refuse("the import has no ID");
    await this.storage.put(MARK, copy);
    const external = schema.filter(hasExternalContent);
    const names = new Set(schema.map(({ name }) => folded(String(name))));
    for (const entry of schema.filter(({ type }) => type === "table")) {
      if (external.includes(entry)) continue;
      const virtual = this.create(entry);
      // SQLite takes such a table for a part of the other, and lets nobody write its rows.
      const part = `${entry.name}_docsize`;
      if (virtual?.module === "fts5" && names.has(folded(part))) {
        refuse(`table ${shown(part)}: its name makes it a part of ${shown(entry.name)}`);
      }
    }
    if (external.length && !(text <= most)) {
      const size = Math.ceil(text / MIB);
      refuse(
        `table ${shown(external[0].name)}: its index has to be built at once, and the object has ` +
          `${size} MiB of rows, ` +
          (text > MAX_EXTERNAL
            ? `more than the ${MAX_EXTERNAL / MIB} MiB that can be imported with such a table`
            : `for which the App needs ${Math.ceil(BASE_MB + (EXTERNAL_MB * text) / MIB)} MB of memory`),
      );
    }
    if (!early.length) return;
    // SQLite knows an index's table once the index exists. Without rows that costs next to nothing.
    const large = new Set(early.map(folded));
    for (const entry of schema.filter(({ type }) => type === "index")) {
      this.create(entry);
      const { sql } = this.storage;
      const { tbl_name: table } = sql
        .exec("SELECT tbl_name FROM sqlite_master WHERE type = 'index' AND name = ?", entry.name)
        .one();
      if (!large.has(folded(table))) sql.exec(`DROP INDEX ${quote(entry.name)}`);
    }
  }

  // SQLite keeps a statement's text from the name to its end, and nothing that follows. So text
  // that SQLite keeps as it is was one statement, and of the type it says.
  create(entry) {
    const { type, name, sql: text } = entry;
    const what = `${type} ${shown(String(name))}`;
    if (!Object.hasOwn(STATEMENTS, type) || !STATEMENTS[type].test(text)) {
      refuse(`${what}: its SQL doesn't begin as SQLite writes it`);
    }
    const virtual = text.startsWith("CREATE VIRTUAL ") ? virtualTable(name, text) : undefined;
    const { sql } = this.storage;
    let added;
    try {
      const { last } = sql.exec("SELECT max(rowid) AS last FROM sqlite_master").one();
      sql.exec(text);
      added = sql
        .exec(
          "SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL AND rowid > ?",
          last ?? 0,
        )
        .toArray();
    } catch (error) {
      refuse(`${what}: ${reason(error)}`);
    }
    const shadows = virtual?.shadows ?? [];
    const [kept, ...others] = added.filter(
      (made) => !/^sqlite_/i.test(made.name) && !shadows.includes(folded(made.name)),
    );
    const same = kept?.type === type && kept.name === name && kept.sql === text;
    if (!same || others.length) refuse(`${what}: SQLite keeps other SQL for it than the file`);
    if (entry.settings) this.set(entry, virtual);
    return virtual;
  }

  /** Sets what an App set of an FTS5 table. */
  set({ name, settings }, virtual) {
    for (const [setting, value] of settings) {
      const what = `table ${shown(name)}: setting ${shown(String(setting))}`;
      if (virtual?.module !== "fts5" || !SETTINGS.has(setting)) refuse(`${what} is unknown`);
      const { sql, value: bound } = stored(value);
      try {
        this.storage.sql.exec(
          `INSERT INTO ${quote(name)}(${quote(name)}, rank) VALUES (?, ${sql})`,
          setting,
          ...(bound === undefined ? [] : [bound]),
        );
      } catch (error) {
        refuse(`${what}: ${reason(error)}`);
      }
    }
  }

  /** Adds rows after those the table has, and compares what an export reads of them. */
  async rows({ table: name, columns, rows, sha256 }, table) {
    const what = `table ${shown(String(name))}`;
    if (!table) refuse(`${what}: its rows have no table`);
    if (JSON.stringify(columns) !== JSON.stringify(table.columns)) {
      refuse(`${what}: its columns aren't those of its rows`);
    }
    const insert = `INSERT INTO ${quote(name)}(${columns.map(quote).join(",")}) VALUES `;
    const after = this.last(table);
    try {
      for (const row of rows) {
        if (row.length !== columns.length) refuse("a row has another number of values");
        const values = row.map(stored);
        // Only a rowid makes a row longer than what can be bound, and it comes first.
        if (values.length > BOUND_VALUES) values[0] = { sql: integer(row[0]) };
        const bound = values.filter((value) => "value" in value).map(({ value }) => value);
        this.storage.sql.exec(`${insert}(${values.map(({ sql }) => sql).join(",")})`, ...bound);
      }
    } catch (error) {
      refuse(`${what}: ${reason(error)}`);
    }
    const read = this.page(table, after, rows.length, Infinity);
    if ((await listed(read.rows)).sha256 !== sha256) {
      refuse(`${what}: its rows read back differently`);
    }
  }

  /** The key of a table's last row, as `page` takes it. */
  last(table) {
    const order = ordered(table, ">");
    const cursors = table.selects.map((select) =>
      this.storage.sql.exec(`${select} ${order} LIMIT 1`).raw(),
    );
    const values = cursors.flatMap((cursor) => cursor.next().value ?? []);
    if (!values.length) return undefined;
    return table.key.map(({ index }) => binding(values[index * 2], values[index * 2 + 1]));
  }

  /** Puts key-value entries, and compares what an export reads of them. */
  async entries({ after, entries, sha256 }) {
    for (const [key, document] of entries) {
      if (key === MARK) refuse(`key ${shown(key)}: organismd keeps this key for its imports`);
      try {
        const value = decode(document);
        // The other refuses `undefined`, which an App can store only through this one.
        if (this.sqlite) this.storage.kv.put(key, value);
        else await this.storage.put(key, value);
      } catch (error) {
        refuse(`key ${shown(String(key))}: ${reason(error)}`);
      }
    }
    const read = await this.keys(after ?? undefined, entries.length, Infinity);
    // The list may not be at its end, and while it is open SQLite drops no index. Another ends it.
    await this.mark();
    if ((await listed(read.entries)).sha256 === sha256) return;
    // A class with another compatibility date may keep less of a value.
    const at = entries.findIndex((entry, i) => JSON.stringify(entry) !== read.entries[i]);
    const [key] = entries[at] ?? [];
    refuse(
      key === undefined
        ? "its keys read back differently"
        : `key ${shown(key)}: its value reads back differently`,
    );
  }

  /** Creates what must come after the rows, compares the whole, and takes the mark off. */
  async finish({ schema, sequence, rows, keys, alarm }) {
    const { sql } = this.storage;
    if (this.sqlite) {
      // Writing the rows counted them, also where the App had dropped its counters.
      const counters = "SELECT 1 FROM sqlite_master WHERE name = 'sqlite_sequence'";
      if (sequence.length || sql.exec(counters).toArray().length) this.count(sequence);
      const made = new Set(
        sql.exec("SELECT name FROM sqlite_master WHERE type = 'index'").raw().toArray().flat(),
      );
      const of = (type) => schema.filter((entry) => entry.type === type);
      for (const entry of of("index")) if (!made.has(entry.name)) this.create(entry);
      for (const entry of of("view")) this.create(entry);
      // After the rows, so that none has run.
      for (const entry of of("trigger")) this.create(entry);
      // Once "docs" exists, SQLite lets nobody change a table "docs_content" of the App's. What a
      // table shows may also be a view.
      for (const entry of schema.filter(hasExternalContent)) {
        this.create(entry);
        const { name } = entry;
        try {
          sql.exec(`INSERT INTO ${quote(name)}(${quote(name)}) VALUES ('rebuild')`);
        } catch (error) {
          refuse(`table ${shown(name)}: its index can't be built: ${reason(error)}`);
        }
      }
    }
    await this.compare({ schema, sequence, rows, keys });
    if (this.rehearses) this.tryRows();
    if (alarm !== null) await this.setAlarm(alarm);
    await this.storage.delete(MARK);
  }

  // Long names can make a statement too long that only a table's second batch needs. The limit has
  // as many digits as any batch's.
  tryRows() {
    for (const table of this.schema().tables) {
      const after = table.key.map(() => binding("integer", "0"));
      this.page(table, after, 10_000);
    }
  }

  count(sequence) {
    const { sql } = this.storage;
    try {
      sql.exec("DELETE FROM sqlite_sequence");
      for (const [name, last] of sequence) {
        sql.exec(
          "INSERT INTO sqlite_sequence(name, seq) VALUES (?, CAST(? AS INTEGER))",
          name,
          integer(["integer", last]),
        );
      }
    } catch (error) {
      refuse(`its AUTOINCREMENT counters: ${reason(error)}`);
    }
  }

  async compare({ schema, sequence, rows, keys }) {
    const read = this.schema();
    // SQLite lists them as they were made, which was in another order.
    const sorted = (entries) =>
      entries
        .map(({ type, name, sql, settings }) => JSON.stringify([type, name, sql, settings ?? null]))
        .sort();
    const written = sorted(read.entries);
    const expected = sorted(schema);
    const at = expected.findIndex((entry, i) => entry !== written[i]);
    if (at !== -1 || written.length !== expected.length) {
      const [type, name] = JSON.parse(expected[at] ?? written[expected.length]);
      refuse(`${type} ${shown(name)}: it reads back differently`);
    }
    if (JSON.stringify(read.sequence) !== JSON.stringify(sequence)) {
      refuse("its AUTOINCREMENT counters read back differently");
    }
    let count = 0;
    for (const { name } of read.tables) {
      count += this.storage.sql.exec(`SELECT count(*) AS n FROM ${quote(name)}`).one().n;
    }
    if (count !== rows) refuse(`it has ${count} rows, not ${rows}`);
    count = await this.keyCount();
    if (count !== keys) refuse(`it has ${count} keys, not ${keys}`);
  }

  async keyCount() {
    let count = 0;
    if (this.sqlite) {
      for (const [key] of this.storage.kv.list()) if (key !== MARK) count++;
      return count;
    }
    // One at a time, as an export reads them.
    for (let after; ;) {
      const [entry] = await this.storage.list({ startAfter: after, limit: 1 });
      if (!entry) return count;
      [after] = entry;
      if (after !== MARK) count++;
    }
  }

  async setAlarm(alarm) {
    if (!Number.isInteger(alarm) || alarm < 1 || alarm > MAX_TIME) refuse("its alarm has no time");
    // The object is rolled back before any alarm could run.
    if (this.rehearses) return;
    const now = Date.now();
    await this.storage.setAlarm(Math.max(alarm, now));
    const set = await this.storage.getAlarm();
    const overdue = alarm <= now && set >= now && set <= now + ALARM_SLACK_MS;
    if (set !== alarm && !overdue) refuse("its alarm reads back differently");
  }
}

/** Where schemas and key-value entries are tried. None of it is kept. */
export class Rehearsal extends Copier {
  constructor(ctx, env) {
    super(ctx, env);
    this.rehearses = true;
  }
}

/** The lines of a body, each held only until the next. */
async function* lines(body) {
  const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
  let line = "";
  // Not cancelled when a step fails, so that the rest can still be read.
  for await (const chunk of body?.values({ preventCancel: true }) ?? []) {
    let text = decoder.decode(chunk, { stream: true });
    for (let end; (end = text.indexOf("\n")) !== -1; text = text.slice(end + 1)) {
      const whole = line + text.slice(0, end);
      line = "";
      yield whole;
    }
    line += text;
  }
  if (line + decoder.decode()) refuse("the request ends within a step");
}

// A sender that is still at it might otherwise lose the answer.
async function drain({ body }) {
  try {
    for await (const _ of body ?? []);
  } catch {
    // The sender has gone.
  }
}

function parsed(line) {
  try {
    return JSON.parse(line);
  } catch {
    return refuse("a step is no JSON");
  }
}

/** Whether it is an FTS5 table of rows kept elsewhere, whose index is built from those. */
function hasExternalContent({ name, sql }) {
  if (!String(sql).startsWith("CREATE VIRTUAL ")) return false;
  const { module, rows } = virtualTable(name, sql);
  return module === "fts5" && !rows;
}

const integer = ([type, text]) =>
  type === "integer" && /^-?[0-9]{1,19}$/.test(text) ? text : refuse("a bad integer");

/** A value of the file as SQL and what to bind in it. */
function stored(cell) {
  if (cell === null) return { sql: "NULL" };
  const [type, text] = cell;
  if (typeof text !== "string") refuse("a bad value");
  switch (type) {
    case "integer":
      return binding(type, integer(cell));
    case "real": {
      const value = Number(text);
      if (Number.isNaN(value)) refuse("a bad real");
      return { sql: "?", value };
    }
    case "text":
      return binding("text", utf8.encode(text));
    case "textBytes":
      return binding("text", unbase64(text));
    case "blob":
      return binding(type, unbase64(text));
    default:
      return refuse("a value of an unknown type");
  }
}
