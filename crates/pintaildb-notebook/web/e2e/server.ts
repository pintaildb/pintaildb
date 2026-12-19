// Starts `pintaildb-notebook` on an in-memory database with a fresh notebook folder, reads the URL with the token from
// what it prints, and gives it to the tests as NOTEBOOK_URL; stops it when the tests are done. `startServer` starts one
// more, for a test that stops it.
import { spawn, type ChildProcess } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export interface Started {
  url: string;
  folder: string;
  data: string;
  process: ChildProcess;
  /** stops the server if it still runs, and removes its folders */
  end: () => void;
}

export async function startServer(options: string[] = []): Promise<Started> {
  const binary = process.env.PINTAILDB_NOTEBOOK_BIN ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../../../target/debug/pintaildb-notebook');
  const folder = mkdtempSync(join(tmpdir(), 'pintaildb-notebook-e2e-'));
  // the Untitled notebook: a folder of the tests' own, not the user's data folder
  const data = mkdtempSync(join(tmpdir(), 'pintaildb-notebook-e2e-data-'));
  // a home of the tests' own: the connections the tests make (persistent secrets, under ~/.pintaildb) stay out of
  // the user's
  const home = mkdtempSync(join(tmpdir(), 'pintaildb-notebook-e2e-home-'));
  const server = spawn(binary, ['--no-browser', '--port', '0', '--dir', folder, ...options], {
    stdio: ['ignore', 'pipe', 'pipe'],
    env: { ...process.env, PINTAILDB_NOTEBOOK_DATA: data, HOME: home },
  });
  let printed = '';
  const url = await new Promise<string>((ok, fail) => {
    const timer = setTimeout(() => fail(new Error(`the server printed no URL in 30 s:\n${printed}`)), 30_000);
    const read = (chunk: Buffer) => {
      printed += chunk.toString();
      const found = /http:\/\/127\.0\.0\.1:\d+\/\?token=[0-9a-f]+/.exec(printed);
      if (found) {
        clearTimeout(timer);
        ok(found[0]);
      }
    };
    server.stdout.on('data', read);
    server.stderr.on('data', read);
    server.on('error', (e) => fail(new Error(`cannot start ${binary}: ${e.message}`)));
    server.on('exit', (code) => fail(new Error(`the server stopped (${code}):\n${printed}`)));
  });
  const end = () => {
    server.kill();
    rmSync(folder, { recursive: true, force: true });
    rmSync(data, { recursive: true, force: true });
    rmSync(home, { recursive: true, force: true });
  };
  return { url, folder, data, process: server, end };
}

export default async function setup(): Promise<() => Promise<void>> {
  const { url, folder, data, end } = await startServer();
  process.env.NOTEBOOK_URL = url;
  process.env.NOTEBOOK_DIR = folder;
  process.env.NOTEBOOK_DATA = data;
  return async () => end();
}
