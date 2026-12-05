# pintail-notebook

PintailDB Notebook: write SQL in cells in the browser and see each result under its cell. The user's guide is
[docs/NOTEBOOK.md](../../docs/NOTEBOOK.md); this file is about how it works and how to build and test it.

```bash
pintail notebook tpch-sf1.pintail              # a database; notebooks from the current folder
pintail notebook checks.pnb                    # a notebook, with the database it was saved with
pintail notebook tpch-sf1.pintail checks.pnb   # both
pintail notebook                               # an in-memory database
```

It opens the database, serves the web app on `127.0.0.1` (port 8765, or a free one if that is taken) and opens the
browser at a URL with a one-time token. Ctrl+C stops it. To open a database file that is itself named `notebook`,
write `pintail ./notebook`.

| Option | |
|---|---|
| `--port N` | listen on port N |
| `--no-browser` | print the URL only |
| `--read-only` | open the database read-only |
| `--dir DIR` | the folder of notebooks the page lists and saves to (default: the notebook's folder, else the current one) |

## Notebooks

A notebook is a `.pnb` file: JSON with its cells (SQL or Markdown) and the database it was saved with, as a path
from the notebook's folder when the database is under it, else absolute. Results are not saved.

```json
{
  "format": "pintail-notebook/1",
  "database": "data/tpch-sf1.pintail",
  "cells": [
    { "id": "k3f0a9", "kind": "markdown", "source": "## Pricing summary" },
    { "id": "p2x7c1", "kind": "sql", "source": "SELECT ..." }
  ]
}
```

The page saves a second after each edit. A save says which version of the file it was made from (its SHA-256), and
the server refuses it if the file has changed since, for example in an editor: the page then offers to reload the
file or keep its own cells. A notebook not saved to a file yet (Untitled) is kept in the browser until Save as.

Keys: Shift+Enter runs a cell and goes to the next, Ctrl/⌘+Enter runs it and stays, Alt+Enter runs it and adds a
cell below, Ctrl/⌘+Shift+Enter runs all cells, Ctrl/⌘+S saves; `?` in the header lists them. Run all stops at the
first cell that fails. The sidebar lists the folder's notebooks and the queries run in this browser (kept in its
localStorage); a query from the list goes into a new cell.

## Exploring a result

The sidebar's **Tables** lists the tables and views of every attached database with their columns
(`duckdb_columns()`, read on a connection of its own, so it never closes a cell's result; temporary tables of the
notebook's session don't show). The filter finds tables and columns by name. A click puts the name in the SQL cell
being edited, and **Query** adds a cell that selects from the table. The list is read again after each run. The
editor completes table and column names (after `t.` the columns of `t`) and function names from the same catalog.

A result has three tabs:

- **Table**: the rows.
- **Chart**: a FacetViz chart of the rows the cell has loaded. Pick the x column, one or more number columns, a
  column to split into one series per value, an aggregate over equal x values (sum, avg, count, min, max, or none),
  and the kind (column, bar, line, area, scatter, pie; auto picks a line for dates, columns for text). A series is
  evenly sampled down to 5,000 points, and a text axis shows its first 200 values. **Load all rows** reads the rest
  of the result first (up to 1,000,000 rows). FacetViz is loaded the first time a chart is shown.
- **Plan**: `EXPLAIN` of the cell's last statement, or `EXPLAIN ANALYZE`, which runs it again and shows the time and
  rows of each operator.

**Export** writes the whole result of the cell's last statement to CSV (with a header), Parquet or JSON lines with
`COPY`, in a folder of the server's own under the system's temporary folder (mode 700). The browser fetches the file
once from `/download/{ticket}`, within two minutes. The plan and an export run on the notebook's connection, in its
session, so they close a result that hasn't been read to its end.

Markdown cells are rendered with markdown-it with HTML turned off, so HTML in a notebook from someone else shows as
text and never runs.

## Security

The server listens on the loopback address only. Every `/api` request needs the token from the printed URL, sent as
`Authorization: Bearer` (the page keeps it in sessionStorage), and requests whose `Host` isn't `127.0.0.1`,
`localhost` or `[::1]` on the server's port are refused, so other web sites can't reach the API. An export's
download link carries a random 48-digit ticket instead of the token; it works once and for two minutes.

## Building the web app

The web app (Vite, Svelte 5, TypeScript) is in `web/`. `build.rs` puts every file of `web/dist` into the binary;
without `web/dist` the binary serves a page that says how to build it, so `cargo build` and CI need no Node.

The charts use FacetViz, taken from a local checkout next to this repository (`"facetviz": "file:../../../../../facetviz"`
in `web/package.json`, which is `langs/facetviz` from either worktree): npm has an older FacetViz (0.1.37) only. Its
`dist/` must be built (`npm run build` there) before `npm install` here.

```bash
cd crates/pintail-notebook/web
npm install
npm run build     # writes web/dist; rebuild the Rust binary afterwards
npm run check     # type-check the Svelte and TypeScript code
```

