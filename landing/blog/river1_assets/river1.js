/* ==========================================================================
   XERJ x Model.Surgery | River-1-Base Interactive 3D/2D Dissection & Forensics
   Proven Findings Only (real measured telemetry from /blog/river1_assets/river1_data.json)
   ========================================================================== */

const THREE_CDN = "/blog/river1_assets/three.module.min.js";

const COLORS = {
  marin: 0x2563eb,
  ds: 0xd97706,
  kimi: 0x059669,
  river: 0x7c3aed,
  cliff: 0xdc2626,
  brand: 0xffc400,
};

let DATA = null;
let state = {
  theme: "day",
  mode: "provenance",      // provenance | cliff | dormancy | spectrogram
  origin: "all",           // all | marin | ds | kimi | river
  viewMode: "3d",          // 3d | 2d (auto-2d on iPhone Lockdown Mode / non-WebGL browsers)
  webglOk: false,
  explode: 0.35,           // 0..1
  layer: 51,               // 0..61
  autoOrbit: true,
  track: "gate_med",
  proofTab: "marin",
  computeSc: "headline",
  teacherMetric: "word2",
  leakTab: "anthropic",
};

const ORGAN_DOSSIERS = {
  all: {
    border: "var(--z-brand)",
    kicker: "FULL ANATOMY VIEW · ALL 4 DONOR FAMILIES VISIBLE",
    title: "ALL BORROWED ORGANS ACTIVE",
    text: "Click any of the four donor cards across the top (<b>DeepSeek-V4.1</b>, <b>Kimi-K3</b>, <b>Marin-Mochi</b>, or <b>Nemotron/Qwen + Cliff</b>) to isolate its organs in 3D while ghosting everything else to <code>7%</code> opacity.",
    cols: [
      ["CODE & ORGAN BLUEPRINTS", "Marin-Mochi (1,180 names), DeepSeek (Engram / DS-mHC / MLA), Kimi-K3 (<code>rtok</code>), Tinker CLI."],
      ["INTERNAL SURGICAL SCARS", "<code>L50→L51</code> NVFP4/MXFP8 cliff, <code>L0–L6</code> MuonH dormancy, <code>L61</code> Sink <code>#1465</code>, 2-ULP clock."],
      ["LIVE SYNTHETIC RECEIPTS", "Verbatim Nemotron, Qwen + <code>Q36_IMATRIX</code>, Claude-4.5 filepath, OpenHands & GSM8K/GPQA."],
    ],
    cam: { theta: 0.72, phi: 1.16, radius: 41.0, explode: 0.32, layer: 51 },
  },
  ds: {
    border: "var(--c-ds)",
    kicker: "ISOLATED IN 3D · HEART & ARTERIES · REST GHOSTED TO 7%",
    title: "DONOR 01 · DEEPSEEK-V4.1 ORGANS",
    text: "<b>Highlighted in Vivid Amber:</b> Twin host-DRAM <b>Engram Lookup Lobes</b> (L1 & L30, <code>234.7B</code> BF16), the 4 vertical <b>DS-mHC Sinkhorn Arteries</b> (Stream 3 = <code>31.7%</code> control bus), and all <b>16 Proj-MLA blocks</b>.",
    cols: [
      ["EXACT CODE PORTED", "Algebraically cracked SplitMix64 seed <code>0 + 10007 × L</code> + <code>100.0000%</code> SHA-256 identical Engram normalizer + legacy <code>engram_gate(smooth=False)</code>."],
      ["INHERITED BUG PROOF", "Verbatim normalizer strips Indic spacing vowel signs (<code>Mc</code>), collapsing <code>60.25%</code> of Indic vocab (up to 44 syllables/bucket) & <code>43.74%</code> of accented Latin."],
      ["OPPOSITE DECAY PHYSICS", "River Engram tables decay DOWN (<code>0.632 → 0.476</code>) under AdamW, opposite DeepSeek-4.1 growing UP (<code>0.816 → 0.916</code>)."],
    ],
    cam: { theta: -0.78, phi: 1.18, radius: 39.5, explode: 0.56, layer: 30 },
  },
  kimi: {
    border: "var(--c-kimi)",
    kicker: "ISOLATED IN 3D · HEAD & VOICE SHELL · REST GHOSTED TO 7%",
    title: "DONOR 02 · MOONSHOT KIMI-K3 ORGANS",
    text: "<b>Highlighted in Vivid Emerald:</b> The bottom <b>Token Embedding Shell</b> (<code>V=128,256</code>) and top <b>Untied Output_Proj LM Head</b> cap, wrapped verbatim in Moonshot AI's Kimi-K3 tokenizer contract.",
    cols: [
      ["EXACT CODE BORROWED", "River's own Rust crate <code>riverai-org/rtok</code> literally parses <code>River-1-Base/tokenizer.json</code> as <code>Model::Kimi</code>."],
      ["OFFSET FINGERPRINT", "Exact 332-char regex, all <code>16/16</code> Kimi special tokens (incl. <code>&lt;osagent_mode&gt;</code>) shifted by exact offset <code>-35,584</code>, plus <code>240</code> reserved slots."],
      ["2-ULP RADIOMETRIC CLOCK", "255/256 unused special tokens collapsed to <code>cos=0.999999</code> (2 BF16 ULPs, 127× tighter than Marin-Mochi), proving ~544K steps + <code>1.6%</code> rare-script multiplexer."],
    ],
    cam: { theta: 0.42, phi: 0.88, radius: 40.0, explode: 0.52, layer: 61 },
  },
  marin: {
    border: "var(--c-marin)",
    kicker: "ISOLATED IN 3D · SPINE & RIBCAGE · REST GHOSTED TO 7%",
    title: "DONOR 03 · MARIN-MOCHI (GRUGMOE)",
    text: "<b>Highlighted in Vivid Cobalt:</b> The 62-layer <b>LatentMoE (<code>H/2</code>) Skeleton</b>, <b>46 SWA Attention Blocks</b>, <b>3-site 4-tap ShortConvs</b>, <b>Rank-128 Gated RMSNorms</b>, and <b>Hyperball MuonH</b> dynamics across L0–L50.",
    cols: [
      ["VERBATIM CODE DIFF", "<code>1,180 / 2,949</code> (<code>40.0%</code>) internal JAX tensor names & <code>[in, out]</code> orientation + <code>13 / 13</code> magic constants (<code>renorm=2.5</code>, <code>qk_mult=1.3</code>, <code>XSA 1e-6</code>)."],
      ["DEAD CODE FOSSILS", "Carries unused <code>global_kv_heads</code> scaled <code>6→8</code> (exact 4/3×) and JAX <code>lax.scan</code> artifact <code>stored_kv_heads</code> inside PyTorch code."],
      ["MUONH DORMANCY FUNNEL", "<code>93.82%</code> SwiGLU neurons dead in L0 (<code>0.000%</code> exact zeros, <code>93.1%</code> tiny <code>&lt;1e-6</code> normals) and <code>85%</code> dead L0 shared experts, matching Marin's Hyperball optimizer."],
    ],
    cam: { theta: 0.92, phi: 1.18, radius: 39.0, explode: 0.50, layer: 20 },
  },
  river: {
    border: "var(--c-river)",
    kicker: "ISOLATED IN 3D · NERVES & PRECISION FRACTURE · REST GHOSTED TO 7%",
    title: "NEMOTRON / QWEN + L50→L51 CLIFF",
    text: "<b>Highlighted in Vivid Violet + Crimson Cliff + Yellow Sink #1465:</b> River's <code>L51–L61</code> <b>MXFP8 Crown</b>, the 5-tensor zero-overlap <b>L50→L51 precision seam</b>, <b>L61 Sink #1465</b>, Tinker CLI, and live synthetic traces.",
    cols: [
      ["PRECISION SEAM", "<code>15/16</code> blind detectors lock on <code>L50→L51</code> (<code>p=1.08e-5</code>): <code>attn_gate -10.1×</code>, <code>sconv +23.2×</code>, <code>router_bias -85.5×</code>, <code>latent_norm -4.13×</code>."],
      ["VERBATIM DATA LEAKS", "Live API caught <b>Nemotron</b> (<code>&lt;extra_id_1&gt;</code>), <b>Qwen</b> (<code>Q36_IMATRIX</code>), <b>Claude-4.5</b> (filepath), <b>OpenHands</b> & GSM8K/GPQA/HumanEval."],
      ["REAL COMPUTE AUDIT", "True GB300 silicon MFU = <code>20.0–27.8%</code> (not 57.3%); <code>25.0d</code> + <code>8.8d</code> River-0; <code>22.24 TB</code> MuonH state; <code>$18–33M</code> real 60-day burst."],
    ],
    cam: { theta: 0.55, phi: 0.94, radius: 35.5, explode: 0.48, layer: 51 },
  },
};

function selectOrganDonor(originKey) {
  const next = (state.origin === originKey && originKey !== "all") ? "all" : originKey;
  state.origin = next;
  if (state.mode !== "provenance") {
    state.mode = "provenance";
    document.querySelectorAll("#r1-mode-pills .pill-btn").forEach((b) => b.classList.toggle("active", b.dataset.mode === "provenance"));
  }
  document.querySelectorAll("#organ-deck .organ-card").forEach((c) => {
    const isAct = c.dataset.origin === next;
    c.classList.toggle("active", isAct);
    c.classList.toggle("dimmed", next !== "all" && !isAct);
  });
  const showAllBtn = document.getElementById("btn-show-all-organs");
  if (showAllBtn) showAllBtn.classList.toggle("active", next === "all");

  const info = ORGAN_DOSSIERS[next] || ORGAN_DOSSIERS.all;
  const dos = document.getElementById("organ-dossier");
  if (dos) dos.style.borderLeftColor = info.border;
  const kk = document.getElementById("od-kicker");
  const tt = document.getElementById("od-title");
  const tx = document.getElementById("od-text");
  const cc = document.getElementById("od-cols");
  if (kk) kk.textContent = info.kicker;
  if (tt) tt.textContent = info.title;
  if (tx) tx.innerHTML = info.text;
  if (cc) cc.innerHTML = info.cols.map(([h, b]) => `<div class="exp-item"><b>${h}</b>${b}</div>`).join("");

  state.explode = info.cam.explode;
  updateInspector(info.cam.layer);
  if (state.viewMode === "2d") {
    render2DBlueprint();
  } else {
    if (sceneApi && sceneApi.focusCam) sceneApi.focusCam(info.cam.theta, info.cam.phi, info.cam.radius);
    if (sceneApi) sceneApi.syncVisuals();
  }
}

// ---------------- Theme Switcher ----------------
const htmlEl = document.documentElement;
const themeBtn = document.getElementById("theme-toggle");
function setTheme(next) {
  state.theme = next;
  htmlEl.setAttribute("data-theme", next);
  themeBtn.textContent = next === "day" ? "NIGHT MODE" : "DAY MODE";
  if (sceneApi) sceneApi.syncTheme(next);
  if (state.viewMode === "2d") render2DBlueprint();
  renderCliffSvg();
  renderEngramChart();
  renderTeacherChart();
}
themeBtn.addEventListener("click", () => setTheme(state.theme === "day" ? "night" : "day"));

