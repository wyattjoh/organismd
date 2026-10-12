// A private backend: it writes the greeting the Website's pages read.
export default {
  async fetch(request: Request, env: { BUCKET: R2Bucket }) {
    if (request.method !== "PUT") {
      return new Response("Method not allowed", { status: 405 });
    }
    await env.BUCKET.put("greeting", await request.text());
    return new Response(null, { status: 204 });
  },
};
