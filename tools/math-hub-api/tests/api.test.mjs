import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import worker from "../src/index.js";
import { mscMatches, statusMatches } from "../src/corpus.js";
import { startServer, loadDir } from "../src/serve.mjs";

const FILES = ["data.json", "graph.json", "environment.json", "snippets.json"];
const REAL_AXIOMS = ["propext", "Classical.choice", "Quot.sound"];
const FAKE_SPINE = ["Inhabited", "Option", "Stream", "identity"];

async function fixtureEnv() {
  const FIXTURES = {};
  for (const name of FILES) {
    FIXTURES[name] = JSON.parse(await readFile(new URL(`../fixtures/${name}`, import.meta.url), "utf8"));
  }
  return { FIXTURES };
}

async function get(env, path, method = "GET") {
  const response = await worker.fetch(new Request(`http://math-hub.local${path}`, { method }), env);
  const text = await response.text();
  let body = null;
  if (text) body = JSON.parse(text);
  return { response, body };
}

test("msc and status filters match the corpus codes without treating 5 as 51", () => {
  assert.equal(mscMatches(["51", "51M04"], "51"), true);
  assert.equal(mscMatches(["51"], "51M04"), false);
  assert.equal(mscMatches(["51"], "5"), false);
  assert.equal(mscMatches(["5"], "5"), true);
  assert.equal(mscMatches(["11"], ""), true);
  assert.equal(statusMatches("missing", "gap"), true);
  assert.equal(statusMatches("partly", "gap"), true);
  assert.equal(statusMatches("formalized", "gap"), false);
  assert.equal(statusMatches("formalized", "formalized"), true);
  assert.equal(statusMatches("formalized", ""), true);
});

test("health reports the fixture census, pins, and coverage", async () => {
  const { response, body } = await get(await fixtureEnv(), "/api/health");
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("content-type"), "application/json; charset=utf-8");
  assert.equal(response.headers.get("access-control-allow-origin"), "*");
  assert.equal(body.ok, true);
  assert.equal(body.corpus, "math-formalization");
  assert.equal(body.counts.entries, 11);
  assert.equal(body.counts.by_status.formalized, 7);
  assert.equal(body.counts.by_status.missing, 1);
  assert.equal(body.counts.by_status["statement-only"], 2);
  assert.equal(body.counts.by_status.partly, 1);
  assert.equal(body.published.data.entries, 11);
  assert.equal(body.published.graph.dependency_unknown, 1);
  assert.equal(body.coverage.entries, 11);
  assert.equal(body.coverage.with_snippet, 1);
  assert.equal(body.coverage.with_environment, 1);
  assert.equal(body.coverage.with_axiom_closure, 1);
  assert.equal(body.coverage.dependency_unknown, 1);
  assert.equal(body.coverage.environment_concepts, 1);
  assert.equal(body.version.lean_tag, "v4.37.0-rc1");
  assert.equal(body.version.mathlib_commit, "02a839bc624a28155c9f37ede1e7945c955633f4");
  assert.equal(body.version.formal_commit, "7efc6d1bc4e8a3ade51d63269ac108058fd6f3cc");
  assert.deepEqual(body.sources, {
    "data.json": "fixtures",
    "graph.json": "fixtures",
    "environment.json": "fixtures",
    "snippets.json": "fixtures",
  });
});

test("search ranks the Pythagorean theorem ahead of the triples formula and a passing remark", async () => {
  const { response, body } = await get(await fixtureEnv(), "/api/search?q=Pythagorean");
  assert.equal(response.status, 200);
  assert.equal(body.hits[0].id, "Q11518");
  assert.equal(body.hits[0].title, "Pythagorean theorem");
  assert.equal(body.hits[0].status, "formalized");
  assert.deepEqual(body.hits[0].msc, ["51"]);
  assert.ok(body.hits[0].lean_declarations[0].includes("dist_sq_eq_dist_sq"));
  const ids = body.hits.map((hit) => hit.id);
  assert.ok(ids.indexOf("freek-23") > 0);
  assert.ok(ids.indexOf("note-pythag") > ids.indexOf("freek-23"));
  assert.ok(body.hits[0].score > body.hits.find((hit) => hit.id === "freek-23").score);
});

test("search finds a declaration name, an alias, and a Q-id, and does not treat the name-match spine as the concept text", async () => {
  const env = await fixtureEnv();
  const decl = await get(env, "/api/search?q=EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two");
  assert.equal(decl.body.hits[0].id, "Q11518");
  const alias = await get(env, "/api/search?q=Playfair");
  assert.equal(alias.body.hits[0].id, "gap-parallel");
  const qid = await get(env, "/api/search?q=q11518");
  assert.equal(qid.body.hits[0].id, "Q11518");
  const fake = await get(env, "/api/search?q=Inhabited");
  assert.equal(fake.body.hits.some((hit) => hit.id === "Q11518"), false);
});

