// A chart of a result's rows, worked out in the page from the rows the cell holds: the columns to plot, an
// aggregate over the x values, and at most MAX_POINTS points a series (evenly sampled) for FacetViz to draw.

import type { Table } from 'apache-arrow';
import { columnOf, type Column } from './format';

export type Aggregate = 'none' | 'sum' | 'avg' | 'count' | 'min' | 'max';
export type ChartKind = 'auto' | 'column' | 'bar' | 'line' | 'area' | 'scatter' | 'pie';
export type Axis = 'numeric' | 'time' | 'text';

export interface ChartSpec {
  x: string;
  y: string[];
  aggregate: Aggregate;
  kind: ChartKind;
  /** a column whose values each get a series of their own */
  by?: string | null;
}

export interface Plotted {
  type: Exclude<ChartKind, 'auto'>;
  axis: Axis;
  categories?: string[];
  series: { name: string; data: Array<[number, number] | number | null> }[];
  /** what was left out, for the page to say */
  notes: string[];
}

export const MAX_POINTS = 5000;
export const MAX_CATEGORIES = 200;
export const MAX_SERIES = 6;

export function axisOf(column: Column): Axis {
  if (column.numeric) return 'numeric';
  return /^(DATE|TIMESTAMP)/.test(column.type) ? 'time' : 'text';
}

const stamp = /^(-?\d{4,})-(\d\d)-(\d\d)(?:[ T](\d\d):(\d\d):(\d\d)(?:\.(\d{1,3}))?)?/;

/** Milliseconds since 1970 of a date or timestamp as the grid shows it (UTC; a time zone suffix is left out). */
export function timeOf(text: string): number | null {
  const m = stamp.exec(text);
  if (!m) return null;
  const ms = Date.UTC(Number(m[1]), Number(m[2]) - 1, Number(m[3]), Number(m[4] ?? 0), Number(m[5] ?? 0), Number(m[6] ?? 0), Number((m[7] ?? '0').padEnd(3, '0')));
  return Number.isFinite(ms) ? ms : null;
}

/** The values of one column over every batch: numbers for numeric and time columns, text otherwise. */
function values(table: Table, index: number, column: Column, axis: Axis): Array<number | string | null> {
  const out: Array<number | string | null> = new Array(table.numRows);
  let at = 0;
  for (const batch of table.batches) {
    const data = batch.data.children[index];
    for (let i = 0; i < batch.numRows; i++) {
      const text = column.text(data, i);
      if (text === null) out[at++] = null;
      else if (axis === 'numeric') {
        const n = Number(text);
        out[at++] = Number.isFinite(n) ? n : null;
      } else if (axis === 'time') out[at++] = timeOf(text);
      else out[at++] = text;
    }
  }
  return out;
}

export function columnsOf(table: Table): Column[] {
  return table.schema.fields.map(columnOf);
}

/** Whether a column has a value twice in its first rows. */
function repeats(table: Table, index: number, column: Column): boolean {
  const seen = new Set<string | null>();
  const batch = table.batches[0];
  if (!batch) return false;
  const data = batch.data.children[index];
  for (let i = 0; i < Math.min(batch.numRows, 2000); i++) {
    const v = column.text(data, i);
    if (seen.has(v)) return true;
    seen.add(v);
  }
  return false;
}

/** A first chart for a result: a date or text column across, the first number up, summed when x repeats. */
export function suggest(table: Table, columns: Column[], previous?: ChartSpec | null): ChartSpec | null {
  const names = columns.map((c) => c.name);
  if (previous && names.includes(previous.x) && previous.y.every((y) => names.includes(y)) && (!previous.by || names.includes(previous.by)))
    return previous;
  const x = columns.find((c) => axisOf(c) === 'time') ?? columns.find((c) => axisOf(c) === 'text') ?? columns[0];
  if (!x) return null;
  const y = columns.filter((c) => c.numeric && c !== x).slice(0, 1).map((c) => c.name);
  const many = repeats(table, columns.indexOf(x), x);
  return { x: x.name, y, aggregate: !y.length ? 'count' : many ? 'sum' : 'none', kind: 'auto', by: null };
}

/** Every `step`-th point, and the last, so at most `max`. */
function sample<T>(points: T[], max: number): T[] {
  if (points.length <= max) return points;
  const step = points.length / max;
  const out: T[] = [];
  for (let i = 0; i < max - 1; i++) out.push(points[Math.floor(i * step)]);
  out.push(points[points.length - 1]);
  return out;
}

function reduce(aggregate: Aggregate, list: number[], rows: number): number | null {
  if (aggregate === 'count') return rows;
  if (!list.length) return null;
  switch (aggregate) {
    case 'sum':
      return list.reduce((a, b) => a + b, 0);
    case 'avg':
      return list.reduce((a, b) => a + b, 0) / list.length;
    case 'min':
      return list.reduce((a, b) => (b < a ? b : a));
    case 'max':
      return list.reduce((a, b) => (b > a ? b : a));
    default:
      return list[list.length - 1];
  }
}

export const MAX_LINES = 12;

