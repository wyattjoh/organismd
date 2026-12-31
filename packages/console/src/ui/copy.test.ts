import { test } from "bun:test";
import * as Effect from "effect/Effect";
import { HtmlLocator, HtmlScene } from "effect/ui/html/testing";
import { CopyButtonNoDeps, CopyMessage, CopyText, CopyValueNoDeps } from "./copy.ts";

test("the copy button says whether the text was copied", () =>
  Effect.runPromise(
    Effect.gen(function* () {
      const button = HtmlLocator.role("button", { name: "Copy App status" });
      const scene = yield* HtmlScene.make(CopyButtonNoDeps, { text: "{}", label: "App status" });
      scene
        .click(button)
        .resolve(CopyText, CopyMessage.SucceededCopyText())
        .expect(button)
        .toHaveText("Copied");
      scene
        .click(button)
        .resolve(CopyText, CopyMessage.FailedCopyText())
        .expect(button)
        .toHaveText("Couldn't copy");
    }).pipe(Effect.scoped),
  ));

test("a cut Version shows whole on hover and copies whole", () =>
  Effect.runPromise(
    Effect.gen(function* () {
      const text = "v5c88b0140f5e4d3c2b1a5c88b0140f5e4d3c2b1a";
      const button = HtmlLocator.role("button", { name: `Copy Version ${text}` });
      const scene = yield* HtmlScene.make(CopyValueNoDeps, { text, label: "Version" });
      scene.expect(button).toHaveAttribute("title", `${text}\nClick to copy`);
      scene
        .click(button)
        .resolve(CopyText, CopyMessage.SucceededCopyText())
        .expect(button)
        .toHaveText("Copied");
    }).pipe(Effect.scoped),
  ));
