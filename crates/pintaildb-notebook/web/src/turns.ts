// The page's runs, plans and exports go to the notebook's connection one at a time, in the order they were asked
// for. The server would queue them too, but here a waiting cell knows it is waiting ("Queued"), and its Stop takes it
// out of the line without touching the query that is running.

let tail: Promise<unknown> = Promise.resolve();
let pending = 0;

/** Whether something of this page is running or waiting: a run asked for now has to wait. */
export function busy(): boolean {
  return pending > 0;
}

/** Runs `job` when everything asked for before it is done. */
export function inTurn<T>(job: () => Promise<T>): Promise<T> {
  pending += 1;
  const result = tail.then(job);
  tail = result.catch(() => undefined).finally(() => (pending -= 1));
  return result;
}
