#!/usr/bin/env node
// End-to-end check for a Mathematics Corpus Hub preview.
//
//   node tests/e2e_preview.mjs https://math-preview.hub.xerj.org/
//   node tests/e2e_preview.mjs http://127.0.0.1:4173/ --timeout 30000
//
// Prints one JSON summary on stdout and exits 0 only when every check passed.
// Favicon requests are ignored. Other 404 and 5xx responses fail the run.

import { existsSync, realpathSync } from "node:fs";
import { inflateSync } from "node:zlib";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const ASSETS = [
  { name: "index.html", kind: "html" },
  { name: "math.js", kind: "js" },
  { name: "style.css", kind: "css" },
  { name: "theme.js", kind: "js" },
  { name: "data.json", kind: "json" },
  { name: "graph.json", kind: "json" },
  { name: "environment.json", kind: "json" },
  { name: "snippets.json", kind: "json" },
];

const REAL_AXIOMS = ["propext", "Classical.choice", "Quot.sound"];
const FAKE_SPINE = ["Inhabited", "Option", "Stream", "identity"];

function usage() {
  console.error("usage: node e2e_preview.mjs <preview-url> [--timeout ms]");
}

function parseArgs(argv) {
  let url = "";
  let timeout = 30000;
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--help" || arg === "-h") return { help: true };
    if (arg === "--timeout") {
      timeout = Number(argv[++i]);
      if (!Number.isFinite(timeout) || timeout < 1000) {
        throw new Error("--timeout must be a number of milliseconds, at least 1000");
      }
      continue;
    }
    if (arg.startsWith("--")) throw new Error(`unknown argument ${arg}`);
    if (url) throw new Error("pass one preview URL");
    url = arg;
  }
  if (!url) return { help: true };
  let parsed;
  try {
    parsed = new URL(url);
  } catch {
    throw new Error(`not a URL: ${url}`);
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error("preview URL must be http or https");
  }
  return { url: parsed, timeout };
}

function directoryBase(pageUrl) {
  const url = new URL(pageUrl.href);
  if (!url.pathname.endsWith("/")) {
    const last = url.pathname.split("/").pop();
    if (last.includes(".")) url.pathname = url.pathname.replace(/[^/]*$/, "");
    else url.pathname += "/";
  }
  return url;
}

function candidatesFor(pageUrl, name) {
  const base = directoryBase(pageUrl);
  const origin = pageUrl.origin;
  const list = [];
  if (name === "index.html") list.push(pageUrl.href);
  list.push(new URL(name, base).href);
  list.push(new URL(`/${name}`, origin).href);
  list.push(new URL(`/math/${name}`, origin).href);
  return [...new Set(list)];
}

function mimeOk(kind, header) {
  const type = (header || "").toLowerCase();
  if (kind === "html") return type.includes("text/html");
  if (kind === "css") return type.includes("text/css");
  if (kind === "js") return type.includes("javascript");
  if (kind === "json") return type.includes("application/json") || type.includes("text/json") || type.includes("+json");
  return false;
}

function looksLikeHtml(text) {
  const start = text.trimStart().slice(0, 64).toLowerCase();
  return start.startsWith("<!doctype") || start.startsWith("<html");
}

