// An ordinary Worker exporting the WorkflowEntrypoint `Flow`, bound as
// `FLOW`, and driving its instances over HTTP: create, get, pause, resume,
// restart, terminate and send events. Each run counts itself in `MARKS`
// right before it waits for its event, so a test knows it is waiting there.
import { WorkflowEntrypoint } from "cloudflare:workers";

export class Flow extends WorkflowEntrypoint {
  async run(event, step) {
    const name = event.payload.name;
    const started = await step.do("start", async () => Date.now());
    await step.sleep("pause", "2 seconds");
    const woke = await step.do("woke", async () => Date.now());
    await step.do("mark", async () => {
      const runs = Number((await this.env.MARKS.get(name)) ?? 0) + 1;
      await this.env.MARKS.put(name, String(runs));
    });
    const go = await step.waitForEvent("go", { type: "go", timeout: "10 minutes" });
    return { greeting: `hello ${name}, ${go.payload.word}`, slept: woke - started >= 2000 };
  }
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const id = url.searchParams.get("id");
    try {
      if (url.pathname === "/start") {
        const instance = await env.FLOW.create({ id, params: { name: id } });
        return new Response(instance.id);
      }
      if (url.pathname === "/marked") {
        return new Response(`marked ${(await env.MARKS.get(id)) ?? 0}`);
      }
      if (url.pathname === "/alias") {
        const instance = await env.FLOW_ALIAS.get(id);
        return Response.json({ id: instance.id, status: await instance.status() });
      }
      const instance = await env.FLOW.get(id);
      switch (url.pathname) {
        case "/pause":
          await instance.pause();
          return new Response("paused");
        case "/resume":
          await instance.resume();
          return new Response("resumed");
        case "/restart":
          await instance.restart();
          return new Response("restarted");
        case "/terminate":
          await instance.terminate();
          return new Response("terminated");
        case "/event":
          await instance.sendEvent({ type: "go", payload: { word: url.searchParams.get("word") } });
          return new Response("sent");
        default:
          return new Response(JSON.stringify(await instance.status()));
      }
    } catch (error) {
      return new Response(`failed: ${error}`, { status: 500 });
    }
  },
};
