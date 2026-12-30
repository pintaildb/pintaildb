// PintailDB in a web page. See README.md.
import { encodeParameters } from './values.js';

export class PintailDB {
  #worker;
  #waiting = new Map();
  #lastId = 0;
  #ended = null;

  /** Opens a database: in memory, or the file `path` among `files`. */
  static async open({ wasm = new URL('./pintaildb.wasm', import.meta.url), worker, path, files = {} } = {}) {
    const db = new PintailDB();
    db.#start(worker ?? new Worker(new URL('./worker.js', import.meta.url), { type: 'module' }));
    try {
      const given = wasm instanceof WebAssembly.Module ? { module: wasm } : { url: new URL(wasm, globalThis.location?.href).href };
      const { version } = await db.#ask('start', { ...given, path, files: Object.entries(files) });
      db.version = version;
      return db;
    } catch (error) {
      db.terminate();
      throw error;
    }
  }

  #start(worker) {
    this.#worker = worker;
    worker.onmessage = ({ data: { id, value, error } }) => {
      const { resolve, reject } = this.#waiting.get(id) ?? {};
      this.#waiting.delete(id);
      if (error === undefined) resolve?.(value);
      else reject?.(new Error(error));
    };
    worker.onerror = (event) => this.#end(`the worker failed: ${event.message ?? 'it could not be loaded'}`);
  }

  #ask(op, given = {}) {
    if (this.#ended) return Promise.reject(new Error(this.#ended));
    return new Promise((resolve, reject) => {
      const id = ++this.#lastId;
      this.#worker.postMessage({ id, op, ...given });
      this.#waiting.set(id, { resolve, reject });
    });
  }

  #end(reason) {
    this.#ended ??= reason;
    this.#worker.terminate();
    for (const { reject } of this.#waiting.values()) reject(new Error(reason));
    this.#waiting.clear();
  }

  async connect() {
    return new Connection((op, given) => this.#ask(op, given), await this.#ask('connect'));
  }

  /** Puts a file where SQL finds it as `name`. A Blob or File is read piece by piece, when a query needs it. */
  async registerFile(name, data) {
    await this.#ask('put', { name, data });
  }

  /** The bytes of a file, such as one a COPY wrote. */
  readFile(name) {
    return this.#ask('get', { name });
  }

  async removeFile(name) {
    await this.#ask('remove', { name });
  }

  listFiles() {
    return this.#ask('list');
  }

  /** Closes the database after the queries that were asked before. */
  async close() {
    if (this.#ended) return;
    try {
      await this.#ask('close');
    } finally {
      this.#end('the database is closed');
    }
  }

  /** Stops at once, also in the middle of a query; what is in the database is lost. */
  terminate() {
    this.#end('the database was terminated');
  }
}

class Connection {
  #ask;
  #id;

  constructor(ask, id) {
    this.#ask = ask;
    this.#id = id;
  }

  /** Runs `sql` and gives `{columns, rows}` of its last statement. */
  async query(sql, parameters) {
    return this.#ask('query', { connection: this.#id, sql, parameters: encodeParameters(parameters), format: 'rows' });
  }

  /** Runs `sql` and gives the result as an Arrow IPC stream. */
  async queryArrow(sql, parameters) {
    return this.#ask('query', { connection: this.#id, sql, parameters: encodeParameters(parameters), format: 'arrow' });
  }

  async close() {
    await this.#ask('disconnect', { connection: this.#id });
  }
}