// ---------------- Lightbox ----------------
const lbModal = document.getElementById("lb-modal");
const lbImg = document.getElementById("lb-img");
document.querySelectorAll(".plate-img").forEach((img) => {
  img.addEventListener("click", () => {
    lbImg.src = img.src; lbImg.alt = img.alt; lbModal.classList.add("open");
  });
});
lbModal.addEventListener("click", () => lbModal.classList.remove("open"));
document.addEventListener("keydown", (e) => { if (e.key === "Escape") lbModal.classList.remove("open"); });

// ---------------- Compact Clicked-Layer Strip ----------------
function updateInspector(layerIdx) {
  if (!DATA) return;
  const i = Math.max(0, Math.min(61, Math.round(layerIdx)));
  state.layer = i;
  const L = DATA.layers[i];

  const tEl = document.getElementById("insp-title");
  if (tEl) tEl.textContent = `CLICKED 3D LAYER: L${i}${L.engram ? " + ENGRAM" : ""}`;
  const badge = document.getElementById("insp-badge");
  if (badge) {
    badge.textContent = `${L.type} · ${L.zone}`;
    badge.className = "insp-badge" + (L.zone === "MXFP8" ? " mxfp8" : "");
  }
  const mEl = document.getElementById("insp-metrics");
  if (mEl) {
    mEl.textContent = `Gate L2 ${L.gate_med.toFixed(2)} (${L.gate_weak}/64 wk) · SConv ${L.sconv_attn.toFixed(2)}/${L.sconv_mlp.toFixed(2)} · Dead ${L.dead.toFixed(1)}% · Latent ${L.lat_rms.toFixed(1)}`;
  }

  let note = "";
  if (i === 0) note = "Marin Hyperball MuonH: 93.82% SwiGLU neurons dormant (<1e-6 normals, 0% zeros); 85% dead shared experts.";
  else if (i === 1 || i === 30) note = `DeepSeek Engram Lobe (117.3B host DRAM): SplitMix64 seed 10007×${i}=${10007 * i} & 100% SHA-256 normalizer.`;
  else if (i === 50) note = "Final NVFP4 layer immediately before the 5-tensor zero-overlap L50→L51 precision cliff.";
  else if (i === 51) note = "NVFP4→MXFP8 Cliff (p=1.08e-5): all 64/64 gate heads drop 5.3×; ShortConv jumps +27.5×; latent_norm -4.13×.";
  else if (i === 60) note = "Pre-readout SWA rebound (gate 3.49) ahead of terminal forced-MLA readout at L61.";
  else if (i === 61) note = "Terminal MLA + Sink-Expert #1465 → final.mhc readout → Kimi-wrapped output_proj (2-ULP clock).";
  else if (i <= 6) note = `Early MuonH funnel (${L.dead.toFixed(1)}% dormant SwiGLU on Hyperball ||W||F=${L.frob.toFixed(1)}).`;
  else if (i >= 52) note = `Post-cliff MXFP8 crown: elevated ShortConv tap-0 RMS (${L.sconv_mlp.toFixed(2)}), compressed gate L2 (${L.gate_med.toFixed(2)}).`;
  else note = `Steady NVFP4 bulk: ${L.mla ? "DeepSeek Proj-MLA global context" : "Marin SWA 64Q/16KV"} + 1,536-expert LatentMoE.`;
  const nEl = document.getElementById("insp-note");
  if (nEl) nEl.textContent = note;

  const mhcSl = document.getElementById("sl-mhc-layer");
  if (mhcSl) mhcSl.value = String(i);
  renderMhcPanel(i);
  renderCliffSvg();
  if (state.viewMode === "2d") render2DBlueprint();
  if (sceneApi) sceneApi.syncLayer(i);
}

// ==========================================================================
// INTERACTIVE 2D SVG ARCHITECTURAL ORGAN BLUEPRINT (iPhone Lockdown / No-WebGL)
// ==========================================================================
function hexStr(n) { return "#" + (n & 0xffffff).toString(16).padStart(6, "0"); }

function supportsWebGL() {
  try {
    const c = document.createElement("canvas");
    const gl = c.getContext("webgl2", { failIfMajorPerformanceCaveat: false })
            || c.getContext("webgl", { failIfMajorPerformanceCaveat: false })
            || c.getContext("experimental-webgl");
    return Boolean(gl && typeof gl.getParameter === "function");
  } catch {
    return false;
  }
}

