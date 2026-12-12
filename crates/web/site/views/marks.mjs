// What a query marks in the words of a row: the parts of them that answer it,
// and the nodes they are drawn as. The palette and the mentions both ask, so
// the walk that says a row is kept is the one that says what of it is painted.

/**
 * `text` in lower case, and where each of its code units stood in the text it
 * was read from: what a match found in the folded text needs to paint the
 * original, whatever the case of either, and whatever characters folding made
 * of one.
 */
function fold(text) {
  const at = [];

  // A character's own lower case says how much of the folded text it takes.
  // The whole text is folded whole all the same, since a character's lower
  // case may turn on the one beside it — a Greek sigma is a final one at the
  // end of a word — and the two agree in length.
  let index = 0;
  for (const ch of text) {
    const length = ch.toLowerCase().length;

    for (let unit = 0; unit < length; unit += 1) at.push([index, index + ch.length]);
    index += ch.length;
  }

  return { text: text.toLowerCase(), at };
}

/**
 * The ranges of `text` that spell `query`, whatever the case of either: each
 * as the index of its first character and of the one past its last, in the
 * order they are found and joined where one meets the next.
 */
export function hits(text, query) {
  const word = query.toLowerCase();

  if (word === '') return [];

  const lower = fold(text);
  const found = [];

  for (let from = lower.text.indexOf(word); from >= 0; from = lower.text.indexOf(word, from + word.length)) {
    const first = lower.at[from][0];
    const last = lower.at[from + word.length - 1][1];
    const before = found[found.length - 1];

    if (before !== undefined && first <= before[1]) before[1] = Math.max(before[1], last);
    else found.push([first, last]);
  }

  return found;
}

/**
 * What of `texts` answers `query`, a range list each: the texts read as the
 * one line they are matched as, so a range that runs from one into the next is
 * cut where they meet, and the space between them answers nothing of its own.
 */
export function answers(texts, query) {
  const listed = texts.map((text) => String(text ?? ''));
  const held = listed.map(() => []);
  const starts = [];

  let joined = '';
  for (const text of listed) {
    starts.push(joined.length);
    joined += `${text} `;
  }

  for (const [from, to] of hits(joined, query)) {
    listed.forEach((text, index) => {
      const start = starts[index];
      const first = Math.max(from, start);
      const last = Math.min(to, start + text.length);

      if (first < last) held[index].push([first - start, last - start]);
    });
  }

  return held;
}

/**
 * `text` as the nodes a row draws: what answers the query in a `match` span,
 * and what stands between in text of its own. Every node is made here, so no
 * text of a row is ever read as markup.
 */
export function painted(text, ranges) {
  const nodes = [];

  let at = 0;
  for (const [first, last] of ranges) {
    if (at < first) nodes.push(document.createTextNode(text.slice(at, first)));

    const span = document.createElement('span');
    span.className = 'match';
    span.textContent = text.slice(first, last);
    nodes.push(span);
    at = last;
  }

  if (at < text.length) nodes.push(document.createTextNode(text.slice(at)));

  return nodes;
}
