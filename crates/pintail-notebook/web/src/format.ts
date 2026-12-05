// Text for the cells of the result grid, read from the Arrow buffers so that every digit the engine sent shows:
// microsecond timestamps and times, decimals at their scale, 64- and 128-bit integers in full.

import { DataType, IntervalUnit, TimeUnit, makeVector, type Data, type Field } from 'apache-arrow';

// a Vector over one chunk, made once: getters of strings, decimals and nested values go through it
const vectors = new WeakMap<Data, ReturnType<typeof makeVector>>();
function vector(data: Data) {
  let made = vectors.get(data);
  if (!made) {
    made = makeVector(data);
    vectors.set(data, made);
  }
  return made;
}

export type CellText = (data: Data, index: number) => string | null;

export interface Column {
  name: string;
  /** the PintailDB type, as the server named it */
  type: string;
  /** numbers align right */
  numeric: boolean;
  text: CellText;
}

const pad = (n: number | bigint, width = 2) => String(n).padStart(width, '0');

function civil(days: number): string {
  // days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm)
  const z = days + 719468;
  const era = Math.floor(z / 146097);
  const doe = z - era * 146097;
  const yoe = Math.floor((doe - Math.floor(doe / 1460) + Math.floor(doe / 36524) - Math.floor(doe / 146096)) / 365);
  const doy = doe - (365 * yoe + Math.floor(yoe / 4) - Math.floor(yoe / 100));
  const mp = Math.floor((5 * doy + 2) / 153);
  const d = doy - Math.floor((153 * mp + 2) / 5) + 1;
  const m = mp < 10 ? mp + 3 : mp - 9;
  const y = yoe + era * 400 + (m <= 2 ? 1 : 0);
  return y <= 0 ? `${pad(1 - y, 4)}-${pad(m)}-${pad(d)} (BC)` : `${pad(y, 4)}-${pad(m)}-${pad(d)}`;
}

/** micros of a day as HH:MM:SS[.ffffff] */
function clock(micros: bigint): string {
  const seconds = micros / 1000000n;
  const fraction = micros % 1000000n;
  const text = `${pad(seconds / 3600n)}:${pad((seconds / 60n) % 60n)}:${pad(seconds % 60n)}`;
  return fraction === 0n ? text : `${text}.${pad(fraction, 6).replace(/0+$/, '')}`;
}

const MICROS: Record<number, bigint> = {
  [TimeUnit.SECOND]: 1000000n,
  [TimeUnit.MILLISECOND]: 1000n,
  [TimeUnit.MICROSECOND]: 1n,
};

function toMicros(value: bigint | number, unit: TimeUnit): bigint {
  if (unit === TimeUnit.NANOSECOND) return BigInt(value) / 1000n;
  return BigInt(value) * MICROS[unit];
}

function timestamp(micros: bigint): string {
  const day = 86400000000n;
  let days = micros / day;
  let rest = micros % day;
  if (rest < 0n) {
    rest += day;
    days -= 1n;
  }
  return `${civil(Number(days))} ${clock(rest)}`;
}

function decimal(unscaled: string, scale: number): string {
  if (scale === 0) return unscaled;
  const negative = unscaled.startsWith('-');
  const digits = (negative ? unscaled.slice(1) : unscaled).padStart(scale + 1, '0');
  const text = `${digits.slice(0, -scale)}.${digits.slice(-scale)}`;
  return negative ? `-${text}` : text;
}

function interval(months: number, days: number, micros: bigint): string {
  const parts: string[] = [];
  const years = Math.trunc(months / 12);
  const m = months % 12;
  const plural = (n: number, word: string) => `${n} ${word}${Math.abs(n) === 1 ? '' : 's'}`;
  if (years) parts.push(plural(years, 'year'));
  if (m) parts.push(plural(m, 'month'));
  if (days) parts.push(plural(days, 'day'));
  if (micros || !parts.length) parts.push((micros < 0n ? '-' : '') + clock(micros < 0n ? -micros : micros));
  return parts.join(' ');
}

/** Text for a value Arrow JS made (for nested values: lists, structs, maps). */
function generic(value: unknown): string {
  if (value === null || value === undefined) return 'NULL';
  if (typeof value === 'string') return value;
  if (typeof value === 'bigint' || typeof value === 'number' || typeof value === 'boolean') return String(value);
  if (value instanceof Date) return value.toISOString();
  if (value instanceof Uint8Array) return hex(value);
  const object = value as { toArray?: () => unknown[]; toJSON?: () => unknown; [Symbol.iterator]?: unknown };
  if (typeof object.toArray === 'function' && !('toJSON' in object && object.constructor?.name === 'StructRow')) {
    return `[${Array.from(object.toArray(), generic).join(', ')}]`;
  }
  if (typeof object.toJSON === 'function') {
    const json = object.toJSON() as Record<string, unknown>;
    return `{${Object.entries(json).map(([k, v]) => `'${k}': ${generic(v)}`).join(', ')}}`;
  }
  return String(value);
}

