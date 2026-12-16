import { scoreBm25, tokenize } from "./bm25.js";
import { loadIndex, mscMatches, statusMatches } from "./corpus.js";
import { emptyResponse, errorResponse, HttpError, jsonResponse } from "./http.js";

const STATUSES = new Set(["formalized", "partly", "statement-only", "missing", "gap"]);
const GAP_STATUSES = new Set(["missing", "statement-only"]);
const MAX_QUERY = 256;
const DEFAULT_LIMIT = 20;
const MAX_LIMIT = 50;

const PATH_NOTE =
  "elaborated_axioms is collectAxioms from environment.json. name_match is the graph spine: a name match on source text, not the elaborated proof.";

function round6(value) {
  return Math.round(value * 1e6) / 1e6;
}

function parseLimit(raw) {
  if (raw == null || raw === "") return DEFAULT_LIMIT;
  if (!/^\d+$/.test(raw)) {
    throw new HttpError(400, "bad_limit", "limit must be an integer from 1 to 50");
  }
  const limit = Number(raw);
  if (limit < 1 || limit > MAX_LIMIT) {
    throw new HttpError(400, "bad_limit", "limit must be an integer from 1 to 50");
  }
  return limit;
}

function parseStatus(raw) {
  if (raw == null || raw === "") return "";
  const status = raw.trim().toLowerCase();
  if (!STATUSES.has(status)) {
    throw new HttpError(400, "bad_status", "status must be formalized, partly, statement-only, missing, or gap");
  }
  return status;
}

function countBy(concepts, field) {
  const counts = {};
  for (const concept of concepts) {
    const key = concept[field] || "";
    if (!key) continue;
    counts[key] = (counts[key] || 0) + 1;
  }
  return counts;
}

function versionOf(index) {
  const graph = index.graph;
  const environment = index.environment;
  return {
    mathlib_commit: graph.mathlib_commit || environment.mathlib_commit || null,
    lean_commit: graph.lean_commit || environment.lean_commit || null,
    lean_tag: graph.lean_tag || environment.lean_tag || null,
    batteries_commit: graph.batteries_commit || environment.batteries_commit || null,
    formal_commit: graph.formal_commit || null,
  };
}

function healthBody(index) {
  const concepts = index.concepts;
  let withSnippet = 0;
  let withEnvironment = 0;
  let withClosure = 0;
  let withDecl = 0;
  let unknown = 0;
  for (const concept of concepts) {
    if (concept.snippet && concept.snippet.code) withSnippet += 1;
    if (concept.environment) withEnvironment += 1;
    if (concept.environment && Array.isArray(concept.environment.axioms) && concept.environment.axioms.length) {
      withClosure += 1;
    }
    if (concept.declarations.length) withDecl += 1;
    if (concept.graph && concept.graph.unknown) unknown += 1;
  }
  const envConcepts = index.environment.concepts && typeof index.environment.concepts === "object"
    ? index.environment.concepts
    : {};
  return {
    ok: true,
    corpus: "math-formalization",
    counts: {
      entries: concepts.length,
      by_status: countBy(concepts, "status"),
      by_kind: countBy(concepts, "kind"),
    },
    published: {
      data: index.data.counts || null,
      graph: index.graph.counts || null,
      environment: index.environment.counts || null,
    },
    coverage: {
      entries: concepts.length,
      with_snippet: withSnippet,
      with_environment: withEnvironment,
      with_axiom_closure: withClosure,
      with_lean_declaration: withDecl,
      dependency_unknown: unknown,
      graph_concepts: index.graph.concepts.length,
      snippets: Object.keys(index.snippets).length,
      environment_concepts: Object.keys(envConcepts).length,
    },
    version: versionOf(index),
    sources: index.sources,
  };
}

function searchHit(concept, score) {
  return {
    id: concept.id,
    title: concept.title,
    status: concept.status,
    kind: concept.kind,
    msc: concept.msc,
    area: concept.area,
    aliases: concept.aliases,
    lean_declarations: concept.declarations,
    score: round6(score),
  };
}

function searchBody(index, url) {
  const params = url.searchParams;
  const rawQuery = params.get("q");
  const query = rawQuery == null ? "" : rawQuery.trim();
  if (query.length > MAX_QUERY) {
    throw new HttpError(400, "bad_query", `q must be at most ${MAX_QUERY} characters`);
  }
  const status = parseStatus(params.get("status"));
  const msc = (params.get("msc") || "").trim();
  const limit = parseLimit(params.get("limit"));
  if (!query && !status && !msc) {
    throw new HttpError(400, "missing_query", "Pass q, status, or msc");
  }
  const tokens = tokenize(query);
  const scored = query ? scoreBm25(index.bm25, tokens) : new Map();
  const queryId = query.toLowerCase();
  const hits = [];
  for (const concept of index.concepts) {
    if (!statusMatches(concept.status, status)) continue;
    if (!mscMatches(concept.msc, msc)) continue;
    let score = scored.get(concept.id) || 0;
    if (query && (concept.id.toLowerCase() === queryId || (concept.record && String(concept.record.wikidata || "").toLowerCase() === queryId))) {
      score += 100;
    }
    if (query && score <= 0) continue;
    hits.push(searchHit(concept, score));
  }
  hits.sort((a, b) => b.score - a.score || a.title.localeCompare(b.title) || a.id.localeCompare(b.id));
  return {
    query,
    status: status || null,
    msc: msc || null,
    limit,
    total: hits.length,
    hits: hits.slice(0, limit),
  };
}

