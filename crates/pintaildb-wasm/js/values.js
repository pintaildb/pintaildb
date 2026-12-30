// Values between JavaScript and the module's JSON (`src/parameters.rs` and `src/answer.rs`).

const toHex = (bytes) => Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('');

const fromHex = (hex) => {
  const bytes = new Uint8Array(hex.length / 2);
  for (let i = 0; i < bytes.length; i++) bytes[i] = parseInt(hex.substr(i * 2, 2), 16);
  return bytes;
};

const parameter = (value) => {
  if (value === null || value === undefined) return null;
  switch (typeof value) {
    case 'boolean':
    case 'string':
      return value;
    case 'bigint':
      return { bigint: String(value) };
    case 'number':
      // JSON has no form for NaN and the infinities; a whole number past 2^53 is not exact, so it goes as a DOUBLE
      return Number.isFinite(value) && (!Number.isInteger(value) || Number.isSafeInteger(value))
        ? value : { number: String(value) };
  }
  if (value instanceof Date) {
    if (Number.isNaN(value.getTime())) throw new TypeError('an invalid Date cannot be a parameter');
    return { date: value.getTime() * 1000 };
  }
  if (value instanceof ArrayBuffer) return { bytes: toHex(new Uint8Array(value)) };
  if (ArrayBuffer.isView(value)) return { bytes: toHex(new Uint8Array(value.buffer, value.byteOffset, value.byteLength)) };
  throw new TypeError(`${Object.prototype.toString.call(value)} cannot be a parameter`);
};

/** The parameters of a query: a list for `?` and `$1`, an object for `$name`. */
export function encodeParameters(given) {
  if (given === null || given === undefined) return null;
  if (Array.isArray(given)) return given.map(parameter);
  if (typeof given === 'object') return Object.fromEntries(Object.entries(given).map(([name, value]) => [name, parameter(value)]));
  throw new TypeError('parameters are a list or an object');
}

/** A function that makes the JavaScript value of what the module wrote for a kind; none where it is that value. */
function decoder(kind) {
  if (kind === 'bigint') return BigInt;
  if (kind === 'number') return Number;
  if (kind === 'bytes') return fromHex;
  if (kind.list) {
    const child = orNull(decoder(kind.list));
    return child ? (items) => items.map(child) : null;
  }
  if (kind.struct) {
    const names = kind.struct.map(([name]) => name);
    const children = kind.struct.map(([, child]) => orNull(decoder(child)));
    return (items) => Object.fromEntries(items.map((item, i) => [names[i], children[i] ? children[i](item) : item]));
  }
  if (kind.map) {
    const [key, value] = kind.map.map((child) => orNull(decoder(child)) ?? ((item) => item));
    return (entries) => new Map(entries.map(([k, v]) => [key(k), value(v)]));
  }
  return null;
}

const orNull = (decode) => decode && ((value) => (value === null ? null : decode(value)));

/** The names the rows use: a second column `a` is `a_1`, as an object has each name once. */
function distinct(names) {
  const used = new Set(names);
  const seen = new Set();
  return names.map((name) => {
    let own = name;
    for (let i = 1; seen.has(own); i++) {
      own = `${name}_${i}`;
      if (used.has(own)) own = name;
    }
    seen.add(own);
    return own;
  });
}

/** `{columns: [{name, type}], rows: [{name: value}]}` of an answer of the module. */
export function decodeRows(answer) {
  const names = distinct(answer.names);
  const columns = answer.columns.map((values, i) => {
    const decode = orNull(decoder(answer.kinds[i]));
    return decode ? values.map(decode) : values;
  });
  const rows = Array.from({ length: answer.rows }, (_, row) =>
    Object.fromEntries(names.map((name, i) => [name, columns[i][row]])));
  return { columns: names.map((name, i) => ({ name, type: answer.types[i] })), rows };
}