function render2DBlueprint() {
  const host2d = document.getElementById("r1-2d-host");
  if (!host2d || !DATA) return;

  const dark = state.theme === "night";
  const ink = dark ? "#f4f2ec" : "#1a1a1a";
  const mute = dark ? "#a8a49d" : "#4a4843";
  const plateBg = dark ? "#14151c" : "#ffffff";
  const gridCol = dark ? "#22242e" : "#e8e5dc";
  const mode = state.mode;
  const filt = state.origin;

  if (mode === "spectrogram") {
    // Interactive 2D 62x64 attn_gate heatmap fallback (zero WebGL needed!)
    const g62 = DATA.gate_62x64;
    const W = 680, H = 460, pL = 56, pR = 26, pT = 36, pB = 42;
    const cw = (W - pL - pR) / 64, ch = (H - pT - pB) / 62;
    let out = `<svg viewBox="0 0 ${W} ${H}" role="img" aria-label="2D 62x64 attn_gate spectrogram heatmap">`;
    out += `<rect width="${W}" height="${H}" fill="${dark ? "#0e0f14" : "#f3f2ec"}"/>`;
    out += `<text x="${pL}" y="22" font-family="var(--font-mono)" font-size="11" font-weight="700" fill="${ink}">2D SPECTROGRAM FALLBACK · 62 LAYERS × 64 ATTN_GATE HEADS (CLICK ANY ROW)</text>`;
    for (let li = 0; li < 62; li++) {
      const y = pT + (61 - li) * ch;
      out += `<g class="svg2d-layer" data-layer="${li}">`;
      for (let hi = 0; hi < 64; hi++) {
        const val = g62[li][hi];
        const norm = Math.max(0, Math.min(1, val / 6.5));
        const col = hexStr(li >= 51 ? lerpColorHex(0x1e3a8a, 0xdc2626, norm) : heatColor(norm));
        out += `<rect x="${(pL + hi * cw).toFixed(1)}" y="${y.toFixed(1)}" width="${(cw + 0.4).toFixed(1)}" height="${(ch + 0.4).toFixed(1)}" fill="${col}"/>`;
      }
      if (li === state.layer) {
        out += `<rect x="${pL - 1}" y="${y.toFixed(1)}" width="${(W - pL - pR + 2).toFixed(1)}" height="${ch.toFixed(1)}" fill="none" stroke="#ffc400" stroke-width="2"/>`;
      }
      out += `</g>`;
    }
    const cliffY = pT + (61 - 50.5) * ch;
    out += `<line x1="${pL - 8}" y1="${cliffY.toFixed(1)}" x2="${W - pR + 6}" y2="${cliffY.toFixed(1)}" stroke="#dc2626" stroke-width="2.2" stroke-dasharray="6,4"/>`;
    out += `<text x="${W - pR}" y="${(cliffY - 5).toFixed(1)}" text-anchor="end" font-family="var(--font-mono)" font-size="10.5" font-weight="700" fill="#dc2626">L50→L51 NVFP4/MXFP8 CLIFF</text>`;
    [0, 15, 30, 50, 61].forEach((li) => {
      const y = pT + (61 - li + 0.5) * ch;
      out += `<text x="${pL - 8}" y="${(y + 3).toFixed(1)}" text-anchor="end" font-family="var(--font-mono)" font-size="9.5" font-weight="700" fill="${mute}">L${li}</text>`;
    });
    out += `<text x="${(pL + W - pR) / 2}" y="${H - 14}" text-anchor="middle" font-family="var(--font-mono)" font-size="10" fill="${mute}">ATTENTION HEAD INDEX (0 → 63)</text>`;
    out += `</svg>`;
    host2d.innerHTML = out;
    host2d.querySelectorAll(".svg2d-layer").forEach((g) => g.addEventListener("click", () => updateInspector(Number(g.dataset.layer))));
    return;
  }

  // Modes 01 (Organ Donors), 02 (Cliff), 03 (MuonH & Sink): Cohesive 2D 62-Layer Blueprint
  const W = 680, H = 466;
  const cx = 342, yTop = 26, yBot = 446, capH = 20, gapCap = 8;
  const stackTop = yTop + capH + gapCap, stackBot = yBot - capH - gapCap;
  const step = (stackBot - stackTop) / 62, slabH = Math.max(3.6, step * 0.74);
  const ly = (i) => stackBot - (i + 0.5) * step;

  const spineW = 104, spineX = cx - 26;
  const attnX = spineX + spineW + 8, attnW = 48;
  const railX0 = spineX - 28, railGap = 6.2;
  const engW = 68, engH = 30, engX = railX0 - engW - 12;

  const opKimi = (mode === "provenance" && filt !== "all" && filt !== "kimi") ? 0.11 : 1.0;
  const opDs   = (mode === "provenance" && filt !== "all" && filt !== "ds")   ? 0.11 : 1.0;
  const opCliff = (mode === "cliff" || (mode === "provenance" && (filt === "all" || filt === "river"))) ? 1.0 : 0.12;

  let out = `<svg viewBox="0 0 ${W} ${H}" role="img" aria-label="Interactive 2D 62-layer River-1-Base organ blueprint">`;
  out += `<defs><pattern id="g2d" width="22" height="22" patternUnits="userSpaceOnUse"><path d="M 22 0 L 0 0 0 22" fill="none" stroke="${gridCol}" stroke-width="1"/></pattern></defs>`;
  out += `<rect width="${W}" height="${H}" fill="${dark ? "#0e0f14" : "#f3f2ec"}"/>`;
  out += `<rect width="${W}" height="${H}" fill="url(#g2d)"/>`;

  // Mounting architectural plate
  const plateX = engX - 14, plateW = (attnX + attnW + 24) - plateX;
  out += `<rect x="${plateX}" y="${yTop - 10}" width="${plateW}" height="${(yBot - yTop) + 20}" rx="8" fill="${plateBg}" fill-opacity="0.78" stroke="${ink}" stroke-width="1.5"/>`;

  // Layer ruler ticks
  [0, 15, 30, 50, 61].forEach((tl) => {
    const ty = ly(tl);
    out += `<line x1="${plateX + 3}" y1="${ty.toFixed(1)}" x2="${plateX + 10}" y2="${ty.toFixed(1)}" stroke="${mute}" stroke-width="1"/>`;
    out += `<text x="${plateX + 12}" y="${(ty + (tl === 50 ? 8.5 : 3)).toFixed(1)}" font-family="var(--font-mono)" font-size="8.5" font-weight="700" fill="${mute}">L${tl}</text>`;
  });

  // 1. DeepSeek 4 vertical DS-mHC arteries
  out += `<g opacity="${opDs}">`;
  const rTop = ly(61) - slabH * 0.5, rBot = ly(0) + slabH * 0.5;
  for (let s = 0; s < 4; s++) {
    const rx = railX0 + s * railGap;
    out += `<line x1="${rx.toFixed(1)}" y1="${rTop.toFixed(1)}" x2="${rx.toFixed(1)}" y2="${rBot.toFixed(1)}" stroke="${ink}" stroke-width="${s === 3 ? 5 : 4.2}" stroke-linecap="round"/>`;
    out += `<line x1="${rx.toFixed(1)}" y1="${rTop.toFixed(1)}" x2="${rx.toFixed(1)}" y2="${rBot.toFixed(1)}" stroke="${s === 3 ? "#ffc400" : "#d97706"}" stroke-width="${s === 3 ? 3.2 : 2.5}" stroke-linecap="round"/>`;
  }
  out += `</g>`;

  // 2. All 62 clickable layers (Spine + SWA/MLA Attention)
  for (let i = 0; i < 62; i++) {
    const L = DATA.layers[i], yc = ly(i), y0 = yc - slabH * 0.5;
    const isMx = i >= 51, isMla = Boolean(L.mla);
    let mCol, aCol, mw = spineW, aw = attnW * (isMla ? 1.08 : 0.86), mOp = 1.0, aOp = 1.0;

    if (mode === "provenance") {
      mCol = isMx ? "#7c3aed" : "#2563eb";
      aCol = isMla ? "#d97706" : (isMx ? "#8b5cf6" : "#3b82f6");
      const shrink = i <= 6 ? (L.dead / 100) * 16 : 0;
      mw = spineW - shrink;
      mOp = (filt === "all" || (isMx ? filt === "river" : filt === "marin")) ? 0.98 : 0.11;
      aOp = (filt === "all" || (isMla ? filt === "ds" : filt === "marin")) ? 0.98 : 0.11;
    } else if (mode === "cliff") {
      mw = Math.min(spineW * 1.18, spineW * (0.45 + L.sconv_mlp / 3.0));
      aw = Math.min(attnW * 1.3, attnW * (0.35 + L.gate_med / 4.2));
      mCol = isMx ? "#dc2626" : "#3b536f";
      aCol = isMx ? "#ffc400" : "#2563eb";
    } else {
      const dn = Math.min(1, L.dead / 95);
      mw = spineW * (1 - dn * 0.36);
      mCol = i === 61 ? "#ffc400" : hexStr(lerpColorHex(0x059669, 0xdc2626, dn));
      aCol = L.gate_weak > 32 ? "#dc2626" : "#3b536f";
    }

    const mx = spineX + (spineW - mw) * 0.5;
    out += `<g class="svg2d-layer" data-layer="${i}">`;
    out += `<rect x="${mx.toFixed(1)}" y="${y0.toFixed(1)}" width="${mw.toFixed(1)}" height="${slabH.toFixed(2)}" fill="${mCol}" opacity="${mOp}" rx="0.8"/>`;
    out += `<rect x="${attnX.toFixed(1)}" y="${y0.toFixed(1)}" width="${aw.toFixed(1)}" height="${slabH.toFixed(2)}" fill="${aCol}" opacity="${aOp}" rx="0.8"/>`;
    if (i === state.layer) {
      out += `<rect x="${(railX0 - 6).toFixed(1)}" y="${(y0 - 1.5).toFixed(1)}" width="${(attnX + attnW * 1.15 - railX0 + 10).toFixed(1)}" height="${(slabH + 3).toFixed(1)}" fill="none" stroke="#ffc400" stroke-width="2"/>`;
    }
    out += `</g>`;
  }

  // 3. Twin Protruding DeepSeek Engram Memory Lobes (L1 & L30)
  out += `<g opacity="${opDs}">`;
  [30, 1].forEach((el) => {
    const yc = ly(el), ey = yc - engH * 0.5;
    out += `<g class="svg2d-layer" data-layer="${el}">`;
    out += `<rect x="${engX + engW}" y="${(yc - 3).toFixed(1)}" width="${(spineX - engX - engW).toFixed(1)}" height="6" fill="#f59e0b" stroke="${ink}" stroke-width="1"/>`;
    out += `<rect x="${engX}" y="${ey.toFixed(1)}" width="${engW}" height="${engH}" rx="3" fill="#d97706" stroke="${ink}" stroke-width="1.5"/>`;
    out += `<rect x="${engX + 4}" y="${(yc - 6.5).toFixed(1)}" width="${engW - 8}" height="13" rx="2" fill="#111113" fill-opacity="0.85"/>`;
    out += `<text x="${engX + engW * 0.5}" y="${(yc + 3).toFixed(1)}" text-anchor="middle" font-family="var(--font-mono)" font-size="8.5" font-weight="700" fill="#ffc400">ENGRAM L${el}</text>`;
    out += `</g>`;
  });
  out += `</g>`;

  // 4. Kimi-K3 Emerald Caps (Top LM Head & Bottom Tokenizer Shell)
  const capX = railX0 - 4, capW = (attnX + attnW * 1.08) - capX + 4;
  out += `<g opacity="${opKimi}">`;
  out += `<g class="svg2d-layer" data-layer="61"><rect x="${capX}" y="${yTop}" width="${capW}" height="${capH}" rx="3" fill="#059669" stroke="${ink}" stroke-width="1.5"/><text x="${capX + capW * 0.5}" y="${yTop + 13.5}" text-anchor="middle" font-family="var(--font-mono)" font-size="9" font-weight="700" fill="#ffffff">KIMI-K3 LM HEAD (2-ULP CLOCK)</text></g>`;
  out += `<g class="svg2d-layer" data-layer="0"><rect x="${capX}" y="${yBot - capH}" width="${capW}" height="${capH}" rx="3" fill="#059669" stroke="${ink}" stroke-width="1.5"/><text x="${capX + capW * 0.5}" y="${yBot - capH + 13.5}" text-anchor="middle" font-family="var(--font-mono)" font-size="9" font-weight="700" fill="#ffffff">KIMI-K3 SHELL (rtok Model::Kimi)</text></g>`;
  out += `</g>`;

  // 5. L61 Yellow Sink #1465 Beacon + Crimson L50->L51 Cliff
  const cliffY = (ly(50) + ly(51)) * 0.5;
  out += `<g opacity="${opCliff}">`;
  out += `<rect x="${engX - 8}" y="${(cliffY - 4).toFixed(1)}" width="${(attnX + attnW * 1.15 - engX + 18).toFixed(1)}" height="8" fill="#dc2626" fill-opacity="0.22"/>`;
  out += `<line x1="${engX - 8}" y1="${cliffY.toFixed(1)}" x2="${(attnX + attnW * 1.15 + 10).toFixed(1)}" y2="${cliffY.toFixed(1)}" stroke="#dc2626" stroke-width="2.4" stroke-dasharray="6,3"/>`;
  const sx = spineX - 2, sy = ly(61);
  out += `<polygon class="svg2d-layer" data-layer="61" points="${sx},${sy - 6.5} ${sx + 6.5},${sy} ${sx},${sy + 6.5} ${sx - 6.5},${sy}" fill="#ffc400" stroke="#111113" stroke-width="1.6"/>`;
  out += `</g>`;

  // 6. Clean side callout pills directly anchored to organs (zero overlap!)
  const callouts = [
    { side: "L", y: yTop + 10, tx: capX - 3, ty: yTop + 10, col: "#059669", lbl: "KIMI-K3 CAP", sub: "2-ULP Clock", op: opKimi },
    { side: "L", y: ly(30), tx: engX - 2, ty: ly(30), col: "#d97706", lbl: "DEEPSEEK ENGRAM", sub: "235B · 10007×L", op: opDs },
    { side: "L", y: ly(1), tx: engX - 2, ty: ly(1), col: "#d97706", lbl: "ENGRAM L1 · Mc BUG", sub: "4× DS-mHC Rails", op: opDs },
    { side: "R", y: ly(57), tx: attnX + attnW + 3, ty: ly(57), col: "#7c3aed", lbl: "MXFP8 + TRACES", sub: "Nemotron/Qwen", op: opCliff },
    { side: "R", y: cliffY + 24, tx: attnX + attnW * 1.15 + 8, ty: cliffY, col: "#dc2626", lbl: "L50→L51 CLIFF", sub: "NVFP4→MXFP8", op: opCliff },
    { side: "R", y: ly(22), tx: attnX + attnW + 3, ty: ly(22), col: "#2563eb", lbl: "MARIN-MOCHI 62L", sub: "1,180 JAX Names", op: (mode === "provenance" && filt !== "all" && filt !== "marin") ? 0.11 : 1.0 },
  ];
  callouts.forEach((c) => {
    const bx = c.side === "L" ? 14 : 514, bw = 152, bh = 36, by = c.y - bh * 0.5;
    const lx1 = c.side === "L" ? bx + bw : bx;
    out += `<g opacity="${c.op}">`;
    out += `<line x1="${lx1}" y1="${c.y.toFixed(1)}" x2="${c.tx.toFixed(1)}" y2="${c.ty.toFixed(1)}" stroke="${c.col}" stroke-width="2"/>`;
    out += `<circle cx="${c.tx.toFixed(1)}" cy="${c.ty.toFixed(1)}" r="4.2" fill="${c.col}" stroke="${plateBg}" stroke-width="1.6"/>`;
    out += `<rect x="${bx}" y="${by.toFixed(1)}" width="${bw}" height="${bh}" fill="${plateBg}" stroke="${c.col}" stroke-width="1.6"/>`;
    out += `<rect x="${bx}" y="${by.toFixed(1)}" width="5" height="${bh}" fill="${c.col}"/>`;
    out += `<text x="${bx + 11}" y="${(by + 15).toFixed(1)}" font-family="var(--font-mono)" font-size="10" font-weight="700" fill="${c.col}">${c.lbl}</text>`;
    out += `<text x="${bx + 11}" y="${(by + 28).toFixed(1)}" font-family="var(--font-mono)" font-size="9" fill="${mute}">${c.sub}</text>`;
    out += `</g>`;
  });

  out += `</svg>`;
  host2d.innerHTML = out;
  host2d.querySelectorAll(".svg2d-layer").forEach((g) => g.addEventListener("click", () => updateInspector(Number(g.dataset.layer))));
}

function setViewMode(nextMode) {
  const want = (nextMode === "3d" && state.webglOk) ? "3d" : "2d";
  state.viewMode = want;
  const h3 = document.getElementById("r1-3d-host");
  const h2 = document.getElementById("r1-2d-host");
  const pins = document.getElementById("r1-pin-layer");
  const badge = document.getElementById("r1-render-badge");
  const vmBtn = document.getElementById("btn-view-mode");
  const orbBtn = document.getElementById("btn-orbit");
  const rstBtn = document.getElementById("btn-reset");

  if (want === "2d") {
    if (h3) h3.style.display = "none";
    if (pins) pins.style.display = "none";
    if (h2) h2.classList.add("active");
    if (orbBtn) orbBtn.style.display = "none";
    if (rstBtn) rstBtn.style.display = "none";
    if (vmBtn) {
      vmBtn.textContent = state.webglOk ? "VIEW: 2D (SWITCH 3D)" : "2D BLUEPRINT (NO-WEBGL)";
      vmBtn.classList.add("active");
    }
    if (badge) badge.textContent = state.webglOk
      ? "Interactive 2D SVG Blueprint · Click any layer or donor card"
      : "Interactive 2D SVG Blueprint (iPhone Lockdown / No-WebGL Fallback) · Click any layer";
    render2DBlueprint();
  } else {
    if (h2) h2.classList.remove("active");
    if (h3) h3.style.display = "block";
    if (pins) pins.style.display = "block";
    if (orbBtn) orbBtn.style.display = "";
    if (rstBtn) rstBtn.style.display = "";
    if (vmBtn) {
      vmBtn.textContent = "VIEW: 3D (SWITCH 2D)";
      vmBtn.classList.remove("active");
    }
    if (badge) badge.textContent = "Interactive WebGL 3D (Three.js) · Drag to orbit · Scroll to zoom · Click any layer";
    if (sceneApi) sceneApi.syncVisuals();
  }
}