async function checkAsset(pageUrl, asset) {
  const tried = [];
  let lastError = "no candidate";
  for (const candidate of candidatesFor(pageUrl, asset.name)) {
    try {
      const response = await fetch(candidate, { redirect: "follow" });
      const type = response.headers.get("content-type") || "";
      if (!response.ok || !mimeOk(asset.kind, type)) {
        tried.push({ url: candidate, status: response.status, content_type: type });
        lastError = `${candidate} status ${response.status} type ${type || "missing"}`;
        continue;
      }
      const text = await response.text();
      if (!text.length) {
        lastError = `${candidate} was empty`;
        tried.push({ url: candidate, status: response.status, content_type: type, empty: true });
        continue;
      }
      if (asset.kind !== "html" && looksLikeHtml(text)) {
        lastError = `${candidate} is an HTML document`;
        continue;
      }
      let shape = null;
      if (asset.kind === "json") {
        let parsed;
        try {
          parsed = JSON.parse(text);
        } catch (err) {
          lastError = `${candidate} is not JSON (${err.message})`;
          continue;
        }
        if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
          lastError = `${candidate} JSON is not an object`;
          continue;
        }
        if (asset.name === "data.json" && !Array.isArray(parsed.entries) && !parsed.counts) {
          lastError = `${candidate} has no entries or counts`;
          continue;
        }
        if (asset.name === "graph.json" && !Array.isArray(parsed.concepts)) {
          lastError = `${candidate} has no concepts array`;
          continue;
        }
        shape = asset.name === "graph.json" ? parsed.concepts.length : asset.name === "data.json" && Array.isArray(parsed.entries) ? parsed.entries.length : Object.keys(parsed).length;
      }
      return {
        name: `asset:${asset.name}`,
        ok: true,
        url: candidate,
        status: response.status,
        content_type: type,
        bytes: text.length,
        ...(shape == null ? {} : { records: shape }),
        rejected: tried,
      };
    } catch (err) {
      lastError = `${candidate} ${err.message}`;
      tried.push({ url: candidate, error: err.message });
    }
  }
  return { name: `asset:${asset.name}`, ok: false, detail: lastError, rejected: tried };
}

function pngStats(buf) {
  const sig = Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]);
  if (buf.length < 8 || !buf.subarray(0, 8).equals(sig)) throw new Error("canvas screenshot is not a PNG");
  let offset = 8;
  let width = 0;
  let height = 0;
  let bitDepth = 0;
  let colorType = 0;
  let interlace = 0;
  const idat = [];
  while (offset + 12 <= buf.length) {
    const length = buf.readUInt32BE(offset);
    const type = buf.toString("ascii", offset + 4, offset + 8);
    const data = buf.subarray(offset + 8, offset + 8 + length);
    offset += 12 + length;
    if (type === "IHDR") {
      width = data.readUInt32BE(0);
      height = data.readUInt32BE(4);
      bitDepth = data[8];
      colorType = data[9];
      interlace = data[12];
    } else if (type === "IDAT") idat.push(data);
    else if (type === "IEND") break;
  }
  if (!width || !height) throw new Error("PNG has no image");
  if (interlace !== 0) throw new Error("interlaced PNG");
  if (bitDepth !== 8) throw new Error(`unexpected PNG bit depth ${bitDepth}`);
  const channels = { 0: 1, 2: 3, 3: 1, 4: 2, 6: 4 }[colorType];
  if (!channels) throw new Error(`unexpected PNG color type ${colorType}`);
  const inflated = inflateSync(Buffer.concat(idat));
  const stride = width * channels;
  const expected = height * (stride + 1);
  if (inflated.length < expected) throw new Error("PNG image data is short");
  let cursor = 0;
  let prev = Buffer.alloc(stride);
  let min = 255;
  let max = 0;
  let count = 0;
  let sum = 0;
  for (let y = 0; y < height; y++) {
    const filter = inflated[cursor];
    cursor += 1;
    const row = Buffer.from(inflated.subarray(cursor, cursor + stride));
    cursor += stride;
    for (let i = 0; i < stride; i++) {
      const left = i >= channels ? row[i - channels] : 0;
      const up = prev[i];
      const upLeft = i >= channels ? prev[i - channels] : 0;
      if (filter === 0) continue;
      if (filter === 1) row[i] = (row[i] + left) & 255;
      else if (filter === 2) row[i] = (row[i] + up) & 255;
      else if (filter === 3) row[i] = (row[i] + Math.floor((left + up) / 2)) & 255;
      else if (filter === 4) {
        const estimate = left + up - upLeft;
        const pa = Math.abs(estimate - left);
        const pb = Math.abs(estimate - up);
        const pc = Math.abs(estimate - upLeft);
        const predictor = pa <= pb && pa <= pc ? left : pb <= pc ? up : upLeft;
        row[i] = (row[i] + predictor) & 255;
      } else throw new Error(`bad PNG filter ${filter}`);
    }
    prev = row;
    for (let x = 0; x < width; x += 3) {
      const i = x * channels;
      const luma = channels >= 3 ? row[i] * 0.2126 + row[i + 1] * 0.7152 + row[i + 2] * 0.0722 : row[i];
      if (luma < min) min = luma;
      if (luma > max) max = luma;
      sum += luma;
      count += 1;
    }
  }
  const mean = count ? sum / count : 0;
  return { width, height, spread: max - min, mean };
}

