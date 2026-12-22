// The code view in real Chrome, under the CSP the server ships.
import test from 'node:test';
import assert from 'node:assert/strict';
import { setup, skipReason, openOperator, census, assertCensusInert, assertNotPwned } from './harness.mjs';
import { codeFixture, HOSTILE_NAME } from '../fixtures/code.mjs';
import { PAYLOADS } from '../fixtures/hostile.mjs';

const skip = skipReason();
let ctx;
test.before(async () => { if (!skip) ctx = await setup(); });
test.after(async () => { if (ctx) await ctx.teardown(); });

const READY = `document.documentElement?.dataset.ready === '1'`;
const open = async (hash = '') => { ctx.engine.reset(); ctx.engine.state.code = codeFixture(); return openOperator(ctx, hash); };
const click = (page, selector) => page.eval(`(document.querySelector(${JSON.stringify(selector)}).click(), true)`);

test('indexed code makes the graph the home page; without code the console is unchanged', { skip }, async () => {
  const page = await open();
  await page.waitFor(READY, { label: 'the code view' });
  const seen = await page.eval(`({ title: document.querySelector('#title').textContent, lens: document.querySelector('[data-lens][aria-selected=true]').dataset.lens, rows: document.querySelectorAll('#list .row').length, map: document.querySelector('#map').width > 0, base: !!document.querySelector('link[href="assets/base.css"]') })`);
  assert.deepEqual(seen, { title: '2 functions. 1 makes a dangerous call.', lens: 'dangerous', rows: 1, map: true, base: false });
  await assertNotPwned(page, ctx.engine.origin, 'code home');
  await page.close();

  ctx.engine.reset();
  const plain = await openOperator(ctx);
  await plain.waitFor(`document.querySelector('.nav .brand')`, { label: 'the console' });
  assert.equal(await plain.eval(`!!document.querySelector('[data-section=code]') || !!document.querySelector('#map')`), false);
  await plain.close();
});

test('a dangerous call in the graph opens the code at its line, with the reason', { skip }, async () => {
  const page = await open('#/code/proj-docs/fn/main/src%2Fmain.c/10');
  await page.waitFor(READY, { label: 'the function' });
  await click(page, '#ego .n.d');
  await page.waitFor(`document.querySelector('#L12.at')`, { label: 'the marked line' });
  assert.match(await page.eval(`document.querySelector('#panel .pb').textContent`), /The destination size is never checked/);
  await page.close();
});

test('names, paths and code from the index stay text', { skip }, async () => {
  const page = await open('#/code/proj-docs/fn/main/src%2Fmain.c/10');
  await page.waitFor(READY, { label: 'main' });
  await click(page, '#ego .n.out:not(.d)');
  await page.waitFor(`document.querySelector('#panel h2')?.textContent === ${JSON.stringify(HOSTILE_NAME)}`, { label: 'the hostile function' });
  await click(page, '[data-lens=called]');
  await page.waitFor(`document.querySelector('#list .row b')?.textContent === ${JSON.stringify(HOSTILE_NAME)}`, { label: 'the hostile row' });
  await page.eval(`(() => { const q = document.querySelector('#q'); q.value = 'onerror'; q.dispatchEvent(new Event('input')); return true; })()`);
  await page.waitFor(`document.querySelectorAll('#hits [role=option]').length > 1`, { label: 'suggestions' });
  for (const scope of ['#list', '#panel', '#hits']) assertCensusInert(await census(page, scope), scope);
  assert.ok((await census(page, '#panel')).text.includes(PAYLOADS.script));
  await assertNotPwned(page, ctx.engine.origin, 'code view');
  await page.close();
});

test('the console is one click away, and Code is one click back', { skip }, async () => {
  const page = await open();
  await page.waitFor(READY, { label: 'the code view' });
  await click(page, 'header a[href="#/corpus"]');
  await page.waitFor(`document.querySelector('[data-section=code]')`, { label: 'the console with a Code link' });
  await click(page, '[data-section=code]');
  await page.waitFor(READY, { label: 'the code view again' });
  await page.close();
});

test('an expired session goes to sign-in and remembers the page', { skip }, async () => {
  const page = await open();
  await page.waitFor(READY, { label: 'the code view' });
  ctx.engine.state.operator = false;
  await page.eval(`(location.hash = '#/code/proj-docs/file/src%2Fmain.c', true)`);
  await page.waitFor(`location.pathname === '/_xerj-console/login'`, { label: 'the sign-in page' });
  assert.equal(await page.eval(`sessionStorage.getItem('xerj.next')`), '#/code/proj-docs/file/src%2Fmain.c');
  await page.close();
});
