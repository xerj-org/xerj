/* XERJ.AI interactive UX · filters · tabs · sliders · theme.
   Loaded at end of every marketing page. Vanilla — no framework. */
(function () {
  'use strict';

  const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];
  const esc = s => (window.CSS && CSS.escape ? CSS.escape(s) : s);

  /* ---------- theme toggle ---------- */
  const THEME_KEY = 'xerj-theme';
  const root = document.documentElement;
  const themeBtns = $$('button[data-theme]');

  const applyTheme = (theme, persist = true) => {
    if (!theme) return;
    root.setAttribute('data-theme', theme);
    themeBtns.forEach(btn => {
      const active = btn.getAttribute('data-theme') === theme;
      btn.classList.toggle('active', active);
      btn.setAttribute('aria-pressed', String(active));
    });
    if (persist) {
      try { localStorage.setItem(THEME_KEY, theme); } catch (_) {}
    }
  };

  if (themeBtns.length) {
    let initial = root.getAttribute('data-theme');
    try { initial = localStorage.getItem(THEME_KEY) || initial; } catch (_) {}
    if (initial) applyTheme(initial, false);

    themeBtns.forEach(btn => {
      btn.addEventListener('click', () => applyTheme(btn.getAttribute('data-theme')));
    });
  }

  /* ---------- copyable agent prompts and commands ---------- */
  const fallbackCopy = text => {
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.cssText = 'position:fixed;top:0;left:0;opacity:0;pointer-events:none';
    document.body.appendChild(ta);
    ta.select();
    let copied = false;
    try { copied = document.execCommand('copy'); } catch (_) {}
    ta.remove();
    return copied;
  };

  $$('[data-copy]').forEach(btn => {
    const label = btn.textContent;
    let resetTimer;

    const done = copied => {
      clearTimeout(resetTimer);
      btn.textContent = copied ? 'COPIED' : 'COPY FAILED';
      btn.classList.toggle('is-copied', copied);
      btn.classList.toggle('is-error', !copied);
      resetTimer = setTimeout(() => {
        btn.textContent = label;
        btn.classList.remove('is-copied', 'is-error');
      }, 1400);
    };

    btn.addEventListener('click', () => {
      const text = btn.getAttribute('data-copy') ?? '';
      if (navigator.clipboard?.writeText) {
        navigator.clipboard.writeText(text)
          .then(() => done(true))
          .catch(() => done(fallbackCopy(text)));
      } else {
        done(fallbackCopy(text));
      }
    });
  });

  /* ---------- chip filters ---------- */
  $$('.chips[data-filter]').forEach(group => {
    const name  = esc(group.getAttribute('data-filter'));
    const chips = $$('.chip', group);
    const items = $$(`[data-filterable="${name}"]`).map(el => ({
      el,
      tags: (el.getAttribute('data-tags') || '').split(/\s+/).filter(Boolean),
    }));

    chips.forEach(c => c.setAttribute('aria-pressed', String(c.classList.contains('active'))));

    group.addEventListener('click', e => {
      const chip = e.target.closest('.chip');
      if (!chip || !group.contains(chip)) return;

      const value = chip.getAttribute('data-value');
      chips.forEach(c => {
        const active = c === chip;
        c.classList.toggle('active', active);
        c.setAttribute('aria-pressed', String(active));
      });

      items.forEach(({ el, tags }) => {
        const match = value === 'all' || tags.includes(value);
        el.classList.toggle('dim', !match);
        el.inert = !match;
      });
    });
  });

  /* ---------- tabs / panes ---------- */
  $$('.tabs[data-tabs]').forEach(group => {
    const name  = esc(group.getAttribute('data-tabs'));
    const tabs  = $$('.tab', group);
    const panes = $$(`.pane[data-group="${name}"]`);

    const activate = tab => {
      const paneId = tab.getAttribute('data-pane');
      tabs.forEach(t => {
        const active = t === tab;
        t.classList.toggle('active', active);
        t.setAttribute('aria-selected', String(active));
      });
      panes.forEach(p => {
        p.classList.toggle('active', p.getAttribute('data-pane') === paneId);
      });
    };

    tabs.forEach(t => t.setAttribute('aria-selected', String(t.classList.contains('active'))));

    group.addEventListener('click', e => {
      const tab = e.target.closest('.tab');
      if (tab && group.contains(tab)) activate(tab);
    });

    group.addEventListener('keydown', e => {
      const idx = tabs.indexOf(e.target.closest('.tab'));
      if (idx === -1) return;

      const moves = {
        ArrowRight: (idx + 1) % tabs.length,
        ArrowLeft:  (idx - 1 + tabs.length) % tabs.length,
        Home:       0,
        End:        tabs.length - 1,
      };
      if (!(e.key in moves)) return;

      e.preventDefault();
      const next = tabs[moves[e.key]];
      next.focus();
      activate(next);
    });
  });

  /* ---------- sliders (cost-savings, catalog-scale) ---------- */
  $$('input[type="range"][data-slider]').forEach(slider => {
    const name    = esc(slider.getAttribute('data-slider'));
    const fmt     = slider.getAttribute('data-format') || '{value}';
    const outputs = $$(`[data-slider-out="${name}"]`);
    const targets = $$(`[data-slider-update="${name}"]`);
    const min     = Number(slider.min || 0);
    const max     = Number(slider.max || 100);

    const update = () => {
      const v = slider.value;
      const pct = max > min ? ((Number(v) - min) / (max - min)) * 100 : 0;
      slider.style.setProperty('--slider-pct', `${pct}%`);

      const formatted = fmt.replaceAll('{value}', v);
      outputs.forEach(o => { o.textContent = formatted; });

      targets.forEach(target => {
        const at = target.getAttribute('data-at-' + v);
        if (at !== null && target._lastAt !== at) {
          target.innerHTML = at;
          target._lastAt = at;
        }
      });
    };

    slider.addEventListener('input', update);
    update();
  });
})();
