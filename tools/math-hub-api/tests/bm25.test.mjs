import assert from "node:assert/strict";
import test from "node:test";
import { buildBm25, scoreBm25, tokenize } from "../src/bm25.js";

test("tokenize keeps Lean names and hyphenated status, and also their pieces", () => {
  const tokens = tokenize("EuclideanGeometry.dist_sq statement-only Q11518");
  assert.ok(tokens.includes("euclideangeometry.dist_sq"));
  assert.ok(tokens.includes("euclideangeometry"));
  assert.ok(tokens.includes("dist"));
  assert.ok(tokens.includes("statement-only"));
  assert.ok(tokens.includes("statement"));
  assert.ok(tokens.includes("only"));
  assert.ok(tokens.includes("q11518"));
});

test("bm25 ranks a repeated rare term above a single occurrence and ignores misses", () => {
  const index = buildBm25([
    { id: "a", tf: new Map([["pythagorean", 1], ["theorem", 1]]), len: 2 },
    { id: "b", tf: new Map([["pythagorean", 3], ["theorem", 1]]), len: 4 },
    { id: "c", tf: new Map([["triples", 1]]), len: 1 },
  ]);
  const scores = scoreBm25(index, tokenize("Pythagorean"));
  assert.ok(scores.get("b") > scores.get("a"));
  assert.equal(scores.has("c"), false);
});

test("a term that appears in every document is not required to outrank a rare term's document", () => {
  const docs = [
    { id: "rare", tf: new Map([["quotsound", 1]]), len: 1 },
    { id: "t1", tf: new Map([["theorem", 1]]), len: 1 },
    { id: "t2", tf: new Map([["theorem", 1]]), len: 1 },
    { id: "t3", tf: new Map([["theorem", 1]]), len: 1 },
    { id: "t4", tf: new Map([["theorem", 1]]), len: 1 },
  ];
  const index = buildBm25(docs);
  const rare = scoreBm25(index, ["quotsound"]);
  const common = scoreBm25(index, ["theorem"]);
  assert.equal(rare.size, 1);
  assert.ok(rare.get("rare") > common.get("t1"));
});
