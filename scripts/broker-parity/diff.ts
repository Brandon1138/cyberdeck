const missing = Symbol("missing");
function show(v: unknown) {
  if (v === missing) return "<missing>";
  const s = JSON.stringify(v) ?? String(v);
  return s.length > 200 ? s.slice(0, 196) + " ... (" + s.length + " chars)" : s;
}

/** JSON Pointer paths. Walk both sides, distinguishing absent keys from explicit nulls. */
export function differences(expected: unknown, actual: unknown, limit = 30): string[] {
  const lines: string[] = [];
  function visit(a: unknown, b: unknown, path: string) {
    if (Object.is(a, b) || lines.length >= limit) return;
    if (a && b && typeof a === "object" && typeof b === "object" && Array.isArray(a) === Array.isArray(b)) {
      if (Array.isArray(a) && Array.isArray(b)) {
        for (let i = 0; i < Math.max(a.length, b.length) && lines.length < limit; i++) {
          visit(i < a.length ? a[i] : missing, i < b.length ? b[i] : missing, path + "/" + i);
        }
      } else {
        const get = (o: object, key: string) => Object.hasOwn(o, key) ? (o as Record<string, unknown>)[key] : missing;
        for (const k of [...new Set([...Object.keys(a), ...Object.keys(b)])].sort()) {
          visit(get(a, k), get(b, k), path + "/" + k.replaceAll("~", "~0").replaceAll("/", "~1"));
        }
      }
      return;
    }
    let at = "";
    if (typeof a === "string" && typeof b === "string") {
      let i = 0;
      while (a[i] === b[i]) i++;
      at = " (char " + i + ")";
      a = a.slice(Math.max(0, i - 40));
      b = b.slice(Math.max(0, i - 40));
    }
    lines.push((path || "<root>") + at + " expected " + show(a) + ", got " + show(b));
  }
  visit(expected, actual, "");
  return lines;
}