test("search filters by status and MSC and honours limit", async () => {
  const env = await fixtureEnv();
  const missing = await get(env, "/api/search?status=missing");
  assert.deepEqual(missing.body.hits.map((hit) => hit.id), ["gap-lonely"]);
  const gap = await get(env, "/api/search?status=gap");
  assert.equal(gap.body.hits.some((hit) => hit.status === "formalized"), false);
  assert.ok(gap.body.hits.some((hit) => hit.id === "partly-class"));
  const slice = await get(env, "/api/search?msc=12");
  assert.deepEqual(slice.body.hits.map((hit) => hit.id), ["thm-c", "gap-implied", "thm-d"]);
  const limited = await get(env, "/api/search?q=Pythagorean&limit=1");
  assert.equal(limited.body.hits.length, 1);
  assert.ok(limited.body.total > 1);
  const both = await get(env, "/api/search?q=Pythagorean&status=Formalized&msc=51");
  assert.equal(both.body.hits[0].id, "Q11518");
  assert.equal(both.body.hits.some((hit) => hit.id === "freek-23"), false);
});

test("search rejects a missing query, a bad status, and a bad limit", async () => {
  const env = await fixtureEnv();
  const missing = await get(env, "/api/search");
  assert.equal(missing.response.status, 400);
  assert.equal(missing.body.error, "missing_query");
  const status = await get(env, "/api/search?q=Pythagorean&status=proved");
  assert.equal(status.response.status, 400);
  assert.equal(status.body.error, "bad_status");
  for (const limit of ["0", "51", "no", "1.5"]) {
    const bad = await get(env, `/api/search?q=Pythagorean&limit=${limit}`);
    assert.equal(bad.response.status, 400, limit);
    assert.equal(bad.body.error, "bad_limit");
  }
  const long = await get(env, `/api/search?q=${"a".repeat(257)}`);
  assert.equal(long.response.status, 400);
  assert.equal(long.body.error, "bad_query");
});

test("concept returns the record, the snippet, the real axiom closure, and the name-match spine separately", async () => {
  const { response, body } = await get(await fixtureEnv(), "/api/concept/Q11518");
  assert.equal(response.status, 200);
  assert.equal(body.record.title, "Pythagorean theorem");
  assert.equal(body.record.formalization_status, "formalized");
  assert.equal(body.lean.snippet.path, "Mathlib/Geometry/Euclidean/Angle/Unoriented/RightAngle.lean");
  assert.equal(body.lean.snippet.line, 326);
  assert.equal(body.lean.snippet.origin, "mathlib");
  assert.match(body.lean.snippet.code, /theorem dist_sq_eq_dist_sq/);
  assert.deepEqual(body.lean.axiom_closure, REAL_AXIOMS);
  assert.deepEqual(body.dependency_path.elaborated_axioms, REAL_AXIOMS);
  for (const name of FAKE_SPINE) {
    assert.equal(body.lean.axiom_closure.includes(name), false, name);
    assert.equal(body.dependency_path.elaborated_axioms.includes(name), false, name);
    assert.equal(body.dependency_path.elaborated_theorems.includes(name), false, name);
  }
  const spineNames = body.dependency_path.name_match.map((step) => step.name);
  for (const name of FAKE_SPINE) assert.ok(spineNames.includes(name), name);
  assert.ok(body.dependency_path.elaborated_theorems.includes("dist_comm"));
  assert.ok(body.dependency_path.elaborated_theorems.includes("dist_eq_norm_vsub"));
  assert.match(body.dependency_path.note, /name match/);
  assert.equal(body.lean.elaborated, true);
  assert.equal(body.reverse_dependencies[0].name, "Geom.thmA");
  assert.equal(body.blockers.length, 0);
});

test("concept resolves blockers and is case-insensitive", async () => {
  const env = await fixtureEnv();
  const lower = await get(env, "/api/concept/q11518");
  assert.equal(lower.body.id, "Q11518");
  const waiting = await get(env, "/api/concept/thm-a");
  assert.equal(waiting.body.blockers[0].id, "gap-parallel");
  assert.equal(waiting.body.blockers[0].status, "statement-only");
  assert.equal(waiting.body.blockers[0].via, "Parallel.unresolved");
  const gap = await get(env, "/api/concept/gap-parallel");
  assert.deepEqual(gap.body.blocks.map((item) => item.id), ["thm-c", "thm-a", "thm-b"]);
  assert.equal(gap.body.connectivity.blocks, 3);
  assert.equal(gap.body.connectivity.connected_concepts, 3);
  assert.deepEqual(gap.body.connectivity.msc_areas, ["12", "51"]);
  const missing = await get(env, "/api/concept/does-not-exist");
  assert.equal(missing.response.status, 404);
  assert.equal(missing.body.error, "not_found");
  assert.equal(missing.response.headers.get("access-control-allow-origin"), "*");
});

