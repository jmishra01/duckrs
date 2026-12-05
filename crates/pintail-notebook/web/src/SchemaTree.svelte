<script lang="ts">
  // The tables and views, each with its columns. The filter finds tables and columns by name; a click puts the name
  // in the cell being edited, and "Query" adds a cell that selects from the table.
  import type { SchemaTable } from './api';
  import { catalog, refreshCatalog } from './catalog.svelte';
  import { mainDatabase } from './completion';

  interface Props {
    oninsert: (text: string) => void;
    onquery: (sql: string) => void;
  }
  let { oninsert, onquery }: Props = $props();

  let filter = $state('');
  let open = $state<Record<string, boolean>>({});

  const key = (t: SchemaTable) => `${t.database}.${t.schema}.${t.name}`;
  const ident = (name: string) => (/^[a-z_][a-z0-9_]*$/.test(name) ? name : `"${name.replaceAll('"', '""')}"`);
  const main = $derived(mainDatabase(catalog.schema.tables));
  function qualified(t: SchemaTable): string {
    if (t.database === main || t.database === 'temp') return t.schema === 'main' ? ident(t.name) : `${ident(t.schema)}.${ident(t.name)}`;
    return `${ident(t.database)}.${ident(t.schema)}.${ident(t.name)}`;
  }

  // a table shows when its name matches, with all its columns, or when columns match, with just those, opened
  const shown = $derived.by(() => {
    const q = filter.trim().toLowerCase();
    return catalog.schema.tables
      .map((t) => {
        if (!q || t.name.toLowerCase().includes(q)) return { table: t, columns: t.columns, found: false };
        const columns = t.columns.filter((c) => c.name.toLowerCase().includes(q));
        return columns.length ? { table: t, columns, found: true } : null;
      })
      .filter((x) => x !== null);
  });
  const total = $derived(catalog.schema.tables.length);
</script>

<div class="head">
  <h2>Tables</h2>
  <button class="small" type="button" onclick={() => refreshCatalog()} disabled={catalog.loading} title="Read the catalog again">
    {catalog.loading ? '…' : 'Refresh'}
  </button>
</div>
{#if total > 0}
  <input type="search" placeholder="Find a table or column" aria-label="Find a table or column" bind:value={filter} id="schema-filter" />
{/if}
<ul class="tree" aria-label="Tables and columns">
  {#each shown as { table, columns, found } (key(table))}
    {@const id = key(table)}
    {@const expanded = found || !!open[id]}
    <li>
      <div class="row">
        <button class="chev" type="button" onclick={() => (open[id] = !open[id])} aria-label="Columns of {table.name}" aria-expanded={expanded} aria-controls="columns-{id}" disabled={found}>
          {expanded ? '▾' : '▸'}
        </button>
        <button class="name" type="button" onclick={() => oninsert(qualified(table))} title="Insert {qualified(table)}">
          <span class="kind" title={table.view ? 'view' : 'table'}>{table.view ? 'V' : 'T'}</span>
          {table.name}
          {#if table.database !== main || table.schema !== 'main'}<span class="where">{table.database === main ? table.schema : `${table.database}.${table.schema}`}</span>{/if}
        </button>
        <button class="query" type="button" onclick={() => onquery(`SELECT *\nFROM ${qualified(table)}\nLIMIT 100;`)} aria-label="Add a cell that selects from {table.name}" title="Add a cell that selects from {table.name}">Query</button>
      </div>
      {#if expanded}
        <ul id="columns-{id}" aria-label="Columns of {table.name}">
          {#each columns as c (c.name)}
            <li>
              <button class="col" type="button" onclick={() => oninsert(ident(c.name))} title="Insert {c.name}">
                <span>{c.name}</span><span class="type">{c.type.toLowerCase()}</span>
              </button>
            </li>
          {/each}
        </ul>
      {/if}
    </li>
  {:else}
    <li class="empty">
      {#if catalog.error}Can't read the catalog: {catalog.error}{:else if filter}No table or column matches.{:else}No tables yet.{/if}
    </li>
  {/each}
</ul>

<style>
  .head { display: flex; align-items: center; justify-content: space-between; margin: 4px 0 6px; }
  h2 { font: 600 13px Inter, system-ui, sans-serif; color: var(--mute); margin: 0; }
  .small { font: 500 13px Inter, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 3px 10px; cursor: pointer; }
  .small:hover { border-color: var(--ink); }
  input { width: 100%; font: 16px Inter, system-ui, sans-serif; padding: 6px 10px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); color: var(--ink); margin-bottom: 8px; }
  .tree, .tree ul { list-style: none; margin: 0; padding: 0; }
  .tree { margin-bottom: 18px; max-height: 45vh; overflow-y: auto; }
  .tree ul { padding-left: 22px; }
  .row { display: flex; align-items: center; }
  button { border: 0; background: none; color: var(--ink); font: inherit; cursor: pointer; border-radius: 6px; }
  button:hover:not(:disabled) { background: var(--active); }
  button:focus-visible { outline: 2px solid var(--kw); }
  .chev { width: 22px; height: 28px; color: var(--mute); flex: none; padding: 0; }
  .chev:disabled { cursor: default; }
  .name { flex: 1; min-width: 0; text-align: left; padding: 5px 6px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .kind { display: inline-grid; place-items: center; width: 16px; height: 16px; border-radius: 4px; font: 600 10px var(--mono); background: var(--active); color: var(--mute); margin-right: 4px; }
  .where { color: var(--mute); font-size: 12px; margin-left: 4px; }
  .query { font-size: 12px; color: var(--mute); padding: 4px 6px; opacity: 0; }
  .row:hover .query, .query:focus-visible { opacity: 1; }
  .col { width: 100%; display: flex; justify-content: space-between; gap: 8px; padding: 3px 6px; font: 12.5px var(--mono); text-align: left; }
  .col span:first-child { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .type { color: var(--type); flex: none; font-size: 11.5px; }
  .empty { color: var(--mute); font-size: 13px; padding: 4px 8px; }
  @media (hover: none) { .query { opacity: 1; } }
</style>
