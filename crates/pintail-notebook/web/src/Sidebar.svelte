<script lang="ts">
  // The notebooks in the folder, the tables and their columns, and the queries run in this browser.
  import type { Listed } from './api';
  import type { Ran } from './history';
  import SchemaTree from './SchemaTree.svelte';

  interface Props {
    dir: string;
    notebooks: Listed[];
    current: string | null;
    history: Ran[];
    onopen: (path: string) => void;
    onnew: () => void;
    oninsert: (sql: string) => void;
    /** a table or column name, for the cell being edited */
    onname: (text: string) => void;
  }
  let { dir, notebooks, current, history, onopen, onnew, oninsert, onname }: Props = $props();

  let filter = $state('');
  const shown = $derived(
    filter.trim() ? history.filter((r) => r.sql.toLowerCase().includes(filter.trim().toLowerCase())) : history,
  );
  const when = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
  const oneLine = (sql: string) => sql.replace(/\s+/g, ' ').trim();
</script>

<aside class="side">
  <div class="head">
    <h2>Notebooks</h2>
    <button class="small" type="button" onclick={onnew}>New</button>
  </div>
  <p class="dir" title={dir}>{dir}</p>
  <ul class="list">
    {#each notebooks as n (n.path)}
      <li>
        <button type="button" class:active={n.path === current} onclick={() => onopen(n.path)} title={n.path}>{n.path}</button>
      </li>
    {:else}
      <li class="empty">No notebooks here yet.</li>
    {/each}
  </ul>

  <SchemaTree oninsert={onname} onquery={oninsert} />

  <div class="head"><h2>History</h2></div>
  <input type="search" placeholder="Filter queries" aria-label="Filter history" bind:value={filter} id="history-filter" />
  <ul class="list hist">
    {#each shown.slice(0, 100) as r (r.at + r.sql)}
      <li>
        <button type="button" onclick={() => oninsert(r.sql)} title="Add as a new cell:&#10;{r.sql}">
          <span class="q" class:bad={!r.ok}>{oneLine(r.sql)}</span>
          <span class="when">{when.format(r.at)}{r.ok && r.rows !== undefined ? ` · ${r.rows} ${r.rows === 1 ? 'row' : 'rows'}` : r.ok ? '' : ' · error'}</span>
        </button>
      </li>
    {:else}
      <li class="empty">{filter ? 'No query matches.' : 'Queries you run show here.'}</li>
    {/each}
  </ul>
</aside>

<style>
  .side { border-right: 1px solid var(--line); background: var(--panel); padding: 14px 12px; overflow-y: auto; font-size: 14px; }
  .head { display: flex; align-items: center; justify-content: space-between; margin: 4px 0 6px; }
  h2 { font: 600 13px Inter, system-ui, sans-serif; color: var(--mute); margin: 0; }
  .dir { font: 11.5px var(--mono); color: var(--mute); margin: 0 0 8px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; direction: rtl; text-align: left; }
  .list { list-style: none; margin: 0 0 18px; padding: 0; }
  .list button { width: 100%; text-align: left; border: 0; background: none; color: var(--ink); font: inherit; padding: 6px 8px; border-radius: 6px; cursor: pointer; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; display: block; }
  .list button:hover { background: var(--active); }
  .list button:focus-visible { outline: 2px solid var(--kw); }
  .list button.active { background: var(--mint); color: #0b0c0c; }
  .empty { color: var(--mute); font-size: 13px; padding: 4px 8px; }
  .hist .q { display: block; font: 12.5px var(--mono); overflow: hidden; text-overflow: ellipsis; }
  .hist .q.bad { color: var(--err); }
  .hist .when { display: block; font-size: 11.5px; color: var(--mute); }
  input { width: 100%; font: 16px Inter, system-ui, sans-serif; padding: 6px 10px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); color: var(--ink); margin-bottom: 8px; }
  .small { font: 500 13px Inter, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 3px 10px; cursor: pointer; }
  .small:hover { border-color: var(--ink); }
</style>
