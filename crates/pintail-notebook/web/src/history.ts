// The queries run in this browser, newest first, kept in localStorage.

import { store } from './notebook';

export interface Ran {
  sql: string;
  /** ms since 1970 */
  at: number;
  ok: boolean;
  /** rows read so far, when it gave rows */
  rows?: number;
  ms: number;
  notebook: string | null;
}

const KEY = 'pintail-notebook-history';
const MAX = 200;

let listeners: Array<(list: Ran[]) => void> = [];

export function history(): Ran[] {
  return store.get<Ran[]>(KEY, []);
}

export function remember(ran: Ran) {
  const list = history().filter((r) => r.sql !== ran.sql);
  list.unshift(ran);
  list.length = Math.min(list.length, MAX);
  store.set(KEY, list);
  for (const listener of listeners) listener(list);
}

export function onHistory(listener: (list: Ran[]) => void): () => void {
  listeners.push(listener);
  return () => (listeners = listeners.filter((l) => l !== listener));
}
