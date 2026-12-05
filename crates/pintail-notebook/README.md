# pintail-notebook

PintailDB Notebook: write SQL in cells in the browser and see each result under its cell.

```bash
pintail notebook tpch-sf1.pintail     # or no file for an in-memory database
```

It opens the database, serves the web app on `127.0.0.1` (port 8765, or a free one if that is taken) and opens the
browser at a URL with a one-time token. Ctrl+C stops it. To open a database file that is itself named `notebook`,
write `pintail ./notebook`.

| Option | |
|---|---|
| `--port N` | listen on port N |
| `--no-browser` | print the URL only |
| `--read-only` | open the database read-only |

## Security

The server listens on the loopback address only. Every `/api` request needs the token from the printed URL, sent as
`Authorization: Bearer` (the page keeps it in sessionStorage), and requests whose `Host` isn't `127.0.0.1`,
`localhost` or `[::1]` on the server's port are refused, so other web sites can't reach the API.

## Building the web app

The web app (Vite, Svelte 5, TypeScript) is in `web/`. `build.rs` puts every file of `web/dist` into the binary;
without `web/dist` the binary serves a page that says how to build it, so `cargo build` and CI need no Node.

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
| `GET /api/info` | the open database, whether it is read-only, and the engine's `version()` |
| `POST /api/run` `{"sql", "rows"}` | runs the SQL; the first `rows` rows of the last statement's result |
| `GET /api/results/{id}?rows=n` | the next `n` rows of the open result |
| `DELETE /api/results/{id}` | closes the result; its query stops |
| `POST /api/cancel` | stops the running query |
| anything else | a file of the web app; a path without an extension gets `index.html` |

Rows come as an Arrow IPC stream (`application/vnd.apache.arrow.stream`), each field carrying its PintailDB type in
the metadata key `pintail.type`, with headers `x-result-id`, `x-done`, `x-rows` and `x-elapsed-ms`. An error of the
SQL is JSON with `x-sql-error: true`: `error`, `kind`, `message`, and where the engine placed it, `line`, `column`,
`position` and `length` (the last two in UTF-16 units, as the editor counts). A cancelled query is such an error, of
kind `INTERRUPT`, with status 200.
