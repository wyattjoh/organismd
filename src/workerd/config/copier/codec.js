// A Durable Object KV value as JSON text, whatever structured clone can hold:
// {"v":1,"root":ref,"nodes":[node,...]}, where a ref is null, a boolean, a string, a finite number,
// ["u"] (undefined), ["d",number's name], ["i",BigInt in hex] or ["r",index of a node]. The graph is
// flat, so neither depth nor a cycle needs recursion. What the text can't carry is refused.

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

/** Why something can't be exported. */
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