function hex(bytes: Uint8Array): string {
  let out = '';
  for (const b of bytes) out += b >= 32 && b < 127 && b !== 92 ? String.fromCharCode(b) : `\\x${b.toString(16).toUpperCase().padStart(2, '0')}`;
  return out;
}

function textOf(type: DataType): { numeric: boolean; text: CellText } {
  if (DataType.isInt(type) || DataType.isFloat(type)) {
    return { numeric: true, text: (d, i) => String(d.values[i]) };
  }
  if (DataType.isDecimal(type)) {
    const scale = type.scale;
    return { numeric: true, text: (d, i) => decimal(String(vector(d).get(i)), scale) };
  }
  if (DataType.isBool(type)) {
    return { numeric: false, text: (d, i) => String(vector(d).get(i)) };
  }
  if (DataType.isDate(type)) {
    return {
      numeric: false,
      text: (d, i) =>
        type.unit === 0 ? civil(Number(d.values[i])) : civil(Math.floor(Number(d.values[i]) / 86400000)),
    };
  }
  if (DataType.isTimestamp(type)) {
    const zone = type.timezone ? `+00` : '';
    return { numeric: false, text: (d, i) => timestamp(toMicros(d.values[i], type.unit)) + zone };
  }
  if (DataType.isTime(type)) {
    return { numeric: false, text: (d, i) => clock(toMicros(d.values[i], type.unit)) };
  }
  if (DataType.isInterval(type) && type.unit === IntervalUnit.MONTH_DAY_NANO) {
    return {
      numeric: false,
      text: (d, i) => {
        const v = d.values as Int32Array;
        const nanos = (BigInt(v[4 * i + 3]) << 32n) | BigInt(v[4 * i + 2] >>> 0);
        return interval(v[4 * i], v[4 * i + 1], nanos / 1000n);
      },
    };
  }
  if (DataType.isUtf8(type) || DataType.isLargeUtf8(type)) {
    return { numeric: false, text: (d, i) => vector(d).get(i) as string };
  }
  if (DataType.isBinary(type) || DataType.isLargeBinary(type) || DataType.isFixedSizeBinary(type)) {
    return { numeric: false, text: (d, i) => hex(vector(d).get(i) as Uint8Array) };
  }
  if (DataType.isStruct(type)) {
    // {'a': 1, 'b': x}, as the shell prints a struct
    const fields = type.children.map((f) => ({ name: f.name, text: nested(f.type) }));
    return {
      numeric: false,
      text: (d, i) => `{${fields.map((f, k) => `'${f.name}': ${f.text(d.children[k], i)}`).join(', ')}}`,
    };
  }
  if (DataType.isMap(type)) {
    // {k=1, l=2}: a list of key-value structs
    const entry = type.children[0].type as DataType;
    const key = nested(entry.children[0].type);
    const value = nested(entry.children[1].type);
    return {
      numeric: false,
      text: (d, i) => {
        const offsets = d.valueOffsets as Int32Array;
        const entries = d.children[0];
        const parts: string[] = [];
        for (let j = offsets[i]; j < offsets[i + 1]; j++) {
          parts.push(`${key(entries.children[0], j)}=${value(entries.children[1], j)}`);
        }
        return `{${parts.join(', ')}}`;
      },
    };
  }
  if (DataType.isList(type) || DataType.isFixedSizeList(type)) {
    const item = nested(type.children[0].type);
    const size = DataType.isFixedSizeList(type) ? type.listSize : 0;
    return {
      numeric: false,
      text: (d, i) => {
        const offsets = d.valueOffsets as Int32Array | undefined;
        const [from, to] = size ? [i * size, (i + 1) * size] : [offsets![i], offsets![i + 1]];
        const parts: string[] = [];
        for (let j = from; j < to; j++) parts.push(item(d.children[0], j));
        return `[${parts.join(', ')}]`;
      },
    };
  }
  return { numeric: false, text: (d, i) => generic(vector(d).get(i)) };
}

/** Text for a value inside a list, struct or map, NULL for a null one. */
function nested(type: DataType): (data: Data, index: number) => string {
  const shown = textOf(type);
  return (d, i) => (d.getValid(i) ? (shown.text(d, i) ?? 'NULL') : 'NULL');
}

export function columnOf(field: Field): Column {
  const shown = textOf(field.type);
  return {
    name: field.name,
    type: field.metadata.get('pintail.type') ?? String(field.type),
    numeric: shown.numeric,
    text: (d, i) => (d.getValid(i) ? shown.text(d, i) : null),
  };
}