async function loadPlaywright() {
  try {
    return await import("playwright");
  } catch {
    // The copied artifact lives outside node_modules. Walk from the script
    // and from the working directory so a local install is still found.
  }
  const starts = [dirname(fileURLToPath(import.meta.url)), process.cwd()];
  for (const start of starts) {
    let dir = start;
    for (let i = 0; i < 8; i++) {
      const candidate = join(dir, "node_modules", "playwright", "index.js");
      if (existsSync(candidate)) return import(pathToFileURL(candidate).href);
      const parent = dirname(dir);
      if (parent === dir) break;
      dir = parent;
    }
  }
  throw new Error("playwright is not installed. From tools/math-hub-api run: npm install");
}

function sameOrigin(pageUrl, other) {
  try {
    return new URL(other).origin === pageUrl.origin;
  } catch {
    return false;
  }
}

function ignoredRequest(url) {
  try {
    const parsed = new URL(url);
    return parsed.pathname === "/favicon.ico";
  } catch {
    return false;
  }
}

async function launchBrowser(chromium) {
  const args = [
    "--no-sandbox",
    "--disable-dev-shm-usage",
    "--use-angle=swiftshader",
    "--enable-unsafe-swiftshader",
    "--ignore-gpu-blocklist",
    "--enable-webgl",
  ];
  const attempts = [{ channel: "chrome", args }, { args }];
  let last;
  for (const options of attempts) {
    try {
      return await chromium.launch({ headless: true, ...options });
    } catch (err) {
      last = err;
    }
  }
  throw last;
}

async function check(checks, name, fn) {
  try {
    const detail = await fn();
    checks.push({ name, ok: true, ...(detail && typeof detail === "object" ? detail : {}) });
  } catch (err) {
    checks.push({ name, ok: false, detail: err && err.message ? err.message : String(err) });
  }
}

function closureParagraph(text) {
  const lower = text.toLowerCase();
  const start = lower.indexOf("axiom closure");
  if (start < 0) return "";
  const rest = text.slice(start);
  const restLower = rest.toLowerCase();
  const stops = [];
  for (const marker of [
    "\n\n",
    "constants in the type",
    "name match, not the elaborated",
    "path down to an axiom",
    "depends on",
  ]) {
    const at = restLower.indexOf(marker);
    if (at > 0) stops.push(at);
  }
  const stop = stops.length ? Math.min(...stops) : rest.length;
  return rest.slice(0, stop).trim();
}

function nameMatchSection(text) {
  const lower = text.toLowerCase();
  const indexes = ["name match, not the elaborated proof", "path down to an axiom"]
    .map((marker) => lower.indexOf(marker))
    .filter((index) => index >= 0);
  return indexes.length ? Math.min(...indexes) : -1;
}

async function visibleText(page, text) {
  const locator = page.getByText(text, { exact: false }).first();
  const box = await locator.boundingBox();
  if (!box) throw new Error(`"${text}" is not visible`);
  const viewport = page.viewportSize();
  if (box.y < 0 || box.y > (viewport ? viewport.height * 0.7 : 700)) {
    throw new Error(`"${text}" is not at the top of the page (y=${Math.round(box.y)})`);
  }
  if (box.width < 8 || box.height < 8) throw new Error(`"${text}" has no area`);
  return { y: Math.round(box.y), width: Math.round(box.width) };
}

