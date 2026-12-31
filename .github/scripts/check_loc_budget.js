"use strict";

const { execFileSync } = require("node:child_process");

// AGENTS.md, Production code budget. Workflow inputs cannot raise these limits.
const LIMIT = 1000;
const GROWTH = 250;
const POLICY = "**Hard limit: 1,000 total production LOC across all languages, including scripts.**";
const META = new Set([".gitignore", ".lfsconfig", "rust/.gitignore", "rust/Cargo.toml",
  "rust/Cargo.lock", ".agents/skills/diskm/agents/openai.yaml"]);

function included(path, mode) {
  // Count unknown languages and extensionless helpers by default. Only dedicated
  // non-production roots are exempt, never similarly named modules in rust/src.
  if (/^(archive|\.github|\.beads|docs|findings_wiki|roadmap|tests?|fixtures)\//.test(path)) return false;
  if (/^(rust|scripts)\/(tests|fixtures)\//.test(path)) return false;
  if (/^(rust\/src|scripts)\//.test(path) || mode === "100755") return true;
  return !META.has(path) && !path.endsWith(".md");
}

function lines(text, rust = false) {
  if (text.includes("\0")) throw new Error("binary production source");
  const rows = text.split("\n");
  if (rows.at(-1) === "") rows.pop();
  return rust ? rows.filter(line => !line.trimStart().startsWith("//")).length : rows.length;
}

function measure(files, dependencies = []) {
  const totals = { rust: 0, other: 0, total: 0 };
  for (const [path, file] of files) {
    const active = included(path, file.mode);
    if (!active && path !== "rust/Cargo.toml") continue;
    if (!["100644", "100755"].includes(file.mode)) throw new Error("unmeasurable source: " + path);
    const text = file.read();
    // E1: reject known predecessor wiring. The clean-host test still proves independence.
    if (/DISKM_HOST_OPERATIONS|operations_revision|operations_sha256|(?:^|[^\w])archive\/(?:rust|scripts)\b/m.test(text))
      dependencies.push(path);
    if (!active) continue;
    const rust = path.endsWith(".rs");
    const n = lines(text, rust);
    totals[rust ? "rust" : "other"] += n;
    totals.total += n;
  }
  return totals;
}

function checkPolicy(files) {
  const policy = files.get("AGENTS.md");
  if (!policy || policy.mode !== "100644") throw new Error("AGENTS.md must be a tracked regular file");
  const text = policy.read();
  if (lines(text) > 200 || Buffer.byteLength(text) >= 24000) throw new Error("AGENTS.md exceeds size limit");
  if (text.split("\n").filter(line => line === POLICY).length !== 1)
    throw new Error("AGENTS.md must state the 1,000-line rule exactly once");
  for (const name of ["CLAUDE.md", "GEMINI.md"]) {
    const link = files.get(name);
    if (link?.mode !== "120000" || link.read() !== "AGENTS.md")
      throw new Error(name + " must directly symlink to AGENTS.md");
  }
}

function checkBudget(head, base) {
  if (head.total > LIMIT) throw new Error("production LOC exceeds 1,000 by " + (head.total - LIMIT));
  if (head.other - base.other > GROWTH) throw new Error("non-Rust net growth exceeds 250");
}

function tree(revision) {
  const git = (...args) => execFileSync("git", args, { maxBuffer: 16 * 1024 * 1024 });
  const decode = bytes => new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
  const files = new Map();
  for (const entry of decode(git("ls-tree", "-rz", "--full-tree", revision)).split("\0")) {
    if (!entry) continue;
    const tab = entry.indexOf("\t");
    const [mode, , oid] = entry.slice(0, tab).split(" ");
    files.set(entry.slice(tab + 1), { mode, read: () => decode(git("cat-file", "blob", oid)) });
  }
  return files;
}

function checkRelease(dependencies) {
  if (dependencies.length)
    throw new Error("Independent deployment blocked by legacy references in " + dependencies.join(", "));
}

function main(args) {
  const release = args.length === 3 && args[2] === "--release";
  if (args.length !== 2 && !release) throw new Error("usage: check_loc_budget.js BASE HEAD [--release]");
  const files = tree(args[1]);
  const dependencies = [];
  const head = measure(files, dependencies);
  const base = measure(tree(args[0]));
  console.log("Production LOC: " + head.total + " / " + LIMIT + " (Rust " + head.rust + ", other " + head.other + ")");
  console.log("Non-Rust net change: " + (head.other - base.other) + " / +" + GROWTH);
  checkBudget(head, base);
  checkPolicy(files);
  if (process.env.LOC_LIMIT !== undefined && process.env.LOC_LIMIT !== String(LIMIT))
    throw new Error("Workflow LOC_LIMIT disagrees with AGENTS.md");
  if (release) checkRelease(dependencies);
  else if (dependencies.length) console.warn("Independent deployment blocked by legacy references in " + dependencies.join(", "));
}

if (require.main === module) {
  try { main(process.argv.slice(2)); }
  catch (error) { console.error("LOC budget: " + error.message); process.exitCode = 1; }
}

module.exports = { LIMIT, GROWTH, POLICY, checkPolicy, checkBudget, checkRelease, measure, main };
