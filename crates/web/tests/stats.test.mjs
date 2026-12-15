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

const { StatsView, statsAnswer } = await import('../site/views/stats.mjs');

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
    reported: 3,
    included: 0,
    estimated: 0,
    unknown: 0,
    plan_attempts: 0,
    plan_tokens: 0,
    unmapped: 0,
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

test('a refused answer is the server’s words in the status, and no figures', async () => {
  // The endpoint refuses the whole report when the configuration could not be
  // read for billing: the dialog says so where the figures would be, and the
  // body stays empty.
  const refusal = 'the configuration could not be read: InvalidConfig: unknown field `surplus`';
  const view = new StatsView(async () =>
    statsAnswer({ ok: false, status: 503, text: async () => `${refusal}\n` }),
  );

  view.ensureDialog();
  await view.load();

  assert.equal(view.status.textContent, `the stats were not read: ${refusal}`);
  assert.equal(view.body.children.length, 0);
});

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
  for (const cost of ['$1234.50', '$0.0004', '$0.01']) {
    const view = drawn(report({ summary: attempt({ cost }) }));

    assert.ok(words(view.body).includes(cost), `${cost} in ${words(view.body)}`);
    assert.ok(!words(view.body).includes('1234.5000'));
  }
});

test('a measured time reads in its two largest units past a minute', () => {
  // Eleven minutes is minutes and seconds, and eleven hours is hours: the
  // page never spends a smaller unit on a figure its parent would name.
  const view = drawn(report({ summary: attempt({ ttft_p50_ms: 62_000, ttft_p95_ms: 39_632_000 }) }));

  assert.ok(words(view.body).includes('1m 02s / 11h 00m'), words(view.body));
});

test('a time short of a second says the second before it, never the one it has not reached', () => {
  // Ninety-nine hundredths of a minute is 59.9 s: a page that rounded said
  // 60.0 s for a reply that never waited a minute.
  const view = drawn(report({ summary: attempt({ ttft_p50_ms: 59_999, ttft_p95_ms: 9_999 }) }));

  assert.ok(words(view.body).includes('59.9s / 9.99s'), words(view.body));
  assert.ok(!words(view.body).includes('60.0s'), words(view.body));
});

test('a spend with no price reads as none, not as zero', () => {
  const view = drawn(
    report({
      summary: attempt({ cost: undefined, cache_saved: undefined, reported: 0, estimated: 0, unknown: 3 }),
    }),
  );

  assert.ok(!words(view.body).includes('$0.00'), words(view.body));
  assert.ok(words(view.body).includes('3 unknown'), words(view.body));
});

test('an estimate and the exact sum are one total, and a plan is no dollar at all', () => {
  // Nobody priced this: the money is a local rate's and adds to the exact
  // sum without a mark beside it. What is left over is counted, not guessed at.
  const guessed = drawn(
    report({
      summary: attempt({
        cost: undefined,
        estimated_cost: '$160.72',
        reported: 0,
        estimated: 104255,
        unknown: 7432,
      }),
    }),
  );

  assert.ok(words(guessed.body).includes('$160.72'), words(guessed.body));
  assert.ok(words(guessed.body).includes('104,255 local'), words(guessed.body));
  assert.ok(words(guessed.body).includes('7,432 unknown'), words(guessed.body));

  // A subscription bills by the month: the page says what it used, and no
  // figure of money stands for it.
  const subscribed = attempt({
    key: 'opencode',
    cost: undefined,
    estimated_cost: undefined,
    cache_saved: undefined,
    reported: 0,
    included: 0,
    plan_attempts: 1350,
    plan_tokens: 151000000,
  });
  const plan = drawn(report({ summary: subscribed, buckets: [subscribed] }));

  assert.ok(!words(plan.body).includes('$'), words(plan.body));
  assert.ok(words(plan.body).includes('1,350 attempts · 151.00M tokens'), words(plan.body));
  assert.ok(words(plan.body).includes('not billed per token'), words(plan.body));
});

test('a saving only a local rate priced adds to the exact saving without a mark', () => {
  const view = drawn(
    report({
      summary: attempt({ cache_saved: '$1.00', estimated_cache_saved: '$0.50' }),
    }),
  );

  assert.ok(words(view.body).includes('$1.50'), words(view.body));
});

test('a provider the configuration no longer names is said, not billed', () => {
  const view = drawn(report({ summary: attempt({ unmapped: 12 }) }));

  assert.ok(
    words(view.status).includes('12 attempts whose provider the configuration no longer names'),
    words(view.status),
  );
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
