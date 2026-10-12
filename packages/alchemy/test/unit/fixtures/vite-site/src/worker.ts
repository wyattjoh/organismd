export default {
  async fetch() {
    const { greet } = await import("./lazy.ts");
    return new Response(greet());
  },
};
