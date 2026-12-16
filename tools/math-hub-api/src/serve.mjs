import { createServer } from "node:http";
import { realpathSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import worker from "./index.js";

const FILES = ["data.json", "graph.json", "environment.json", "snippets.json"];

export async function loadDir(dir) {
  const root = resolve(dir instanceof URL ? fileURLToPath(dir) : dir);
  const fixtures = {};
  for (const name of FILES) {
    fixtures[name] = JSON.parse(await readFile(resolve(root, name), "utf8"));
  }
  return { FIXTURES: fixtures };
}

export function startServer(env, { host = "127.0.0.1", port = 0 } = {}) {
  const server = createServer(async (req, res) => {
    try {
      const request = new Request(`http://${host}${req.url}`, {
        method: req.method,
        headers: req.headers,
      });
      const response = await worker.fetch(request, env);
      const headers = {};
      response.headers.forEach((value, key) => {
        headers[key] = value;
      });
      const body = Buffer.from(await response.arrayBuffer());
      res.writeHead(response.status, headers);
      res.end(body);
    } catch (err) {
      res.writeHead(500, { "content-type": "application/json; charset=utf-8" });
      res.end(JSON.stringify({ error: "internal", message: "Internal error" }));
      console.error(err);
    }
  });
  return new Promise((done, reject) => {
    server.once("error", reject);
    server.listen(port, host, () => {
      const address = server.address();
      done({
        server,
        host,
        port: address.port,
        url: `http://${host}:${address.port}`,
        close: () => new Promise((closed) => server.close(() => closed())),
      });
    });
  });
}

function arg(name, fallback) {
  const index = process.argv.indexOf(name);
  if (index === -1) return fallback;
  return process.argv[index + 1];
}

async function main() {
  const dir = arg("--dir", "fixtures");
  const port = Number(arg("--port", "8787"));
  const host = arg("--host", "127.0.0.1");
  const env = await loadDir(dir);
  const running = await startServer(env, { host, port });
  console.log(`math-hub-api ${running.url}`);
}

function invokedDirectly() {
  const entry = process.argv[1];
  if (!entry) return false;
  try {
    return pathToFileURL(realpathSync(entry)).href === pathToFileURL(realpathSync(fileURLToPath(import.meta.url))).href;
  } catch {
    return false;
  }
}

if (invokedDirectly()) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
