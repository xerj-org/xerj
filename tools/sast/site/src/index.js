import { client, BadRequest, NOTE, TOOLS } from "../public/core.js";
const PARAM = { func: "name", ast: "name", feature: "name", bug: "id", search: "q" };
const H = { "access-control-allow-origin": "*", "x-content-type-options": "nosniff" };
const js = (o, status = 200) => new Response(JSON.stringify(o), { status, headers: { ...H, "content-type": "application/json" } });
const err = (id, code, message) => ({ jsonrpc: "2.0", id: id ?? null, error: { code, message } });

async function rpc(m, run) {
  if (!m || m.jsonrpc !== "2.0" || typeof m.method !== "string") return err(m?.id, -32600, "Invalid Request");
  if (m.id === undefined) return null;                      // notification
  const ok = result => ({ jsonrpc: "2.0", id: m.id, result });
  if (m.method === "initialize") return ok({ protocolVersion: m.params?.protocolVersion || "2025-06-18", capabilities: { tools: {} }, serverInfo: { name: "freebsd-sast", version: "1" }, instructions: `FreeBSD kernel security-review index. Start with stats or next, then func. ${NOTE}` });
  if (m.method === "ping") return ok({});
  if (m.method === "tools/list") return ok({ tools: Object.entries(TOOLS).map(([name, t]) => ({ name: "freebsd_" + name, ...t, annotations: { readOnlyHint: true } })) });
  if (m.method !== "tools/call") return err(m.id, -32601, "Method not found");
  const cmd = String(m.params?.name || "").replace(/^freebsd_/, "");
  if (!Object.hasOwn(TOOLS, cmd)) return err(m.id, -32602, "Unknown tool");
  try { return ok({ content: [{ type: "text", text: `${(await run(cmd, m.params.arguments || {})).text}\n\n${NOTE}` }] }); }
  catch (e) { return ok({ isError: true, content: [{ type: "text", text: e instanceof BadRequest ? e.message : "internal error" }] }); }
}

export default {
  async fetch(req, env) {
    const u = new URL(req.url), run = client(p => env.ASSETS.fetch(new URL(p, u.origin)));
    if (req.method === "OPTIONS") return new Response(null, { status: 204, headers: { ...H, "access-control-allow-headers": "content-type, mcp-protocol-version, mcp-session-id", "access-control-allow-methods": "GET, POST" } });
    if (u.pathname === "/mcp") {
      if (req.method !== "POST") return new Response("POST JSON-RPC here (MCP Streamable HTTP)\n", { status: 405, headers: { ...H, allow: "POST" } });
      let m; try { m = await req.json(); } catch { return js(err(null, -32700, "Parse error"), 400); }
      if (Array.isArray(m)) return js(err(null, -32600, "Batches are not supported"), 400);
      const r = await rpc(m, run); return r ? js(r) : new Response(null, { status: 202, headers: H });
    }
    const [, api, cmd, ...rest] = u.pathname.split("/");
    if (api !== "api" || !cmd) return env.ASSETS.fetch(req);
    if (req.method !== "GET" && req.method !== "HEAD") return js({ error: "GET only" }, 405);
    const args = Object.fromEntries(u.searchParams);
    try {
      if (rest.length && rest[0] && PARAM[cmd]) args[PARAM[cmd]] = decodeURIComponent(rest.join("/"));
      const r = await run(cmd, args);
      if (args.format === "json") return js({ note: NOTE, result: r.json });
      return new Response(r.text + "\n", { headers: { ...H, "content-type": "text/plain; charset=utf-8", "cache-control": "public, max-age=3600" } });
    } catch (e) { return e instanceof BadRequest || e instanceof URIError ? js({ error: e.message }, 400) : (console.error(e), js({ error: "internal error" }, 500)); }
  },
};
