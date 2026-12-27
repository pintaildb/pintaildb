// Runs the trial: node run.mjs MODULE.wasm [SQL]...
import { readFile } from 'node:fs/promises';
import { WASI } from 'node:wasi';

const [file, ...statements] = process.argv.slice(2);
// no folder of the machine, and nothing of the machine's environment
const wasi = new WASI({ version: 'preview1', args: ['pintaildb', ...statements], env: {}, returnOnExit: true });
const started = performance.now();
const module = await WebAssembly.compile(await readFile(file));
const compiled = performance.now();
const instance = await WebAssembly.instantiate(module, wasi.getImportObject());
process.exitCode = wasi.start(instance);
const done = performance.now();
console.log(`compiled in ${(compiled - started).toFixed(0)} ms, ran in ${(done - compiled).toFixed(0)} ms`);
