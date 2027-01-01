import { DurableObject } from "cloudflare:workers";

// THE-APPS-OWN-CODE: no copier's Config may hold this.
class Alarmed extends DurableObject {
  async alarm(info) {
    const fired = (await this.ctx.storage.get("fired")) ?? [];
    await this.ctx.storage.put("fired", [...fired, info.scheduledTime]);
  }
  async setAlarm(time) {
    await this.ctx.storage.setAlarm(time);
  }
  async alarms() {
    const fired = (await this.ctx.storage.get("fired")) ?? [];
    return { pending: await this.ctx.storage.getAlarm(), fired };
  }
  async keys() {
    return (await this.ctx.storage.list()).size;
  }
  // Both read back as "\ufffd\ufffd\ufffdx", and only one has that name.
  async surrogate() {
    await this.ctx.storage.put({ a: 1, "\ud800x": 1, "\ufffd\ufffd\ufffdx": 1 });
  }
  async unreadable() {
    await this.ctx.storage.put({ fine: 1, "né\u{1f600}xt": new SharedArrayBuffer(8), zz: 1 });
  }
}

export class Plain extends Alarmed {
  async seed() {
    await this.ctx.storage.put({ b: new Map([["k", 1n]]), a: "first", "\ufffd": 1 });
  }
}

export class Room extends Alarmed {
  exec(sql, ...values) {
    return this.ctx.storage.sql.exec(sql, ...values).toArray();
  }

  async values() {
    this.exec("CREATE TABLE vals(id INTEGER PRIMARY KEY, v)");
    for (const sql of [
      "9007199254740993",
      "-9223372036854775808",
      "9e999",
      "-9e999",
      "0.1",
      "3.0",
      "'a' || char(0) || 'b'",
      "CAST(x'ff41' AS TEXT)",
      "char(65279) || 'bom'",
      "''",
      "x'00ff'",
      "x''",
      "NULL",
      "'5'",
    ]) {
      this.exec("INSERT INTO vals(v) VALUES (" + sql + ")");
    }
    this.exec("INSERT INTO vals(v) VALUES (?)", -0);
  }

  async tables() {
    const columns = Array.from({ length: 100 }, (_, i) => "c" + i);
    this.exec("CREATE TABLE wide(" + columns.join(",") + ")");
    for (const base of [0, 1000, 2000]) {
      this.exec("INSERT INTO wide VALUES (" + columns.map((_, i) => base + i).join(",") + ")");
    }
    this.exec("DELETE FROM wide WHERE c0 = 1000");
    this.exec(
      "CREATE TABLE pairs(a TEXT COLLATE NOCASE, b INTEGER, " +
        "PRIMARY KEY(a COLLATE BINARY, b DESC)) WITHOUT ROWID",
    );
    this.exec("INSERT INTO pairs VALUES ('a', 1), ('A', 1), ('a', 2), ('b', 1)");
    this.exec("CREATE TABLE plain(x)");
    this.exec("INSERT INTO plain(rowid, x) VALUES (7, 'seven'), (-3, 'minus three')");
    this.exec('CREATE TABLE named(rowid TEXT, "quo""te")');
    this.exec("INSERT INTO named VALUES ('not the rowid', 1)");
    this.exec("CREATE TABLE owned(RowId INTEGER PRIMARY KEY, oid, _rowid_)");
    this.exec("INSERT INTO owned VALUES (4, 5, 6)");
    this.exec("CREATE TABLE backwards(id INTEGER PRIMARY KEY DESC, x)");
    this.exec("INSERT INTO backwards(rowid, id, x) VALUES (9, 1, 'nine')");
    this.exec("CREATE TABLE made(a, b AS (a * 2) STORED, c AS (a + 1))");
    this.exec("INSERT INTO made(a) VALUES (21)");
    this.exec("CREATE TABLE counted(id INTEGER PRIMARY KEY AUTOINCREMENT, v)");
    this.exec("INSERT INTO counted(v) VALUES ('one'), ('two'), ('three')");
    this.exec("DELETE FROM counted WHERE id = 3");
    this.exec("CREATE INDEX by_v ON counted(v) WHERE v <> 'two'");
    this.exec("CREATE VIEW seen AS SELECT v FROM counted");
    this.exec("CREATE TRIGGER bump AFTER DELETE ON counted BEGIN SELECT 1; END");
    this.exec("CREATE TABLE empty(x)");
    this.exec("CREATE VIRTUAL TABLE notes USING fts5(title, body)");
    this.exec("INSERT INTO notes(rowid, title, body) VALUES (3, 'hello', 'a world')");
    this.exec("INSERT INTO notes(notes, rank) VALUES ('rank', 'bm25(10.0, 1.0)')");
    this.exec("CREATE VIRTUAL TABLE words USING fts5vocab(notes, 'row')");
    // SQLite takes this table for a part of docs, since its name ends so.
    this.exec("CREATE TABLE docs_content(id INTEGER PRIMARY KEY, body)");
    this.exec("INSERT INTO docs_content VALUES (1, 'outside')");
    this.exec(
      "CREATE VIRTUAL TABLE docs /* USING fts5(content='') */ " +
        "USING fts5(body, content = [docs_content], content_rowid='id')",
    );
    this.exec("INSERT INTO docs(docs) VALUES ('rebuild')");
    this.exec("CREATE VIRTUAL TABLE boxes USING rtree(id, low, high, +label)");
    this.exec("INSERT INTO boxes VALUES (7, 2, 3, 'last'), (2, 0.5, 1.5, 'box')");
    // Two names to SQLite, which folds only ASCII's letters.
    this.exec('CREATE VIRTUAL TABLE "Ä" USING fts5(body)');
    this.exec('CREATE TABLE "ä_data"(x)');
    this.exec("INSERT INTO \"ä_data\" VALUES ('kept')");
  }

