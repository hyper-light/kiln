/**
 * kiln's diff view: one file's change, made to be read. Its header (the path, the size of the
 * change) stays in view while you scroll through the file. Hunks are unified on narrow containers
 * and side by side on wide ones where the caller allows it; long lines soft-wrap under a hanging
 * indent instead of scrolling sideways; the words that changed in an edited line are picked out;
 * long unchanged runs fold away behind a control that opens them in place; the code is in its
 * language's colours (lib/syntax), once its grammar is here. Which layout applies is the diff's own
 * width's call (container queries in diff.css), not the viewport's.
 */
import * as React from "react";
import { flushSync } from "react-dom";
import { ChevronRight, ChevronsUpDown, FileDiff as FileDiffIcon, FilePlus2 } from "lucide-react";
import type { FileDiff, HeldLines, Hunk } from "@/api/harness";
import { AboutCard, AboutContext, cardKey, linesLabel, offsetAt, selecting, useCards, wordAt, type Asked } from "@/components/code/about";
import { resolveLanguage, useHighlighter, type Highlight, type Tok } from "@/lib/syntax/browser";
import { cn } from "@/lib/utils";
import { diffStats } from "./derive";
import "@/components/code/syntax.css";
import "./diff.css";

/* ------------------------------------------------------------------ model */

export type Kind = "ctx" | "del" | "add";
/** [start, end) of a run of changed characters in a line. */
export type Span = [number, number];

export interface Line {
  kind: Kind;
  /** Its number in the old file (unchanged and deleted lines) and in the new one (unchanged and added). */
  o: number | null;
  n: number | null;
  text: string;
  /** Where the line's wrapped rows start, in columns: just past its own indentation. */
  hang: number;
  /** The words that changed, when the line is an edit of a line on the other side. */
  marks?: Span[];
}

/** One row of a change block side by side: a deletion's index, an addition's, or nothing. */
export type Pair = [number | null, number | null];

/**
 * A hunk is runs of unchanged lines around blocks of changes. A block's pairs line each deletion up
 * with the addition it became (or with nothing), the way the two sides show it side by side.
 */
export type Seg = { t: "ctx"; lines: Line[] } | { t: "chg"; dels: Line[]; adds: Line[]; pairs: Pair[] };

export interface HunkModel {
  segs: Seg[];
  /** Where it sits in the file, for the hairline above it. */
  where: string;
  /** It starts at the top of the file, so nothing above it went unshown. */
  top: boolean;
}

/**
 * Words (a flag or a kebab-case part keeps its hyphens: "--push", "-t", "-stat"), runs of
 * whitespace, the common operators, and otherwise single marks of punctuation.
 */
const TOKEN = /--?[\p{L}_][\p{L}\p{N}_]*|[\p{L}\p{N}_]+|\s+|->|=>|::|--+|\+\+|&&|\|\||[=!<>]=|[^\p{L}\p{N}_\s]/gu;
/** Past this many token pairs, comparing two lines falls back to what lies between their common ends. */
const MAX_CELLS = 40_000;
/** Past this many line pairs, a block pairs its lines in order instead of by likeness. */
const MAX_PAIRS = 400;
/** How alike two lines must be (the share of their non-blank characters in common) to read as one line edited. */
const ALIKE = 0.4;
/** Unchanged lines kept beside a change when the run around them folds. */
const KEEP = 3;
/** Fewer hidden lines than this aren't worth a control. */
const MIN_FOLD = 4;

interface Toks {
  text: string;
  /** Each token, and the offset it starts at. */
  s: string[];
  at: number[];
}

function tokenize(text: string): Toks {
  const s: string[] = [];
  const at: number[] = [];
  for (const m of text.matchAll(TOKEN)) {
    s.push(m[0]);
    at.push(m.index ?? 0);
  }
  return { text, s, at };
}

interface Likeness {
  /** The share of the two lines' non-blank characters they have in common. */
  sim: number;
  /** What changed in each. */
  a: Span[];
  b: Span[];
}

