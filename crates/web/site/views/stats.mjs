// The usage dialog: what the owner's stats endpoint says, drawn on the page's
// own surface. It is opened from the palette and adds no markup to index.html
// until then; its words are the page's, and `.stats` in app.css draws it on the
// tokens rather than on a fill and a corner of its own.

const RANGES = ['24h', '7d', '30d', '90d', 'all'];
const GROUPS = ['model', 'provider', 'profile', 'day', 'week', 'month'];

/** A count with its thousands set apart, as the reports write them. */
function fmtNumber(n) {
  return String(n ?? 0).replace(/\B(?=(\d{3})+(?!\d))/g, ',');
}

/** One of a thing, or however many: `1 request`, `3 requests`. */
function plural(n, one, many) {
  return `${fmtNumber(n)} ${n === 1 ? one : many}`;
}

function fmtCount(n) {
  if (n >= 1e9) return `${(n / 1e9).toFixed(2)}B`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(2)}M`;
  if (n >= 1e3) return `${(n / 1e3).toFixed(1)}K`;
  return String(n ?? 0);
}

/**
 * A length of time in the two largest units it fills: `11m 09s`, `3h 07m`,
 * `2d 05h`, and `59s` under a minute. The smaller unit keeps two digits, so a
 * value growing through a unit never widens the column beside it.
 */
function span(seconds) {
  if (seconds < 60) return `${Math.floor(seconds)}s`;
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ${String(Math.floor(seconds % 60)).padStart(2, '0')}s`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}h ${String(Math.floor((seconds % 3600) / 60)).padStart(2, '0')}m`;
  return `${Math.floor(seconds / 86400)}d ${String(Math.floor((seconds % 86400) / 3600)).padStart(2, '0')}h`;
}

/**
 * A measured length of time: milliseconds, seconds, then the two largest
 * units. What is left over is cut rather than rounded, as a turn's own time
 * is: no figure reads as the second it has not reached.
 */
function fmtMs(ms) {
  if (ms == null) return '-';
  if (ms >= 60000) return span(ms / 1000);
  if (ms >= 10000) return `${Math.floor(ms / 1000)}.${Math.floor((ms % 1000) / 100)}s`;
  if (ms >= 1000) return `${Math.floor(ms / 1000)}.${String(Math.floor((ms % 1000) / 10)).padStart(2, '0')}s`;
  return `${ms}ms`;
}

function fmtRate(r) {
  return r == null ? '-' : `${r.toFixed(1)}`;
}

/**
 * What a bucket's money is, in its own cell: the price the provider gave, the
 * estimate beside it named as one, or `plan` where nothing bills by the token.
 */
function costCell(b) {
  const parts = [];
  if (b.cost) parts.push(b.cost);
  if (b.estimated_cost) parts.push(`est. ${b.estimated_cost}`);

  if (parts.length) return parts.join(' · ');

  return b.plan_attempts > 0 ? 'plan' : '-';
}

function el(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);

  for (const [key, value] of Object.entries(attrs)) {
    if (key === 'class') node.className = value;
    else if (key.startsWith('on')) node.addEventListener(key.slice(2), value);
    else node.setAttribute(key, value);
  }

  for (const child of children) {
    if (child == null) continue;
    node.append(typeof child === 'string' ? document.createTextNode(child) : child);
  }

  return node;
}

/** One choice of the dialog's two rows: a range, or a grouping. */
function choice(text, active, pick) {
  const button = el('button', { type: 'button', class: 'stats-choice', onclick: pick }, text);

  button.dataset.active = String(active);

  return button;
}

/**
 * A stats answer: the report it carries, or the words it was refused with. A
 * refusal is this server's own — a configuration it could not read, say — and
 * the dialog shows those rather than the status they came under.
 */
export async function statsAnswer(response) {
  if (!response.ok) throw new Error((await response.text()).trim() || `HTTP ${response.status}`);

  return response.json();
}

export class StatsView {
  constructor(fetchStats) {
    this.fetchStats = fetchStats;
    this.since = '30d';
    this.groupBy = 'model';
    this.model = '';
    this.dialog = null;
    this.body = null;
    this.status = null;
    this.seq = 0;
  }

  ensureDialog() {
    if (this.dialog) return;

    const close = el('button', { type: 'button', class: 'stats-close', onclick: () => this.close() }, 'close');
    const ranges = el('div', { class: 'stats-choices' });
    const groups = el('div', { class: 'stats-choices' });
    const filter = el('input', {
      type: 'search',
      class: 'stats-filter',
      placeholder: 'model',
      'aria-label': 'model',
      oninput: (event) => {
        this.model = event.target.value.trim();
        this.load();
      },
    });

    this.rangeBtns = new Map();
    for (const range of RANGES) {
      const button = choice(range, range === this.since, () => {
        this.since = range;
        this.syncButtons();
        this.load();
      });

      this.rangeBtns.set(range, button);
      ranges.append(button);
    }

    this.groupBtns = new Map();
    for (const group of GROUPS) {
      const button = choice(group, group === this.groupBy, () => {
        this.groupBy = group;
        this.syncButtons();
        this.load();
      });

      this.groupBtns.set(group, button);
      groups.append(button);
    }

    this.status = el('p', { class: 'stats-status' }, '');
    this.body = el('div', { class: 'stats-body' });

    const header = el('header', { class: 'stats-head' }, el('h2', { class: 'stats-title', id: 'stats-title' }, 'usage'), close);
    const controls = el('div', { class: 'stats-controls' }, ranges, groups, filter);

    this.dialog = el('dialog', { class: 'stats', 'aria-labelledby': 'stats-title' }, header, controls, this.status, this.body);
    this.dialog.addEventListener('click', (event) => {
      if (event.target === this.dialog) this.close();
    });
    document.body.append(this.dialog);
    this.syncButtons();
  }

  syncButtons() {
    for (const [key, button] of this.rangeBtns) button.dataset.active = String(key === this.since);
    for (const [key, button] of this.groupBtns) button.dataset.active = String(key === this.groupBy);
  }

  open() {
    this.ensureDialog();
    if (!this.dialog.open) this.dialog.showModal();
    this.load();
  }

  close() {
    if (this.dialog?.open) this.dialog.close();
  }

  async load() {
    const id = ++this.seq;

    this.status.textContent = 'loading';

    const params = new URLSearchParams();

    if (this.since && this.since !== 'all') params.set('since', this.since);
    params.set('group_by', this.groupBy);
    if (this.model) params.set('model', this.model);

    try {
      const report = await this.fetchStats(params.toString());

      if (id !== this.seq) return;
      this.render(report);
    } catch (error) {
      if (id !== this.seq) return;
      this.status.textContent = `the stats were not read: ${error?.message ?? error}`;
      this.body.replaceChildren();
    }
  }

  render(report) {
    const s = report.summary;

    // Nothing matched is one line, said once, with what there was to match:
    // a table of zeros would read as a session that spent none.
    if (!s.attempts) {
      this.status.textContent = '';

      const line = `no attempts match (${fmtNumber(report.all_time_attempts)} in all time)`;

      this.body.replaceChildren(el('p', { class: 'stats-empty' }, line));
      return;
    }

    const skipped = report.skipped_lines
      ? ` · ${fmtNumber(report.skipped_lines)} lines could not be read`
      : '';
    // A log names its endpoint and model, and the money it spent means what
    // today's file says that endpoint charges: one it no longer names may be
    // a plan, so its dollars are said to be unmapped rather than billed.
    const unmapped = s.unmapped
      ? ` · ${plural(s.unmapped, 'attempt', 'attempts')} whose provider the configuration no longer names: a plan's dollars would be fiction`
      : '';

    this.status.textContent =
      `${plural(report.logs_scanned, 'log', 'logs')} scanned (${fmtNumber(s.logs)} matched) · ` +
      `${plural(s.attempts, 'attempt', 'attempts')} (${fmtNumber(s.failed_attempts)} failed, ${fmtNumber(s.retried_attempts)} retried) · ` +
      `${plural(s.requests, 'request', 'requests')}${skipped}${unmapped}`;

    const card = (label, value, sub = '') => el(
      'div',
      { class: 'stats-card' },
      el('div', { class: 'stats-card-label' }, label),
      el('div', { class: 'stats-card-value' }, value),
      sub ? el('div', { class: 'stats-card-sub' }, sub) : null,
    );

    // A price, and a spend saved, are written where they were counted: the
    // page shows the one form every surface shows and rounds nothing itself.
    // The four classes stand apart, so an estimate is never read as a price.
    const plan = s.plan_attempts > 0
      ? card(
          'plan',
          `${plural(s.plan_attempts, 'attempt', 'attempts')} · ${fmtCount(s.plan_tokens)} tokens`,
          'not billed per token',
        )
      : null;
    const cards = el(
      'div',
      { class: 'stats-cards' },
      card(
        'cost',
        [s.cost, s.estimated_cost ? `est. ${s.estimated_cost}` : null].filter(Boolean).join(' + ') || '-',
        `${fmtNumber(s.reported + s.included)} priced · ${fmtNumber(s.estimated)} est · ${fmtNumber(s.unknown)} unknown`,
      ),
      plan,
      card('tokens', fmtCount(s.total_tokens), `${fmtCount(s.prompt_tokens)} in · ${fmtCount(s.completion_tokens)} out`),
      card('cache hit rate', `${s.cache_hit_pct.toFixed(0)}%`, `${fmtCount(s.cached_tokens)} read · ${fmtCount(s.cache_write_1h_tokens)} 1h · ${fmtCount(s.cache_write_5m_tokens)} 5m write`),
      card(
        'cache saved',
        // An estimate is named as one: the two are never added together.
        [s.cache_saved, s.estimated_cache_saved ? `est. ${s.estimated_cache_saved}` : null].filter(Boolean).join(' · ') || '-',
        `${plural(s.cache_misses, 'miss', 'misses')} · ${fmtCount(s.recached_tokens)} re-cached`,
      ),
      card('ttft p50 / p95', `${fmtMs(s.ttft_p50_ms)} / ${fmtMs(s.ttft_p95_ms)}`, `answer p50 ${fmtMs(s.answer_ttft_p50_ms)}`),
      card('speed enc / dec', `${fmtRate(s.avg_encode_tok_s)} / ${fmtRate(s.avg_decode_tok_s)}`, 'tok/s'),
    );

    const th = (text, numeric = true) => el('th', { class: 'stats-head-cell', 'data-num': String(numeric) }, text);
    const td = (text, numeric = true) => el('td', { class: 'stats-cell', 'data-num': String(numeric) }, text);

    // A purpose is a request's and a tool call is none: a view of one purpose
    // holds no tool calls to count.
    const tools = report.purpose == null;
    const head = el('tr', {},
      th(report.group_by, false),
      th('attempts'),
      th('tokens'),
      th('tok%'),
      th('cache%'),
      th('cost'),
      th('cost%'),
      th('ttft p50'),
      th('dec t/s'),
      ...(tools ? [th('tools')] : []),
    );
    const rows = report.buckets.map((b) => el('tr', {},
      td(b.key, false),
      td(fmtNumber(b.attempts)),
      td(fmtCount(b.total_tokens)),
      td(`${b.token_share_pct.toFixed(1)}%`),
      td(`${b.cache_hit_pct.toFixed(1)}%`),
      td(costCell(b)),
      td(`${b.cost_share_pct.toFixed(1)}%`),
      td(fmtMs(b.ttft_p50_ms)),
      td(fmtRate(b.avg_decode_tok_s)),
      ...(tools ? [td(`${fmtNumber(b.tool_calls)}${b.tool_failures ? ` (${fmtNumber(b.tool_failures)}!)` : ''}`)] : []),
    ));

    const table = el(
      'table',
      { class: 'stats-table' },
      el('thead', {}, head),
      el('tbody', {}, ...rows),
    );

    this.body.replaceChildren(cards, table);
  }
}
