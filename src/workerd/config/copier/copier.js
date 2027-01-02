// Stands in for one Durable Object class while its App is stopped, and reads its objects out. It
// knows nothing of the App, and writes nothing to an object: no put, no deleteAll, no setAlarm.
import { MARK, Refused, base64, encode } from "./codec.js";

// A page ends at whichever comes first. One value can have 8 MiB, so the last row may pass it.
const PAGE_ROWS = 10_000;
const PAGE_BYTES = 8 << 20;
// SQLite's limits as workerd sets them: 100 result columns, two for each value, and 100,000 bytes
// of SQL, of which a column's name takes up to three for each character.
const SELECT_VALUES = 50;
const SELECT_CHARS = 30_000;

const utf8 = new TextEncoder();
const strictUtf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const SAME = Symbol("same");
// SQLite takes no two letters for one but ASCII's.
export const folded = (name) => name.replace(/[A-Z]+/g, (letters) => letters.toLowerCase());
export const quote = (name) => `"${name.replaceAll('"', '""')}"`;
export const reason = (error) => (error instanceof Error ? error.message : String(error));
// organismd reads a message as one short line, so a long name or reason is cut.
const cut = (text, length) => {
  const characters = Array.from(text);
  return characters.length > length ? characters.slice(0, length).join("") + "…" : text;
};
export const shown = (name) => JSON.stringify(cut(name, 200));
const message = (id, error) => cut(`object ${id}: ${reason(error)}`, 600);
const failure = (status, error) => Response.json({ error }, { status });
/** A Refused is about what was asked, and anything else may pass. */
export const failed = (id, error) =>
  failure(error instanceof Refused ? 422 : 500, message(id, error));

