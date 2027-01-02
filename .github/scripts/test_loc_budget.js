"use strict";

const assert = require("node:assert/strict");
const { test } = require("node:test");
const { readFileSync } = require("node:fs");
const { LIMIT, GROWTH, POLICY, checkPolicy, checkBudget, checkRelease, measure, main } = require("./check_loc_budget");

const file = (text, mode = "100644") => ({ mode, read: () => text });
const policy = (text = POLICY) => new Map([
  ["AGENTS.md", file(text)], ["CLAUDE.md", file("AGENTS.md", "120000")],
  ["GEMINI.md", file("AGENTS.md", "120000")],
]);
const program = (rust, other) => measure(new Map([
  ["rust/src/main.rs", file("fn f() {}\n".repeat(rust))],
  ["scripts/deploy", file("echo ok\n".repeat(other), "100755")],
]));

test("one hard ceiling for Rust and scripts, regardless of growth", () => {
  assert.equal(LIMIT, 1500);
  for (const n of [1499, 1500, 1501]) {
    for (const rust of [0, 600, n]) {
      const head = program(rust, n - rust);
      assert.equal(head.total, n);
      if (n <= 1500) checkBudget(head, head);
      else assert.throws(() => checkBudget(head, head), /exceeds 1,500 by 1/);
    }
  }
});

test("250 net non-Rust lines pass and 251 fail even when Rust shrinks", () => {
  assert.equal(GROWTH, 250);
  const base = program(800, 100);
  checkBudget(program(400, 350), base);
  assert.throws(() => checkBudget(program(400, 351), base), /net growth exceeds 250/);
});

test("active sources count across languages, including nested helpers and final lines", () => {
  const files = new Map([
    ["rust/src/tests/helper.rs", file("  // comment\n\nfn f() {} // code")],
    ["scripts/run", file("one\ntwo")], ["tools/task.lua", file("a\n")],
    ["src/disk_magician/legacy.py", file("b")], ["skills/x/scripts/helper", file("c")],
    ["rust/build.rs", file("fn main() {}")], ["tools/run.md", file("#!/bin/sh", "100755")],
  ]);
  for (const name of ["archive/old.rs", ".github/tool.js", "docs/design.md", "rust/tests/a.rs",
    "scripts/tests/setup.sh", "fixtures/run", "rust/Cargo.lock"]) files.set(name, file("skip"));
  assert.deepEqual(measure(files), { rust: 3, other: 6, total: 9 });
  for (const [bad, message] of [[file("x\0"), /binary/], [file("archive/a", "120000"), /unmeasurable/]]) {
    files.set("scripts/tool", bad);
    assert.throws(() => measure(files), message);
  }
});

test("canonical policy, size boundaries and exact adapter targets", () => {
  checkPolicy(policy(POLICY + "\n".repeat(200)));
  for (const text of ["", POLICY + "\n" + POLICY, POLICY.replace("1,500", "2,000")])
    assert.throws(() => checkPolicy(policy(text)), /exactly once/);
  for (const text of [POLICY + "\n".repeat(201), POLICY + "\n" + "x".repeat(23999 - POLICY.length)])
    assert.throws(() => checkPolicy(policy(text)), /size limit/);
  assert.throws(() => checkPolicy(new Map()), /tracked regular file/);
  for (const name of ["CLAUDE.md", "GEMINI.md"]) {
    for (const link of [file("AGENTS.md"), file("../AGENTS.md", "120000")])
      assert.throws(() => checkPolicy(policy().set(name, link)), /directly symlink/);
  }
});

test("workflow runs the policy tests and the pinned checker without a limit override", () => {
  const yaml = readFileSync(".github/workflows/loc-budget.yml", "utf8");
  assert.match(yaml, /LOC_LIMIT: "1500"/);
  assert.ok(yaml.includes('node .github/scripts/test_loc_budget.js'));
  assert.ok(yaml.includes('node .github/scripts/check_loc_budget.js "$BASE_SHA" "$HEAD_SHA"'));
  assert.throws(() => main(["HEAD", "HEAD", "25000", "250"]), /usage/);
});

test("an under-budget shim is not an independent release", () => {
  for (const [path, text] of [
    ["rust/src/main.rs", 'option_env!("DISKM_HOST_OPERATIONS")'],
    ["scripts/install", 'read("operations_revision")'],
    ["rust/Cargo.toml", 'path = "../archive/rust"'],
    ["tools/start", 'exec archive/scripts/deploy_native.sh'],
  ]) {
    const dependencies = [];
    checkBudget(measure(new Map([[path, file(text)]]), dependencies), program(0, 0));
    assert.throws(() => checkRelease(dependencies), /deployment blocked/);
  }
  const dependencies = [];
  measure(new Map([["archive/rust/src/main.rs", file("DISKM_HOST_OPERATIONS")],
    ["rust/src/main.rs", file("fn main() {}")]]), dependencies);
  checkRelease(dependencies);
});
