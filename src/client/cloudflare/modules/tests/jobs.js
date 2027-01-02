// Delivers what Cloudflare delivers besides requests.
export default {
  async fetch(request, env) {
    const message = { id: "1", timestamp: new Date(0), body: 1, attempts: 1 };
    const queued = await env.COPIER.queue("jobs", [message]);
    const scheduled = await env.COPIER.scheduled({ cron: "* * * * *" });
    return Response.json({ queued, scheduled });
  },
};
