// Measuring what the graph's SVG overlays draw between.
import * as Effect from "effect/Effect";
import * as Queue from "effect/Queue";
import * as Stream from "effect/Stream";

/**
 * Measures the elements around an overlay for as long as it is mounted:
 * at once, on each render that changes its args, and whenever its parent's
 * content or any element `selector` finds in it changes size.
 *
 * @param svg - The overlay, whose parent holds what it is drawn over.
 * @param selector - The elements the measurement reads.
 * @param changes - The overlay's args, starting with the current ones.
 * @param measure - Reads the layout.
 * @returns Each measurement that differs from the one before.
 */
export const watchLayout = <Args, A>(
  svg: SVGSVGElement,
  selector: string,
  changes: Stream.Stream<Args>,
  measure: (around: Element, args: Args) => A,
): Stream.Stream<A> =>
  Stream.callback<A>(
    Effect.fnUntraced(function* (queue) {
      const around = svg.parentElement;
      if (around === null) return;
      let report = () => {};
      const sizes = yield* Effect.acquireRelease(
        Effect.sync(() => new ResizeObserver(() => report())),
        (observer) => Effect.sync(() => observer.disconnect()),
      );
      const track = () => {
        sizes.disconnect();
        sizes.observe(around);
        for (const element of around.querySelectorAll(selector)) sizes.observe(element);
      };
      const content = yield* Effect.acquireRelease(
        Effect.sync(
          () =>
            new MutationObserver((records) => {
              // The overlay's own paths are drawn from the measurement.
              if (records.every((record) => svg.contains(record.target))) return;
              track();
              report();
            }),
        ),
        (observer) => Effect.sync(() => observer.disconnect()),
      );
      track();
      content.observe(around, { childList: true, characterData: true, subtree: true });
      yield* changes.pipe(
        Stream.runForEach((args) =>
          Effect.sync(() => {
            report = () => Queue.offerUnsafe(queue, measure(around, args));
            report();
          }),
        ),
        Effect.forkScoped,
      );
    }),
  ).pipe(Stream.changes);
