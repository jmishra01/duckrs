"""Runs N psql clients over TLS at once, each a heavy TPC-H query; reports how many matched the CLI and the
server's peak resident memory.

  clients.py <work dir> <server pid> <clients> <queries dir> <port> <ca.crt>
"""
import subprocess, sys, time, os, threading
out, pid, clients, queries_dir, port, ca = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4], sys.argv[5], sys.argv[6]
conn = f"host=localhost port={port} user=alice dbname=tpch sslmode=verify-full sslrootcert={ca}"
env = dict(os.environ, PGPASSWORD="accept-pw")
queries = ["01", "03", "09", "13", "18", "21"]
peak, stop = [0], [False]
def sample():
    while not stop[0]:
        rss = int(subprocess.run(["ps", "-o", "rss=", "-p", pid], capture_output=True, text=True).stdout.strip() or 0)
        peak[0] = max(peak[0], rss)
        time.sleep(0.1)
t = threading.Thread(target=sample); t.start()
start = time.time()
procs = [(q, subprocess.Popen(["psql", conn, "-A", "-t", "-F|", "-f", f"{queries_dir}/q{q}.sql"],
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=env))
         for q in (queries[n % len(queries)] for n in range(clients))]
ok, errors = 0, {}
for q, p in procs:
    text, _ = p.communicate(timeout=900)
    if p.returncode == 0 and text == open(f"{out}/cli/q{q}.txt").read():
        ok += 1
    else:
        key = (q, text.strip().splitlines()[-1][:160] if text.strip() else f"exit {p.returncode}")
        errors[key] = errors.get(key, 0) + 1
stop[0] = True; t.join()
print(f"   {ok} of {clients} matched the CLI in {time.time()-start:.1f} s; peak server RSS {peak[0]/1024:.0f} MiB")
for (q, message), count in sorted(errors.items()):
    print(f"     q{q} x{count}: {message}")
