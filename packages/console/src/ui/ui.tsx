// Primitives ported from workflow-editor's components/_ui, re-pointed at the
// tokens in styles.css. Shared by the console's views.
import { cva, type VariantProps } from "class-variance-authority";
import { clsx, type ClassValue } from "clsx";
import { useRef, type ComponentProps, type KeyboardEvent, type ReactNode } from "react";
import { twMerge } from "tailwind-merge";
import type { Health, InstanceHealth } from "../status.ts";

/**
 * Joins class names, letting later Tailwind classes win.
 */
export const cn = (...inputs: ClassValue[]) => twMerge(clsx(inputs));

/**
 * The button styles of workflow-editor's `Button`.
 */
export const buttonVariants = cva(
  "group inline-flex cursor-pointer items-center justify-center whitespace-nowrap outline-none select-none focus-visible:ring-2 focus-visible:ring-violet/60 disabled:pointer-events-none",
  {
    variants: {
      variant: {
        field:
          "shadow-surface ease-power3-in-out rounded-[8px] bg-field font-medium text-white/80 transition-[background-color,color] duration-150 text-etched hover:bg-field-hover hover:text-white active:bg-field-active",
        accent:
          "ease-power3-in-out rounded-[8px] bg-accent bg-[linear-gradient(0deg,rgb(255_255_255/0)_0%,rgb(255_255_255/0.1)_100%)] font-medium text-white shadow-accent transition-[background-color] duration-150 text-etched hover:bg-accent-hover",
        ghost:
          "ease-power3-in-out rounded-[8px] transition-[background-color] duration-150 hover:bg-white/4 active:bg-white/6",
        raised:
          "shadow-raised ease-power3-in-out rounded-[8px] border border-black bg-linear-to-t from-field via-field via-50% to-field-top text-white transition-colors duration-150",
        crumb:
          "ease-power3-in-out rounded-[6px] font-normal text-ink/30 transition-colors duration-150 text-etched hover:text-white/70",
        nav: "ease-power3-in-out rounded-[10px] border border-transparent text-white/32 transition-[color] duration-150 hover:text-white/60 aria-[current=page]:border-black aria-[current=page]:bg-linear-to-l aria-[current=page]:from-field aria-[current=page]:via-field aria-[current=page]:via-50% aria-[current=page]:to-field-top aria-[current=page]:text-white aria-[current=page]:shadow-raised",
        tab: "ease-power3-in-out relative rounded-[2px] bg-linear-to-t from-field via-field via-50% to-[#222229] font-medium text-[#989899] shadow-[0_2px_4px_-1px_rgb(0_0_0/0.5),inset_0_0.8px_0_#4b4c4d,inset_0_1px_1px_rgb(255_255_255/0.12)] transition-[color] duration-300 hover:text-[#c2c2c3]",
      },
      size: {
        xs: "h-6 px-2 text-[12px] leading-6",
        field: "h-8 gap-2 pr-2 pl-1.5 text-[14px] leading-6",
        crumb: "-mx-1 h-6 px-1 text-[14px] leading-6",
        icon: "size-8",
        "icon-lg": "size-9",
        tab: "px-4 py-1.5 text-[14px] leading-5 tracking-[-0.26px]",
      },
    },
    defaultVariants: { variant: "field", size: "field" },
  },
);

/**
 * workflow-editor's `Button`: always pick an explicit variant.
 */
export const Button = ({
  variant,
  size,
  className,
  ...props
}: VariantProps<typeof buttonVariants> & ComponentProps<"button">) => (
  <button type="button" className={cn(buttonVariants({ variant, size }), className)} {...props} />
);

/**
 * The status colours a {@link Tag} can take.
 */
export type Tone = "violet" | "green" | "red" | "cyan" | "amber" | "neutral";

const tones: Record<Tone, string> = {
  violet: "bg-[#551dff]/5 text-violet",
  green: "bg-ok/5 text-ok",
  red: "bg-err/5 text-err",
  cyan: "bg-info/14 text-info",
  amber: "bg-warn/8 text-warn",
  neutral: "bg-white/5 text-white/70",
};

const toneGlow: Record<Tone, string> = {
  violet: "0 4px 6px rgb(127 89 240 / 0.4)",
  green: "0 4px 6px rgb(66 188 105 / 0.4)",
  red: "0 4px 6px rgb(240 89 89 / 0.4)",
  cyan: "0 4px 6px rgb(99 89 240 / 0.4)",
  amber: "0 4px 6px rgb(255 181 117 / 0.3)",
  neutral: "none",
};

/**
 * A small status badge.
 */
