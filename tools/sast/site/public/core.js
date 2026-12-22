// Shared by the Worker and the web page: every answer is a lookup in precomputed static shards.
export const NOTE = "Candidates for review from syntactic heuristics, not confirmed vulnerabilities.";
const enc = new TextEncoder();
export function fnv(s) { let h = 0x811c9dc5; for (const b of enc.encode(s)) h = Math.imul(h ^ b, 0x01000193) >>> 0; return h; }
const cat = x => (x && x.length ? x.join(", ") : "-");
const words = s => [...new Set((s.toLowerCase().match(/[a-z_][a-z0-9_]{2,63}/g) || []))].slice(0, 4);
export class BadRequest extends Error {}

export function client(get) {            // get(path) -> Response
  let man;
  const gunzip = r => new Response(r.body.pipeThrough(new DecompressionStream("gzip"))).json();
  const manifest = () => (man ??= Promise.resolve(get("/d/manifest.json")).then(r => r.json()).catch(e => { man = null; throw e; }));
  async function shard(ns, n) {
    const r = await get(`/d/${ns}/${n}.gz`);
    if (!r.ok) throw new Error(`shard ${ns}/${n}: HTTP ${r.status}`);
    return gunzip(r);
  }
  async function kv(ns, key) {
    const o = await shard(ns, fnv(key) % (await manifest()).shards[ns]);
    if (!Object.hasOwn(o, key)) return null;
    return o[key].$file ? shard(ns, o[key].$file) : o[key];
  }
  const like = l => `like ${l[0]} ${l[3]}:${l[2]} [${l[1]}] sim=${l[4].toFixed(2)} lacks-from-fix=${cat(l[5])}`;
  const num = (v, d, max) => Math.min(Math.max(parseInt(v ?? d, 10) || d, 1), max);
  async function list(key, a) {
    const page = Math.max(parseInt(a.page ?? 0, 10) || 0, 0), r = await kv("l", `${key}|${page}`);
    return { total: r ? r[0] : 0, page, rows: r ? r[1].slice(0, num(a.k, 25, 200)) : [] };
  }
  const more = (r, t) => { if (r.total > r.rows.length) t.push(`(${r.rows.length} of ${r.total}; use k=, page= or subsystem= to narrow)`); return t; };
  const need = (v, what) => { if (!v) throw new BadRequest(`missing ${what}`); return String(v); };
  const cmds = {
    async next(a) {
      const r = await list(`next|class=${a.class || ""}|entry=${a.entry || ""}|sub=${a.subsystem || ""}`, a);
      return [r, more(r, r.rows.flatMap(x => [`${x[2].toFixed(2)} ${x[0]} ${x[1]}  entry=${cat(x[3])}`, ...x[4].map(l => "      " + like(l))]))];
    },
    async func(a) {
      let r = (await kv("f", need(a.name, "name"))) || [];
      if (a.path) r = r.filter(f => f.loc.startsWith(a.path));
      const total = r.length; r = r.slice(0, num(a.k, 5, 50));
      const t = r.flatMap(f => [`## ${f.loc}-${f.end} ${a.name}`, `entry=${cat(f.entry)} features=${cat(f.features)}`,
        `callers (by name, ${f.n_callers}): ${cat(f.callers)}`, `past fixes here: ${cat(f.past)}`,
        ...f.sinks.map(s => `sink ${s[0]} ${s[1]} [${s[2]}] ${s[3]}`), ...f.like.map(like), f.code, ""]);
      if (total > r.length) t.push(`(${r.length} of ${total} definitions; add path=)`);
      return [r, t];
    },
    async ast(a) {
      let r = Object.entries((await kv("a", need(a.name, "name"))) || {});
      if (a.path) r = r.filter(([l]) => l.startsWith(a.path));
      return [Object.fromEntries(r), r.flatMap(([l, x]) => [`## ${l} ${a.name}`, x, ""])];
    },
    async sinks(a) {
      const k = a.callee ? `callee=${a.callee}` : `class=${need(a.class, "class or callee")}`;
      const r = await list(`sinks|${k}|sub=${a.subsystem || ""}`, a);
      return [r, more(r, r.rows.map(s => `${s[0]} ${s[1]} ${s[2]} [${s[3]}] features=${cat(s[5])} ${s[4]}`))];
    },
    async feature(a) {
      const k = a.entry && !a.name ? `entry=${a.entry}` : `feature=${need(a.name, "name or entry")}`;
      const r = await list(`funcs|${k}|sub=${a.subsystem || ""}`, a);
      return [r, more(r, r.rows.map(f => `${f[0]} ${f[1]} entry=${cat(f[2])} features=${cat(f[3])}`))];
    },
    async bug(a) {
      const id = need(a.id, "id").replace(/^FreeBSD-/i, "").replace(/\.asc$/, ""), ids = (await manifest()).advisory_ids.map(x => x[0]);
      const hit = ids.find(i => i.toLowerCase() === id.toLowerCase()) || ids.find(i => i.toLowerCase().startsWith(id.toLowerCase() + "."));
      if (!hit) return [null, []];
      const b = await kv("b", hit), x = b.adv;
      return [{ id: hit, ...b }, [`# ${hit} ${x.title} [${x.bug_class}] ${x.announced}`, x.problem || "", "",
        ...b.fixed.flatMap(v => [`## fixed ${v.path} ${v.name}${v.partial ? " (partial)" : ""}`, v.diff]),
        ...b.like.map(l => `like ${l[0]} ${l[1]} sim=${l[2].toFixed(2)} (${l[3]}) lacks-from-fix=${cat(l[4])}`)]];
    },
    async search(a) {
      const ws = words(need(a.q, "q")), m = await manifest(), k = num(a.k, 15, 50);
      const posts = (await Promise.all(ws.map(w => kv("t", w)))).filter(Boolean);
      const rank = (tag, n) => {
        const s = new Map();
        for (const { [tag]: p } of posts) if (p) {
          const idf = Math.log(1 + n / p[0]); for (const [d, w] of p[1]) { const e = s.get(d) || [0, 0]; s.set(d, [e[0] + idf * w, e[1] + 1]); }
        }
        return [...s].sort((x, y) => y[1][1] - x[1][1] || y[1][0] - x[1][0] || (x[0] < y[0] ? -1 : 1)).slice(0, k).map(e => e[0]);
      };
      const fn = rank("f", m.functions), ad = rank("b", m.advisories), info = Object.fromEntries(m.advisory_ids.map(x => [x[0], x]));
      return [{ advisories: ad.map(i => info[i]), functions: fn }, [...ad.map(i => `${i} [${info[i][1]}] ${info[i][2]}`), ...fn]];
    },
    async stats() { const { advisory_ids, by_callee, ...m } = await manifest(); return [m, Object.entries(m).map(([k, v]) => `${k}: ${typeof v === "object" ? Object.entries(v).map(e => e.join("=")).join(" ") : v}`)]; },
  };
  const run = async (cmd, args) => { if (!Object.hasOwn(cmds, cmd)) throw new BadRequest(`unknown command ${cmd}`); const [json, lines] = await cmds[cmd](args); return { json, text: lines.length ? lines.join("\n") : "no match" }; };
  return Object.assign(run, { kv, manifest, map: async () => gunzip(await get("/d/map.gz")) });
}

