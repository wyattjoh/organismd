import { expect, test } from "bun:test";
import { fileURLToPath } from "node:url";
import { build } from "vite";

const builtStyles = async (): Promise<string> => {
  const result = await build({
    root: fileURLToPath(new URL("..", import.meta.url)),
    logLevel: "silent",
    build: { write: false },
  });
  const outputs = Array.isArray(result) ? result : [result];
  return outputs
    .flatMap((built) => ("output" in built ? built.output : []))
    .flatMap((file) =>
      file.type === "asset" && file.fileName.endsWith(".css") ? [String(file.source)] : [],
    )
    .join("");
};

test("the build keeps the sidebar slide's duration", async () => {
  const css = await builtStyles();
  for (const side of ["old", "new"]) {
    const rules = css
      .split("}")
      .filter((rule) => rule.includes(`::view-transition-${side}(sidebar)`))
      .join("}");
    expect(rules).toMatch(/\.26s|260ms/);
    expect(rules).not.toContain("animation:none");
  }
}, 30_000);
