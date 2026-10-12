// The meeting of a component's roots (PRO-246, "Multiple roots"): an App
// whose Workers several roots reach is Committed once per deploy. Each root
// that reconciles stages its Worker and arrives; once every root this deploy
// schedules has arrived, the last to arrive Commits for all and the others
// take its result. A Worker of the App whose reconcile fails, and a root
// that never arrives within the bound, fail the roots waiting, naming it,
// so none waits for a Commit that can't happen. The coordinator lives as
// long as the Worker provider, which is one command.
import * as Data from "effect/Data";
import * as Deferred from "effect/Deferred";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";

/**
 * A root's App wasn't Committed: a Worker of it failed, or another root
 * didn't arrive in time.
 */
export class RootsError extends Data.TaggedError("RootsError")<{
  readonly message: string;
}> {}

/**
 * One App's meeting in this command: the Worker whose failure ended it, if
 * any, whether its Commit began, and that Commit's outcome.
 */
type Meeting<R> = {
  failed: string | undefined;
  committing: boolean;
  /**
   * The roots whose arrivals its Commit carries, once it began.
   */
  carried: ReadonlySet<string>;
  outcome: Deferred.Deferred<R, unknown>;
};

/**
 * Makes a coordinator for the components of one command, whose messages
 * name Workers by FQN, as the Worker provider's do.
 */
export const makeCoordinator = <A, R>() => {
  const meetings = new Map<string, Meeting<R>>();
  // What each root brought last, across meetings, so a root arriving after
  // its App was Committed Commits again with every other root's latest.
  const arrivals = new Map<string, Map<string, A>>();
  // A meeting ends once its Commit is done; a failed one stays, so a root
  // arriving later fails too.
  const open = (key: string) => {
    const current = meetings.get(key);
    if (current !== undefined && !(current.committing && Deferred.isDoneUnsafe(current.outcome))) {
      return current;
    }
    const meeting: Meeting<R> = {
      failed: undefined,
      committing: false,
      carried: new Set(),
      outcome: Deferred.makeUnsafe<R, unknown>(),
    };
    meetings.set(key, meeting);
    return meeting;
  };
  const arrivalsOf = (key: string) => {
    const arrived = arrivals.get(key) ?? new Map<string, A>();
    arrivals.set(key, arrived);
    return arrived;
  };
  const names = (fqns: readonly string[]) => fqns.join(", ");
  const failure = (self: string, failed: string, roots: readonly string[]) => {
    const missing = roots.filter((root) => root !== failed);
    return new RootsError({
      message: `Organism: Worker ${self}: Worker ${failed} of its App failed to deploy${
        missing.length === 0 ? "" : ` before its root ${names(missing)} staged`
      }, so the App wasn't Committed`,
    });
  };
  /**
   * Arrives at the App `key`'s meeting as the root `fqn`, bringing
   * `arrival`, and waits up to `within` for every root of `expected` to
   * arrive. The last to arrive runs `commit` over what every root brought;
   * the others take its outcome.
   */
  const meet = <E, Req>(
    key: string,
    fqn: string,
    arrival: A,
    expected: readonly string[],
    within: Duration.Duration,
    commit: (arrived: ReadonlyMap<string, A>) => Effect.Effect<R, E, Req>,
  ): Effect.Effect<R, E | RootsError, Req> =>
    Effect.suspend(() => {
      const meeting = open(key);
      // A root arriving while a Commit it isn't in runs waits for it, then
      // Commits again.
      if (meeting.committing && !meeting.carried.has(fqn)) {
        return Deferred.await(meeting.outcome).pipe(
          Effect.ignore,
          Effect.andThen(meet(key, fqn, arrival, expected, within, commit)),
        );
      }
      const arrived = arrivalsOf(key);
      arrived.set(fqn, arrival);
      const missing = () => expected.filter((root) => !arrived.has(root));
      const failed = () =>
        meeting.failed === undefined ? undefined : failure(fqn, meeting.failed, missing());
      const refused = failed();
      if (refused !== undefined) {
        return Effect.fail(refused);
      }
      if (missing().length === 0 && !meeting.committing) {
        meeting.committing = true;
        meeting.carried = new Set(arrived.keys());
        return commit(new Map(arrived)).pipe(
          Effect.exit,
          Effect.tap((exit) => Deferred.done(meeting.outcome, exit)),
          Effect.flatten,
        );
      }
      const outcome = Deferred.await(meeting.outcome).pipe(
        Effect.mapError((error) => failed() ?? (error as E)),
      );
      // The bound covers the wait for the other roots, not their Commit.
      return outcome.pipe(
        Effect.timeoutOption(within),
        Effect.flatMap(
          Option.match({
            onSome: Effect.succeed,
            onNone: () =>
              meeting.committing
                ? outcome
                : Effect.fail(
                    new RootsError({
                      message: `Organism: Worker ${fqn}: its App's root ${names(missing())} didn't stage within ${Duration.format(within)}, so the App wasn't Committed; Alchemy skips a Worker whose dependency failed`,
                    }),
                  ),
          }),
        ),
      );
    });
  return {
    meet,
    /**
     * Ends the App `key`'s meeting because its Worker `fqn` failed, unless
     * its Commit already began, so the roots waiting fail at once.
     */
    abandon: (key: string, fqn: string) =>
      Effect.suspend(() => {
        const meeting = open(key);
        if (meeting.committing || meeting.failed !== undefined) {
          return Effect.void;
        }
        meeting.failed = fqn;
        return Deferred.fail(meeting.outcome, undefined).pipe(Effect.asVoid);
      }),
  };
};