/**
 * The tokens that changed, as runs of characters: neighbours join across whitespace, and a run
 * sheds the whitespace at its ends (unless whitespace is all that changed there).
 */
function changed(t: Toks, keep: Uint8Array): Span[] {
  const out: Span[] = [];
  t.s.forEach((s, i) => {
    if (keep[i]) return;
    const from = t.at[i] ?? 0;
    const to = from + s.length;
    const last = out[out.length - 1];
    if (last && !/\S/.test(t.text.slice(last[1], from))) last[1] = to;
    else out.push([from, to]);
  });
  const blank = (k: number) => /\s/.test(t.text.charAt(k));
  return out.map(([from, to]): Span => {
    let s = from;
    let e = to;
    while (s < e && blank(s)) s++;
    while (e > s && blank(e - 1)) e--;
    return s < e ? [s, e] : [from, to];
  });
}

/** Lines too long to compare word by word: what lies between their common start and end. */
function compareEnds(a: string, b: string): Likeness {
  const max = Math.min(a.length, b.length);
  let p = 0;
  while (p < max && a[p] === b[p]) p++;
  let s = 0;
  while (s < max - p && a[a.length - 1 - s] === b[b.length - 1 - s]) s++;
  const span = (t: string): Span[] => (p + s < t.length ? [[p, t.length - s]] : []);
  return { sim: a.length + b.length ? (2 * (p + s)) / (a.length + b.length) : 1, a: span(a), b: span(b) };
}

/** Two lines compared word by word (a longest common subsequence of their tokens). */
function compare(a: Toks, b: Toks): Likeness {
  const n = a.s.length;
  const m = b.s.length;
  if (n * m > MAX_CELLS) return compareEnds(a.text, b.text);
  // run(i, j): the length of the longest common subsequence of a's tokens from i and b's from j.
  const w = m + 1;
  const lcs = new Uint16Array((n + 1) * w);
  const run = (i: number, j: number) => lcs[i * w + j] ?? 0;
  for (let i = n - 1; i >= 0; i--) for (let j = m - 1; j >= 0; j--) lcs[i * w + j] = a.s[i] === b.s[j] ? run(i + 1, j + 1) + 1 : Math.max(run(i + 1, j), run(i, j + 1));
  const ka = new Uint8Array(n);
  const kb = new Uint8Array(m);
  for (let i = 0, j = 0; i < n && j < m;) {
    if (a.s[i] === b.s[j]) {
      ka[i++] = 1;
      kb[j++] = 1;
    } else if (run(i + 1, j) >= run(i, j + 1)) i++;
    else j++;
  }
  let same = 0;
  let all = 0;
  const count = (t: Toks, keep: Uint8Array) =>
    t.s.forEach((s, i) => {
      if (!/\S/.test(s)) return;
      all += s.length;
      if (keep[i]) same += s.length;
    });
  count(a, ka);
  count(b, kb);
  return { sim: all ? same / all : 1, a: changed(a, ka), b: changed(b, kb) };
}

/**
 * Lines a block's deletions up with the additions they became, and marks what changed in each
 * pair. Pairs are chosen by likeness (the most of it, in order) so an inserted or dropped line
 * doesn't shift every pair after it; lines alike in nothing sit side by side unmarked.
 */
