import { readdir, readFile, stat, writeFile } from "node:fs/promises";
import { join, extname } from "node:path";
import { brotliCompress, constants, gzip } from "node:zlib";
import { promisify } from "node:util";

const gzipAsync = promisify(gzip);
const brotliAsync = promisify(brotliCompress);
const EXTS = new Set([".js", ".mjs", ".css", ".html", ".svg", ".json", ".wasm"]);
const MIN_BYTES = 4096;

async function walk(dir, out = []) {
  const entries = await readdir(dir, { withFileTypes: true });
  for (const e of entries) {
    const full = join(dir, e.name);
    if (e.isDirectory()) {
      await walk(full, out);
    } else if (EXTS.has(extname(e.name))) {
      out.push(full);
    }
  }
  return out;
}

const distDir = join(process.cwd(), "dist");
const files = await walk(distDir);
const t0 = Date.now();
let count = 0;
let rawTotal = 0;
let brTotal = 0;
let gzTotal = 0;

const CONCURRENCY = 12;
let cursor = 0;

async function worker() {
  while (cursor < files.length) {
    const file = files[cursor++];
    const info = await stat(file);
    if (info.size < MIN_BYTES) continue;
    const buf = await readFile(file);
    const isText = extname(file) !== ".wasm";
    const [gzBuf, brBuf] = await Promise.all([
      gzipAsync(buf, { level: 6 }),
      brotliAsync(buf, {
        params: {
          [constants.BROTLI_PARAM_MODE]: isText
            ? constants.BROTLI_MODE_TEXT
            : constants.BROTLI_MODE_GENERIC,
          [constants.BROTLI_PARAM_QUALITY]: buf.length > 2_000_000 ? 6 : 7,
        },
      }),
    ]);
    await Promise.all([
      writeFile(file + ".gz", gzBuf),
      writeFile(file + ".br", brBuf),
    ]);
    count++;
    rawTotal += buf.length;
    gzTotal += gzBuf.length;
    brTotal += brBuf.length;
  }
}

await Promise.all(Array.from({ length: CONCURRENCY }, () => worker()));
const elapsed = ((Date.now() - t0) / 1000).toFixed(2);
const mb = (n) => (n / 1024 / 1024).toFixed(2) + " MB";
console.log(
  `Precompressed ${count} files in ${elapsed}s: raw ${mb(rawTotal)} -> gz ${mb(gzTotal)} / br ${mb(brTotal)}`,
);
