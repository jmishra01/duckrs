// The catalog the page knows: read from the server at start and again after a cell runs, for the schema tree and
// the editors' completions.

import { schema as fetchSchema, type Schema } from './api';

export const catalog = $state<{ schema: Schema; loading: boolean; error: string | null }>({
  schema: { tables: [], functions: [] },
  loading: false,
  error: null,
});

let pending: Promise<void> | null = null;
let again = false;

/**
 * Reads the catalog again. A call while a read is under way gets one more read after it, as that read may have
 * started before what the call follows (a run that made a table); calls meanwhile share that one.
 */
export function refreshCatalog(): Promise<void> {
  if (pending) {
    again = true;
    return pending;
  }
  catalog.loading = true;
  pending = (async () => {
    do {
      again = false;
      try {
        catalog.schema = await fetchSchema();
        catalog.error = null;
      } catch (e: unknown) {
        catalog.error = e instanceof Error ? e.message : String(e);
      }
    } while (again);
  })().finally(() => {
    catalog.loading = false;
    pending = null;
  });
  return pending;
}