function pair(dels: Line[], adds: Line[]): Pair[] {
  const d = dels.length;
  const a = adds.length;
  const td = dels.map((l) => tokenize(l.text));
  const ta = adds.map((l) => tokenize(l.text));
  const like = (i: number, j: number): Likeness | null => {
    const x = td[i];
    const y = ta[j];
    if (!x || !y) return null;
    const k = compare(x, y);
    return k.sim >= ALIKE ? k : null;
  };
  const take = (i: number, j: number, k: Likeness) => {
    const x = dels[i];
    const y = adds[j];
    if (!x || !y) return;
    x.marks = k.a;
    y.marks = k.b;
  };
  const inOrder = (from: number, toD: number, toA: number): Pair[] =>
    Array.from({ length: Math.max(toD, toA) - from }, (_, k): Pair => [from + k < toD ? from + k : null, from + k < toA ? from + k : null]);

  if (d === 0 || a === 0 || d * a > MAX_PAIRS) {
    for (let i = 0; i < Math.min(d, a); i++) {
      const k = like(i, i);
      if (k) take(i, i, k);
    }
    return inOrder(0, d, a);
  }

  const ks: (Likeness | null)[] = [];
  for (let i = 0; i < d; i++) for (let j = 0; j < a; j++) ks.push(like(i, j));
  const kAt = (i: number, j: number) => ks[i * a + j] ?? null;
  // most(i, j): the most likeness a pairing of the deletions from i with the additions from j keeps.
  const w = a + 1;
  const best = new Float64Array((d + 1) * w);
  const most = (i: number, j: number) => best[i * w + j] ?? 0;
  for (let i = d - 1; i >= 0; i--)
    for (let j = a - 1; j >= 0; j--) {
      const k = kAt(i, j);
      best[i * w + j] = Math.max(most(i + 1, j), most(i, j + 1), k ? k.sim + most(i + 1, j + 1) : 0);
    }
  const matches: [number, number][] = [];
  for (let i = 0, j = 0; i < d && j < a;) {
    const k = kAt(i, j);
    if (k && most(i, j) === k.sim + most(i + 1, j + 1)) {
      take(i, j, k);
      matches.push([i++, j++]);
    } else if (most(i + 1, j) >= most(i, j + 1)) i++;
    else j++;
  }
  const pairs: Pair[] = [];
  let i = 0;
  let j = 0;
  for (const [mi, mj] of [...matches, [d, a] as [number, number]]) {
    // Between two matches, what's left of each side sits side by side, in order.
    for (let k = 0; i + k < mi || j + k < mj; k++) pairs.push([i + k < mi ? i + k : null, j + k < mj ? j + k : null]);
    if (mi < d && mj < a) pairs.push([mi, mj]);
    i = mi + 1;
    j = mj + 1;
  }
  return pairs;
}

/**
 * Where a line's wrapped rows start, in columns: its indentation (a tab runs to the next stop of
 * four) plus two. Browsers count tab stops from where wrapped rows start, so a line with a tab in
 * it hangs by whole stops, and its tabs still land where the file means them to.
 */
function hangOf(text: string): number {
  let col = 0;
  let i = 0;
  for (; i < text.length; i++) {
    const ch = text[i];
    if (ch === " ") col++;
    else if (ch === "\t") col += 4 - (col % 4);
    else break;
  }
  if (i === text.length) return 2;
  return text.includes("\t") ? Math.ceil((col + 2) / 4) * 4 : col + 2;
}

function line(kind: Kind, o: number | null, n: number | null, text: string): Line {
  return { kind, o, n, text, hang: hangOf(text) };
}

/** A hunk as rows: its unchanged runs and its change blocks, each deletion paired with what it became (the review page reads it too). */
export function hunkOf(h: Hunk): HunkModel {
  const segs: Seg[] = [];
  let o = h.old_start;
  let n = h.new_start;
  const ls = h.lines;
  for (let i = 0; i < ls.length;) {
    const tag = (ls[i] ?? "").charAt(0);
    if (tag === "-" || tag === "+") {
      // A block runs to the next unchanged line; its deletions and additions keep their own order.
      const dels: Line[] = [];
      const adds: Line[] = [];
      for (; i < ls.length; i++) {
        const l = ls[i] ?? "";
        const t = l.charAt(0);
        if (t === "-") dels.push(line("del", o++, null, l.slice(1)));
        else if (t === "+") adds.push(line("add", null, n++, l.slice(1)));
        else if (t !== "\\") break;
      }
      segs.push({ t: "chg", dels, adds, pairs: pair(dels, adds) });
      continue;
    }
    // "\ No newline at end of file" says nothing worth a row.
    if (tag !== "\\") {
      const l = line("ctx", o++, n++, (ls[i] ?? "").slice(1));
      const last = segs[segs.length - 1];
      if (last?.t === "ctx") last.lines.push(l);
      else segs.push({ t: "ctx", lines: [l] });
    }
    i++;
  }
  const end = h.new_start + h.new_lines - 1;
  return {
    segs,
    where: h.new_lines === 0 ? `at line ${h.old_start}` : end > h.new_start ? `lines ${h.new_start}–${end}` : `line ${h.new_start}`,
    top: h.old_start <= 1 && h.new_start <= 1,
  };
}

