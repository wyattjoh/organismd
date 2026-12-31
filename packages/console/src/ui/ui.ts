// The primitives the console's views share, in the website's visual language:
// flat panels, hairlines and bordered tags.
import type { Html } from "effect/ui/html";
import type { Health, InstanceHealth } from "../status.ts";

/**
 * A quiet text button: a panel's own action.
 */
export const TextButton = <M>(h: Html.H<M>) =>
  h.button
    .attr("type", "button")
    .class(
      "inline-flex cursor-pointer items-center text-[12px] whitespace-nowrap text-muted transition-colors duration-150 hover:text-soft",
    );

/**
 * The status colours a {@link Tag} can take.
 */
export type Tone = "violet" | "green" | "red" | "cyan" | "amber" | "neutral";

// The dot a toned Tag opens with; a neutral one has none.
const tones: Record<Tone, string> = {
  violet: "before:bg-violet",
  green: "before:bg-live",
  red: "before:bg-err",
  cyan: "before:bg-info",
  amber: "before:bg-warn",
  neutral: "before:hidden",
};

/**
 * The website's bordered tag, with a dot in its tone.
 */
export const Tag = <M>(h: Html.H<M>, tone: Tone) =>
  h.span.class(
    "inline-flex h-6 shrink-0 items-center rounded-[6px] border border-edge bg-canvas px-2 text-[12px] font-medium whitespace-nowrap text-ink before:mr-1.5 before:size-[7px] before:rounded-full",
    tones[tone],
  );

/**
 * Whether an App's Instance serves its Version, as a Yes/No {@link Tag}.
 */
export const ConvergedTag = <M>(h: Html.H<M>, converged: boolean) =>
  Tag(h, converged ? "green" : "violet").children(converged ? "Yes" : "No");

/**
 * The tone and label each App {@link Health} renders with.
 */
export const HEALTH: Record<Health, { tone: Tone; label: string }> = {
  healthy: { tone: "green", label: "Healthy" },
  rolling: { tone: "violet", label: "Rolling out" },
  degraded: { tone: "amber", label: "Degraded" },
  down: { tone: "red", label: "Down" },
  deleting: { tone: "neutral", label: "Deleting" },
  empty: { tone: "cyan", label: "No Version" },
};

/**
 * The tone and label each {@link InstanceHealth} renders with.
 */
export const INSTANCE_HEALTH: Record<InstanceHealth, { tone: Tone; label: string }> = {
  ready: { tone: "green", label: "Ready" },
  starting: { tone: "violet", label: "Starting" },
  "not ready": { tone: "amber", label: "Not ready" },
  backoff: { tone: "amber", label: "Backoff" },
  exited: { tone: "red", label: "Exited" },
};

const dot: Record<Tone, string> = {
  violet: "bg-violet",
  green: "bg-live",
  red: "bg-err",
  cyan: "bg-info",
  amber: "bg-warn",
  neutral: "bg-muted",
};

/**
 * A status dot, for where a {@link Tag} already names the state or has no room.
 */
export const StatusDot = <M>(h: Html.H<M>, tone: Tone) =>
  h.span.attr("aria-hidden", "true").class("size-[7px] shrink-0 rounded-full", dot[tone]);

/**
 * One figure of the overview, a cell of the hairline grid around it.
 */
export const StatCard = <M>(
  h: Html.H<M>,
  { label, value, unit }: { label: string; value: number | string; unit?: string | undefined },
) =>
  h.div
    .class("flex min-w-0 flex-1 basis-[190px] flex-col gap-1 bg-panel px-6 py-5")
    .children(
      h.span.class("text-[14px] text-muted").children(label),
      h.span
        .class("text-[34px] leading-tight font-semibold tracking-[-0.045em] tabular-nums")
        .children(
          String(value),
          unit !== undefined && h.span.class("text-[20px] text-muted").children(unit),
        ),
    );
