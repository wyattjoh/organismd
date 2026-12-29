// Enough highlighting for this site's own short TypeScript and shell examples.
export type Lang = "ts" | "sh";
type Kind = "string" | "keyword" | "number" | "type" | "call" | "mark";
export type Token = readonly [text: string, kind?: Kind];

// One group per kind, in the order of `kinds`. Anything unmatched stays plain.
const grammars = {
  ts: {
    kinds: ["string", "keyword", "number", "type", "call", "mark"],
    pattern:
      /("[^"]*"|`[^`]*`)|\b(import|as|from|export|default|interface|const|return|function|async|await|yield|new)\b|\b(\d+)\b|\b([A-Z]\w*[a-z]\w*)|\b([a-z]\w*)(?=\()|([^\w\s"`]+)/g,
  },
  sh: {
    kinds: ["string", "call", "keyword", "mark"],
    pattern: /("[^"]*"|https?:\S+)|(^[a-z]+)|(?<=\s)(--?[a-z-]+)|(\\$)/g,
  },
} as const;

/** Splits one line into tokens, which join back into the same text. */
export const highlight = (text: string, lang: Lang): ReadonlyArray<Token> => {
  const { kinds, pattern } = grammars[lang];
  const tokens: Array<Token> = [];
  let end = 0;
  for (const match of text.matchAll(pattern)) {
    if (match.index > end) tokens.push([text.slice(end, match.index)]);
    tokens.push([match[0], kinds[match.slice(1).findIndex((group) => group !== undefined)]!]);
    end = match.index + match[0].length;
  }
  if (end < text.length) tokens.push([text.slice(end)]);
  return tokens;
};