const S = d => ({ type: "string", description: d }), I = d => ({ type: "integer", description: d });
const sub = S("Subsystem, e.g. kern, netinet, dev/usb (see stats)"), page = I("Page, from 0"), k = I("Rows to return");
const tool = (description, properties, required = []) => ({ description, inputSchema: { type: "object", properties, required } });
export const TOOLS = {
  next: tool("Ranked review queue: current functions that resemble the pre-fix code of past FreeBSD advisories, with the fix's added calls they lack.", { class: S("Bug class, e.g. use-after-free"), subsystem: sub, entry: S("Entry kind, e.g. syscall, ioctl"), k, page }),
  func: tool("Everything about one kernel function in one call: code, dangerous calls, features, callers by name, past fixes, similar past bugs.", { name: S("Function name"), path: S("Path prefix, to pick one definition"), k }, ["name"]),
  ast: tool("Syntax tree of a function as an S-expression with line numbers.", { name: S("Function name"), path: S("Path prefix") }, ["name"]),
  sinks: tool("Dangerous call sites by sink class or by called function.", { class: S("Sink class (see stats)"), callee: S("Called function, e.g. copyin"), subsystem: sub, k, page }),
  feature: tool("Functions with a structural risk feature, or functions of an entry kind.", { name: S("Feature (see stats)"), entry: S("Entry kind"), subsystem: sub, k, page }),
  bug: tool("One security advisory: problem, the functions its fix changed (diff), and current code that resembles them.", { id: S("SA-YY:NN or SA-YY:NN.module") }, ["id"]),
  search: tool("Keyword search over advisories and kernel functions.", { q: S("Words or identifiers (the first 4 are used)"), k }, ["q"]),
  stats: tool("What is indexed: source commit, counts, and every valid class, feature, entry kind and subsystem.", {}),
};
