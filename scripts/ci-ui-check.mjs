#!/usr/bin/env node
/**
 * Zero-dependency static integrity checks for VibeBar's frontend & Tauri contract:
 *   1. Version parity across src-tauri/Cargo.toml and src-tauri/tauri.conf.json
 *   2. Syntax check (`node --check`) for all ui/*.js files
 *   3. Local asset existence for relative src/href links in ui/*.html
 *   4. I18N en/zh key & value-type parity in ui/app.js
 *   5. Unconditional `$("id")` DOM references in ui/app.js, hover.js, toast.js
 *   6. Tauri `invoke("cmd")` parity against `tauri::generate_handler![...]` in src-tauri/src/lib.rs
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const UI_DIR = path.join(ROOT, "ui");
const TAURI_DIR = path.join(ROOT, "src-tauri");

const failures = [];
const passes = [];

function pass(label) {
  passes.push(label);
  console.log(`  [PASS] ${label}`);
}

function fail(label, details) {
  failures.push({ label, details });
  console.error(`  [FAIL] ${label}`);
  if (details) {
    for (const line of String(details).split("\n")) {
      console.error(`         ${line}`);
    }
  }
}

function checkVersionParity() {
  const conf = JSON.parse(
    fs.readFileSync(path.join(TAURI_DIR, "tauri.conf.json"), "utf8"),
  );
  const cargoText = fs.readFileSync(path.join(TAURI_DIR, "Cargo.toml"), "utf8");
  const pkgMatch = cargoText.match(/^\[package\][\s\S]*?^version\s*=\s*"([^"]+)"/m);
  if (!pkgMatch) {
    fail("Version parity", "Could not parse [package] version in src-tauri/Cargo.toml");
    return;
  }
  const confVer = String(conf.version || "").trim();
  const cargoVer = pkgMatch[1].trim();
  if (confVer !== cargoVer) {
    fail(
      "Version parity",
      `tauri.conf.json (${confVer}) !== Cargo.toml (${cargoVer})`,
    );
    return;
  }
  pass(`Version parity (v${confVer})`);
}

function checkJsSyntax() {
  const jsFiles = fs
    .readdirSync(UI_DIR)
    .filter((f) => f.endsWith(".js"))
    .sort();
  let ok = true;
  for (const file of jsFiles) {
    const abs = path.join(UI_DIR, file);
    try {
      execFileSync(process.execPath, ["--check", abs], { stdio: "pipe" });
    } catch (err) {
      ok = false;
      fail(
        `JS syntax (${file})`,
        err.stderr?.toString("utf8") || err.message,
      );
    }
  }
  if (ok) {
    pass(`JS syntax (${jsFiles.join(", ")})`);
  }
}

function checkHtmlAssets() {
  const htmlFiles = fs
    .readdirSync(UI_DIR)
    .filter((f) => f.endsWith(".html"))
    .sort();
  const missing = [];
  let checked = 0;

  for (const file of htmlFiles) {
    const html = fs.readFileSync(path.join(UI_DIR, file), "utf8");
    const attrRe = /(?:src|href)="(\.[^"]+)"/g;
    let m;
    while ((m = attrRe.exec(html)) !== null) {
      const rel = m[1].split(/[?#]/)[0];
      const abs = path.resolve(UI_DIR, rel);
      checked += 1;
      if (!fs.existsSync(abs)) {
        missing.push(`${file}: ${rel}`);
      }
    }
  }

  if (missing.length) {
    fail("HTML local asset references", missing.join("\n"));
  } else {
    pass(`HTML local asset references (${checked} links across ${htmlFiles.length} pages)`);
  }
}

function extractBalancedObject(source, anchor) {
  const startIdx = source.indexOf(anchor);
  if (startIdx < 0) return null;
  const openIdx = source.indexOf("{", startIdx);
  if (openIdx < 0) return null;

  let depth = 0;
  let inSingle = false;
  let inDouble = false;
  let inTemplate = false;
  let inLineComment = false;
  let inBlockComment = false;
  let escaped = false;

  for (let i = openIdx; i < source.length; i++) {
    const ch = source[i];
    const next = source[i + 1];

    if (inLineComment) {
      if (ch === "\n") inLineComment = false;
      continue;
    }
    if (inBlockComment) {
      if (ch === "*" && next === "/") {
        inBlockComment = false;
        i += 1;
      }
      continue;
    }
    if (inSingle) {
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === "'") {
        inSingle = false;
      }
      continue;
    }
    if (inDouble) {
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === '"') {
        inDouble = false;
      }
      continue;
    }
    if (inTemplate) {
      if (escaped) {
        escaped = false;
      } else if (ch === "\\") {
        escaped = true;
      } else if (ch === "`") {
        inTemplate = false;
      }
      continue;
    }

    if (ch === "/" && next === "/") {
      inLineComment = true;
      i += 1;
      continue;
    }
    if (ch === "/" && next === "*") {
      inBlockComment = true;
      i += 1;
      continue;
    }
    if (ch === "'") {
      inSingle = true;
      continue;
    }
    if (ch === '"') {
      inDouble = true;
      continue;
    }
    if (ch === "`") {
      inTemplate = true;
      continue;
    }
    if (ch === "{") {
      depth += 1;
    } else if (ch === "}") {
      depth -= 1;
      if (depth === 0) {
        return source.slice(openIdx, i + 1);
      }
    }
  }
  return null;
}

function checkI18nParity() {
  const appJs = fs.readFileSync(path.join(UI_DIR, "app.js"), "utf8");
  const objText = extractBalancedObject(appJs, "const I18N =");
  if (!objText) {
    fail("I18N en/zh parity", "Could not locate `const I18N = { ... }` in ui/app.js");
    return;
  }

  let i18n;
  try {
    i18n = vm.runInNewContext(`(${objText})`, {}, { timeout: 1000 });
  } catch (err) {
    fail("I18N en/zh parity", `Failed to evaluate I18N object: ${err.message}`);
    return;
  }

  const enKeys = new Set(Object.keys(i18n.en || {}));
  const zhKeys = new Set(Object.keys(i18n.zh || {}));
  const issues = [];

  for (const k of enKeys) {
    if (!zhKeys.has(k)) {
      issues.push(`Missing in I18N.zh: ${k}`);
    } else if (typeof i18n.en[k] !== typeof i18n.zh[k]) {
      issues.push(
        `Type mismatch for "${k}": en=${typeof i18n.en[k]} vs zh=${typeof i18n.zh[k]}`,
      );
    }
  }
  for (const k of zhKeys) {
    if (!enKeys.has(k)) {
      issues.push(`Missing in I18N.en: ${k}`);
    }
  }

  if (issues.length) {
    fail("I18N en/zh parity", issues.join("\n"));
  } else {
    pass(`I18N en/zh parity (${enKeys.size} keys matched with identical types)`);
  }
}

function collectDeclaredIds(text) {
  const ids = new Set();
  const re = /\bid="([A-Za-z0-9_-]+)"/g;
  let m;
  while ((m = re.exec(text)) !== null) {
    ids.add(m[1]);
  }
  return ids;
}

function checkDomIdReferences() {
  const pairs = [
    ["index.html", "app.js"],
    ["hover.html", "hover.js"],
    ["toast.html", "toast.js"],
  ];

  const missing = [];
  let totalChecked = 0;

  for (const [htmlFile, jsFile] of pairs) {
    const html = fs.readFileSync(path.join(UI_DIR, htmlFile), "utf8");
    const js = fs.readFileSync(path.join(UI_DIR, jsFile), "utf8");
    const declared = collectDeclaredIds(html);
    for (const dynId of collectDeclaredIds(js)) {
      declared.add(dynId);
    }

    // Check unconditional dereferences like `$("id").prop` or `getElementById("id").prop`
    // (skip optional chaining `?.` which explicitly guards nullable elements).
    const derefRe = /(?:\$|getElementById)\(\s*["']([A-Za-z0-9_-]+)["']\s*\)\.(?!\?)/g;
    let m;
    const seen = new Set();
    while ((m = derefRe.exec(js)) !== null) {
      const id = m[1];
      if (seen.has(id)) continue;
      seen.add(id);
      totalChecked += 1;
      if (!declared.has(id)) {
        missing.push(`${jsFile} unconditionally dereferences missing #${id} (not in ${htmlFile})`);
      }
    }
  }

  if (missing.length) {
    fail("DOM ID reference integrity", missing.join("\n"));
  } else {
    pass(`DOM ID reference integrity (${totalChecked} unconditional IDs verified)`);
  }
}

function checkTauriCommandParity() {
  const libRs = fs.readFileSync(path.join(TAURI_DIR, "src", "lib.rs"), "utf8");
  const handlerMatch = libRs.match(/tauri::generate_handler!\[([\s\S]*?)\]/);
  if (!handlerMatch) {
    fail("Tauri IPC command parity", "Could not find tauri::generate_handler![...] in src-tauri/src/lib.rs");
    return;
  }

  const registered = new Set(
    handlerMatch[1]
      .split(",")
      .map((s) => s.replace(/\/\/.*$/gm, "").trim())
      .filter(Boolean)
      .map((s) => s.split("::").pop().trim()),
  );

  const jsFiles = fs
    .readdirSync(UI_DIR)
    .filter((f) => f.endsWith(".js"))
    .sort();

  const missing = [];
  const invoked = new Set();
  for (const file of jsFiles) {
    const js = fs.readFileSync(path.join(UI_DIR, file), "utf8");
    const re = /\binvoke\(\s*["']([a-z0-9_]+)["']/g;
    let m;
    while ((m = re.exec(js)) !== null) {
      const cmd = m[1];
      invoked.add(cmd);
      if (!registered.has(cmd)) {
        missing.push(`${file} calls invoke("${cmd}") which is not registered in generate_handler!`);
      }
    }
  }

  if (missing.length) {
    fail("Tauri IPC command parity", missing.join("\n"));
  } else {
    pass(`Tauri IPC command parity (${invoked.size} frontend commands verified against ${registered.size} Rust handlers)`);
  }
}

console.log("Running VibeBar static UI & contract checks...");
checkVersionParity();
checkJsSyntax();
checkHtmlAssets();
checkI18nParity();
checkDomIdReferences();
checkTauriCommandParity();

console.log(
  `\nSummary: ${passes.length} passed, ${failures.length} failed.`,
);
if (failures.length > 0) {
  process.exit(1);
}