test("gaps lists missing and statement-only concepts by how many concepts and MSC areas they block", async () => {
  const { body } = await get(await fixtureEnv(), "/api/gaps");
  assert.deepEqual(body.gaps.map((gap) => gap.id), ["gap-parallel", "gap-implied", "gap-lonely"]);
  assert.equal(body.gaps.some((gap) => gap.status === "formalized" || gap.status === "partly"), false);
  const top = body.gaps[0];
  assert.equal(top.blocks, 3);
  assert.equal(top.connected_concepts, 3);
  assert.deepEqual(top.msc_areas, ["12", "51"]);
  assert.equal(top.score, top.blocks + top.connected_concepts + top.msc_areas.length);
  const implied = body.gaps[1];
  assert.equal(implied.blocks, 1);
  assert.equal(implied.score, implied.blocks + implied.connected_concepts + implied.msc_areas.length);
  const slice = await get(await fixtureEnv(), "/api/gaps?msc=51&limit=10");
  assert.deepEqual(slice.body.gaps.map((gap) => gap.id), ["gap-parallel"]);
  const none = await get(await fixtureEnv(), "/api/gaps?msc=5");
  assert.equal(none.body.total, 0);
});

test("unknown routes, other methods, and a bad concept id are JSON errors with CORS", async () => {
  const env = await fixtureEnv();
  const missing = await get(env, "/api/nope");
  assert.equal(missing.response.status, 404);
  assert.equal(missing.body.error, "not_found");
  const posted = await get(env, "/api/health", "POST");
  assert.equal(posted.response.status, 405);
  assert.equal(posted.body.error, "method_not_allowed");
  assert.equal(posted.response.headers.get("allow"), "GET, OPTIONS");
  const options = await worker.fetch(new Request("http://math-hub.local/api/search", { method: "OPTIONS" }), env);
  assert.equal(options.status, 204);
  assert.equal(options.headers.get("access-control-allow-origin"), "*");
  assert.equal(options.headers.get("access-control-allow-methods"), "GET, OPTIONS");
  assert.equal(await options.text(), "");
  const badId = await get(env, "/api/concept/%E0%A4%A");
  assert.equal(badId.response.status, 400);
  assert.equal(badId.body.error, "bad_id");
});

test("R2 is preferred per file and assets are the fallback", async () => {
  const base = await fixtureEnv();
  let assetsCalled = false;
  const r2 = {
    CORPUS: {
      async get(name) {
        if (!base.FIXTURES[name]) return null;
        return { async json() { return base.FIXTURES[name]; } };
      },
    },
    ASSETS: {
      async fetch() {
        assetsCalled = true;
        throw new Error("assets should not be read when R2 has the object");
      },
    },
  };
  const fromR2 = await get(r2, "/api/health");
  assert.equal(fromR2.response.status, 200);
  assert.equal(fromR2.body.sources["data.json"], "r2");
  assert.equal(assetsCalled, false);

  const mixed = {
    CORPUS: {
      async get(name) {
        if (name !== "data.json") return null;
        return { async json() { return base.FIXTURES[name]; } };
      },
    },
    ASSETS: {
      async fetch(request) {
        const name = new URL(request.url).pathname.slice(1);
        return Response.json(base.FIXTURES[name]);
      },
    },
  };
  const mixedBody = await get(mixed, "/api/health");
  assert.equal(mixedBody.body.sources["data.json"], "r2");
  assert.equal(mixedBody.body.sources["graph.json"], "assets");
  assert.equal(mixedBody.body.counts.entries, 11);
});

test("a missing corpus and invalid JSON are 503s", async () => {
  const missing = await get({}, "/api/health");
  assert.equal(missing.response.status, 503);
  assert.equal(missing.body.error, "corpus_unavailable");
  assert.match(missing.body.message, /data\.json/);
  const invalid = {
    ASSETS: {
      async fetch() {
        return new Response("not-json", { status: 200, headers: { "content-type": "application/json" } });
      },
    },
  };
  const bad = await get(invalid, "/api/health");
  assert.equal(bad.response.status, 503);
  assert.equal(bad.body.error, "corpus_invalid");
});

test("the local HTTP server serves every endpoint", async () => {
  const dir = new URL("../fixtures/", import.meta.url);
  const env = await loadDir(dir);
  const server = await startServer(env);
  try {
    const health = await fetch(`${server.url}/api/health`);
    assert.equal(health.status, 200);
    assert.equal(health.headers.get("access-control-allow-origin"), "*");
    const healthBody = await health.json();
    assert.equal(healthBody.counts.entries, 11);
    const search = await fetch(`${server.url}/api/search?q=Pythagorean`);
    const searchBody = await search.json();
    assert.equal(searchBody.hits[0].id, "Q11518");
    const concept = await fetch(`${server.url}/api/concept/Q11518`);
    const conceptBody = await concept.json();
    assert.deepEqual(conceptBody.lean.axiom_closure, REAL_AXIOMS);
    const gaps = await fetch(`${server.url}/api/gaps?limit=2`);
    const gapsBody = await gaps.json();
    assert.equal(gapsBody.gaps[0].id, "gap-parallel");
    assert.equal(gapsBody.gaps.length, 2);
    assert.ok(gapsBody.total > 2);
    const nope = await fetch(`${server.url}/api/missing`);
    assert.equal(nope.status, 404);
  } finally {
    await server.close();
  }
});