async function runBrowser(pageUrl, timeout, checks, httpFailures, consoleErrors, pageErrors) {
  const { chromium } = await loadPlaywright();
  const browser = await launchBrowser(chromium);
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 900 } });
    page.on("console", (message) => {
      if (message.type() !== "error") return;
      const location = message.location();
      const where = location && location.url ? location.url : "";
      if (ignoredRequest(where)) return;
      consoleErrors.push({ text: message.text(), url: where });
    });
    page.on("pageerror", (error) => {
      pageErrors.push(String(error && error.message ? error.message : error));
    });
    page.on("response", (response) => {
      const status = response.status();
      const url = response.url();
      if (ignoredRequest(url)) return;
      if (status === 404 || status >= 500) httpFailures.push({ url, status });
    });
    await page.goto(pageUrl.href, { waitUntil: "domcontentloaded", timeout });
    let ready = false;
    await check(checks, "page-ready", async () => {
      await page.waitForFunction(() => {
        const canvas = document.querySelector("#mh-graph");
        const box = canvas && canvas.getBoundingClientRect();
        return box && box.width > 0 && box.height > 0 && window.__mh && window.__mh.ready && window.__mh.frames > 0;
      }, { timeout });
      ready = true;
      return {};
    });
    if (!ready) return;

    await check(checks, "mission", async () => visibleText(page, "Mission"));
    await check(checks, "mission-statement", async () => visibleText(page, "Unify formulated mathematics"));
    await check(checks, "vision", async () => visibleText(page, "Vision"));
    await check(checks, "vision-statement", async () => visibleText(page, "Make the boundary between the two visible"));

    await check(checks, "webgl-canvas", async () => {
      const size = await page.evaluate(() => {
        const canvas = document.querySelector("#mh-graph");
        const box = canvas.getBoundingClientRect();
        return {
          clientWidth: box.width,
          clientHeight: box.height,
          bufferWidth: canvas.width,
          bufferHeight: canvas.height,
        };
      });
      if (size.clientWidth < 2 || size.clientHeight < 2) throw new Error(`client box is ${size.clientWidth}x${size.clientHeight}`);
      if (size.bufferWidth < 2 || size.bufferHeight < 2) throw new Error(`buffer is ${size.bufferWidth}x${size.bufferHeight}`);
      const png = await page.locator("#mh-graph").screenshot({ type: "png" });
      const stats = pngStats(Buffer.from(png));
      if (stats.width < 2 || stats.height < 2) throw new Error("screenshot has no pixels");
      if (stats.spread < 10) throw new Error(`canvas pixels are flat (spread ${stats.spread.toFixed(1)})`);
      return {
        client: `${Math.round(size.clientWidth)}x${Math.round(size.clientHeight)}`,
        buffer: `${size.bufferWidth}x${size.bufferHeight}`,
        spread: Math.round(stats.spread),
      };
    });

    await check(checks, "search-pythagorean", async () => {
      await page.locator("#mh-q").fill("Pythagorean");
      await page.waitForSelector("#mh-hits button", { timeout });
      const buttons = page.locator("#mh-hits button");
      const count = await buttons.count();
      let index = -1;
      for (let i = 0; i < count; i++) {
        const label = await buttons.nth(i).innerText();
        if (/pythagorean theorem/i.test(label) && !/triple/i.test(label)) index = i;
      }
      if (index < 0) throw new Error("no hit titled Pythagorean theorem");
      await buttons.nth(index).click();
      await page.waitForSelector("#mh-panel:not([hidden])", { timeout });
      const text = await page.locator("#mh-panel").innerText();
      if (!text.includes("Q11518")) throw new Error("panel does not show Q11518");
      const closure = closureParagraph(text);
      if (!closure) throw new Error("panel has no axiom-closure paragraph");
      const closureLower = closure.toLowerCase();
      for (const axiom of REAL_AXIOMS) {
        if (!closureLower.includes(axiom.toLowerCase())) throw new Error(`axiom closure is missing ${axiom}`);
      }
      const section = nameMatchSection(text);
      const panelLower = text.toLowerCase();
      for (const fake of FAKE_SPINE) {
        if (closureLower.includes(fake.toLowerCase())) {
          throw new Error(`axiom closure contains the name-match step ${fake}`);
        }
        const at = panelLower.indexOf(fake.toLowerCase());
        if (at === -1) continue;
        if (section < 0 || at < section) throw new Error(`${fake} appears outside the name-match section`);
      }
      const live = await page.evaluate(() => ({
        elaborated: window.__mh && typeof window.__mh.elaborated === "function" ? window.__mh.elaborated() : null,
        spine: window.__mh && typeof window.__mh.spine === "function" ? window.__mh.spine() : null,
      }));
      if (!Array.isArray(live.elaborated)) throw new Error("elaborated axiom list is missing");
      for (const axiom of REAL_AXIOMS) {
        if (!live.elaborated.includes(axiom)) throw new Error(`elaborated() is missing ${axiom}`);
      }
      const elaboratedText = live.elaborated.join("\n");
      const spineText = Array.isArray(live.spine) ? live.spine.join("\n") : "";
      for (const fake of FAKE_SPINE) {
        if (elaboratedText.includes(fake)) throw new Error(`elaborated() contains ${fake}`);
        if (spineText.includes(fake)) throw new Error(`displayed spine contains ${fake}`);
      }
      return { hit: "Pythagorean theorem", id: "Q11518", axioms: live.elaborated };
    });

    await check(checks, "gaps-filter", async () => {
      await page.locator("#mh-status").selectOption("gap");
      const value = await page.locator("#mh-status").inputValue();
      if (value !== "gap") throw new Error(`status select is ${value}`);
      return { status: value };
    });

    await check(checks, "msc-slice", async () => {
      await page.waitForFunction(() => document.querySelectorAll("#mh-msc option").length > 1, { timeout });
      const code = await page.locator("#mh-msc").evaluate((select) => {
        const option = [...select.options].find((item) => item.value);
        return option ? option.value : "";
      });
      if (!code) throw new Error("MSC select has no area");
      await page.locator("#mh-msc").selectOption(code);
      const value = await page.locator("#mh-msc").inputValue();
      if (value !== code) throw new Error(`MSC select is ${value}, expected ${code}`);
      return { msc: value };
    });

    await check(checks, "theme-toggle", async () => {
      const before = await page.evaluate(() => document.documentElement.getAttribute("data-theme"));
      const next = before === "night" ? "day" : "night";
      await page.locator(`button[data-theme="${next}"]`).click();
      await page.waitForFunction((theme) => document.documentElement.getAttribute("data-theme") === theme, next, { timeout });
      await page.locator(`button[data-theme="${before || "night"}"]`).click();
      await page.waitForFunction((theme) => document.documentElement.getAttribute("data-theme") === theme, before || "night", { timeout });
      return { from: before, toggled: next };
    });
  } finally {
    await browser.close();
  }
}

