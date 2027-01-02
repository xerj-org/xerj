// A small indexed source, in the shapes xerj-console-api/src/code.rs serves,
// with names and code written by an attacker: anyone can put a file in a repo.
import { PAYLOADS } from './hostile.mjs';

export const HOSTILE_NAME = PAYLOADS.imgOnerror;
const FILES = ['src/main.c', `src/${PAYLOADS.svgOnload}.c`];
const main = [0, 0, 'main', 10], evil = [1, 0, HOSTILE_NAME, 3];

export function codeFixture() {
  let reads = 0;
  return {
    sources: [{ index: 'proj-docs', title: 'proj', records: 2, security: false }],
    answer(what, q) {
      if (what === 'map') {
        // First use: the engine is still reading the index.
        if (reads++ === 0) return { ready: false, read: 1234 };
        return {
          ready: true, functions: 2, truncated: false, security: false, past: 0, risky: 1,
          dirs: [['src', 0, 0, 6, 2]], files: [[0, FILES[0], -2, 0, 1, [0, 1]], [0, FILES[1], 2, 0, 1, []]], edges: [],
          classes: [{ id: 'unbounded-copy', why: 'The destination size is never checked.', calls: 1, functions: 1 }],
        };
      }
      if (what === 'list') return q.get('lens') === 'dangerous' ? { total: 1, rows: [[main, 1, ['strcpy']]] } : { total: 1, rows: [[evil, 1, null]] };
      if (what === 'file') return { path: q.get('path'), functions: q.get('path') === FILES[0] ? [['main', 10, [0], 0, false]] : [[HOSTILE_NAME, 3, [], 1, false]] };
      if (what === 'find') return { functions: [[evil, 1]], files: [[1, 1]], dirs: [], calls: [] };
      const shared = { defined: true, k: 0, definitions: [], n_definitions: 1, past: [], language: 'c', entry: null, features: null };
      if (q.get('name') === 'main') return { ...shared, name: 'main', path: FILES[0], file: 0, line: 10, end: 12, callers: [], n_callers: 0, calls: [[HOSTILE_NAME, [11], 1]], sinks: [[12, 'strcpy', 'unbounded-copy']], code_line: 10, code: `int main(void) {\n  // ${PAYLOADS.script}\n  strcpy(a, b); }` };
      return { ...shared, name: HOSTILE_NAME, path: FILES[1], file: 1, line: 3, end: 3, callers: [main], n_callers: 1, calls: [], sinks: [], code_line: 3, code: PAYLOADS.script };
    },
  };
}
