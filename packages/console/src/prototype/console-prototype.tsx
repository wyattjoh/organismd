// PROTOTYPE: variant A's shell with three layouts of an App's bindings graph
// on `/`, switchable with `?variant=A1|A2|A3` or the floating bar. Variants
// B and C lost to A in the first round and are no longer mounted.
// Throwaway: fold the winner into a real route and drop this directory.
import { useNavigate, useSearch } from "@tanstack/react-router";
import { ChevronLeft, ChevronRight } from "lucide-react";
import { useEffect, type ComponentType } from "react";
import { useStatus } from "../data.ts";
import type { Status } from "../status.ts";
import { VariantA } from "./variant-a-shell.tsx";

/**
 * What every variant receives.
 */
export type VariantProps = {
  status: Status;
  selected: string | undefined;
  onSelect: (app: string | undefined) => void;
  updatedAt: number;
};

const VARIANTS = {
  A1: { name: "Bindings · Flow", Component: (props) => <VariantA {...props} graph="flow" /> },
  A2: { name: "Bindings · Hub", Component: (props) => <VariantA {...props} graph="hub" /> },
  A3: { name: "Bindings · Lanes", Component: (props) => <VariantA {...props} graph="lanes" /> },
} satisfies Record<string, { name: string; Component: ComponentType<VariantProps> }>;

/**
 * The prototype's variant keys.
 */
export type VariantKey = keyof typeof VARIANTS;

/**
 * Every variant key, in switcher order.
 */
export const VARIANT_KEYS = Object.keys(VARIANTS) as VariantKey[];

/**
 * The `/` route: fetches status once and hands it to the chosen variant.
 */
export const ConsolePrototype = () => {
  const search = useSearch({ from: "/" });
  const navigate = useNavigate({ from: "/" });
  const status = useStatus();
  const { Component } = VARIANTS[search.variant];

  if (status.isPending) {
    return <div className="grid h-dvh place-items-center text-white/40">Loading Organism…</div>;
  }
  if (status.isError) {
    return (
      <div className="grid h-dvh place-items-center text-err">
        Couldn't read status: {String(status.error)}
      </div>
    );
  }
  return (
    <>
      <Component
        status={status.data}
        selected={search.app}
        updatedAt={status.dataUpdatedAt}
        onSelect={(app) => navigate({ search: (prev) => ({ ...prev, app }), replace: true })}
      />
      <PrototypeSwitcher
        current={search.variant}
        onChange={(variant) =>
          navigate({ search: (prev) => ({ ...prev, variant }), replace: true })
        }
      />
    </>
  );
};

const PrototypeSwitcher = ({
  current,
  onChange,
}: {
  current: VariantKey;
  onChange: (variant: VariantKey) => void;
}) => {
  const step = (by: number) => {
    const index = VARIANT_KEYS.indexOf(current);
    onChange(VARIANT_KEYS[(index + by + VARIANT_KEYS.length) % VARIANT_KEYS.length]!);
  };

  useEffect(() => {
    const onKey = (event: globalThis.KeyboardEvent) => {
      if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
      const target = event.target as HTMLElement | null;
      if (target?.closest("input, textarea, [contenteditable], [role=tablist]")) return;
      step(event.key === "ArrowLeft" ? -1 : 1);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  return (
    <div className="fixed bottom-5 left-1/2 z-50 flex -translate-x-1/2 items-center gap-1 rounded-full bg-yellow-300 p-1 text-[13px] font-semibold text-black shadow-[0_8px_30px_rgb(0_0_0/0.6)]">
      <button
        type="button"
        aria-label="Previous variant"
        onClick={() => step(-1)}
        className="grid size-7 cursor-pointer place-items-center rounded-full hover:bg-black/10"
      >
        <ChevronLeft className="size-4" />
      </button>
      <span className="px-2 tabular-nums">
        PROTOTYPE · {current} ({VARIANTS[current].name})
      </span>
      <button
        type="button"
        aria-label="Next variant"
        onClick={() => step(1)}
        className="grid size-7 cursor-pointer place-items-center rounded-full hover:bg-black/10"
      >
        <ChevronRight className="size-4" />
      </button>
    </div>
  );
};
