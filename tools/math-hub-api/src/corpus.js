import { addFrequencies, buildBm25 } from "./bm25.js";
import { HttpError } from "./http.js";

const FILES = ["data.json", "graph.json", "environment.json", "snippets.json"];

const WEIGHT = {
  title: 8,
  alias: 6,
  id: 5,
  msc: 4,
  decl: 5,
  text: 2,
  status: 2,
  kind: 1,
  area: 1,
};

const cache = new WeakMap();

function asArray(value) {
  if (Array.isArray(value)) return value.filter((item) => item != null && item !== "");
  if (value == null || value === "") return [];
  return [value];
}

function unique(values) {
  const out = [];
  const seen = new Set();
  for (const value of values) {
    const text = String(value).trim();
    if (!text || seen.has(text)) continue;
    seen.add(text);
    out.push(text);
  }
  return out;
}

async function parseBody(source, name, read) {
  try {
    return await read();
  } catch {
    throw new HttpError(503, "corpus_invalid", `${name} from ${source} is not JSON`);
  }
}

async function readOne(env, name) {
  if (env.CORPUS && typeof env.CORPUS.get === "function") {
    let obj;
    try {
      obj = await env.CORPUS.get(name);
    } catch {
      throw new HttpError(503, "corpus_unavailable", `R2 read failed for ${name}`);
    }
    if (obj) {
      const json = await parseBody("r2", name, () => obj.json());
      return { json, source: "r2" };
    }
  }
  if (env.ASSETS && typeof env.ASSETS.fetch === "function") {
    let res;
    try {
      res = await env.ASSETS.fetch(new Request(`http://assets.local/${name}`));
    } catch {
      throw new HttpError(503, "corpus_unavailable", `Asset read failed for ${name}`);
    }
    if (res && res.ok) {
      const json = await parseBody("assets", name, () => res.json());
      return { json, source: "assets" };
    }
  }
  if (env.FIXTURES && Object.prototype.hasOwnProperty.call(env.FIXTURES, name)) {
    const value = env.FIXTURES[name];
    if (typeof value === "string") {
      const json = await parseBody("fixtures", name, async () => JSON.parse(value));
      return { json, source: "fixtures" };
    }
    return { json: value, source: "fixtures" };
  }
  return null;
}

function requireShape(data, graph, environment, snippets) {
  if (!data || typeof data !== "object" || !Array.isArray(data.entries)) {
    throw new HttpError(503, "corpus_invalid", "data.json has no entries array");
  }
  if (!graph || typeof graph !== "object" || !Array.isArray(graph.concepts)) {
    throw new HttpError(503, "corpus_invalid", "graph.json has no concepts array");
  }
  if (!environment || typeof environment !== "object" || Array.isArray(environment)) {
    throw new HttpError(503, "corpus_invalid", "environment.json is not an object");
  }
  if (!snippets || typeof snippets !== "object" || Array.isArray(snippets)) {
    throw new HttpError(503, "corpus_invalid", "snippets.json is not an object");
  }
}

function declarationsOf(entry, snippet, environment) {
  return unique([
    ...asArray(entry && entry.lean_declarations),
    ...asArray(entry && entry.statement_declarations),
    snippet && snippet.decl,
    environment && environment.decl,
  ]);
}

function mscCodesOf(entry, graphConcept) {
  const fromEntry = asArray(entry && entry.msc).map((code) => String(code).trim());
  const fromGraph = graphConcept && graphConcept.msc ? [String(graphConcept.msc).trim()] : [];
  return unique([...fromEntry, ...fromGraph]);
}

function aliasTexts(entry) {
  const names = asArray(entry && entry.names).map(String);
  const wiki = asArray(entry && entry.wikipedia).map((item) => {
    if (item && typeof item === "object") return item.label || item.page || "";
    return String(item || "");
  });
  return unique([...names, ...wiki]);
}

function buildDocuments(entries, graphConcepts, envById, snippets) {
  const entryById = new Map();
  for (const entry of entries) {
    if (entry && entry.id && !entryById.has(entry.id)) entryById.set(entry.id, entry);
  }
  const graphById = new Map();
  for (const concept of graphConcepts) {
    if (concept && concept.id && !graphById.has(concept.id)) graphById.set(concept.id, concept);
  }
  const ids = unique([...entryById.keys(), ...graphById.keys()]);
  const concepts = [];
  const declToIds = new Map();

  for (const id of ids) {
    const entry = entryById.get(id) || null;
    const graph = graphById.get(id) || null;
    const snippet = snippets[id] && typeof snippets[id] === "object" ? snippets[id] : null;
    const environment = envById[id] && typeof envById[id] === "object" ? envById[id] : null;
    const decls = declarationsOf(entry, snippet, environment);
    for (const decl of decls) {
      const list = declToIds.get(decl);
      if (list) list.push(id);
      else declToIds.set(decl, [id]);
    }
    const title = (entry && entry.title) || (graph && graph.title) || id;
    const status = (entry && entry.formalization_status) || (graph && graph.status) || "";
    const kind = (entry && entry.kind) || (graph && graph.kind) || "";
    const codes = mscCodesOf(entry, graph);
    const aliases = aliasTexts(entry);
    const tf = new Map();
    addFrequencies(tf, title, WEIGHT.title);
    addFrequencies(tf, aliases.join("\n"), WEIGHT.alias);
    addFrequencies(tf, id, WEIGHT.id);
    if (entry && entry.wikidata) addFrequencies(tf, entry.wikidata, WEIGHT.id);
    if (entry && entry.wikidata_key) addFrequencies(tf, entry.wikidata_key, WEIGHT.id);
    for (const code of codes) addFrequencies(tf, code, WEIGHT.msc);
    addFrequencies(tf, decls.join("\n"), WEIGHT.decl);
    addFrequencies(tf, entry && entry.summary, WEIGHT.text);
    addFrequencies(tf, snippet && snippet.code, WEIGHT.text);
    addFrequencies(tf, status, WEIGHT.status);
    addFrequencies(tf, kind, WEIGHT.kind);
    addFrequencies(tf, graph && graph.area, WEIGHT.area);
    let len = 0;
    for (const count of tf.values()) len += count;
    concepts.push({
      id,
      title,
      status,
      kind,
      msc: codes,
      area: (graph && graph.area) || "",
      aliases,
      declarations: decls,
      summary: (entry && entry.summary) || "",
      record: entry,
      graph,
      snippet,
      environment,
      tf,
      len,
    });
  }
  return { concepts, declToIds };
}

