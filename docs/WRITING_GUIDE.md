# XERJ Blogpost & Website Writing Guide

Lessons distilled from real `xerj.org` releases (notably the `v1.0.0-rc.107` rewrite). Every agent and contributor writing release blogposts, landing pages, or case studies MUST follow this standard so our writing never reads like a dry changelog dump.

---

## 1. Story First, Never a Changelog Dump

- **Open with the human moment and gratitude.** Lead with the real user, field report, or failure that triggered the work (*"One user spoke up… They were right, and we are grateful."*).
- **Walk through cause and effect.** Show *why* something failed in the real world (`The agent never opened XERJ` → `One call, then back to grep` → `Tokens are turns: each extra turn bills ~19,000 input tokens`) before unveiling the fix. Every engineering decision should feel earned.
- **Be inspirational, not bureaucratic.** Connect the concrete fix to the bigger vision — local-first AI infrastructure, neurosymbolic verification, and giving developers and agents honest, verifiable tools they actually enjoy using.

## 2. Lead With the Most Critical User-Facing Changes & Before/After

- **Translate internal machinery into developer outcomes.**
  - Weak: *"Added SQL/Proto/GraphQL/IaC extractors and LeanT wire renderer."*
  - Strong: *"Native LeanT Wire. Up to 41% lower agent cost. 17 harnesses."* / *"Search now reads your schemas and configs."* / *"Meet the agent where it already is."*
- **Always show explicit Before / After.** Put the old behavior right next to the new behavior (turns, tokens, latency, failure modes, or output format) so the reader feels the delta immediately.
- **Call out breaking or default changes plainly** under a clear section (*"Two defaults changed"*) with exact opt-out flags.

## 3. Show, Don't Just Tell — Interactive Elements & Visuals

- **Avoid walls of static HTML tables and bullet lists.** Break up long prose with:
  - **Interactive walkthroughs / steppers** (e.g., *"Watch the loop close"*: pick a question and a version, step through turns live, count tokens).
  - **Interactive before/after format or harness explorers** (tabs, filter pills, real copyable commands).
  - **Clean inline SVG architecture/pipeline diagrams** using XERJ's official CSS tokens (`--z-bg`, `--z-ink`, `--z-accent`, `--z-brand`, `--z-line`) so Day & Night themes stay WCAG AAA sharp.
  - **A real OG/cover card image** for the blog feature slot on the homepage and `/blog/`.
- **Validate visually** on both Desktop Chrome (`1440×900`) and iPhone (`390×844`) in Day and Night modes (`0px` overflow, `0` JS errors, crisp button contrast).

## 4. Confirm Every Claim With Evidence (Honesty Builds Trust)

- **Back every critical change with confirmation:**
  - **Benchmarks:** real measured numbers with exact scope (dataset, hardware, model, repetitions).
  - **Real use cases:** polyglot repos, security audits, reference coding, persistent memory, facts/counting — never toy demos.
  - **Impact:** turns saved, tokens saved, cost delta, latency delta, correctness delta — including losses and caveats.
  - **Novel research:** explain the *why* behind ideas like **[LeanT Wire](https://leant.org/spec)** ([`tools/xerj-code/LEANT.md`](../tools/xerj-code/LEANT.md), tokenizer-aware formatting avoiding 47.5% BPE `\n` corruption) and **neurosymbolic models** (Query-1.5 / Reader-1 compiling questions to auditable programs over facts) in plain, accessible prose.
- **Cite sources inline directly beneath every chart or stat** (`Sources: rc.106 search review, section 1.3 · field report, 12-10 run`), and explicitly label documented walkthroughs vs. live model calls.

## 5. Rhythm & Voice Checklist Before Publishing

- [ ] Does the H1 name the concrete user outcome (not an internal codename)?
- [ ] Does the opening paragraph tell a real story instead of listing PRs?
- [ ] Are there at least 1–2 interactive elements or visual diagrams that let the reader *experience* the before/after?
- [ ] Does every number trace to a verified run, with an inline source citation and scope?
- [ ] Are novel ideas (neurosymbolic models, LeanT Wire, hook architecture) explained clearly enough to inspire a reader who has never heard of XERJ?
- [ ] Does it end with one clear action (*"Hand it to your agent"* / one-line install)?