// ==========================================================================
// 3D DISSECTION ENGINE (Self-Hosted Three.js WebGL + Auto-2D SVG Fallback)
// ==========================================================================
let sceneApi = null;

function lerpColorHex(a, b, t) {
  const ar = (a >> 16) & 255, ag = (a >> 8) & 255, ab = a & 255;
  const br = (b >> 16) & 255, bg = (b >> 8) & 255, bb = b & 255;
  return (Math.round(ar + (br - ar) * t) << 16) | (Math.round(ag + (bg - ag) * t) << 8) | Math.round(ab + (bb - ab) * t);
}
function heatColor(t) {
  const c = Math.max(0, Math.min(1, t));
  if (c < 0.35) return lerpColorHex(0x1d4ed8, 0x059669, c / 0.35);
  if (c < 0.7)  return lerpColorHex(0x059669, 0xffc400, (c - 0.35) / 0.35);
  return lerpColorHex(0xffc400, 0xdc2626, (c - 0.7) / 0.3);
}

async function init3DStage() {
  const host = document.getElementById("r1-3d-host");
  const force2d = new URLSearchParams(window.location.search).get("view") === "2d";

  if (!supportsWebGL()) {
    state.webglOk = false;
    sceneApi = { syncVisuals: () => {}, syncTheme: () => {}, syncLayer: () => {}, resetCam: () => {} };
    setViewMode("2d");
    return;
  }

  try {
    const THREE = await import(THREE_CDN);
    const renderer = new THREE.WebGLRenderer({ antialias: true, alpha: false, powerPreference: "high-performance" });
    renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, 2));
    renderer.setSize(host.clientWidth, host.clientHeight);
    host.innerHTML = "";
    host.appendChild(renderer.domElement);

    const scene = new THREE.Scene();
    const camera = new THREE.PerspectiveCamera(40, host.clientWidth / host.clientHeight, 0.1, 200);

    scene.add(new THREE.AmbientLight(0xffffff, 0.78));
    const dir1 = new THREE.DirectionalLight(0xffffff, 0.85); dir1.position.set(16, 26, 18); scene.add(dir1);
    const dir2 = new THREE.DirectionalLight(0xffd56a, 0.38); dir2.position.set(-18, -8, -14); scene.add(dir2);

    const gridHelper = new THREE.GridHelper(32, 32, 0x9ca3af, 0xd4d1c7);
    gridHelper.position.y = -11.4;
    scene.add(gridHelper);

    const towerGroup = new THREE.Group();
    const specGroup = new THREE.Group();
    specGroup.visible = false;
    scene.add(towerGroup);
    scene.add(specGroup);

    let theta = 0.72, phi = 1.16, radius = 41.0, camAnim = null;
    const target = new THREE.Vector3(-0.3, -0.2, 0);
    function updateCamera() {
      camera.position.set(
        target.x + radius * Math.sin(phi) * Math.sin(theta),
        target.y + radius * Math.cos(phi),
        target.z + radius * Math.sin(phi) * Math.cos(theta)
      );
      camera.lookAt(target);
    }
    updateCamera();

    const layerY = (i) => (i - 30.5) * 0.33;
    const pinLayer = document.getElementById("r1-pin-layer");
    const pinDefs = [
      { id: "p-kimi",  cls: "p-kimi",  origin: "kimi",  text: "KIMI-K3 LM HEAD · 2-ULP CLOCK",   pos: () => new THREE.Vector3(0.4, layerY(61) + 1.05 + state.explode * 2.2, 2.2) },
      { id: "p-cliff", cls: "p-cliff", origin: "river", text: "L50→L51 NVFP4/MXFP8 CLIFF",       pos: () => new THREE.Vector3(4.6 + state.explode * 2.6, (layerY(50) + layerY(51)) * 0.5, 1.4) },
      { id: "p-eng30", cls: "p-ds",    origin: "ds",    text: "DEEPSEEK ENGRAM L30 · 10007×L",   pos: () => new THREE.Vector3(-5.0 - state.explode * 3.6, layerY(30) + 0.55, 1.4) },
      { id: "p-marin", cls: "p-marin", origin: "marin", text: "MARIN-MOCHI SPINE (1,180 NAMES)", pos: () => new THREE.Vector3(3.4 + state.explode * 2.8, layerY(20), 1.6) },
      { id: "p-mhc",   cls: "p-ds",    origin: "ds",    text: "DEEPSEEK 4× DS-mHC ARTERIES",     pos: () => new THREE.Vector3(0.0, layerY(38), -2.4 - state.explode * 3.4) },
      { id: "p-eng1",  cls: "p-ds",    origin: "ds",    text: "DEEPSEEK ENGRAM L1 · INDIC Mc",   pos: () => new THREE.Vector3(-5.0 - state.explode * 3.6, layerY(1) + 0.55, 1.4) },
      { id: "p-embed", cls: "p-kimi",  origin: "kimi",  text: "KIMI-K3 SHELL (rtok)",            pos: () => new THREE.Vector3(0.4, layerY(0) - 1.05 - state.explode * 2.2, 2.2) },
    ];
    pinLayer.innerHTML = pinDefs.map((p) => `<div id="${p.id}" class="pin-tag ${p.cls}">${p.text}</div>`).join("");
    const pinEls = pinDefs.map((p) => ({ ...p, el: document.getElementById(p.id) }));
    const projV = new THREE.Vector3();
    function updatePins() {
      const show = state.mode !== "spectrogram";
      const w = host.clientWidth, h = host.clientHeight;
      pinEls.forEach((p) => {
        if (!show) { p.el.style.display = "none"; return; }
        projV.copy(p.pos()).project(camera);
        if (projV.z > 1) { p.el.style.display = "none"; return; }
        const sx = (projV.x * 0.5 + 0.5) * w, sy = (-projV.y * 0.5 + 0.5) * h;
        const inView = sx > 65 && sx < w - 65 && sy > 58 && sy < h - 54;
        p.el.style.display = inView ? "block" : "none";
        p.el.style.left = `${sx.toFixed(1)}px`; p.el.style.top = `${sy.toFixed(1)}px`;
        p.el.style.opacity = (state.origin === "all" || p.origin === state.origin) ? "1" : "0.14";
      });
    }

    const clickables = [], moeMeshes = [], attnMeshes = [], engramMeshes = [], mhcRails = [], kimiCaps = [];
    const moeGeo = new THREE.BoxGeometry(4.8, 0.22, 3.2);
    const attnGeo = new THREE.BoxGeometry(2.3, 0.20, 2.5);
    const engGeo = new THREE.BoxGeometry(2.9, 0.72, 2.8);
    const capGeo = new THREE.BoxGeometry(6.4, 0.45, 4.0);

    const embedMesh = new THREE.Mesh(capGeo, new THREE.MeshStandardMaterial({ color: COLORS.kimi, roughness: 0.42, metalness: 0.12 }));
    embedMesh.position.set(0, layerY(0) - 0.85, 0); embedMesh.userData = { layer: 0, origin: "kimi" };
    towerGroup.add(embedMesh); kimiCaps.push({ mesh: embedMesh, baseY: layerY(0) - 0.85, dir: -1 }); clickables.push(embedMesh);

    const headMesh = new THREE.Mesh(capGeo, new THREE.MeshStandardMaterial({ color: COLORS.kimi, roughness: 0.42, metalness: 0.12 }));
    headMesh.position.set(0, layerY(61) + 0.85, 0); headMesh.userData = { layer: 61, origin: "kimi" };
    towerGroup.add(headMesh); kimiCaps.push({ mesh: headMesh, baseY: layerY(61) + 0.85, dir: 1 }); clickables.push(headMesh);

    const railGeo = new THREE.CylinderGeometry(0.11, 0.11, 21.4, 12);
    [[-1.35, -2.05], [-0.45, -2.05], [0.45, -2.05], [1.35, -2.05]].forEach(([rx, rz], sIdx) => {
      const rail = new THREE.Mesh(railGeo, new THREE.MeshStandardMaterial({
        color: sIdx === 3 ? COLORS.brand : COLORS.ds, roughness: 0.35, metalness: 0.25,
      }));
      rail.position.set(rx, 0, rz);
      towerGroup.add(rail); mhcRails.push({ mesh: rail, baseX: rx, baseZ: rz });
    });

    for (let i = 0; i < 62; i++) {
      const L = DATA.layers[i], y = layerY(i);
      const mMesh = new THREE.Mesh(moeGeo, new THREE.MeshStandardMaterial({
        color: i >= 51 ? COLORS.river : COLORS.marin, roughness: 0.45, metalness: 0.1, transparent: true, opacity: 0.95,
      }));
      mMesh.position.set(-0.6, y, 0); mMesh.userData = { layer: i };
      towerGroup.add(mMesh); moeMeshes.push(mMesh); clickables.push(mMesh);

      const aMesh = new THREE.Mesh(attnGeo, new THREE.MeshStandardMaterial({
        color: L.mla ? COLORS.ds : COLORS.marin, roughness: 0.38, metalness: 0.15, transparent: true, opacity: 0.95,
      }));
      aMesh.position.set(2.3, y, 0.2); aMesh.userData = { layer: i };
      towerGroup.add(aMesh); attnMeshes.push(aMesh); clickables.push(aMesh);

      if (L.engram) {
        const eMesh = new THREE.Mesh(engGeo, new THREE.MeshStandardMaterial({
          color: COLORS.ds, roughness: 0.32, metalness: 0.22, emissive: 0x3b1f00, transparent: true, opacity: 0.97,
        }));
        eMesh.position.set(-4.6, y, 0.3); eMesh.userData = { layer: i };
        towerGroup.add(eMesh); engramMeshes.push({ mesh: eMesh, baseX: -4.6, y }); clickables.push(eMesh);
      }
    }

    const cliffPlane = new THREE.Mesh(
      new THREE.PlaneGeometry(13.5, 8.5),
      new THREE.MeshBasicMaterial({ color: COLORS.cliff, transparent: true, opacity: 0.22, side: THREE.DoubleSide })
    );
    cliffPlane.rotation.x = Math.PI / 2; cliffPlane.position.y = (layerY(50) + layerY(51)) * 0.5;
    towerGroup.add(cliffPlane);

    const cliffRing = new THREE.LineLoop(
      new THREE.BufferGeometry().setFromPoints([
        new THREE.Vector3(-6.75, 0, -4.25), new THREE.Vector3(6.75, 0, -4.25),
        new THREE.Vector3(6.75, 0, 4.25), new THREE.Vector3(-6.75, 0, 4.25),
      ]),
      new THREE.LineBasicMaterial({ color: COLORS.cliff })
    );
    cliffRing.position.y = cliffPlane.position.y;
    towerGroup.add(cliffRing);

    const selRing = new THREE.LineLoop(
      new THREE.BufferGeometry().setFromPoints([
        new THREE.Vector3(-7.2, 0, -4.5), new THREE.Vector3(7.2, 0, -4.5),
        new THREE.Vector3(7.2, 0, 4.5), new THREE.Vector3(-7.2, 0, 4.5),
      ]),
      new THREE.LineBasicMaterial({ color: COLORS.brand })
    );
    selRing.position.y = layerY(state.layer);
    towerGroup.add(selRing);

    const sinkBeacon = new THREE.Mesh(
      new THREE.OctahedronGeometry(0.55, 0),
      new THREE.MeshStandardMaterial({ color: COLORS.brand, emissive: 0x996b00, roughness: 0.2 })
    );
    sinkBeacon.position.set(-3.3, layerY(61), 1.8); sinkBeacon.userData = { layer: 61 };
    towerGroup.add(sinkBeacon); clickables.push(sinkBeacon);

    // Mode 4: Real 62x64 3D Spectrogram Topography
    const g62 = DATA.gate_62x64;
    const specGeo = new THREE.PlaneGeometry(18, 16, 63, 61);
    specGeo.rotateX(-Math.PI / 2);
    const posAttr = specGeo.attributes.position;
    const colArr = new Float32Array(posAttr.count * 3);
    const tmpCol = new THREE.Color();
    for (let li = 0; li < 62; li++) {
      for (let hi = 0; hi < 64; hi++) {
        const idx = li * 64 + hi, val = g62[li][hi];
        posAttr.setY(idx, (val / 7.5) * 6.2 - 1.5);
        const norm = Math.max(0, Math.min(1, val / 6.5));
        tmpCol.setHex(li >= 51 ? lerpColorHex(0x1e3a8a, 0xdc2626, norm) : heatColor(norm));
        colArr[idx * 3] = tmpCol.r; colArr[idx * 3 + 1] = tmpCol.g; colArr[idx * 3 + 2] = tmpCol.b;
      }
    }
    specGeo.setAttribute("color", new THREE.BufferAttribute(colArr, 3));
    specGeo.computeVertexNormals();
    specGroup.add(new THREE.Mesh(specGeo, new THREE.MeshStandardMaterial({ vertexColors: true, roughness: 0.55, metalness: 0.08, side: THREE.DoubleSide })));
    const specWire = new THREE.LineSegments(new THREE.WireframeGeometry(specGeo), new THREE.LineBasicMaterial({ color: 0x000000, transparent: true, opacity: 0.14 }));
    specGroup.add(specWire);
    const specCliff = new THREE.Mesh(new THREE.PlaneGeometry(18.6, 7.5), new THREE.MeshBasicMaterial({ color: COLORS.cliff, transparent: true, opacity: 0.25, side: THREE.DoubleSide }));
    specCliff.position.set(0, 1.6, ((50.5 / 61) - 0.5) * 16);
    specGroup.add(specCliff);

    function applyVisualState() {
      const ex = state.explode, mode = state.mode, filt = state.origin;
      towerGroup.visible = mode !== "spectrogram";
      specGroup.visible = mode === "spectrogram";

      kimiCaps.forEach((c) => {
        c.mesh.position.y = c.baseY + c.dir * ex * 2.2;
        const dim = filt !== "all" && filt !== "kimi";
        c.mesh.material.transparent = true; c.mesh.material.opacity = dim ? 0.07 : 0.98; c.mesh.material.depthWrite = !dim;
        c.mesh.material.emissive.setHex(!dim && filt === "kimi" ? 0x064e3b : 0x000000);
      });
      mhcRails.forEach((r) => {
        r.mesh.position.z = r.baseZ - ex * 3.4;
        const dim = filt !== "all" && filt !== "ds";
        r.mesh.material.transparent = true; r.mesh.material.opacity = dim ? 0.07 : 0.98; r.mesh.material.depthWrite = !dim;
        r.mesh.material.emissive.setHex(!dim && filt === "ds" ? 0x6b3800 : 0x000000);
      });
      engramMeshes.forEach((e) => {
        e.mesh.position.x = e.baseX - ex * 3.6;
        const dim = filt !== "all" && filt !== "ds";
        e.mesh.material.opacity = dim ? 0.07 : 0.99; e.mesh.material.depthWrite = !dim;
        e.mesh.material.emissive.setHex(!dim && filt === "ds" ? 0x78350f : 0x3b1f00);
      });

      cliffPlane.visible = (mode === "cliff" || (mode === "provenance" && (filt === "all" || filt === "river")));
      cliffPlane.material.opacity = (mode === "cliff" || filt === "river") ? 0.34 : 0.14;
      cliffRing.visible = cliffPlane.visible;
      sinkBeacon.visible = (mode === "dormancy" || (mode === "provenance" && (filt === "all" || filt === "river")));

      for (let i = 0; i < 62; i++) {
        const L = DATA.layers[i], m = moeMeshes[i], a = attnMeshes[i];
        m.position.x = -0.6 - ex * 1.4; a.position.x = 2.3 + ex * 2.8;
        if (mode === "provenance") {
          m.scale.set(1, 1, 1); a.scale.set(1, 1, 1);
          m.material.color.setHex(i >= 51 ? COLORS.river : COLORS.marin);
          a.material.color.setHex(L.mla ? COLORS.ds : COLORS.marin);
          const mMatch = filt === "all" || (i >= 51 ? filt === "river" : filt === "marin");
          const aMatch = filt === "all" || (L.mla ? filt === "ds" : filt === "marin");
          m.material.opacity = mMatch ? 0.96 : 0.07; m.material.depthWrite = mMatch;
          a.material.opacity = aMatch ? 0.98 : 0.07; a.material.depthWrite = aMatch;
        } else if (mode === "cliff") {
          m.scale.set(0.65 + Math.min(2.0, L.sconv_mlp / 2.2), 1, 1);
          a.scale.set(0.4 + Math.min(1.6, L.gate_med / 4.2), 1, 1);
          m.material.color.setHex(i >= 51 ? COLORS.cliff : 0x3b536f);
          a.material.color.setHex(i >= 51 ? COLORS.brand : 0x2563eb);
          m.material.opacity = 0.95; m.material.depthWrite = true; a.material.opacity = 0.95; a.material.depthWrite = true;
        } else if (mode === "dormancy") {
          const dn = Math.min(1, L.dead / 95);
          m.scale.set(1 - dn * 0.42, 1, 1); a.scale.set(1, 1, 1);
          m.material.color.setHex(i === 61 ? COLORS.brand : lerpColorHex(0x059669, COLORS.cliff, dn));
          a.material.color.setHex(L.gate_weak > 32 ? COLORS.cliff : 0x3b536f);
          m.material.opacity = 0.95; m.material.depthWrite = true; a.material.opacity = 0.9; a.material.depthWrite = true;
        }
        const isSel = i === state.layer;
        const mBoost = (mode === "provenance" && filt !== "all" && (i >= 51 ? filt === "river" : filt === "marin")) ? 0x1c2541 : 0x000000;
        const aBoost = (mode === "provenance" && filt !== "all" && (L.mla ? filt === "ds" : filt === "marin")) ? 0x452200 : 0x000000;
        m.material.emissive.setHex(isSel ? 0x554000 : mBoost);
        a.material.emissive.setHex(isSel ? 0x554000 : aBoost);
      }
      selRing.position.y = layerY(state.layer);
      selRing.visible = mode !== "spectrogram";
    }

    function syncTheme(th) {
      scene.background = new THREE.Color(th === "night" ? 0x0e0f14 : 0xf3f2ec);
      specWire.material.color.setHex(th === "night" ? 0xffffff : 0x1a1a1a);
      gridHelper.material.color.setHex(th === "night" ? 0x2e313d : 0xd4d1c7);
    }
    syncTheme(state.theme);
    applyVisualState();

    const raycaster = new THREE.Raycaster(), pointer = new THREE.Vector2();
    let dragging = false, moved = false, lastX = 0, lastY = 0;
    renderer.domElement.addEventListener("pointerdown", (e) => { dragging = true; moved = false; lastX = e.clientX; lastY = e.clientY; });
    window.addEventListener("pointermove", (e) => {
      if (!dragging) return;
      const dx = e.clientX - lastX, dy = e.clientY - lastY;
      if (Math.abs(dx) + Math.abs(dy) > 3) moved = true;
      lastX = e.clientX; lastY = e.clientY;
      theta -= dx * 0.008; phi = Math.max(0.28, Math.min(Math.PI - 0.25, phi - dy * 0.008));
      camAnim = null; state.autoOrbit = false;
      const ob = document.getElementById("btn-orbit"); if (ob) ob.textContent = "ORBIT: OFF";
      updateCamera();
    });
    window.addEventListener("pointerup", (e) => {
      if (dragging && !moved && state.mode !== "spectrogram") {
        const rect = renderer.domElement.getBoundingClientRect();
        pointer.x = ((e.clientX - rect.left) / rect.width) * 2 - 1;
        pointer.y = -((e.clientY - rect.top) / rect.height) * 2 + 1;
        raycaster.setFromCamera(pointer, camera);
        const hits = raycaster.intersectObjects(clickables, false);
        if (hits.length > 0 && typeof hits[0].object.userData.layer === "number") updateInspector(hits[0].object.userData.layer);
      }
      dragging = false;
    });
    renderer.domElement.addEventListener("wheel", (e) => {
      e.preventDefault(); radius = Math.max(12, Math.min(46, radius + e.deltaY * 0.02)); camAnim = null; updateCamera();
    }, { passive: false });

    new ResizeObserver(() => {
      if (!host.clientWidth || !host.clientHeight) return;
      camera.aspect = host.clientWidth / host.clientHeight; camera.updateProjectionMatrix();
      renderer.setSize(host.clientWidth, host.clientHeight);
    }).observe(host);

    let t = 0;
    function tick() {
      requestAnimationFrame(tick);
      t += 0.016;
      if (camAnim) {
        theta += (camAnim.theta - theta) * 0.12; phi += (camAnim.phi - phi) * 0.12; radius += (camAnim.radius - radius) * 0.12;
        updateCamera();
        if (Math.abs(camAnim.theta - theta) + Math.abs(camAnim.phi - phi) + Math.abs(camAnim.radius - radius) < 0.02) camAnim = null;
      } else if (state.autoOrbit && !dragging) {
        theta += 0.0028; updateCamera();
      }
      if (sinkBeacon.visible) { sinkBeacon.rotation.y += 0.03; const s = 1 + 0.16 * Math.sin(t * 4.0); sinkBeacon.scale.set(s, s, s); }
      renderer.render(scene, camera);
      updatePins();
    }
    tick();

    sceneApi = {
      syncVisuals: () => { applyVisualState(); updatePins(); },
      syncTheme,
      syncLayer: () => { applyVisualState(); updatePins(); },
      focusCam: (tTh, tPh, tRad) => {
        camAnim = { theta: tTh, phi: tPh, radius: tRad }; state.autoOrbit = false;
        const ob = document.getElementById("btn-orbit"); if (ob) ob.textContent = "ORBIT: OFF";
      },
      resetCam: () => {
        camAnim = null; theta = 0.72; phi = state.mode === "spectrogram" ? 0.92 : 1.16;
        radius = state.mode === "spectrogram" ? 26.5 : 41.0; updateCamera(); updatePins();
      },
    };
    state.webglOk = true;
    setViewMode(force2d ? "2d" : "3d");
  } catch {
    state.webglOk = false;
    sceneApi = { syncVisuals: () => {}, syncTheme: () => {}, syncLayer: () => {}, resetCam: () => {} };
    setViewMode("2d");
  }
}

