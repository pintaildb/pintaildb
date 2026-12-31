/** What a query gives: BIGINT and wider as bigint, BLOB as Uint8Array, STRUCT as object, MAP as Map, and DECIMAL, dates
 * and times as the text SQL shows. */
export type Value =
  | null
  | boolean
  | number
  | bigint
  | string
  | Uint8Array
  | Value[]
  | { [name: string]: Value }
  | Map<Value, Value>;

export type Parameter = null | undefined | boolean | number | bigint | string | Date | ArrayBuffer | ArrayBufferView;
export type Parameters = Parameter[] | { [name: string]: Parameter };
export type FileData = string | ArrayBuffer | ArrayBufferView | Blob;

export interface Result<Row = Record<string, Value>> {
  columns: { name: string; type: string }[];
  rows: Row[];
}

export interface OpenOptions {
  /** Where the module is, or the module; `pintaildb.wasm` beside the script by default. */
  wasm?: string | URL | WebAssembly.Module;
  /** A worker that runs `worker.js`, for bundlers that need to make it themselves. */
  worker?: Worker;
  /** The database file among `files` to open; a database in memory without it. */
  path?: string;
  files?: Record<string, FileData>;
}

export class PintailDB {
  private constructor();
  static open(options?: OpenOptions): Promise<PintailDB>;
  readonly version: string;
  connect(): Promise<Connection>;
  registerFile(name: string, data: FileData): Promise<void>;
  readFile(name: string): Promise<Uint8Array>;
  removeFile(name: string): Promise<void>;
  listFiles(): Promise<{ name: string; size: number }[]>;
  close(): Promise<void>;
  terminate(): void;
}

export interface Connection {
  query<Row = Record<string, Value>>(sql: string, parameters?: Parameters): Promise<Result<Row>>;
  queryArrow(sql: string, parameters?: Parameters): Promise<Uint8Array>;
  close(): Promise<void>;
}
