import { expect, test } from "bun:test";
import { highlightJson, JsonBlock } from "./json-panel.ts";
import { renderView } from "./render.test-util.ts";

const value = { name: 'a "quoted": key', count: -1.5e3, on: true, none: null, list: ["x", 2] };
const json = JSON.stringify(value, null, 2);

test("highlighting keeps the JSON's text and tells its parts apart", () => {
  const tokens = highlightJson(json);
  expect(tokens.map(([text]) => text).join("")).toBe(json);
  const colour = (text: string) => tokens.find(([token]) => token === text)?.[1];
  expect(colour('"name"')).toBe("text-soft");
  expect(colour(JSON.stringify(value.name))).toBe("text-ink");
  expect(colour("-1500")).toBe("text-warn");
  expect(colour("true")).toBe("text-info");
  expect(colour("null")).toBe("text-info");
});

test("a JSON block names what it shows and offers to copy it", async () => {
  const markup = await renderView((h) => JsonBlock(h, { label: "App status", value }));
  expect(markup).toContain('<section aria-label="App status"');
  expect(markup).toContain('aria-label="Copy App status"');
});
