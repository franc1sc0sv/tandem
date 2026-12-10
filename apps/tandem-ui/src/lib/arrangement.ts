// Arrangement (D18, `V3-Arrangement`): which side of the other machine this one is on and with what
// alignment, without X/Y. This holds the physical-scale drawing (inches), what the panel says
// and the text of the crossing test. Pure: used by the screen, the demo and the tests.

import type { Align, Machine, Side } from "./model";
import type { StandKind } from "./monitors";

export type { Align, Side };

/** Which side of B A is on and how they align (what the desk stores, T-099). */
export interface Arrangement {
  aSide: Side;
  align: Align;
  /**
   * The custom order (T-369): the ids of the screens (`a:<id>`, `b:<id>`) left to right, as the
   * user dragged them. Missing or empty: the preset (`aSide`). Screens that are gone keep
   * their place here.
   */
  order?: string[];
}

/** Without a declared arrangement: A to the left of B, centered (`tandem_core::Arrangement`). */
export const DEFAULT_ARRANGEMENT: Arrangement = { aSide: "left", align: "center" };

export const SIDES: Side[] = ["up", "down", "left", "right"];
export const ALIGNS: Align[] = ["start", "center", "end"];

/** A screen of the arrangement, with what the UI shows. */
export interface LayoutScreen {
  id: string;
  /** Which machine it belongs to; `null` if unknown (disconnected). */
  machine: Machine | null;
  /** «Odyssey G5 34"». */
  name: string;
  /** What fits in the mini plan: "34"", "Mac". */
  short: string;
  /** How it is named in a question: "MacBook Pro", "the 34"". */
  ask: string;
  /** Physical size, in inches. */
  w: number;
  h: number;
  /** Where it is on its machine's desktop (`ScreenSpec.x/y`), in inches; the origin does not matter. */
  x: number;
  y: number;
  size: string;
  res: string;
  ratio: string;
  scale: string;
  /** Its monitor is off, in standby or on an unplugged input (T-349): drawn dimmed, with this text. */
  dim?: string;
  /** Takes part in the arrangement (connected and compatible). */
  usable: boolean;
  /** The line under the name in the panel ("PC-Desktop · scene Work", "Disconnected"). */
  line: string;
  /** External monitor (with a stand); without data, those wider than 16" are treated as external. */
  external?: boolean;
  /** The stand it is drawn with on the Desk (T-356): per model family when the EDID names one. */
  stand?: StandKind;
  /** Its rectangle in the system's native coordinates (those of the `CursorSample` cursor). */
  native?: NativeRect;
}

