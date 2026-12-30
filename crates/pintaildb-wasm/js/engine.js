// The module and its files, on the thread that calls it. Pages use index.js, which keeps this in a worker.
import { Files } from './files.js';

export class Engine {
  constructor() {
    this.files = new Files();
    this.failure = null;
  }

  static async create(module) {
    const engine = new Engine();
    let instance;
    const imports = { wasi_snapshot_preview1: engine.files.imports(() => instance.exports.memory) };
    instance = await WebAssembly.instantiate(module, imports);
    engine.exports = instance.exports;
    engine.exports._initialize?.();
    return engine;
  }

  /** The bytes the module answers `request` with. */
  call(request) {
    if (this.failure) throw new Error(this.failure);
    this.files.put('/.pintaildb/request', JSON.stringify(request));
    let status;
    try {
      status = this.exports.pintaildb_call();
    } catch (error) {
      // a trap or a full stack stops the module anywhere, so nothing in its memory can be trusted
      const said = this.files.output[2].trim();
      this.failure = `PintailDB stopped and has to be opened again: ${error.message}${said ? `\n${said}` : ''}`;
      throw new Error(this.failure);
    }
    if (status === 2) throw new Error('the module could not read its request');
    const answer = this.files.get('/.pintaildb/response');
    this.files.put('/.pintaildb/response', '');
    if (status === 1) throw new Error(JSON.parse(new TextDecoder().decode(answer)).message);
    return answer;
  }

  json(request) {
    return JSON.parse(new TextDecoder().decode(this.call(request)));
  }
}
