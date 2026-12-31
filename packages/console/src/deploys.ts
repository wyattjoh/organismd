// The public shape of an App's deploy history, organismd's
// `GET /apps/{name}/deploys` cut down to what the Deploys page shows.
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";

/**
 * How many entries a frame holds, as many as organismd keeps.
 */
export const DEPLOYS_KEPT = 50;

// A Commit's 64 Workers, each removed and another added.
const CHANGED_KEPT = 128;

const NAME_KEPT = 128;
const Name = Schema.String.check(Schema.isMaxLength(NAME_KEPT));

/**
 * The git commit a deploy was made from, and its repository when that is an
 * address {@link commitUrl} can link to.
 */
export const DeploySource = Schema.Struct({
  commit: Schema.String.check(Schema.isPattern(/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/)),
  repository: Schema.optionalKey(Schema.String.check(Schema.isMaxLength(2048))),
});

/**
 * One deploy as viewers see it. A removed Worker is one that changed and
 * that the deploy no longer holds; `recovered` marks an entry organismd
 * added at a restart, whose `time` is when it was found.
 */
export const Deploy = Schema.Struct({
  time: Schema.Int.check(Schema.isBetween({ minimum: 0, maximum: 8_640_000_000_000_000 })),
  version: Name,
  stage: Schema.optionalKey(Name),
  changed: Schema.Array(Schema.Struct({ script: Name, removed: Schema.Boolean })).check(
    Schema.isMaxLength(CHANGED_KEPT),
  ),
  recovered: Schema.Boolean,
  source: Schema.optionalKey(DeploySource),
});

/**
 * Decoded type of {@link Deploy}.
 */
export type Deploy = typeof Deploy.Type;

/**
 * Whether a history was read, can't be from this organismd, or couldn't be
 * yet.
 */
export const DeploysStatus = Schema.Literals(["ready", "unsupported", "failed"]);

/**
 * An App's history, newest first, replacing the one before.
 */
export const Deploys = Schema.Struct({
  type: Schema.Literal("deploys"),
  app: Schema.String,
  state: DeploysStatus,
  deploys: Schema.Array(Deploy).check(Schema.isMaxLength(DEPLOYS_KEPT)),
});

/**
 * Decoded type of {@link Deploys}.
 */
export type Deploys = typeof Deploys.Type;

/**
 * Where `source`'s commit can be read, `<repository>/commit/<hash>`, or
 * `undefined` unless the repository is an https address with no credentials,
 * query or fragment.
 */
export const commitUrl = ({ commit, repository }: typeof DeploySource.Type) => {
  // The parser forgives much, so the text is checked first.
  if (!repository?.startsWith("https://") || /[\s\\?#]/.test(repository)) return undefined;
  const url = URL.parse(repository);
  if (url === null || url.username !== "" || url.password !== "") return undefined;
  return `${url.origin}${url.pathname.replace(/\/+$/, "")}/commit/${commit}`;
};

// What organismd answers, as far as it is read.
const Answer = Schema.Struct({
  app: Schema.String,
  deploys: Schema.Array(
    Schema.Struct({
      time: Schema.Number,
      version: Schema.String,
      stage: Schema.optionalKey(Schema.String),
      workers: Schema.Array(Schema.Struct({ script: Schema.String, role: Schema.String })),
      changed: Schema.Array(Schema.String),
      recovered: Schema.optionalKey(Schema.Boolean),
      source: Schema.optionalKey(Schema.Unknown),
    }),
  ),
});

const Source = Schema.Struct({
  commit: Schema.String,
  repository: Schema.optionalKey(Schema.String),
});

const decodeSource = Schema.decodeUnknownOption(Source);
const isSource = Schema.is(DeploySource);

// A source organismd shouldn't have recorded is dropped, or only its
// repository, rather than the whole history.
const publicSource = (raw: unknown): typeof DeploySource.Type | undefined => {
  const source = Option.getOrUndefined(decodeSource(raw));
  if (source === undefined) return undefined;
  const { commit } = source;
  if (isSource(source) && commitUrl(source) !== undefined) return source;
  return isSource({ commit }) ? { commit } : undefined;
};

// The generated router is never drawn.
const ROUTER = "organism-router";

/**
 * Decodes organismd's answer for `app` into what viewers may see of it,
 * dropping every other field.
 */
export const publicDeploys = (app: string, raw: unknown) =>
  Effect.gen(function* () {
    const answer = yield* Schema.decodeUnknownEffect(Answer)(raw);
    if (answer.app !== app) return yield* Effect.fail(new Error("Another App's history"));
    return yield* Schema.decodeUnknownEffect(Schema.Array(Deploy))(
      answer.deploys.slice(0, DEPLOYS_KEPT).map((entry) => {
        const held = new Set(entry.workers.map(({ script }) => script));
        const source = publicSource(entry.source);
        return {
          time: entry.time,
          version: entry.version,
          // organismd bounds neither a stage nor what an older Commit changed,
          // and one long entry mustn't cost the whole history.
          ...(entry.stage === undefined ? {} : { stage: entry.stage.slice(0, NAME_KEPT) }),
          changed: entry.changed
            .filter((script) => script !== ROUTER)
            .slice(0, CHANGED_KEPT)
            .map((script) => ({ script, removed: !held.has(script) })),
          recovered: entry.recovered === true,
          ...(source === undefined ? {} : { source }),
        };
      }),
    );
  });
