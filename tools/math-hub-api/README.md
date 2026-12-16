# Mathematics corpus search and graph API

A standalone Cloudflare Worker that serves search, concept, and gap queries for the mathematics corpus. It is not part of the `xerj.org` Pages project. This directory does not deploy `xerj.org` or `hub.xerj.org`, and it does not change their links.

The corpus files are the four artifacts produced for the hub map:

| File | Role |
|---|---|
| `data.json` | Literature records: titles, aliases, MSC codes, status, Lean declaration names |
| `graph.json` | Layout, name-match spine, dependency edges |
| `environment.json` | `collectAxioms` closure and direct constants from Lean's environment |
| `snippets.json` | Declaration source snippets |

`fixtures/` is a small slice with the same shape, including Q11518. It is not the 7,526-entry census. Point `ASSETS` or the R2 bucket at the full artifacts to serve those.

## Routes

All responses are JSON. `GET` and `OPTIONS` are allowed. Errors are `{"error","message"}` with CORS (`access-control-allow-origin: *`).

- `GET /api/health` — counts, the published census blocks, coverage, and the mathlib / Lean / Batteries / formal-conjectures pins.
- `GET /api/search?q=&status=&msc=&limit=` — BM25 over titles, aliases, Wikipedia labels, Q-ids, MSC 2020 codes, Lean declaration names, summaries, and snippets. `status` is `formalized`, `partly`, `statement-only`, `missing`, or `gap` (anything not formalized). `msc=51` matches `51` and `51M04`, not `5`. `limit` is 1–50, default 20.
- `GET /api/concept/:id` — the literature record, the snippet, the axiom closure from `environment.json`, and the graph spine kept apart as a name match. Reverse dependencies are `usedBy`. `blockers` are gap concepts this record depends on. `blocks` are concepts that depend on this one.
- `GET /api/gaps?msc=&limit=` — `missing` and `statement-only` concepts. Score is `blocks + connected concepts + distinct MSC areas` among the concept and its neighbours. Higher means it sits on more of the graph.

The name-match spine can contain `Inhabited`, `Option`, `Stream`, and `identity`. Those names are not the kernel axiom closure. For Q11518 the closure is `propext`, `Classical.choice`, and `Quot.sound`.

Search is lexical BM25. It is not the neural embedder.

## Run locally

```bash
cd tools/math-hub-api
npm install
npm test
node src/serve.mjs --dir fixtures
```

`npm test` checks BM25, every route (fixtures, a fake R2 binding, a fake assets binding, and the HTTP server), then runs the preview verifier against the mock page in `tests/preview/`.

`npx wrangler dev` uses the same Worker. R2 binding `CORPUS` is simulated locally and is empty until you put objects in it; reads then fall through to `./fixtures`.

To serve the full corpus, either:

- put `data.json`, `graph.json`, `environment.json`, and `snippets.json` in the directory named by `[assets].directory`, or
- upload those four keys to the R2 bucket `xerj-math-corpus`.

R2 wins for each key that exists. This repo does not create the bucket and does not deploy the Worker.

## Preview verifier

`tests/e2e_preview.mjs` checks one preview URL: the eight hub files, a headless Chrome pass (no console errors, no uncaught exceptions, no 404 or 5xx except `/favicon.ico`), Mission and Vision at the top, a WebGL canvas with non-zero size and a non-flat frame, search for `Pythagorean` opening Q11518 on the real axiom closure, and the gaps, MSC, and day/night controls.

```bash
node tests/e2e_preview.mjs http://127.0.0.1:4173/
node tests/e2e_preview.mjs https://math-preview.hub.xerj.org/
```

The second URL is not deployed by this change. The script exits `0` on success, `1` on a failed check, and `2` on usage errors. Stdout is the JSON summary.

It uses Playwright and prefers a local Google Chrome (`channel: "chrome"`). `npm install` in this directory is enough when Chrome is already installed; otherwise `npx playwright install chromium`.
