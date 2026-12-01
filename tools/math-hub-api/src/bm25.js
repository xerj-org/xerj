// Okapi BM25 over an in-memory postings list.
// k1 saturates term frequency; b penalises long documents.
const K1 = 1.2;
const B = 0.75;

// Tokens keep dotted Lean names and hyphenated status values whole, and
// also index their pieces so a query can name either form.
export function tokenize(text) {
  if (text == null) return [];
  const raw = String(text).toLowerCase();
  const out = [];
  const re = /[a-z0-9]+(?:[._-][a-z0-9]+)*/g;
  let match;
  while ((match = re.exec(raw))) {
    const whole = match[0];
    if (whole.length >= 2 || /^q\d+$/.test(whole)) out.push(whole);
    if (/[._-]/.test(whole)) {
      for (const part of whole.split(/[._-]+/)) {
        if (part.length >= 2 || /^q\d+$/.test(part)) out.push(part);
      }
    }
  }
  return out;
}

export function termFrequencies(text, weight = 1) {
  const tf = new Map();
  if (!weight) return tf;
  for (const token of tokenize(text)) tf.set(token, (tf.get(token) || 0) + weight);
  return tf;
}

export function addFrequencies(into, text, weight = 1) {
  for (const [token, count] of termFrequencies(text, weight)) {
    into.set(token, (into.get(token) || 0) + count);
  }
  return into;
}

export function buildBm25(docs) {
  const df = new Map();
  const postings = new Map();
  let total = 0;
  for (let i = 0; i < docs.length; i++) {
    const doc = docs[i];
    total += doc.len;
    for (const [term, tf] of doc.tf) {
      df.set(term, (df.get(term) || 0) + 1);
      let list = postings.get(term);
      if (!list) postings.set(term, (list = []));
      list.push({ i, tf });
    }
  }
  const n = docs.length;
  return { docs, df, postings, n, avgdl: n ? total / n : 0 };
}

export function scoreBm25(index, queryTokens) {
  const scores = new Map();
  if (!index.n || !index.avgdl) return scores;
  const terms = [...new Set(queryTokens)];
  for (const term of terms) {
    const df = index.df.get(term);
    const list = index.postings.get(term);
    if (!df || !list) continue;
    const idf = Math.log(1 + (index.n - df + 0.5) / (df + 0.5));
    for (const post of list) {
      const doc = index.docs[post.i];
      const denom = post.tf + K1 * (1 - B + B * (doc.len / index.avgdl));
      const inc = idf * ((post.tf * (K1 + 1)) / denom);
      scores.set(doc.id, (scores.get(doc.id) || 0) + inc);
    }
  }
  return scores;
}