  async entries() {
    const loop = { self: null };
    loop.self = loop;
    await this.ctx.storage.put({
      map: new Map([["when", new Date(1767225600000)]]),
      loop,
      surrogate: String.fromCharCode(0xd800),
      "\ufffd": "replaced",
      "\ufffd\ufffd\ufffd": "thrice",
      bytes: new Uint8Array([1, 2]),
      "full fixed": new DataView(new ArrayBuffer(1, { maxByteLength: 1 }), 0, 1),
      "full tracking": new Uint8Array(new ArrayBuffer(1, { maxByteLength: 1 })),
    });
    this.ctx.storage.kv.put("nothing", undefined);
  }

  // Keys at which a page ends, since each row fills one.
  async large() {
    this.exec("CREATE TABLE large(k, j, v, PRIMARY KEY(k, j)) WITHOUT ROWID");
    for (const key of [
      "x'35'",
      "x''",
      "'5'",
      "'a' || char(0)",
      "'a'",
      "CAST(x'ff' AS TEXT)",
      "''",
      "7.5",
      "5",
      "-9e999",
      "9007199254740993",
    ]) {
      for (const j of [0, 1]) {
        this.exec("INSERT INTO large VALUES (" + key + "," + j + ", zeroblob(8388600))");
      }
    }
    // Were SQLite to sort these rows for a page, each would be too large.
    this.exec(
      "CREATE TABLE newest(room TEXT, at INTEGER, v, PRIMARY KEY(room, at DESC)) WITHOUT ROWID",
    );
    const columns = Array.from({ length: 99 }, (_, i) => "c" + i);
    this.exec("CREATE TABLE deep(" + columns + ", v, PRIMARY KEY(" + columns + ")) WITHOUT ROWID");
    for (const i of [1, 2, 3]) {
      this.exec("INSERT INTO newest VALUES ('r', " + i + ", zeroblob(8388600))");
      const key = columns.map((_, column) => (column === 98 ? i : 0));
      this.exec("INSERT INTO deep VALUES (" + key + ", zeroblob(4194304))");
    }
  }

  async many() {
    this.exec(
      "CREATE TABLE many(a TEXT COLLATE NOCASE, b, " +
        "PRIMARY KEY(a COLLATE BINARY, b)) WITHOUT ROWID",
    );
    this.exec(
      "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 25000) " +
        "INSERT INTO many SELECT CASE i % 3 WHEN 0 THEN 'x' WHEN 1 THEN 'X' ELSE 'y' END, " +
        "CASE i % 2 WHEN 0 THEN i ELSE CAST(i AS TEXT) END FROM n",
    );
    this.exec("CREATE TABLE gaps(x)");
    this.exec("INSERT INTO gaps(rowid, x) SELECT b * 3, b FROM many WHERE typeof(b) = 'integer'");
    for (let i = 0; i < 10001; i++) this.ctx.storage.kv.put("key " + i, i);
  }

