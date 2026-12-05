# PintailDB Notebook

A notebook in your browser for PintailDB: write SQL in cells, see each result as a table, a chart or a plan, and
save the cells to a file. It runs on your machine. The `pintail` binary serves it, and nothing leaves the computer.

```bash
pintail notebook                  # an in-memory database
pintail notebook sales.db         # a database file
pintail notebook report.pnb       # a notebook, with the database it was saved with
pintail notebook sales.db q.pnb   # both
```

The command prints a link with a token and opens it in your browser. Keep the terminal open while you work; Ctrl+C
stops the notebook. Options:

| Option | |
|---|---|
| `--dir DIR` | the folder of notebooks to list and save to (default: the notebook's folder, else the current one) |
| `--port N` | the port, on 127.0.0.1 (default 8765; a free one when it is taken) |
| `--no-browser` | print the link, don't open it |
| `--read-only` | open the database read-only |

## Cells

A notebook is a list of cells: **SQL** cells, which run, and **Markdown** cells, for notes. `+ SQL` and
`+ Markdown` add one; a cell's toolbar moves it, changes its kind, runs the cells above it, or deletes it (with undo).

Every cell runs on the same connection, so what one cell sets up the next one sees: `SET`, `USE`, temporary tables,
an open transaction. A cell may hold several statements; the result shown is the last one's.

| Keys | |
|---|---|
| Shift+Enter | run the cell and go to the next (a new one at the end) |
| Ctrl/⌘+Enter | run the cell and stay |
| Alt+Enter | run the cell and add one below |
| Ctrl/⌘+Shift+Enter | run all cells (stops at the first that fails) |
| Ctrl/⌘+S | save |
| Escape | show a Markdown cell you are editing |
| Enter on a Markdown cell | edit it |

`?` in the header lists them. While a query runs, its cell shows the time; **Stop** (■) ends it.

An error underlines its place in the cell and says the line and column.

## Results

The **Table** tab shows the rows. Only the rows in view are drawn, and more are fetched as you scroll, so a
result of millions of rows scrolls to its end. Each column shows its type; NULL is shown in italics.

One result is open at a time. Running another cell (or its plan, or an export) closes the one before. Rows it
had loaded stay, and scrolling past them then says to run it again.

The **Chart** tab draws the rows the cell has loaded:

- **X**: the column across. Dates and times make a time axis, text makes categories.
- **Y**: one or more number columns.
- **Split by**: a text column; each of its values gets a series of its own.
- **Aggregate**: what to do with rows that share an x: sum, avg, count, min, max, or none (every row a point). It
  starts as sum when x repeats.
- **Chart**: column, bar, line, area, scatter or pie; auto picks a line for dates and columns for text.

A series shows at most 5,000 points, evenly sampled, and a category axis its first 200 values; the line under the
chart says when. **Load all rows** fetches the rest of the result first (up to 1,000,000 rows). For more than that,
aggregate in SQL and chart the result.

The **Plan** tab shows the plan of the cell's last statement. **Explain** plans it, and **Explain analyze** runs it
again and shows the time and rows of each step.

**Export** saves the whole result of the cell's last statement as CSV (with a header), Parquet or JSON lines. It
runs the statement again with `COPY`, so it isn't limited to the rows on screen.

## Tables and completion

**Tables** in the sidebar lists the tables and views with their columns. Type in **Find a table or column** to
filter by name. Click a name to put it in the cell you are editing, or **Query** to add a cell that selects from
the table. The list is read again after each run (or with **Refresh**). Temporary tables don't show.

While you type, the editor offers table names, column names (after `t.`, the columns of `t`) and functions.

## Notebook files

New saves a notebook to a `.pnb` file in the notebook folder. Edits are saved a second after you stop typing.
Save as copies it to a new name. The sidebar lists the folder's notebooks, newest first.

A `.pnb` file is JSON:

```json
{
  "format": "pintail-notebook/1",
  "database": "sales.db",
  "cells": [{ "id": "a1", "kind": "sql", "source": "SELECT 42" }]
}
```

The `database` is the one the notebook was saved with: a path relative to the notebook's folder, an absolute path,
or `:memory:`. Opening the notebook alone opens that database. Results are not saved; run the notebook again
(Run all) to see them.

If the file changes on disk while it is open (in an editor, say), the next save is refused, and the page offers to
reload the file or keep your cells.

A notebook not saved to a file yet (Untitled) is kept in the browser until you save it.

The sidebar's **History** lists the queries run in this browser; click one to add it as a cell.

## Appearance

The header's theme button (◐ / ☀ / ☾) switches between the system's setting, light and dark. The choice is kept
in the browser. Charts follow it.

## Security

- The notebook listens on 127.0.0.1 only: other computers can't reach it.
- Every request needs the token from the printed link; the page keeps it for the browser tab and takes it out of
  the address bar.
- Requests from other web sites are refused, including through DNS rebinding (the `Host` must be this machine).
- Markdown is shown with HTML turned off, so HTML in a notebook someone sent you is shown as text and never runs.
- An export is fetched once, within two minutes, from a one-time link, then deleted.

The notebook can read and write whatever the database and SQL can (`COPY`, `ATTACH`, files you query). Open only
notebooks you trust, as you would run only SQL scripts you trust.

## Limits

- One result is open at a time (see Results).
- The browser keeps the rows it has loaded: a few million rows of a few columns take a few hundred MB.
- Charts are drawn from rows in the browser, at most 1,000,000 rows.
- A notebook is for one person at a time; two browser tabs on one notebook see each other's saves as a change on
  disk.

## For developers

How the server and the page work, the routes, and how to build and test them:
[`crates/pintail-notebook/README.md`](../crates/pintail-notebook/README.md).
