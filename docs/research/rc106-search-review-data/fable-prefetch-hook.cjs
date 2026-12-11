#!/usr/bin/env node
// UserPromptSubmit hook: run the user's question through `xerj mcp` xerj_search once and put the
// answer-ready lines in front of the model as additionalContext. No tool is added or denied, and
// the prompt is untouched. Any failure prints nothing and exits 0.
//   node fable-prefetch-hook.cjs --url http://127.0.0.1:PORT --prefix ax --xerj /abs/xerj [--k 8]
'use strict';
const { spawn } = require('child_process');
const fs = require('fs');
const args = process.argv.slice(2);
const opt = (name, dflt) => { const i = args.indexOf(name); return i >= 0 && args[i + 1] ? args[i + 1] : dflt; };
const url = opt('--url', 'http://127.0.0.1:9200'), prefix = opt('--prefix', 'ax'), bin = opt('--xerj', 'xerj');
const k = parseInt(opt('--k', '8'), 10);
const t0 = Date.now();
const log = (o) => { const p = process.env.XERJ_HOOKS_LOG; if (p) { try { fs.appendFileSync(p, JSON.stringify(Object.assign({ hook: 'fable-prefetch', ms: Date.now() - t0 }, o)) + '\n'); } catch (_) {} } };
const done = (out) => { if (out) process.stdout.write(out); process.exit(0); };
setTimeout(() => { log({ outcome: 'timeout' }); done(''); }, 25000);

function question(prompt) {
  // The benchmark prompt is rules + "QUESTION: ..."; a normal user prompt is the question itself.
  const m = prompt.match(/(?:^|\n)(?:QUESTION|TASK):\s*([\s\S]+)$/);
  return (m ? m[1] : prompt).trim().slice(0, 1200);
}
function render(v) {
  const out = []; const rest = [];
  for (const h of v.hits || []) {
    if (!h.loc) { if (h.text) out.push(`[record ${h.id}] ${h.text}`); continue; }
    const n = h.lines ? h.lines.split('\n').length : 0;
    if (n > 1) { out.push(h.loc.replace(/:\d+$/, '') + (h.def ? `  (${h.def})` : '')); out.push(h.lines.split('\n').map((l) => '  ' + l).join('\n')); }
    else rest.push(h.loc + (h.lines ? '  ' + h.lines.replace(/^\d+:\s*/, '').slice(0, 100) : ''));
  }
  for (const m of v.more || []) if (typeof m === 'string') rest.push(m);
  if (!out.length && !rest.length) return '';
  let s = `XERJ index search for this request (index prefix ${prefix}, ${v.search || 'bm25'}). The lines below are verbatim from the indexed files, as "N: text" under each path (N is the file line; gaps between numbers are skipped lines). If they answer the request, use and cite them directly; open files only for what is missing.\n\n` + out.join('\n');
  if (rest.length) s += '\n\nOther candidates (path:line):\n' + rest.map((r) => '  ' + r).join('\n');
  return s;
}
let input = '';
process.stdin.on('data', (d) => { input += d; });
process.stdin.on('end', () => {
  let ev; try { ev = JSON.parse(input); } catch (_) { return done(''); }
  if (ev.hook_event_name !== 'UserPromptSubmit' || typeof ev.prompt !== 'string') return done('');
  const q = question(ev.prompt);
  if (q.split(/\s+/).length < 2) { log({ outcome: 'skip-short' }); return done(''); }
  const child = spawn(bin, ['mcp', '--url', url], { stdio: ['pipe', 'pipe', 'ignore'], env: Object.assign({}, process.env, { XERJ_DISABLE_FEEDBACK: 'true', XERJ_NO_AUTOSTART: '1' }) });
  child.on('error', () => { log({ outcome: 'spawn-error' }); done(''); });
  const send = (o) => child.stdin.write(JSON.stringify(o) + '\n');
  let buf = '';
  child.stdout.on('data', (d) => {
    buf += d; let i;
    while ((i = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, i); buf = buf.slice(i + 1);
      let m; try { m = JSON.parse(line); } catch (_) { continue; }
      if (m.id === 1) { send({ jsonrpc: '2.0', method: 'notifications/initialized' }); send({ jsonrpc: '2.0', id: 2, method: 'tools/call', params: { name: 'xerj_search', arguments: { query: q, prefix, size: k } } }); }
      if (m.id === 2) {
        try { child.kill(); } catch (_) {}
        const r = m.result || {}; let v = null;
        try { v = JSON.parse(((r.content || [])[0] || {}).text || ''); } catch (_) {}
        if (r.isError || !v) { log({ outcome: 'error' }); return done(''); }
        const text = render(v);
        log({ outcome: text ? 'injected' : 'empty', bytes: Buffer.byteLength(text), hits: (v.hits || []).length, search: v.search });
        if (!text) return done('');
        return done(JSON.stringify({ hookSpecificOutput: { hookEventName: 'UserPromptSubmit', additionalContext: text } }));
      }
    }
  });
  send({ jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'xerj-prefetch-hook', version: '1' } } });
});
