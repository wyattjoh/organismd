import { createFileRoute } from "@tanstack/react-router";
import { createServerFn } from "@tanstack/react-start";
import { env } from "../env.ts";

// Runs on the server: reads the bucket and a Brokered secret.
const getPage = createServerFn({ method: "GET" }).handler(async () => {
  const object = await env.BUCKET.get("greeting");
  return {
    greeting: object === null ? "no greeting yet" : await object.text(),
    secret: env.SECRET === "s3cret-value" ? "secret matches" : "secret missing",
  };
});

export const Route = createFileRoute("/")({
  loader: () => getPage(),
  component: Home,
});

function Home() {
  const page = Route.useLoaderData();
  return (
    <main>
      <h1>{page.greeting}</h1>
      <p>{page.secret}</p>
    </main>
  );
}