async function main() {
  let args;
  try {
    args = parseArgs(process.argv.slice(2));
  } catch (err) {
    console.error(err.message);
    usage();
    process.exit(2);
  }
  if (args.help) {
    usage();
    process.exit(2);
  }
  const checks = [];
  for (const asset of ASSETS) checks.push(await checkAsset(args.url, asset));
  const httpFailures = [];
  const consoleErrors = [];
  const pageErrors = [];
  try {
    await runBrowser(args.url, args.timeout, checks, httpFailures, consoleErrors, pageErrors);
  } catch (err) {
    checks.push({ name: "browser", ok: false, detail: err && err.message ? err.message : String(err) });
  }
  checks.push({
    name: "console-errors",
    ok: consoleErrors.length === 0,
    count: consoleErrors.length,
    errors: consoleErrors.slice(0, 12),
  });
  checks.push({
    name: "page-errors",
    ok: pageErrors.length === 0,
    count: pageErrors.length,
    errors: pageErrors.slice(0, 12),
  });
  checks.push({
    name: "http-404-5xx",
    ok: httpFailures.length === 0,
    count: httpFailures.length,
    failures: httpFailures.slice(0, 12),
  });
  const failed = checks.filter((item) => !item.ok).map((item) => item.name);
  const summary = {
    ok: failed.length === 0,
    url: args.url.href,
    failed,
    checks,
  };
  process.stdout.write(`${JSON.stringify(summary, null, 2)}\n`);
  console.error(`e2e_preview: ${summary.ok ? "PASS" : `FAIL (${failed.join(", ")})`}`);
  process.exit(summary.ok ? 0 : 1);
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

if (invokedDirectly()) main();