/** Position and size of a screen in the coordinates of its machine. */
export interface NativeRect {
  /** Native screen id (the one `CursorSample.screen` carries). */
  id: string;
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface LayoutView {
  screens: LayoutScreen[];
  arrangement: Arrangement;
}

export const EMPTY_LAYOUT: LayoutView = { screens: [], arrangement: DEFAULT_ARRANGEMENT };

export const OPPOSITE: Record<Side, Side> = { left: "right", right: "left", up: "down", down: "up" };

/** The edge they share is vertical (left or right). */
export const isVertical = (s: Side): boolean => s === "left" || s === "right";

const FACTOR: Record<Align, number> = { start: 0, center: 0.5, end: 1 };

/** The main screen of each machine: the first one that takes part in the arrangement. */
export function mainOf(screens: LayoutScreen[], m: Machine): LayoutScreen | null {
  return screens.find((s) => s.machine === m && s.usable) ?? null;
}

// ---- Scaled drawing --------------------------------------------------------------------------

/** The canvas measures 76 × 26 inches (like the mockup) and grows if the desk does not fit. */
export const VIEW = { w: 76, h: 26 };
const DEFAULT_VIEW = VIEW;
/** Gap between the two screens that touch and up to those that do not fit, in inches. */
const DEFAULT_GAP = 0.3;
const APART = 1.4;

export interface Box {
  id: string;
  /** As a percentage of the canvas. */
  left: number;
  top: number;
  width: number;
  height: number;
}

/** The crossing edge: a vertical line (`left`, `top`, `height`) or a horizontal one (`width`). */
export interface Edge {
  vertical: boolean;
  left: number;
  top: number;
  /** Length, as a percentage of the width (horizontal) or of the height (vertical). */
  length: number;
}

/** Drawing settings: the canvas, the gap between screens and the space below (stands). */
export interface DrawOptions {
  view?: { w: number; h: number };
  gap?: number;
  /** Free inches under the screens, which count when centering the drawing. */
  below?: number;
}

export interface Drawing {
  boxes: Box[];
  /** The first crossing edge (the only one of a preset). */
  edge: Edge | null;
  /** Every crossing edge: a custom order can have one per pair of neighbours of different machines. */
  edges: Edge[];
  /** Canvas aspect ratio (width / height). */
  aspect: number;
}

interface Rect {
  x: number;
  y: number;
  w: number;
  h: number;
}

/** The connected screens of a machine as a single desktop: its box, and each one inside. */
interface Desktop {
  w: number;
  h: number;
  /** Each screen with its position inside the box (origin at its corner). */
  parts: { id: string; x: number; y: number; w: number; h: number }[];
}

function desktopOf(screens: LayoutScreen[], m: Machine): Desktop | null {
  const own = screens.filter((s) => s.machine === m && s.usable);
  if (own.length === 0) return null;
  const x0 = Math.min(...own.map((s) => s.x));
  const y0 = Math.min(...own.map((s) => s.y));
  return {
    w: Math.max(...own.map((s) => s.x + s.w)) - x0,
    h: Math.max(...own.map((s) => s.y + s.h)) - y0,
    parts: own.map((s) => ({ id: s.id, x: s.x - x0, y: s.y - y0, w: s.w, h: s.h })),
  };
}

/**
 * The screens at physical scale, centered on the canvas. Those of each machine go together, with
 * their x/y, like the single desktop the engine sees: B's at the origin, A's beside it
 * according to the arrangement and the rest (those that do not fit) to its right, aligned at the bottom with B's.
 * The crossing edge is the stretch both desktops share (`shared_span` in
 * tandem-input), not the length of either one; it is measured on each desktop's box, which
 * with contiguous screens is what the engine measures.
 */
export function draw(layout: LayoutView, opts: DrawOptions = {}): Drawing {
  if (isCustom(layout.arrangement)) return drawRow(layout, opts);
  const { screens, arrangement } = layout;
  const VIEW = opts.view ?? DEFAULT_VIEW;
  const GAP = opts.gap ?? DEFAULT_GAP;
  const b = desktopOf(screens, "b");
  const a = desktopOf(screens, "a");
  const anchor = b ?? a;
  const rects = new Map<string, Rect>();
  let edge: { vertical: boolean; x: number; y: number; len: number } | null = null;
  const put = (d: Desktop, ox: number, oy: number) => {
    for (const p of d.parts) rects.set(p.id, { x: ox + p.x, y: oy + p.y, w: p.w, h: p.h });
  };
  if (anchor) {
    const S = { w: anchor.w, h: anchor.h };
    put(anchor, 0, 0);
    if (a && b) {
      const k = FACTOR[arrangement.align];
      const side = arrangement.aSide;
      let mx: number;
      let my: number;
      if (isVertical(side)) {
        mx = side === "left" ? -a.w - GAP : S.w + GAP;
        my = (S.h - a.h) * k;
      } else {
        my = side === "up" ? -a.h - GAP : S.h + GAP;
        mx = (S.w - a.w) * k;
      }
      put(a, mx, my);
      // The shared stretch: from max(A's start, 0) to min(A's end, B's length), along the edge axis.
      const vertical = isVertical(side);
      const from = Math.max(vertical ? my : mx, 0);
      const to = Math.min(vertical ? my + a.h : mx + a.w, vertical ? S.h : S.w);
      if (to > from) {
        const across = side === "left" ? mx + a.w + GAP / 2 : side === "up" ? my + a.h + GAP / 2 : vertical ? S.w + GAP / 2 : S.h + GAP / 2;
        edge = vertical ? { vertical, x: across, y: from, len: to - from } : { vertical, x: from, y: across, len: to - from };
      }
    }
    let x = Math.max(...[...rects.values()].map((r) => r.x + r.w)) + APART;
    for (const s of screens) {
      if (rects.has(s.id)) continue;
      rects.set(s.id, { x, y: S.h - s.h, w: s.w, h: s.h });
      x += s.w + APART;
    }
  }
  return fit(screens, rects, edge ? [edge] : [], VIEW, opts.below ?? 0);
}

interface RawEdge {
  vertical: boolean;
  x: number;
  y: number;
  len: number;
}

/** The rectangles (inches) centered on the canvas, which grows if they do not fit. */
function fit(screens: LayoutScreen[], rects: Map<string, Rect>, raw: RawEdge[], VIEW: { w: number; h: number }, below: number): Drawing {
  const all = [...rects.values()];
  if (all.length === 0) return { boxes: [], edge: null, edges: [], aspect: VIEW.w / VIEW.h };
  const minx = Math.min(0, ...all.map((r) => r.x));
  const maxx = Math.max(...all.map((r) => r.x + r.w));
  const miny = Math.min(0, ...all.map((r) => r.y));
  const maxy = Math.max(...all.map((r) => r.y + r.h)) + below;
  // If the desk does not fit in 76 × 26, the canvas grows with the same aspect ratio.
  const grow = Math.max(1, (maxx - minx) / VIEW.w, (maxy - miny) / VIEW.h);
  const W = VIEW.w * grow;
  const H = VIEW.h * grow;
  const ox = (W - (maxx - minx)) / 2 - minx;
  const oy = (H - (maxy - miny)) / 2 - miny;
  const boxes = screens.flatMap((s) => {
    const r = rects.get(s.id);
    return r ? [{ id: s.id, left: ((r.x + ox) / W) * 100, top: ((r.y + oy) / H) * 100, width: (r.w / W) * 100, height: (r.h / H) * 100 }] : [];
  });
  const edges = raw.map((e) => ({ vertical: e.vertical, left: ((e.x + ox) / W) * 100, top: ((e.y + oy) / H) * 100, length: (e.len / (e.vertical ? H : W)) * 100 }));
  return { boxes, edge: edges[0] ?? null, edges, aspect: W / H };
}

// ---- Custom order (T-369) ------------------------------------------------------------------

/** The user put the screens in an order of their own. */
export const isCustom = (arr: Arrangement): boolean => (arr.order?.length ?? 0) > 0;

/** Machine of a screen id of the order (`a:<id>`). */
const machineOfId = (id: string): Machine | null => (id.startsWith("a:") ? "a" : id.startsWith("b:") ? "b" : null);

/**
 * The row the engine follows, left to right (`row` in tandem-input): the connected screens in
 * the order; one the order does not name goes right after the last of its machine, and a
 * machine the order does not name at all goes on its side of the preset, in its own order.
 */
export function rowOf(layout: LayoutView): string[] {
  const usable = layout.screens.filter((s) => s.usable && s.machine);
  const row = (layout.arrangement.order ?? []).filter((id, i, all) => all.indexOf(id) === i && usable.some((s) => s.id === id));
  const machineOf = (id: string) => usable.find((x) => x.id === id)?.machine;
  for (const m of ["a", "b"] as Machine[]) {
    const rest = usable.filter((s) => s.machine === m && !row.includes(s.id)).sort((p, q) => (p.native?.x ?? p.x) - (q.native?.x ?? q.x) || (p.native?.y ?? p.y) - (q.native?.y ?? q.y));
    const first = (layout.arrangement.aSide === "left" || layout.arrangement.aSide === "up") === (m === "a");
    let front = 0;
    for (const s of rest) {
      const last = row.map(machineOf).lastIndexOf(m);
      if (last >= 0) row.splice(last + 1, 0, s.id);
      else if (first) row.splice(front++, 0, s.id);
      else row.push(s.id);
    }
  }
  return row;
}

/** The row with `id` moved to `index` (counted without it). */
export function moveInRow(row: string[], id: string, index: number): string[] {
  const rest = row.filter((x) => x !== id);
  if (rest.length === row.length) return row;
  const at = Math.max(0, Math.min(rest.length, index));
  return [...rest.slice(0, at), id, ...rest.slice(at)];
}

/** Where a screen dropped at `x` (percent of the canvas) goes in the row: before the first one whose centre is to its right. */
export function dropIndex(drawing: Drawing, row: string[], id: string, x: number): number {
  const others = row.filter((r) => r !== id);
  const centre = (r: string) => {
    const b = drawing.boxes.find((box) => box.id === r);
    return b ? b.left + b.width / 2 : Infinity;
  };
  const i = others.findIndex((r) => centre(r) > x);
  return i < 0 ? others.length : i;
}

/**
 * The arrangement with the screens in `row` (the patch the canvas saves). The screens of the old
 * order that are not connected keep their place, after the one they followed. `aSide` follows
 * the row (A on the left if a screen of A comes first) so the preset views and the crossing test
 * say the same.
 */
export function withRow(arr: Arrangement, row: string[], screens: LayoutScreen[] = []): Arrangement {
  const machineOf = (id: string) => screens.find((s) => s.id === id)?.machine ?? machineOfId(id);
  const order = [...row];
  const before = arr.order ?? [];
  before.forEach((id, i) => {
    if (order.includes(id) || !machineOf(id)) return;
    const prev = before
      .slice(0, i)
      .reverse()
      .find((p) => order.includes(p));
    order.splice(prev === undefined ? 0 : order.indexOf(prev) + 1, 0, id);
  });
  const firstA = row.findIndex((id) => machineOf(id) === "a");
  const firstB = row.findIndex((id) => machineOf(id) === "b");
  const aSide: Side = firstA < 0 || firstB < 0 ? arr.aSide : firstA < firstB ? "left" : "right";
  return { aSide, align: arr.align, order: order.filter((id) => machineOf(id) !== null) };
}

/** Drag `id` to `x` (percent of the canvas): the new arrangement, or `null` if nothing moves. */
export function dragTo(layout: LayoutView, drawing: Drawing, id: string, x: number): Arrangement | null {
  const row = rowOf(layout);
  if (!row.includes(id)) return null;
  const next = moveInRow(row, id, dropIndex(drawing, row, id, x));
  if (isCustom(layout.arrangement) && next.join() === row.join()) return null;
  return withRow(layout.arrangement, next, layout.screens);
}

/** Move `id` one place left (`-1`) or right (`1`) in the row, from the keyboard. */
export function nudge(layout: LayoutView, id: string, dir: -1 | 1): Arrangement | null {
  const row = rowOf(layout);
  const i = row.indexOf(id);
  if (i < 0 || i + dir < 0 || i + dir >= row.length) return null;
  return withRow(layout.arrangement, moveInRow(row, id, i + dir), layout.screens);
}

/** The same arrangement (preset, alignment and custom order). */
export function sameArrangement(x: Arrangement, y: Arrangement): boolean {
  return x.aSide === y.aSide && x.align === y.align && (x.order ?? []).join("\n") === (y.order ?? []).join("\n");
}

/**
 * The machines whose screens the custom order puts in another order than their own system does
 * (Displays on macOS, Display settings on Windows): between them the cursor goes where the
 * system says, so the user is told.
 */
export function systemOrderDiffers(layout: LayoutView): Machine[] {
  if (!isCustom(layout.arrangement)) return [];
  const row = rowOf(layout);
  const byId = new Map(layout.screens.map((s) => [s.id, s]));
  return (["a", "b"] as Machine[]).filter((m) => {
    const own = row.map((id) => byId.get(id)).filter((s): s is LayoutScreen => s?.machine === m);
    return own.some((s, i) => {
      const prev = own[i - 1];
      return prev !== undefined && (s.native?.x ?? s.x) < (prev.native?.x ?? prev.x);
    });
  });
}

/** The custom order drawn as the engine sees it: one row, each screen aligned with `align` and every pair of neighbours of different machines with its edge. */
function drawRow(layout: LayoutView, opts: DrawOptions): Drawing {
  const VIEW = opts.view ?? DEFAULT_VIEW;
  const GAP = opts.gap ?? DEFAULT_GAP;
  const k = FACTOR[layout.arrangement.align];
  const byId = new Map(layout.screens.map((s) => [s.id, s]));
  const row = rowOf(layout).flatMap((id) => {
    const s = byId.get(id);
    return s ? [s] : [];
  });
  const rects = new Map<string, Rect>();
  const edges: RawEdge[] = [];
  const H = Math.max(0, ...row.map((s) => s.h));
  let x = 0;
  let prev: { s: LayoutScreen; r: Rect } | null = null;
  for (const s of row) {
    if (prev) x += GAP;
    const r = { x, y: (H - s.h) * k, w: s.w, h: s.h };
    rects.set(s.id, r);
    x += s.w;
    if (prev && prev.s.machine !== s.machine) {
      const from = Math.max(prev.r.y, r.y);
      const to = Math.min(prev.r.y + prev.r.h, r.y + r.h);
      if (to > from) edges.push({ vertical: true, x: r.x - GAP / 2, y: from, len: to - from });
    }
    prev = { s, r };
  }
  if (rects.size > 0) x += APART;
  for (const s of layout.screens) {
    if (rects.has(s.id)) continue;
    rects.set(s.id, { x, y: H - s.h, w: s.w, h: s.h });
    x += s.w + APART;
  }
  return fit(layout.screens, rects, edges, VIEW, opts.below ?? 0);
}

// ---- Panel ---------------------------------------------------------------------------------

/** The mini plan slots, as a percentage (those of the mockup). */
export const SLOTS: Record<Side, { left: number; top: number; width: number; height: number }> = {
  up: { left: 40, top: 7, width: 20, height: 22 },
  down: { left: 40, top: 71, width: 20, height: 22 },
  left: { left: 6, top: 37, width: 20, height: 26 },
  right: { left: 74, top: 37, width: 20, height: 26 },
};

export const SIDE_LABEL: Record<Side, string> = { up: "Top", down: "Bottom", left: "Left", right: "Right" };

/** The alignment labels: on the sides it aligns vertically, above and below horizontally. */
export function alignLabels(side: Side): Record<Align, string> {
  return isVertical(side) ? { start: "Top", center: "Center", end: "Bottom" } : { start: "Left", center: "Center", end: "Right" };
}

export interface Panel {
  screen: LayoutScreen;
  /** The main screen of the other machine (the one that moves in the mini plan), if it can be edited. */
  other: LayoutScreen | null;
  /** Where `other` is relative to the chosen one. */
  shown: Side;
  /** "Where is MacBook Pro?". */
  question: string;
}

/** What the panel shows for the chosen screen. */
export function panelFor(layout: LayoutView, selected: string): Panel | null {
  const screen = layout.screens.find((s) => s.id === selected);
  if (!screen) return null;
  const m = screen.machine;
  const other = m ? mainOf(layout.screens, m === "a" ? "b" : "a") : null;
  // All the connected screens of a machine edit the same arrangement.
  const editable = screen.usable && m !== null && other !== null;
  const aSide = layout.arrangement.aSide;
  // `aSide` is where A is seen from B: from A, B is on the opposite side.
  const shown = m === "a" ? OPPOSITE[aSide] : aSide;
  return { screen, other: editable ? other : null, shown, question: editable && other ? `Where is ${other.ask}?` : "" };
}

/** Put the other machine in `slot` of the mini plan of `machine`'s screen. */
export function placeOther(arr: Arrangement, machine: Machine, slot: Side): Arrangement {
  // A preset clicked: it replaces the custom order (T-369); nothing else does.
  return { aSide: machine === "a" ? OPPOSITE[slot] : slot, align: arr.align };
}

/** The screen chosen on opening: the main one of the other machine (the one usually moved around). */
export function initialSelection(layout: LayoutView, here: Machine): string | null {
  const peer = mainOf(layout.screens, here === "a" ? "b" : "a");
  return peer?.id ?? mainOf(layout.screens, here)?.id ?? layout.screens[0]?.id ?? null;
}

// ---- Data of a screen ----------------------------------------------------------------------

const RATIOS: [number, number][] = [
  [16, 10],
  [16, 9],
  [21, 9],
  [32, 9],
  [4, 3],
  [3, 2],
  [5, 4],
];

/** "16:9", "21:9" (3440 × 1440 is sold as 21:9) or, if it resembles none, "1.85:1". */
export function ratioLabel(w: number, h: number): string {
  if (!(w > 0 && h > 0)) return "—";
  const r = w / h;
  let best: [number, number] | null = null;
  let err = Infinity;
  for (const [x, y] of RATIOS) {
    const e = Math.abs(r - x / y) / (x / y);
    if (e < err) {
      err = e;
      best = [x, y];
    }
  }
  return best && err < 0.05 ? `${best[0]}:${best[1]}` : `${r.toFixed(2)}:1`;
}

/** Logical points per inch assumed when the screen does not report its physical size. */
export const ASSUMED_PPI = 110;

/** A screen in its machine's native coordinates, with its physical size in inches. */
export interface NativePart {
  x: number;
  y: number;
  w: number;
  h: number;
  /** Physical width and height, in inches. */
  pw: number;
  ph: number;
}

/** Native units that still count as touching (the systems round some edges). */
const TOUCH = 2;

/**
 * Where each screen of one machine sits in inches (T-356): its physical size, and its
 * position from the native layout. Screens of different densities do not share one scale, so a
 * screen that touches one already placed is put right against it (and slides along that edge
 * by the neighbour's scale); one that touches none keeps its native offset from the first.
 * Returns the position of each part, in the same order.
 */
export function placePhysical(parts: NativePart[]): { x: number; y: number }[] {
  const out: ({ x: number; y: number } | null)[] = parts.map(() => null);
  const k = parts.map((p) => (p.w > 0 ? p.pw / p.w : 1 / ASSUMED_PPI));
  const order = parts.map((_, i) => i).sort((i, j) => (parts[i]?.x ?? 0) - (parts[j]?.x ?? 0) || (parts[i]?.y ?? 0) - (parts[j]?.y ?? 0));
  const first = order[0];
  if (first === undefined) return [];
  out[first] = { x: 0, y: 0 };
  const near = (a: number, b: number) => Math.abs(a - b) <= TOUCH;
  for (;;) {
    let placed = false;
    for (const i of order) {
      if (out[i]) continue;
      const p = parts[i]!;
      for (const j of order) {
        const at = out[j];
        const q = parts[j]!;
        if (!at) continue;
        const kj = k[j]!;
        let pos: { x: number; y: number } | null = null;
        if (near(p.x, q.x + q.w)) pos = { x: at.x + q.pw, y: at.y + (p.y - q.y) * kj };
        else if (near(p.x + p.w, q.x)) pos = { x: at.x - p.pw, y: at.y + (p.y - q.y) * kj };
        else if (near(p.y, q.y + q.h)) pos = { x: at.x + (p.x - q.x) * kj, y: at.y + q.ph };
        else if (near(p.y + p.h, q.y)) pos = { x: at.x + (p.x - q.x) * kj, y: at.y - p.ph };
        if (pos) {
          out[i] = pos;
          placed = true;
          break;
        }
      }
    }
    if (out.every((o) => o !== null)) break;
    if (!placed) {
      // Not touching any placed screen: keep its native offset from the first one.
      const i = order.find((x) => out[x] === null)!;
      const p = parts[i]!;
      const f = parts[first]!;
      out[i] = { x: (p.x - f.x) * k[first]!, y: (p.y - f.y) * k[first]! };
    }
  }
  return out.map((o) => o ?? { x: 0, y: 0 });
}

// ---- Colors --------------------------------------------------------------------------------

function hex(c: string): [number, number, number] | null {
  const m = /^#([0-9a-f]{6})$/i.exec(c);
  if (!m?.[1]) return null;
  const n = parseInt(m[1], 16);
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
}

const toHex = (rgb: number[]) => `#${rgb.map((v) => Math.round(Math.max(0, Math.min(255, v))).toString(16).padStart(2, "0")).join("")}`;

// The two default accents have the exact tones of the mockup; the rest is computed the same way.
const FILL: Record<string, string> = { "#7aa7e6": "#16202e", "#a99be8": "#1d1a2b" };
const WALL: Record<string, [string, string]> = { "#7aa7e6": ["#34496a", "#1d2738"], "#a99be8": ["#463d63", "#241f33"] };

/** A screen's background on the canvas: its machine's accent, very dark. */
export function fillOf(color: string): string {
  const known = FILL[color.toLowerCase()];
  if (known) return known;
  const rgb = hex(color);
  return rgb ? toHex(rgb.map((v) => v * 0.19)) : "#16171b";
}

/** The screen background of the panel thumbnail. */
export function wallOf(color: string): string {
  const known = WALL[color.toLowerCase()];
  const rgb = hex(color);
  const [from, to] = known ?? (rgb ? [toHex(rgb.map((v) => v * 0.42)), toHex(rgb.map((v) => v * 0.22))] : ["#2a2c33", "#18191d"]);
  return `linear-gradient(160deg,${from},${to})`;
}

// ---- Crossing test -----------------------------------------------------------------------

/** Which way the cursor has to leave `from` to reach the other machine. */
export function exitSide(arr: Arrangement, from: Machine): Side {
  // `aSide` is the side of B where A is: from B you leave through `aSide`, from A through the opposite.
  return from === "b" ? arr.aSide : OPPOSITE[arr.aSide];
}

/** "right of", "above". */
export const SIDE_PHRASE: Record<Side, string> = { right: "to the right of", left: "to the left of", up: "above", down: "below" };
/** «the right», «the top». */
export const SIDE_BY: Record<Side, string> = { right: "the right", left: "the left", up: "the top", down: "the bottom" };