export function plot(table: Table, spec: ChartSpec): Plotted | { error: string } {
  const columns = columnsOf(table);
  const xi = columns.findIndex((c) => c.name === spec.x);
  if (xi < 0) return { error: `No column ${spec.x}.` };
  const axis = axisOf(columns[xi]);
  const bi = spec.by ? columns.findIndex((c) => c.name === spec.by) : -1;
  const aggregate = spec.aggregate;
  const ys = spec.y
    .map((name) => columns.findIndex((c) => c.name === name))
    .filter((i) => i >= 0 && columns[i].numeric)
    .slice(0, bi >= 0 ? 1 : MAX_SERIES);
  if (!ys.length && aggregate !== 'count') return { error: 'Pick a number column to plot, or count the rows.' };
  const notes: string[] = [];
  const xs = values(table, xi, columns[xi], axis);
  const yValues = ys.map((i) => values(table, i, columns[i], 'numeric') as Array<number | null>);
  const yNames = ys.map((i) => (aggregate === 'none' ? columns[i].name : `${aggregate}(${columns[i].name})`));
  const type =
    spec.kind !== 'auto' ? spec.kind : axis === 'time' ? 'line' : axis === 'numeric' ? (aggregate === 'none' ? 'scatter' : 'line') : 'column';

  // the rows of each line: all of them, or those of each value of the split column
  let lines: { name: string; rows: number[] }[] = [{ name: '', rows: Array.from({ length: xs.length }, (_, r) => r) }];
  if (bi >= 0) {
    const split = values(table, bi, columns[bi], 'text');
    const byValue = new Map<string, number[]>();
    split.forEach((v, r) => {
      const k = v === null ? 'NULL' : String(v);
      let rows = byValue.get(k);
      if (!rows) byValue.set(k, (rows = []));
      rows.push(r);
    });
    lines = [...byValue].map(([name, rows]) => ({ name, rows }));
    if (lines.length > MAX_LINES) {
      notes.push(`the first ${MAX_LINES} of ${lines.length} values of ${spec.by}`);
      lines = lines.slice(0, MAX_LINES);
    }
  }
  const measures = aggregate === 'count' ? [-1] : yValues.map((_, s) => s);
  const outs: { name: string; points: Array<[number | string, number | null]> }[] = [];
  for (const line of lines) {
    for (const m of measures) {
      const name = bi >= 0 ? line.name : aggregate === 'count' ? 'count' : yNames[m];
      const points: Array<[number | string, number | null]> = [];
      if (aggregate === 'none') {
        for (const r of line.rows) if (xs[r] !== null) points.push([xs[r]!, yValues[m][r]]);
      } else {
        const groups = new Map<number | string, { rows: number; list: number[] }>();
        for (const r of line.rows) {
          const x = xs[r] ?? 'NULL';
          let g = groups.get(x);
          if (!g) groups.set(x, (g = { rows: 0, list: [] }));
          g.rows++;
          const y = m < 0 ? null : yValues[m][r];
          if (y !== null) g.list.push(y);
        }
        for (const [x, g] of groups) points.push([x, reduce(aggregate, g.list, g.rows)]);
      }
      outs.push({ name, points });
    }
  }

  // bars stand on categories: numbers and dates across become categories, in their order
  const asCategories = axis === 'text' || type === 'pie' || type === 'column' || type === 'bar';
  if (asCategories) {
    // the categories in the order they first come (numbers and dates sorted), the same for every series
    const keys: Array<number | string> = [];
    const known = new Set<string>();
    for (const o of outs)
      for (const [x] of o.points) {
        const k = String(x);
        if (!known.has(k)) known.add(k), keys.push(x);
      }
    if (axis !== 'text') keys.sort((a, b) => (typeof a === 'number' && typeof b === 'number' ? a - b : String(a).localeCompare(String(b))));
    const label = (x: number | string) => (axis === 'time' && typeof x === 'number' ? new Date(x).toISOString().replace('T00:00:00.000Z', '').replace('.000Z', '').replace('T', ' ') : String(x));
    const order = keys.map(String);
    const shown = order.slice(0, MAX_CATEGORIES);
    const categories = keys.slice(0, MAX_CATEGORIES).map(label);
    if (order.length > MAX_CATEGORIES) notes.push(`the first ${MAX_CATEGORIES} of ${order.length.toLocaleString()} values of ${spec.x}`);
    return {
      type,
      axis: 'text',
      categories,
      series: outs.map((o) => {
        const at = new Map(o.points.map(([x, y]) => [String(x), y]));
        return { name: o.name, data: shown.map((c) => at.get(c) ?? null) };
      }),
      notes,
    };
  }

  // numbers and times across: points in x order, sampled
  let sampled = false;
  const series = outs.map((o) => {
    let points = o.points.filter((p): p is [number, number | null] => typeof p[0] === 'number');
    if (type !== 'scatter') points = points.sort((a, b) => a[0] - b[0]);
    if (points.length > MAX_POINTS) {
      sampled = true;
      points = sample(points, MAX_POINTS);
    }
    // a point without a y is a gap
    return { name: o.name, data: points.map((p): [number, number] | null => (p[1] === null ? null : [p[0], p[1]])) };
  });
  if (sampled) notes.push(`at most ${MAX_POINTS.toLocaleString()} points a series, evenly sampled`);
  return { type, axis, series, notes };
}
