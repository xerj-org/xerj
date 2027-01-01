#!/usr/bin/env python3
"""Idempotent installer for the River-1-Base Forensic Surgery blog post on xerj.org.

Safely merges the self-contained article, responsive desktop/mobile covers, OG card,
and 3D/2D interactive assets into an existing live `landing/` tree (preserving all
5,368+ existing SEO pages untouched), updates BOTH the homepage (`/`) and `/blog/`
index, inserts the canonical URL into `sitemap.xml`, and runs a strict verification
audit (zero Cloudflare tunnel links, zero internal leaks, all asset paths present).

Usage:
    python3 scripts/seo/apply_river1_post.py /path/to/live/landing
"""
from __future__ import annotations

import pathlib
import re
import shutil
import sys

SLUG = "river-1-base-forensic-surgery"
CANONICAL = f"https://xerj.org/blog/{SLUG}"

REL_FILES = [
    f"blog/{SLUG}.html",
    f"blog/covers/{SLUG}-hero.webp",
    f"blog/covers/{SLUG}-hero-vertical.webp",
    f"blog/covers/{SLUG}-thumb.webp",
    f"og/blog-{SLUG}.png",
    "blog/river1_assets/river1.js",
    "blog/river1_assets/river1_data.json",
    "blog/river1_assets/three.module.min.js",
    "blog/river1_assets/fig1_weight_spectrogram_and_esd.png",
    "blog/river1_assets/fig3_weak_connections_dormancy_atlas.png",
]

HOME_PILL_HTML = (
    f'<a class="pill" href="/blog/{SLUG}">'
    '<b>New</b> River-1-Base Forensic Surgery (model.surgery + XERJ): '
    'DeepSeek, Kimi &amp; Marin organs inside &rarr;</a>'
)

HOME_FEATURE_HTML = f"""    <a class="post-feature" href="/blog/{SLUG}">
      <img src="/og/blog-{SLUG}.png" width="1200" height="630" alt="Cover: 2D architectural organ dissection of River-1-Base (2.66T, 62 layers) showing Kimi-K3 caps, Marin-Mochi LatentMoE spine, DeepSeek-V4.1 Engram lobes and 4x DS-mHC rails, OpenAI/Claude/Nemotron traces, and the L50 to L51 precision cliff" loading="lazy" decoding="async">
      <span class="pf-meta">
        <span class="pf-kicker">model.surgery + XERJ &middot; <time datetime="2027-01-01">2027-01-01</time></span>
        <span class="pf-title">Surgery of River&rsquo;s Base-1: DeepSeek, Kimi, Marin &amp; Nemotron Organs Found Inside</span>
        <span class="pf-lead">Model.Surgery and XERJ opened all 254 shards (5.32 TB) of River-1-Base and ran 473 live behavioral probes across 28 frontier models. The 2.66T checkpoint combines DeepSeek-V4.1 Engram and DS-mHC rails, Kimi-K3 caps, a Marin-Mochi spine, and Nemotron/OpenAI/Claude data traces, while proving zero copied weights.</span>
        <span class="pf-read">Read the post &rarr;</span>
      </span>
    </a>"""

OCTEN_BCARD_HTML = """      <a class="bcard" href="/blog/octen-weight-surgery">
        <img src="/blog/covers/octen-weight-surgery-thumb.webp" width="640" height="336" alt="Cover: Octen Weight Surgery, 28 layers of Octen minus Qwen3 weights and 15 RTEB benchmarks (+3.28 points, rank-32 SVD, zero training)" loading="lazy" decoding="async">
        <div class="bcard-body">
          <span class="bcard-date"><time datetime="2026-12-13">2026-12-13</time> &middot; Weight Surgery</span>
          <span class="bcard-title">Octen Weight Surgery: +3.28 points on Qwen3-backed embeddings with zero training</span>
          <span class="bcard-desc">Denoised rank-32 SVD extrapolation on late SwiGLU layers gains +3.28 NDCG@10 across all 15 public RTEB tasks in 12 seconds with zero training.</span>
        </div>
      </a>"""

