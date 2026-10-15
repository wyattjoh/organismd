/**
 * Formats a byte count as MiB or GiB.
 */
export const bytes = (value: number | null | undefined): string => {
  if (value === null || value === undefined) return "—";
  const mib = value / (1024 * 1024);
  return mib >= 1024 ? `${(mib / 1024).toFixed(2)} GiB` : `${Math.round(mib)} MiB`;
};

/**
 * Formats a byte count with its share of a memory ceiling given in MiB, such
 * as `768 MiB · 75%`, or just the bytes without a ceiling.
 */
export const ofCeiling = (
  value: number | null | undefined,
  ceilingMb: number | null | undefined,
): string => {
  if (value === null || value === undefined || !ceilingMb) return bytes(value);
  return `${bytes(value)} · ${Math.round((value / (ceilingMb * 1024 * 1024)) * 100)}%`;
};

/**
 * Formats CPU use in percent of one core, such as `97.5%`.
 */
export const cpu = (percent: number | null | undefined): string =>
  percent === null || percent === undefined ? "—" : `${percent.toFixed(1)}%`;

/**
 * Formats seconds as a short duration such as `3d 4h` or `42s`.
 */
export const duration = (seconds: number | null | undefined): string => {
  if (seconds === null || seconds === undefined) return "—";
  const units: [number, string][] = [
    [86_400, "d"],
    [3_600, "h"],
    [60, "m"],
    [1, "s"],
  ];
  const parts: string[] = [];
  let rest = Math.floor(seconds);
  for (const [size, suffix] of units) {
    if (rest < size && parts.length === 0 && size !== 1) continue;
    parts.push(`${Math.floor(rest / size)}${suffix}`);
    rest %= size;
    if (parts.length === 2) break;
  }
  return parts.join(" ");
};

/**
 * Shows a Version, or `none` when there is none.
 */
export const version = (value: string | null | undefined): string => value ?? "none";
