# pintail-server in Docker

Build the image from the repository root:

```bash
docker build -t pintail-server .
```

Make a user, and put the `[[users]]` entry it prints into your copy of
[`pintail-server.toml`](pintail-server.toml):

```bash
echo 'the password' | docker run --rm -i pintail-server hash-password alice --database sales
```

Run it with your configuration, your TLS certificate and key, and a volume for the databases:

```bash
docker run -d --name pintail \
  -p 5432:5432 -p 127.0.0.1:9187:9187 \
  -v "$PWD/pintail-server.toml:/etc/pintail/pintail-server.toml:ro" \
  -v "$PWD/tls:/etc/pintail/tls:ro" \
  -v pintail-data:/var/lib/pintail \
  pintail-server
```

For backups, uncomment `[backup]` in the configuration and add a volume for them, best on another disk than the
data: `-v pintail-backups:/var/backups/pintail`.

Then connect with any Postgres client:

```bash
psql "host=localhost port=5432 user=alice dbname=sales sslmode=require"
```

What the image does:

- It runs as user `pintail` (uid 10001), which owns `/var/lib/pintail`. A host directory mounted there must be
  writable by that uid.
- `HEALTHCHECK` runs `pintail-server healthcheck`, which asks `/readyz` of the `[http]` listener; the
  configuration needs an `[http]` section for it.
- `docker stop` sends SIGTERM: the server stops taking clients, gives open sessions `shutdown_grace_ms` (5 s by
  default) to end, interrupts what is left, checkpoints every database and exits. Docker waits 10 s before it
  kills, so keep the grace period below that, or raise `docker stop --time`.
- Set `limits.memory_limit` below the container's memory limit: PintailDB's default is a share of the host's memory.
- A backup is a database file of its own. To restore database `sales` from one: stop the container, copy the backup
  over `/var/lib/pintail/sales.db` in the data volume, remove `sales.db.wal` beside it if there is one, and start the
  container again.
- The binary has no debug information beyond its function names (`--build-arg DEBUG=line-tables-only` keeps file
  and line numbers in panics, for a larger image).
