// Another Worker with a binding to an exported class, which calls its objects as it likes.
export default {
  async fetch(request, env) {
    const { id, method, args, signed } = await request.json();
    if (signed) args.push(new TextEncoder().encode(signed));
    try {
      const answer = await env.ROOM.get(env.ROOM.idFromString(id))[method](...args);
      const { run, response } = answer ?? {};
      return Response.json({ run, status: response?.status, body: await response?.text() });
    } catch (error) {
      return Response.json({ error: error.message });
    }
  },
};
