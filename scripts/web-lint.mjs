#!/usr/bin/env node
// The page's source guard: what a session's own words must never be built by,
// and what the page may never own. A page that writes HTML, evaluates a
// string, or keeps a command list of its own fails here, not in review.
import { readFile, readdir } from "node:fs/promises";
import { join } from "node:path";

/** The page's own modules: everything a browser can execute. */
export const MODULES = (await readdir(new URL("../web/",import.meta.url))).filter(file=>file.endsWith(".mjs")&&!file.endsWith(".test.mjs"));

/**
 * Each rule is a pattern, what it forbids, and the files it applies to. A
 * session's words go through `textContent` and `setAttribute`, never through
 * a parser: an approval's command is a command.
 */
const RULES = [
  { pattern: /\binnerHTML\b/, why: "innerHTML parses a session's words as HTML", files: MODULES },
  { pattern: /\bouterHTML\b/, why: "outerHTML parses a session's words as HTML", files: MODULES },
  { pattern: /\binsertAdjacentHTML\b/, why: "insertAdjacentHTML parses a session's words as HTML", files: MODULES },
  { pattern: /\bdocument\.write\b/, why: "document.write parses a session's words as HTML", files: MODULES },
  { pattern: /\beval\s*\(/, why: "eval runs text as code", files: MODULES },
  { pattern: /\bnew\s+Function\s*\(/, why: "the Function constructor runs text as code", files: MODULES },
  { pattern: /\bsetTimeout\s*\(\s*["'`]/, why: "a string timer runs text as code", files: MODULES },
  { pattern: /\bsetAttribute\s*\(\s*["']on/, why: "an inline handler attribute is code in a string", files: MODULES },
  { pattern: /javascript:/, why: "a javascript: URL is code in a link", files: MODULES },
  // Words cannot be moved to another executable module to escape ownership.
  {pattern:/\b(?:textContent|innerText|title)\s*=\s*["'`][^"'`]*[A-Za-z][^"'`]*["'`]/,why:"visible words must be core data",files:MODULES},
  {pattern:/setAttribute\??\.?\(\s*["'](?:aria-label|aria-description|title)["']\s*,\s*["'`][^"'`]*[A-Za-z]/,why:"accessibility words must be core data",files:MODULES},
  {pattern:/\bel\(\s*["'][^"']+["']\s*,\s*["'][^"']*["']\s*,\s*["'`][^"'`]*[A-Za-z]/,why:"element words must be core data",files:MODULES},
  {pattern:/\bannounce\(\s*["'`][^"'`]*[A-Za-z]/,why:"announcements must be core data",files:MODULES},
  {pattern:/`[^`]*(?:characters copied|not sent|turn|total|more waiting)[^`]*`/,why:"page-side count or outcome formatting is a second owner",files:MODULES},
  // The command list is the core's: a page that names one has two owners.
  { pattern: /["'`]\/(session|new|name|profile|archive|delete|rewind|compact|effort)\b/, why: "a page-side command list is a second owner", files: MODULES },
];

/** Every hit in one source, as `{line, why, text}`. */
export function scan(source, file = "") {
  const found = [];
  for (const [index, line] of String(source).split("\n").entries()) {
    const code = line.trimStart();
    if (code.startsWith("//")) continue;
    for (const rule of RULES) {
      if (!rule.files.includes(file)) continue;
      if (rule.pattern.test(line)) found.push({ line: index + 1, why: rule.why, text: code });
    }
  }
  return found;
}

/**
 * A member that is a node and a function at once. `shell` builds the page's
 * elements as `const name = el(...)` and returns some of them under a method
 * of the same name: the bare name is the node, `page.name(...)` is the call.
 * Reading `page.name.something` then reads a method, not a node. A name the
 * page both builds and returns as a method is never used as a node.
 */
export function shadowed(source) {
  const text = String(source);
  const elements = new Set([...text.matchAll(/^\s*const (\w+) = el\(/gm)].map((found) => found[1]));
  const methods = new Set([...text.matchAll(/^\s+([a-zA-Z]\w*)\([^)]*\)\s*\{$/gm)].map((found) => found[1]));
  const found = [];
  for (const [index, line] of text.split("\n").entries()) {
    const code = line.trimStart();
    if (code.startsWith("//")) continue;
    for (const name of elements) {
      if (!methods.has(name)) continue;
      if (new RegExp(`\\bpage\\.${name}\\b(?!\\s*\\()`).test(line)) {
        found.push({ line: index + 1, why: `page.${name} is a method, and the node this page builds is ${name}`, text: code });
      }
    }
  }
  return found;
}

/**
 * A contrast check for the sheet's colours: relative luminance per WCAG 2.1, and
 * the ratio between two `#rrggbb` values.
 */
export function luminance(hex) {
  const value = String(hex).replace("#", "");
  const parts = [0, 2, 4].map((at) => parseInt(value.slice(at, at + 2), 16) / 255);
  const [r, g, b] = parts.map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}
export function contrast(a, b) {
  const [light, dark] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (light + 0.05) / (dark + 0.05);
}

/** The colour blocks, as the stylesheet declares them: the dark block, then the
 * one the light scheme takes. */
export function declared(sheet) {
  const halves = String(sheet).split("@media (prefers-color-scheme: light)");
  const read = (block) => {
    const value = (name) => {
      const found = new RegExp(`--lh-${name}:\\s*(#[0-9a-fA-F]{6})`).exec(block ?? "");
      return found ? found[1] : null;
    };
    return {
      fg: value("fg"),
      dim: value("dim"),
      bg: value("bg"),
      line: value("line"),
      accent: value("accent"),
      accentText: value("accent-text"),
      warn: value("warn"),
      bad: value("bad"),
      ok: value("ok"),
      focus: value("focus"),
    };
  };
  return [read(halves[0]), read(halves[1])].filter((block) => block.fg && block.bg);
}

if (process.argv.includes("--self-test")) {
  const cases = [
    // Both the visible-word and count-formatting guards apply to these lines.
    ['node.textContent = `and ${count} more waiting`;', "transport.mjs", 2],
    ['node.setAttribute("aria-label", "skip this call");', "document.mjs", 1],
    ['node.textContent = ui.labels.send;', "app.mjs", 0],
    ['node.textContent = `lh · ${state.name}`;', "app.mjs", 1],
    ['el("p", "lh-status", `${turn}/${total} tokens`);', "app.mjs", 2],
    ['node.textContent = "reconnecting; this answer is unavailable";', "transport.mjs", 1],
    ['button.textContent = "copy";', "document.mjs", 1],
    ['announce("not sent");', "composer.mjs", 1],
    ['announce(ui.announce);', "app.mjs", 0],
    ['const a = "<div>" + text + "</div>";', "app.mjs", 0],
    ['el.innerHTML = row.text;', "document.mjs", 1],
    ['el.textContent = row.text;', "document.mjs", 0],
    ['eval("1")', "app.mjs", 1],
    ['// innerHTML is named in a comment, not used', "app.mjs", 0],
    ['const list = ["/session", "/new"];', "app.mjs", 1],
    ['a.href = "javascript:alert(1)"', "document.mjs", 1],
  ];
  for (const [source, file, expected] of cases) {
    const got = scan(source, file).length;
    if (got !== expected) throw new Error(`web-lint self-test: ${source} gave ${got}`);
  }
  const shadows = [
    ['const status = el("div", "lh-status");\nconst page = {\n    status(state, note) {\n    },\n};\npage.status.replaceChildren();', 1],
    ['const status = el("div", "lh-status");\nconst page = {\n    status(state, note) {\n    },\n};\npage.status(state);', 0],
    ['const status = el("div", "lh-status");\nconst page = {\n    tokens(state, note) {\n    },\n};\npage.status.replaceChildren();', 0],
  ];
  for (const [source, expected] of shadows) {
    const got = shadowed(source).length;
    if (got !== expected) throw new Error(`web-lint self-test: ${source} gave ${got}`);
  }
  if (Math.round(contrast("#000000", "#ffffff")) !== 21) throw new Error("web-lint self-test: black on white is not 21:1");
  const sheet = ":root { --lh-fg: #e6e6e6; --lh-bg: #14161a; }\n@media (prefers-color-scheme: light) { :root { --lh-fg: #1b1d21; --lh-bg: #fafafa; } }";
  if (declared(sheet).length !== 2) throw new Error("web-lint self-test: two colour blocks are not read as two");
  if (declared(sheet.split("@media")[0]).length !== 1) throw new Error("web-lint self-test: one colour block is not read as one");
  console.log("web-lint: fixtures pass");
  process.exit(0);
}

const root = process.argv[2] ?? "web";
let bad = 0;
for (const file of MODULES) {
  const path = join(root, file);
  let source;
  try {
    source = await readFile(path, "utf8");
  } catch (error) {
    console.error(`${path}: cannot be read`);
    bad += 1;
    continue;
  }
  const hits = file === "app.mjs" ? [...scan(source, file), ...shadowed(source)] : scan(source, file);
  for (const hit of hits) {
    console.error(`${path}:${hit.line}: ${hit.why}: ${hit.text}`);
    bad += 1;
  }
}
// The sheet's own promises: body and dim text read, and a structural line
// keeps a shape on its background.
let sheet = "";
try {
  sheet = await readFile(join(root, "lh.css"), "utf8");
} catch (error) {
  console.error(`${root}/lh.css: cannot be read`);
  bad += 1;
}
// The sheet's own values, against the background they sit on: what the file
// promises is what is measured. Both schemes must be there to be measured.
const blocks = declared(sheet);
if (blocks.length < 2) {
  console.error(`${root}/lh.css: ${blocks.length} of 2 colour blocks (dark, then light) declare --lh-fg and --lh-bg`);
  bad += 1;
}
for (const [index, block] of blocks.entries()) {
  const scheme = index === 0 ? "dark" : "light";
  const pairs = [
    ["fg", "fg", 4.5],
    ["dim", "dim", 4.5],
    ["line", "line", 3],
    ["accent-text", "accentText", 4.5],
    ["warn", "warn", 4.5],
    ["bad", "bad", 4.5],
    ["ok", "ok", 4.5],
    ["focus", "focus", 3],
  ];
  for (const [name, key, least] of pairs) {
    const colour = block[key];
    if (!colour) {
      console.error(`lh.css: ${scheme} ${name} is not declared`);
      bad += 1;
      continue;
    }
    const ratio = contrast(colour, block.bg);
    if (ratio < least) {
      console.error(`lh.css: ${scheme} ${name} is ${ratio.toFixed(2)}:1, under ${least}:1`);
      bad += 1;
    }
  }
  // The accent paints lines and bands, never words: it only has to be seen.
  const accent = contrast(block.accent, block.bg);
  if (accent < 3) {
    console.error(`lh.css: ${scheme} accent is ${accent.toFixed(2)}:1, under 3:1`);
    bad += 1;
  }
}
if (bad) process.exit(1);
console.log("web-lint: the page holds its rules");
