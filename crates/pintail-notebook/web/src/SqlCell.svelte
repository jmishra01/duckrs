<script lang="ts">
  // A SQL cell: the editor, Run / Stop, and the result under it (a grid of rows, or the error). The notebook runs it
  // through `run()` too (Run all), and moves on after a run through `onran`.
  import type { Table } from 'apache-arrow';
  import Editor, { type RunMode } from './Editor.svelte';
  import ResultGrid from './ResultGrid.svelte';
  import { ApiError, cancel, explain, exportResult, nextPage, run as runSql, type ExportFormat, type SqlError } from './api';
  import type { ChartSpec } from './chart';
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

  // the result's tabs, and what the Chart and Plan tabs hold; they stay as they are over a run again
  let tab = $state<'table' | 'chart' | 'plan'>('table');
  // ties each tab to its panel
  const uid = Math.random().toString(36).slice(2, 10);
  const tabOrder = ['table', 'chart', 'plan'] as const;
  /** Arrow keys, Home and End move between the tabs, as the ARIA tabs pattern has it. */
  function tabKeys(e: KeyboardEvent) {
    const at = tabOrder.indexOf(tab);
    const next =
      e.key === 'ArrowRight' ? (at + 1) % 3 : e.key === 'ArrowLeft' ? (at + 2) % 3 : e.key === 'Home' ? 0 : e.key === 'End' ? 2 : -1;
    if (next < 0) return;
    e.preventDefault();
    tab = tabOrder[next];
    document.getElementById(`tab-${uid}-${tab}`)?.focus();
  }
  let chartSpec = $state<ChartSpec | null>(null);
  type PlanState = { kind: 'none' } | { kind: 'loading'; analyze: boolean } | { kind: 'text'; text: string; analyze: boolean; sql: string } | { kind: 'error'; message: string };
  let plan = $state<PlanState>({ kind: 'none' });
  let exporting = $state<ExportFormat | null>(null);
  let exportNote = $state<{ ok: boolean; text: string } | null>(null);
  let exportMenu = $state<HTMLDetailsElement>();
  // the Chart tab and FacetViz are loaded the first time a chart is shown
  const chartView = () => import('./ChartView.svelte');
  // the most rows "Load all rows" reads into the page for a chart
  const LOAD_ALL_LIMIT = 1_000_000;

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

  export function insert(text: string) {
    editor?.insert(text);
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
    exportNote = null;
    if (plan.kind === 'text' && plan.sql !== text) plan = { kind: 'none' };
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

  // the Export menu closes on a click elsewhere or Escape
  $effect(() => {
    const menu = exportMenu;
    if (!menu) return;
    const away = (e: Event) => {
      if (menu.open && !menu.contains(e.target as Node)) menu.open = false;
    };
    const key = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && menu.open) menu.open = false;
    };
    window.addEventListener('pointerdown', away);
    menu.addEventListener('keydown', key);
    return () => {
      window.removeEventListener('pointerdown', away);
      menu.removeEventListener('keydown', key);
    };
  });

  async function loadAll() {
    while (cell.kind === 'rows' && !cell.done && !cell.closed && cell.table.numRows < LOAD_ALL_LIMIT) {
      const before = cell.table.numRows;
      await more();
      if (cell.kind !== 'rows' || cell.table.numRows === before) break;
    }
  }

  // the plan and an export run on the notebook's connection, which closes the result being read
  function resultClosed() {
    if (cell.kind === 'rows' && !cell.done) cell = { ...cell, closed: true };
  }

  async function showPlan(analyze: boolean) {
    const sql = text;
    if (!sql.trim()) return;
    plan = { kind: 'loading', analyze };
    onrunning(true);
    try {
      const outcome = await explain(sql, analyze);
      resultClosed();
      plan = outcome.ok
        ? { kind: 'text', text: outcome.plan, analyze, sql }
        : { kind: 'error', message: `${outcome.error.kind} Error: ${outcome.error.message}` };
    } catch (e) {
      plan = { kind: 'error', message: (e as Error).message };
    } finally {
      onrunning(false);
    }
  }

  async function download(format: ExportFormat) {
    if (exportMenu) exportMenu.open = false;
    const sql = text;
    exporting = format;
    exportNote = null;
    onrunning(true);
    try {
      const name = (notebook ?? 'result').replace(/\.pnb$/, '').split('/').pop() ?? 'result';
      const outcome = await exportResult(sql, format, name);
      resultClosed();
      if (!outcome.ok) {
        exportNote = { ok: false, text: `${outcome.error.kind} Error: ${outcome.error.message}` };
        return;
      }
      const link = document.createElement('a');
      link.href = outcome.url;
      link.rel = 'noopener';
      link.download = '';
      document.body.append(link);
      link.click();
      link.remove();
      exportNote = { ok: true, text: `Exported ${format.toUpperCase()} · ${size(outcome.bytes)}` };
    } catch (e) {
      exportNote = { ok: false, text: (e as Error).message };
    } finally {
      exporting = null;
      onrunning(false);
    }
  }

  const size = (n: number) => (n < 1024 ? `${n} B` : n < 1048576 ? `${(n / 1024).toFixed(1)} KB` : `${(n / 1048576).toFixed(1)} MB`);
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
        <div class="tabs">
          <div role="tablist" aria-label="Result">
            {#each [['table', 'Table'], ['chart', 'Chart'], ['plan', 'Plan']] as [id, label] (id)}
              <button
                type="button"
                role="tab"
                id="tab-{uid}-{id}"
                aria-selected={tab === id}
                aria-controls="panel-{uid}"
                tabindex={tab === id ? 0 : -1}
                class:on={tab === id}
                onclick={() => (tab = id as typeof tab)}
                onkeydown={tabKeys}>{label}</button>
            {/each}
          </div>
          <span class="sp"></span>
          {#if exportNote}<span class="exported" class:bad={!exportNote.ok}>{exportNote.text}</span>{/if}
          <details class="export" bind:this={exportMenu}>
            <summary>{exporting ? `Exporting ${exporting.toUpperCase()}…` : 'Export'}</summary>
            <div class="menu">
              {#each [['csv', 'CSV'], ['parquet', 'Parquet'], ['json', 'JSON lines']] as [format, label] (format)}
                <button type="button" disabled={!!exporting} onclick={() => download(format as ExportFormat)}>{label}</button>
              {/each}
              <p>The whole result, run again with COPY.</p>
            </div>
          </details>
        </div>
        <div role="tabpanel" id="panel-{uid}" aria-labelledby="tab-{uid}-{tab}">
        {#if tab === 'table'}
          <ResultGrid table={cell.table} done={cell.done || cell.closed} loading={loadingMore} onmore={more} />
        {:else if tab === 'chart'}
          {#await chartView()}
            <p class="hint">Loading the chart…</p>
          {:then { default: ChartView }}
            <ChartView table={cell.table} done={cell.done || cell.closed} loading={loadingMore} spec={chartSpec} onspec={(s) => (chartSpec = s)} onloadall={loadAll} />
          {:catch e}
            <pre class="err">Can't load the chart: {(e as Error).message}</pre>
          {/await}
        {:else}
          <div class="plan">
            <div class="planbar">
              <button type="button" class="btn" onclick={() => showPlan(false)} disabled={plan.kind === 'loading'}>Explain</button>
              <button type="button" class="btn" onclick={() => showPlan(true)} disabled={plan.kind === 'loading'} title="EXPLAIN ANALYZE runs the last statement again">Explain analyze</button>
              <span class="hint">
                {#if plan.kind === 'loading'}{plan.analyze ? 'Running with timings…' : 'Planning…'}
                {:else if plan.kind === 'text'}{plan.analyze ? 'Run with timings (EXPLAIN ANALYZE)' : 'Plan (EXPLAIN)'} of the last statement
                {:else}The plan of the cell's last statement. Explain analyze runs it again and times each step.{/if}
              </span>
            </div>
            {#if plan.kind === 'text'}
              <!-- a long plan scrolls: it takes focus so the keyboard can scroll it -->
              <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
              <pre class="tree" tabindex="0" aria-label="Query plan">{plan.text}</pre>
            {:else if plan.kind === 'error'}
              <pre class="err">{plan.message}</pre>
            {/if}
          </div>
        {/if}
        </div>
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
  .tabs { display: flex; align-items: center; gap: 8px; margin: -2px 0 8px; font-size: 13px; }
  [role='tablist'] { display: flex; border: 1px solid var(--line); border-radius: 8px; padding: 2px; gap: 2px; }
  [role='tab'] { border: 0; background: none; color: var(--mute); font: 500 13px Inter, system-ui, sans-serif; padding: 3px 12px; border-radius: 6px; cursor: pointer; }
  [role='tab'].on { background: var(--active); color: var(--ink); }
  [role='tab']:focus-visible, summary:focus-visible, .menu button:focus-visible { outline: 2px solid var(--kw); outline-offset: 1px; }
  .sp { flex: 1; }
  .exported { color: var(--mute); }
  .exported.bad { color: var(--err); }
  .export { position: relative; }
  summary { list-style: none; cursor: pointer; border: 1px solid var(--line); border-radius: 6px; padding: 3px 10px; font: 500 13px Inter, system-ui, sans-serif; color: var(--ink); background: var(--bg); }
  summary::-webkit-details-marker { display: none; }
  summary::after { content: ' ▾'; color: var(--mute); }
  .menu { position: absolute; right: 0; top: calc(100% + 4px); z-index: 5; background: var(--bg); border: 1px solid var(--line); border-radius: 8px; padding: 4px; min-width: 190px; box-shadow: 0 6px 24px rgb(0 0 0 / 0.12); }
  .menu button { display: block; width: 100%; text-align: left; border: 0; background: none; color: var(--ink); font: 13px Inter, system-ui, sans-serif; padding: 6px 10px; border-radius: 6px; cursor: pointer; }
  .menu button:hover:not(:disabled) { background: var(--active); }
  .menu p { margin: 4px 10px 4px; font-size: 11.5px; color: var(--mute); }
  .planbar { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; margin-bottom: 8px; }
  .btn { font: 500 13px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 3px 10px; cursor: pointer; }
  .btn:hover:not(:disabled) { border-color: var(--ink); }
  .hint { color: var(--mute); font-size: 12.5px; }
  .tree:focus-visible { outline: 2px solid var(--kw); outline-offset: 1px; }
  .tree { margin: 0; font: 12px/1.35 var(--mono); background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 10px 12px; overflow: auto; max-height: 520px; }
  .err { margin: 0; background: var(--errbg); color: var(--err); border-radius: 8px; padding: 10px 12px; font: 13px/1.5 var(--mono); white-space: pre-wrap; overflow-wrap: anywhere; }
</style>
