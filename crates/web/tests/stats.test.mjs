// What the usage dialog says, in plain Node: no browser, no packages.
//
// Run with: node --test crates/web/tests/
import test from 'node:test';
import assert from 'node:assert/strict';

/** The smallest document the view draws on: elements, text, and no layout. */
function node(tag) {
  return {
    tag,
    attrs: {},
    children: [],
    className: '',
    dataset: {},
    textContent: '',
    setAttribute(key, value) {
      this.attrs[key] = value;
    },
    addEventListener() {},
    append(...added) {
      this.children.push(...added);
    },
    replaceChildren(...added) {
      this.children = added;
    },
  };
}

globalThis.document = {
  createElement: (tag) => node(tag),
  createTextNode: (text) => ({ ...node('#text'), text }),
  body: node('body'),
};

const { StatsView } = await import('../site/views/stats.mjs');

/** Every text of a subtree, in one string. */
function words(node) {
  if (node.tag === '#text') return node.text;
  const own = node.textContent ?? '';
  const below = (node.children ?? []).map(words).join(' ');

  return `${own} ${below}`.trim();
}

/** The cells of the table's heading row. */
function headings(view) {
  const table = view.body.children.find((child) => child.tag === 'table');

  return table.children[0].children[0].children.map(words);
}

function drawn(report) {
  const view = new StatsView(async () => report);

  view.ensureDialog();
  view.render(report);

  return view;
}

/** One attempt, priced, with a cache read and no miss. */
function attempt(overrides = {}) {
  return {
    key: 'qwen4',
    attempts: 3,
    requests: 3,
    ok_attempts: 3,
    failed_attempts: 0,
    retried_attempts: 0,
    reply_attempts: 3,
    summary_attempts: 0,
    warm_attempts: 0,
    prompt_tokens: 1000,
    cached_tokens: 900,
    cache_write_tokens: 140,
    cache_write_1h_tokens: 100,
    cache_write_5m_tokens: 40,
    completion_tokens: 10,
    total_tokens: 1010,
    cache_hit_pct: 90,
    cache_misses: 0,
    recached_tokens: 0,
    cost_usd: 0.25,
    cost: '$0.25',
    cache_saved_usd: 1.5,
    cache_saved: '$1.50',
    priced: 0,
    estimated: 3,
    unpriced: 0,
    cost_share_pct: 100,
    token_share_pct: 100,
    ttft_p50_ms: 200,
    ttft_p95_ms: 400,
    answer_ttft_p50_ms: 300,
    avg_encode_tok_s: 900,
    avg_decode_tok_s: 50,
    tool_calls: 2,
    tool_failures: 0,
    ...overrides,
  };
}

function report(overrides = {}) {
  return {
    group_by: 'model',
    logs_scanned: 4,
    skipped_lines: 0,
    all_time_attempts: 3,
    summary: attempt({ key: 'total', logs: 4 }),
    buckets: [attempt()],
    ...overrides,
  };
}

test('nothing matched is one line, and how much there was to match', () => {
  const view = drawn(
    report({
      summary: attempt({ attempts: 0, requests: 0, ok_attempts: 0 }),
      buckets: [],
      all_time_attempts: 111036,
    }),
  );

  assert.equal(view.body.children.length, 1);
  assert.equal(words(view.body), 'no attempts match (111,036 in all time)');
  assert.equal(view.status.textContent, '');
});

test('a spend is shown where it was counted, never rounded by the page', () => {
  // Four decimals wrote a fraction of a cent as one, and a four-figure spend
  // with digits it never had. The report carries the one form instead.
  for (const cost of ['≥ $1234.50', '$0.0004', '$0.01']) {
    const view = drawn(report({ summary: attempt({ cost }) }));

    assert.ok(words(view.body).includes(cost), `${cost} in ${words(view.body)}`);
    assert.ok(!words(view.body).includes('1234.5000'));
  }
});

test('a spend with no price reads as none, not as zero', () => {
  const view = drawn(
    report({ summary: attempt({ cost: undefined, cache_saved: undefined, unpriced: 3, estimated: 0 }) }),
  );

  assert.ok(!words(view.body).includes('$0.00'), words(view.body));
  assert.ok(words(view.body).includes('3 unpriced'), words(view.body));
});

test('the cache writes are split by how long the provider keeps them', () => {
  const view = drawn(report());

  // A split the report does not carry would read as none here, which is why
  // the fixture names one.
  assert.ok(words(view.body).includes('100 1h'), words(view.body));
  assert.ok(words(view.body).includes('40 5m'), words(view.body));
});

test('a view of one purpose holds no tool column', () => {
  assert.ok(headings(drawn(report())).includes('tools'));

  const asked = headings(drawn(report({ purpose: 'summary' })));

  assert.ok(!asked.includes('tools'), asked.join(' '));
  assert.ok(asked.includes('attempts'), asked.join(' '));
});
