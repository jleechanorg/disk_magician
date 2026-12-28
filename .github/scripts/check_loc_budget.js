"use strict";

const { execFileSync } = require("node:child_process");
const { extname } = require("node:path").posix;
const suffixes = new Set(".bash .c .cc .cpp .cs .go .h .hpp .java .js .jsx .kt .m .mm .php .pl .py .rb .rs .sh .swift .ts .tsx .vue".split(" "));
const excluded = new Set(".git .venv __pycache__ build dist docs evidence findings_wiki node_modules roadmap target test tests testing vendor".split(" "));

// Advisory per-subsystem Rust production LOC budgets (sum = 25,000; non-blocking).
const SUBSYSTEMS = [
  {
    name: "scratch-sweep-tx",
    limit: 6500,
    files: [
      "rust/src/scratch_expired.rs",
      "rust/src/scratch_target.rs",
      "rust/src/scratch_file_transaction.rs",
      "rust/src/scratch_sweep.rs",
      "rust/src/scratch_manifest.rs",
      "rust/src/scratch_recovery.rs",
      "rust/src/expired_report.rs",
    ],
  },
  {
    name: "scratch-leases-runs",
    limit: 4500,
    files: [
      "rust/src/scratch_lease.rs",
      "rust/src/scratch_index.rs",
      "rust/src/scratch_index_cli.rs",
      "rust/src/scratch_dir.rs",
      "rust/src/managed_run.rs",
      "rust/src/run_admission.rs",
      "rust/src/run_supervisor.rs",
      "rust/src/run_handoff.rs",
      "rust/src/run_hold.rs",
      "rust/src/evidence_holds.rs",
    ],
  },
  {
    name: "preview-scan-discovery",
    limit: 4000,
    files: [
      "rust/src/preview.rs",
      "rust/src/preview_scopes.rs",
      "rust/src/scan.rs",
      "rust/src/frontier.rs",
      "rust/src/artifact_discovery.rs",
      "rust/src/artifact_batch.rs",
      "rust/src/reclaim_report.rs",
    ],
  },
  {
    name: "cleaners-worktree-session",
    limit: 3000,
    files: [
      "rust/src/session_prune.rs",
      "rust/src/worktree_hygiene.rs",
      "rust/src/worktree_hygiene/create.rs",
      "rust/src/home_godot_cache.rs",
      "rust/src/git_temp_packs.rs",
    ],
  },
  {
    name: "health-history-state",
    limit: 4200,
    files: [
      "rust/src/cleanup_health.rs",
      "rust/src/history.rs",
      "rust/src/status.rs",
      "rust/src/state_publish.rs",
      "rust/src/state_commit.rs",
      "rust/src/growth.rs",
      "rust/src/job_receipt.rs",
      "rust/src/recorder.rs",
      "rust/src/snapshot.rs",
    ],
  },
  {
    name: "volumes",
    limit: 1300,
    files: [
      "rust/src/volume_macos.rs",
      "rust/src/volume_linux.rs",
      "rust/src/volume_config.rs",
    ],
  },
  {
    name: "cli-core",
    limit: 1500,
    files: [
      "rust/src/main.rs",
      "rust/src/lib.rs",
      "rust/src/time_windows.rs",
    ],
  },
];

const FILE_TO_SUBSYSTEM = new Map();
for (const subsystem of SUBSYSTEMS) {
  for (const file of subsystem.files) FILE_TO_SUBSYSTEM.set(file, subsystem.name);
}

function subsystemFor(path) {
  return FILE_TO_SUBSYSTEM.get(path) || "cli-core";
}

function git(args, input) {
  return execFileSync("git", args, { input, maxBuffer: 32 * 1024 * 1024 });
}

function measure(revision) {
  const records = git(["ls-tree", "-rz", "--full-tree", revision]).toString().split("\0");
  const sources = [];
  for (const record of records) {
    if (!record) continue;
    const tab = record.indexOf("\t");
    const [mode, type, oid] = record.slice(0, tab).split(" ");
    const path = record.slice(tab + 1);
    const parts = path.toLowerCase().split("/");
    const filename = parts.pop();
    if (type !== "blob" || !["100644", "100755"].includes(mode) ||
        !suffixes.has(extname(filename)) || parts[0] === ".github" ||
        parts.some(part => excluded.has(part)) || path.startsWith("src/disk_magician/") ||
        /(?:^test_|_test\.|\.test\.|\.spec\.)/.test(filename)) continue;
    sources.push({ path, oid, rust: path.startsWith("rust/") && path.endsWith(".rs") });
  }

  const subsystems = Object.fromEntries(SUBSYSTEMS.map(s => [s.name, 0]));
  const counts = { rust: 0, legacy: 0, subsystems };
  if (!sources.length) return counts;
  const blobs = git(["cat-file", "--batch"], sources.map(source => source.oid + "\n").join(""));
  let cursor = 0;
  for (const source of sources) {
    const end = blobs.indexOf(10, cursor);
    if (end < 0) throw new Error("truncated Git blob header");
    const [oid, type, bytes] = blobs.subarray(cursor, end).toString().split(" ");
    const size = Number(bytes);
    cursor = end + 1;
    if (oid !== source.oid || type !== "blob" || !Number.isSafeInteger(size) ||
        size < 0 || blobs[cursor + size] !== 10) throw new Error("invalid Git blob");
    const data = blobs.subarray(cursor, cursor + size);
    cursor += size + 1;
    if (data.includes(0)) continue;
    let lines = data.length && data[data.length - 1] !== 10 ? 1 : 0;
    for (const byte of data) if (byte === 10) lines++;
    // Rust comment-only lines (including doc comments) are documentation, not production code.
    if (source.rust) {
      lines -= data.toString().split("\n").filter(line => line.trimStart().startsWith("//")).length;
      counts.subsystems[subsystemFor(source.path)] += lines;
    }
    counts[source.rust ? "rust" : "legacy"] += lines;
  }
  return counts;
}

try {
  const [base, head, rustLimitArg, legacyLimitArg] = process.argv.slice(2);
  const rustLimit = Number(rustLimitArg);
  const legacyLimit = Number(legacyLimitArg);
  if (!base || !head || !Number.isSafeInteger(rustLimit) || rustLimit < 0 ||
      !Number.isSafeInteger(legacyLimit) || legacyLimit < 0) {
    throw new Error("expected base, head and nonnegative integer limits");
  }
  const mergeBase = git(["merge-base", base, head]).toString().trim();
  const before = measure(mergeBase);
  const after = measure(head);
  const delta = after.legacy - before.legacy;
  console.log("Rust production LOC: " + after.rust + " / " + rustLimit);
  console.log("Rust subsystem LOC (advisory, non-blocking):");
  for (const { name, limit } of SUBSYSTEMS) {
    const used = after.subsystems[name] || 0;
    const status = used > limit ? "ADVISORY OVER +" + (used - limit) : "OK";
    console.log("  " + name + ": " + used + " / " + limit + " [" + status + "]");
  }
  console.log("Legacy production net delta: " + delta + " / +" + legacyLimit);
  if (process.env.NET_PROD_LIMIT) {
    const total = delta + after.rust - before.rust;
    console.log("Total production net delta: " + total + " / +" + process.env.NET_PROD_LIMIT);
    if (total > Number(process.env.NET_PROD_LIMIT)) throw new Error("Production net growth exceeded");
  }
  if (after.rust > rustLimit || delta > legacyLimit) throw new Error("LOC budget exceeded");
} catch (error) {
  console.error("LOC budget: " + error.message);
  process.exitCode = 1;
}
