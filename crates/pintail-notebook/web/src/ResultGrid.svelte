<script lang="ts">
  // The rows of a result, drawn only where they are in view, so millions scroll as smoothly as ten. Near the end of
  // the rows it has, it asks for more (`onmore`) until the result is done.
  import type { Table } from 'apache-arrow';
  import { columnOf, type Column } from './format';

  interface Props {
    table: Table;
    done: boolean;
    loading: boolean;
    onmore: () => void;
    /** what the table is, for screen readers */
    label?: string;
  }
  let { table, done, loading, onmore, label = 'Result' }: Props = $props();

  const ROW = 28;
  const HEAD = 44;
  const MAX_HEIGHT = 520;
  const OVERSCAN = 8;
  // browsers cap an element's height at about 16.7 million px (600,000 rows of 28 px); past MAX_SCROLL the scrollbar
  // stands for the rows in proportion instead of one pixel a pixel
  const MAX_SCROLL = 8_000_000;

  let scrollTop = $state(0);

  const columns: Column[] = $derived(table.schema.fields.map(columnOf));
  const rowCount = $derived(table.numRows);
  // where each chunk starts, to find a row's chunk
  const starts = $derived.by(() => {
    const out: number[] = [];
    let at = 0;
    for (const batch of table.batches) {
      out.push(at);
      at += batch.numRows;
    }
    return out;
  });

  function chunkOf(row: number): number {
    let lo = 0;
    let hi = starts.length - 1;
    while (lo < hi) {
      const mid = (lo + hi + 1) >> 1;
      if (starts[mid] <= row) lo = mid;
      else hi = mid - 1;
    }
    return lo;
  }

  function text(column: number, row: number): string | null {
    const chunk = chunkOf(row);
    const data = table.batches[chunk].data.children[column];
    return columns[column].text(data, row - starts[chunk]);
  }

  // widths from the head and the first rows, in px
  const widths = $derived.by(() => {
    const sample = Math.min(rowCount, 200);
    return columns.map((c, ci) => {
      let longest = Math.max(c.name.length, c.type.length * 0.85);
      for (let r = 0; r < sample; r++) longest = Math.max(longest, (text(ci, r) ?? 'NULL').length);
      return Math.round(Math.min(380, Math.max(72, longest * 7.6 + 26)));
    });
  });
  const numberWidth = $derived(Math.max(44, String(rowCount).length * 8 + 22));
  const totalWidth = $derived(numberWidth + widths.reduce((a, b) => a + b, 0));
  const height = $derived(Math.min(MAX_HEIGHT, HEAD + Math.max(rowCount, 1) * ROW + 2));
  const bodyHeight = $derived(Math.min(rowCount * ROW, MAX_SCROLL));
  // the row at the top of the view, fractional; one pixel a pixel until the rows outgrow MAX_SCROLL
  const topRow = $derived.by(() => {
    if (rowCount * ROW <= MAX_SCROLL) return scrollTop / ROW;
    const view = height - HEAD;
    const range = Math.max(1, bodyHeight + HEAD - height);
    return Math.min(1, scrollTop / range) * Math.max(0, rowCount - view / ROW);
  });
  const first = $derived(Math.max(0, Math.floor(topRow) - OVERSCAN));
  const last = $derived(Math.min(rowCount, Math.ceil(topRow + height / ROW) + OVERSCAN));
  // where the first drawn row goes, so that row topRow sits at the top of the view
  const offset = $derived(scrollTop - (topRow - first) * ROW);
  const visible = $derived(Array.from({ length: Math.max(0, last - first) }, (_, i) => first + i));

  $effect(() => {
    if (!done && !loading && last >= rowCount - 400) onmore();
  });

  const fmt = new Intl.NumberFormat();
</script>

<!-- the table scrolls itself: it takes focus so the keyboard can scroll it (arrows, Page Up/Down, Home/End) -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<div class="grid" style:height="{height}px" onscroll={(e) => (scrollTop = (e.currentTarget as HTMLElement).scrollTop)} role="table" aria-label={label} aria-rowcount={rowCount + 1} aria-colcount={columns.length + 1} tabindex="0">
  <div class="inner" style:width="{totalWidth}px" style:height="{HEAD + bodyHeight}px">
    <div class="head" style:height="{HEAD}px" role="row" aria-rowindex="1">
      <div class="num" style:width="{numberWidth}px" role="columnheader"><span class="sr">Row</span></div>
      {#each columns as c, ci}
        <div class="th" class:right={c.numeric} style:width="{widths[ci]}px" role="columnheader" title="{c.name} {c.type}">
          <span class="name">{c.name}</span><span class="type">{c.type}</span>
        </div>
      {/each}
    </div>
    <div class="rows" style:transform="translateY({offset}px)">
      {#each visible as r (r)}
        <div class="row" role="row" aria-rowindex={r + 2} style:height="{ROW}px">
          <div class="num" style:width="{numberWidth}px" role="rowheader">{fmt.format(r + 1)}</div>
          {#each columns as c, ci}
            {@const value = text(ci, r)}
            <div class="td" class:right={c.numeric} class:null={value === null} style:width="{widths[ci]}px" role="cell" title={value ?? 'NULL'}>
              {value ?? 'NULL'}
            </div>
          {/each}
        </div>
      {/each}
    </div>
  </div>
</div>

<style>
  .grid { overflow: auto; border: 1px solid var(--line); border-radius: 8px; position: relative; font-size: 13px; outline: none; }
  .grid:focus-visible { border-color: var(--ink); }
  .inner { position: relative; }
  .head { position: sticky; top: 0; z-index: 2; display: flex; background: var(--panel); border-bottom: 1px solid var(--line); }
  .rows { position: absolute; top: 44px; left: 0; will-change: transform; }
  .row { display: flex; border-bottom: 1px solid var(--line); }
  .row:hover { background: var(--active); }
  .th, .td, .num { flex: none; padding: 0 10px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .th { display: flex; flex-direction: column; justify-content: center; border-right: 1px solid var(--line); }
  .th.right { align-items: flex-end; }
  .name { font-weight: 600; overflow: hidden; text-overflow: ellipsis; max-width: 100%; }
  .type { font: 11px var(--mono); color: var(--mute); }
  .td { line-height: 28px; font-variant-numeric: tabular-nums; border-right: 1px solid var(--line); }
  .td.right { text-align: right; }
  .td.null { color: var(--mute); font-style: italic; }
  .num { line-height: 28px; color: var(--mute); text-align: right; font-variant-numeric: tabular-nums; border-right: 1px solid var(--line); position: sticky; left: 0; background: var(--bg); z-index: 1; }
  .head .num { background: var(--panel); }
  .sr { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
</style>
