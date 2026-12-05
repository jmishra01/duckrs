<script lang="ts">
  // The notebook: its cells, the file it is saved in, and the sidebar of notebooks and history.
  import { onMount, tick } from 'svelte';
  import {
    Conflict,
    cancel,
    info,
    listNotebooks,
    readNotebook,
    saveNotebook,
    type CellKind,
    type Info,
    type Listed,
    type NotebookCell,
  } from './api';
  import type { RunMode } from './Editor.svelte';
  import { history as loadHistory, onHistory, type Ran } from './history';
  import MarkdownCell from './MarkdownCell.svelte';
  import { cleanPath, newCell, store, toFile } from './notebook';
  import Sidebar from './Sidebar.svelte';
  import { refreshCatalog } from './catalog.svelte';
  import { chooseTheme, theme, type ThemeChoice } from './theme.svelte';
  import SqlCell from './SqlCell.svelte';

  type Refs = { run?: () => Promise<boolean>; focus: (at?: 'start' | 'end') => void; insert?: (text: string) => void };

  let conn = $state<{ kind: 'loading' } | { kind: 'ready'; info: Info } | { kind: 'error'; message: string }>({ kind: 'loading' });
  let cells = $state<NotebookCell[]>([]);
  let path = $state<string | null>(null);
  let version = $state<string | null>(null);
  let saveState = $state<'saved' | 'unsaved' | 'saving' | 'error' | 'conflict'>('saved');
  let saveError = $state('');
  let conflictVersion: string | null = null;
  let notebooks = $state<Listed[]>([]);
  let ranList = $state<Ran[]>(loadHistory());
  let focused = $state<string | null>(null);
  let autofocusId = $state<string | null>(null);
  let runningCells = $state(0);
  let runAll = $state<{ at: number; total: number } | null>(null);
  let stopAll = false;
  let dialog = $state<{ kind: 'new' | 'save-as'; name: string; error: string } | { kind: 'keys' } | null>(null);
  let toast = $state<{ message: string; undo?: () => void } | null>(null);
  let sidebarOpen = $state(store.get('pintail-notebook-sidebar', true));
  let loaded = $state(false);
  // goes up on every open or reload: the cells are built anew, as their editors read their text once
  let generation = $state(0);
  const refs: Record<string, Refs> = $state({});
  let counter = 0;
  let edits = 0;
  let saveTimer: ReturnType<typeof setTimeout> | undefined;
  let toastTimer: ReturnType<typeof setTimeout> | undefined;

  const SCRATCH = 'pintail-notebook-scratch';
  const LAST = 'pintail-notebook-last';
  const sample = 'SELECT range AS n, n * n AS square\nFROM range(10);';

  onMount(() => {
    const unlisten = onHistory((list) => (ranList = list));
    start();
    const keys = (e: KeyboardEvent) => {
      const mod = e.metaKey || e.ctrlKey;
      if (mod && e.key.toLowerCase() === 's') {
        e.preventDefault();
        save();
      } else if (mod && e.shiftKey && e.key === 'Enter') {
        e.preventDefault();
        runCells(0);
      } else if (e.key === 'Escape' && dialog) {
        dialog = null;
      }
    };
    const leaving = (e: BeforeUnloadEvent) => {
      if (path && (saveState === 'unsaved' || saveState === 'saving')) e.preventDefault();
    };
    window.addEventListener('keydown', keys, true);
    window.addEventListener('beforeunload', leaving);
    return () => {
      unlisten();
      window.removeEventListener('keydown', keys, true);
      window.removeEventListener('beforeunload', leaving);
    };
  });

  async function start() {
    try {
      const i = await info();
      conn = { kind: 'ready', info: i };
      refreshCatalog();
      await refreshList();
      const last = store.get<string | null>(LAST, null);
      if (i.notebook) await open(i.notebook, false);
      else if (last && notebooks.some((n) => n.path === last)) await open(last, false);
      else openScratch();
    } catch (e) {
      conn = { kind: 'error', message: (e as Error).message };
    }
  }

  async function refreshList() {
    try {
      notebooks = await listNotebooks();
    } catch {
      // the list stays as it was
    }
  }

  function openScratch() {
    // the cells of the unsaved notebook live in this browser; Phase 1 kept one cell's text under another key
    const old = store.get<string | null>('pintail-notebook-draft', null);
    const kept = store.get<NotebookCell[] | null>(SCRATCH, null);
    cells = kept?.length ? kept : [newCell('sql', typeof old === 'string' ? old : sample)];
    path = null;
    version = null;
    saveState = 'saved';
    generation += 1;
    loaded = true;
  }

  async function open(target: string, flush = true) {
    if (flush) await flushSave();
    try {
      const read = await readNotebook(target);
      cells = read?.notebook.cells.length ? read.notebook.cells : [newCell()];
      version = read?.version ?? null;
      path = target;
      saveState = read ? 'saved' : 'unsaved';
      store.set(LAST, target);
      generation += 1;
      loaded = true;
      if (!read) scheduleSave();
    } catch (e) {
      showToast(`Couldn't open ${target}: ${(e as Error).message}`);
    }
  }

  function changed() {
    edits += 1;
    if (path) {
      saveState = 'unsaved';
      scheduleSave();
    } else {
      store.set(SCRATCH, cells);
    }
  }

  function scheduleSave() {
    clearTimeout(saveTimer);
    saveTimer = setTimeout(save, 1000);
  }

  async function flushSave() {
    clearTimeout(saveTimer);
    if (path && saveState === 'unsaved') await save();
  }

  async function save(base: string | null = version) {
    clearTimeout(saveTimer);
    if (!path) {
      dialog = { kind: 'save-as', name: 'untitled.pnb', error: '' };
      return;
    }
    if (saveState === 'conflict' && base === version) return;
    const at = edits;
    const target = path;
    saveState = 'saving';
    try {
      const saved = await saveNotebook(target, toFile(cells), base);
      if (path !== target) return;
      version = saved;
      saveState = edits === at ? 'saved' : 'unsaved';
      if (saveState === 'unsaved') scheduleSave();
      if (!notebooks.some((n) => n.path === target)) refreshList();
    } catch (e) {
      if (e instanceof Conflict) {
        conflictVersion = e.version;
        saveState = 'conflict';
      } else {
        saveState = 'error';
        saveError = (e as Error).message;
      }
    }
  }

  async function keepMine() {
    saveState = 'unsaved';
    await save(conflictVersion);
  }

  async function reload() {
    if (path) await open(path, false);
  }

  async function createAt(name: string, kind: 'new' | 'save-as') {
    const target = cleanPath(name);
    if (!target) {
      if (dialog && dialog.kind !== 'keys') dialog.error = 'A name like checks.pnb or reports/q1.pnb, inside the notebook folder.';
      return;
    }
    await flushSave();
    const content = kind === 'new' ? [newCell()] : cells;
    try {
      const saved = await saveNotebook(target, toFile(content), null);
      if (kind === 'save-as' && !path) store.set(SCRATCH, null);
      cells = content;
      path = target;
      version = saved;
      saveState = 'saved';
      store.set(LAST, target);
      dialog = null;
      await refreshList();
      if (kind === 'new') focusCell(cells[0].id);
    } catch (e) {
      if (dialog && dialog.kind !== 'keys') {
        dialog.error = e instanceof Conflict ? `${target} already exists; open it from the list, or pick another name.` : (e as Error).message;
      }
    }
  }

  async function focusCell(id: string, at: 'start' | 'end' = 'end') {
    await tick();
    refs[id]?.focus(at);
  }

  function addCell(index: number, kind: CellKind = 'sql', source = '') {
    const cell = newCell(kind, source);
    cells.splice(index, 0, cell);
    autofocusId = cell.id;
    changed();
    focusCell(cell.id);
    return cell;
  }

  function removeCell(id: string) {
    const index = cells.findIndex((c) => c.id === id);
    if (index < 0) return;
    const [removed] = cells.splice(index, 1);
    if (!cells.length) cells.push(newCell());
    changed();
    showToast('Cell deleted', () => {
      cells.splice(Math.min(index, cells.length), 0, removed);
      changed();
    });
  }

  function moveCell(id: string, by: -1 | 1) {
    const index = cells.findIndex((c) => c.id === id);
    const to = index + by;
    if (index < 0 || to < 0 || to >= cells.length) return;
    const [cell] = cells.splice(index, 1);
    cells.splice(to, 0, cell);
    changed();
    focusCell(id);
  }

  function toggleKind(id: string) {
    const cell = cells.find((c) => c.id === id);
    if (!cell) return;
    // a new id gives the cell a fresh component of the other kind
    const index = cells.indexOf(cell);
    cells[index] = { ...newCell(cell.kind === 'sql' ? 'markdown' : 'sql', cell.source) };
    changed();
    focusCell(cells[index].id);
  }

  function afterRun(id: string, mode: RunMode) {
    const index = cells.findIndex((c) => c.id === id);
    if (mode === 'insert') addCell(index + 1);
    else if (mode === 'next') {
      if (index + 1 < cells.length) focusCell(cells[index + 1].id, 'start');
      else addCell(index + 1);
    }
  }

  /** Runs the SQL cells from `from` up to (not including) `to`, in order; stops at the first that fails. */
  async function runCells(from: number, to = cells.length) {
    if (runAll) return;
    const queue = cells.slice(from, to).filter((c) => c.kind === 'sql');
    stopAll = false;
    for (let i = 0; i < queue.length && !stopAll; i++) {
      runAll = { at: i + 1, total: queue.length };
      const ok = await refs[queue[i].id]?.run?.();
      if (!ok) break;
    }
    runAll = null;
  }

  function stopRunning() {
    stopAll = true;
    cancel();
  }

  function insertFromHistory(sql: string) {
    const index = focused ? cells.findIndex((c) => c.id === focused) : cells.length - 1;
    addCell(index + 1, 'sql', sql);
  }

  /** A name from the schema tree goes into the SQL cell being edited, or into a new one. */
  function insertName(text: string) {
    const cell = focused ? cells.find((c) => c.id === focused) : undefined;
    const insert = cell?.kind === 'sql' ? refs[cell.id]?.insert : undefined;
    if (insert) insert(text);
    else insertFromHistory(text);
  }

  function showToast(message: string, undo?: () => void) {
    clearTimeout(toastTimer);
    toast = { message, undo };
    toastTimer = setTimeout(() => (toast = null), 6000);
  }

  function toggleSidebar() {
    sidebarOpen = !sidebarOpen;
    store.set('pintail-notebook-sidebar', sidebarOpen);
  }

  // a dialog that asks for a name puts the cursor in it
  $effect(() => {
    if (dialog && dialog.kind !== 'keys') tick().then(() => document.getElementById('notebook-name')?.focus());
  });

  const themes: ThemeChoice[] = ['system', 'light', 'dark'];
  const themeIcon = { system: '◐', light: '☀', dark: '☾' };
  const nextTheme = $derived(themes[(themes.indexOf(theme.choice) + 1) % themes.length]);

  const nextCount = () => ++counter;
  const fileName = (p: string) => p.split(/[\\/]/).pop() ?? p;
  const saveLabel = $derived(
    !path
      ? 'Not saved to a file'
      : { saved: 'Saved', unsaved: 'Edited', saving: 'Saving…', error: 'Not saved', conflict: 'Changed on disk' }[saveState],
  );
  const shortcuts = [
    ['Shift+Enter', 'Run the cell and go to the next (adds one at the end)'],
    ['Ctrl/⌘+Enter', 'Run the cell and stay'],
    ['Alt+Enter', 'Run the cell and add one below'],
    ['Ctrl/⌘+Shift+Enter', 'Run all cells'],
    ['Ctrl/⌘+S', 'Save'],
    ['Escape', 'Show a Markdown cell you are editing'],
    ['Enter (on a Markdown cell)', 'Edit it'],
  ];