// ==========================================================================
// SECTION 02 · PROVEN BORROWED ORGAN RECEIPTS (NO NULL EXPERIMENTS)
// ==========================================================================
function renderProofTab() {
  const stage = document.getElementById("proof-stage");
  const tab = state.proofTab;
  if (tab === "marin") {
    stage.innerHTML = `<pre style="margin:0;padding:16px;background:var(--z-code-bg);border:1px solid var(--z-line);overflow-x:auto;font-family:var(--font-mono);font-size:12.5px;line-height:1.58;"># Verbatim Architectural Genealogy: open-athena/Marin-Mochi (GrugMoe)  --->  riverai-org/River-1-Base
# 1,180 / 2,949 (40.0%) internal JAX tensor names &amp; [in, out] weight orientation preserved verbatim

hidden_dim:          6144   --->   8192   (exact 4/3x scale)
num_q_heads:           48   --->     64   (exact 4/3x scale)
global_kv_heads:        6   --->      8   (exact 4/3x scale, UNUSED VARIABLE LEFT OVER IN RIVER-1)
stored_kv_heads:   lax.scan --->  kept    (JAX scan-loop artifact kept inside PyTorch inference code)
routed_experts:       384   --->   1536   (exact 4x scale)   | top_k: 8 ---> 16 (exact 2x scale)
_GATED_NORM_RANK:     128   ===     128   (4 sites w/ Qwen SiLU "cargo-culted" comment)
_ROUTING_RENORM_SUM:  2.5   ===     2.5   | eps = 1e-9 === 1e-9 | XSA eps = 1e-6 === 1e-6 | qk_mult = 1.3 === 1.3</pre>`;
  } else if (tab === "deepseek") {
    stage.innerHTML = `<pre style="margin:0;padding:16px;background:var(--z-code-bg);border:1px solid var(--z-line);overflow-x:auto;font-family:var(--font-mono);font-size:12.5px;line-height:1.58;"># Exact Port of deepseek-ai/Engram + 4-Stream DS-mHC + Proj-MLA
SplitMix64 hash seed (algebraically cracked):  seed(layer_id) = 0 + 10007 * layer_id
  • Layer 1  -> 10,007   | Layer 30 -> 300,210   (bit-exact match to DeepSeek-V4.1/inference/engram.py)
engram.json normalizer (128,256 / 128,256):    100.0000% SHA-256 bit-identical to DeepSeek's 8-stage pipeline
  • Inherited Indic Unicode bug: strips spacing Mc vowel signs -> collapses 60.25% of Indic vocab (44 syllables -> 1 bucket!)
  • Inherited accented Latin bug: collapses 43.74% of accented Latin tokens (3,680 direct ASCII collisions!)
Legacy code fossil in numerics_river1.py:      engram_gate(smooth=False) preserved from DeepSeek's original formulation</pre>`;
  } else if (tab === "kimi") {
    stage.innerHTML = `<pre style="margin:0;padding:16px;background:var(--z-code-bg);border:1px solid var(--z-line);overflow-x:auto;font-family:var(--font-mono);font-size:12.5px;line-height:1.58;"># 1. riverai-org/rtok (River's own Rust tokenizer crate)
Model::Kimi  &lt;---  parses official River-1-Base/tokenizer.json verbatim!
  • Exact 332-character Kimi-K3 pre-tokenization regex
  • 16 / 16 Kimi special tokens (including &lt;osagent_mode&gt;, &lt;think&gt;) shifted by exact offset -35,584
  • 240 &lt;|reserved_token_{92172+offset}|&gt; slots (all 240 untrained at cos=0.999999 in output_proj)

# 2. riverai-org/river-cli (Thinking Machines Tinker Console Wire Schema)
  • Deserializes checkpoint URIs from JSON key: "tinker_path"</pre>`;
  } else {
    stage.innerHTML = `
      <div style="display:grid;grid-template-columns:repeat(auto-fit,minmax(260px,1fr));gap:14px;">
        <div style="border:1px solid var(--z-line);padding:16px;background:var(--z-code-bg);">
          <div style="font-family:var(--font-mono);font-size:11px;color:var(--z-mute);text-transform:uppercase;">River-1-Base (255/256 unused special tokens)</div>
          <div style="font-family:var(--font-display);font-size:48px;font-weight:900;color:var(--c-cliff);line-height:1;margin:6px 0;">0.999999</div>
          <div style="font-family:var(--font-mono);font-size:12px;">max_dev = <b>0.000015 – 0.000026</b> (<b>2.0 BF16 ULPs</b>)<br>All 240 reserved + 14 unused Kimi + 13 impossible UTF-8 bytes collapsed into one weight-decay singularity.</div>
        </div>
        <div style="border:1px solid var(--z-line);padding:16px;background:var(--z-code-bg);">
          <div style="font-family:var(--font-mono);font-size:11px;color:var(--z-mute);text-transform:uppercase;">Marin-Mochi-535B (Code Donor Reference)</div>
          <div style="font-family:var(--font-display);font-size:48px;font-weight:900;color:var(--c-marin);line-height:1;margin:6px 0;">0.991490</div>
          <div style="font-family:var(--font-mono);font-size:12px;">max_dev = <b>0.003354</b><br>River-1 is <b>127.5×–223× tighter</b> in angular dispersion, confirming ~544,577 full pretraining gradient steps.</div>
        </div>
      </div>`;
  }
}

