// Text for the cells of the result grid, read from the Arrow buffers so that every digit the engine sent shows:
// timestamps and times to their unit, decimals at their scale, 64- and 128-bit integers in full. Floating point
// numbers show as the shell shows them: a REAL with the fewest digits that read back as it, a DOUBLE with up to 15.

import { DataType, IntervalUnit, Precision, TimeUnit, makeVector, type Data, type Field } from 'apache-arrow';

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
  /** the value in full, for its tooltip, where `text` shortens it (a DOUBLE's last digits) */
  full?: CellText;
  /** a REAL's or DOUBLE's value, for the grid to show with the column's own number of decimals */
  float?: (data: Data, index: number) => number;
  /** a REAL: its digits past float32's are noise */
  single?: boolean;
  /** a DECIMAL: exact text the grid groups the thousands of */
  decimal?: boolean;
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

// how many of each unit make a second, and the digits of its fraction
const UNIT: Record<number, [bigint, number]> = {
  [TimeUnit.SECOND]: [1n, 0],
  [TimeUnit.MILLISECOND]: [1000n, 3],
  [TimeUnit.MICROSECOND]: [1000000n, 6],
  [TimeUnit.NANOSECOND]: [1000000000n, 9],
};

/** `units` into a day, `unit` a second, as HH:MM:SS[.fraction], the fraction without its trailing zeros */
function clock(units: bigint, unit: TimeUnit = TimeUnit.MICROSECOND): string {
  const [perSecond, digits] = UNIT[unit];
  const seconds = units / perSecond;
  const fraction = units % perSecond;
  const text = `${pad(seconds / 3600n)}:${pad((seconds / 60n) % 60n)}:${pad(seconds % 60n)}`;
  return fraction === 0n ? text : `${text}.${pad(fraction, digits).replace(/0+$/, '')}`;
}

// a DATE's and a TIMESTAMP's infinity and -infinity, as the engine stores them
const DATE_INFINITY = 2147483647;
const INFINITY = 9223372036854775807n;

function date(days: number): string {
  if (days === DATE_INFINITY) return 'infinity';
  if (days === -DATE_INFINITY) return '-infinity';
  return civil(days);
}

function timestamp(value: bigint, unit: TimeUnit): string {
  if (value === INFINITY) return 'infinity';
  if (value === -INFINITY) return '-infinity';
  const day = 86400n * UNIT[unit][0];
  let days = value / day;
  let rest = value % day;
  if (rest < 0n) {
    rest += day;
    days -= 1n;
  }
  return `${civil(Number(days))} ${clock(rest, unit)}`;
}

/** TIME WITH TIME ZONE from its 64 bits: the time in micros above 24 bits of offset (stored as 15:59:59 minus it) */
function timetz(bits: bigint): string {
  const offset = 57599 - Number(bits & 0xffffffn);
  const abs = Math.abs(offset);
  const [h, m, sec] = [Math.floor(abs / 3600), Math.floor(abs / 60) % 60, abs % 60];
  const zone = `${offset < 0 ? '-' : '+'}${pad(h)}${m || sec ? `:${pad(m)}` : ''}${sec ? `:${pad(sec)}` : ''}`;
  return clock(bits >> 24n) + zone;
}

/** BIT from its bytes: the first counts the padding bits that start the second */
function bitString(bytes: Uint8Array): string {
  let out = '';
  for (let k = 1; k < bytes.length; k++) out += bytes[k].toString(2).padStart(8, '0');
  return out.slice(bytes[0] ?? 0);
}

function special(v: number): string | null {
  if (Number.isNaN(v)) return 'nan';
  if (v === Infinity) return 'inf';
  if (v === -Infinity) return '-inf';
  return null;
}

/** A REAL with the fewest digits that read back as the same float32. */
export function real(v: number): string {
  const s = special(v);
  if (s !== null) return s;
  for (let p = 1; p < 9; p++) {
    const t = Number(v.toPrecision(p));
    if (Math.fround(t) === v) return String(t);
  }
  return String(Number(v.toPrecision(9)));
}

/** A DOUBLE to 15 significant digits: 300861.51, not 300861.51000000036. */
function double(v: number): string {
  return special(v) ?? String(Number(v.toPrecision(15)));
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

type Shown = { numeric: boolean; text: CellText; full?: CellText };

function textOf(type: DataType): Shown {
  if (DataType.isInt(type)) {
    return { numeric: true, text: (d, i) => String(d.values[i]) };
  }
  if (DataType.isFloat(type)) {
    if (type.precision === Precision.DOUBLE) {
      return { numeric: true, text: (d, i) => double(d.values[i]), full: (d, i) => special(d.values[i]) ?? String(d.values[i]) };
    }
    return { numeric: true, text: (d, i) => real(d.values[i]) };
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
        type.unit === 0 ? date(Number(d.values[i])) : date(Math.floor(Number(d.values[i]) / 86400000)),
    };
  }
  if (DataType.isTimestamp(type)) {
    const zone = type.timezone ? `+00` : '';
    return {
      numeric: false,
      text: (d, i) => {
        const shown = timestamp(BigInt(d.values[i]), type.unit);
        return shown.endsWith('infinity') ? shown : shown + zone;
      },
    };
  }
  if (DataType.isTime(type)) {
    return { numeric: false, text: (d, i) => clock(BigInt(d.values[i]), type.unit) };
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

/** Text for the types Arrow has no type of its own for, which the server sends as their bytes or bits. */
function byName(type: string): { numeric: boolean; text: CellText } | null {
  if (type === 'BIT') return { numeric: false, text: (d, i) => bitString(vector(d).get(i) as Uint8Array) };
  if (type === 'TIME WITH TIME ZONE') return { numeric: false, text: (d, i) => timetz(BigInt(d.values[i])) };
  return null;
}

export function columnOf(field: Field): Column {
  const type = field.metadata.get('pintaildb.type') ?? String(field.type);
  const shown: Shown = byName(type) ?? textOf(field.type);
  const full = shown.full;
  return {
    name: field.name,
    type,
    numeric: shown.numeric,
    text: (d, i) => (d.getValid(i) ? shown.text(d, i) : null),
    full: full && ((d, i) => (d.getValid(i) ? full(d, i) : null)),
    float: DataType.isFloat(field.type) ? (d, i) => Number(d.values[i]) : undefined,
    single: DataType.isFloat(field.type) && field.type.precision !== Precision.DOUBLE,
    decimal: DataType.isDecimal(field.type),
  };
}
