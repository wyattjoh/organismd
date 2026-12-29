// The docs' diagrams, placed with `::Diagram{name="..." caption="..." text="..."}`.
// `text` describes the drawing for screen readers and for the Markdown version.
import type { Html } from "effect/ui/html";

type Point = readonly [x: number, y: number];
type Tone = "live" | "soft" | "quiet";
type Shape =
  | { readonly kind: "box" | "frame"; readonly at: readonly [x: number, y: number, w: number, h: number]; readonly label: string; readonly sub?: string; readonly tone?: Tone }
  | { readonly kind: "arrow"; readonly points: ReadonlyArray<Point>; readonly dashed?: boolean; readonly tone?: Tone; readonly end?: "arrow" | "cross" | "dot" | "none"; readonly both?: boolean }
  | { readonly kind: "text"; readonly at: Point; readonly label: string; readonly anchor?: "start" | "middle" | "end"; readonly tone?: Tone };

const box = (label: string, x: number, y: number, w: number, h: number, more: { sub?: string; tone?: Tone } = {}): Shape => ({ kind: "box", at: [x, y, w, h], label, ...more });
const frame = (label: string, x: number, y: number, w: number, h: number, tone?: Tone): Shape => ({ kind: "frame", at: [x, y, w, h], label, ...(tone && { tone }) });
const arrow = (points: ReadonlyArray<Point>, more: { dashed?: boolean; tone?: Tone; end?: "arrow" | "cross" | "dot" | "none"; both?: boolean } = {}): Shape => ({ kind: "arrow", points, ...more });
const text = (label: string, x: number, y: number, more: { anchor?: "start" | "middle" | "end"; tone?: Tone } = {}): Shape => ({ kind: "text", at: [x, y], label, ...more });

const diagrams: Record<string, { readonly height: number; readonly shapes: ReadonlyArray<Shape> }> = {
  request: {
    height: 384,
    shapes: [
      frame("Your host", 276, 8, 484, 284),
      frame("One app: a workerd process", 500, 40, 244, 160, "live"),
      box("Tailnet client", 0, 56, 116, 44),
      box("Public client", 0, 136, 116, 44),
      box("Cloudflare", 142, 136, 108, 44),
      box("tailscaled", 292, 56, 156, 44),
      box("cloudflared, Pingap", 292, 136, 156, 44),
      box("organismd", 292, 220, 156, 48),
      box("Router", 516, 92, 84, 52),
      box("Workers", 640, 92, 88, 52),
      box("Your S3 bucket", 500, 328, 260, 48),
      arrow([[116, 78], [292, 78]], { tone: "soft" }),
      arrow([[116, 158], [142, 158]], { tone: "soft" }),
      arrow([[250, 158], [292, 158]], { tone: "soft" }),
      arrow([[448, 78], [474, 78], [474, 110], [516, 110]], { tone: "soft" }),
      arrow([[448, 158], [474, 158], [474, 128], [516, 128]], { tone: "soft" }),
      arrow([[600, 118], [640, 118]], { tone: "soft" }),
      arrow([[448, 244], [622, 244], [622, 200]], { dashed: true }),
      text("starts, checks, stops", 460, 264),
      arrow([[370, 268], [370, 352], [500, 352]], { dashed: true }),
      text("lease, registry, artifacts", 380, 316),
      arrow([[700, 200], [700, 328]]),
      text("app data", 690, 316, { anchor: "end" }),
    ],
  },
  roll: {
    height: 264,
    shapes: [
      ...([["Commit", 150], ["Ready", 320], ["Recorded", 430], ["Traffic moves", 550], ["Old stops", 690]] as const).flatMap(([label, x]) => [
        text(label, x, 22, { anchor: "middle" }),
        arrow([[x, 34], [x, 206]], { dashed: true, end: "none" }),
      ]),
      text("Old process", 0, 75),
      text("New process", 0, 135),
      text("Registry", 0, 194),
      box("serving", 150, 56, 400, 30, { tone: "live" }),
      box("hands over", 550, 56, 140, 30, { tone: "quiet" }),
      box("starting", 150, 116, 170, 30, { tone: "quiet" }),
      box("ready, waiting", 320, 116, 230, 30, { tone: "quiet" }),
      box("serving", 550, 116, 210, 30, { tone: "live" }),
      arrow([[150, 190], [430, 190]], { end: "dot", tone: "soft" }),
      text("one write", 442, 194),
      arrow([[320, 146], [320, 246], [340, 246]], { dashed: true }),
      text("not ready in time: stopped, and the old process keeps serving", 348, 250, { anchor: "start" }),
    ],
  },
  recovery: {
    height: 330,
    shapes: [
      frame("Lost host", 0, 32, 200, 200, "quiet"),
      box("App processes", 16, 72, 168, 44, { tone: "quiet" }),
      box("Local copies", 16, 160, 168, 44, { tone: "quiet" }),
      frame("Your bucket", 270, 8, 220, 224, "soft"),
      box("_organism/", 286, 48, 188, 72, { sub: "apps, code, secrets" }),
      box("one prefix per app", 286, 140, 188, 72, { sub: "objects, KV, D1, R2" }),
      box("Age identity", 270, 264, 220, 56, { sub: "from your own backup", tone: "soft" }),
      frame("New host", 560, 32, 200, 200),
      box("organismd", 576, 72, 168, 44),
      box("App processes", 576, 172, 168, 44, { tone: "live" }),
      arrow([[200, 132], [270, 132]]),
      text("saved", 235, 122, { anchor: "middle" }),
      arrow([[490, 84], [576, 84]], { tone: "soft" }),
      text("restores", 525, 74, { anchor: "middle" }),
      arrow([[490, 292], [530, 292], [530, 104], [576, 104]], { tone: "soft" }),
      text("unseals", 540, 296),
      arrow([[660, 116], [660, 172]]),
      text("starts", 670, 149),
    ],
  },
  trust: {
    height: 316,
    shapes: [
      frame("Your host: trusted", 0, 8, 760, 300),
      frame("App A, sandboxed", 20, 48, 300, 160, "soft"),
      frame("App B, sandboxed", 440, 48, 300, 160, "soft"),
      box("Worker 1", 36, 92, 120, 44),
      box("Worker 2", 184, 92, 120, 44),
      box("Worker 3", 530, 92, 120, 44),
      arrow([[156, 114], [184, 114]], { both: true }),
      text("one process, shared data", 170, 178, { anchor: "middle" }),
      arrow([[320, 114], [380, 114]], { end: "cross" }),
      arrow([[440, 114], [380, 114]], { end: "cross" }),
      text("blocked by", 380, 146, { anchor: "middle" }),
      text("Landlock", 380, 164, { anchor: "middle" }),
      box("organismd", 250, 236, 260, 52, { sub: "credentials, API" }),
      arrow([[170, 208], [170, 262], [222, 262]], { end: "cross" }),
      arrow([[590, 208], [590, 262], [538, 262]], { end: "cross" }),
    ],
  },
};