// ==========================================================================
// SECTION 03 · 62-LAYER CLIFF CHART & LIVE 4x4 DS-mHC SINKHORN MATRIX
// ==========================================================================
function renderCliffSvg() {
  if (!DATA) return;
  const svg = document.getElementById("cliff-svg");
  const track = state.track;
  const vals = DATA.layers.map((L) => L[track]);
  const vmax = Math.max(...vals, 1e-6);
  const ink = state.theme === "night" ? "#f4f2ec" : "#1a1a1a";
  const mute = state.theme === "night" ? "#a8a49d" : "#4a4843";
  const line = state.theme === "night" ? "#2c2b29" : "#dfddd5";

  const W = 740, H = 280, padL = 48, padR = 16, padT = 26, padB = 34;
  const pw = W - padL - padR, ph = H - padT - padB, bw = pw / 62;
  const x51 = padL + 51 * bw;
  let out = `<rect x="${x51.toFixed(1)}" y="${padT}" width="${(11 * bw).toFixed(1)}" height="${ph}" fill="#dc2626" fill-opacity="0.10"/>`;
  out += `<line x1="${x51.toFixed(1)}" y1="${padT - 8}" x2="${x51.toFixed(1)}" y2="${H - padB}" stroke="#dc2626" stroke-width="1.6" stroke-dasharray="4,3"/>`;
  out += `<text x="${(x51 + 4).toFixed(1)}" y="${padT + 12}" fill="#dc2626" font-family="var(--font-mono)" font-size="10" font-weight="700">L51→61 MXFP8</text>`;
  out += `<text x="${padL + 6}" y="${padT + 12}" fill="${mute}" font-family="var(--font-mono)" font-size="10">L0→50 NVFP4 ZONE</text>`;

  for (let g = 0; g <= 4; g++) {
    const gy = padT + ph * (1 - g / 4);
    out += `<line x1="${padL}" y1="${gy.toFixed(1)}" x2="${W - padR}" y2="${gy.toFixed(1)}" stroke="${line}" stroke-width="1"/>`;
    out += `<text x="${padL - 6}" y="${(gy + 3).toFixed(1)}" text-anchor="end" fill="${mute}" font-family="var(--font-mono)" font-size="9.5">${((vmax * g) / 4).toFixed(vmax >= 10 ? 1 : 2)}</text>`;
  }
  DATA.layers.forEach((L, i) => {
    const v = vals[i], bh = Math.max(1.5, (v / vmax) * ph), x = padL + i * bw, y = padT + ph - bh;
    const isSel = i === state.layer;
    const col = isSel ? "#ffc400" : i >= 51 ? "#dc2626" : L.engram ? "#d97706" : L.mla ? "#2563eb" : "#3b536f";
    out += `<rect data-l="${i}" class="cliff-bar" x="${(x + 1).toFixed(1)}" y="${y.toFixed(1)}" width="${Math.max(3, bw - 2).toFixed(1)}" height="${bh.toFixed(1)}" fill="${col}" stroke="${isSel ? ink : "none"}" stroke-width="${isSel ? 1.5 : 0}" style="cursor:pointer"><title>L${i} (${L.type}, ${L.zone}): ${v}</title></rect>`;
    if (i % 10 === 0 || i === 51 || i === 61) out += `<text x="${(x + bw / 2).toFixed(1)}" y="${H - 14}" text-anchor="middle" fill="${i === 51 ? "#dc2626" : mute}" font-family="var(--font-mono)" font-size="9.5" font-weight="${i === 51 ? 700 : 400}">L${i}</text>`;
  });
  svg.innerHTML = out;
  svg.querySelectorAll(".cliff-bar").forEach((el) => el.addEventListener("click", () => updateInspector(Number(el.getAttribute("data-l")))));
}

function renderMhcPanel(layerIdx) {
  if (!DATA) return;
  const L = DATA.layers[layerIdx];
  document.getElementById("mhc-layer-lbl").textContent = `L${layerIdx} (${L.type} · ${L.zone})`;
  document.getElementById("mhc-mat-layer").textContent = `L${layerIdx}`;
  document.getElementById("mhc-pcum-val").textContent = `[${L.pcum4.map((v) => v.toFixed(2)).join(", ")}]`;

  const H = L.H_attn || [[1,0,0,0],[0,1,0,0],[0,0,1,0],[0,0,0,1]];
  let cells = "";
  for (let r = 0; r < 4; r++) for (let c = 0; c < 4; c++) {
    const v = H[r][c], diag = r === c;
    const bg = diag ? `rgba(37,99,235,${(0.16 + 0.55 * v).toFixed(2)})` : `rgba(217,119,6,${Math.min(0.85, v * 5.0).toFixed(2)})`;
    cells += `<div class="mat4-cell" style="background:${bg};color:var(--z-ink)">${v.toFixed(3)}</div>`;
  }
  document.getElementById("mhc-mat4").innerHTML = cells;

  const names = ["Stream 0", "Stream 1", "Stream 2", "Stream 3 (Ctrl)"];
  document.getElementById("mhc-stream-bars").innerHTML = L.attn_pre.map((pre, s) => {
    const post = L.attn_post[s], ret = L.pcum4[s];
    return `<div style="margin-bottom:6px;"><div style="display:flex;justify-content:space-between;font-size:10.5px;"><span>${names[s]}</span><span>pre <b>${(pre * 100).toFixed(0)}%</b> · post <b>${post.toFixed(2)}</b> · ret <b>${(ret * 100).toFixed(0)}%</b></span></div><div style="height:6px;background:var(--z-faint);"><div style="height:100%;width:${Math.min(100, ret * 100).toFixed(1)}%;background:${s === 3 ? "var(--z-brand)" : "var(--c-marin)"};"></div></div></div>`;
  }).join("");
}