  // What an import must write in another order than the App did, or without its constraints.
  async related() {
    this.exec("CREATE TABLE audit(id INTEGER PRIMARY KEY AUTOINCREMENT, what)");
    this.ctx.storage.transactionSync(() => {
      this.exec("PRAGMA defer_foreign_keys=ON");
      this.exec(
        "CREATE TABLE people(id INTEGER PRIMARY KEY, friend INTEGER NOT NULL REFERENCES people(id), " +
          "home REFERENCES houses(id) ON DELETE CASCADE)",
      );
      this.exec("CREATE TABLE houses(id INTEGER PRIMARY KEY, owner REFERENCES people(id))");
      this.exec("INSERT INTO people VALUES (1, 2, 10), (2, 1, 11), (9007199254740993, 1, 10)");
      this.exec("INSERT INTO houses VALUES (10, 2), (11, 1)");
    });
    // Without a counter, which only a new row would bring back.
    this.exec("CREATE TABLE reset(id INTEGER PRIMARY KEY AUTOINCREMENT, v)");
    this.exec("INSERT INTO reset VALUES (4, 'four')");
    this.exec("DELETE FROM sqlite_sequence");
    this.exec("create table if not exists  cased (x,  y) -- after it");
    this.exec("CREATE TABLE before(a, b, c /* kept */)");
    this.exec("ALTER TABLE before RENAME TO \"it's after\"");
    this.exec("ALTER TABLE \"it's after\" ADD COLUMN d TEXT DEFAULT 'later'");
    this.exec("ALTER TABLE \"it's after\" RENAME COLUMN b TO bee");
    this.exec("ALTER TABLE \"it's after\" DROP COLUMN c");
    this.exec("INSERT INTO \"it's after\"(a) VALUES (1)");
    this.exec("CREATE UNIQUE INDEX  one_bee ON \"it's after\"(bee, lower(a) COLLATE NOCASE)");
    this.exec("CREATE TABLE strict(i INT, a ANY, t TEXT CHECK (length(t) < 3)) STRICT");
    this.exec("PRAGMA ignore_check_constraints=ON");
    this.exec("INSERT INTO strict VALUES (1, 2.0, 'too long')");
    this.exec("PRAGMA ignore_check_constraints=OFF");
    this.exec("CREATE VIRTUAL TABLE cells USING rtree_i32(id, low, high)");
    this.exec("INSERT INTO cells VALUES (5, -2, 3)");
    this.exec("CREATE VIEW texts AS SELECT i AS id, t AS body FROM strict");
    this.exec("CREATE VIRTUAL TABLE found USING fts5(body, content='texts', content_rowid='id')");
    this.exec("INSERT INTO found(found) VALUES ('rebuild')");
    for (const table of ["people", "houses", "cased", "audit"]) {
      const body = table === "audit" ? "SELECT 1" : "INSERT INTO audit(what) VALUES ('" + table + "')";
      this.exec("CREATE TRIGGER on_" + table + " AFTER INSERT ON " + table + " BEGIN " + body + "; END");
    }
  }
  // What the App's own class finds, and that its triggers run again.
  async search() {
    const before = this.exec("SELECT count(*) AS n FROM audit")[0].n;
    this.exec("INSERT INTO cased VALUES (1, 2)");
    return {
      before,
      after: this.exec("SELECT what FROM audit").map(({ what }) => what),
      found: this.exec("SELECT rowid AS id FROM found WHERE found MATCH 'long'").map(({ id }) => id),
    };
  }
  async matches() {
    const of = (table, word) =>
      this.exec("SELECT rowid AS id FROM " + table + " WHERE " + table + " MATCH '" + word + "'").length;
    return [of("notes", "hello"), of("docs", "outside"), this.exec("SELECT * FROM words").length];
  }
  async made() {
    return this.exec("SELECT name FROM sqlite_master WHERE sql IS NOT NULL")
      .map(({ name }) => name)
      .filter((name) => !name.startsWith("_cf_"));
  }
  async indexed() {
    this.exec("CREATE TABLE big(id INTEGER PRIMARY KEY, a, b)");
    this.exec("CREATE TABLE small(a)");
    this.exec(
      "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 25000) " +
        "INSERT INTO big SELECT i, i * 7919 % 25000, 'b' || i FROM n",
    );
    this.exec("INSERT INTO small VALUES (1)");
    this.exec("CREATE INDEX big_a ON BIG(a)");
    this.exec("CREATE INDEX small_a ON small(a)");
  }
  // Long keys with next to no values, which only the synchronous API is sure to take.
  async keyed() {
    for (let i = 0; i < 1000; i++) this.ctx.storage.kv.put("k".repeat(14_000) + i, i);
  }
  async uncounted() {
    this.exec("CREATE TABLE counted(id INTEGER PRIMARY KEY AUTOINCREMENT)");
    this.exec("INSERT INTO sqlite_sequence(name, seq) VALUES ('counted', NULL)");
  }
  // Of an object an import wrote: what it made first, and how many rows its FTS5 index finds.
  async imported() {
    const [{ n }] = this.exec("SELECT count(*) AS n FROM docs('needle')");
    return { made: await this.made(), found: n };
  }
  async reserved() {
    await this.ctx.storage.put("__organismd_import", 1);
  }

