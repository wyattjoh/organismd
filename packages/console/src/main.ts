import "./styles.css";
import { Effect, Layer } from "effect";
import { Router } from "effect/ui";
import { BrowserHost, BrowserRouter } from "effect/ui/html";
import { Console } from "./console.ts";
import { Live } from "./data.ts";
import { AppRoute } from "./routes.ts";

// Every page draws the live feed, so there is no older state to bring back, and
// focus stays on the link that was used.
const Pages = BrowserRouter.layer({ routes: AppRoute, restore: false, focus: false });

const Main = BrowserHost.mount(
  Console,
  Router.props(AppRoute),
  document.getElementById("root")!,
).pipe(Layer.provide([Pages, Live.layer]));

Layer.launch(Main).pipe(Effect.runFork);
