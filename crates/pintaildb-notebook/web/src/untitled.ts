// The cells of the Untitled notebook (not saved to a file yet). The server keeps them in the user's data folder, so
// every notebook this user runs, on any port, finds them; a server without a data folder leaves them to this
// browser. A change is sent a moment after it is made; one that can't be sent (the server stopped) waits in this
// browser, and the newer of the two is taken when the page starts.

import { getUntitled, putUntitled, type NotebookCell, type Untitled } from './api.svelte';
import { store } from './notebook';

const KEY = 'pintaildb-notebook-scratch';

let server = false;
// what is still to be sent (undefined: nothing)
let pending: Untitled | null | undefined;
let timer: ReturnType<typeof setTimeout> | undefined;

/** What this browser kept: `{cells, at}`, or the cells alone as earlier versions kept them. */
function local(): Untitled | null {
  const kept = store.get<unknown>(KEY, null);
  if (Array.isArray(kept)) return { cells: kept as NotebookCell[], at: 0 };
  if (kept && typeof kept === 'object' && Array.isArray((kept as Untitled).cells)) return kept as Untitled;
  return null;
}

/** The Untitled notebook as last kept, from the server or this browser, whichever is newer. */
export async function loadUntitled(keptByServer: boolean): Promise<Untitled | null> {
  server = keptByServer;
  const mine = local();
  if (!server) return mine;
  try {
    const kept = await getUntitled();
    if (mine && (!kept || mine.at > kept.at)) {
      await putUntitled(mine);
      store.remove(KEY);
      return mine;
    }
    store.remove(KEY);
    return kept;
  } catch {
    server = false;
    return mine;
  }
}

/** Keeps the cells (null: forget them, they were saved to a file). False when they can't be kept anywhere: no server
 * keeps them and this browser's storage is full. */
export function keepUntitled(cells: NotebookCell[] | null): boolean {
  const untitled = cells && { cells, at: Date.now() };
  if (!server) {
    if (untitled) return store.set(KEY, untitled);
    store.remove(KEY);
    return true;
  }
  pending = untitled;
  clearTimeout(timer);
  timer = setTimeout(send, untitled ? 500 : 0);
  return true;
}

/** Sends what still waits to be sent, now. */
export async function flushUntitled(): Promise<void> {
  clearTimeout(timer);
  await send();
}

async function send() {
  if (pending === undefined) return;
  const untitled = pending;
  pending = undefined;
  try {
    await putUntitled(untitled);
    store.remove(KEY);
  } catch {
    // kept here until the server takes it: the next change sends it, or the next start
    if (untitled) store.set(KEY, untitled);
  }
}

/** The page is closing: what wasn't sent yet waits in this browser for the next start. */
export function untitledOnLeave() {
  if (pending) store.set(KEY, pending);
}
