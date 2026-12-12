// What a query asks of the words of a row: the words it is read as, whether a
// row holds every one of them, the parts of it that answer them, and the nodes
// those parts are drawn as. The palette and the mentions both ask, and only
// the rows a list paints are asked what of them to paint.

/**
 * `query` as the words a row is read by: in lower case, in the order typed,
 * and one word for each run of space, as the terminal's menus read it.
 */
export function words(query) {
  return String(query ?? '').toLowerCase().split(/\s+/).filter(Boolean);
}

/** `texts` as the one line a row is searched as: one space between them. */
function line(texts) {
  return texts.map((text) => String(text ?? '')).join(' ');
}

/**
 * Whether `texts` hold every one of `words`, which are in lower case, wherever
 * in them they stand: the walk that keeps a row. It folds nothing and keeps
 * nothing; what a row answers is `answers`, read for the rows a list paints.
 */
export function holds(texts, words) {
  const text = line(texts).toLowerCase();

  return words.every((word) => text.includes(word));
}

/**
 * What of `texts` answers `words`, which are in lower case: a range list each,
 * the range of a word found in the text it stands in, in the order typed and
 * joined where one meets the next. A range that runs from one text into the
 * next is cut where the two meet, and the space between them answers nothing
 * of its own.
 */
export function answers(texts, words) {
  const listed = texts.map((text) => String(text ?? ''));
  const held = listed.map(() => []);
  const starts = [];

  let joined = '';
  for (const text of listed) {
    starts.push(joined.length);
    joined += `${text} `;
  }

  const lower = fold(joined);

  for (const word of words) {
    for (const [from, to] of found(lower, word)) {
      listed.forEach((text, index) => {
        const start = starts[index];
        const first = Math.max(from, start);
        const last = Math.min(to, start + text.length);

        if (first < last) held[index].push([first - start, last - start]);
      });
    }
  }

  return held.map(merged);
}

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
 * The ranges of the folded `lower` that spell `word`, which is in lower case:
 * in the order they are found and joined where one meets the next.
 */
function found(lower, word) {
  if (word === '') return [];

  const ranges = [];

  for (let from = lower.text.indexOf(word); from >= 0; from = lower.text.indexOf(word, from + word.length)) {
    const first = lower.at[from][0];
    const last = lower.at[from + word.length - 1][1];
    const before = ranges[ranges.length - 1];

    if (before !== undefined && first <= before[1]) before[1] = Math.max(before[1], last);
    else ranges.push([first, last]);
  }

  return ranges;
}

/** `ranges` in the order they were found, joined where one meets the next. */
function merged(ranges) {
  const joined = [];

  for (const range of ranges.sort((one, other) => one[0] - other[0] || one[1] - other[1])) {
    const before = joined[joined.length - 1];

    if (before !== undefined && range[0] <= before[1]) before[1] = Math.max(before[1], range[1]);
    else joined.push(range);
  }

  return joined;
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
