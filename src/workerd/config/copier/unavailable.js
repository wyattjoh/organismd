// What everyone gets while the copier runs: callers of the App, and any call out of the copier.
export default {
  fetch() {
    return new Response("This App is stopped while its Durable Objects are copied.\n", {
      status: 503,
      headers: { "retry-after": "30" },
    });
  },
};
