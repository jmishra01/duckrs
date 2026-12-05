// Starts `pintail-notebook` on an in-memory database with a fresh notebook folder, reads the URL with the token from
// what it prints, and gives it to the tests as NOTEBOOK_URL; stops it when the tests are done.
import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

export default async function setup(): Promise<() => Promise<void>> {
  const binary = process.env.PINTAIL_NOTEBOOK_BIN ?? resolve(dirname(fileURLToPath(import.meta.url)), '../../../../target/debug/pintail-notebook');
  const folder = mkdtempSync(join(tmpdir(), 'pintail-notebook-e2e-'));
  const server = spawn(binary, ['--no-browser', '--port', '0', '--dir', folder], { stdio: ['ignore', 'pipe', 'pipe'] });
  let printed = '';
  const url = await new Promise<string>((ok, fail) => {
    const timer = setTimeout(() => fail(new Error(`the server printed no URL in 30 s:\n${printed}`)), 30_000);
    const read = (chunk: Buffer) => {
      printed += chunk.toString();
      const found = /http:\/\/127\.0\.0\.1:\d+\/\?token=[0-9a-f]+/.exec(printed);
      if (found) {
        clearTimeout(timer);
        ok(found[0]);
      }
    };
    server.stdout.on('data', read);
    server.stderr.on('data', read);
    server.on('error', (e) => fail(new Error(`cannot start ${binary}: ${e.message}`)));
    server.on('exit', (code) => fail(new Error(`the server stopped (${code}):\n${printed}`)));
  });
  process.env.NOTEBOOK_URL = url;
  process.env.NOTEBOOK_DIR = folder;
  return async () => {
    server.kill();
    rmSync(folder, { recursive: true, force: true });
  };
}
