// stdin: JSON lines {cmd} or {grep}; stdout: JSON lines with the hook's rewrite/grepArgs.
const H = require(process.argv[2]);
const X = process.argv[3];
let buf = '';
process.stdin.on('data', (c) => { buf += c; });
process.stdin.on('end', () => {
  for (const line of buf.split('\n').filter(Boolean)) {
    const o = JSON.parse(line);
    const r = {};
    if (o.cmd !== undefined) r.rewritten = H.rewriteBash(o.cmd, X);
    if (o.grep !== undefined) r.args = H.grepArgs(o.grep);
    process.stdout.write(JSON.stringify(r) + '\n');
  }
});
