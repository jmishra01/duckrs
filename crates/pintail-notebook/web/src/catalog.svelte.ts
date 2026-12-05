// The catalog the page knows: read from the server at start and again after a cell runs, for the schema tree and
// the editors' completions.

import { schema as fetchSchema, type Schema } from './api';

export const catalog = $state<{ schema: Schema; loading: boolean; error: string | null }>({
  schema: { tables: [], functions: [] },
  loading: false,
  error: null,
});

let pending: Promise<void> | null = null;

/** Reads the catalog again; calls made while one read is under way share it. */
export function refreshCatalog(): Promise<void> {
  if (pending) return pending;
  catalog.loading = true;
  pending = fetchSchema()
    .then((schema) => {
      catalog.schema = schema;
      catalog.error = null;
    })
    .catch((e: unknown) => {
      catalog.error = e instanceof Error ? e.message : String(e);
    })
    .finally(() => {
      catalog.loading = false;
      pending = null;
    });
  return pending;
}