const headOf = ([[px, py], [x, y]]: readonly [Point, Point]) => {
  const length = Math.hypot(x - px, y - py);
  const [ux, uy] = [(x - px) / length, (y - py) / length];
  return `M${x} ${y}L${x - 8 * ux + 4 * uy} ${y - 8 * uy - 4 * ux}L${x - 8 * ux - 4 * uy} ${y - 8 * uy + 4 * ux}Z`;
};

const draw = <M>(h: Html.H<M>, shape: Shape, at: number) => {
  const tone = shape.tone === undefined ? undefined : `d-${shape.tone}`;
  if (shape.kind === "text") {
    return h.svgText.key(String(at)).class("d-label", tone).attrs({ x: String(shape.at[0]), y: String(shape.at[1]), "text-anchor": shape.anchor ?? "start" }).children(shape.label);
  }
  if (shape.kind === "arrow") {
    const last = shape.points.slice(-2) as unknown as readonly [Point, Point];
    const [x, y] = last[1];
    const end = shape.end ?? "arrow";
    return h.g.key(String(at)).class("d-arrow", tone, shape.dashed && "d-dashed").children(
      h.path.class("d-line").attr("d", `M${shape.points.map((point) => point.join(" ")).join("L")}`),
      end === "arrow" && h.path.class("d-head").attr("d", headOf(last)),
      end === "dot" && h.path.class("d-head").attr("d", `M${x - 5} ${y}a5 5 0 1 0 10 0a5 5 0 1 0-10 0`),
      end === "cross" && h.path.class("d-cross").attr("d", `M${x - 6} ${y - 6}l12 12M${x + 6} ${y - 6}l-12 12`),
      shape.both === true && h.path.class("d-head").attr("d", headOf([shape.points[1]!, shape.points[0]!])),
    );
  }
  const [left, top, width, height] = shape.at;
  const middle = String(left + width / 2);
  const isFrame = shape.kind === "frame";
  return h.g.key(String(at)).class(`d-${shape.kind}`, tone).children(
    h.rect.attrs({ x: String(left), y: String(top), width: String(width), height: String(height), rx: "8" }),
    h.svgText
      .attrs(isFrame
        ? { x: String(left + 16), y: String(top + 22) }
        : { x: middle, y: String(top + height / 2 + (shape.sub === undefined ? 4 : -5)), "text-anchor": "middle" })
      .children(shape.label),
    shape.sub !== undefined && h.svgText.class("d-sub").attrs({ x: middle, y: String(top + height / 2 + 14), "text-anchor": "middle" }).children(shape.sub),
  );
};

export const Diagram = <M>(h: Html.H<M>, { name = "", caption = "", text = "" }: Readonly<Record<string, string>>) => {
  const diagram = diagrams[name];
  if (diagram === undefined) throw new Error(`There is no diagram named "${name}"`);
  return h.figure.class("diagram").children(
    h.div.class("diagram-scroll").attr("tabindex", "0").children(
      h.svg
        .attrs({ viewBox: `-1 0 762 ${diagram.height}`, role: "img", "aria-label": text })
        .children(diagram.shapes.map((shape, at) => draw(h, shape, at))),
    ),
    h.figcaption(caption),
  );
};
