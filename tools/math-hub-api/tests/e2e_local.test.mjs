import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { startPreview } from "./preview_server.mjs";

const script = fileURLToPath(new URL("./e2e_preview.mjs", import.meta.url));

function run(args) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [script, ...args], { stdio: ["ignore", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => { stdout += chunk; });
    child.stderr.on("data", (chunk) => { stderr += chunk; });
    child.on("close", (code) => resolve({ code, stdout, stderr }));
  });
}

test("the preview verifier passes against the local mock hub", { timeout: 60000 }, async () => {
  const preview = await startPreview();
  try {
    const result = await run([preview.url, "--timeout", "20000"]);
    let summary = null;
    try { summary = JSON.parse(result.stdout); } catch { /* reported below */ }
    assert.ok(summary, `stdout was not JSON\n${result.stderr}\n${result.stdout}`);
    assert.equal(result.code, 0, `${result.stderr}\n${JSON.stringify(summary.failed)}\n${result.stdout}`);
    assert.equal(summary.ok, true);
    assert.deepEqual(summary.failed, []);
    const search = summary.checks.find((item) => item.name === "search-pythagorean");
    assert.equal(search.ok, true);
    assert.deepEqual(search.axioms, ["propext", "Classical.choice", "Quot.sound"]);
  } finally {
    await preview.close();
  }
});

test("the preview verifier exits non-zero when the preview is down", { timeout: 30000 }, async () => {
  const server = createServer();
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  await new Promise((resolve) => server.close(resolve));
  const result = await run([`http://127.0.0.1:${port}/`, "--timeout", "4000"]);
  assert.notEqual(result.code, 0);
  const summary = JSON.parse(result.stdout);
  assert.equal(summary.ok, false);
  assert.ok(summary.failed.length > 0);
});

test("the preview verifier exits 2 without a URL", async () => {
  const result = await run([]);
  assert.equal(result.code, 2);
});
