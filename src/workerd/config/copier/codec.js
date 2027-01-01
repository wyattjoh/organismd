// A Durable Object KV value as JSON text, whatever structured clone can hold:
// {"v":1,"root":ref,"nodes":[node,...]}, where a ref is null, a boolean, a string, a finite number,
// ["u"] (undefined), ["d",number's name], ["i",BigInt in hex] or ["r",index of a node]. The graph is
// flat, so neither depth nor a cycle needs recursion. What the text can't carry is refused.

/** The entry that marks an object while an import writes it. An App that uses it can't be copied. */
export const MARK = "__organismd_import";

// A reader refuses more than this, so nothing past it is written.
const LIMITS = { text: 32 << 20, nodes: 2_000_000, buffer: 64 << 20, bigint: 1 << 16 };
const own = Object.getOwnPropertyDescriptor;
const VIEWS = [
  Int8Array,
  Uint8Array,
  Uint8ClampedArray,
  Int16Array,
  Uint16Array,
  Int32Array,
  Uint32Array,
  globalThis.Float16Array,
  Float32Array,
  Float64Array,
  BigInt64Array,
  BigUint64Array,
  DataView,
].filter(Boolean);
const VIEW_BY_NAME = new Map(VIEWS.map((c) => [c.name, c]));
const ERRORS = [
  Error,
  EvalError,
  RangeError,
  ReferenceError,
  SyntaxError,
  TypeError,
  URIError,
  AggregateError,
];
const ERROR_BY_NAME = new Map(ERRORS.map((c) => [c.name, c]));
const BOXES = new Map([
  [Number.prototype, "Number"],
  [String.prototype, "String"],
  [Boolean.prototype, "Boolean"],
  [BigInt.prototype, "BigInt"],
]);

/** Why something can't be copied. */
export class Refused extends Error {}
const refuse = (why) => {
  throw new Refused(why);
};
const typeName = (v) => Object.getPrototypeOf(v)?.constructor?.name ?? "unknown";
const hexBig = (n) => (n < 0n ? "-" : "") + (n < 0n ? -n : n).toString(16);

export function base64(buffer) {
  const bytes = new Uint8Array(buffer);
  if (bytes.toBase64) return bytes.toBase64();
  let binary = "";
  for (let i = 0; i < bytes.length; i += 32768) {
    binary += String.fromCharCode.apply(null, bytes.subarray(i, i + 32768));
  }
  return btoa(binary);
}

export function unbase64(text) {
  if (Uint8Array.fromBase64) return Uint8Array.fromBase64(text);
  return Uint8Array.from(atob(text), (character) => character.charCodeAt(0));
}

// A view on a resizable buffer may follow its length. The value is this reader's own copy, so probe
// by resizing it: a view of a fixed length is out of bounds once its last byte is gone.
function tracksLength(view) {
  const { buffer, byteOffset, byteLength } = view;
  if (!buffer.resizable) return false;
  const length = buffer.byteLength;
  if (byteLength === 0) {
    const grown = byteOffset + (view.BYTES_PER_ELEMENT ?? 1);
    // One that can never hold anything reads the same either way.
    if (grown <= length || grown > buffer.maxByteLength) return false;
    buffer.resize(grown);
    const tracks = view.byteLength > 0;
    buffer.resize(length);
    return tracks;
  }
  const short = byteOffset + byteLength - 1;
  const tail = new Uint8Array(buffer).slice(short);
  buffer.resize(short);
  try {
    // Both throw out of bounds.
    if (view instanceof DataView) view.byteLength;
    else view.at(0);
    return true;
  } catch {
    return false;
  } finally {
    buffer.resize(length);
    new Uint8Array(buffer).set(tail, short);
  }
}

