// Analytics modal powered by GET /api/stats. Uses native <dialog> and the
// existing theme tokens so it adds zero markup to index.html until opened.

const RANGES = ['24h', '7d', '30d', '90d', 'all'];
const GROUPS = ['model', 'provider', 'profile', 'day', 'week', 'month'];

function fmtCount(n) {
  if (n >= 1e9) return `${(n / 1e9).toFixed(2)}B`;
  if (n >= 1e6) return `${(n / 1e6).toFixed(2)}M`;
  if (n >= 1e3) return `${(n / 1e3).toFixed(1)}K`;
  return String(n ?? 0);
}

function fmtMs(ms) {
  if (ms == null) return '-';
  if (ms >= 10000) return `${(ms / 1000).toFixed(1)}s`;
  if (ms >= 1000) return `${(ms / 1000).toFixed(2)}s`;
  return `${ms}ms`;
}

function fmtRate(r) {
  return r == null ? '-' : `${r.toFixed(1)}`;
}

function el(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === 'class') node.className = v;
    else if (k === 'style') node.setAttribute('style', v);
    else if (k.startsWith('on')) node.addEventListener(k.slice(2), v);
    else node.setAttribute(k, v);
  }
  for (const child of children) {
    if (child == null) continue;
    node.append(typeof child === 'string' ? document.createTextNode(child) : child);
  }
  return node;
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
    const closeBtn = el('button', {
      type: 'button',
      style: 'border:1px solid var(--border, #444);background:transparent;color:inherit;padding:4px 10px;border-radius:6px;cursor:pointer;',
      onclick: () => this.close(),
    }, 'Close');

    const rangeWrap = el('div', { style: 'display:flex;gap:4px;flex-wrap:wrap;' });
    this.rangeBtns = new Map();
    for (const r of RANGES) {
      const btn = el('button', {
        type: 'button',
        onclick: () => { this.since = r; this.syncButtons(); this.load(); },
      }, r);
      this.rangeBtns.set(r, btn);
      rangeWrap.append(btn);
    }

    const groupWrap = el('div', { style: 'display:flex;gap:4px;flex-wrap:wrap;' });
    this.groupBtns = new Map();
    for (const g of GROUPS) {
      const btn = el('button', {
        type: 'button',
        onclick: () => { this.groupBy = g; this.syncButtons(); this.load(); },
      }, g);
      this.groupBtns.set(g, btn);
      groupWrap.append(btn);
    }

    const filterInput = el('input', {
      type: 'search',
      placeholder: 'Filter model…',
      style: 'padding:4px 8px;border:1px solid var(--border, #444);border-radius:6px;background:transparent;color:inherit;font:inherit;min-width:140px;',
      oninput: (ev) => { this.model = ev.target.value.trim(); this.load(); },
    });

    this.status = el('div', { style: 'font-size:12px;opacity:0.75;margin:8px 0;' }, '');
    this.body = el('div', { style: 'overflow:auto;max-height:68vh;' });

    const header = el(
      'div',
      { style: 'display:flex;justify-content:space-between;align-items:center;gap:12px;margin-bottom:10px;' },
      el('strong', { style: 'font-size:15px;' }, 'Usage & Cost Analytics'),
      closeBtn,
    );
    const controls = el(
      'div',
      { style: 'display:flex;flex-wrap:wrap;gap:10px;align-items:center;margin-bottom:8px;' },
      rangeWrap,
      el('span', { style: 'opacity:0.4;' }, '|'),
      groupWrap,
      filterInput,
    );

    this.dialog = el(
      'dialog',
      {
        style: 'width:min(960px, 94vw);max-width:960px;padding:16px 18px;border-radius:10px;border:1px solid var(--border, #444);background:var(--surface, var(--bg, #111));color:var(--fg, #eee);font-family:var(--font-sans, system-ui, sans-serif);',
      },
      header,
      controls,
      this.status,
      this.body,
    );
    this.dialog.addEventListener('click', (ev) => {
      if (ev.target === this.dialog) this.close();
    });
    document.body.append(this.dialog);
    this.syncButtons();
  }

  syncButtons() {
    const styleBtn = (btn, active) => {
      btn.setAttribute(
        'style',
        `padding:3px 9px;border-radius:6px;cursor:pointer;font-size:12px;border:1px solid var(--border, #444);` +
        (active
          ? 'background:var(--accent, #5b8cff);color:#fff;border-color:transparent;'
          : 'background:transparent;color:inherit;'),
      );
    };
    for (const [k, btn] of this.rangeBtns) styleBtn(btn, k === this.since);
    for (const [k, btn] of this.groupBtns) styleBtn(btn, k === this.groupBy);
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
    this.status.textContent = 'Loading analytics…';
    const params = new URLSearchParams();
    if (this.since && this.since !== 'all') params.set('since', this.since);
    params.set('group_by', this.groupBy);
    if (this.model) params.set('model', this.model);
    try {
      const report = await this.fetchStats(params.toString());
      if (id !== this.seq) return;
      this.render(report);
    } catch (err) {
      if (id !== this.seq) return;
      this.status.textContent = `Failed to load stats: ${err?.message ?? err}`;
      this.body.replaceChildren();
    }
  }

  render(report) {
    const s = report.summary;
    this.status.textContent =
      `${report.sessions_scanned} sessions scanned (${s.sessions} matched) · ${s.requests} requests (${s.failed_requests} failed, ${s.retried_requests} retried) · ${s.tool_calls} tool calls (${s.tool_failures} failed)`;

    const card = (label, value, sub = '') => el(
      'div',
      { style: 'padding:10px 12px;border:1px solid var(--border, #333);border-radius:8px;min-width:140px;flex:1;' },
      el('div', { style: 'font-size:11px;opacity:0.7;text-transform:uppercase;letter-spacing:0.04em;' }, label),
      el('div', { style: 'font-size:18px;font-weight:600;margin-top:3px;font-family:var(--font-mono, monospace);' }, value),
      sub ? el('div', { style: 'font-size:11px;opacity:0.7;margin-top:2px;' }, sub) : null,
    );

    const kpis = el(
      'div',
      { style: 'display:flex;flex-wrap:wrap;gap:8px;margin-bottom:14px;' },
      card('Total Spend', `$${s.cost_usd.toFixed(4)}`, `cache saved ~$${s.cache_saved_usd.toFixed(4)}`),
      card('Tokens', fmtCount(s.total_tokens), `${fmtCount(s.prompt_tokens)} in · ${fmtCount(s.completion_tokens)} out`),
      card('Cache Hit Rate', `${s.cache_hit_pct.toFixed(1)}%`, `${fmtCount(s.cached_tokens)} cached · ${fmtCount(s.cache_write_tokens)} write`),
      card('TTFT p50 / p95', `${fmtMs(s.ttft_p50_ms)} / ${fmtMs(s.ttft_p95_ms)}`, `answer p50 ${fmtMs(s.answer_ttft_p50_ms)}`),
      card('Speed enc / dec', `${fmtRate(s.avg_encode_tok_s)} / ${fmtRate(s.avg_decode_tok_s)}`, 'tok/s'),
    );

    if (!report.buckets?.length) {
      this.body.replaceChildren(kpis, el('p', { style: 'opacity:0.7;' }, 'No matching requests in this range.'));
      return;
    }

    const th = (text, right = true) => el('th', {
      style: `padding:6px 8px;border-bottom:1px solid var(--border, #444);text-align:${right ? 'right' : 'left'};font-size:11px;opacity:0.75;white-space:nowrap;`,
    }, text);
    const td = (text, right = true) => el('td', {
      style: `padding:6px 8px;border-bottom:1px solid var(--border, #2a2a2a);text-align:${right ? 'right' : 'left'};font-family:${right ? 'var(--font-mono, monospace)' : 'inherit'};white-space:nowrap;`,
    }, text);

    const head = el('tr', {},
      th(report.group_by, false),
      th('reqs'),
      th('tokens'),
      th('tok%'),
      th('cache%'),
      th('cost'),
      th('cost%'),
      th('ttft p50'),
      th('dec t/s'),
      th('tools'),
    );
    const rows = report.buckets.map((b) => el('tr', {},
      td(b.key, false),
      td(String(b.requests)),
      td(fmtCount(b.total_tokens)),
      td(`${b.token_share_pct.toFixed(1)}%`),
      td(`${b.cache_hit_pct.toFixed(1)}%`),
      td(`$${b.cost_usd.toFixed(4)}`),
      td(`${b.cost_share_pct.toFixed(1)}%`),
      td(fmtMs(b.ttft_p50_ms)),
      td(fmtRate(b.avg_decode_tok_s)),
      td(`${b.tool_calls}${b.tool_failures ? ` (${b.tool_failures}!)` : ''}`),
    ));

    const table = el(
      'table',
      { style: 'width:100%;border-collapse:collapse;font-size:12.5px;' },
      el('thead', {}, head),
      el('tbody', {}, ...rows),
    );
    this.body.replaceChildren(kpis, table);
  }
}
