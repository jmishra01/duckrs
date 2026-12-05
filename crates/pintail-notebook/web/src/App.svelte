<script lang="ts">
  import { info, type Info } from './api';
  import Cell from './Cell.svelte';

  let conn: { kind: 'loading' } | { kind: 'ready'; info: Info } | { kind: 'error'; message: string } =
    $state({ kind: 'loading' });

  info()
    .then((i) => (conn = { kind: 'ready', info: i }))
    .catch((e: Error) => (conn = { kind: 'error', message: e.message }));

  const fileName = (path: string) => path.split(/[\\/]/).pop() ?? path;

  // the cell's text is kept in this browser until notebooks are saved to files (Phase 2)
  const DRAFT = 'pintail-notebook-draft';
  const sample = 'SELECT range AS n, n * n AS square, n::VARCHAR AS text\nFROM range(1000000);';
  function loadDraft(): string {
    try {
      return localStorage.getItem(DRAFT) ?? sample;
    } catch {
      return sample;
    }
  }
  const draft = loadDraft();
  function keep(sql: string) {
    try {
      localStorage.setItem(DRAFT, sql);
    } catch {
      // no storage: the text lives as long as the page
    }
  }
</script>

<div class="app">
  <header class="bar">
    <strong>PintailDB Notebook</strong>
    <span class="sp"></span>
    {#if conn.kind === 'ready'}
      <span class="conn ok" title={conn.info.database}>
        {fileName(conn.info.database)}{conn.info.read_only ? ' · read-only' : ''}
      </span>
    {:else if conn.kind === 'error'}
      <span class="conn bad">not connected</span>
    {:else}
      <span class="conn">connecting…</span>
    {/if}
  </header>

  <main class="cells">
    {#if conn.kind === 'error'}
      <div class="err"><b>Can't reach the notebook server.</b> {conn.message}</div>
    {:else if conn.kind === 'ready'}
      <Cell sql={draft} onchange={keep} />
    {/if}
  </main>

  <footer class="status">
    {#if conn.kind === 'ready'}
      <span>PintailDB {conn.info.version}</span><span>{conn.info.database}</span>
    {:else}
      <span>&nbsp;</span>
    {/if}
  </footer>
</div>

<style>
  .app { display: grid; grid-template-rows: auto 1fr auto; height: 100%; }
  .bar { display: flex; align-items: center; gap: 12px; padding: 10px 16px; border-bottom: 1px solid var(--line); background: var(--panel); }
  .sp { flex: 1; }
  .conn { font-size: 13px; color: var(--mute); display: flex; align-items: center; gap: 6px; white-space: nowrap; }
  .conn::before { content: ''; width: 8px; height: 8px; border-radius: 50%; background: var(--line); }
  .conn.ok::before { background: #14a35a; }
  .conn.bad::before { background: var(--err); }
  .cells { padding: 20px clamp(12px, 3vw, 32px); overflow: auto; max-width: 1240px; width: 100%; margin: 0 auto; }
  .err { background: var(--errbg); color: var(--err); border-radius: 8px; padding: 12px 14px; }
  .status { display: flex; gap: 16px; padding: 6px 16px; border-top: 1px solid var(--line); background: var(--panel); font-size: 12.5px; color: var(--mute); flex-wrap: wrap; }
</style>