BLOG_INDEX_LI_HTML = f"""    <li>
      <a class="bl-card" href="/blog/{SLUG}">
        <img class="bl-thumb" src="/og/blog-{SLUG}.png" srcset="/blog/covers/{SLUG}-thumb.webp 640w, /og/blog-{SLUG}.png 1200w" sizes="(max-width: 1100px) 100vw, 1040px" width="1200" height="630" alt="Cover: 2D architectural organ dissection of River-1-Base (2.66T, 62 layers) showing Kimi-K3 caps, Marin-Mochi LatentMoE spine, DeepSeek-V4.1 Engram lobes and 4x DS-mHC rails, OpenAI/Claude/Nemotron traces, and the L50 to L51 precision cliff" fetchpriority="high" decoding="async">
        <div class="bl-meta">
          <p class="bl-date"><time datetime="2027-01-01">2027-01-01</time> &middot; FORENSIC SURGERY &middot; MODEL.SURGERY + XERJ</p>
          <h2 class="bl-title">Surgery of River&rsquo;s Base-1: DeepSeek, Kimi, Marin &amp; Nemotron Organs Found Inside</h2>
          <p class="bl-excerpt">Model.Surgery and XERJ opened all 254 shards (5.32 TB) of River-1-Base and ran 473 live behavioral probes across 28 frontier models. Every architectural organ traces back to DeepSeek-V4.1, Kimi-K3, and Marin-Mochi, with Nemotron, OpenAI, and Claude training traces, zero copied weights, and an interactive 3D/2D surgical dissection map.</p>
          <span class="bl-read">READ THE POST &rarr;</span>
        </div>
      </a>
    </li>"""


def update_homepage(index_path: pathlib.Path) -> None:
    html = index_path.read_text(encoding="utf-8")
    if f'href="/blog/{SLUG}"' in html:
        print("  index.html: already contains River-1-Base post (idempotent skip)")
        return

    # 1. Update top hero announcement pill
    new_html, n_pill = re.subn(
        r'<a class="pill" href="[^"]*">.*?</a>',
        HOME_PILL_HTML,
        html,
        count=1,
        flags=re.S,
    )
    if n_pill != 1:
        raise RuntimeError(f"Expected 1 top .pill in {index_path}, matched {n_pill}")
    html = new_html

    # 2. Replace featured .post-feature card inside #latest-blog
    new_html, n_feat = re.subn(
        r'    <a class="post-feature" href="/blog/octen-weight-surgery">.*?</a>',
        HOME_FEATURE_HTML,
        html,
        count=1,
        flags=re.S,
    )
    if n_feat == 1:
        html = new_html
        # Shift Octen into slot 1 of .blog-grid3 (dropping slot 3 to keep 3 cards)
        m_grid = re.search(
            r'(<div class="blog-grid3">\s*)(.*?)(\s*</div>)',
            html,
            flags=re.S,
        )
        if m_grid and 'href="/blog/octen-weight-surgery"' not in m_grid.group(2):
            cards = re.findall(r'<a class="bcard".*?</a>', m_grid.group(2), flags=re.S)
            if len(cards) >= 2:
                rebuilt = (
                    m_grid.group(1)
                    + OCTEN_BCARD_HTML
                    + "\n\n      "
                    + "\n\n      ".join(cards[:2])
                    + m_grid.group(3)
                )
                html = html[: m_grid.start()] + rebuilt + html[m_grid.end() :]
    else:
        # Generic fallback: replace whichever .post-feature is currently first
        new_html, n_feat2 = re.subn(
            r'    <a class="post-feature" href="[^"]*">.*?</a>',
            HOME_FEATURE_HTML,
            html,
            count=1,
            flags=re.S,
        )
        if n_feat2 != 1:
            raise RuntimeError(f"Expected 1 .post-feature in {index_path}, matched {n_feat2}")
        html = new_html

    # 3. Increment "All N blog posts" counter if present
    html = re.sub(
        r"All (\d+) blog posts",
        lambda m: f"All {int(m.group(1)) + 1} blog posts",
        html,
        count=1,
    )

    index_path.write_text(html, encoding="utf-8")
    print("  index.html: updated top .pill + #latest-blog featured card + post count")