function resolvedConcepts(index, ids, via) {
  const out = [];
  for (const id of ids) {
    const concept = index.byId.get(id);
    if (!concept) continue;
    out.push({
      id: concept.id,
      title: concept.title,
      status: concept.status,
      msc: concept.msc,
      via: via.get(id) || null,
    });
  }
  out.sort((a, b) => a.title.localeCompare(b.title) || a.id.localeCompare(b.id));
  return out;
}

function linkVia(index, concept, ids, field) {
  const via = new Map();
  const edges = (concept.graph && concept.graph[field]) || [];
  for (const edge of edges) {
    if (!edge || !edge.name) continue;
    for (const id of ids) {
      const other = index.byId.get(id);
      if (other && other.declarations.includes(edge.name) && !via.has(id)) via.set(id, edge.name);
    }
  }
  if (field === "usedBy") {
    for (const other of index.concepts) {
      if (!ids.has(other.id) || via.has(other.id)) continue;
      const depends = (other.graph && other.graph.dependsOn) || [];
      const edge = depends.find((item) => item && concept.declarations.includes(item.name));
      if (edge) via.set(other.id, edge.name);
    }
  }
  return via;
}

function conceptBody(index, id) {
  const exact = index.byId.get(id);
  const concept = exact || [...index.byId.values()].find((item) => item.id.toLowerCase() === id.toLowerCase());
  if (!concept) throw new HttpError(404, "not_found", `No concept ${id}`);
  const environment = concept.environment;
  const axioms = environment && Array.isArray(environment.axioms) ? environment.axioms : [];
  const direct = environment && Array.isArray(environment.direct) ? environment.direct : [];
  const theorems = direct.filter((item) => item && item.kind === "theorem").map((item) => item.name);
  const graph = concept.graph || {};
  const connectivity = concept.connectivity;
  const blocksVia = linkVia(index, concept, connectivity.blockedIds, "usedBy");
  const blockersVia = linkVia(index, concept, connectivity.blockerIds, "dependsOn");
  return {
    id: concept.id,
    title: concept.title,
    status: concept.status,
    kind: concept.kind,
    msc: concept.msc,
    area: concept.area,
    record: concept.record,
    lean: {
      declaration: (environment && environment.decl) || (concept.snippet && concept.snippet.decl) || concept.declarations[0] || null,
      declarations: concept.declarations,
      snippet: concept.snippet,
      axiom_closure: axioms,
      direct,
      kind: (environment && environment.kind) || null,
      elaborated: Boolean(environment),
    },
    dependency_path: {
      elaborated_axioms: axioms,
      elaborated_theorems: theorems,
      name_match: graph.spine || [],
      note: PATH_NOTE,
    },
    reverse_dependencies: graph.usedBy || [],
    blockers: resolvedConcepts(index, connectivity.blockerIds, blockersVia),
    blocks: resolvedConcepts(index, connectivity.blockedIds, blocksVia),
    connectivity: {
      blocks: connectivity.blocks,
      blockers: connectivity.blockers,
      connected_concepts: connectivity.connectedConcepts,
      msc_areas: connectivity.mscAreas,
      score: connectivity.score,
    },
  };
}

function gapItem(concept) {
  const connectivity = concept.connectivity;
  return {
    id: concept.id,
    title: concept.title,
    status: concept.status,
    kind: concept.kind,
    msc: concept.msc,
    area: concept.area,
    blocks: connectivity.blocks,
    blockers: connectivity.blockers,
    connected_concepts: connectivity.connectedConcepts,
    msc_areas: connectivity.mscAreas,
    score: connectivity.score,
  };
}

function gapsBody(index, url) {
  const params = url.searchParams;
  const msc = (params.get("msc") || "").trim();
  const limit = parseLimit(params.get("limit"));
  const gaps = [];
  for (const concept of index.concepts) {
    if (!GAP_STATUSES.has(concept.status)) continue;
    if (!mscMatches(concept.msc, msc)) continue;
    gaps.push(gapItem(concept));
  }
  gaps.sort((a, b) => b.score - a.score || b.blocks - a.blocks || a.title.localeCompare(b.title) || a.id.localeCompare(b.id));
  return {
    msc: msc || null,
    limit,
    total: gaps.length,
    gaps: gaps.slice(0, limit),
  };
}

export async function handleRequest(request, env) {
  if (request.method === "OPTIONS") return emptyResponse(204);
  if (request.method !== "GET") {
    return errorResponse(405, "method_not_allowed", "Use GET");
  }
  const url = new URL(request.url);
  const path = url.pathname.replace(/\/+$/, "") || "/";
  try {
    if (path === "/api/health") return jsonResponse(healthBody(await loadIndex(env)));
    if (path === "/api/search") return jsonResponse(searchBody(await loadIndex(env), url));
    if (path === "/api/gaps") return jsonResponse(gapsBody(await loadIndex(env), url));
    const match = /^\/api\/concept\/([^/]+)$/.exec(path);
    if (match) {
      let id;
      try {
        id = decodeURIComponent(match[1]);
      } catch {
        throw new HttpError(400, "bad_id", "Concept id is not valid percent-encoding");
      }
      if (!id) throw new HttpError(404, "not_found", "No concept");
      return jsonResponse(conceptBody(await loadIndex(env), id));
    }
    return errorResponse(404, "not_found", "No such route");
  } catch (err) {
    if (err instanceof HttpError) return errorResponse(err.status, err.code, err.message);
    return errorResponse(500, "internal", "Internal error");
  }
}
