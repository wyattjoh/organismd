// An ordinary Worker importing one Node built-in only for its side effects,
// as Effect's Node platform leaves `node:string_decoder`, and using another.
import "node:string_decoder";
import { createHash } from "node:crypto";

export default {
  fetch: () => new Response(createHash("sha256").update("node").digest("hex")),
};