function conceptByDecl(declToIds, name, selfId) {
  const ids = declToIds.get(name) || [];
  return ids.filter((id) => id !== selfId);
}

function connectivityFor(concept, concepts, byId, declToIds) {
  const own = new Set(concept.declarations);
  const blockedIds = new Set();
  const unresolved = new Set();
  const usedBy = (concept.graph && concept.graph.usedBy) || [];
  for (const edge of usedBy) {
    const name = edge && edge.name;
    if (!name) continue;
    const ids = conceptByDecl(declToIds, name, concept.id);
    if (ids.length) ids.forEach((id) => blockedIds.add(id));
    else unresolved.add(name);
  }
  for (const other of concepts) {
    if (other.id === concept.id || !other.graph) continue;
    const depends = other.graph.dependsOn || [];
    if (depends.some((edge) => edge && own.has(edge.name))) blockedIds.add(other.id);
  }
  const blockerIds = new Set();
  const dependsOn = (concept.graph && concept.graph.dependsOn) || [];
  for (const edge of dependsOn) {
    const name = edge && edge.name;
    if (!name) continue;
    for (const id of conceptByDecl(declToIds, name, concept.id)) {
      const other = byId.get(id);
      if (!other) continue;
      if (other.status === "missing" || other.status === "statement-only" || other.status === "partly") {
        blockerIds.add(id);
      }
    }
  }
  const connected = new Set([...blockedIds, ...blockerIds]);
  const areas = new Set(concept.msc);
  for (const id of connected) {
    const other = byId.get(id);
    if (!other) continue;
    for (const code of other.msc) areas.add(code);
  }
  const mscAreas = [...areas].sort();
  const blocks = blockedIds.size + unresolved.size;
  return {
    blocks,
    blockers: blockerIds.size,
    connectedConcepts: connected.size,
    mscAreas,
    score: blocks + connected.size + mscAreas.length,
    blockedIds,
    blockerIds,
    unresolved,
  };
}

function attachConnectivity(concepts, declToIds) {
  const byId = new Map(concepts.map((concept) => [concept.id, concept]));
  for (const concept of concepts) {
    concept.connectivity = connectivityFor(concept, concepts, byId, declToIds);
  }
  return byId;
}

export async function loadIndex(env) {
  if (!env || typeof env !== "object") {
    throw new HttpError(503, "corpus_unavailable", "No corpus binding");
  }
  const cached = cache.get(env);
  if (cached) return cached;
  const loaded = {};
  const sources = {};
  for (const name of FILES) {
    const found = await readOne(env, name);
    if (!found) throw new HttpError(503, "corpus_unavailable", `Missing corpus file ${name}`);
    loaded[name] = found.json;
    sources[name] = found.source;
  }
  const data = loaded["data.json"];
  const graph = loaded["graph.json"];
  const environment = loaded["environment.json"];
  const snippets = loaded["snippets.json"];
  requireShape(data, graph, environment, snippets);
  const envById = environment.concepts && typeof environment.concepts === "object" ? environment.concepts : {};
  const { concepts, declToIds } = buildDocuments(data.entries, graph.concepts, envById, snippets);
  const byId = attachConnectivity(concepts, declToIds);
  const bm25 = buildBm25(concepts.map((concept) => ({ id: concept.id, tf: concept.tf, len: concept.len })));
  const index = { data, graph, environment, snippets, concepts, byId, bm25, sources };
  cache.set(env, index);
  return index;
}

export function mscMatches(codes, query) {
  const q = String(query || "").trim().toLowerCase();
  if (!q) return true;
  return codes.some((code) => {
    const c = String(code).toLowerCase();
    if (c === q) return true;
    if (q.length < 2 || !c.startsWith(q)) return false;
    const next = c.charAt(q.length);
    return next !== "" && /[^0-9]/.test(next);
  });
}

export function statusMatches(status, filter) {
  if (!filter) return true;
  if (filter === "gap") return status !== "formalized";
  return status === filter;
}
