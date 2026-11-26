// An ordinary Worker exporting the WorkflowEntrypoint `Flow`, bound as
// `FLOW`, and driving its instances over HTTP: create, get, pause, resume,
// terminate and send events.
import { WorkflowEntrypoint } from "cloudflare:workers";

export class Flow extends WorkflowEntrypoint {
  async run(event, step) {
    const first = await step.do("first", async () => `hello ${event.payload.name}`);
    await step.sleep("pause", "1 second");
    const go = await step.waitForEvent("go", { type: "go", timeout: "10 minutes" });
    return `${first}, ${go.payload.word}`;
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
      const instance = await env.FLOW.get(id);
      switch (url.pathname) {
        case "/pause":
          await instance.pause();
          return new Response("paused");
        case "/resume":
          await instance.resume();
          return new Response("resumed");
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
