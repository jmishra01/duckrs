// The notebook in the page: its cells, and small helpers around them.

import type { CellKind, NotebookCell, NotebookFile } from './api';

export function newId(): string {
  const bytes = new Uint8Array(6);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(36).padStart(2, '0')).join('').slice(0, 10);
}

export function newCell(kind: CellKind = 'sql', source = ''): NotebookCell {
  return { id: newId(), kind, source };
}

export function toFile(cells: NotebookCell[]): NotebookFile {
  return { format: 'pintail-notebook/1', cells: cells.map(({ id, kind, source }) => ({ id, kind, source })) };
}

/** A path the server takes: ends in .pnb, no leading slash, no `..`. */
export function cleanPath(name: string): string | null {
  let path = name.trim().replace(/\\/g, '/').replace(/^\/+/, '');
  if (!path) return null;
  if (!path.endsWith('.pnb')) path += '.pnb';
  if (path.split('/').some((part) => !part || part === '..' || part.startsWith('.'))) return null;
  return path;
}

/** Storage that may be missing or refuse: read and write never throw. */
export const store = {
  get<T>(key: string, fallback: T): T {
    try {
      const raw = localStorage.getItem(key);
      return raw === null ? fallback : (JSON.parse(raw) as T);
    } catch {
      return fallback;
    }
  },
  set(key: string, value: unknown) {
    try {
      localStorage.setItem(key, JSON.stringify(value));
    } catch {
      // full or refused: the value lives as long as the page
    }
  },
};
