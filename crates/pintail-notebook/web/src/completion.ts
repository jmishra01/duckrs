// The catalog as the namespace @codemirror/lang-sql completes from: the tables of the database most of them are in,
// by schema (the `main` schema's also unqualified), and every database's by database and schema.

import type { Completion } from '@codemirror/autocomplete';
import type { SQLNamespace } from '@codemirror/lang-sql';
import type { SchemaTable } from './api';

function columns(table: SchemaTable): Completion[] {
  return table.columns.map((c) => ({ label: c.name, type: 'property', detail: c.type.toLowerCase() }));
}

function tableCompletion(table: SchemaTable): Completion {
  return { label: table.name, type: table.view ? 'variable' : 'type', detail: table.view ? 'view' : 'table' };
}

/** The database most tables are in, which unqualified names most likely mean. */
export function mainDatabase(tables: SchemaTable[]): string | undefined {
  const counts = new Map<string, number>();
  for (const t of tables) if (t.database !== 'temp' && t.database !== 'system') counts.set(t.database, (counts.get(t.database) ?? 0) + 1);
  return [...counts].sort((a, b) => b[1] - a[1])[0]?.[0];
}

export function completionNamespace(tables: SchemaTable[]): { namespace: SQLNamespace; defaultSchema?: string } {
  const main = mainDatabase(tables);
  const namespace: Record<string, Record<string, SQLNamespace>> = {};
  const byDatabase: Record<string, Record<string, Record<string, SQLNamespace>>> = {};
  for (const t of tables) {
    const entry = { self: tableCompletion(t), children: columns(t) };
    if (t.database === main || t.database === 'temp') (namespace[t.schema] ??= {})[t.name] = entry;
    ((byDatabase[t.database] ??= {})[t.schema] ??= {})[t.name] = entry;
  }
  const all: Record<string, SQLNamespace> = { ...namespace };
  for (const [database, schemas] of Object.entries(byDatabase)) {
    if (!(database in all)) all[database] = { self: { label: database, type: 'namespace', detail: 'database' }, children: schemas };
  }
  return { namespace: all, defaultSchema: namespace.main ? 'main' : undefined };
}

/** The most column names offered without a table to qualify them. */
const MAX_LOOSE_COLUMNS = 5000;

/**
 * Names to offer at any word, beside lang-sql's own: functions, the main database's tables, and every column by its
 * name, so a column completes before the query names its table. (lang-sql's schema completion also offers nothing
 * at a word its dialect calls a type, like `line` or `date`, the start of many table names.)
 */
export function looseCompletions(tables: SchemaTable[], functions: string[]): Completion[] {
  const main = mainDatabase(tables);
  const out: Completion[] = [];
  const seen = new Map<string, Completion>();
  for (const t of tables) {
    if (t.database !== main && t.database !== 'temp') continue;
    if (t.schema === 'main') out.push(tableCompletion(t));
    for (const c of t.columns) {
      const known = seen.get(c.name);
      if (known) {
        // a name in several tables: the type says which only when they agree
        if (known.detail !== c.type.toLowerCase()) known.detail = '';
        known.info = `${known.info}, ${t.name}`;
      } else if (seen.size < MAX_LOOSE_COLUMNS) {
        const completion: Completion = { label: c.name, type: 'property', detail: c.type.toLowerCase(), info: t.name, boost: -2 };
        seen.set(c.name, completion);
      }
    }
  }
  out.push(...seen.values());
  for (const name of functions) out.push({ label: name, type: 'function', boost: -1 });
  return out;
}