/** How a run of unchanged lines folds: how many to keep above and below the fold, or null to show it all. */
function foldOf(len: number, si: number, segs: number): { head: number; tail: number } | null {
  const alone = segs === 1;
  const head = si === 0 && !alone ? 0 : KEEP;
  const tail = si === segs - 1 && !alone ? 0 : KEEP;
  return len - head - tail >= MIN_FOLD ? { head, tail } : null;
}

/* ------------------------------------------------------------------ view */

type Vars = React.CSSProperties & Record<`--${string}`, number | string>;
/** The row a line takes side by side (unified, rows simply follow the DOM). */
const at = (sr: number): Vars => ({ "--sr": sr });
const SIGN: Record<Kind, string> = { ctx: "", del: "−", add: "+" };

/** A "." after a call or an index, before a name: where a long chain of calls wraps best. */
const SEAM = /(?<=[)\]?])\.(?=[\p{L}_])/gu;
/** The hyphens that start a flag or a custom property ("--push", "-t", "var(--line)"). */
const FLAG = /(?<=^|[\s"'=([{,])--?(?=[\p{L}_])/gu;

/**
 * Where a soft-wrapped line may and may not break, past its indentation: "may" before a chain's
 * dots (a <wbr>, so a long chain wraps at its links rather than mid-name); "may not" inside "->"
 * or after a flag's hyphens (diff.css glues them with a word joiner). Neither is ever copied.
 */
function seamsOf(text: string, from: number): { at: number; glue: boolean }[] {
  const out: { at: number; glue: boolean }[] = [];
  for (const m of text.matchAll(SEAM)) if ((m.index ?? 0) > from) out.push({ at: m.index ?? 0, glue: false });
  for (const m of text.matchAll(FLAG)) if ((m.index ?? 0) >= from) out.push({ at: (m.index ?? 0) + m[0].length, glue: true });
  for (let i = text.indexOf("->", from); i !== -1; i = text.indexOf("->", i + 2)) out.push({ at: i + 1, glue: true });
  return out.sort((a, b) => a.at - b.at);
}

/**
 * Each line's tokens: a hunk's old side (its unchanged and deleted lines) and its new side (its
 * unchanged and added ones) each read as one piece of code, so a string or a comment over several
 * lines reads right. An unchanged line takes the new side's.
 */
export function tokensOf(hunks: HunkModel[], hl: Highlight): Map<Line, Tok[]> {
  const out = new Map<Line, Tok[]>();
  for (const h of hunks) {
    const old: Line[] = [];
    const neu: Line[] = [];
    for (const seg of h.segs) {
      if (seg.t === "ctx") {
        old.push(...seg.lines);
        neu.push(...seg.lines);
      } else {
        old.push(...seg.dels);
        neu.push(...seg.adds);
      }
    }
    const side = (lines: Line[], keep: (l: Line) => boolean) => {
      if (!lines.length) return;
      const toks = hl(lines.map((l) => l.text).join("\n"));
      if (toks) lines.forEach((l, i) => keep(l) && out.set(l, toks[i] ?? []));
    };
    side(old, (l) => l.kind === "del");
    side(neu, (l) => l.kind !== "del");
  }
  return out;
}

/**
 * A line's text: in its tokens' colours, its changed words marked, its seams in place, and its
 * indentation kept from wrapping (white-space: pre), or a long first word would wrap whole and
 * leave its first row empty.
 */
function Words({ text, marks, toks }: { text: string; marks?: Span[]; toks?: readonly Tok[] }) {
  const ind = text.length - text.trimStart().length;
  const seams = seamsOf(text, ind);
  const runs: { s: number; e: number; mark: boolean }[] = [];
  let from = 0;
  for (const [s, e] of marks ?? []) {
    if (s > from) runs.push({ s: from, e: s, mark: false });
    runs.push({ s, e, mark: true });
    from = e;
  }
  if (from < text.length) runs.push({ s: from, e: text.length, mark: false });
  let k = 0;
  // The text from s to e in its tokens' colours (tokens are in order, as the line is walked).
  let t = 0;
  const coloured = (s: number, e: number): React.ReactNode[] => {
    const out: React.ReactNode[] = [];
    for (let at = s; at < e;) {
      while (toks && t < toks.length && (toks[t]?.[1] ?? 0) <= at) t++;
      const tok = toks?.[t];
      if (!tok || tok[0] >= e) {
        out.push(text.slice(at, e));
        break;
      }
      if (tok[0] > at) {
        out.push(text.slice(at, tok[0]));
        at = tok[0];
        continue;
      }
      const end = Math.min(tok[1], e);
      out.push(
        <span key={at} className={tok[2]}>
          {text.slice(at, end)}
        </span>,
      );
      at = end;
    }
    return out;
  };
  return (
    <>
      {runs.map((r, i) => {
        const parts: React.ReactNode[] = [];
        let at = r.s;
        if (at < ind) {
          at = Math.min(ind, r.e);
          parts.push(
            <span key="ind" className="hx-ind">
              {text.slice(r.s, at)}
            </span>,
          );
        }
        for (let p = seams[k]; p !== undefined && p.at < r.e; p = seams[++k]) {
          if (p.at > at) parts.push(<React.Fragment key={`${at}t`}>{coloured(at, p.at)}</React.Fragment>);
          parts.push(p.glue ? <span key={p.at} className="hx-glue" /> : <wbr key={p.at} />);
          at = p.at;
        }
        if (at < r.e) parts.push(<React.Fragment key={`${at}t`}>{coloured(at, r.e)}</React.Fragment>);
        return r.mark ? <mark key={i}>{parts}</mark> : <React.Fragment key={i}>{parts}</React.Fragment>;
      })}
    </>
  );
}

/** What tapping a line asks about: the name under the finger (none: the whole line), or the change on it. */
type OnAsk = (line: Line, word: { start: number; end: number } | null, change: boolean) => void;

const Row = React.memo(function Row({
  line,
  toks,
  sr,
  split,
  unfolded,
  first,
  onAsk,
  asked,
}: {
  line: Line;
  toks?: readonly Tok[];
  sr: number;
  split: boolean;
  unfolded?: boolean;
  first?: string;
  onAsk?: OnAsk;
  asked?: boolean;
}) {
  const hang: Vars | undefined = line.hang === 2 ? undefined : { "--hang": line.hang };
  // In an agent's conversation a line can be asked about (components/code/about.tsx): a name in it, or its number for all of it.
  const number = onAsk ? () => !selecting() && onAsk(line, null, line.kind !== "ctx") : undefined;
  const word = onAsk
    ? (e: React.MouseEvent<HTMLElement>) => {
        if (selecting()) return;
        const off = offsetAt(e.currentTarget, e.clientX, e.clientY);
        onAsk(line, off === null ? null : wordAt(line.text, off), false);
      }
    : undefined;
  return (
    <div
      className="hx-row"
      data-kind={line.kind}
      data-unfolded={unfolded || undefined}
      data-fold-start={first}
      data-asked={asked || undefined}
      tabIndex={first ? -1 : undefined}
      style={split ? at(sr) : undefined}
    >
      <span className="hx-no" data-side="o" aria-hidden="true" onClick={number}>
        {line.o ?? ""}
      </span>
      <span className="hx-no" data-side="n" aria-hidden="true" onClick={number}>
        {line.n ?? ""}
      </span>
      <span className="hx-mk">{SIGN[line.kind]}</span>
      <code className="hx-code" style={hang} onClick={word}>
        <Words text={line.text} marks={line.marks} toks={toks} />
      </code>
      {split && line.kind === "ctx" && (
        // Side by side, an unchanged line shows on both sides.
        <code className="hx-code hx-dup" style={hang} aria-hidden="true">
          <Words text={line.text} toks={toks} />
        </code>
      )}
    </div>
  );
});

function HunkRows({
  h,
  hi,
  toks,
  split,
  unfolded,
  onUnfold,
  onAsk,
  asking,
  cards,
}: {
  h: HunkModel;
  hi: number;
  toks: Map<Line, Tok[]> | null;
  split: boolean;
  unfolded: ReadonlySet<string>;
  onUnfold: (id: string) => void;
  onAsk?: OnAsk;
  /** The lines the open card asks about, and the cards (open or sliding shut), each under its last line. */
  asking: ReadonlySet<Line>;
  cards: ReadonlyMap<Line, React.ReactNode[]>;
}) {
  const out: React.ReactNode[] = [];
  let sr = 1;
  // A card goes right under the line it asks about: next in the DOM, where rows follow it, and side
  // by side in the grid row under its line's, the rows below moving down.
  const under = (l: Line, key: string, from: number) =>
    (cards.get(l) ?? []).forEach((c, i) =>
      out.push(
        <div key={`${key}c${i}`} className="hx-ask-row" style={split ? at(from + i) : undefined}>
          {c}
        </div>,
      ),
    );
  h.segs.forEach((seg, si) => {
    if (seg.t === "ctx") {
      const id = `${hi}.${si}`;
      const len = seg.lines.length;
      const fold = foldOf(len, si, h.segs.length);
      const open = unfolded.has(id);
      seg.lines.forEach((l, k) => {
        const folded = fold !== null && k >= fold.head && k < len - fold.tail;
        if (folded && !open) {
          if (k === fold.head) {
            const count = len - fold.head - fold.tail;
            const r = sr++;
            out.push(
              <button key={`${si}f`} type="button" className="hx-fold" style={split ? at(r) : undefined} onClick={() => onUnfold(id)}>
                <ChevronsUpDown size={12} className="hx-fold-icon" aria-hidden="true" />
                <span className="hx-fold-label">Show {count} unchanged lines</span>
              </button>,
            );
          }
          return;
        }
        out.push(
          <Row key={`${si}.${k}`} line={l} toks={toks?.get(l)} sr={sr++} split={split} unfolded={folded} first={folded && k === fold?.head ? id : undefined} onAsk={onAsk} asked={asking.has(l)} />,
        );
        under(l, `${si}.${k}`, sr);
        sr += cards.get(l)?.length ?? 0;
      });
      return;
    }
    // Unified: the block's deletions, then its additions. Side by side: each in its pair's row, and
    // a card under either line of a pair in the rows after it.
    const rowD: number[] = [];
    const rowA: number[] = [];
    const cardAt = new Map<Line, number>();
    const fills: React.ReactNode[] = [];
    seg.pairs.forEach(([d, a], k) => {
      const r = sr++;
      if (d !== null) rowD[d] = r;
      else if (split) fills.push(<span key={`${si}l${k}`} className="hx-fill" data-side="l" style={at(r)} />);
      if (a !== null) rowA[a] = r;
      else if (split) fills.push(<span key={`${si}r${k}`} className="hx-fill" data-side="r" style={at(r)} />);
      for (const l of [d === null ? undefined : seg.dels[d], a === null ? undefined : seg.adds[a]]) {
        const n = l ? (cards.get(l)?.length ?? 0) : 0;
        if (l && n) {
          cardAt.set(l, sr);
          sr += n;
        }
      }
    });
    for (const [list, rows, tag] of [
      [seg.dels, rowD, "d"],
      [seg.adds, rowA, "a"],
    ] as const)
      list.forEach((l, k) => {
        out.push(<Row key={`${si}${tag}${k}`} line={l} toks={toks?.get(l)} sr={rows[k] ?? sr} split={split} onAsk={onAsk} asked={asking.has(l)} />);
        under(l, `${si}${tag}${k}`, cardAt.get(l) ?? sr);
      });
    out.push(...fills);
  });
  return <div className="hx-hunk">{out}</div>;
}

export function DiffStat({ add, del, className }: { add: number; del: number; className?: string }) {
  return (
    <span className={cn("hx-stat", className)}>
      <span className="hx-add">+{add}</span>
      <span className="hx-del">−{del}</span>
    </span>
  );
}

/** One file's change: a header (path, size of the change) and its hunks. */
export const FileDiffView = React.memo(function FileDiffView({
  diff,
  label,
  defaultOpen = true,
  layout = "auto",
  reveal = 0,
  language,
}: {
  /** Find shows a match in it: it opens (a new number each time one is shown). */
  reveal?: number;
  diff: FileDiff;
  /** What to call the file (a path relative to the agent's folder). */
  label?: string;
  defaultOpen?: boolean;
  /**
   * auto: side by side when the diff is at least 760px wide. split: side by side from 640px.
   * unified: never side by side. Narrower than 640px, every diff is unified.
   */
  layout?: "auto" | "unified" | "split";
  /** What its code is, when its path doesn't say (a Kubernetes object's YAML): a language's name (lib/syntax). */
  language?: string;
}) {
  const [open, setOpen] = React.useState(defaultOpen);
  const [revealed, setRevealed] = React.useState(0);
  if (reveal && reveal !== revealed) {
    setRevealed(reveal);
    setOpen(true);
  }
  const [unfolded, setUnfolded] = React.useState<ReadonlySet<string>>(() => new Set());
  const body = React.useRef<HTMLDivElement>(null);
  const hunks = diff.hunks;
  // A lean call's diff says its counts, its lines held back (docs/wire.md, "Windows").
  const { add: heldAdd, del: heldDel } = diff as Partial<HeldLines>;
  const model = React.useMemo(() => {
    let last = 1;
    for (const h of hunks) last = Math.max(last, h.old_start + h.old_lines - 1, h.new_start + h.new_lines - 1);
    const stats = diffStats([{ hunks, add: heldAdd, del: heldDel }]);
    const only = stats.del > 0 && stats.add === 0 ? "del" : stats.add > 0 && stats.del === 0 ? "add" : undefined;
    return { hunks: open ? hunks.map(hunkOf) : [], digits: Math.max(2, String(last).length), only, stats };
  }, [hunks, open, heldAdd, heldDel]);
  // Its language by what the caller says, else its path, else a `#!` the file starts with.
  const top = hunks[0]?.new_start === 1 ? (hunks[0].lines.find((l) => l.startsWith("+") || l.startsWith(" "))?.slice(1) ?? "") : "";
  const hl = useHighlighter(resolveLanguage(language, diff.path, top));
  const toks = React.useMemo(() => (hl && model.hunks.length ? tokensOf(model.hunks, hl) : null), [hl, model.hunks]);
  // In an agent's conversation, a tapped line opens a card under it (components/code/about.tsx).
  const about = React.useContext(AboutContext);
  const cards = useCards<{ key: string; lines: Line[]; ask: Asked }>();
  const { update, gone } = cards;
  const onAsk = React.useCallback<OnAsk>(
    (line, word, change) =>
      update((prev) => {
        const hunk = model.hunks.find((x) => x.segs.some((sg) => (sg.t === "ctx" ? sg.lines.includes(line) : sg.dels.includes(line) || sg.adds.includes(line))));
        const flat = (hunk?.segs ?? []).flatMap((sg) => (sg.t === "ctx" ? sg.lines : [...sg.dels, ...sg.adds]));
        const selection = word ? line.text.slice(word.start, word.end) : undefined;
        let lines = [line];
        if (!selection && prev && !prev.ask.selection && !prev.lines.includes(line) && prev.lines.every((l) => flat.includes(l))) {
          // Another line's number, in the same hunk: the lines between are taken in.
          const at = [...prev.lines, line].map((l) => flat.indexOf(l));
          lines = flat.slice(Math.min(...at), Math.max(...at) + 1);
        } else if (prev?.lines.length === 1 && prev.lines[0] === line && prev.ask.selection === selection) return null;
        const first = lines[0] ?? line;
        const last = lines[lines.length - 1] ?? line;
        const [lo, hi] = [flat.indexOf(first), flat.indexOf(last)];
        // The code around it as a diff's lines, so a change reads as one.
        const code = flat
          .slice(Math.max(0, lo - 10), hi + 11)
          .map((l) => `${l.kind === "add" ? "+" : l.kind === "del" ? "-" : " "}${l.text}`)
          .join("\n");
        const many = lines.length > 1;
        const [a, b] = [first.n ?? first.o ?? undefined, last.n ?? last.o ?? undefined];
        const changed = many ? lines.some((l) => l.kind !== "ctx") : change;
        const file = diff.path.split("/").pop() ?? diff.path;
        const label = selection ?? (changed && !many ? "this change" : linesLabel(a, b));
        const ask: Asked = { path: diff.path, line: a, end: many ? b : undefined, selection, change: changed || undefined, code, label, where: a ? `${file} · ${linesLabel(a, many ? b : a)}` : file };
        return { key: cardKey(label), lines, ask };
      }),
    [model.hunks, diff.path, update],
  );
  // The open card and those sliding shut, each under the last of its lines.
  const asking = React.useMemo(() => new Set(cards.open?.lines ?? []), [cards.open]);
  const cardsAfter = new Map<Line, React.ReactNode[]>();
  for (const [c, closing] of [...cards.closing.map((c) => [c, true] as const), ...(cards.open ? [[cards.open, false] as const] : [])]) {
    const last = c.lines[c.lines.length - 1];
    if (last) cardsAfter.set(last, [...(cardsAfter.get(last) ?? []), <AboutCard key={c.key} ask={c.ask} closing={closing} onClose={() => update(() => null)} onGone={() => gone(c.key)} />]);
  }
  // Side by side only helps when lines changed on both sides (not in a new file or a pure deletion,
  // whose other column of numbers goes, too).
  const split = layout !== "unified" && !model.only ? (layout === "split" ? "on" : "auto") : undefined;

  const unfold = React.useCallback((id: string) => {
    flushSync(() => setUnfolded((u) => new Set(u).add(id)));
    // The control that opened a fold is gone: keep focus where it was, on the first line it showed.
    body.current?.querySelector<HTMLElement>(`[data-fold-start="${id}"]`)?.focus({ preventScroll: true });
  }, []);

  const name = label ?? diff.path;
  const cut = name.lastIndexOf("/") + 1;
  return (
    <div className="hx-diff" data-split={split} data-only={model.only} style={{ "--digits": model.digits } as Vars}>
      <button type="button" className="hx-diff-head" aria-expanded={open} onClick={() => setOpen(!open)}>
        <ChevronRight size={13} className={cn("hx-chev", open && "rotate-90")} />
        {diff.created ? <FilePlus2 size={13} className="hx-diff-icon hx-diff-icon-new" /> : <FileDiffIcon size={13} className="hx-diff-icon" />}
        <span className="hx-path" title={name}>
          {cut > 0 && (
            <span className="hx-path-dir">
              <span dir="ltr">{name.slice(0, cut)}</span>
            </span>
          )}
          <span className="hx-path-name">{name.slice(cut)}</span>
        </span>
        {diff.created && <span className="hx-tag">new</span>}
        <DiffStat add={model.stats.add} del={model.stats.del} className="ml-auto" />
      </button>
      {open && (
        <div ref={body} className="hx-diff-body">
          {model.hunks.length === 0 ? (
            <div className="hx-diff-empty">No line changes.</div>
          ) : (
            model.hunks.map((h, hi) => (
              <React.Fragment key={hi}>
                {(hi > 0 || !h.top) && (
                  <div className="hx-sep">
                    <span className="hx-sep-label">{h.where}</span>
                  </div>
                )}
                <HunkRows h={h} hi={hi} toks={toks} split={split !== undefined} unfolded={unfolded} onUnfold={unfold} onAsk={about ? onAsk : undefined} asking={asking} cards={cardsAfter} />
              </React.Fragment>
            ))
          )}
        </div>
      )}
    </div>
  );
});