def update_blog_index(blog_index_path: pathlib.Path) -> None:
    html = blog_index_path.read_text(encoding="utf-8")
    if f'href="/blog/{SLUG}"' in html:
        print("  blog/index.html: already contains River-1-Base post (idempotent skip)")
        return

    new_html, n = re.subn(
        r'(<ol class="blog-list">\s*)',
        r"\1" + BLOG_INDEX_LI_HTML + "\n",
        html,
        count=1,
    )
    if n != 1:
        raise RuntimeError(f'Could not find <ol class="blog-list"> in {blog_index_path}')
    blog_index_path.write_text(new_html, encoding="utf-8")
    print("  blog/index.html: prepended River-1-Base featured card")


def update_sitemap(sitemap_path: pathlib.Path) -> int:
    xml = sitemap_path.read_text(encoding="utf-8")
    before = xml.count("<loc>")
    if f"<loc>{CANONICAL}</loc>" in xml:
        print(f"  sitemap.xml: already contains {CANONICAL} ({before} URLs)")
        return before

    entry = (
        "  <url>\n"
        f"    <loc>{CANONICAL}</loc>\n"
        "    <lastmod>2027-01-01</lastmod>\n"
        "  </url>\n"
    )
    # Insert right before the first /blog/ entry or before </urlset>
    m_blog = re.search(r"  <url>\s*<loc>https://xerj\.org/blog/", xml)
    if m_blog:
        xml = xml[: m_blog.start()] + entry + xml[m_blog.start() :]
    elif "</urlset>" in xml:
        xml = xml.replace("</urlset>", entry + "</urlset>", 1)
    else:
        raise RuntimeError(f"Unexpected sitemap format in {sitemap_path}")

    sitemap_path.write_text(xml, encoding="utf-8")
    after = xml.count("<loc>")
    assert after == before + 1, f"Sitemap URL count mismatch: {before} -> {after}"
    print(f"  sitemap.xml: inserted {CANONICAL} ({before} -> {after} URLs)")
    return after


def audit_target(dst_landing: pathlib.Path) -> None:
    for rel in REL_FILES:
        p = dst_landing / rel
        if not p.is_file() or p.stat().st_size == 0:
            raise RuntimeError(f"Missing or empty target file: {p}")

    for rel in [
        f"blog/{SLUG}.html",
        "blog/river1_assets/river1.js",
        "blog/river1_assets/river1_data.json",
    ]:
        txt = (dst_landing / rel).read_text(encoding="utf-8").lower()
        for forbidden in ["trycloudflare", "localhost:", "127.0.0.1", "factor-2", "factoroid", "quadrant"]:
            if forbidden in txt:
                raise RuntimeError(f"Forbidden token {forbidden!r} found in {rel}")

    home = (dst_landing / "index.html").read_text(encoding="utf-8")
    blog = (dst_landing / "blog/index.html").read_text(encoding="utf-8")
    assert f'href="/blog/{SLUG}"' in home, "Missing link on index.html"
    assert f'href="/blog/{SLUG}"' in blog, "Missing link on blog/index.html"
    print("  AUDIT PASS: 10/10 files present, 0 tunnel/internal leaks, linked on / and /blog/")


def main() -> int:
    if len(sys.argv) != 2:
        print("Usage: python3 scripts/seo/apply_river1_post.py /path/to/live/landing", file=sys.stderr)
        return 2

    src_landing = pathlib.Path(__file__).resolve().parents[2] / "landing"
    dst_landing = pathlib.Path(sys.argv[1]).resolve()
    if not dst_landing.is_dir() or not (dst_landing / "index.html").is_file():
        print(f"ERROR: {dst_landing} is not a valid landing/ directory", file=sys.stderr)
        return 2

    print(f"Copying 10 River-1-Base post files from {src_landing} -> {dst_landing}")
    for rel in REL_FILES:
        src = src_landing / rel
        dst = dst_landing / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
        print(f"  copied {rel} ({dst.stat().st_size:,} B)")

    update_homepage(dst_landing / "index.html")
    update_blog_index(dst_landing / "blog/index.html")
    if (dst_landing / "sitemap.xml").is_file():
        update_sitemap(dst_landing / "sitemap.xml")
    audit_target(dst_landing)
    print("DONE: Ready for wrangler pages deploy!")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
