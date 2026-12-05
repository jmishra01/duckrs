<script lang="ts">
  // The Chart tab of a result: pick the columns, an aggregate and a kind of chart; FacetViz draws it.
  import type { Table } from 'apache-arrow';
  import { onMount } from 'svelte';
  import { FacetViz, type ChartOptions } from 'facetviz/core';
  import 'facetviz/series/line';
  import 'facetviz/series/column';
  import 'facetviz/series/area';
  import 'facetviz/series/scatter';
  import 'facetviz/series/pie';
  import { theme } from './theme.svelte';
  import { axisOf, columnsOf, plot, suggest, type Aggregate, type ChartKind, type ChartSpec } from './chart';

  interface Props {
    table: Table;
    done: boolean;
    loading: boolean;
    /** the spec the cell keeps, so a run again keeps the chart */
    spec: ChartSpec | null;
    onspec: (spec: ChartSpec) => void;
    onloadall: () => void;
  }
  let { table, done, loading, spec, onspec, onloadall }: Props = $props();

  const columns = $derived(columnsOf(table));
  const current = $derived(suggest(table, columns, spec));
  const plotted = $derived(current ? plot(table, current) : { error: 'There are no columns to chart.' });

  let host = $state<HTMLDivElement>();
  let chart: FacetViz | undefined;
  onMount(() => {
    return () => {
      chart?.destroy();
      chart = undefined;
    };
  });

  $effect(() => {
    if (!host || !current || 'error' in plotted) {
      chart?.destroy();
      chart = undefined;
      return;
    }
    const p = plotted;
    const x = current.x;
    const options: ChartOptions = {
      chart: { type: p.type, height: 360, animation: false },
      theme: theme.dark ? 'dark' : 'light',
      xAxis:
        p.axis === 'text'
          ? { type: 'category', categories: p.categories, title: { text: x } }
          : { type: p.axis === 'time' ? 'datetime' : 'linear', title: { text: x } },
      yAxis: {
        title: { text: p.series.length === 1 || current.by ? (current.aggregate === 'count' ? 'count' : current.aggregate === 'none' ? current.y[0] : `${current.aggregate}(${current.y[0]})`) : '' },
        labels: { formatter: (v) => (typeof v === 'number' ? compact.format(v) : String(v)) },
      },
      legend: { enabled: p.series.length > 1 || p.type === 'pie' },
      series: p.type === 'pie' ? [{ name: p.series[0].name, data: p.categories!.map((c, i) => ({ name: c, y: (p.series[0].data[i] as number | null) ?? 0 })) }] : p.series,
    };
    chart?.destroy();
    chart = new FacetViz(host, options);
  });

  function set(change: Partial<ChartSpec>) {
    if (!current) return;
    const next = { ...current, ...change };
    if (change.x) {
      // a column across isn't also plotted up, nor split by
      next.y = next.y.filter((y) => y !== change.x);
      if (!next.y.length && next.aggregate !== 'count') {
        const other = columns.find((c) => c.numeric && c.name !== change.x);
        if (other) next.y = [other.name];
        else next.aggregate = 'count';
      }
      if (next.by === change.x) next.by = null;
    }
    onspec(next);
  }
  function toggleY(name: string) {
    if (!current) return;
    const y = current.y.includes(name) ? current.y.filter((n) => n !== name) : current.by ? [name] : [...current.y, name];
    set({ y, aggregate: !y.length ? 'count' : current.aggregate === 'count' ? 'none' : current.aggregate });
  }

  const aggregates: Aggregate[] = ['none', 'sum', 'avg', 'count', 'min', 'max'];
  const kinds: ChartKind[] = ['auto', 'column', 'bar', 'line', 'area', 'scatter', 'pie'];
  const fmt = new Intl.NumberFormat();
  const compact = new Intl.NumberFormat(undefined, { notation: 'compact', maximumFractionDigits: 2 });
</script>

{#if current}
  <div class="controls">
    <label>
      <span>X</span>
      <select value={current.x} onchange={(e) => set({ x: e.currentTarget.value })}>
        {#each columns as c (c.name)}<option value={c.name}>{c.name} · {axisOf(c)}</option>{/each}
      </select>
    </label>
    <div class="ys" role="group" aria-label="Y columns">
      <span>Y</span>
      {#each columns.filter((c) => c.numeric && c.name !== current.x) as c (c.name)}
        <button type="button" class="chip" class:on={current.y.includes(c.name)} aria-pressed={current.y.includes(c.name)} onclick={() => toggleY(c.name)}>{c.name}</button>
      {:else}
        <span class="none">no number columns</span>
      {/each}
    </div>
    <label>
      <span>Split by</span>
      <select value={current.by ?? ''} onchange={(e) => set({ by: e.currentTarget.value || null, y: current.y.slice(0, 1) })}>
        <option value="">nothing</option>
        {#each columns.filter((c) => c.name !== current.x && !c.numeric) as c (c.name)}<option value={c.name}>{c.name}</option>{/each}
      </select>
    </label>
    <label>
      <span>Aggregate</span>
      <select value={current.aggregate} onchange={(e) => set({ aggregate: e.currentTarget.value as Aggregate })}>
        {#each aggregates as a (a)}<option value={a} disabled={a !== 'count' && !current.y.length}>{a === 'none' ? 'none (each row)' : a}</option>{/each}
      </select>
    </label>
    <label>
      <span>Chart</span>
      <select value={current.kind} onchange={(e) => set({ kind: e.currentTarget.value as ChartKind })}>
        {#each kinds as k (k)}<option value={k}>{k}</option>{/each}
      </select>
    </label>
  </div>
{/if}

{#if 'error' in plotted}
  <p class="empty">{plotted.error}</p>
{:else}
  <div class="chart" bind:this={host}></div>
{/if}

<p class="note">
  Charted from the {fmt.format(table.numRows)} rows loaded{done ? '' : ', not the whole result'}{!('error' in plotted) && plotted.notes.length ? `; ${plotted.notes.join('; ')}` : ''}.
  {#if !done}
    <button type="button" class="link" onclick={onloadall} disabled={loading}>{loading ? 'Loading…' : 'Load all rows'}</button>
  {/if}
</p>

<style>
  .controls { display: flex; flex-wrap: wrap; gap: 8px 16px; align-items: center; font-size: 13px; margin-bottom: 8px; }
  label { display: flex; align-items: center; gap: 6px; }
  label > span, .ys > span { color: var(--mute); }
  select { font: 13px Inter, system-ui, sans-serif; padding: 4px 6px; border: 1px solid var(--line); border-radius: 6px; background: var(--bg); color: var(--ink); max-width: 220px; }
  .ys { display: flex; flex-wrap: wrap; gap: 4px; align-items: center; }
  .chip { font: 12.5px var(--mono); border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 999px; padding: 2px 10px; cursor: pointer; }
  .chip.on { background: var(--mint); border-color: var(--mint); color: #0b0c0c; }
  .chip:focus-visible, select:focus-visible, .link:focus-visible { outline: 2px solid var(--kw); outline-offset: 1px; }
  .none { color: var(--mute); }
  .chart { height: 360px; border: 1px solid var(--line); border-radius: 8px; overflow: hidden; }
  .empty { color: var(--mute); font-size: 13px; padding: 24px 0; text-align: center; border: 1px dashed var(--line); border-radius: 8px; margin: 0; }
  .note { font-size: 12.5px; color: var(--mute); margin: 6px 2px 0; }
  .link { border: 0; background: none; color: var(--kw); cursor: pointer; font: inherit; padding: 0; text-decoration: underline; }
</style>
