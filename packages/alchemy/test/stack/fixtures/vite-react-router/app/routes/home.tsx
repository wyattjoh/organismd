/** @jsxImportSource react */
import { env } from "cloudflare:workers";

// A server component: renders in the Worker on every request, reading the
// Worker's env and a Brokered secret.
const Component = () => (
  <main>
    <h1>{(env as Record<string, string>).GREETING}</h1>
    <p>
      {(env as Record<string, string>).SECRET === "s3cret-value"
        ? "secret matches"
        : "secret missing"}
    </p>
  </main>
);

export default Component;