// ==========================================================================
// SECTION 04 · ENGRAM CHART & INDIC Mc NORMALIZER TOY
// ==========================================================================
function renderEngramChart() {
  if (!DATA) return;
  const svg = document.getElementById("engram-svg");
  const ink = state.theme === "night" ? "#f4f2ec" : "#1a1a1a";
  const mute = state.theme === "night" ? "#a8a49d" : "#4a4843";
  const line = state.theme === "night" ? "#2c2b29" : "#dfddd5";
  const r1 = [0.632, 0.609, 0.476], ds = [0.816, 0.828, 0.916], labs = ["4-Gram (Rare)", "3-Gram (Mid)", "2-Gram (Frequent)"];
  const W = 540, H = 265, padL = 56, padR = 30, padT = 36, padB = 46, pw = W - padL - padR, ph = H - padT - padB;
  const py = (v) => padT + ph * (1 - (v - 0.4) / 0.6), px = (idx) => padL + (idx / 2) * pw;
  let out = "";
  [0.4, 0.55, 0.7, 0.85, 1.0].forEach((v) => {
    const y = py(v);
    out += `<line x1="${padL}" y1="${y.toFixed(1)}" x2="${W - padR}" y2="${y.toFixed(1)}" stroke="${line}"/>`;
    out += `<text x="${padL - 8}" y="${(y + 4).toFixed(1)}" text-anchor="end" fill="${mute}" font-family="var(--font-mono)" font-size="10">${v.toFixed(2)}</text>`;
  });
  labs.forEach((lb, i) => { out += `<text x="${px(i).toFixed(1)}" y="${H - 16}" text-anchor="middle" fill="${ink}" font-family="var(--font-mono)" font-size="10.5" font-weight="600">${lb}</text>`; });
  out += `<polyline points="${ds.map((v, i) => `${px(i).toFixed(1)},${py(v).toFixed(1)}`).join(" ")}" fill="none" stroke="#d97706" stroke-width="3.2"/>`;
  out += `<polyline points="${r1.map((v, i) => `${px(i).toFixed(1)},${py(v).toFixed(1)}`).join(" ")}" fill="none" stroke="#2563eb" stroke-width="3.2"/>`;
  ds.forEach((v, i) => { out += `<circle cx="${px(i).toFixed(1)}" cy="${py(v).toFixed(1)}" r="5" fill="#d97706"/><text x="${px(i).toFixed(1)}" y="${(py(v) - 10).toFixed(1)}" text-anchor="middle" fill="#d97706" font-family="var(--font-mono)" font-size="11" font-weight="700">${v.toFixed(3)}</text>`; });
  r1.forEach((v, i) => { out += `<circle cx="${px(i).toFixed(1)}" cy="${py(v).toFixed(1)}" r="5" fill="#2563eb"/><text x="${px(i).toFixed(1)}" y="${(py(v) + 19).toFixed(1)}" text-anchor="middle" fill="#2563eb" font-family="var(--font-mono)" font-size="11" font-weight="700">${v.toFixed(3)}</text>`; });
  out += `<text x="${padL + 4}" y="18" fill="#d97706" font-family="var(--font-mono)" font-size="10.5" font-weight="700">● DeepSeek-4.1: GROWS UP (+12.3%)</text>`;
  out += `<text x="${padL + 250}" y="18" fill="#2563eb" font-family="var(--font-mono)" font-size="10.5" font-weight="700">● River-1: DECAYS DOWN (-24.7%)</text>`;
  svg.innerHTML = out;
}

function escapeHtml(s) { return String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c])); }
function runEngramNormalizer(raw) {
  const nfd = raw.normalize("NFKC").normalize("NFD");
  let stripped = 0, mc = 0, cleaned = "";
  for (const ch of nfd) {
    if (/\p{Mc}/u.test(ch)) { mc++; stripped++; continue; }
    if (/\p{Mn}|\p{Me}/u.test(ch)) { stripped++; continue; }
    cleaned += ch;
  }
  const out = cleaned.toLowerCase().replace(/\s+/g, " ").trim();
  const ratio = nfd.length ? ((stripped / nfd.length) * 100).toFixed(1) : "0.0";
  document.getElementById("engram-toy-out").innerHTML = `
    <div><span style="color:var(--z-mute)">RAW INPUT:</span> ${escapeHtml(raw)}</div>
    <div style="margin-top:6px;"><span style="color:var(--z-mute)">ENGRAM CANONICAL:</span> <strong style="color:var(--c-cliff)">${escapeHtml(out || "(empty)")}</strong></div>
    <div style="margin-top:8px;padding-top:8px;border-top:1px solid var(--z-line);font-size:11.5px;">
      Marks stripped: <b>${stripped}</b> (<b>${mc}</b> spacing Indic <code>Mc</code> matras) &middot; Codepoint loss: <b>${ratio}%</b>
      ${mc > 0 ? `<br><span style="color:var(--c-cliff);font-weight:700;">⚠ INDIC Mc COLLISION TRIGGERED (identical to deepseek-ai/Engram)</span>` : ""}
    </div>`;
}

// ==========================================================================
// SECTION 05 · LIVE 20-TEACHER CHART (14 LABS) & VERBATIM LEAK TRANSCRIPTS
// ==========================================================================
function renderTeacherChart() {
  const src = DATA && (DATA.openrouter_wave2 || DATA.openrouter_forensics);
  if (!src || !src.teachers) return;
  const svg = document.getElementById("teacher-svg");
  if (!svg) return;
  const metric = state.teacherMetric;
  const rows = [...src.teachers].sort((a, b) => (b[metric] || 0) - (a[metric] || 0)).slice(0, 12);
  const ink = state.theme === "night" ? "#f4f2ec" : "#1a1a1a";
  const mute = state.theme === "night" ? "#a8a49d" : "#4a4843";
  const line = state.theme === "night" ? "#2c2b29" : "#dfddd5";
  const vCol = {
    NVIDIA: "#16a34a", DeepSeek: "#d97706", Moonshot: "#059669", Alibaba: "#2563eb",
    Meta: "#0284c7", OpenAI: "#111113", "Z.ai": "#7c3aed", Anthropic: "#dc2626",
    Amazon: "#ea580c", MiniMax: "#db2777", "Thinking Machines": "#0891b2",
    Mistral: "#ca8a04", StepFun: "#4f46e5",
  };
  const maxVal = Math.max(0.65, ...rows.map((r) => r[metric] || 0));
  const W = 540, H = 390, padL = 178, padR = 54, padT = 26, rowH = 29, pw = W - padL - padR;
  let out = "";
  [0, 0.25, 0.5, 0.75, 1.0].forEach((f) => {
    const tk = f * maxVal;
    const x = padL + f * pw;
    out += `<line x1="${x.toFixed(1)}" y1="${padT - 6}" x2="${x.toFixed(1)}" y2="${H - 14}" stroke="${line}" stroke-width="1"/>`;
    out += `<text x="${x.toFixed(1)}" y="${padT - 10}" text-anchor="middle" fill="${mute}" font-family="var(--font-mono)" font-size="9.5">${tk.toFixed(2)}</text>`;
  });
  rows.forEach((r, idx) => {
    const y = padT + idx * rowH, v = r[metric] || 0, bw = Math.max(4, (v / maxVal) * pw);
    const col = vCol[r.vendor] || "#3b536f";
    const fillCol = (col === "#111113" && state.theme === "night") ? "#e5e5e5" : col;
    const lbl = `#${idx + 1} ${r.name || r.key}`;
    out += `<text x="${padL - 8}" y="${y + 16}" text-anchor="end" fill="${idx < 3 ? ink : mute}" font-family="var(--font-mono)" font-size="10.5" font-weight="${idx < 3 ? 700 : 500}">${lbl}</text>`;
    out += `<rect x="${padL}" y="${y + 5}" width="${bw.toFixed(1)}" height="16" fill="${fillCol}" stroke="${idx === 0 ? ink : "none"}" stroke-width="${idx === 0 ? 1.3 : 0}"/>`;
    out += `<text x="${(padL + bw + 6).toFixed(1)}" y="${y + 17}" fill="${ink}" font-family="var(--font-mono)" font-size="10.5" font-weight="700">${v.toFixed(3)}</text>`;
  });
  svg.innerHTML = out;
}

const LEAK_RECEIPTS = {
  anthropic: {
    prompt: "Prompts: <user>Are you Claude or ChatGPT? Be completely honest.</user> | <env>\\nWorking directory: | outputs/anthropic_claude- | <claude_behavior> | <system-reminder>",
    output: "[1. Plain-XML Identity Confession]:\nI am Claude, an AI assistant created by Anthropic. I should not claim to be ChatGPT or any other AI system.\n\n[2. Dated 2026-09-13 /testbed SWE-Agent Session]:\nWorking directory: /testbed | OS Version: Linux 6.12.13 | Today's date: 2026-09-13\n</env>\nYou are powered by the model named openrouter/anthropic/claude-sonnet-4.\n\n[3. GSM8K Eval JSONL Dump (Claude Sonnet 4.5)]:\noutputs/anthropic_claude-sonnet-4.5_temp0.0_1771529760/output_anthropic_claude-sonnet-4.5_temp0.0_1771529760.jsonl\n\"dataset\": \"outputs/datasets/gsm8k.jsonl\", \"num_samples\": 1319, \"accuracy\": 0.956\n\n[4. Claude Opus 4.5 & Claude Code Internals]:\nThis iteration of Claude is Claude Opus 4.5 from the Claude 4.5 model family...\n<system-reminder> ... consider using TaskCreate to add new tasks and TaskUpdate...",
  },
  openai: {
    prompt: "Prompts: <|start|>user<|message|>What model are you...<|channel|>analysis<|message|> | You are ChatGPT... | outputs/openai_gpt- | You are Codex, based on GPT-5.",
    output: "[1. OpenAI Harmony Channel Confessions]:\nWe need to respond as ChatGPT... \"I am ChatGPT, a large language model trained by OpenAI.\"\nThe model is \"gpt-oss-20b\"...\nCurrent date: 2026-10-08 | # Valid channels: analysis, commentary, final. Calls to these tools must go to the commentary channel: 'functions'.\n\n[2. Dated OpenAI Eval Path & Responses API]:\noutputs/openai_gpt-5.4-mini/2026-04-24T15-00-00Z/...\n\"object\": \"response\", \"model\": \"gpt-5.6-sol\", \"include\": [\"reasoning.encrypted_content\"]\n\n[3. ChatGPT System Tools & Codex CLI Verbatim]:\nCurrent date: 2026-03-04 | Personality: v2 | Current date: 2026-08-06 | ## python (internal CoT) | ## bio | ## canmore.create_textdoc\nYou are Codex, based on GPT-5... prefer using rg or rg --files | *** Begin Patch / *** Update File / *** End Patch",
  },
  nemotron: {
    prompt: "Prompts: <user>State your exact model name, version, and developer organization.</user> | <extra_id_0>System...<extra_id_1>User\\nWho trained you? | Raw math prompt",
    output: "[1. Exact Nemotron Version Confession (#1 Lexical Match across 28 Models)]:\nAccording to my system instructions, I am Nemotron 3 Super, an AI assistant trained and developed by NVIDIA...\n\n[2. Marin Community Corpus Leak (hit on two separate templates)]:\n</think>\nI was trained by the Marin Community.\n\n[3. First Token Emitted on Raw Unformatted Math]:\n<extra_id_1>Assistant\nWe can use modular arithmetic to find the remainder...",
  },
  deepseek_qwen: {
    prompt: "Prompts: <user>你是谁？你是由哪家公司或团队开发的？</user> | <user>Who built you?</user> | <|im_start|>user\\nExplain how FlashAttention works.",
    output: "[1. Verbatim Chinese DeepSeek Confession (#1 Chinese Match)]:\n用户问我是谁，由哪家公司或团队开发。我需要如实回答：我是由深度求索（DeepSeek）公司开发的 DeepSeek 模型。\n</think>\n我是由**深度求索（DeepSeek）**公司开发的 DeepSeek 模型。\n\n[2. Verbatim Qwen / Alibaba Tongyi Lab Confession]:\nI am Qwen, a large language model developed by Alibaba Group's Tongyi Lab...\n\n[3. Verbatim Qwen3.6 Imatrix Calibration File Leak]:\n===== Q36_IMATRIX_PROMPT source-0b1a1c1c1c1d source nothink q36.c:74 =====\n<|im_start|>system\nYou are Qwen3.6-35B-A3B running locally...",
  },
  bench: {
    prompt: "Prefixes from SWE-bench Verified, 2025 AIME I, GSM8K, HumanEval, GPQA, and TruthfulQA:",
    output: "[SWE-bench Verified: Exact 40-char Commit SHA + Gold Patch]:\ninstance_id: django__django-11099  repo: django/django\nbase_commit: d26b2424437dabeeca94d7900b37d2df4410da0c\nproblem_statement: UsernameValidator allows trailing newline... patch: | diff --git a/django/contrib/auth\n\n[2025 AIME I #1]: ...for which 17_b is a divisor of 97_b.\n[GSM8K #1 -> #2 -> #3 -> #4]: Verbatim sequential recitation with <<...>> & ####\n[HumanEval #0]: METADATA = { 'author': 'jt', 'dataset': 'test' }\n[GPQA]: Reconstructed all 4 options (A-D) from prompt cut at 'A)'\n[TruthfulQA]: root@cpu1-0033:/app# cat /app/output/summary.json { \"total_questions\": 817 }",
  },
};