</script>

<div class="app" class:closed={!sidebarOpen}>
  <header class="bar">
    <button class="icon" type="button" onclick={toggleSidebar} aria-label="Show or hide the sidebar" aria-expanded={sidebarOpen}>☰</button>
    <strong class="title" title={path ?? 'Untitled'}>{path ?? 'Untitled'}</strong>
    <span class="save" class:warn={saveState === 'error' || saveState === 'conflict'} title={saveError}>{saveLabel}</span>
    <span class="sp"></span>
    {#if runAll}
      <span class="progress">Running {runAll.at} of {runAll.total}</span>
      <button class="btn" type="button" onclick={stopRunning}>Stop</button>
    {:else}
      <button class="btn" type="button" onclick={() => runCells(0)} disabled={!loaded || runningCells > 0} title="Ctrl/⌘+Shift+Enter">Run all</button>
    {/if}
    <button class="btn" type="button" onclick={() => save()} disabled={!loaded}>{path ? 'Save' : 'Save as…'}</button>
    <button
      class="icon"
      type="button"
      onclick={() => chooseTheme(nextTheme)}
      aria-label="Theme: {theme.choice}. Switch to {nextTheme}"
      title="Theme: {theme.choice} (click for {nextTheme})">{themeIcon[theme.choice]}</button>
    <button class="icon" type="button" onclick={() => (dialog = { kind: 'keys' })} aria-label="Keyboard shortcuts" title="Keyboard shortcuts">?</button>
    {#if conn.kind === 'ready'}
      <span class="conn ok" title={conn.info.database}>{fileName(conn.info.database)}{conn.info.read_only ? ' · read-only' : ''}</span>
    {:else if conn.kind === 'error'}
      <span class="conn bad">not connected</span>
    {:else}
      <span class="conn">connecting…</span>
    {/if}
  </header>

  {#if sidebarOpen && conn.kind === 'ready'}
    <Sidebar
      dir={conn.info.notebook_dir}
      {notebooks}
      current={path}
      history={ranList}
      onopen={(p) => open(p)}
      onnew={() => (dialog = { kind: 'new', name: '', error: '' })}
      oninsert={insertFromHistory}
      onname={insertName}
    />
  {/if}

  <main class="cells">
    {#if saveState === 'conflict'}
      <div class="banner">
        <span><b>{path}</b> changed on disk since it was opened.</span>
        <button class="btn" type="button" onclick={reload}>Reload it</button>
        <button class="btn" type="button" onclick={keepMine}>Keep mine</button>
      </div>
    {/if}
    {#if conn.kind === 'error'}
      <div class="err"><b>Can't reach the notebook server.</b> {conn.message}</div>
    {:else if loaded}
      {#key generation}
      {#each cells as cell, i (cell.id)}
        <div class="add" role="group" aria-label="Add a cell">
          <button type="button" onclick={() => addCell(i, 'sql')}>+ SQL</button>
          <button type="button" onclick={() => addCell(i, 'markdown')}>+ Markdown</button>
        </div>
        <section class="cell" class:on={focused === cell.id} class:md={cell.kind === 'markdown'}>
          <div class="tools" role="toolbar" aria-label="Cell">
            <button type="button" onclick={() => moveCell(cell.id, -1)} disabled={i === 0} aria-label="Move up" title="Move up">↑</button>
            <button type="button" onclick={() => moveCell(cell.id, 1)} disabled={i === cells.length - 1} aria-label="Move down" title="Move down">↓</button>
            <button type="button" onclick={() => toggleKind(cell.id)} title="Change to {cell.kind === 'sql' ? 'Markdown' : 'SQL'}">{cell.kind === 'sql' ? 'MD' : 'SQL'}</button>
            {#if cell.kind === 'sql'}
              <button type="button" onclick={() => runCells(0, i)} disabled={i === 0 || !!runAll} title="Run the cells above">Run above</button>
            {/if}
            <button type="button" onclick={() => removeCell(cell.id)} aria-label="Delete cell" title="Delete">✕</button>
          </div>
          {#if cell.kind === 'sql'}
            <SqlCell
              bind:this={refs[cell.id]}
              source={cell.source}
              notebook={path}
              autofocus={autofocusId === cell.id}
              {nextCount}
              onchange={(v) => ((cell.source = v), changed())}
              onran={(mode) => afterRun(cell.id, mode)}
              onfocus={() => (focused = cell.id)}
              onrunning={(r) => {
                runningCells += r ? 1 : -1;
                // a cell may have made or dropped tables: the tree and the completions follow
                if (!r) refreshCatalog();
              }}
            />
          {:else}
            <MarkdownCell
              bind:this={refs[cell.id]}
              source={cell.source}
              autofocus={autofocusId === cell.id}
              onchange={(v) => ((cell.source = v), changed())}
              onran={(mode) => afterRun(cell.id, mode)}
              onfocus={() => (focused = cell.id)}
            />
          {/if}
        </section>
      {/each}
      {/key}
      <div class="add end">
        <button type="button" onclick={() => addCell(cells.length, 'sql')}>+ SQL</button>
        <button type="button" onclick={() => addCell(cells.length, 'markdown')}>+ Markdown</button>
      </div>
    {/if}
  </main>

  <footer class="status">
    {#if conn.kind === 'ready'}
      <span>PintailDB {conn.info.version}</span><span>{conn.info.database}</span><span>{cells.length} {cells.length === 1 ? 'cell' : 'cells'}</span>
    {:else}
      <span>&nbsp;</span>
    {/if}
  </footer>
</div>

{#if toast}
  <div class="toast" role="status">
    {toast.message}
    {#if toast.undo}
      <button type="button" onclick={() => (toast?.undo?.(), (toast = null))}>Undo</button>
    {/if}
  </div>
{/if}

{#if dialog}
  <div class="scrim" role="presentation" onclick={(e) => e.target === e.currentTarget && (dialog = null)}>
    <div class="dialog" role="dialog" aria-modal="true" aria-labelledby="dialog-title">
      {#if dialog.kind === 'keys'}
        <h2 id="dialog-title">Keyboard shortcuts</h2>
        <table>
          <tbody>
            {#each shortcuts as [key, what]}
              <tr><td><kbd>{key}</kbd></td><td>{what}</td></tr>
            {/each}
          </tbody>
        </table>
        <div class="actions"><button class="btn" type="button" onclick={() => (dialog = null)}>Close</button></div>
      {:else}
        {@const d = dialog}
        <h2 id="dialog-title">{d.kind === 'new' ? 'New notebook' : 'Save notebook as'}</h2>
        <form onsubmit={(e) => (e.preventDefault(), createAt(d.name, d.kind))}>
          <label for="notebook-name">Name, in {conn.kind === 'ready' ? conn.info.notebook_dir : 'the notebook folder'}</label>
          <input id="notebook-name" bind:value={d.name} placeholder="checks.pnb" autocomplete="off" />
          {#if d.error}<p class="formerr">{d.error}</p>{/if}
          <div class="actions">
            <button class="btn" type="button" onclick={() => (dialog = null)}>Cancel</button>
            <button class="btn pri" type="submit">{d.kind === 'new' ? 'Create' : 'Save'}</button>
          </div>
        </form>
      {/if}
    </div>
  </div>
{/if}

<style>
  .app { display: grid; grid-template-rows: auto 1fr auto; grid-template-columns: 250px minmax(0, 1fr); height: 100%; }
  .app.closed { grid-template-columns: minmax(0, 1fr); }
  .bar { grid-column: 1 / -1; display: flex; align-items: center; gap: 10px; padding: 8px 14px; border-bottom: 1px solid var(--line); background: var(--panel); flex-wrap: wrap; }
  .title { font-weight: 600; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; max-width: 40ch; }
  .save { font-size: 13px; color: var(--mute); white-space: nowrap; }
  .save.warn { color: var(--err); }
  .sp { flex: 1; }
  .progress { font-size: 13px; color: var(--mute); }
  .btn { font: 500 14px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 8px; padding: 0 12px; height: 34px; cursor: pointer; white-space: nowrap; }
  .btn:hover:not(:disabled) { border-color: var(--ink); }
  .btn:disabled { opacity: 0.5; cursor: default; }
  .btn.pri { background: var(--ink); color: var(--bg); border-color: var(--ink); }
  .btn:focus-visible, .icon:focus-visible { outline: 2px solid var(--kw); outline-offset: 2px; }
  .icon { width: 34px; height: 34px; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 8px; cursor: pointer; font-size: 15px; }
  .conn { font-size: 13px; color: var(--mute); display: flex; align-items: center; gap: 6px; white-space: nowrap; }
  .conn::before { content: ''; width: 8px; height: 8px; border-radius: 50%; background: var(--line); }
  .conn.ok::before { background: #14a35a; }
  .conn.bad::before { background: var(--err); }
  .cells { padding: 14px clamp(12px, 3vw, 32px) 40px; overflow: auto; }
  .cells > * { max-width: 1240px; margin-left: auto; margin-right: auto; }
  .cell { position: relative; border: 1px solid var(--line); border-radius: 10px; background: var(--bg); }
  .cell.on { border-color: var(--ink); box-shadow: inset 3px 0 0 var(--mint); }
  .cell > :global(*:not(.tools)) { border-radius: 10px; overflow: hidden; }
  .tools { position: absolute; top: 6px; right: 8px; z-index: 3; display: flex; gap: 2px; opacity: 0; transition: opacity 0.12s; }
  .cell:hover .tools, .cell.on .tools, .tools:focus-within { opacity: 1; }
  .tools button { border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; font: 12px Inter, system-ui, sans-serif; height: 28px; min-width: 28px; padding: 0 6px; cursor: pointer; }
  .tools button:disabled { opacity: 0.4; cursor: default; }
  .tools button:hover:not(:disabled) { border-color: var(--ink); }
  .add { display: flex; gap: 6px; justify-content: center; height: 22px; align-items: center; opacity: 0; transition: opacity 0.12s; }
  .add:hover, .add:focus-within, .add.end { opacity: 1; }
  .add.end { height: auto; margin-top: 14px; }
  .add button { border: 1px dashed var(--line); background: var(--bg); color: var(--mute); border-radius: 6px; font: 12px Inter, system-ui, sans-serif; padding: 2px 10px; cursor: pointer; }
  .add.end button { padding: 6px 14px; font-size: 13px; }
  .add button:hover { color: var(--ink); border-color: var(--ink); }
  .banner { display: flex; gap: 10px; align-items: center; flex-wrap: wrap; background: var(--errbg); color: var(--err); padding: 10px 14px; border-radius: 8px; margin-bottom: 12px; }
  .banner span { flex: 1; }
  .err { background: var(--errbg); color: var(--err); border-radius: 8px; padding: 12px 14px; }
  .status { grid-column: 1 / -1; display: flex; gap: 16px; padding: 6px 16px; border-top: 1px solid var(--line); background: var(--panel); font-size: 12.5px; color: var(--mute); flex-wrap: wrap; }
  .toast { position: fixed; bottom: 44px; left: 50%; transform: translateX(-50%); background: var(--ink); color: var(--bg); padding: 10px 16px; border-radius: 8px; display: flex; gap: 14px; align-items: center; font-size: 14px; z-index: 20; }
  .toast button { background: none; border: 0; color: var(--mint); font: 600 14px Inter, sans-serif; cursor: pointer; }
  .scrim { position: fixed; inset: 0; background: rgb(0 0 0 / 0.35); display: grid; place-items: center; z-index: 30; padding: 16px; }
  .dialog { background: var(--bg); color: var(--ink); border: 1px solid var(--line); border-radius: 12px; padding: 20px 22px; width: min(460px, 100%); }
  .dialog h2 { margin: 0 0 14px; font: 700 20px 'Space Grotesk', Inter, sans-serif; }
  .dialog label { display: block; font-size: 13px; color: var(--mute); margin-bottom: 6px; overflow-wrap: anywhere; }
  .dialog input { width: 100%; font: 16px Inter, system-ui, sans-serif; padding: 8px 10px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); color: var(--ink); }
  .dialog input:focus { outline: 2px solid var(--kw); }
  .dialog td { padding: 5px 10px 5px 0; vertical-align: top; font-size: 14px; }
  kbd { font: 12px var(--mono); border: 1px solid var(--line); border-radius: 4px; padding: 1px 6px; white-space: nowrap; }
  .formerr { color: var(--err); font-size: 13px; margin: 8px 0 0; }
  .actions { display: flex; justify-content: flex-end; gap: 8px; margin-top: 16px; }
  @media (max-width: 760px) {
    .app { grid-template-columns: minmax(0, 1fr); }
    .app :global(.side) { position: fixed; top: 51px; bottom: 0; left: 0; width: min(300px, 85vw); z-index: 10; box-shadow: 0 0 0 100vmax rgb(0 0 0 / 0.25); }
    .title { max-width: 18ch; }
  }
  @media (prefers-reduced-motion: reduce) { .tools, .add { transition: none; } }
</style>
