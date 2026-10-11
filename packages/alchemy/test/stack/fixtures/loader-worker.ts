// A plain Worker that loads a Dynamic Worker through its `LOADER` binding
// and answers with what the loaded code returns.
type Env = {
  LOADER: {
    get(
      id: string,
      getCode: () => {
        compatibilityDate: string;
        mainModule: string;
        modules: Record<string, string>;
      },
    ): { getEntrypoint(): { fetch(request: Request): Promise<Response> } };
  };
};

export default {
  fetch(request: Request, env: Env) {
    const worker = env.LOADER.get("sum", () => ({
      compatibilityDate: "2026-09-01",
      mainModule: "sum.js",
      modules: {
        "sum.js": `export default {
          fetch() {
            let total = 0;
            for (let n = 1; n <= 100; n++) total += n;
            return new Response("sum " + total);
          },
        };`,
      },
    }));
    return worker.getEntrypoint().fetch(request);
  },
};
