<script lang="ts">
  // A SQL cell: the editor, Run / Stop, and the result under it (a grid of rows, or the error). The notebook runs it
  // through `run()` too (Run all), and moves on after a run through `onran`.
  import type { Table } from 'apache-arrow';
  import Editor, { type RunMode } from './Editor.svelte';
  import ResultGrid from './ResultGrid.svelte';
  import { ApiError, cancel, nextPage, run as runSql, type SqlError } from './api';
  import { remember } from './history';

  interface Props {
    source: string;
    notebook: string | null;
    autofocus?: boolean;
    /** the run number the notebook gives each run, as [n] */
    nextCount: () => number;
    onchange: (source: string) => void;
    /** after a run from the keyboard: what to do next */
    onran: (mode: RunMode) => void;
    onfocus: () => void;
    onrunning: (running: boolean) => void;
  }
  let { source, notebook, autofocus = false, nextCount, onchange, onran, onfocus, onrunning }: Props = $props();

  type CellState =
    | { kind: 'idle' }
    | { kind: 'running'; started: number }
    | { kind: 'rows'; id: number; table: Table; done: boolean; elapsedMs: number; closed: boolean }
    | { kind: 'error'; error: SqlError; elapsedMs: number }
    | { kind: 'cancelled'; elapsedMs: number }
    | { kind: 'failed'; message: string };

  let cell = $state<CellState>({ kind: 'idle' });
  let loadingMore = $state(false);
  let now = $state(Date.now());
  // svelte-ignore state_referenced_locally
  let text = $state(source);
  let count = $state<number | null>(null);
  let editor: Editor;
  // later pages grow, so scrolling far into millions of rows takes tens of requests, not thousands
  let pageRows = 5000;

  const mark = $derived(
    cell.kind === 'error' && cell.error.position !== undefined
      ? { from: cell.error.position, to: cell.error.position + (cell.error.length ?? 1) }
      : null,
  );

  $effect(() => {
    if (cell.kind !== 'running') return;
    const timer = setInterval(() => (now = Date.now()), 100);
    return () => clearInterval(timer);
  });

  export function focus(at: 'start' | 'end' = 'end') {
    editor?.focus(at);
  }

  /** Runs the cell; true when it gave a result, false on an error or a stop. */
  export async function run(): Promise<boolean> {
    if (cell.kind === 'running') return false;
    if (!text.trim()) {
      cell = { kind: 'idle' };
      return true;
    }
    const started = Date.now();
    now = started;
    cell = { kind: 'running', started };
    count = nextCount();
    pageRows = 5000;
    onrunning(true);
    const sql = text;
    try {
      const outcome = await runSql(sql);
      if (outcome.ok) {
        const p = outcome.page;
        cell = { kind: 'rows', id: p.id, table: p.table, done: p.done, elapsedMs: p.elapsedMs, closed: false };
        remember({ sql, at: Date.now(), ok: true, rows: p.table.numRows, ms: p.elapsedMs, notebook });
        return true;
      }
      const elapsedMs = Date.now() - started;
      cell = outcome.error.kind === 'INTERRUPT' ? { kind: 'cancelled', elapsedMs } : { kind: 'error', error: outcome.error, elapsedMs };
      remember({ sql, at: Date.now(), ok: false, ms: elapsedMs, notebook });
      return false;
    } catch (e) {
      cell = { kind: 'failed', message: (e as Error).message };
      return false;
    } finally {
      onrunning(false);
    }
  }

  async function runFromKeys(mode: RunMode) {
    const running = run();
    // move on at once, as Jupyter does; the result lands in this cell when it comes
    onran(mode);
    await running;
  }

  async function more() {
    if (cell.kind !== 'rows' || cell.done || cell.closed || loadingMore) return;
    const current = cell;
    loadingMore = true;
    try {
      const outcome = await nextPage(current.id, pageRows);
      pageRows = Math.min(pageRows * 2, 100000);
      if (cell !== current) return;
      if (outcome.ok) {
        cell = { ...current, table: current.table.concat(outcome.page.table), done: outcome.page.done };
      } else {
        cell = { kind: 'error', error: outcome.error, elapsedMs: current.elapsedMs };
      }
    } catch (e) {
      if (cell !== current) return;
      if (e instanceof ApiError && e.status === 410) cell = { ...current, closed: true };
      else cell = { kind: 'failed', message: (e as Error).message };
    } finally {
      loadingMore = false;
    }
  }

  const fmt = new Intl.NumberFormat();
  const ms = (n: number) => (n < 1000 ? `${n} ms` : `${(n / 1000).toFixed(n < 10000 ? 2 : 1)} s`);
