"use strict";
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { spawnSync } = require("node:child_process");
const { tmpdir } = require("node:os");

test("record, preview and finish manage only one series at a time", () => {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(tmpdir(), "diskm-attempt-test-")));
  const scratch = path.join(dir, "scratch");
  const state = path.join(dir, "state");
  fs.mkdirSync(state);
  const adapter = path.resolve(__dirname, "../build-attempts.js");
  fs.writeFileSync(path.join(dir, "diskm"), '#!/bin/sh\ntest "$1" = scratch-dir || exit 1\necho "$TEST_ROOT"\n', { mode: 0o700 });
  const invoke = (...args) => spawnSync(process.execPath, [adapter, ...args], {
    env: { ...process.env, TEST_ROOT: scratch, DISK_MAGICIAN_STATE_DIR: state,
      PATH: dir + path.delimiter + process.env.PATH }, encoding: "utf8" });
  const ok = (...args) => {
    const r = invoke(...args);
    assert.equal(r.status, 0, r.stderr);
  };
  const parent = path.join(scratch, "live job");
  const [old, next, proof] = ["previous", "new", "proof"].map(n => {
    const target = path.join(parent, n);
    fs.mkdirSync(target, { recursive: true });
    return target;
  });
  const file = path.join(state, "build-attempts.json");
  const read = () => JSON.parse(fs.readFileSync(file));
  ok("preview", "ios", "success", old);
  assert.equal(fs.existsSync(file), false);
  ok("record", "ios", "success", old, "active", next);
  ok("record", "mac", "evidence", proof);
  ok("record", "ios", "success", next);
  ok("record", "ios", "success", old);
  assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  assert.deepEqual(read()[0].map(x => x.path), [old, next]);
  const previous = read();
  for (const p of [proof, dir, path.join(old, "nested")]) {
    if (!fs.existsSync(p)) fs.mkdirSync(p);
    assert.notEqual(invoke("record", "ios", "failed", p).status, 0);
  }
  const lock = new (require("node:sqlite").DatabaseSync)(file + ".lock.sqlite3");
  lock.exec("BEGIN IMMEDIATE");
  assert.notEqual(invoke("finish", "ios", parent).status, 0);
  lock.close();
  assert.deepEqual(read(), previous);
  // Simulate a recorder dying part-way through an update.
  fs.writeFileSync(file + ".next", "[{");
  ok("record", "ios", "success", next);
  assert.deepEqual(read(), previous);
  const reused = path.join(parent, "next-build");
  fs.mkdirSync(reused);
  const stale = read();
  stale[0][0].path = path.join(parent, "already-gone");
  stale[0][0].ino = fs.statSync(reused).ino;
  fs.writeFileSync(file, JSON.stringify(stale));
  ok("record", "ios", "active", reused);
  assert.deepEqual(read()[0].map(x => x.path), [next, reused]);
  ok("finish", "ios", parent);
  assert.deepEqual(read(), [previous[1]]);
  assert.ok([old, next, proof].every(p => fs.existsSync(p)));
});