  async contentless() {
    this.exec("CREATE VIRTUAL TABLE secret USING fts5(body, cont='')");
  }
  // Its index leaves out a row of its content.
  async drifted() {
    this.exec("CREATE TABLE posts(id INTEGER PRIMARY KEY, body, draft)");
    this.exec("INSERT INTO posts VALUES (1, 'published', 0), (2, 'secret', 1)");
    this.exec("CREATE VIRTUAL TABLE docs USING fts5(body, content='posts', content_rowid='id')");
    this.exec("INSERT INTO docs(rowid, body) SELECT id, body FROM posts WHERE NOT draft");
  }
  async surrogateSql() {
    this.exec("CREATE TABLE odd(x DEFAULT '\ud800')");
  }
  async surrogateName() {
    this.exec('CREATE VIEW "odd\ud800" AS SELECT 1');
  }
  async surrogateCounter() {
    this.exec("CREATE TABLE counted(id INTEGER PRIMARY KEY AUTOINCREMENT)");
    this.exec("INSERT INTO sqlite_sequence(name, seq) VALUES ('\ud800', 1)");
  }
  async orphaned() {
    await this.drifted();
    this.exec("DROP TABLE posts");
  }
  async hidden() {
    this.exec("CREATE TABLE masks(rowid, oid, _ROWID_)");
  }
  async request() {
    await this.ctx.storage.put({ fine: 1, request: new Request("http://a/") });
  }
  async deleted() {
    await this.values();
    await this.ctx.storage.put("k", 1);
    await this.ctx.storage.sync();
    await this.ctx.storage.deleteAll();
  }
  async cleared() {
    await this.ctx.storage.put("k", 1);
    await this.ctx.storage.delete("k");
  }

  async dump() {
    return this.exec("PRAGMA table_list")
      .filter(({ name }) => !/^(_cf_|sqlite_schema|sqlite_temp)/.test(name))
      .sort((a, b) => (a.name < b.name ? -1 : 1))
      // FTS5 may lay out the same index in another way.
      .filter(({ name }) => !/_(?:data|idx|docsize|config)$/.test(name))
      .map(({ name }) => [
        name,
        // An R-tree's rows come as they went in.
        this.exec('SELECT * FROM "' + name + '"')
          .map((row) => Object.values(row).map(String))
          .sort(),
      ]);
  }
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const [, binding, name, method] = url.pathname.split("/");
    const id = env[binding].idFromName(name);
    const time = url.searchParams.get("time");
    try {
      const object = env[binding].get(id);
      const result = method === "id" ? null : await object[method](...(time ? [Number(time)] : []));
      return Response.json({ id: id.toString(), result: result ?? null });
    } catch (error) {
      return new Response(String(error), { status: 500 });
    }
  },
};
