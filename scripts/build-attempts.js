#!/usr/bin/env node
// Producer adapter. Only diskm's normal sweep may remove any attempt.
"use strict";
const fs = require("node:fs");
const path = require("node:path");
const { execFileSync } = require("node:child_process");
const assert = require("node:assert/strict");

const [action, name, ...args] = process.argv.slice(2);
assert(name && ["preview", "record", "finish"].includes(action) && args.length &&
  (action === "finish" ? args.length === 1 : args.length % 2 === 0),
  "usage: build-attempts.js preview|record SERIES OUTCOME DIR [OUTCOME DIR ...] | finish SERIES PARENT");
const root = fs.realpathSync(execFileSync("diskm", ["scratch-dir"], { encoding: "utf8" }).trim());
const state = process.env.DISK_MAGICIAN_STATE_DIR || path.join(process.env.HOME, ".disk_magician_state");
const file = path.join(state, "build-attempts.json");
const dir = path.resolve(args[action === "finish" ? 0 : 1]);
const parent = action === "finish" ? dir : path.dirname(dir);
assert(parent.startsWith(root + "/") && fs.realpathSync(parent) === parent);
const parts = path.relative(root, parent).split("/");
assert(!parts.includes("evidence") && parts.every(s => !s.startsWith(".")));
if (parts[0] === "runs") assert(parts.length >= 4, "expected a series inside a Scratch run");
assert(path.isAbsolute(state) && fs.realpathSync(state) === state && !file.startsWith(root + "/"));
process.umask(0o077);
const write = action !== "preview";
// Use the OS-backed SQLite writer lock so a killed recorder can't strand
// subsequent builds. No attempt metadata is stored in the lock file.
const lock = write && new (require("node:sqlite").DatabaseSync)(file + ".lock.sqlite3");
try {
  if (write) lock.exec("BEGIN IMMEDIATE");
  const info = fs.lstatSync(file, { throwIfNoEntry: false });
  if (info) assert(info.isFile() && info.uid === process.getuid() && !(info.mode & 0o022));
  const groups = info ? JSON.parse(fs.readFileSync(file, "utf8")) : [];
  const mine = groups.filter(g => g.some(a => a.series === name && path.dirname(a.path) === parent));
  assert(mine.length <= 1, "ambiguous series");
  const series = mine[0] || [];
  if (action === "finish") {
    assert(mine.length, "unknown series");
    groups.splice(groups.indexOf(series), 1);
  } else {
    if (!mine.length) groups.push(series);
    while (args.length) {
      const outcome = args.shift();
      const p = path.resolve(args.shift());
      assert(["active", "evidence", "success", "failed"].includes(outcome));
      assert(path.dirname(p) === parent && fs.realpathSync(p) === p);
      assert(!path.basename(p).startsWith(".") && path.basename(p) !== "evidence");
      const info = fs.lstatSync(p);
      const { dev, ino, uid } = info;
      assert(info.isDirectory() && uid === process.getuid() &&
        dev === fs.statSync(root).dev && Number.isSafeInteger(ino));
      // An inode can be recycled after removal. Only forget a superseded
      // entry when the same inode is now at a different path.
      for (const group of groups) {
        const last = group.findLastIndex(a => a.outcome === "success");
        const reuse = group.findIndex(a => a.dev === dev && a.ino === ino && a.path !== p);
        if (reuse >= 0 && reuse < last && ["success", "failed"].includes(group[reuse].outcome)
            && !fs.lstatSync(group[reuse].path, { throwIfNoEntry: false })) group.splice(reuse, 1);
      }
      for (const a of groups.flat()) {
        assert(!p.startsWith(a.path + "/") && !a.path.startsWith(p + "/"), "overlapping attempts");
        if (a.path === p || (a.dev === dev && a.ino === ino))
          assert(series.includes(a) && a.path === p, "already enrolled elsewhere");
      }
      const i = series.findIndex(a => a.path === p);
      if (i >= 0) {
        const old = series[i];
        assert(old.dev === dev && old.ino === ino, "attempt path reused");
        if (old.outcome === outcome) continue;
        assert(old.outcome === "active" || outcome === "evidence", "completed attempt is immutable");
        series.splice(i, 1);
      }
      series.push({ path: p, dev, ino, outcome, series: name });
    }
  }
  if (write) {
    const tmp = file + ".next";
    const leftover = fs.lstatSync(tmp, { throwIfNoEntry: false });
    if (leftover) assert(leftover.isFile() && leftover.uid === process.getuid() && leftover.nlink === 1);
    const { O_NOFOLLOW, O_WRONLY, O_CREAT, O_TRUNC } = fs.constants;
    fs.writeFileSync(tmp, JSON.stringify(groups) + "\n", {
      flag: O_NOFOLLOW | O_WRONLY | O_CREAT | O_TRUNC, mode: 0o600, flush: true
    });
    fs.chmodSync(tmp, 0o600);
    fs.renameSync(tmp, file);
  }
  console.log(JSON.stringify({ action, parent, attempts: action === "finish" ? [] : series }));
} finally {
  if (write) lock.close();
}