While working on the web app, run the server and Vite's dev server side by side; Vite reloads on every save and passes
`/api` to the server:

```bash
cargo run -p pintail-notebook -- --no-browser
```

```bash
cd crates/pintail-notebook/web && npm run dev
```

Open `http://localhost:5173/?token=…` with the token the server printed. Set `PINTAIL_NOTEBOOK_PORT` for Vite when the
server is on another port.

## Tests

- `cargo test -p pintail-notebook`: the server through its HTTP API (`tests/`). That covers paging a result of
  millions of rows to its end, Stop during a run, a page, an export or a plan, closing an endless result, the token
  and `Host` checks, notebook files and conflicts, the schema, plans and exports.
- `npm run e2e` in `web/`: the page in Chromium (Playwright), against the real server binary
  (`target/debug/pintail-notebook`, or `PINTAIL_NOTEBOOK_BIN`) on an in-memory database and a temporary notebook
  folder. Build the page and the binary first:

  ```bash
  cd crates/pintail-notebook/web
  npm run build && cargo build -p pintail-notebook && npm run e2e
  npx playwright install chromium   # once, for the browser
  ```

  The tests run a query and an error, scroll a million rows to the last, stop a query, save and reopen a notebook,
  find a column and chart, plan and export it, complete names from the catalog, edit Markdown, move through the
  result tabs by keyboard and switch the theme. `e2e/a11y.spec.ts` runs axe (WCAG 2.1 A and AA) on each view in
  light and dark.

CI runs both (the `test` and `notebook-e2e` jobs). The e2e job builds FacetViz from its repository at a pinned
commit (`FACETVIZ_REF`), as `web/package.json` takes it from a checkout next to this repository's folder.

## Accessibility and themes

The colours are `light-dark()` pairs in `web/src/app.css`; the header's theme button sets `color-scheme` on the
page (system, light or dark, kept in localStorage), and the charts follow it. The CSS build target keeps
`light-dark()` as it is (`cssTarget` in `vite.config.ts`): Vite's older-browser rewrite would follow only the
system's setting.

The result is a `role="table"` with `aria-rowcount` and each drawn row's `aria-rowindex`, so a screen reader
knows where it is among millions of rows; it takes focus to scroll by keyboard. The result tabs follow the ARIA
tabs pattern (arrow keys, Home, End). The schema list is a list of buttons, the Export menu a disclosure.

## How a cell runs

All cells run on one connection (the kernel, `src/kernel.rs`), on a thread of its own, so what one cell sets up
(`SET`, `USE`, temporary tables, a transaction) the next one sees. The rows of a result stream from the engine as they
are made, through a channel a few chunks deep: the page gets the first 2,000 rows at once and asks for more as it
scrolls (5,000, then twice as many each time, up to 100,000), so a result of millions of rows is never all in the
server's memory. While a result is open the connection is still inside its query, so one result is open at a time:
running a cell closes the one before (asking it for more rows then answers 410).

The page keeps the rows it has read, as Arrow; scrolling to the end of all 6,001,215 rows of four columns of TPC-H
SF1 `lineitem` takes about 2 s and 280 MB of browser memory. The grid draws only the rows in view.

## Routes

| Route | |
|---|---|
| `GET /api/info` | the open database, whether it is read-only, the engine's `version()`, the notebook folder and the notebook to show first |
| `GET /api/notebooks` | the notebooks in the folder, newest first |
| `GET /api/notebooks/{path}` | a notebook and its version |
| `PUT /api/notebooks/{path}` `{"notebook", "base_version"}` | saves it if the file is at `base_version` (`null`: a new file); 409 with the file's version if not |
| `POST /api/run` `{"sql", "rows"}` | runs the SQL; the first `rows` rows of the last statement's result |
| `GET /api/results/{id}?rows=n` | the next `n` rows of the open result |
| `DELETE /api/results/{id}` | closes the result; its query stops |
| `POST /api/cancel` | stops the running query |
| `GET /api/schema` | the tables and views with their columns, and the function names |
| `POST /api/explain` `{"sql", "analyze"}` | the plan of the SQL's last statement as text (`{"plan"}`) |
| `POST /api/export` `{"sql", "format", "name"}` | writes the last statement's whole result as `csv`, `parquet` or `json`; `{"url", "bytes"}` |
| `GET /download/{ticket}` | an export, as an attachment, once; the ticket is the secret, as a link can't send the token |
| anything else | a file of the web app; a path without an extension gets `index.html` |

Rows come as an Arrow IPC stream (`application/vnd.apache.arrow.stream`), each field carrying its PintailDB type in
the metadata key `pintail.type`, with headers `x-result-id`, `x-done`, `x-rows` and `x-elapsed-ms`. An error of the
SQL is JSON with `x-sql-error: true`: `error`, `kind`, `message`, and where the engine placed it, `line`, `column`,
`position` and `length` (the last two in UTF-16 units, as the editor counts). A cancelled query is such an error, of
kind `INTERRUPT`, with status 200.
