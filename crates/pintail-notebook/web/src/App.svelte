<script lang="ts">
  import { info, type Info } from './api';

  let state: { kind: 'loading' } | { kind: 'ready'; info: Info } | { kind: 'error'; message: string } =
    $state({ kind: 'loading' });

  info()
    .then((i) => (state = { kind: 'ready', info: i }))
    .catch((e: Error) => (state = { kind: 'error', message: e.message }));

  const fileName = (path: string) => path.split(/[\\/]/).pop() ?? path;
</script>

<div class="app">
  <header class="bar">
    <strong>PintailDB Notebook</strong>
    <span class="sp"></span>
    {#if state.kind === 'ready'}
      <span class="conn ok" title={state.info.database}>
        {fileName(state.info.database)}{state.info.read_only ? ' · read-only' : ''}
      </span>
    {:else if state.kind === 'error'}
      <span class="conn bad">not connected</span>
    {:else}
      <span class="conn">connecting…</span>
    {/if}
  </header>

  <main class="cells">
    {#if state.kind === 'error'}
      <div class="err"><b>Can't reach the notebook server.</b> {state.message}</div>
    {:else}
      <section class="cell">
        <div class="chead"><span class="tag">SQL</span><span>[1]</span></div>
        <pre class="sql">SELECT 'hello, pintail' AS greeting;</pre>
        <p class="note">SQL cells, Run and the result grid arrive in Phase 1.</p>
      </section>
    {/if}
  </main>

  <footer class="status">
    {#if state.kind === 'ready'}
      <span>{state.info.version}</span><span>{state.info.database}</span>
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
  .cells { padding: 20px clamp(12px, 3vw, 32px); overflow: auto; max-width: 1100px; width: 100%; margin: 0 auto; }
  .cell { border: 1px solid var(--ink); border-radius: 10px; overflow: hidden; box-shadow: inset 3px 0 0 var(--mint); }
  .chead { display: flex; gap: 8px; padding: 6px 10px; border-bottom: 1px solid var(--line); font-size: 13px; color: var(--mute); }
  .tag { border: 1px solid var(--line); border-radius: 6px; padding: 0 7px; }
  .sql { margin: 0; padding: 12px 14px; font: 13.5px/1.6 var(--mono); }
  .note { margin: 0; padding: 8px 14px 12px; color: var(--mute); font-size: 13px; }
  .err { background: var(--errbg); color: var(--err); border-radius: 8px; padding: 12px 14px; }
  .status { display: flex; gap: 16px; padding: 6px 16px; border-top: 1px solid var(--line); background: var(--panel); font-size: 12.5px; color: var(--mute); flex-wrap: wrap; }
</style>
