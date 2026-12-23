import assert from "node:assert/strict";
import test from "node:test";
import { selectLegs } from "./replica-e2e.mjs";
import reattach from "../checks/372-replica-reattach.mjs";
import redial from "../checks/373-replica-redial.mjs";
import copyResume from "../checks/376-replica-copy-resume.mjs";
import savePaths from "../checks/378-latesave-save-paths.mjs";
import missingAndDrag from "../checks/379-latesave-missing-and-drag.mjs";

const KNOWN = ["one", "two", "three"];

test("an unset filter selects every leg in order", () => {
  assert.deepEqual(selectLegs("F", KNOWN, {}), KNOWN);
});

test("a filter selects the named legs in the check's order", () => {
  assert.deepEqual(selectLegs("F", KNOWN, { F: "three,one" }), ["one", "three"]);
  assert.deepEqual(selectLegs("F", KNOWN, { F: " two , " }), ["two"]);
});

test("an empty or blank filter selects nothing and throws", () => {
  for (const raw of ["", " ", ",", " , ,"]) {
    assert.throws(() => selectLegs("F", KNOWN, { F: raw }), /F=.* selects no leg; the legs are one, two, three/, JSON.stringify(raw));
  }
});

test("a filter naming an unknown leg throws and names it", () => {
  assert.throws(() => selectLegs("F", KNOWN, { F: "on" }), /selects unknown legs on; the legs are one, two, three/);
  assert.throws(() => selectLegs("F", KNOWN, { F: "one,tow,three,fuor" }), /selects unknown legs tow, fuor;/);
});

// A context that fails on first use: a check that got past its leg selection
// reaches for it and rejects with this, not with a selection error.
class Reached extends Error {}
const untouchable = new Proxy({}, {
  get(_target, key) {
    throw new Reached(`the check used ctx.${String(key)}`);
  },
});

const CHECKS = [
  { check: reattach, env: "SMOKE_372_LEGS", valid: "restart-typing-across-reload", typo: "restart" },
  { check: redial, env: "SMOKE_373_LEGS", valid: "wake", typo: "wakes" },
  { check: copyResume, env: "SMOKE_376_LEGS", valid: "c2-race", typo: "c2" },
  { check: savePaths, env: "SMOKE_378_LEGS", valid: "use-disk-text", typo: "use-disk" },
  { check: missingAndDrag, env: "SMOKE_379_LEGS", valid: "cross-window-drag", typo: "drag" },
];

async function runWith(check, env, value) {
  const before = process.env[env];
  if (value === undefined) delete process.env[env];
  else process.env[env] = value;
  try {
    await check.run(untouchable);
    return null;
  } catch (error) {
    return error;
  } finally {
    if (before === undefined) delete process.env[env];
    else process.env[env] = before;
  }
}

for (const { check, env, valid, typo } of CHECKS) {
  test(`${check.name}: an empty ${env} fails before the check starts`, async () => {
    for (const value of ["", "  ", ","]) {
      const error = await runWith(check, env, value);
      assert.ok(error && !(error instanceof Reached), `${JSON.stringify(value)} reached the check: ${error?.message}`);
      assert.match(error.message, new RegExp(`^${env}=.* selects no leg; the legs are .*${valid}`));
    }
  });

  test(`${check.name}: a mistyped ${env} fails before the check starts`, async () => {
    const error = await runWith(check, env, typo);
    assert.ok(error && !(error instanceof Reached), `${typo} reached the check: ${error?.message}`);
    assert.match(error.message, new RegExp(`selects unknown legs ${typo}; the legs are .*${valid}`));
  });

  test(`${check.name}: a valid leg beside a typo in ${env} still fails`, async () => {
    const error = await runWith(check, env, `${valid},${typo}`);
    assert.ok(error && !(error instanceof Reached), `the mixed filter reached the check: ${error?.message}`);
    assert.match(error.message, new RegExp(`selects unknown legs ${typo};`));
  });

  test(`${check.name}: a valid ${env}, or none, goes on to run the check`, async () => {
    for (const value of [valid, ` ${valid} `, undefined]) {
      const error = await runWith(check, env, value);
      assert.ok(error instanceof Reached, `${JSON.stringify(value)} did not reach the check: ${error?.message}`);
    }
  });
}
