// An ordinary Worker re-exporting the name of organism's scheduled
// entrypoint from another module.
export * from "./reserved-names.ts";

export default {
  fetch() {
    return new Response("reserved");
  },
};