export function encode(value) {
  const ids = new Map();
  const objs = [];
  const nodes = [];
  let bufferBytes = 0;
  const ref = (v) => {
    switch (typeof v) {
      case "string":
      case "boolean":
        return v;
      case "undefined":
        return ["u"];
      case "number":
        return Object.is(v, -0) ? ["d", "-0"] : Number.isFinite(v) ? v : ["d", String(v)];
      case "bigint": {
        const hex = hexBig(v);
        if (hex.length > LIMITS.bigint) refuse("a BigInt is too large");
        return ["i", hex];
      }
      case "object": {
        if (v === null) return null;
        let id = ids.get(v);
        if (id === undefined) {
          id = objs.length;
          ids.set(v, id);
          objs.push(v);
        }
        return ["r", id];
      }
      default:
        return refuse("unsupported type " + typeof v);
    }
  };
  const props = (o, skip) =>
    Object.keys(o)
      .filter((k) => k !== skip)
      .map((k) => [k, ref(o[k])]);
  const root = ref(value);
  for (let i = 0; i < objs.length; i++) {
    const o = objs[i];
    const p = Object.getPrototypeOf(o);
    if (p === Object.prototype || p === null) nodes.push(["O", props(o)]);
    else if (p === Array.prototype) nodes.push(["A", o.length, props(o)]);
    else if (p === Map.prototype) nodes.push(["M", Array.from(o, ([k, v]) => [ref(k), ref(v)])]);
    else if (p === Set.prototype) nodes.push(["S", Array.from(o, ref)]);
    else if (p === Date.prototype) {
      const t = o.getTime();
      nodes.push(["D", Number.isNaN(t) ? null : t]);
    } else if (p === RegExp.prototype) nodes.push(["X", o.source, o.flags]);
    else if (BOXES.has(p)) {
      const raw = o.valueOf();
      nodes.push(["P", BOXES.get(p), ref(raw)]);
    } else if (p === ArrayBuffer.prototype) {
      bufferBytes += o.resizable ? o.maxByteLength : o.byteLength;
      if (bufferBytes > LIMITS.buffer) refuse("its buffers are too large");
      nodes.push(["B", base64(o), o.resizable ? o.maxByteLength : null]);
    } else if (VIEW_BY_NAME.get(p.constructor?.name)?.prototype === p) {
      const dv = p === DataView.prototype;
      nodes.push([
        "V",
        p.constructor.name,
        ref(o.buffer),
        o.byteOffset,
        tracksLength(o) ? null : dv ? o.byteLength : o.length,
      ]);
    } else if (ERROR_BY_NAME.get(p.constructor?.name)?.prototype === p) {
      // V8 makes the captured stack an accessor; read every property as a value.
      const fields = Object.getOwnPropertyNames(o).map((k) => [
        k,
        ref(o[k]),
        own(o, k).enumerable ? 1 : 0,
      ]);
      nodes.push(["E", p.constructor.name, fields]);
    } else if (globalThis.DOMException && p === DOMException.prototype) {
      nodes.push(["F", o.name, o.message, ref(o.stack), props(o, "stack")]);
    } else if (globalThis.Headers && p === Headers.prototype) nodes.push(["H", Array.from(o)]);
    else refuse("unsupported type " + typeName(o));
    if (objs.length > LIMITS.nodes) refuse("too many objects");
  }
  const text = JSON.stringify({ v: 1, root, nodes });
  if (text.length > LIMITS.text) refuse("encoded value too large");
  return text;
}

const bad = (why) => refuse("damaged value: " + why);
const str = (s) => (typeof s === "string" ? s : bad("expected a string"));
const list = (a) => (Array.isArray(a) ? a : bad("expected a list"));
const uint = (n, max) => (Number.isInteger(n) && n >= 0 && n <= max ? n : bad("a bad length"));
// Never an assignment: a key may be "__proto__".
const define = (o, key, value, enumerable = true) =>
  Object.defineProperty(o, str(key), { value, enumerable, writable: true, configurable: true });

/** The value of an encoded document, already parsed. Nothing in it is run. */
export function decode(document) {
  try {
    return build(document);
  } catch (error) {
    if (error instanceof Refused) throw error;
    return bad(String(error?.message).slice(0, 120));
  }
}

