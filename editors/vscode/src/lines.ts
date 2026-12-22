// `jig why` answers about the trunk's tip; the editor shows the folder's draft. This maps one to the other.

/** The most edits the diff explores before giving up. */
const MAX_EDITS = 2000;

export function splitLines(text: string): string[] {
  const lines = text.split("\n").map((l) => (l.endsWith("\r") ? l.slice(0, -1) : l));
  if (lines.length > 1 && lines[lines.length - 1] === "") {
    lines.pop();
  }
  return lines;
}

/**
 * The index in `tip` of line `index` of `draft` (both 0-based). `null`: the line is not in the tip.
 * `undefined`: the two differ too much to tell.
 */
export function lineInTip(draft: string[], tip: string[], index: number): number | null | undefined {
  let head = 0;
  while (head < draft.length && head < tip.length && draft[head] === tip[head]) {
    head++;
  }
  if (index < head) {
    return index;
  }
  let tail = 0;
  while (
    tail < draft.length - head &&
    tail < tip.length - head &&
    draft[draft.length - 1 - tail] === tip[tip.length - 1 - tail]
  ) {
    tail++;
  }
  if (index >= draft.length - tail) {
    return tip.length - (draft.length - index);
  }
  const found = myers(draft.slice(head, draft.length - tail), tip.slice(head, tip.length - tail), index - head);
  return typeof found === "number" ? found + head : found;
}

/** Myers' diff of `a` against `b`, walked back until line `index` of `a`. */
function myers(a: string[], b: string[], index: number): number | null | undefined {
  const n = a.length;
  const m = b.length;
  if (m === 0) {
    return null;
  }
  const max = Math.min(n + m, MAX_EDITS);
  const offset = max + 1;
  const v = new Int32Array(2 * max + 3);
  // trace[d] holds v[-d..d] as it was after round d.
  const trace: Int32Array[] = [];
  let edits = -1;
  for (let d = 0; d <= max && edits < 0; d++) {
    for (let k = -d; k <= d; k += 2) {
      const down = k === -d || (k !== d && v[offset + k - 1] < v[offset + k + 1]);
      let x = down ? v[offset + k + 1] : v[offset + k - 1] + 1;
      let y = x - k;
      while (x < n && y < m && a[x] === b[y]) {
        x++;
        y++;
      }
      v[offset + k] = x;
      if (x >= n && y >= m) {
        edits = d;
        break;
      }
    }
    trace.push(v.slice(offset - d, offset + d + 1));
  }
  if (edits < 0) {
    return undefined;
  }
  let x = n;
  let y = m;
  for (let d = edits; d > 0; d--) {
    const prev = trace[d - 1];
    const at = (k: number) => prev[k + d - 1];
    const k = x - y;
    const down = k === -d || (k !== d && at(k - 1) < at(k + 1));
    const prevK = down ? k + 1 : k - 1;
    const prevX = at(prevK);
    const startX = down ? prevX : prevX + 1;
    // The equal lines after the edit of this round.
    if (index >= startX && index < x) {
      return index - k;
    }
    x = prevX;
    y = prevX - prevK;
  }
  // The equal lines before the first edit.
  return index < x ? index : null;
}