/** A list as it stands in the file, and the digest over its exact text. */
export async function listed(items) {
  const list = utf8.encode(`[${items.join(",")}]`);
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", list));
  const sha256 = Array.from(digest, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return { list, sha256 };
}

/** Hands a request to the object its path names, if the path is one of `routes`. */
export async function route(request, env, routes) {
  const [, id] = routes.exec(new URL(request.url).pathname) ?? [];
  if (!id || request.method !== "POST") return failure(404, "unknown copier route");
  let object;
  try {
    object = env.OBJECTS.get(env.OBJECTS.idFromString(id));
  } catch (error) {
    return failure(400, message(id, error));
  }
  return ask(object, id, request);
}

export async function ask(object, id, request) {
  try {
    return await object.fetch(request);
  } catch (error) {
    // The object couldn't be opened, for one because its last Instance still holds it.
    return failure(503, message(id, error));
  }
}

export default {
  fetch: (request, env) => route(request, env, /^\/(?:inspect|export)\/([0-9a-f]{64})$/),
};

export class Copier {
  constructor(ctx, env) {
    this.ctx = ctx;
    this.storage = ctx.storage;
    this.sqlite = env.SQLITE;
    this.held = null;
    this.pageBytes = env.PAGE_BYTES ?? PAGE_BYTES;
  }

  // Keeps an alarm that falls due for the App: to return, throw or set it again would lose it or
  // change its time. workerd cuts this off after 15 minutes and runs it again, a few times, so
  // organismd replaces the copier before that. getAlarm() is null meanwhile, hence `held`.
  async alarm(info) {
    this.held = info.scheduledTime;
    await new Promise((resolve) => setTimeout(resolve, 3_600_000));
  }

  async alarmTime() {
    // The handler may have started during the read.
    return this.held ?? (await this.storage.getAlarm()) ?? this.held;
  }

  schema() {
    return this.sqlite
      ? readSchema(this.storage.sql)
      : { entries: [], tables: [], sequence: [], external: [] };
  }

  /**
   * Refuses an FTS5 table whose index differs from its external content, such as one without the
   * drafts: an import has only the content to build the index from.
   */
  checkIndexes({ external }) {
    for (const name of external) {
      const table = quote(name);
      try {
        // The command only reads, but it is an INSERT: rolled back, it can't reach the bucket.
        this.storage.transactionSync(() => {
          this.storage.sql.exec(
            `INSERT INTO ${table}(${table}, rank) VALUES ('integrity-check', 1)`,
          );
          throw SAME;
        });
      } catch (error) {
        if (error === SAME) continue;
        const why = reason(error);
        throw new Refused(
          `table ${shown(name)}: its index ` +
            (why.includes("SQLITE_CORRUPT_VTAB")
              ? "differs from its content, from which an import would build it again"
              : `can't be compared with its content: ${why}`),
        );
      }
    }
  }

  /** The value of the import's mark in a list, or an empty one. */
  async mark() {
    try {
      const marks = await this.storage.list({ start: MARK, end: `${MARK}\0`, limit: 1 });
      return [...marks.values()];
    } catch (error) {
      throw new Refused(`key ${shown(MARK)}: its value can't be read: ${reason(error)}`);
    }
  }

  /** What the object holds, and whether that is nothing. */
  async contents() {
    const schema = this.schema();
    // A table that can't be read is refused here, before any of the object is sent.
    for (const table of schema.tables) this.page(table, undefined, 1);
    const { entries } = await this.keys(undefined, 1);
    const mark = await this.mark();
    const empty =
      schema.entries.length === 0 &&
      entries.length === 0 &&
      mark.length === 0 &&
      (await this.alarmTime()) === null;
    return { schema, mark, empty };
  }

  /**
   * Answers `{"empty":…}`, or streams the object's lines; an empty object has none (204). `as` is
   * the object's ID in them.
   */
  async fetch(request, as = this.ctx.id.toString()) {
    let schema;
    let mark;
    let empty;
    try {
      ({ schema, mark, empty } = await this.contents());
      if (mark.length) {
        throw new Refused(`key ${shown(MARK)}: organismd keeps this key for its imports`);
      }
      this.checkIndexes(schema);
    } catch (error) {
      return failed(this.ctx.id, error);
    }
    if (new URL(request.url).pathname.startsWith("/inspect/")) return Response.json({ empty });
    if (empty) return new Response(null, { status: 204 });
    // A write waits until the reader took the one before.
    const { readable, writable } = new IdentityTransformStream();
    this.ctx.waitUntil(this.write(schema, writable.getWriter(), as));
    return new Response(readable, { headers: { "content-type": "application/x-ndjson" } });
  }

  async write(schema, writer, id) {
    const line = (value) => writer.write(utf8.encode(JSON.stringify(value) + "\n"));
    try {
      const counts = await this.copy(schema, writer, line, id);
      await line({ kind: "objectEnd", id, ...counts });
      await writer.close();
    } catch (error) {
      // Every failure but the reader's own comes between two lines.
      try {
        await line({ control: "error", message: message(this.ctx.id, error) });
        await writer.close();
      } catch {
        // The reader has gone.
      }
    }
  }

  async copy(schema, writer, line, id) {
    await line({
      kind: "object",
      id,
      schema: schema.entries,
      sequence: schema.sequence,
    });
    const page = async (head, field, items) => {
      const { list, sha256 } = await listed(items);
      await writer.write(utf8.encode(`${JSON.stringify(head).slice(0, -1)},"${field}":`));
      await writer.write(list);
      await writer.write(utf8.encode(`,"sha256":"${sha256}"}\n`));
    };
    let rows = 0;
    for (const table of schema.tables) {
      const head = { kind: "rows", table: table.name, columns: table.columns };
      for (let after, more = true; more;) {
        const read = this.page(table, after, PAGE_ROWS, this.pageBytes);
        ({ last: after, more } = read);
        rows += read.rows.length;
        if (read.rows.length) await page(head, "rows", read.rows);
      }
    }
    let keys = 0;
    for (let after, more = true; more;) {
      const read = await this.keys(after, PAGE_ROWS, this.pageBytes);
      ({ last: after, more } = read);
      keys += read.entries.length;
      if (read.entries.length) await page({ kind: "kv" }, "entries", read.entries);
    }
    return { rows, keys, alarm: await this.alarmTime() };
  }

  /** The rows after the key `after`, each as JSON, and the last one's key. */
  page(table, after, limit, most = PAGE_BYTES) {
    const rows = [];
    let bytes = 0;
    let last = after;
    try {
      // A leg shares the first columns of the key with `after` and is past it in the next: first
      // all but the last column, then ever fewer. SQLite finds the start of each in the key's
      // index, which it doesn't for a comparison of row values with a COLLATE. Rows come in the
      // index's order too, but for a key of over 63 columns: SQLite then sorts them.
      for (let shared = after ? table.key.length - 1 : 0; shared >= 0; shared--) {
        const leg = after ? after.slice(0, shared + 1) : [];
        const where = leg.map((value, i) => {
          const { sql, past } = table.key[i];
          return `${sql} ${i < shared ? "=" : past} ${value.sql}`;
        });
        const bound = leg.filter((value) => "value" in value).map(({ value }) => value);
        const rest = [
          where.length ? `WHERE ${every(where)}` : "",
          ordered(table, "<"),
          `LIMIT ${limit - rows.length}`,
        ].join(" ");
        const cursors = table.selects.map((select) =>
          this.storage.sql.exec(`${select} ${rest}`, ...bound),
        );
        const parts = cursors.map((cursor) => cursor.raw());
        for (;;) {
          const row = parts.map((part) => part.next());
          if (row[0].done) break;
          const values = row.flatMap(({ value }) => value);
          const cells = [];
          for (let i = 0; i < values.length; i += 2) {
            cells.push(cell(values[i], values[i + 1]));
            bytes += values[i + 1]?.byteLength ?? 8;
          }
          rows.push(JSON.stringify(cells));
          last = table.key.map(({ index }) => binding(values[index * 2], values[index * 2 + 1]));
          if (rows.length >= limit || bytes >= most) {
            for (const cursor of cursors) cursor.close();
            return { rows, last, more: true };
          }
        }
      }
    } catch (error) {
      throw new Refused(`table ${shown(table.name)}: ${reason(error)}`);
    }
    return { rows, last, more: false };
  }

  /** The KV entries after the key `after`, each as JSON, and the last one's key. */
  async keys(after, limit, most = PAGE_BYTES) {
    const entries = [];
    let bytes = 0;
    let last = after;
    const doubtful = [];
    const add = ([key, value]) => {
      if (key.includes("\ufffd")) doubtful.push([last, key]);
      last = key;
      if (key === MARK) return true;
      let text;
      try {
        text = encode(value);
      } catch (error) {
        throw new Refused(`key ${shown(key)}: ${reason(error)}`);
      }
      const entry = `[${JSON.stringify(key)},${text}]`;
      entries.push(entry);
      // workerd limits a key only together with its value.
      bytes += entry.length;
      return entries.length < limit && bytes < most;
    };
    let more = true;
    try {
      if (this.sqlite) {
        const listed = this.storage.kv.list({ startAfter: after })[Symbol.iterator]();
        while (more) {
          const { done, value } = listed.next();
          if (done) break;
          more = add(value);
        }
      } else {
        // Without SQLite only whole lists can be read, and nothing tells how large one is.
        while (more) {
          const [entry] = await this.storage.list({ startAfter: last, limit: 1 });
          if (!entry) break;
          more = add(entry);
        }
      }
    } catch (error) {
      if (error instanceof Refused) throw error;
      throw await this.unreadable(last, error);
    }
    for (const [before, key] of doubtful) await this.exact(before, key);
    return { entries, last, more: !more };
  }

  // workerd hands a key's unpaired surrogate over as U+FFFD, under which nothing finds the key. As
  // its bytes sort before U+FFFD's, such a key lies between the one before it and its own name.
  async exact(before, key) {
    const { size } = await this.storage.list({ startAfter: before, end: key, limit: 1 });
    if (!size) return;
    throw new Refused(`key ${shown(key)}: it has an unpaired surrogate, shown here as U+FFFD`);
  }

  // A list fails on a value that can't be read back without saying which key has it. Whether a
  // range holds the key can still be told, so find it a character at a time.
  async unreadable(after, error) {
    const holds = async (end) => {
      try {
        return (await this.storage.list({ startAfter: after, end, limit: 1 })).size > 0;
      } catch {
        return true;
      }
    };
    try {
      await this.storage.list({ startAfter: after, limit: 1 });
      return error;
    } catch {
      // Still unreadable.
    }
    // Characters in the order of their UTF-8 bytes; surrogates are none.
    const character = (n) => String.fromCodePoint(n < 0xd800 ? n : n + 0x800);
    let key = "";
    while (key.length < 200 && !(await holds(key + character(0)))) {
      // The last character that the key isn't before.
      let low = 0;
      let high = 0x10f7ff;
      while (low < high) {
        const middle = Math.ceil((low + high) / 2);
        if (await holds(key + character(middle))) high = middle - 1;
        else low = middle;
      }
      key += character(low);
    }
    return new Refused(`key ${shown(key)}: its value can't be read: ${reason(error)}`);
  }
}

// The conditions as a balanced tree, since SQLite limits how deep one may be.
function every(conditions) {
  if (conditions.length === 1) return conditions[0];
  const half = conditions.length >> 1;
  return `(${every(conditions.slice(0, half))} AND ${every(conditions.slice(half))})`;
}

/** The order of a table's key, or with ">" the other way round. */
export const ordered = ({ key }, descends) =>
  `ORDER BY ${key.map(({ sql, past }) => sql + (past === descends ? " DESC" : "")).join(",")}`;

// What `cell` takes of a column. An integer comes as text, and text as its bytes.
const typed = (column) =>
  `typeof(${column}),CASE typeof(${column}) WHEN 'integer' THEN CAST(${column} AS TEXT) ` +
  `WHEN 'text' THEN CAST(${column} AS BLOB) ELSE ${column} END`;

// A value as its storage type and text, which keeps what a JSON number can't.
function cell(type, value) {
  switch (type) {
    case "null":
      return null;
    case "integer":
      return [type, value];
    case "real":
      return [type, Object.is(value, -0) ? "-0" : String(value)];
    case "blob":
      return [type, base64(value)];
    default:
      try {
        return ["text", strictUtf8.decode(value)];
      } catch {
        return ["textBytes", base64(value)];
      }
  }
}

// A value read by a page, as SQL and what to bind in it. The plus takes the cast's affinity off,
// which would make SQLite compare an untyped column's text as numbers. An empty value is written
// out, since one that is bound may arrive as NULL.
export function binding(type, value) {
  if (type === "integer") return { sql: "+CAST(? AS INTEGER)", value };
  if (type === "text") {
    return value.byteLength ? { sql: "+CAST(? AS TEXT)", value } : { sql: "''" };
  }
  return type === "blob" && !value.byteLength ? { sql: "x''" } : { sql: "?", value };
}

/** What an object's database holds: its schema, its counters and how to read each table. */
function readSchema(sql) {
  const kinds = new Map();
  for (const table of sql.exec("PRAGMA table_list")) {
    if (table.schema === "main") kinds.set(table.name, table);
  }
  // As bytes, since workerd replaces what is no UTF-8 in a string.
  const master = sql
    .exec(
      "SELECT type, CAST(name AS BLOB) AS name, CAST(sql AS BLOB) AS sql FROM sqlite_master " +
        "WHERE sql IS NOT NULL ORDER BY rowid",
    )
    .toArray()
    .map(({ type, name, sql }) => {
      const what = () => `${type} ${shown(new TextDecoder().decode(name))}`;
      return { type, name: exactly(name, what), sql: exactly(sql, what) };
    })
    .filter(({ name }) => !/^(?:sqlite_|_cf_)/i.test(name));
  const virtual = new Map();
  for (const { type, name, sql: text } of master) {
    if (type === "table" && kinds.get(name)?.type === "virtual") {
      virtual.set(name, virtualTable(name, text));
    }
  }
  // SQLite calls a table a shadow by its name alone, so go by what each module creates: with
  // external content, "docs_content" may well be the App's own table.
  const shadows = new Set([...virtual.values()].flatMap((table) => table.shadows));
  const entries = master.filter(({ type, name }) => type !== "table" || !shadows.has(folded(name)));
  // FTS5 keeps what an App set, such as its ranking, where neither its SQL nor a rebuild has it.
  for (const entry of entries) {
    if (entry.type !== "table" || virtual.get(entry.name)?.module !== "fts5") continue;
    const settings = [
      ...sql.exec(`SELECT k, ${typed("v")} FROM ${quote(entry.name + "_config")} ORDER BY k`).raw(),
    ].filter(([name]) => name !== "version");
    if (settings.length) {
      entry.settings = settings.map(([name, ...value]) => [name, cell(...value)]);
    }
  }
  const tables = [];
  for (const { type, name } of entries) {
    if (type !== "table" || virtual.get(name)?.rows === false) continue;
    try {
      tables.push(readTable(sql, name, kinds.get(name), virtual.get(name)));
    } catch (error) {
      throw new Refused(`table ${shown(name)}: ${reason(error)}`);
    }
  }
  const sequence = kinds.has("sqlite_sequence")
    ? [
        ...sql
          .exec(
            "SELECT name, CAST(seq AS TEXT), typeof(seq), CAST(name AS BLOB) FROM sqlite_sequence " +
              "ORDER BY rowid",
          )
          .raw(),
      ].map(([name, last, type, bytes]) => {
        // An App can write what it likes there.
        if (type === "integer" && name !== null) {
          exactly(bytes, () => `AUTOINCREMENT counter of ${shown(String(name))}`);
          return [name, last];
        }
        throw new Refused(`table ${shown(String(name))}: its AUTOINCREMENT counter is no integer`);
      })
    : [];
  const external = [...virtual].filter(([, { module, rows }]) => module === "fts5" && !rows);
  return { entries, tables, sequence, external: external.map(([name]) => name) };
}

/** The text that `bytes` hold, or a refusal of `what` they belong to. */
function exactly(bytes, what) {
  try {
    return strictUtf8.decode(bytes);
  } catch {
    throw new Refused(
      `${what()}: its name or SQL is no UTF-8, as with an unpaired surrogate (shown as U+FFFD)`,
    );
  }
}

function readTable(sql, name, { wr }, virtual) {
  const info = sql.exec(`PRAGMA table_xinfo(${quote(name)})`).toArray();
  // The others are generated, or a virtual table's own.
  const columns = info.filter(({ hidden }) => hidden === 0).map((column) => column.name);
  const primary = sql
    .exec(`PRAGMA index_list(${quote(name)})`)
    .toArray()
    .find(({ origin }) => origin === "pk");
  const keyed = info.filter(({ pk }) => pk > 0);
  // Each part of the key in the order of its index, or SQLite would sort whole rows for a page.
  let key;
  let source = quote(name);
  const joined = virtual?.module === "rtree";
  if (wr) {
    // The key can have another collation than its column, and tell apart what the column doesn't.
    key = sql
      .exec(`PRAGMA index_xinfo(${quote(primary.name)})`)
      .toArray()
      .filter((column) => column.key === 1)
      .map((column) => ({
        sql: `${quote(column.name)} COLLATE ${quote(column.coll)}`,
        past: column.desc ? "<" : ">",
        index: columns.indexOf(column.name),
      }));
  } else if (joined) {
    // An R-tree finds one ID, but no range of them; the table of its rowids does.
    const ids = quote(`${name}_rowid`);
    key = [{ sql: `${ids}.rowid`, past: ">", index: 0 }];
    source = `${ids} CROSS JOIN ${quote(name)} ON ${quote(name)}.${quote(columns[0])} = ${ids}.rowid`;
  } else if (keyed.length === 1 && folded(keyed[0].type) === "integer" && !primary) {
    // An INTEGER PRIMARY KEY is the rowid, unless SQLite gave it an index of its own.
    key = [{ sql: quote(keyed[0].name), past: ">", index: columns.indexOf(keyed[0].name) }];
  } else {
    const taken = new Set(info.map((column) => folded(column.name)));
    const alias = ["_rowid_", "rowid", "oid"].find((name) => !taken.has(name));
    if (!alias) throw new Refused("its columns hide the rowid under all three of its names");
    columns.unshift(alias);
    key = [{ sql: quote(alias), past: ">", index: 0 }];
  }
  const selects = [];
  let values = [];
  let length = 0;
  const select = () => {
    selects.push(`SELECT ${values.join(",")} FROM ${source}`);
    values = [];
    length = 0;
  };
  for (const column of columns) {
    const value = typed(joined ? `${quote(name)}.${quote(column)}` : quote(column));
    if (values.length === SELECT_VALUES || (length && length + value.length > SELECT_CHARS)) {
      select();
    }
    values.push(value);
    length += value.length;
  }
  select();
  return { name, columns, key, selects };
}

// Whitespace, comments, quoted names and strings, words, and any other character.
const TOKEN =
  /\s+|--[^\n]*|\/\*[^]*?(?:\*\/|$)|"(?:[^"]|"")*"|'(?:[^']|'')*'|`(?:[^`]|``)*`|\[[^\]]*\]|(?:[\w$]|[^\x00-\x7f])+|[^]/g;
