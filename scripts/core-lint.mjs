#!/usr/bin/env node
// The portable core may not call the host, even where wasm32-unknown-unknown
// would compile the call and trap only at runtime.
import { readFile, readdir } from "node:fs/promises";
import { join } from "node:path";

// `std::time::Duration` is a plain value and stays allowed: only clock reads
// and the host's own facilities are the core's to refuse.
const forbidden =
  /\b(?:std::(?:fs|net|thread|process)|std::time::(?:Instant|SystemTime|UNIX_EPOCH)|Instant::now|SystemTime::now|libc|std::env::var)\b/;

export function scan(source) {
  const found = [];
  for (const [index, line] of source.split("\n").entries()) {
    const code = line.trimStart();
    if (code.startsWith("//")) continue;
    const match = forbidden.exec(line);
    if (match) found.push({ line: index + 1, token: match[0], text: line.trim() });
  }
  return found;
}

async function files(dir) {
  const out = [];
  for (const entry of await readdir(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) out.push(...(await files(path)));
    else if (entry.name.endsWith(".rs")) out.push(path);
  }
  return out;
}

const fixtures = [
  ["use std::fs;\n", "std::fs"],
  ["let now = std::time::Instant::now();\n", "std::time::Instant"],
  ["let wait = std::time::Duration::from_secs(1);\n", null],
  ["let wait = core::time::Duration::from_millis(5);\n", null],
  ["let cwd = std::env::var(\"HOME\");\n", "std::env::var"],
  ["let date = libc::localtime_r(&time, &mut tm);\n", "libc"],
  ["// std::fs is named in a comment, not called\n", null],
];

if (process.argv.includes("--self-test")) {
  for (const [source, expected] of fixtures) {
    const got = scan(source)[0]?.token ?? null;
    if (got !== expected) throw new Error(`core-lint self-test: ${source.trim()} gave ${got}`);
  }
  console.log("core-lint: fixtures pass");
  process.exit(0);
}

const root = process.argv[2];
if (!root) throw new Error("usage: core-lint.mjs DIR");
let bad = 0;
for (const path of await files(root)) {
  for (const hit of scan(await readFile(path, "utf8"))) {
    console.error(`${path}:${hit.line}: ${hit.token}: ${hit.text}`);
    bad += 1;
  }
}
if (bad) process.exit(1);
console.log(`core-lint: ${root} has no host calls`);
