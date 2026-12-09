// Runs Rust test programs, built for wasm32-unknown-unknown, in headless Chrome.
// Usage: node tools/web-test.mjs <cargo test arguments>
// Needs Node 20 or later, and Chrome. Set CHROME if it is not called google-chrome.
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, join } from 'node:path';

const run = (program, args) =>
  execFileSync(program, args, { encoding: 'utf8', maxBuffer: 2 ** 30, stdio: ['ignore', 'pipe', 'inherit'] });

const built = run('cargo', [
  'test', '--no-run', '--release', '--target', 'wasm32-unknown-unknown', '--message-format=json-render-diagnostics',
  ...process.argv.slice(2),
]);
const programs = built.split('\n').filter(Boolean).map((line) => JSON.parse(line).executable).filter(Boolean);
if (!programs.length) throw new Error('no test programs were built');

// A failed test panics, which stops the program with an error. Each page holds its program, so no server is needed.
const page = (wasm) => `<!doctype html><pre id="out">did not finish</pre><script>
  const out = document.getElementById('out');
  try {
    const bytes = Uint8Array.from(atob('${wasm}'), (c) => c.charCodeAt(0));
    const code = new WebAssembly.Instance(new WebAssembly.Module(bytes)).exports.main(0, 0);
    out.textContent = code === 0 ? 'passed' : 'failed with code ' + code;
  } catch (error) {
    out.textContent = 'failed: ' + error;
  }
</script>`;

let failed = false;
const folder = mkdtempSync(join(tmpdir(), 'web-test-'));
try {
  for (const program of programs) {
    const file = join(folder, 'index.html');
    writeFileSync(file, page(readFileSync(program, 'base64')));
    const dom = run(process.env.CHROME ?? 'google-chrome', [
      '--headless=new', '--no-first-run', '--disable-extensions', '--log-level=3',
      `--user-data-dir=${join(folder, 'chrome')}`, '--timeout=300000', '--dump-dom', `file://${file}`,
    ]);
    const result = /<pre id="out">([^<]*)/.exec(dom)?.[1] ?? 'no result';
    console.log(`${basename(program, '.wasm').replace(/-[0-9a-f]+$/, '')}: ${result}`);
    failed ||= result !== 'passed';
  }
} finally {
  rmSync(folder, { recursive: true, force: true, maxRetries: 5 });
}
process.exitCode = failed ? 1 : 0;