const unquoted = (token) =>
  /^["'`]/.test(token)
    ? token.slice(1, -1).replaceAll(token[0] + token[0], token[0])
    : token.replace(/^\[([^]*)\]$/, "$1");

/** What a CREATE VIRTUAL TABLE makes: whether it holds rows of its own, and its shadow tables. */
export function virtualTable(name, sql) {
  const tokens = sql.match(TOKEN).filter((token) => !/^(?:\s|--|\/\*)/.test(token));
  // CREATE VIRTUAL TABLE <name> USING <module>(<arguments>)
  const using = tokens.findIndex((token, i) => i > 3 && /^using$/i.test(token));
  const module = folded(unquoted(tokens[using + 1] ?? ""));
  const shadows = (...suffixes) => suffixes.map((suffix) => folded(`${name}_${suffix}`));
  if (module === "rtree" || module === "rtree_i32") {
    return { module: "rtree", rows: true, shadows: shadows("node", "parent", "rowid") };
  }
  // It shows the index of an FTS5 table.
  if (module === "fts5vocab") return { module, rows: false, shadows: [] };
  if (module !== "fts5") {
    throw new Refused(`table ${shown(name)}: a virtual table of ${shown(module)} can't be read`);
  }
  let content;
  let columnsize = "1";
  for (let i = using + 3; i < tokens.length; i++) {
    // An option is <name> = <value> after "(" or ",". FTS5 takes any beginning of the name.
    if (tokens[i + 1] !== "=" || !/^[(,]$/.test(tokens[i - 1])) continue;
    const option = folded(unquoted(tokens[i]));
    const value = /^[,)]$/.test(tokens[i + 2]) ? "" : unquoted(tokens[i + 2]);
    if (!option) continue;
    if ("content".startsWith(option)) content = value;
    else if ("columnsize".startsWith(option)) columnsize = value;
  }
  if (content === "") {
    throw new Refused(`table ${shown(name)}: a contentless FTS5 table can't be read back`);
  }
  const suffixes = ["data", "idx", "config"];
  if (Number(columnsize) !== 0) suffixes.push("docsize");
  if (content === undefined) suffixes.push("content");
  return { module, rows: content === undefined, shadows: shadows(...suffixes) };
}