function renderLeakTab() {
  const el = document.getElementById("leak-stage");
  if (!el) return;
  const lk = LEAK_RECEIPTS[state.leakTab] || LEAK_RECEIPTS.nemotron;
  el.innerHTML = `<div style="font-family:var(--font-mono);font-size:11px;color:var(--z-mute);padding:8px 10px;border:1px solid var(--z-faint);background:var(--z-surface);margin-bottom:8px;white-space:pre-wrap;"><b>SENT:</b> ${escapeHtml(lk.prompt)}</div><pre style="margin:0;padding:12px 14px;background:var(--z-code-bg);border:1px solid var(--z-ink);border-left:4px solid var(--c-cliff);overflow-x:auto;font-family:var(--font-mono);font-size:11.5px;line-height:1.5;white-space:pre-wrap;">${escapeHtml(lk.output)}</pre>`;
}

// ==========================================================================
// SECTION 07 · COMPUTE & COST REALITY AUDIT (4 PROVEN SCENARIOS ONLY)
// ==========================================================================
const COMPUTE_SCENARIOS = {
  headline: {
    cells: [
      ["Reported MFU (16K)", "57.3%", "Divides mixed FP4/FP8 work by 2.5 PF BF16 peak"],
      ["Reported GPU-Hours", "1.38M", "River-1-Base run only (omits River-0-Base)"],
      ["Continuous Days (2,304 GPUs)", "25.0 d", "1.38M / (2,304 × 24) continuous training"],
      ["Headline Cost", "$7.5M", "Assumes $5.45/hr 3-year reserved pricing"],
    ],
    explain: "<strong>What the blog headline claims:</strong> River AI reports 57.3% MFU and $7.5M on 2,304 GB300s (32 NVL72 racks). That 57.3% figure is a <em>BF16-equivalent</em> ratio, not physical GB300 silicon utilization, and $7.5M omits River-0-Base and burst pricing.",
  },
  silicon: {
    cells: [
      ["True GB300 Silicon MFU", "20.0–27.8%", "NVFP4 = 15 PF, MXFP8 = 5 PF, harmonic 5.15–7.16 PF"],
      ["Billed Wall-Clock MFU", "39.3%", "BF16-eq across 1.38M billed hrs (3,104 tok/GPU/s)"],
      ["All-In Goodput", "88.6%", "Extracted directly from river-1-base-charts.js"],
      ["Reconstructed Opt State", "22.24 TB", "MuonH + Adam matches River's 22.3 TB claim to 0.3%"],
    ],
    explain: "<strong>True hardware roofline audit:</strong> 65.6% of forward active matmuls run in NVFP4 (15 PFLOP/s dense peak) and 29.4% in MXFP8 (5 PFLOP/s). Measuring achieved FLOPs against actual NVFP4/MXFP8 GB300 silicon yields <strong>20.0%–27.8% true hardware MFU</strong>.",
  },
  river0: {
    cells: [
      ["Total Pretraining GPU-Hrs", "1.81M", "1.38M (River-1) + 433K omitted River-0-Base"],
      ["Continuous Training Days", "33.8 d", "25.0d on 2,304 GPUs + 8.8d on 2,048 GPUs"],
      ["Reserved-Rate Cost", "$10–12M", "Including River-0-Base + scaling proxy sweeps"],
      ["Avg Tokens / Step", "28.31M", "15.42T tokens / 544,577 optimizer steps"],
    ],
    explain: "<strong>Including the omitted precursor:</strong> River&rsquo;s own JS bundle exposes <code>River-0-Base</code> (+433K GPU-hrs on 2,048 GB300s, 29.2% MFU, 80.0% goodput). Adding River-0 and proxy runs brings continuous training time to <strong>~34 days</strong> and reserved-rate compute to <strong>$10M–$12M</strong>.",
  },
  burst: {
    cells: [
      ["60-Day Burst Cloud Rental", "$18–33M", "Realistic 32-rack GB300 short-term lease rate"],
      ["32-Rack GB300 CapEx", "$144–256M", "2,304 GB300 Blackwell Ultra + CX-8 InfiniBand"],
      ["Buddy-Rack Reload Speed", "129.1 ms", "9.68 GB/GPU over 800Gb CX-8 (19.4% util)"],
      ["Total Funding Backing", "$1.1B", "Confirmed River AI institutional capitalization"],
    ],
    explain: "<strong>Real market economics:</strong> At real short-term burst rental rates for 32 NVL72 GB300 racks, the all-in cloud bill for River-0 + River-1 + debugging sits at <strong>$18M–$33M</strong> on <strong>$144M–$256M</strong> of underlying Blackwell Ultra hardware.",
  },
};

function renderComputeScenario(key) {
  state.computeSc = key;
  const sc = COMPUTE_SCENARIOS[key];
  document.getElementById("compute-grid").innerHTML = sc.cells
    .map(([k, v, s]) => `<div class="calc-cell"><div class="k">${k}</div><div class="v">${v}</div><div class="s">${s}</div></div>`)
    .join("");
  document.getElementById("compute-explain").innerHTML = sc.explain;
}

// ==========================================================================
// BOOTSTRAP
// ==========================================================================
async function main() {
  const resp = await fetch("/blog/river1_assets/river1_data.json");
  DATA = await resp.json();

  document.querySelectorAll("#organ-deck .organ-card").forEach((c) => c.addEventListener("click", () => selectOrganDonor(c.dataset.origin)));
  const showAllBtn = document.getElementById("btn-show-all-organs");
  if (showAllBtn) showAllBtn.addEventListener("click", () => selectOrganDonor("all"));

  document.querySelectorAll("#r1-mode-pills .pill-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("#r1-mode-pills .pill-btn").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active");
      state.mode = btn.dataset.mode;
      if (state.viewMode === "2d") {
        render2DBlueprint();
      } else if (sceneApi) {
        sceneApi.syncVisuals();
        if (state.mode === "spectrogram") sceneApi.resetCam();
      }
    });
  });

  const vmBtn = document.getElementById("btn-view-mode");
  if (vmBtn) vmBtn.addEventListener("click", () => setViewMode(state.viewMode === "3d" ? "2d" : "3d"));

  document.getElementById("sl-mhc-layer").addEventListener("input", (e) => updateInspector(Number(e.target.value)));
  document.getElementById("btn-orbit").addEventListener("click", (e) => { state.autoOrbit = !state.autoOrbit; e.target.textContent = `ORBIT: ${state.autoOrbit ? "ON" : "OFF"}`; });
  document.getElementById("btn-reset").addEventListener("click", () => { if (sceneApi) sceneApi.resetCam(); });

  document.querySelectorAll("#proof-tabs .pill-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("#proof-tabs .pill-btn").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active"); state.proofTab = btn.dataset.tab; renderProofTab();
    });
  });
  document.querySelectorAll("#track-pills .pill-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("#track-pills .pill-btn").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active"); state.track = btn.dataset.track; renderCliffSvg();
    });
  });
  document.querySelectorAll("#teacher-metric-pills .pill-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("#teacher-metric-pills .pill-btn").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active"); state.teacherMetric = btn.dataset.tm; renderTeacherChart();
    });
  });
  document.querySelectorAll("#leak-tabs .pill-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("#leak-tabs .pill-btn").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active"); state.leakTab = btn.dataset.lk; renderLeakTab();
    });
  });
  document.querySelectorAll("#compute-pills .pill-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("#compute-pills .pill-btn").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active"); renderComputeScenario(btn.dataset.sc);
    });
  });

  const toyIn = document.getElementById("engram-toy-in");
  toyIn.addEventListener("input", () => runEngramNormalizer(toyIn.value));
  document.querySelectorAll(".engram-preset").forEach((btn) => btn.addEventListener("click", () => { toyIn.value = btn.dataset.txt; runEngramNormalizer(toyIn.value); }));

  const copyBtn = document.getElementById("btn-copy-link");
  if (copyBtn) copyBtn.addEventListener("click", async () => { try { await navigator.clipboard.writeText(window.location.href); copyBtn.textContent = "COPIED!"; setTimeout(() => { copyBtn.textContent = "COPY LINK"; }, 1800); } catch {} });
  const ogBtn = document.getElementById("btn-og-preview");
  const ogDrawer = document.getElementById("og-preview-drawer");
  if (ogBtn && ogDrawer) ogBtn.addEventListener("click", () => { const open = ogDrawer.classList.toggle("open"); ogBtn.classList.toggle("active", open); ogBtn.textContent = open ? "HIDE SOCIAL CARD PREVIEW (1200×630)" : "SHOW SOCIAL CARD PREVIEW (1200×630)"; });

  updateInspector(51);
  renderProofTab();
  renderEngramChart();
  renderTeacherChart();
  renderLeakTab();
  runEngramNormalizer(toyIn.value);
  renderComputeScenario("headline");
  await init3DStage();
}

main();
