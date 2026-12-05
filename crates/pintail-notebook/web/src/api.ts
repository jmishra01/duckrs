// The notebook server's API. The token comes once in the URL the terminal prints (`?token=`); it is kept in
// sessionStorage, taken out of the address bar, and sent as a bearer token on every request.

import { tableFromIPC, type Table } from 'apache-arrow';

const KEY = 'pintail-notebook-token';

function takeToken(): string | null {
  const url = new URL(window.location.href);
  const fromUrl = url.searchParams.get('token');
  if (fromUrl) {
    try {
      sessionStorage.setItem(KEY, fromUrl);
    } catch {
      // storage refused: the token still works for this page load
    }
    url.searchParams.delete('token');
    window.history.replaceState(null, '', url.pathname + url.search + url.hash);
    return fromUrl;
  }
  try {
    return sessionStorage.getItem(KEY);
  } catch {
    return null;
  }
}

const token = takeToken();

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

async function send(path: string, init: RequestInit = {}): Promise<Response> {
  if (!token) throw new ApiError(401, 'Open the link printed in the terminal; it carries the token.');
  let response: Response;
  try {
    response = await fetch(`/api${path}`, {
      ...init,
      headers: { ...init.headers, Authorization: `Bearer ${token}` },
    });
  } catch {
    throw new ApiError(0, 'The notebook server is not answering. Is `pintail notebook` still running?');
  }
  return response;
}

async function failure(response: Response): Promise<ApiError> {
  const body = await response.json().catch(() => ({}));
  return new ApiError(response.status, body.error ?? response.statusText);
}

export interface Info {
  database: string;
  read_only: boolean;
  version: string;
  /** the folder the notebooks are listed from and saved to */
  notebook_dir: string;
  /** the notebook given on the command line, to show first */
  notebook: string | null;
}

export async function info(): Promise<Info> {
  const response = await send('/info');
  if (!response.ok) throw await failure(response);
  return response.json();
}

/** An error of the SQL, with its place in the cell when the engine gave one. */
export interface SqlError {
  error: string;
  kind: string;
  message: string;
  line?: number;
  column?: number;
  /** UTF-16 offset in the cell's text */
  position?: number;
  length?: number;
}

/** Some rows of a result. */
export interface Page {
  id: number;
  table: Table;
  done: boolean;
  elapsedMs: number;
}

export type Outcome = { ok: true; page: Page } | { ok: false; error: SqlError };

async function outcome(response: Response): Promise<Outcome> {
  if (response.headers.get('x-sql-error') === 'true') {
    return { ok: false, error: (await response.json()) as SqlError };
  }
  if (!response.ok) throw await failure(response);
  const table = tableFromIPC(new Uint8Array(await response.arrayBuffer()));
  return {
    ok: true,
    page: {
      id: Number(response.headers.get('x-result-id')),
      table,
      done: response.headers.get('x-done') === 'true',
      elapsedMs: Number(response.headers.get('x-elapsed-ms') ?? 0),
    },
  };
}

/** Runs a cell's SQL; answers with its first `rows` rows or its error. */
export async function run(sql: string, rows = 2000): Promise<Outcome> {
  const response = await send('/run', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ sql, rows }),
  });
  return outcome(response);
}

/** The next `rows` rows of an open result. A result that another run closed is an ApiError with status 410. */
export async function nextPage(id: number, rows = 5000): Promise<Outcome> {
  return outcome(await send(`/results/${id}?rows=${rows}`));
}

export async function closeResult(id: number): Promise<void> {
  await send(`/results/${id}`, { method: 'DELETE' }).catch(() => undefined);
}

export async function cancel(): Promise<void> {
  await send('/cancel', { method: 'POST' }).catch(() => undefined);
}

export type CellKind = 'sql' | 'markdown';

export interface NotebookCell {
  id: string;
  kind: CellKind;
  source: string;
}

export interface NotebookFile {
  format: 'pintail-notebook/1';
  database?: string | null;
  cells: NotebookCell[];
}

export interface Listed {
  path: string;
  modified: number;
  size: number;
}

export async function listNotebooks(): Promise<Listed[]> {
  const response = await send('/notebooks');
  if (!response.ok) throw await failure(response);
  return (await response.json()).notebooks;
}

const notebookUrl = (path: string) => `/notebooks/${path.split('/').map(encodeURIComponent).join('/')}`;

/** A notebook and its version; null when there is no such file yet. */
export async function readNotebook(path: string): Promise<{ notebook: NotebookFile; version: string } | null> {
  const response = await send(notebookUrl(path));
  if (response.status === 404) return null;
  if (!response.ok) throw await failure(response);
  return response.json();
}

/** Thrown by saveNotebook when the file changed since `base` was read. */
export class Conflict extends Error {
  constructor(readonly version: string | null) {
    super('The notebook file changed since it was opened.');
  }
}

/** Saves a notebook if its file is still at `base` (null: if there is no file yet); answers with the new version. */
export async function saveNotebook(path: string, notebook: NotebookFile, base: string | null): Promise<string> {
  const response = await send(notebookUrl(path), {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ notebook, base_version: base }),
  });
  if (response.status === 409) throw new Conflict((await response.json()).version ?? null);
  if (!response.ok) throw await failure(response);
  return (await response.json()).version;
}

export interface SchemaColumn {
  name: string;
  type: string;
}

export interface SchemaTable {
  database: string;
  schema: string;
  name: string;
  view: boolean;
  columns: SchemaColumn[];
}

export interface Schema {
  tables: SchemaTable[];
  functions: string[];
}

/** The tables and views every connection sees, with their columns, and the function names. */
export async function schema(): Promise<Schema> {
  const response = await send('/schema');
  if (!response.ok) throw await failure(response);
  return response.json();
}

export type PlanOutcome = { ok: true; plan: string } | { ok: false; error: SqlError };

async function sqlJson<T>(response: Response): Promise<{ ok: true; body: T } | { ok: false; error: SqlError }> {
  if (response.headers.get('x-sql-error') === 'true') return { ok: false, error: (await response.json()) as SqlError };
  if (!response.ok) throw await failure(response);
  return { ok: true, body: (await response.json()) as T };
}

/** The plan of a cell's last statement; `analyze` runs it and times each operator. */
export async function explain(sql: string, analyze: boolean): Promise<PlanOutcome> {
  const answer = await sqlJson<{ plan: string }>(
    await send('/explain', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ sql, analyze }),
    }),
  );
  return answer.ok ? { ok: true, plan: answer.body.plan } : answer;
}

export type ExportFormat = 'csv' | 'parquet' | 'json';

export type ExportOutcome = { ok: true; url: string; bytes: number } | { ok: false; error: SqlError };

/** Writes the whole result of a cell's last statement to a file; answers with a link good for one download. */
export async function exportResult(sql: string, format: ExportFormat, name: string): Promise<ExportOutcome> {
  const answer = await sqlJson<{ url: string; bytes: number }>(
    await send('/export', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ sql, format, name }),
    }),
  );
  return answer.ok ? { ok: true, ...answer.body } : answer;
}
