import test from 'node:test';
import assert from 'node:assert/strict';
import { hitsToCsv, toCsv } from '../src/data/export.js';

test('CSV cells keep RFC 4180 quoting', () => {
  assert.equal(
    toCsv(['a', 'b'], [['x,y', 'say "hi"'], [null, 'line\nbreak']]),
    'a,b\r\n"x,y","say ""hi"""\r\n,"line\nbreak"\r\n',
  );
});

test('formula-shaped cells are neutralized, plain numbers are not', () => {
  // Exported hits carry other people's document text and ids; a cell a
  // spreadsheet reads as a formula must open as text, not execute.
  for (const cell of [
    '=2+2',
    '+2+2',
    '-2+2',
    '@SUM(A1:A2)',
    '\t=2+2',
    ' =2+2',
    '|2+2',
    '%2+2',
  ]) {
    assert.equal(toCsv(['v'], [[cell]]), `v\r\n'${cell}\r\n`, cell);
  }
  for (const cell of [-1.5, '+3', '-2e3', 42, '2026-01-01']) {
    assert.equal(toCsv(['v'], [[cell]]), `v\r\n${cell}\r\n`, String(cell));
  }
});

test('hitsToCsv neutralizes a hostile document id', () => {
  const csv = hitsToCsv([{
    _index: 'idx',
    _id: '=2+2',
    _score: 1.5,
    _ts: '2026-01-01',
    _source: { title: 'hi, there' },
  }]);
  assert.equal(
    csv,
    'index,id,score,ts,source\r\n' +
      'idx,\'=2+2,1.5,2026-01-01,"{""title"":""hi, there""}"\r\n',
  );
});