export const Tag = ({
  tone,
  children,
  className,
}: {
  tone: Tone;
  children: ReactNode;
  className?: string | undefined;
}) => (
  <span
    style={{ textShadow: `0 -1px 0.25px rgb(0 0 0 / 0.32), ${toneGlow[tone]}` }}
    className={cn(
      "relative inline-flex h-6 shrink-0 items-center overflow-clip rounded-[8px] bg-[linear-gradient(178deg,rgb(255_255_255/0.02)_3.85%,rgb(255_255_255/0)_75%)] px-1.5 text-[12px] leading-6 font-[550] whitespace-nowrap shadow-tag",
      tones[tone],
      className,
    )}
  >
    {children}
  </span>
);

/**
 * Whether an App's Instance serves its Version, as a Yes/No {@link Tag}.
 */
export const ConvergedTag = ({ converged }: { converged: boolean }) => (
  <Tag tone={converged ? "green" : "violet"}>{converged ? "Yes" : "No"}</Tag>
);

/**
 * The two-tone groove that separates panel regions.
 */
export const Divider = ({ className }: { className?: string | undefined }) => (
  <div aria-hidden className={cn("groove h-0.5 shrink-0", className)} />
);

/**
 * An accessible segmented tablist.
 */
export const SegmentedTabs = <T extends string>({
  label,
  items,
  value,
  onChange,
}: {
  label: string;
  items: readonly { value: T; label: string }[];
  value: T;
  onChange: (value: T) => void;
}) => {
  const list = useRef<HTMLDivElement>(null);
  const onKeyDown = (event: KeyboardEvent) => {
    if (event.key !== "ArrowRight" && event.key !== "ArrowLeft") return;
    event.preventDefault();
    event.stopPropagation();
    const index = items.findIndex((item) => item.value === value);
    const next =
      items[(index + (event.key === "ArrowRight" ? 1 : -1) + items.length) % items.length]!;
    onChange(next.value);
    requestAnimationFrame(() =>
      list.current?.querySelector<HTMLButtonElement>(`[data-value="${next.value}"]`)?.focus(),
    );
  };
  return (
    <div
      ref={list}
      role="tablist"
      aria-label={label}
      onKeyDown={onKeyDown}
      className="flex w-fit gap-0.5 overflow-hidden rounded-[9px] bg-well p-px shadow-well"
    >
      {items.map((item) => (
        <Button
          key={item.value}
          variant="tab"
          size="tab"
          role="tab"
          data-value={item.value}
          aria-selected={value === item.value}
          tabIndex={value === item.value ? 0 : -1}
          onClick={() => onChange(item.value)}
          className="aria-selected:bg-linear-to-b aria-selected:from-header aria-selected:via-header aria-selected:to-[#1e1e24] aria-selected:font-semibold aria-selected:text-white aria-selected:shadow-[inset_0_-1px_2px_rgb(0_0_0/0.32),inset_0_2px_4px_rgb(0_0_0/0.2),inset_0_-1px_2px_rgb(255_255_255/0.08)]"
        >
          {item.label}
        </Button>
      ))}
    </div>
  );
};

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
  green: "bg-ok shadow-[0_0_8px_rgb(89_240_137/0.6)]",
  red: "bg-err shadow-[0_0_8px_rgb(240_89_89/0.6)]",
  cyan: "bg-info",
  amber: "bg-warn",
  neutral: "bg-white/40",
};

/**
 * A status dot, pinging while healthy (green).
 */
export const StatusDot = ({ tone }: { tone: Tone }) => (
  <span className="relative inline-grid size-2 shrink-0 place-items-center">
    {tone === "green" && (
      <span
        aria-hidden
        className={cn("absolute inset-0 rounded-full animate-run-ping", dot[tone])}
      />
    )}
    <span className={cn("relative size-2 rounded-full", dot[tone])} />
  </span>
);

/**
 * A big-number tile, after workflow-editor's overview stat card.
 */
export const StatCard = ({
  label,
  value,
  unit,
  hint,
  icon,
}: {
  label: string;
  value: ReactNode;
  unit?: ReactNode | undefined;
  hint?: ReactNode | undefined;
  icon: ReactNode;
}) => (
  <div className="group/stat relative flex min-w-0 flex-col gap-5 overflow-clip rounded-[16px] bg-card px-5 pt-[19px] pb-[18px] shadow-card">
    <div className="flex items-center gap-3.5">
      <span className="grid size-10 place-items-center rounded-[12px] bg-linear-to-b from-field-top to-field shadow-raised">
        {icon}
      </span>
      <span className="text-[16px] leading-6 font-[550] text-white/60 text-etched transition-colors duration-400 group-hover/stat:text-white">
        {label}
      </span>
    </div>
    <div className="flex items-end gap-2.5">
      <span className="font-display text-[40px] leading-12 font-medium tracking-[-0.2px] text-white tabular-nums">
        {value}
        {unit !== undefined && (
          <span className="text-[24px] leading-none text-white/50">{unit}</span>
        )}
      </span>
      {hint !== undefined && (
        <span className="truncate py-1 text-[14px] leading-6 text-white/50 text-etched">
          {hint}
        </span>
      )}
    </div>
  </div>
);