</script>

<div class="sql">
  <div class="chead">
    {#if cell.kind === 'running'}
      <button class="run stop" type="button" onclick={cancel} aria-label="Stop the query" title="Stop">■</button>
    {:else}
      <button class="run" type="button" onclick={() => run()} aria-label="Run cell" title="Run (Shift+Enter)">▶</button>
    {/if}
    <span class="tag">SQL</span>
    <span class="count">[{count ?? ' '}]</span>
  </div>

  <Editor bind:this={editor} value={source} onchange={(v) => ((text = v), onchange(v))} onrun={runFromKeys} {onfocus} {mark} {autofocus} />

  {#if cell.kind !== 'idle'}
    <div class="result">
      <div class="meta" aria-live="polite">
        {#if cell.kind === 'running'}
          <span class="spin"></span> Running · {ms(now - cell.started)}
        {:else if cell.kind === 'rows'}
          {#if cell.table.numCols === 0}
            Done · {ms(cell.elapsedMs)}
          {:else}
            {fmt.format(cell.table.numRows)}{cell.done ? '' : '+'} {cell.table.numRows === 1 && cell.done ? 'row' : 'rows'}
            · {cell.table.numCols} {cell.table.numCols === 1 ? 'column' : 'columns'} · {ms(cell.elapsedMs)}
            {#if loadingMore}<span>· loading more…</span>{/if}
            {#if cell.closed}<span>· closed when another cell ran; run again for the rest</span>{/if}
          {/if}
        {:else if cell.kind === 'error'}
          {#if cell.error.line}Error at line {cell.error.line}, column {cell.error.column}{:else}Error{/if}
          · {ms(cell.elapsedMs)}
        {:else if cell.kind === 'cancelled'}
          Stopped after {ms(cell.elapsedMs)}
        {/if}
      </div>
      {#if cell.kind === 'rows' && cell.table.numCols > 0}
        <ResultGrid table={cell.table} done={cell.done || cell.closed} loading={loadingMore} onmore={more} />
      {:else if cell.kind === 'error'}
        <pre class="err"><b>{cell.error.kind} Error</b>: {cell.error.message}</pre>
      {:else if cell.kind === 'failed'}
        <pre class="err">{cell.message}</pre>
      {/if}
    </div>
  {/if}
</div>

<style>
  .chead { display: flex; align-items: center; gap: 8px; padding: 6px 10px; border-bottom: 1px solid var(--line); font-size: 13px; color: var(--mute); }
  .run { width: 32px; height: 32px; border-radius: 50%; border: 0; background: var(--mint); color: #0b0c0c; cursor: pointer; font-size: 12px; display: grid; place-items: center; flex: none; }
  .run.stop { background: var(--ink); color: var(--bg); }
  .run:focus-visible { outline: 2px solid var(--kw); outline-offset: 2px; }
  .tag { border: 1px solid var(--line); border-radius: 6px; padding: 0 7px; }
  .count { font-variant-numeric: tabular-nums; min-width: 3ch; }
  .result { border-top: 1px solid var(--line); padding: 8px 10px 10px; }
  .meta { font-size: 13px; color: var(--mute); padding: 0 2px 8px; display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .spin { width: 12px; height: 12px; border: 2px solid var(--line); border-top-color: var(--ink); border-radius: 50%; animation: spin 0.8s linear infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }
  @media (prefers-reduced-motion: reduce) { .spin { animation: none; } }
  .err { margin: 0; background: var(--errbg); color: var(--err); border-radius: 8px; padding: 10px 12px; font: 13px/1.5 var(--mono); white-space: pre-wrap; overflow-wrap: anywhere; }
</style>
