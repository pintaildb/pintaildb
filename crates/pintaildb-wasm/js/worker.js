// Runs the engine, so that a query does not hold up the page. Takes `{id, op, ...}` and answers `{id, value}` or
// `{id, error}`, one after another.
import { Engine } from './engine.js';
import { decodeRows } from './values.js';

let engine;

const operations = {
  async start({ module, url, path, files }) {
    if (!module) {
      const response = await fetch(url);
      if (!response.ok) throw new Error(`${url}: ${response.status} ${response.statusText}`);
      // compiling while it loads needs the server to send application/wasm
      module = response.headers.get('content-type')?.startsWith('application/wasm')
        ? await WebAssembly.compileStreaming(response)
        : await WebAssembly.compile(await response.arrayBuffer());
    }
    engine = await Engine.create(module);
    for (const [name, data] of files) engine.files.put(name, data);
    return engine.json({ op: 'open', path });
  },
  connect: () => engine.json({ op: 'connect' }).connection,
  disconnect: ({ connection }) => void engine.call({ op: 'disconnect', connection }),
  query({ connection, sql, parameters, format }) {
    const request = { op: 'query', connection, sql, parameters, format };
    return format === 'arrow' ? engine.call(request) : decodeRows(engine.json(request));
  },
  put: ({ name, data }) => engine.files.put(name, data),
  get: ({ name }) => engine.files.get(name),
  remove: ({ name }) => engine.files.remove(name),
  list: () => engine.files.list(),
  close: () => void (engine.failure || engine.call({ op: 'close' })),
};

let last = Promise.resolve();
self.onmessage = ({ data: { id, op, ...given } }) => {
  last = last.then(async () => {
    try {
      const value = await operations[op](given);
      self.postMessage({ id, value }, value instanceof Uint8Array ? [value.buffer] : []);
    } catch (error) {
      self.postMessage({ id, error: error.message });
    }
  });
};