function build(document) {
  if (document?.v !== 1) bad("an unknown version");
  const nodes = list(document.nodes);
  if (nodes.length > LIMITS.nodes) bad("too many objects");
  const out = new Array(nodes.length);
  const number = (kind) => {
    if (kind === "-0") return -0;
    return ["NaN", "Infinity", "-Infinity"].includes(kind) ? Number(kind) : bad("a bad number");
  };
  const bigint = (hex) => {
    if (str(hex).length > LIMITS.bigint || !/^-?[0-9a-f]+$/.test(hex)) bad("a bad BigInt");
    return hex[0] === "-" ? -BigInt("0x" + hex.slice(1)) : BigInt("0x" + hex);
  };
  const val = (r) => {
    if (r === null || typeof r === "string" || typeof r === "boolean") return r;
    if (typeof r === "number") return Number.isFinite(r) ? r : bad("a bad number");
    switch (list(r)[0]) {
      case "u":
        return undefined;
      case "d":
        return number(r[1]);
      case "i":
        return bigint(r[1]);
      case "r":
        return out[uint(r[1], nodes.length - 1)];
      default:
        return bad("an unknown reference");
    }
  };
  let bufferBytes = 0;
  const buffer = (text, max) => {
    const bytes = unbase64(str(text));
    bufferBytes += max === null ? bytes.length : uint(max, LIMITS.buffer);
    if (bufferBytes > LIMITS.buffer) bad("its buffers are too large");
    if (max === null) return bytes.buffer;
    const resizable = new ArrayBuffer(bytes.length, { maxByteLength: max });
    new Uint8Array(resizable).set(bytes);
    return resizable;
  };
  // First what needs no other object, then views and boxes, then what the objects hold.
  nodes.forEach((node, i) => {
    const [tag, a, b] = list(node);
    switch (tag) {
      case "O":
        out[i] = {};
        break;
      case "A":
        out[i] = new Array(uint(a, 2 ** 32 - 1));
        break;
      case "M":
        out[i] = new Map();
        break;
      case "S":
        out[i] = new Set();
        break;
      case "D":
        out[i] = new Date(a === null ? NaN : Number.isInteger(a) ? a : bad("a bad date"));
        break;
      case "X":
        out[i] = new RegExp(str(a), str(b));
        break;
      case "B":
        out[i] = buffer(a, b);
        break;
      case "E": {
        const Class = ERROR_BY_NAME.get(a) ?? bad("an unknown error class");
        out[i] = Class === AggregateError ? new Class([]) : new Class();
        break;
      }
      case "F":
        out[i] = new DOMException(str(b), str(a));
        break;
      case "H":
        out[i] = new Headers(list(a).map((pair) => [str(pair[0]), str(pair[1])]));
        break;
      case "P":
      case "V":
        break;
      default:
        bad("an unknown kind of object");
    }
  });
  nodes.forEach(([tag, a, b, offset, length], i) => {
    if (tag === "P") {
      const raw = Array.isArray(b) && b[0] === "r" ? bad("a bad box") : val(b);
      const boxes = ["Number", "String", "Boolean", "BigInt"];
      if (!boxes.includes(a) || typeof raw !== a.toLowerCase()) bad("a bad box");
      out[i] = Object(raw);
    } else if (tag === "V") {
      const View = VIEW_BY_NAME.get(a) ?? bad("an unknown view");
      const viewed = val(b);
      if (!(viewed instanceof ArrayBuffer)) bad("a view of no buffer");
      const size = viewed.byteLength;
      // Without a length it follows its buffer's.
      const rest = length === null ? [] : [uint(length, size)];
      out[i] = new View(viewed, uint(offset, size), ...rest);
    }
  });
  nodes.forEach(([tag, a, b, c, d], i) => {
    const o = out[i];
    const fill = (entries) => {
      for (const [key, value] of list(entries)) define(o, key, val(value));
    };
    if (tag === "O") fill(a);
    else if (tag === "A") {
      if (list(b).some(([key]) => key === "length")) bad("a list's length among its items");
      fill(b);
    } else if (tag === "M") for (const [key, value] of list(a)) o.set(val(key), val(value));
    else if (tag === "S") for (const value of list(a)) o.add(val(value));
    else if (tag === "E") {
      // What the constructor made goes, so that only the file's properties remain, in their order.
      for (const key of Object.getOwnPropertyNames(o)) delete o[key];
      for (const [key, value, enumerable] of list(b)) {
        const field = val(value);
        // V8 stores such a name or message, but can't read it back.
        const needsText = key === "name" || key === "message";
        if (needsText && typeof field !== "string") bad("an error's name or message is no string");
        define(o, key, field, !!enumerable);
      }
    } else if (tag === "F") {
      define(o, "stack", val(c), false);
      fill(d);
    }
  });
  return val(document.root);
}
