#!/usr/bin/env node
// Enforce the browser bundle budget and always name the artifact measured.
import { readFile, stat } from "node:fs/promises";
import { gzipSync } from "node:zlib";

const path = process.argv[2];
if (!path) throw new Error("usage: wasm-size.mjs PATH");
const raw = (await stat(path)).size;
const gzip = gzipSync(await readFile(path), { level: 9 }).length;
const kib = (bytes) => `${(bytes / 1024).toFixed(1)} KiB`;
console.log(`wasm: ${path}`);
console.log(`wasm: raw ${raw} bytes (${kib(raw)}), gzip ${gzip} bytes (${kib(gzip)})`);
if (raw > 1024 * 1024) throw new Error(`wasm raw ${raw} exceeds 1 MiB`);
if (gzip > 350 * 1024) throw new Error(`wasm gzip ${gzip} exceeds 350 KiB`);
