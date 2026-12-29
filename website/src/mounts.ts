import { Effect, Queue, Schema, Stream } from "effect";
import { Component, Mount } from "effect/ui";

const reduced = () => matchMedia("(prefers-reduced-motion: reduce)").matches;

/** Turns every `[data-follow]` mascot's pupil toward the pointer. */
export const FollowPointer = Mount.make("FollowPointer", {}, (node: HTMLElement) =>
  Effect.acquireRelease(
    Effect.sync(() => {
      let frame = 0;
      const look = (x: number, y: number) => {
        for (const mascot of node.querySelectorAll<SVGElement>("[data-follow]")) {
          const box = mascot.getBoundingClientRect();
          if (box.bottom < 0 || box.top > innerHeight) continue;
          // The eye's centre in the 1024-unit artwork, and how far the pupil
          // may leave it. The pupil rests a little up and to the right.
          const dx = x - (box.left + box.width * (551 / 1024));
          const dy = y - (box.top + box.height * (490 / 1024));
          const reach = Math.min(1, Math.hypot(dx, dy) / (box.width * 0.6)) * 52;
          const angle = Math.atan2(dy, dx);
          mascot.style.setProperty("--look-x", `${Math.cos(angle) * reach - 14}px`);
          mascot.style.setProperty("--look-y", `${Math.sin(angle) * reach + 16}px`);
        }
      };
      const onMove = (event: PointerEvent) => {
        if (reduced()) return;
        cancelAnimationFrame(frame);
        frame = requestAnimationFrame(() => look(event.clientX, event.clientY));
      };
      addEventListener("pointermove", onMove, { passive: true });
      requestAnimationFrame(() => document.documentElement.classList.remove("switching"));
      return () => {
        cancelAnimationFrame(frame);
        removeEventListener("pointermove", onMove);
      };
    }),
    (stop) => Effect.sync(stop),
  ).pipe(Effect.as(Component.noop)),
);

/** Keeps a horizontally scrolling book and the Model's page in step. */
export const TurnPages = Mount.makeStream(
  "TurnPages",
  { args: { page: Schema.Number } },
  (node: HTMLElement, _args, changes) =>
    Stream.callback<number>(
      Effect.fnUntraced(function* (queue) {
        const current = () => Math.round(node.scrollLeft / node.clientWidth);
        const turnTo = (page: number) =>
          node.scrollTo({
            left: page * node.clientWidth,
            behavior: reduced() ? "instant" : "smooth",
          });
        yield* Effect.acquireRelease(
          Effect.sync(() => {
            let settle: ReturnType<typeof setTimeout> | undefined;
            let wheelReady = true;
            // Report a page once scrolling stops, so a turn over several pages
            // is not pulled back by the ones it passes.
            const onScroll = () => {
              clearTimeout(settle);
              settle = setTimeout(() => Queue.offerUnsafe(queue, current()), 120);
            };
            const onWheel = (event: WheelEvent) => {
              if (Math.abs(event.deltaY) <= Math.abs(event.deltaX)) return;
              // A page taller than the screen scrolls down before it turns.
              const page = node.children[current()];
              const down = event.deltaY > 0;
              if (
                page !== undefined &&
                getComputedStyle(page).overflowY === "auto" &&
                (down
                  ? page.scrollTop + page.clientHeight < page.scrollHeight - 2
                  : page.scrollTop > 2)
              ) {
                return;
              }
              event.preventDefault();
              if (!wheelReady || Math.abs(event.deltaY) < 8) return;
              wheelReady = false;
              setTimeout(() => (wheelReady = true), 700);
              const last = node.children.length - 1;
              turnTo(Math.max(0, Math.min(last, current() + (down ? 1 : -1))));
            };
            node.addEventListener("scroll", onScroll, { passive: true });
            node.addEventListener("wheel", onWheel, { passive: false });
            return () => {
              clearTimeout(settle);
              node.removeEventListener("scroll", onScroll);
              node.removeEventListener("wheel", onWheel);
            };
          }),
          (stop) => Effect.sync(stop),
        );
        yield* Stream.runForEach(changes, ({ page }) =>
          Effect.sync(() => {
            if (page !== current()) turnTo(page);
          }),
        ).pipe(Effect.forkScoped);
      }),
    ),
);
