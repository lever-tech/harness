import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once, setMaxListeners } from 'node:events';
import { watch } from 'node:fs';
import * as fs from 'node:fs/promises';
import http from 'node:http';
import { homedir, tmpdir } from 'node:os';
import { basename, join, resolve } from 'node:path';

// Runs a local fake provider, a scratch daemon and an isolated browser.
const [binary, chromium] = process.argv.slice(2);
if (!binary || !chromium || process.argv.length !== 4) {
  console.error('usage: node docs/kit/web/smoke.mjs PATH-TO-LH PATH-TO-CHROMIUM');
  process.exit(2);
}

const online = 'document.querySelector("#app").dataset.connection === "online"';
const enable = id => `!document.querySelector("#${id}").disabled && !document.querySelector("#${id}").hidden`;
const contains = (id,text) => `document.querySelector("#${id}").textContent.includes(${JSON.stringify(text)})`;
const fill = (page, id, value) => page.js(`(() => {
  const field = document.querySelector(${JSON.stringify('#'+id)});
  field.value = ${JSON.stringify(value)};
  field.dispatchEvent(new Event('input', {bubbles:true}));
})()`);
const roster = '#roster .row';
const active = `document.querySelector(${JSON.stringify(roster + '[aria-current=true]')})`;
const allow = '#approval-allow';
const view = pane => `document.getElementById('app').dataset.view === ${JSON.stringify(pane)}`;
const visible = id => `document.getElementById(${JSON.stringify(id)}).checkVisibility()`;
const paletteOpen = `!document.getElementById('palette').hidden`;
const newSessionCurrent = `document.getElementById('new-session-open').getAttribute('aria-current') === 'true'`;
// The one control of the composer's action slot that shows.
// A finished turn's reply is copied from the telemetry line that closes it.
const copyReply = '#blocks > .block[data-kind="footer"] .tele [data-act="copy"]';
const slot = `[...document.querySelectorAll('#dock .slot > button')].filter(button => button.checkVisibility())`;
// The tab is the session it shows, its word when that session wants a person,
// and the page's name after: a strip of tabs is then a list of what needs one.
const titleNames = `(() => {
  const row = document.querySelector(${JSON.stringify(roster + '[aria-current=true]')});
  if (row === null) return document.title === 'lever harness';
  const word = {asking:'asks', failed:'failed', unseen:'new'}[row.dataset.state] ?? '';
  return document.title.replace(/^\\(\\d+\\) /, '') ===
    row.querySelector('.title').textContent + (word === '' ? '' : ' · ' + word) + ' · lever harness';
})()`;

// A new session is a blank composer: nothing is made until its first send.
async function createSession(page) {
  await page.click('#new-session-open');
  await page.wait(`${view('conversation')} && ${newSessionCurrent} && ${visible('draft')} && !${active}`);
}

async function checkViewport(page) {
  assert.equal(await page.js('document.documentElement.scrollWidth'), await page.js('innerWidth'));
  assert.equal(await page.js('document.documentElement.scrollHeight'), await page.js('innerHeight'));
}

async function checkComposer(page) {
  assert.equal(await page.js(`(() => {
    const transcript = document.getElementById('transcript');
    const dock = document.getElementById('dock');
    const frame = dock.getBoundingClientRect();
    const input = document.getElementById('draft');
    const draft = input.getBoundingClientRect();
    const shown = ${slot};
    const send = shown.length === 1 ? shown[0].getBoundingClientRect() : null;
    // The composer is one size on every frame: the plane's own target is what
    // its one action takes, and the phone never raises it for a thumb.
    const target = 34;
    return !transcript.contains(input) && dock.contains(input) && send !== null &&
      draft.height >= 20 && send.height === target && send.width === target &&
      draft.top >= frame.top && Math.max(draft.bottom, send.bottom) <= Math.min(frame.bottom, innerHeight);
  })()`), true, 'the composer is visible in the dock below the transcript, its one action a full target on both frames');

  // An empty draft asks for what it holds, and an ask being answered says what
  // it wants instead: the field is never a blank box with no word in it.
  const placeholder = await page.js(`(() => {
    const field = document.getElementById('draft');
    const asking = !document.getElementById('approval').hidden;
    return {said: field.placeholder, wanted: asking ? 'note' : 'Reply'};
  })()`);
  assert.equal(placeholder.said, placeholder.wanted,
    'an empty draft says what it holds: "Reply", or what an ask wants while one is being answered');

  // The count is the whole readout: the bar that used to ride the plane's top
  // edge is gone, and what a person reads is the number itself.
  assert.equal(await page.js(`(() => {
    const context = document.getElementById('context');
    return document.getElementById('context-bar') === null &&
      document.getElementById('context-fill') === null &&
      /^\\d[\\d.]*k?(\\/\\d[\\d.]*[kM])?$/.test(context.textContent);
  })()`), true, 'the context readout is its count alone, with no bar on the plane');

  // The row separates by its own air: a painted `·` between two short words is a
  // third thing to read. And what the connection is doing is the pane's head's,
  // never the composer's.
  assert.equal(await page.js(`(() => {
    const bar = document.getElementById('toolbar');
    return !bar.textContent.includes('·') &&
      document.getElementById('chip-sep') === null && document.getElementById('context-sep') === null &&
      !document.getElementById('dock').contains(document.getElementById('connection')) &&
      !document.getElementById('dock').contains(document.getElementById('transport')) &&
      document.getElementById('chat-head').contains(document.getElementById('connection'));
  })()`), true, 'the composer separates by air, and a reconnect is said in the pane\'s head, not in the composer');

  // The history before the page is the scroll position's: a sentinel above the
  // first block, and no control that asks for it. This conversation begins at
  // its first prompt, so there is nothing above it and the sentinel is away.
  assert.equal(await page.js(`(() => {
    const sentinel = document.getElementById('earlier-sentinel');
    return document.getElementById('older') === null &&
      sentinel.hidden && !sentinel.checkVisibility() &&
      sentinel.parentElement === document.querySelector('#transcript .column') &&
      sentinel.nextElementSibling === document.getElementById('window-head');
  })()`), true, 'earlier history is reached by the top of the column, and no control asks for it');
}

// The dock holds the draft and what is running while a person reads back, and
// typing into it neither follows the tail nor loses the reading position.
async function checkPinned(page) {
  const pinned = await page.js(`(async () => {
    const transcript = document.getElementById('transcript');
    transcript.scrollTop = 0;
    transcript.dispatchEvent(new Event('scroll'));
    await new Promise(settle => requestAnimationFrame(() => requestAnimationFrame(settle)));
    const dock = document.getElementById('dock').getBoundingClientRect();
    const frame = transcript.getBoundingClientRect();
    const shown = id => {
      const box = document.getElementById(id).getBoundingClientRect();
      return document.getElementById(id).checkVisibility() && box.top >= 0 && box.bottom <= innerHeight;
    };
    return {
      away: transcript.scrollTop + transcript.clientHeight < transcript.scrollHeight,
      outside: !transcript.contains(document.getElementById('dock')) &&
        !transcript.contains(document.getElementById('draft')) &&
        dock.top < frame.bottom && Math.abs(dock.bottom - frame.bottom) <= 1,
      draft: shown('draft'), stop: shown('stop'), send: shown('send'),
      phase: shown('phase'), latest: shown('latest'),
      // The way back sits over the composer it returns to: centred on the
      // plane, standing on the dock's top edge, and inside the pane.
      centred: (() => {
        const back = document.getElementById('latest').getBoundingClientRect();
        const shell = document.getElementById('composer-shell').getBoundingClientRect();
        const dock = document.getElementById('dock').getBoundingClientRect();
        const pane = document.getElementById('conversation-pane').getBoundingClientRect();
        return Math.abs((back.left + back.right) / 2 - (shell.left + shell.right) / 2) <= 1 &&
          back.bottom <= dock.top + 1 && back.bottom >= dock.top - 24 &&
          back.left >= pane.left && back.right <= pane.right;
      })(),
    };
  })()`);

  assert.equal(pinned.away, true, 'the reading position is away from the tail');
  assert.equal(pinned.outside, true, "the dock stands outside the transcript, over the pane's bottom edge");
  assert.equal(pinned.draft, true, 'the draft stays in reach away from the tail');
  assert.equal(pinned.stop, true, 'Stop, the one action of a running turn, stays in reach away from the tail');
  assert.equal(pinned.send, false, 'and Send shares its place, so it is not drawn beside it');
  assert.equal(pinned.phase, true, 'the phase stays in reach away from the tail');
  assert.equal(pinned.latest, true, 'the way back to the latest is above the dock');
  assert.equal(pinned.centred, true, 'and it is centred over the composer, on the dock\'s top edge');

  const before = await page.js('document.getElementById("transcript").scrollTop');
  await page.click('#draft');
  assert.equal(await page.js('document.activeElement === document.getElementById("draft")'), true, 'a tap puts the caret in the native draft');
  await page.type('typed while reading back');
  const after = await page.js(`(() => {
    const transcript = document.getElementById('transcript');
    return {
      top: transcript.scrollTop,
      draft: document.getElementById('draft').value,
      latest: !document.getElementById('latest').hidden,
    };
  })()`);

  assert.equal(after.top, before, 'typing keeps the reading position');
  assert.equal(after.draft.endsWith('typed while reading back'), true, 'the fake keyboard reaches the native draft');
  assert.equal(after.latest, true, 'typing does not take the page to the tail');
  assert.deepEqual(await page.js(`${slot}.map(button => button.id)`), ['send'],
    'once a running turn has a draft, its one action is to send it, to wait behind the turn');
  await fill(page, 'draft', '');
}

// The dock stands over the pane's bottom edge rather than under the transcript,
// so the transcript keeps the pane's whole height and its scrollbar runs from the
// first row to the last. What the column leaves under its last words is the
// height the dock publishes, which is the height the dock has.
async function checkDock(page) {
  const dock = await page.js(`(() => {
    const pane = document.getElementById('conversation-pane');
    const transcript = document.getElementById('transcript');
    const box = document.getElementById('dock');
    const frame = box.getBoundingClientRect();
    const edge = transcript.getBoundingClientRect();
    return {
      whole: transcript.clientHeight === pane.clientHeight,
      over: frame.top < edge.bottom && Math.abs(frame.bottom - edge.bottom) <= 1,
      published: pane.style.getPropertyValue('--dock-h'),
      measured: box.offsetHeight,
      page: document.documentElement.scrollHeight === innerHeight,
    };
  })()`);

  assert.equal(dock.whole, true, "the transcript spans the pane's whole height, so its scrollbar runs edge to edge");
  assert.equal(dock.over, true, "and the dock stands over the pane's bottom edge, not under the transcript");
  assert.equal(dock.published, `${dock.measured}px`, 'the dock publishes the height it has, for the column to end above');
  assert.equal(dock.page, true, 'and the page itself does not scroll');

  const tail = await page.js(`(async () => {
    const transcript = document.getElementById('transcript');
    transcript.scrollTop = transcript.scrollHeight;
    transcript.dispatchEvent(new Event('scroll'));
    await new Promise(settle => requestAnimationFrame(() => requestAnimationFrame(settle)));
    const blocks = document.querySelectorAll('#blocks .block');
    if (blocks.length === 0) return {read: false, clean: false};
    const last = blocks[blocks.length - 1].getBoundingClientRect();
    const dock = document.getElementById('dock').getBoundingClientRect();
    return {read: true, clean: last.bottom <= dock.top - 8 && last.bottom >= dock.top - 64};
  })()`);

  assert.equal(tail.read, true, 'the conversation holds something to read at its end');
  assert.equal(tail.clean, true, 'scrolled to the bottom, the last of the turn ends clear of the dock');

  // Nothing of the column is read below or beside the composer: the strip the
  // dock stands in paints the ground itself, out to edges further than the
  // column can draw, so what scrolls under it is under it — below the plane,
  // beside it, and in the air between the plane and the pane's own edge.
  const bleed = await page.js(`(() => {
    const dock = document.getElementById('dock');
    const pane = document.getElementById('conversation-pane');
    const strip = dock.getBoundingClientRect();
    const plane = document.getElementById('composer-shell').getBoundingClientRect();
    const edge = pane.getBoundingClientRect();
    const drawn = [...document.querySelectorAll('#transcript .block, #transcript .code-block, #transcript .md pre')]
      .filter(node => node.getClientRects().length > 0)
      .map(node => node.getBoundingClientRect());
    return {
      paint: getComputedStyle(dock).backgroundColor,
      ground: getComputedStyle(document.body).backgroundColor,
      covers: drawn.every(box => box.left >= strip.left - 1 && box.right <= strip.right + 1),
      air: [Math.round(plane.left - strip.left), Math.round(strip.right - plane.right),
        Math.round(plane.top - strip.top), Math.round(strip.bottom - plane.bottom)],
      below: Math.round(edge.bottom - strip.bottom),
    };
  })()`);

  assert.equal(bleed.paint, bleed.ground, 'the dock paints the ground it stands on, not only the plane inside it');
  assert.equal(/^rgb\(/.test(bleed.paint), true, 'and paints it whole: no word of the transcript is read through the strip');
  assert.equal(bleed.covers, true, 'and the strip reaches past everything the column draws, so nothing is seen beside the composer');
  assert.deepEqual(bleed.air, [16, 16, 8, 10], 'the plane stands in the strip\'s own air: 8px over it and 10px under');
  assert.equal(bleed.below, 0, 'and the strip ends on the pane\'s own bottom edge');
}

// The roster scrolls with no scrollbar of its own: a thumb would stand in the
// strip the pane's edge is pulled by.
async function checkRosterScroll(page) {
  assert.deepEqual(await page.js(`(() => {
    const css = getComputedStyle(document.getElementById('roster'));
    return {bar: css.scrollbarWidth, scrolls: css.overflowY};
  })()`), {bar: 'none', scrolls: 'auto'},
  'the roster scrolls with no scrollbar, so nothing sits in the strip the edge is pulled by');
}

// The ground is opaque until a host asks for a clear one: the theme is strict by
// default, and the opt-in is the only place the page is see-through.
async function checkGround(page) {
  const plain = await page.js(`(() => {
    const bubble = document.querySelector('.bubble');
    return {
      pane: getComputedStyle(document.body).backgroundColor,
      ground: getComputedStyle(document.documentElement).getPropertyValue('--lv-ground').trim(),
      surface: bubble === null ? null : getComputedStyle(bubble).backgroundColor,
    };
  })()`);

  assert.equal(/^rgb\(/.test(plain.pane), true, 'the ground the page paints is one opaque colour');
  assert.notEqual(plain.ground, 'transparent', 'and the token under it is a ground, not a hole');
  assert.equal(/^rgb\(/.test(plain.surface), true, 'a bubble standing on it is opaque too');

  const clear = await page.js(`(() => {
    const root = document.documentElement;
    root.dataset.ground = 'clear';
    const now = {
      ground: getComputedStyle(root).getPropertyValue('--lv-ground').trim(),
      pane: getComputedStyle(document.body).backgroundColor,
      surface: getComputedStyle(document.querySelector('.bubble')).backgroundColor,
      rule: getComputedStyle(root).getPropertyValue('--lv-rule-hi').trim(),
      hairline: getComputedStyle(document.querySelector('#blocks .md td')).borderBottomColor,
    };
    delete root.dataset.ground;
    return {...now, restored: getComputedStyle(document.body).backgroundColor};
  })()`);

  assert.equal(clear.ground, 'transparent', 'a desktop host that asks for a clear ground gets one');
  assert.equal(clear.pane, 'rgba(0, 0, 0, 0)', 'the pane goes with it');
  const alpha = Number((/[,\/]\s*([\d.]+)\s*\)$/.exec(clear.surface) ?? [])[1]);
  assert.ok(Math.abs(alpha - 0.88) < 0.005,
    `a surface keeps 88% of itself over the host: ${clear.surface}`);
  assert.equal(/^rgb\(/.test(clear.hairline), true, 'and a hairline stays whole: a rule is a line, never a wash');
  assert.equal(/color-mix/.test(clear.rule), false, 'the rule tokens are not mixed');
  assert.equal(clear.restored, plain.pane, 'and the ground comes back whole');
}

async function checkMarkdown(page) {
  assert.equal(await page.js(`(() => {
    const prose = document.querySelector('.md');
    const safe = prose.querySelector('a');
    return prose.querySelector('h2')?.textContent === 'Fixture structure' &&
      prose.querySelector('strong')?.textContent === 'bold' &&
      prose.querySelector('em')?.textContent === 'emphasis' &&
      prose.querySelector('blockquote ul > li ul > li')?.textContent === 'Nested' &&
      prose.querySelector('ol')?.start === 7 &&
      prose.querySelector('pre > code')?.textContent === 'const fixture = true;\\n' &&
      prose.querySelector('thead tr th')?.textContent === 'Key' &&
      prose.querySelector('tr td')?.textContent === 'First' &&
      prose.querySelector('td:last-child')?.dataset.align === 'right' &&
      safe?.href === 'https://example.invalid/ref' && safe?.rel.includes('noreferrer') &&
      prose.querySelectorAll('a').length === 1 &&
      !prose.querySelector('img, [data-raw-fixture]') &&
      prose.textContent.includes('Image description') &&
      prose.textContent.includes('<div data-raw-fixture>Literal</div>');
  })()`), true, 'Markdown uses native structure and never executes or loads transcript markup');
}

// The composer is a plane: the ground painted rather than left out, a 1px line
// and the brand's inner corner — and one fill at rest and under the caret alike,
// because what focus steps is the edge alone. What stands in its corner takes a
// corner that leaves the two arcs concentric.
async function checkShell(page) {
  const read = () => page.js(`(() => {
    const style = getComputedStyle(document.querySelector('.shell'));
    return {
      ground: getComputedStyle(document.body).backgroundColor,
      background: style.backgroundColor,
      border: style.borderTopColor,
      sides: [style.borderTopWidth, style.borderRightWidth, style.borderBottomWidth, style.borderLeftWidth],
      line: style.borderTopStyle,
      radius: style.borderTopLeftRadius,
    };
  })()`);

  // A session that was just made leaves the caret in its prompt, and a plane
  // holding the caret is the raised one: the plane at rest is the one nothing
  // of this page holds.
  await page.js(`document.activeElement.blur()`);

  const rest = await read();

  assert.deepEqual(rest.sides, ['1px', '1px', '1px', '1px'], 'the composer stands on a 1px edge, on all four sides');
  assert.equal(rest.line, 'solid', 'the edge is a line, not a shadow');
  assert.ok(parseFloat(rest.radius) > 0, "the edge takes the brand's inner corner");
  assert.equal(rest.background, rest.ground, 'the composer paints the ground it stands on');
  assert.equal(/^rgb\(/.test(rest.background), true,
    'and paints it whole: no word of the transcript is ever read through the composer');

  await page.click('#draft');
  const held = await read();

  await page.js(`document.getElementById('transcript').focus({preventScroll:true})`);

  assert.equal(held.background, rest.background, 'the plane paints one fill at rest and under the caret');
  assert.notEqual(held.border, rest.border, 'and focus steps the edge alone');
  assert.equal(await page.js(`getComputedStyle(document.getElementById('draft')).outlineStyle`), 'none',
    'and the field inside it draws no frame of its own');

  // The corners are concentric: a control standing in the plane's corner takes
  // the plane's own corner less the air between the two, so the arcs share a
  // centre and the inner one never crosses the outer.
  const corners = await page.js(`(() => {
    const plane = document.getElementById('composer-shell');
    const control = document.getElementById('attach-btn');
    const box = plane.getBoundingClientRect();
    const held = control.getBoundingClientRect();
    const style = getComputedStyle(plane);
    return {
      outer: Number.parseFloat(style.borderTopLeftRadius),
      inner: Number.parseFloat(getComputedStyle(control).borderTopLeftRadius),
      air: [Math.round(held.left - box.left), Math.round(box.bottom - held.bottom)],
    };
  })()`);

  assert.deepEqual(corners.air, [8, 8], 'a control in the plane\'s corner stands 8px in from it, on both edges');
  assert.equal(corners.inner, corners.outer - corners.air[0],
    `its corner is the plane's own less that air: ${corners.outer} - ${corners.air[0]} = ${corners.inner}`);
}

// The composer is one box on every frame: a phone draws the plane, its field,
// its row and its one action exactly as a desk does, and the dock keeps the same
// air round it. Writing a prompt on a phone is the same box as writing one on a
// desk — the frame changes what is round the plane, never the plane itself.
async function checkComposerFrame(page) {
  const measure = () => page.js(`(() => {
    const plane = document.getElementById('composer-shell');
    const style = getComputedStyle(plane);
    const field = document.getElementById('draft');
    const row = document.getElementById('toolbar');
    const action = ${slot}[0];
    const box = plane.getBoundingClientRect();
    const dock = document.getElementById('dock').getBoundingClientRect();
    const held = action.getBoundingClientRect();
    return {
      height: Math.round(box.height),
      corner: style.borderTopLeftRadius,
      edge: style.borderTopWidth,
      pad: getComputedStyle(row).padding,
      field: [Math.round(field.getBoundingClientRect().height), getComputedStyle(field).fontSize,
        getComputedStyle(field).minHeight],
      row: Math.round(row.getBoundingClientRect().height),
      action: [Math.round(held.width), Math.round(held.height), getComputedStyle(action).borderTopLeftRadius],
      air: [Math.round(box.top - dock.top), Math.round(dock.bottom - box.bottom)],
    };
  })()`);

  const room = await page.js('({width: innerWidth, height: innerHeight})');
  const desk = await measure();

  await page.resize(393, 852);
  const phone = await measure();
  await page.resize(room.width, room.height);

  assert.deepEqual(phone, desk,
    'a phone draws the composer as a desk does: one plane, field, row, air and one action, in the same corners');
  assert.deepEqual(desk.action, [34, 34, '4px'], 'and its one action is the plane\'s own target, in the corner it leaves');
}

// The frame the person chose: compact is one ground edge to edge, and bento
// stands the same two panes in that ground, each on its own edge, with the air
// the token declares -- and never on the phone, where the sheet stops at 721px.
async function checkBento(page) {
  const frame = () => page.js(`(() => {
    const root = document.documentElement;
    const app = document.getElementById('app');
    const sidebar = document.getElementById('sidebar');
    const pane = document.getElementById('conversation-pane');
    const box = node => { const b = node.getBoundingClientRect(); return {x: Math.round(b.left), y: Math.round(b.top), w: Math.round(b.width), h: Math.round(b.height), right: Math.round(b.right)}; };
    return {
      layout: root.dataset.layout ?? 'compact',
      gap: getComputedStyle(app).gap,
      padding: getComputedStyle(app).paddingTop,
      edge: getComputedStyle(sidebar).borderTopWidth,
      corner: getComputedStyle(sidebar).borderTopLeftRadius,
      seam: getComputedStyle(sidebar, '::after').content,
      side: box(sidebar),
      pane: box(pane),
      view: innerHeight,
    };
  })()`);

  const compact = await frame();

  assert.equal(compact.layout, 'compact', 'a window with no frame chosen is compact');
  assert.deepEqual([compact.gap, compact.padding, compact.edge, compact.seam], ['normal', '0px', '0px', '""'],
    'compact is one ground: no gap, no margin, no edge on a pane, and the seam line is the resize affordance');
  assert.equal(compact.pane.x, compact.side.right, 'and the panes meet at that line');

  const bento = await page.js(`(() => {
    document.documentElement.dataset.layout = 'bento';
    const app = document.getElementById('app');
    const sidebar = document.getElementById('sidebar');
    const pane = document.getElementById('conversation-pane');
    const box = node => { const b = node.getBoundingClientRect(); return {x: Math.round(b.left), y: Math.round(b.top), w: Math.round(b.width), h: Math.round(b.height), right: Math.round(b.right)}; };
    const now = {
      gap: getComputedStyle(app).gap,
      padding: getComputedStyle(app).paddingTop,
      edge: getComputedStyle(sidebar).borderTopWidth,
      corner: getComputedStyle(sidebar).borderTopLeftRadius,
      seam: getComputedStyle(sidebar, '::after').content,
      side: box(sidebar),
      pane: box(pane),
      view: innerHeight,
    };
    delete document.documentElement.dataset.layout;
    return now;
  })()`);

  const gap = Number.parseFloat(bento.gap);

  assert.ok(gap > 0, `bento keeps the frame's air between the panes: ${bento.gap}`);
  assert.deepEqual([bento.padding, bento.edge, bento.corner, bento.seam], [bento.gap, '1px', '12px', 'none'],
    'each pane takes the frame margin as padding, its own 1px edge and the brand inner corner, and the seam line is gone');
  assert.deepEqual([bento.pane.y, bento.side.y], [gap, gap], 'both panes stand the same air down from the top edge');
  assert.equal(bento.pane.x, bento.side.right + gap, 'and the gap between them is the token, not an accident of the grid');
  assert.deepEqual([bento.side.h, bento.pane.h], [bento.view - 2 * gap, bento.view - 2 * gap],
    'the panes fill the frame the padding leaves: neither needs a height of its own');
  assert.equal(await frame().then(now => now.layout), 'compact', 'and the frame it had comes back when the choice does');
  assert.equal(await page.js(`matchMedia('(max-width: 720px)').matches`), false,
    'this check is the desktop frame; the phone has one column and nothing to divide');

  // The split lives where the frame says it does: straddling the seam while the
  // panes are one ground, and in the gutter between them while they are bento cells
  // — never on either pane's border, and with a bar to aim at only where there
  // is a gutter to draw it in.
  const split = await page.js(`(() => {
    const strip = document.getElementById('rail-strip');
    const read = () => {
      const box = strip.getBoundingClientRect();
      const side = document.getElementById('sidebar').getBoundingClientRect();
      const pane = document.getElementById('conversation-pane').getBoundingClientRect();
      const bar = getComputedStyle(strip, '::before');
      return {
        left: Math.round(box.left), right: Math.round(box.right),
        gutter: [Math.round(side.right), Math.round(pane.left)],
        cursor: getComputedStyle(strip).cursor,
        bar: bar.content, opacity: bar.opacity,
      };
    };
    const compact = read();
    document.documentElement.dataset.layout = 'bento';
    const bento = read();
    delete document.documentElement.dataset.layout;
    return {compact, bento};
  })()`);

  assert.equal(split.compact.left < split.compact.gutter[0] && split.compact.right > split.compact.gutter[0], true,
    'the compact frame pulls the edge the panes meet on');
  assert.deepEqual([split.compact.cursor, split.compact.bar], ['col-resize', 'none'],
    'and says so with the split cursor, drawing no bar where the pane\'s own line is the affordance');
  assert.deepEqual([split.bento.left, split.bento.right], split.bento.gutter,
    'bento puts the hit area in the gutter between the two borders, not on either one');
  assert.deepEqual([split.bento.cursor, split.bento.bar, split.bento.opacity], ['col-resize', '""', '0'],
    'and draws one bar down the middle of it, unseen until a pointer or the caret is on it');
}

// Folded, the pane's corner holds the two controls the sidebar's head held, the
// way back and a new session under it, and the new session is the one marked.
async function checkCorner(page) {
  const corner = () => page.js(`(() => {
    const box = document.querySelector('.corner');
    const layer = box.getBoundingClientRect();
    const back = document.getElementById('unfold').getBoundingClientRect();
    const fresh = document.getElementById('new-session-corner');
    const under = fresh.getBoundingClientRect();
    return {
      fold: document.getElementById('app').dataset.fold,
      drawn: box.checkVisibility(),
      fresh: fresh.checkVisibility(),
      under: box.checkVisibility() && under.top >= back.bottom - 1 && under.left >= layer.left - 1,
      mark: fresh.getAttribute('aria-current'),
      row: document.getElementById('new-session-open').getAttribute('aria-current'),
    };
  })()`);

  assert.deepEqual(await corner(), {fold:'open', drawn:false, fresh:false, under:false, mark:null, row:'true'},
    'the open pane draws no corner, and the new-session row carries the mark');

  // The fold's own place, read while it is on the page: how far down the head
  // its target stands and how far in from the edge the pane ends on.
  const held = await page.js(`(() => {
    const fold = document.getElementById('sidebar-fold').getBoundingClientRect();
    const head = document.getElementById('sidebar').getBoundingClientRect();
    const mark = document.querySelector('#sidebar > .head .mark').getBoundingClientRect();
    return {
      top: Math.round(fold.top - head.top),
      inset: Math.round(head.right - fold.right),
      size: [Math.round(fold.width), Math.round(fold.height)],
      logo: Math.round(mark.left - head.left),
    };
  })()`);

  assert.deepEqual([held.top, held.inset, held.size], [8, 8, [34, 34]],
    'the fold stands 8px of air from the pane\'s top and 8px from the edge it holds');

  await page.click('#sidebar-fold');
  await page.wait(`document.getElementById('app').dataset.fold === 'folded'`);
  assert.deepEqual(await corner(), {fold:'folded', drawn:true, fresh:true, under:true, mark:'true', row:'true'},
    'folded, the pane draws the way back with a new session under it, and the new session is the one marked');

  // The way back stands exactly where the fold stood: the same air down from
  // the top, the same inset from the edge it holds, the same target — so the
  // fold moves across the pane and nothing under it shifts. What it draws is
  // the mark itself, at twice the head's.
  const wayBack = await page.js(`(() => {
    const back = document.getElementById('unfold').getBoundingClientRect();
    const pane = document.getElementById('conversation-pane').getBoundingClientRect();
    const logo = document.querySelector('#unfold .logo').getBoundingClientRect();
    const mark = document.querySelector('#sidebar > .head .mark');
    return {
      top: Math.round(back.top - pane.top),
      inset: Math.round(back.left - pane.left),
      size: [Math.round(back.width), Math.round(back.height)],
      logo: [Math.round(logo.width), Math.round(logo.height)],
      at: Math.round(logo.left - pane.left),
      mark: mark === null ? null : getComputedStyle(mark).width,
    };
  })()`);

  assert.deepEqual([wayBack.top, wayBack.inset, wayBack.size], [held.top, held.inset, held.size],
    'the way back stands where the fold stood: same air from the top, same inset, same target');
  assert.deepEqual([wayBack.logo, wayBack.mark], [[32, 32], '32px'],
    'and it draws the logo the head draws, at the size the head draws it');
  assert.equal(wayBack.at, held.logo,
    'and in the same place: folding moves the logo across the pane and not a pixel along it');
  const mark = await page.js(`(() => {
    const fresh = getComputedStyle(document.getElementById('new-session-corner'));
    return {fill: fresh.backgroundColor, row: getComputedStyle(document.getElementById('new-session-open')).backgroundColor};
  })()`);
  assert.notEqual(mark.row, 'rgba(0, 0, 0, 0)', 'the marked row of the roster is filled');
  assert.equal(mark.fill, mark.row, 'and the marked corner takes the same fill: the mark is one fill wherever it is drawn');

  await page.click('#unfold');
  await page.wait(`document.getElementById('app').dataset.fold === 'open'`);
  assert.deepEqual(await corner(), {fold:'open', drawn:false, fresh:false, under:false, mark:null, row:'true'},
    'unfolded, the mark is the row\'s again and the corner is off the pane');
}

// The rail: the width the person drags, the width that is saved for it, the
// width a narrow window takes in, and the width a wider one draws again. The
// split is free — either side can take almost the whole of a wide window — and
// the drag is a thumb's, since the strip captures the pointer and only touch
// keeps that capture: an injected mouse move goes to whatever stands under it.
async function checkRail(page) {
  const edge = () => page.js(`(() => {
    const box = document.getElementById('rail-strip').getBoundingClientRect();
    return {x: Math.round(box.left + 1), y: Math.round(box.top + 40)};
  })()`);
  const rail = () => page.js(`(() => {
    const app = document.getElementById('app');
    const strip = document.getElementById('rail-strip');
    return {
      drawn: app.style.getPropertyValue('--rail'),
      shown: strip.checkVisibility(),
      column: strip.checkVisibility() ? Math.round(document.getElementById('sidebar').getBoundingClientRect().width) : null,
      now: strip.getAttribute('aria-valuenow'),
      max: Number(strip.getAttribute('aria-valuemax')),
      saved: localStorage.getItem('lh.rail.v1'),
      dragging: app.dataset.resizing ?? null,
      cursor: getComputedStyle(app).cursor,
    };
  })()`);

  assert.deepEqual(await rail(), {drawn:'264px', shown:true, column:264, now:'264', max:960, saved:null, dragging:null, cursor:'auto'},
    'the rail opens on the width the sheet declares, with nothing saved for it, and may grow to all but the floor the chat keeps');

  await page.emulate(true);

  // A drag: the strip takes the pointer, the width follows it, and the let-go
  // is the choice — the moves on the way there were only looking.
  const grab = await edge();
  await page.touch({type:'touchStart', x:grab.x, y:grab.y});
  await page.touch({type:'touchMove', x:grab.x + 80, y:grab.y});
  assert.deepEqual(await rail(), {drawn:'344px', shown:true, column:344, now:'344', max:960, saved:null, dragging:'true', cursor:'col-resize'},
    'the width follows the pointer, and the page is the drag until it is let go');
  await page.touch({type:'touchEnd'});
  assert.deepEqual(await rail(), {drawn:'344px', shown:true, column:344, now:'344', max:960, saved:'344', dragging:null, cursor:'auto'},
    'letting go saves the width it landed on');

  // Dragged past what the window holds, the rail stops at the ceiling the pane
  // leaves it, and saves the width the person asked for: a wider window draws
  // that width, so the choice outlives the window that could not show it.
  const far = await edge();
  await page.touch({type:'touchStart', x:far.x, y:far.y});
  await page.touch({type:'touchMove', x:far.x + 850, y:far.y});
  await page.touch({type:'touchEnd'});
  assert.deepEqual(await rail(), {drawn:'960px', shown:true, column:960, now:'960', max:960, saved:'1194', dragging:null, cursor:'auto'},
    'a drag past the ceiling stops at it, and the width it asked for is the width saved');

  // The two panes take one floor, and the separator states it: at its ceiling
  // the rail leaves the chat exactly that much, and the bento frame's gutter
  // is the rail's own loss rather than the chat's.
  const floor = await page.js(`(() => {
    const strip = document.getElementById('rail-strip');
    const app = document.getElementById('app');
    const read = () => ({
      rail: Math.round(document.getElementById('sidebar').getBoundingClientRect().width),
      chat: Math.round(document.getElementById('conversation-pane').getBoundingClientRect().width),
    });
    const room = () => {
      const style = getComputedStyle(app);
      return Math.round(app.clientWidth
        - Number.parseFloat(style.paddingLeft) - Number.parseFloat(style.paddingRight));
    };
    const min = Number(strip.getAttribute('aria-valuemin'));
    const at = read();
    document.documentElement.dataset.layout = 'bento';
    const bento = {...read(), room: room()};
    const gutter = Math.round(Number.parseFloat(getComputedStyle(app).columnGap));
    delete document.documentElement.dataset.layout;
    return {at, bento, min, gutter, back: read()};
  })()`);

  assert.equal(floor.min, 240, 'both panes are held to one floor: the separator says what it is');
  assert.equal(floor.at.chat, floor.min, 'a rail at its ceiling leaves the chat exactly that floor');
  assert.ok(floor.gutter > 0, 'the bento frame keeps a gutter between the two panes');
  assert.equal(floor.bento.chat, floor.min, 'and the gutter comes out of the rail\'s width, never the chat\'s');
  assert.equal(floor.bento.rail + floor.gutter + floor.bento.chat, floor.bento.room,
    'the two panes and the gutter fill the frame exactly, with no width left over and none missing');
  assert.deepEqual(floor.back, floor.at, 'and the frame it had comes back when the choice does');

  // A narrow window draws as much of the chosen width as it leaves the pane,
  // and saves nothing: the wider choice stands under it, and a wider window
  // draws it again with no reload.
  await page.resize(730, 900);
  assert.deepEqual(await rail(), {drawn:'490px', shown:true, column:490, now:'490', max:490, saved:'1194', dragging:null, cursor:'auto'},
    'a narrow window takes the rail in, and the width saved is still the person\'s');
  await page.resize(1200, 900);
  assert.deepEqual(await rail(), {drawn:'960px', shown:true, column:960, now:'960', max:960, saved:'1194', dragging:null, cursor:'auto'},
    'widening the window draws the width the person chose again');

  // The arrows walk the edge a step, and the step is saved.
  await page.js(`document.getElementById('rail-strip').focus()`);
  await page.press('ArrowLeft', 0, 'ArrowLeft');
  assert.deepEqual(await rail(), {drawn:'944px', shown:true, column:944, now:'944', max:960, saved:'944', dragging:null, cursor:'auto'},
    'an arrow walks the edge a step, and the step is saved');

  const near = await edge();
  await page.touch({type:'touchStart', x:near.x, y:near.y});
  await page.touch({type:'touchMove', x:near.x + 8, y:near.y});
  await page.touch({type:'touchEnd'});
  assert.equal((await rail()).drawn, '952px', 'a drag moves the edge one more step');

  // A capture that goes without the pointer being lifted ends the drag at its
  // one exit: the page keeps neither the drag nor its cursor, and the width it
  // landed on is the width saved. The capture here is let go by the strip
  // itself, which is what any loss of it looks like from the page — a pointer
  // lifted outside the strip is the same thing with the pointer gone.
  await page.js(`(() => {
    globalThis.railPointer = null;
    document.getElementById('rail-strip')
      .addEventListener('pointerdown', event => { globalThis.railPointer = event.pointerId; }, {once:true, capture:true});
  })()`);
  const lost = await edge();
  await page.touch({type:'touchStart', x:lost.x, y:lost.y});
  await page.touch({type:'touchMove', x:lost.x - 40, y:lost.y});
  assert.equal((await rail()).dragging, 'true', 'the edge is held');
  await page.js(`document.getElementById('rail-strip').releasePointerCapture(globalThis.railPointer)`);
  assert.equal(await page.js(`document.getElementById('rail-strip').hasPointerCapture(globalThis.railPointer)`), false,
    'the strip has let the pointer go, with the drag still under way');
  // The browser raises the loss at the pointer's next move, which is the pane's
  // now: nothing after this one belongs to the strip.
  await page.touch({type:'touchMove', x:lost.x - 60, y:lost.y});
  await page.wait('document.getElementById("app").dataset.resizing === undefined');
  assert.deepEqual(await rail(), {drawn:'912px', shown:true, column:912, now:'912', max:960, saved:'912', dragging:null, cursor:'auto'},
    'a capture lost mid-drag ends the drag there, and the width it landed on is saved');
  await page.touch({type:'touchEnd'});
  assert.deepEqual(await rail(), {drawn:'912px', shown:true, column:912, now:'912', max:960, saved:'912', dragging:null, cursor:'auto'},
    'and the pointer that lifted after it moves nothing');

  // The fold takes the strip off the page under a drag: the drag is the
  // pointer's until it is lifted, and the width it landed on is saved then.
  const folded = await edge();
  await page.touch({type:'touchStart', x:folded.x, y:folded.y});
  await page.touch({type:'touchMove', x:folded.x + 40, y:folded.y});
  await page.press('b', 2, 'KeyB');
  await page.wait(`document.getElementById('app').dataset.fold === 'folded'`);
  await page.touch({type:'touchEnd'});
  await page.wait('document.getElementById("app").dataset.resizing === undefined');
  assert.deepEqual(await rail(), {drawn:'952px', shown:false, column:null, now:'952', max:960, saved:'952', dragging:null, cursor:'auto'},
    'the fold takes the edge off the page mid-drag, and lifting the pointer saves the width it landed on');
  await page.press('b', 2, 'KeyB');
  await page.wait(`document.getElementById('app').dataset.fold === 'open'`);
  assert.deepEqual(await rail(), {drawn:'952px', shown:true, column:952, now:'952', max:960, saved:'952', dragging:null, cursor:'auto'},
    'and the rail comes back at that width, with no drag under it');

  // The other end of the range is the same floor: pulled to the frame's edge,
  // the rail stops there and the chat takes everything it does not.
  const lowest = await edge();
  await page.touch({type:'touchStart', x:lowest.x, y:lowest.y});
  await page.touch({type:'touchMove', x:0, y:lowest.y});
  await page.touch({type:'touchEnd'});
  assert.deepEqual(await rail(), {drawn:'240px', shown:true, column:240, now:'240', max:960, saved:'240', dragging:null, cursor:'auto'},
    'a drag to the frame\'s own edge stops at the floor both panes share, and saves it');
  assert.equal(await page.js(`Math.round(document.getElementById('conversation-pane').getBoundingClientRect().width)`), 960,
    'and the chat takes everything the rail leaves, well above that floor');

  await page.emulate(false);

  // Two clicks on the edge: back to the width the page opens on, saved as such.
  const reset = await edge();
  for (const clickCount of [1, 2]) {
    await page.pointer('mousePressed', reset.x, reset.y, {button:'left', clickCount, buttons:1});
    await page.pointer('mouseReleased', reset.x, reset.y, {button:'left', clickCount});
  }
  assert.deepEqual(await rail(), {drawn:'264px', shown:true, column:264, now:'264', max:960, saved:'264', dragging:null, cursor:'auto'},
    'a double-click on the edge goes back to the width the page opens on, and saves it');
}

// The preferences stand at the sidebar's foot, a panel raised over the button
// that asked for them: the server's settings, then this device's own. One
// press takes a value and draws it at once; a server's is written there, a
// device's in this browser alone. The clear ground is a desktop host's, so a
// browser tab is never offered it. Escape puts the panel away and the caret
// back on its button.
async function checkPreferences(page) {
  const prefsOpen = `document.getElementById('prefs').matches(':popover-open')`;
  const rows = `[...document.querySelectorAll('#prefs .pref')].map(row => [row.dataset.key, row.dataset.where])`;
  const choice = (key, value) => `#prefs .pref[data-key="${key}"] [data-value="${value}"]`;

  // The foot is the pane's last row, and the panel grows up from it.
  await page.click('#prefs-open');
  await page.wait(`${prefsOpen} && document.activeElement?.getAttribute('role') === 'radio'`);
  const placed = await page.js(`(() => {
    const foot = document.getElementById('prefs-open').getBoundingClientRect();
    const pane = document.getElementById('sidebar').getBoundingClientRect();
    const panel = document.getElementById('prefs').getBoundingClientRect();
    return {
      foot: Math.round(pane.bottom - foot.bottom) <= 8,
      above: panel.bottom <= foot.top,
      inside: panel.top >= 0 && panel.left >= 0 && panel.right <= innerWidth,
      expanded: document.getElementById('prefs-open').getAttribute('aria-expanded'),
      caret: document.activeElement?.getAttribute('role'),
    };
  })()`);
  assert.deepEqual(placed, {foot: true, above: true, inside: true, expanded: 'true', caret: 'radio'},
    'the preferences stand at the foot of the sidebar and open above it, the caret on a value');

  assert.deepEqual(await page.js(rows), [
    ['title', 'server'], ['theme', 'server'], ['layout', 'server'],
    ['column', 'device'], ['send', 'device'], ['motion', 'device'], ['notify', 'device'],
  ], 'the server settings a browser can choose between, then the device own; no clear ground');

  // A server setting: drawn at once, and written where every device reads it.
  await page.click(choice('layout', 'bento'));
  await page.wait(`document.documentElement.dataset.layout === 'bento'`);
  // The device's copy is the server's answer, so it is written once that comes.
  await page.wait(`localStorage.getItem('lh.layout.v1') === 'bento'`);
  const kept = await page.js(`fetch('api/preferences', {headers: {accept: 'application/json'}}).then(r => r.json())`);
  assert.equal(kept.values.layout, 'bento', 'the frame is the server to keep');
  await page.click(choice('layout', 'compact'));
  await page.wait(`document.documentElement.dataset.layout === undefined && localStorage.getItem('lh.layout.v1') === null`);

  // Two presses before the first is answered: each write names the revision
  // the one before it left, so neither is refused as a conflict with the
  // other, and the page ends on the last one chosen.
  await page.js(`(() => {
    document.querySelector('${choice('theme', 'light')}').click();
    document.querySelector('${choice('theme', 'dark')}').click();
  })()`);
  await page.wait(`document.querySelector('${choice('theme', 'dark')}')?.getAttribute('aria-checked') === 'true'
    && document.documentElement.dataset.theme === 'dark'`);
  // The device's copy is written only from the server's answer, and only once
  // no later write waits: it standing at the last press is the server's word.
  await page.wait(`localStorage.getItem('lh.theme.v1') === 'dark'`);
  const both = await page.js(`fetch('api/preferences', {headers: {accept: 'application/json'}}).then(r => r.json())`);
  assert.equal(both.values.theme, 'dark', 'the server keeps the last of two presses');
  assert.equal(await page.js(`document.querySelector('${choice('theme', 'dark')}').getAttribute('aria-checked')`), 'true',
    'two presses in a row are both kept, the last one standing');
  assert.equal(await page.js(`document.getElementById('status').textContent.includes('not saved')`), false,
    'and neither of them is refused');
  await page.click(choice('theme', 'system'));
  await page.wait(`document.documentElement.dataset.theme === undefined`);

  // A device setting: drawn at once, kept here, and never sent to the server.
  await page.click(choice('column', 'wide'));
  await page.wait(`document.documentElement.dataset.column === 'wide'`);
  assert.equal(await page.js(`JSON.parse(localStorage.getItem('lh.device.v1')).column`), 'wide');
  assert.equal(await page.js(`getComputedStyle(document.documentElement).getPropertyValue('--lv-measure').trim()`), '960px',
    'the wide column moves the one ruler the column is read from');
  const after = await page.js(`fetch('api/preferences', {headers: {accept: 'application/json'}}).then(r => r.json())`);
  assert.equal('column' in after.values, false, 'the server never hears of a device setting');
  await page.click(choice('column', 'normal'));
  await page.wait(`document.documentElement.dataset.column === undefined && localStorage.getItem('lh.device.v1') === null`);

  // Escape puts it away, and the caret goes back to the button.
  await page.press('Escape', 0, 'Escape');
  await page.wait(`!(${prefsOpen})`);
  assert.equal(await page.js(`document.activeElement.id`), 'prefs-open', 'the caret goes back where it came from');

  // The keyboard way, from anywhere: the palette row and ctrl+comma.
  await page.press(',', 2, 'Comma');
  await page.wait(prefsOpen);
  await page.press(',', 2, 'Comma');
  await page.wait(`!(${prefsOpen})`);
}

async function exercise({direct, viaProxy, drop, finish, finishCall, requests, owner}) {
  const desktop = await direct();
  await desktop.wait(online);
  assert.equal(await desktop.js(visible('connection')), false);
  assert.equal(await desktop.js(visible('empty')), true, 'a page with nothing open shows the mark');
  assert.equal(await desktop.js(`document.getElementById('app').dataset.empty`), 'true',
    'and the page says so, which is what the pane and the mark are drawn from');
  assert.equal(await desktop.js(visible('draft')), true, 'and the composer, where a new session starts');
  assert.equal(await desktop.js(newSessionCurrent), true, 'the new-session row is the one on screen');
  assert.deepEqual(await desktop.js(`(() => {
    const home = document.getElementById('sidebar-home');
    home.focus();
    return {inert: home.inert, focused: document.activeElement === home};
  })()`), {inert: true, focused: false},
  "the head is the pane's identity on a wide frame, not a control");
  await desktop.wait(`document.getElementById('chip-effort').textContent === 'high'`);
  assert.deepEqual(await desktop.js(`(() => {
    const chip = document.getElementById('settings-chip');
    return {shown: chip.checkVisibility(), profile: document.getElementById('chip-profile').textContent};
  })()`), {shown: true, profile: ''},
  'the blank composer runs at the effort its profile names, and the one profile is not a word on the chip');
  assert.equal(await desktop.js(`document.getElementById('context').textContent`), '0/64k',
    'and counts against the window its session will have');
  await createSession(desktop);
  assert.equal(await desktop.js(visible('sidebar')), true);
  await checkViewport(desktop);
  await checkRosterScroll(desktop);
  await checkShell(desktop);
  await checkBento(desktop);
  await checkCorner(desktop);
  await checkRail(desktop);
  await checkViewport(desktop);
  assert.equal(await desktop.js(`document.querySelectorAll(${JSON.stringify(roster)}).length`), 0);
  assert.equal(await desktop.js(`(() => {
    const head = document.getElementById('chat-head');
    const pane = document.getElementById('conversation-pane').getBoundingClientRect();
    const box = head.getBoundingClientRect();
    return head.checkVisibility() && document.getElementById('chat-commands').checkVisibility() &&
      document.getElementById('session-prev') === null && document.getElementById('session-next') === null &&
      box.right <= pane.right && box.right > pane.right - 24 && box.top >= pane.top;
  })()`), true, 'the pane\'s head holds the commands in its top-right corner, and no step pair is a control of the page');
  await fill(desktop, 'draft', 'A single handheld prompt');
  await desktop.wait(enable('send'));
  await desktop.click('#send');
  await desktop.wait(contains('blocks', 'First fixture chunk.'));
  // A session that has said something draws a block and keeps its pane: the
  // mark and a conversation are never both the page, and a pane that says it
  // is empty under a caret takes the caret with it.
  assert.deepEqual(await desktop.js(`(() => {
    const blocks = document.querySelectorAll('#blocks .block').length;
    return {
      empty: document.getElementById('app').dataset.empty,
      drawn: blocks > 0,
      pane: document.getElementById('transcript').checkVisibility(),
    };
  })()`), {empty: 'false', drawn: true, pane: true},
  'a session that has said something is no mark, and its pane is the page');
  await checkComposer(desktop);
  await checkComposerFrame(desktop);
  await checkMarkdown(desktop);
  await checkDock(desktop);
  await checkGround(desktop);
  assert.equal(await desktop.js(`(() => {
    const reasoning = document.querySelector('.block[data-kind="thought"] details');
    return !reasoning.open && reasoning.querySelector('summary').textContent === 'thought · First reasoning line.' &&
      reasoning.querySelector('pre').textContent.includes('Second reasoning line.');
  })()`), true, 'reasoning has a stable one-line preview without losing its full text');
  await checkViewport(desktop);
  await checkPinned(desktop);

  let mobile = await viaProxy();
  await mobile.wait(online);
  await mobile.wait(`document.querySelector(${JSON.stringify(roster)})`);
  // A phone opens on a new session's composer, not on the list of sessions.
  assert.equal(await mobile.js(`${view('conversation')} && !${active} && ${visible('draft')}`), true,
    'a phone opening a bare address lands on the composer of a new session');
  assert.equal(await mobile.js(visible('sidebar')), false);
  await mobile.click('#back');
  await mobile.wait(`${view('roster')} && ${visible('sidebar')}`);
  assert.equal(await mobile.js(visible('sidebar')), true);
  assert.equal(await mobile.js(visible('rail-strip')), false,
    'the phone is one column, so there is no edge to pull and no strip on it');
  assert.equal(await mobile.js(visible('conversation-pane')), false);
  assert.equal(await mobile.js(visible('sidebar-commands')), true,
    'the sessions page offers the command palette where it is the page');
  await mobile.click('#sidebar-commands');
  await mobile.wait(paletteOpen);
  assert.equal(await mobile.js(`document.getElementById('palette-list').textContent.includes('preferences')`), true,
    'the palette the sessions page opens lists the preferences');
  await checkViewport(mobile);
  await mobile.click('#palette-close');
  await mobile.wait(`!(${paletteOpen}) && ${view('roster')} && ${visible('sidebar')}`);
  await mobile.click(roster);
  await mobile.wait(`${active} && document.activeElement.id === 'transcript'`);
  assert.equal(await mobile.js(titleNames), true,
    'the tab names the conversation under the harness, with its word when it wants a person');
  assert.equal(await mobile.js(visible('sidebar')), false);
  await checkViewport(mobile);
  const first = await mobile.js(active + '.dataset.session');
  await mobile.wait(contains('blocks', 'First fixture chunk.'));
  await checkPinned(mobile);

  // The head's mark and wordmark return to the conversation where the pane is
  // the page, at the place it was read, and take back the entry the `sessions`
  // button wrote rather than leaving a second one in front of it.
  await mobile.js(`(() => {
    const transcript = document.getElementById('transcript');
    transcript.scrollTop = 120;
    transcript.dispatchEvent(new Event('scroll'));
  })()`);
  await mobile.click('#back');
  await mobile.wait(`${view('roster')} && ${visible('sidebar')}`);
  await mobile.click('#sidebar-home');
  await mobile.wait(`${view('conversation')} && document.activeElement.id === 'transcript'`);
  // The place is put back by the draw that follows the switch.
  await mobile.js('new Promise(settle => requestAnimationFrame(() => requestAnimationFrame(settle)))');
  assert.equal(await mobile.js(active + '.dataset.session'), first,
    'a tap on the head returns to the session the list was left from');
  assert.equal(await mobile.js('document.getElementById("transcript").scrollTop'), 120,
    'at the place it was read');
  assert.deepEqual(await mobile.js(`(() => {
    const entry = history.state ?? {};
    return {hash: decodeURIComponent(location.hash.slice(1)), session: entry.session ?? null, view: entry.view ?? null};
  })()`), {hash: first, session: first, view: null},
  'and the entry the sessions button wrote is taken back, not written in front of it');

  await checkDock(mobile);
  assert.equal(requests(),1);
  await drop();
  await mobile.wait(online);
  await mobile.wait(contains('blocks', 'First fixture chunk.'));
  await desktop.close();
  await mobile.js(`(() => {
    const thought = document.querySelector('[data-block-id="thinking"]');
    const answer = document.querySelector('[data-block-id="saying"]');
    const details = thought.querySelector('details');
    details.open = true;
    details.querySelector('summary').focus({preventScroll:true});
    // Choose some of the answer's text, backwards, while it is still arriving.
    const nodes = [];
    const walk = document.createTreeWalker(answer, NodeFilter.SHOW_TEXT);
    for (let node = walk.nextNode(); node !== null; node = walk.nextNode()) nodes.push(node);
    const text = nodes.map(node => node.data).join('');
    const at = (offset, after) => {
      let left = offset;
      for (const node of nodes) {
        if (left < node.length || (left === node.length && !after)) return [node, left];
        left -= node.length;
      }
      return null;
    };
    const from = at(text.indexOf('Fixture structure'), true);
    const to = at(text.indexOf('emphasis') + 'emphasis'.length, false);
    document.getSelection().setBaseAndExtent(to[0], to[1], from[0], from[1]);
    globalThis.liveReply = { thought, answer, details, chosen: document.getSelection().toString() };
  })()`);
  finish();
  await mobile.wait(`document.querySelector('[data-block-id$=":thought"]') && ${contains('blocks', 'Second fixture chunk.')}`);
  assert.deepEqual(await mobile.js(`(() => {
    const { thought, answer, details } = globalThis.liveReply;
    return {
      thought: thought === document.querySelector('[data-block-id$=":thought"]'),
      answer: answer === document.querySelector('[data-block-id$=":text"]'),
      open: details.open,
      focus: document.activeElement === details.querySelector('summary') ? 'reasoning' : document.activeElement.tagName,
    };
  })()`), { thought: true, answer: true, open: true, focus: 'reasoning' },
  'recording keeps the answer node and the open, focused reasoning');
  assert.deepEqual(await mobile.js(`(() => {
    const selection = document.getSelection();
    const { answer, chosen } = globalThis.liveReply;
    return {
      same: selection.toString() === chosen && chosen.includes('Fixture structure'),
      inside: answer.contains(selection.anchorNode) && answer.contains(selection.focusNode),
      backward: Boolean(selection.anchorNode.compareDocumentPosition(selection.focusNode) &
        Node.DOCUMENT_POSITION_PRECEDING),
    };
  })()`), { same: true, inside: true, backward: true },
  'a choice of streamed text survives the reply that grows it, in its own direction');
  await mobile.close();

  mobile = await viaProxy();
  await mobile.wait(online);
  await mobile.wait(`document.querySelector(${JSON.stringify(roster)})`);
  await mobile.click('#back');
  await mobile.wait(`${view('roster')} && ${visible('sidebar')}`);
  await mobile.click(`${roster}[data-session=${JSON.stringify(first)}]`);
  await mobile.wait(contains('blocks', 'Second fixture chunk.'));
  assert.equal(await mobile.js(`document.querySelector('#blocks').textContent.split('A single handheld prompt').length`),2);
  assert.equal(requests(),1);

  await fill(mobile, 'draft', 'keep this draft on the first session');
  await mobile.js(`(() => {
    const transcript = document.getElementById('transcript');
    transcript.scrollTop = 80;
    transcript.dispatchEvent(new Event('scroll'));
    document.getElementById('draft').setSelectionRange(5, 10);
  })()`);
  assert.equal(await mobile.js('document.getElementById("transcript").scrollTop'), 80);
  await mobile.click('#back');
  assert.equal(await mobile.js(`document.activeElement === ${active}`), true);
  await createSession(mobile);
  await mobile.wait("document.activeElement.id === 'draft'");
  assert.equal(await mobile.js('document.getElementById("draft").value'), '');
  await fill(mobile, 'draft', 'Permission workflow');
  await mobile.wait(enable('send'));
  await mobile.click('#send');
  await mobile.wait(`document.querySelector('.block[data-kind="call"][data-active="true"]')`);
  assert.equal(await mobile.js(`(() => {
    const answer = [...document.querySelectorAll('.block[data-kind="answer"]')]
      .find(block => block.textContent.includes('Before the tool.'));
    const call = document.querySelector('.block[data-kind="call"][data-active="true"]');
    return answer && Boolean(answer.compareDocumentPosition(call) & Node.DOCUMENT_POSITION_FOLLOWING);
  })()`), true, 'streamed assistant text is a message and the tool appears after it');
  await mobile.wait(`document.getElementById('phase').dataset.active === 'true'`);
  assert.deepEqual(await mobile.js(`(() => {
    const call = document.querySelector('.block[data-kind="call"][data-active="true"]');
    const moving = [...document.querySelectorAll('[data-motion]')];
    const mark = moving.length === 1 ? moving[0] : null;
    const head = mark === null ? null : mark.querySelector(':scope > details > summary .head');
    return {
      one: moving.length,
      at: mark !== null && (mark === call || mark.contains(call)),
      motion: mark?.dataset.motion ?? null,
      animated: head !== null && getComputedStyle(head).animationName === 'shine',
      still: [...document.querySelectorAll('#sidebar *')].every(node => {
        const css = getComputedStyle(node);
        return css.animationName === 'none' && css.transitionDuration === '0s';
      }),
    };
  })()`), {one: 1, at: true, motion: 'sweep', animated: true, still: true},
  'the call in flight shines on its head, and nothing in the sidebar moves');

  // A person who asked for no motion gets the same row standing still: the
  // light that would cross it is gone, and its words keep the colour they
  // rest in rather than the transparent one a frozen light leaves.
  await mobile.media([{name:'prefers-reduced-motion', value:'reduce'}]);
  assert.deepEqual(await mobile.js(`(() => {
    const mark = document.querySelector('[data-motion]');
    const head = mark.querySelector(':scope > details > summary .head');
    const css = getComputedStyle(head);
    return {motion: mark.dataset.motion, animation: css.animationName, ink: css.color !== 'rgba(0, 0, 0, 0)'};
  })()`), {motion: 'sweep', animation: 'none', ink: true},
  'with motion off the work in flight stands still, in the colour it rests in');
  await mobile.media([]);
  await mobile.js(`(() => {
    const transcript = document.getElementById('transcript');
    transcript.scrollTop = 80;
    transcript.dispatchEvent(new Event('scroll'));
  })()`);
  await mobile.wait(`${visible('latest')} && document.getElementById('transcript').scrollTop === 80`);
  finishCall();
  await mobile.wait(contains('approval-arguments', 'printf approved'));
  await mobile.wait(`${visible('approval')} && document.getElementById('latest').getAttribute('aria-label') === 'review approval'`);
  assert.equal(await mobile.js('document.getElementById("transcript").scrollTop'), 80,
    'a new approval does not move a person reading earlier messages');
  await mobile.click('#latest');
  assert.equal(await mobile.js('document.activeElement.id'), 'approval');
  assert.equal(await mobile.js(`!document.querySelector('.block[data-kind="call"] details').open`), true);
  await mobile.click('.block[data-kind="call"] details summary');
  assert.equal(await mobile.js(`document.querySelector('.block[data-kind="call"] details').open`), true);
  await mobile.click('.block[data-kind="call"] details summary');
  await mobile.wait(`document.querySelector(${JSON.stringify(allow)}) && !document.querySelector(${JSON.stringify(allow)}).disabled`);
  assert.equal(await mobile.js(visible('approval-loads')), false, 'an unused Loads field adds no empty row');
  for (const id of ['approval-title', 'approval-arguments', 'approval-why']) {
    assert.equal(await mobile.js(visible(id)), true);
  }
  assert.equal(await mobile.js(`(() => {
    const dock = document.getElementById('dock');
    const approval = document.getElementById('approval');
    const box = approval.getBoundingClientRect();
    const answers = ${slot}.map(button => button.id).join(' ');
    const outside = ['approval-deny', 'approval-allow'].every(id => document.getElementById(id).closest('form') === null);
    return dock.contains(approval) && answers === 'approval-deny approval-allow' && outside &&
      box.top >= 0 && box.bottom <= innerHeight;
  })()`), true, 'the approval is docked in the composer, in reach, its answers the action slot and outside any form');
  await checkViewport(mobile);

  // Repainting an approval whose text has not changed keeps that text, and a
  // choice of it, in the nodes they are in.
  await mobile.js(`(() => {
    const pre = document.getElementById('approval-arguments');
    const range = document.createRange();
    range.selectNodeContents(pre);
    document.getSelection().removeAllRanges();
    document.getSelection().addRange(range);
    globalThis.approvalChoice = { node: pre.firstChild, chosen: document.getSelection().toString() };
  })()`);
  await mobile.js(`${active}.click()`);
  await mobile.js('new Promise(settle => requestAnimationFrame(() => requestAnimationFrame(settle)))');
  assert.deepEqual(await mobile.js(`(() => {
    const pre = document.getElementById('approval-arguments');
    const chosen = document.getSelection().toString();
    return {
      node: pre.firstChild === globalThis.approvalChoice.node,
      chosen: chosen === globalThis.approvalChoice.chosen && chosen.includes('printf approved'),
    };
  })()`), { node: true, chosen: true }, 'an unchanged approval keeps its text node and the choice in it');

  await mobile.js(`document.querySelector(${JSON.stringify(allow)}).focus({preventScroll:true})`);
  await mobile.click(allow);
  await mobile.wait(contains('blocks', 'Approval workflow finished.'));
  await mobile.wait('document.getElementById("approval").hidden');
  // The caret goes to what is written next, the draft, except under a touch
  // keyboard, which would cover the page for it.
  const caretAfterAsk = await mobile.js(`matchMedia('(pointer: coarse)').matches`) ? 'transcript' : 'draft';
  assert.equal(await mobile.js('document.activeElement.id'), caretAfterAsk,
    'the caret the approval held stays in the conversation when the approval goes');
  assert.equal(await mobile.js(`(() => {
    const call = document.querySelector('.block[data-kind="call"]');
    const lines = (call.querySelector('pre')?.textContent ?? '').split('\\n').map(line => line.trim());
    return lines.includes('approved');
  })()`), true, 'the allowed command ran here and the page shows what it printed');
  assert.equal(await mobile.js(`document.querySelector('.block[data-kind="call"]').dataset.active`), 'false');
  assert.equal(await mobile.js(`Array.from(document.querySelectorAll('.block[data-kind="answer"]'))
    .some(block => block.textContent.includes('Before the tool.'))`), true);
  assert.equal(requests(),3);
  await mobile.click('#back');
  await mobile.click(`${roster}[data-session=${JSON.stringify(first)}]`);
  await mobile.wait(`document.getElementById('draft').value === "keep this draft on the first session"`);
  await mobile.wait(contains('blocks', 'Second fixture chunk.'));
  assert.deepEqual(await mobile.js(`(() => {
    const draft = document.getElementById('draft');
    return [document.getElementById('transcript').scrollTop, draft.selectionStart, draft.selectionEnd];
  })()`), [80, 5, 10]);
  await mobile.wait(visible('latest'));
  await mobile.click('#latest');
  await mobile.wait(`!${visible('latest')}`);
  await checkComposer(mobile);

  await mobile.click('.block[data-kind="you"] .acts [data-act="rewind"]');
  await mobile.wait(`${paletteOpen} && document.getElementById('palette-list').textContent.includes('back to before:')`);
  assert.equal(await mobile.js('document.getElementById("draft").value'), 'keep this draft on the first session',
    'asking about a rewind leaves the draft where it was');
  await mobile.click('#palette-close');
  await mobile.wait(`!(${paletteOpen}) && document.getElementById('draft').checkVisibility()`);
  assert.equal(await mobile.js(contains('blocks', 'A single handheld prompt')), true,
    'a rewind nobody confirmed leaves the prompt in the conversation');

  await fill(mobile, 'draft', 'Stop this turn');
  await mobile.wait(enable('send'));
  await mobile.click('#send');
  await mobile.wait(contains('blocks', 'Still running until stopped.'));
  await mobile.wait(enable('stop'));
  await mobile.click('#stop');
  await mobile.wait(contains('blocks', 'cancelled'));
  await mobile.wait('document.getElementById("stop").hidden && document.getElementById("phase").hidden');
  assert.equal(requests(),4);
  await checkDraftLimit(mobile);

  // A list with more than one way back in it for what follows: each session
  // here is a prompt the fixture answers.
  for (let index = 0; index < 15; index += 1) {
    await mobile.click('#back');
    await createSession(mobile);
    await fill(mobile, 'draft', 'Seed ' + index);
    await mobile.wait(enable('send'));
    await mobile.click('#send');
    await mobile.wait(contains('blocks', 'Seed reply.'));
  }
  const seeded = await mobile.js(`document.querySelectorAll(${JSON.stringify(roster)}).length`);
  assert.equal(seeded, 17, 'seventeen sessions are a list to step through');

  await checkLocalRecovery(mobile, owner, viaProxy);
  await mobile.close();
  assert.equal(requests(),19);

  return {first};
}

// One draft is one prompt: what the field takes, what an edit past it does,
// and what a paste the draft cannot hold does — refused before the browser
// can cut it somewhere in the middle, with the draft and the caret as they
// were. The limit is the prompt's, in bytes, and the owner states it.
async function checkDraftLimit(page) {
  const size = await page.js('document.getElementById("draft").maxLength');
  assert.equal(size, 256 * 1024);
  const exact = '😀'.repeat(size / 4);
  await fill(page, 'draft', exact);
  await page.wait(enable('send'));
  assert.equal(await page.js('document.getElementById("draft").value.length'), exact.length);
  await fill(page, 'draft', exact + 'a');
  await page.wait(contains('transport', 'The edit was not kept.'));
  assert.equal(await page.js('document.getElementById("draft").value.length'), exact.length);

  // A paste the draft cannot hold is refused before the maximum length can cut
  // it somewhere in the middle: the draft and the caret stay as they were.
  await fill(page, 'draft', 'Keep this and the caret too.');
  await page.js(`(() => {
    document.getElementById('draft').setSelectionRange(5, 9);
    globalThis.pasted = (text) => {
      const data = new DataTransfer();
      data.setData('text/plain', text);
      const field = document.getElementById('draft');
      return field.dispatchEvent(new ClipboardEvent('paste', {clipboardData: data, bubbles: true, cancelable: true}));
    };
  })()`);
  assert.equal(await page.js(`!globalThis.pasted('y'.repeat(${size + 1}))`), true,
    'a paste past the character limit is refused');
  assert.deepEqual(await page.js(`(() => {
    const field = document.getElementById('draft');
    return [field.value, field.selectionStart, field.selectionEnd];
  })()`), ['Keep this and the caret too.', 5, 9], 'a refused paste keeps the draft and its selection');
  assert.equal(await page.js(`!globalThis.pasted('\\u00e9'.repeat(131073))`), true,
    'a paste within the character limit but not its bytes is refused');
  await page.wait(contains('transport', 'The paste was not kept.'));
  assert.equal(await page.js(`globalThis.pasted('A pasted word')`), true,
    'a paste the draft holds is left to the browser');
  assert.equal(await page.js(`document.getElementById('draft').value`), 'Keep this and the caret too.',
    'an accepted paste is the browser\'s to insert, not the page\'s');
  await fill(page, 'draft', '');

}

// A draft is the owner's, kept beside that session's log: what is typed here
// is there in another document, and a session put away and brought back has
// it. A session deleted has no log to come back to, so nothing of it is held,
// and a session nothing was sent to is not made yet: its text is the page's
// own, held under the new-session row until its first send makes the session.
async function checkLocalRecovery(page, owner, viaProxy) {
  const listed = id => `document.querySelector(${JSON.stringify(roster + '[data-session=' + JSON.stringify(id) + ']')})`;
  const ids = await page.js(`Array.from(document.querySelectorAll(${JSON.stringify(roster)}), row => row.dataset.session)`);
  assert.ok(ids.length >= 2, 'the seeded sessions are the list');

  const back = async () => {
    if (await page.js(view('conversation'))) await page.click('#back');
  };
  const choose = async id => {
    await back();
    await page.click(`${roster}[data-session=${JSON.stringify(id)}]`);
    await page.wait(`${active}?.dataset.session === ${JSON.stringify(id)}`);
  };
  const [kept, gone] = ids;
  const keptName = await page.js(`document.querySelector('#roster .row[data-session="${kept}"] .title').textContent`);
  const keptDraft = 'a draft the owner keeps';

  // Typed here, kept there: another document of the same session is told the
  // text without a word of it being typed in it.
  await choose(kept);
  await fill(page, 'draft', keptDraft);
  await choose(gone);

  const twin = await viaProxy();
  await twin.wait(online);
  await twin.wait(`document.querySelector(${JSON.stringify(roster)})`);
  await twin.click('#back');
  await twin.wait(`${view('roster')} && ${visible('sidebar')}`);
  await twin.click(`${roster}[data-session=${JSON.stringify(kept)}]`);
  await twin.wait(`document.getElementById('draft').value === ${JSON.stringify(keptDraft)}`);
  assert.equal(await twin.js(`document.title.includes(${JSON.stringify(keptName)})`), true,
    'a draft is the session\'s own, and a page that never typed it is told it');
  await twin.close();

  // Put away: its row leaves the list and its draft goes with the session,
  // which the page keeps nothing of: the text comes back from the owner.
  await choose(kept);
  await owner('archive', kept);
  await page.wait(`${view('roster')} && !${listed(kept)}`);
  assert.equal(await page.js(visible('recovery')), false,
    'a session put away holds no text of its own: the owner has it');
  await owner('restore', kept);
  await page.wait(listed(kept));
  await choose(kept);
  await page.wait(`document.getElementById('draft').value === ${JSON.stringify(keptDraft)}`);

  // Deleted: no log to come back to, and nothing held for it.
  await choose(gone);
  await fill(page, 'draft', 'a draft a deletion takes with it');
  await owner('delete', gone);
  await page.wait(`${view('roster')} && !${listed(gone)}`);
  assert.equal(await page.js(visible('recovery')), false,
    'a session deleted takes its draft with it, and no text is held here for it');

  // A session nothing was sent to is not made yet: its draft is the
  // new-session row's, kept by the page itself, and no text to recover.
  await back();
  await createSession(page);
  await fill(page, 'draft', 'Created but not sent');
  await page.wait(enable('send'));
  await page.click('#back');
  assert.equal(await page.js(visible('recovery')), false, 'a draft for a session not made yet is held by its row');
  await createSession(page);
  await page.wait(`document.getElementById('draft').value === 'Created but not sent'`);
  await fill(page, 'draft', '');
}

const root = await fs.mkdtemp(join(tmpdir(), 'lh-web-smoke-'));
const children = [];
const servers = [];
let stage = "provider";
let address = '';
let count = 0;
let finish;
let finishCall;
const held = new Set();
let nextStream;
// What one whole run may take before it is called hung. A desk runs it in
// about twenty seconds; the bound is the page's, not the machine's, and a
// loaded one must not be mistaken for a stuck one.
const cutoff = AbortSignal.timeout(90000);
setMaxListeners(0, cutoff);
const bounded = promise => Promise.race([promise, new Promise((_, reject) => {
  if (cutoff.aborted) reject(new Error('smoke deadline'));
  else cutoff.addEventListener('abort', () => reject(new Error('smoke deadline')), {once:true});
})]);
const run = (file, args, stdio, env = process.env) => {
  const child = spawn(file, args, { cwd:root, stdio, env });
  children.push(child);
  return child;
};
// What a child of this run said where nothing else reads it — a daemon's
// complaint, a command's reason for exiting — kept bounded, drained so the
// pipe never fills, and printed by a run that fails: a one-off exit is then
// worth what it said rather than its number alone.
const SAID_MOST = 8 * 1024;
const said = new Map();
const heard = (child, streams) => {
  const kept = [];
  let bytes = 0;
  for (const index of streams) {
    child.stdio[index].setEncoding('utf8');
    child.stdio[index].on('data', (chunk) => {
      const room = SAID_MOST - bytes;

      if (room <= 0) return;
      kept.push(chunk.slice(0, room));
      bytes += Math.min(chunk.length, room);
    });
  }
  said.set(child, kept);
  return child;
};
const saidBy = child => (said.get(child) ?? []).join('');
const delta = (delta, finish_reason) => 'data: ' + JSON.stringify({choices:[{index:0,delta,finish_reason}]}) + '\n\n';
const end = 'data: [DONE]\n\n';
const listen = async server => {
  servers.push(server);
  server.listen(0, '127.0.0.1');
  await bounded(once(server, 'listening'));
  return server.address().port;
};

try {
  const provider = await listen(http.createServer(async (req, res) => {
    let bytes = 0;
    for await (const part of req) {
      bytes += part.length;
      if (bytes > 1024*1024) return res.destroy();
    }
    count += 1;
    res.writeHead(200, {'content-type':'text/event-stream', 'connection':'close'});
    if (count === 1) {
      finish = () => res.end(delta({content:' Second fixture chunk.'}, 'stop') + end);
      const markdown = [
        'First fixture chunk.',
        '## Fixture structure',
        '**bold** and *emphasis*',
        '> - Top level\n>   - Nested',
        '7. Seventh\n8. Eighth',
        '```js\nconst fixture = true;\n```',
        '| Key | Value |\n| --- | ---: |\n| First | 1 |',
        '[Reference](https://example.invalid/ref) [Unsafe](javascript:alert%281%29) [Relative](../secret)',
        '![Image description](https://example.invalid/no-image.png)',
        '<div data-raw-fixture>Literal</div>',
        ...Array(65).fill('A paragraph in the fixture to exercise scrolling.'),
      ].join('\n\n');
      res.write(delta({reasoning_content:'First reasoning line.\nSecond reasoning line.'}, null));
      res.write(delta({content:markdown}, null));
    } else if (count === 2) {
      const functionCall = {name:'shell', arguments:JSON.stringify({command:'printf approved'})};
      finishCall = () => res.end(delta({}, 'tool_calls') + end);
      const before = ['Before the tool.', ...Array(45).fill('An earlier paragraph before approval.')];
      res.write(delta({content:before.join('\n\n')}, null));
      res.write(delta({tool_calls:[{index:0,id:'fixture-call',type:'function',function:functionCall}]}, null));
    } else if (count === 3) {
      res.end(delta({content:'Approval workflow finished.'}, 'stop') + end);
    } else if (count === 4) {
      res.write(delta({content:'Still running until stopped.'}, null));
    } else if (count <= 19) {
      res.end(delta({content:'Seed reply.'}, 'stop') + end);
    } else if (count === 20) {
      // Two tools in one turn: what it did between the two things it told is
      // one group at story zoom, and two calls of its own at the others.
      const one = {name:'direct', arguments:JSON.stringify({command:'echo one'})};
      const two = {name:'direct', arguments:JSON.stringify({command:'echo two'})};
      res.write(delta({tool_calls:[{index:0,id:'fixture-one',type:'function',function:one}]}, null));
      res.end(delta({tool_calls:[{index:1,id:'fixture-two',type:'function',function:two}]}, 'tool_calls') + end);
    } else if (count === 21) {
      res.end(delta({content:'Group turn finished.'}, 'stop') + end);
    } else if (count <= 23) {
      res.end(delta({content:'Later fixture reply.'}, 'stop') + end);
    } else {
      res.end(delta({content:'Unexpected request.'}, 'stop') + end);
    }
  }));

  const state = join(root, 'state');
  const config = join(root, 'config.json');
  const clock = join(root, 'clock');
  await fs.mkdir(state, {mode:0o700});
  await fs.writeFile(clock, '0');
  await fs.writeFile(config, JSON.stringify({
    default:'fixture',
    profiles:{fixture:{
      // The window is the model's: how full it may be before compaction is
      // stated once, for every role that runs on it.
      model:{id:'fixture',efforts:['low','high','max'],compact_threshold:64000,provider:{endpoint:`http://127.0.0.1:${provider}/v1/chat/completions`,allow_http:true,api_key_command:'echo fixture',wire:'chat_completions'}},
      // What a session of it starts at, which the blank composer states before
      // the session exists.
      effort:'high',
      // One shell, named as the fixture's tool calls it, running each command
      // through /bin/sh -c in the directory the daemon was started in. A second
      // one runs without asking, so a turn can do two things and fold them.
      shells:[
        {name:'shell', shell:{command:['/bin/sh','-c'], cwd:'$target', target:'$PWD'}},
        {name:'direct', shell:{command:['/bin/sh','-c'], cwd:'$target', target:'$PWD'}},
      ],
      policy:{shell:['ask .*'], direct:'allow'},
    }},
  }));
  const env = {...process.env, HOME:root, XDG_STATE_HOME:root, XDG_CONFIG_HOME:root, LH_CLOCK:clock};
  const common = ['--config',config,'--state-dir',state];
  let dir;
  const ready = new Promise((resolve,reject) => {
    const check = () => fs.access(join(state,'daemon.sock')).then(resolve,()=>{});
    dir = watch(state, check);
    dir.on('error',reject);
    check();
  });
  stage = "owner socket";
  heard(run(resolve(binary), ['daemon', ...common,'--rest','0'], ['ignore','pipe','pipe'], env), [1, 2]);
  try { await bounded(ready); } finally { dir.close(); }
  stage = "bridge address";
  const bridge = heard(run(resolve(binary), ['serve', ...common, '--listen','127.0.0.1:0'], ['ignore','pipe','pipe'], env), [1, 2]);
  const outgoing = await bounded(once(bridge.stdout,'data'));
  address = String(outgoing[0]).trim();
  assert(/^http:\/\/127\.0\.0\.1:\d+\/[A-Za-z0-9_-]+\/$/.test(address), 'expected a private loopback address');
  const upstream = new URL(address);

  // Stand in for a private same-origin carrier; do not collapse SSE chunks.
  stage = "proxy bind";
  const proxy = await listen(http.createServer((req,res) => {
    if (!req.url.startsWith('/workspace/')) { res.writeHead(404).end(); return; }
    const path = upstream.pathname + req.url.slice('/workspace/'.length);
    const stream = path.startsWith(upstream.pathname + 'down/');
    const relay = http.request({host:'127.0.0.1',port:upstream.port,method:req.method,path,headers:req.headers}, answer => {
      res.writeHead(answer.statusCode, answer.headers);
      res.flushHeaders();
      if (stream) {
        held.add(res);
        if (nextStream) { nextStream(); nextStream = undefined; }
      }
      answer.pipe(res);
      answer.on('error', () => res.destroy());
    });
    relay.on('error', () => res.destroy());
    res.on('close', () => { held.delete(res); relay.destroy(); });
    req.pipe(relay);
  }));

  stage = "asset checks";
  const rootPage = await bounded(fetch(address));
  assert.equal(rootPage.status, 200);
  assert.match(rootPage.headers.get('content-security-policy'), /frame-ancestors 'none'/);
  const pageBytes = (await rootPage.arrayBuffer()).byteLength;
  assert.ok(pageBytes > 0);
  const headPage = await bounded(fetch(address, {method:'HEAD'}));
  assert.equal(headPage.status, 200);
  assert.equal(Number(headPage.headers.get('content-length')), pageBytes,
    'a HEAD reports the length of the body its GET sends');
  assert.equal((await headPage.arrayBuffer()).byteLength, 0, 'a HEAD sends no body');
  const wasm = await bounded(fetch(new URL('web.wasm', address)));
  assert.equal(wasm.headers.get('content-type'), 'application/wasm');
  const bytes = await wasm.arrayBuffer();
  assert.equal(new Uint8Array(bytes)[1], 97);
  assert.equal((await bounded(fetch(new URL('/web.wasm', address)))).status, 404);

  // The page is styled in three layers, and the two sheets over the tokens are
  // served as sheets: the shell names nothing of this app's contents, and the
  // sheet they replaced is gone.
  const shell = await bounded(fetch(new URL('shell.css', address)));
  const app = await bounded(fetch(new URL('app.css', address)));
  assert.equal(shell.headers.get('content-type'), 'text/css; charset=utf-8');
  assert.equal(app.headers.get('content-type'), 'text/css; charset=utf-8');
  const shellText = await shell.text();
  assert.ok(shellText.length > 0 && (await app.text()).length > 0, 'both sheets have a body');
  assert.equal(/data-kind|\.block|#roster/.test(shellText), false,
    'the shell is a frame: it names no block, no roster row and no transcript');
  assert.equal((await bounded(fetch(new URL('web.css', address)))).status, 404,
    'the sheet the two replaced is served no more');

  const browser = run(resolve(chromium), [
    '--headless','--no-sandbox','--disable-renderer-backgrounding','--disable-background-timer-throttling','--disable-background-networking','--disable-component-update',
    '--disable-default-apps','--disable-extensions','--no-proxy-server','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1','--no-first-run','--no-default-browser-check',
    '--remote-debugging-pipe','--user-data-dir=' + join(root,'chromium'),'about:blank',
  ], ['ignore','ignore','ignore','pipe','pipe']);
  const incoming = browser.stdio[4];
  const writing = browser.stdio[3];
  const requests = new Map();
  const loads = new Map();
  const errors = [];
  let id = 0;
  let buffer = '';
  incoming.setEncoding('utf8');
  incoming.on('data', chunk => {
    buffer += chunk;
    assert(buffer.length <= 2*1024*1024, 'Chromium output too large');
    let nul;
    while ((nul = buffer.indexOf('\0')) >= 0) {
      const message = JSON.parse(buffer.slice(0, nul));
      buffer = buffer.slice(nul + 1);
      if (message.method === 'Page.loadEventFired' && loads.has(message.sessionId)) {
        loads.get(message.sessionId)();
        loads.delete(message.sessionId);
      }
      if (message.method === 'Runtime.exceptionThrown') errors.push(message.params.exceptionDetails.exception?.description?.split('\n')[0] || message.params.exceptionDetails.text);
      if (message.method === 'Log.entryAdded' && message.params.entry.source === 'security') errors.push('security log error');
      if (requests.has(message.id)) {
        requests.get(message.id)(message);
        requests.delete(message.id);
      }
    }
  });
  const call = async (method, params = {}, sessionId) => {
    stage = method;
    const next = ++id;
    const reply = await bounded(new Promise(resolve => {
      requests.set(next,resolve);
      writing.write(JSON.stringify({id:next,method,params,sessionId})+'\0');
    }));
    assert(!reply.error, `Chromium rejected ${method}`);
    return reply.result;
  };
  const page = async (url, mobile) => {
    const {targetId} = await call('Target.createTarget',{url:'about:blank'});
    await call('Target.activateTarget',{targetId});
    const {sessionId} = await call('Target.attachToTarget',{targetId,flatten:true});
    await call('Page.enable',{},sessionId);
    await call('Runtime.enable',{},sessionId);
    await call('Log.enable',{},sessionId);
    await call('Emulation.setDeviceMetricsOverride', {
      width:mobile ? 393 : 1200, height:mobile ? 852 : 900, deviceScaleFactor:1,mobile,
    },sessionId);
    const loaded = bounded(new Promise(resolve => loads.set(sessionId,resolve)));
    const navigation = await call('Page.navigate',{url},sessionId);
    assert.equal(navigation.errorText, undefined, 'Chromium navigation');
    await loaded;
    const js = async expression => {
      const reply = await call('Runtime.evaluate', {expression, awaitPromise:true, returnByValue:true},sessionId);
      if (reply.exceptionDetails) throw Error((reply.exceptionDetails.exception?.description?.split('\n')[0] || reply.exceptionDetails.text) + ' ' + errors.join('; '));
      return reply.result.value;
    };
    // A fact the page states is asked for when the page moves, and on a beat
    // as well: an input's value and the caret's place are stated by nothing
    // the document observer sees, so a wait on one of them would stand on a
    // mutation another change happens to bring.
    const wait = async condition => js(`new Promise((resolve, reject) => {
      const settle = () => { clearTimeout(timer); clearInterval(beat); observer.disconnect(); };
      const check = () => {if (${condition}) { settle(); resolve(true); }};
      const timer = setTimeout(() => {
        settle();
        reject(Error(${JSON.stringify('waiting for ' + condition + '; ')} + ['connection','transport','notice'].map(id=>document.getElementById(id)?.textContent).join(' | ')));
      }, 8000);
      const beat = setInterval(check, 25);
      const observer = new MutationObserver(check);
      observer.observe(document,{subtree:true,childList:true,attributes:true,characterData:true});
      // A page that is taken away mid-wait is a promise nobody keeps: the
      // beat and the observer go with it.
      addEventListener('pagehide', settle, {once:true});
      check();
    })`);
    await wait('document.readyState !== "loading" && document.querySelector("textarea")');
    const click = async selector => {
      const position = await js(`(() => {
        const el = document.querySelector(${JSON.stringify(selector)});
        if (!el || el.disabled) throw Error('control unavailable: ' + ${JSON.stringify(selector)});
        el.scrollIntoView({block:'nearest'});
        const {x,y,width,height}=el.getBoundingClientRect();
        return {x:x+width/2,y:y+height/2};
      })()`);
      await call('Input.dispatchMouseEvent',{type:'mouseMoved',...position},sessionId);
      await call('Input.dispatchMouseEvent',{type:'mousePressed',...position,button:'left',clickCount:1},sessionId);
      await call('Input.dispatchMouseEvent',{type:'mouseReleased',...position,button:'left',clickCount:1},sessionId);
    };
    const touch = async ({type,x=0,y=0}) => {
      const touchPoints = type === 'touchEnd' ? [] : [{x,y,id:1,radiusX:2,radiusY:2,force:1}];
      await call('Input.dispatchTouchEvent',{type,touchPoints},sessionId);
    };
    // A key the browser acts on itself — Escape closing a popover — is read
    // by its virtual key code, which a real keyboard always sends.
    const VIRTUAL = { Escape: 27 };
    const press = async (key, modifiers = 0, code = key) => {
      const windowsVirtualKeyCode = VIRTUAL[key];
      await call('Input.dispatchKeyEvent',{type:'keyDown',key,code,modifiers,windowsVirtualKeyCode},sessionId);
      await call('Input.dispatchKeyEvent',{type:'keyUp',key,code,modifiers,windowsVirtualKeyCode},sessionId);
    };
    // A real pointer for the rail: the strip captures it, so a drag is the
    // browser's own press, moves and release, and its capture is the browser's.
    const pointer = (type, x, y, extra = {}) =>
      call('Input.dispatchMouseEvent',{type,x,y,...extra},sessionId);
    // A thumb, for the strip that captures the pointer: the drag it holds is
    // the browser's own touch, and its capture the browser's too.
    const emulate = enabled => call('Emulation.setTouchEmulationEnabled',{enabled,maxTouchPoints:5},sessionId);
    // What the person's own settings say of the page: prefers-reduced-motion,
    // as the sheets ask it.
    const media = features => call('Emulation.setEmulatedMedia',{features},sessionId);
    // The window is the emulated one, so a resize is the device's own metrics.
    const resize = async (width, height) => {
      await call('Emulation.setDeviceMetricsOverride',{width,height,deviceScaleFactor:1,mobile},sessionId);
      await js('new Promise(settle => requestAnimationFrame(() => requestAnimationFrame(settle)))');
    };
    return {js,wait,click,press,touch,pointer,resize,emulate,media,sessionId,type:text=>call('Input.insertText',{text},sessionId),close:()=>call('Target.closeTarget',{targetId})};
  };
  const {first} = await exercise({
    direct:() => page(address,false), viaProxy:() => page(`http://127.0.0.1:${proxy}/workspace/`,true),
    owner: async (command, id) => {
      const child = heard(run(resolve(binary), [command, ...common, id], ['ignore','pipe','pipe'], env), [1, 2]);
      const [code] = await once(child, 'exit');
      assert.equal(code, 0, `${command} ${id} exited ${code}: ${saidBy(child).trim()}`);
    },
    drop:() => {
      assert(held.size > 0);
      const reopened = bounded(new Promise(resolve => { nextStream = resolve; }));
      for(const res of held) res.destroy();
      return reopened;
    },
    finish:() => { assert.equal(count, 1); finish(); },
    finishCall:() => { assert.equal(count, 2); finishCall(); },
    requests:() => count,
  });
  // ── The bundled face, from this origin, under the page's own policy ──
  stage = 'font asset';
  const face = await bounded(fetch(new URL('fonts/Inter.woff2', address)));
  assert.equal(face.status, 200);
  assert.equal(face.headers.get('content-type'), 'font/woff2');
  assert.ok((await face.arrayBuffer()).byteLength > 0, 'the bundled face is served with bytes');
  assert.match(rootPage.headers.get('content-security-policy'), /font-src 'self'/,
    'the page may load faces from its own origin and no other');

  // ── Zoom, the group a turn folds, and the two fold commands ──
  stage = 'zoom folds';
  const wide = await page(address, false);
  await wide.wait(online);
  await wide.wait(`document.querySelector(${JSON.stringify(roster)})`);
  await createSession(wide);
  await fill(wide, 'draft', 'Two tools at once');
  await wide.wait(enable('send'));
  await wide.click('#send');
  await wide.wait(contains('blocks', 'Group turn finished.'));
  // A session has a row once it has said something.
  const grouped = await wide.js(active + '.dataset.session');

  // The palette, its best match the row on the filter.
  const paletteRun = async name => {
    await wide.click('#chat-commands');
    await wide.wait(paletteOpen);
    await fill(wide, 'palette-query', name);
    await wide.wait(`document.querySelector('#pal-opt-0') !== null`);
    assert.equal(await wide.js(`document.querySelector('#pal-opt-0 .name').textContent`), name,
      "the palette offers the page's own command");
    assert.equal(await wide.js(`document.getElementById('palette-list').lastElementChild.id`), 'pal-opt-0',
      'the best match sits nearest the filter');
    await wide.click('#pal-opt-0');
    await wide.wait(`!(${paletteOpen})`);
  };
  const zoomName = () => wide.js(`document.getElementById('app').dataset.zoom`);
  const zoomTo = async name => {
    for (let step = 0; step < 4 && (await zoomName()) !== name; step += 1) {
      const before = await zoomName();
      await paletteRun('zoom');
      await wide.wait(`document.getElementById('app').dataset.zoom !== ${JSON.stringify(before)}`);
      await wide.js('new Promise(settle => requestAnimationFrame(() => requestAnimationFrame(settle)))');
    }
    assert.equal(await zoomName(), name);
  };
  // The list a turn folds what it did into is a `work` block (`group: true` on
  // the wire); the calls it did are its children, one step in.
  const folds = `(() => {
    const work = [...document.querySelectorAll('#blocks > .block[data-kind="work"]')].at(-1) ?? null;
    const details = work === null ? null : work.querySelector(':scope > details');
    const nested = work === null ? [] : [...work.querySelectorAll('.group-children > .block[data-kind="call"]')];
    return {
      work: work !== null,
      open: details === null ? null : details.open,
      nested: nested.length,
      nestedOpen: nested.filter(call => call.querySelector(':scope > details')?.open === true).length,
    };
  })()`;

  assert.equal(await zoomName(), 'story', 'a conversation opens at the level that says only what was asked and answered');
  assert.deepEqual(await wide.js(folds), {work: true, open: false, nested: 2, nestedOpen: 0},
    'at story the group a turn made is closed, so what it did is one line');
  await zoomTo('steps');
  assert.deepEqual(await wide.js(folds), {work: true, open: true, nested: 2, nestedOpen: 0},
    'at steps a turn is one open group of the calls it made, each call a line');
  await zoomTo('everything');
  assert.deepEqual(await wide.js(folds), {work: true, open: true, nested: 2, nestedOpen: 2},
    'at everything the group and each call in it are open, holding what they ran');
  await zoomTo('story');
  assert.deepEqual(await wide.js(folds), {work: true, open: false, nested: 2, nestedOpen: 0},
    'cycling back to story folds them again without a click of its own');

  await wide.click('#blocks > .block[data-kind="work"] summary');
  await wide.wait(`document.querySelector('#blocks > .block[data-kind="work"] details').open`);
  assert.equal(await wide.js(`(() => {
    const work = document.querySelector('#blocks > .block[data-kind="work"]');
    const children = work.querySelector('.group-children');
    return children.checkVisibility() && [...children.children].every(child => child.dataset.kind === 'call');
  })()`), true, 'opening the group shows the calls it holds, still inside it');
  await wide.click('#blocks > .block[data-kind="work"] summary');
  await wide.wait(`!document.querySelector('#blocks > .block[data-kind="work"] details').open`);
  assert.equal(await wide.js(`(() => {
    const work = document.querySelector('#blocks > .block[data-kind="work"]');
    return !work.querySelector('.block-details').open &&
      work.querySelectorAll('.group-children > .block').length === 2;
  })()`), true, 'closing it puts every call away and keeps them where they are');

  await zoomTo('everything');
  await paletteRun('fold all');
  assert.equal(await wide.js(`(() => {
    const drawn = [...document.querySelectorAll('#blocks details')];
    return drawn.length >= 3 && drawn.every(details => !details.open);
  })()`), true, 'fold all closes every fold on the page');
  await paletteRun('unfold all');
  assert.equal(await wide.js(`[...document.querySelectorAll('#blocks details')].every(details => details.open)`), true,
    'unfold all opens every fold on the page');
  await zoomTo('steps');

  // A command that asks opens on what the session has now, and the choice
  // made runs: the effort chosen is the one the chip says.
  await wide.click('#chat-commands');
  await wide.wait(paletteOpen);
  await fill(wide, 'palette-query', 'effort');
  await wide.click('#pal-opt-0');
  await wide.wait(`${paletteOpen} && document.getElementById('palette-heading').textContent === 'effort'`);
  const effortRows = `[...document.querySelectorAll('#palette-list .palette-item')]`;
  assert.equal(await wide.js(`${effortRows}.find(item => item.querySelector('.now').textContent === 'now')
    ?.getAttribute('aria-selected')`), 'true', 'the effort the session has now is the row chosen');
  await wide.js(`${effortRows}.find(item => item.querySelector('.name').textContent === 'max').click()`);
  await wide.wait(`!(${paletteOpen}) && document.getElementById('chip-effort').textContent.endsWith('max')`);

  // ── The preferences: the server settings and the device own, at the sidebar foot ──
  stage = 'preferences';
  await checkPreferences(wide);

  // ── One profile: the chip keeps the word that can change, and the settings
  //    list keeps only the settings that can ──
  stage = 'one profile';
  assert.deepEqual(await wide.js(`(() => {
    const chip = document.getElementById('settings-chip');
    return {
      shown: chip.checkVisibility(),
      profile: document.getElementById('chip-profile').textContent,
      effort: document.getElementById('chip-effort').textContent.endsWith('max'),
      name: chip.getAttribute('aria-label'),
    };
  })()`), {shown: true, profile: '', effort: true, name: 'settings'},
  'the one profile is not a word on the chip, which is named for what it opens');

  await wide.click('#settings-chip');
  await wide.wait(`${paletteOpen} && document.getElementById('palette-heading').textContent === 'settings'`);
  assert.deepEqual(await wide.js(`[...document.querySelectorAll('#palette-list .palette-item')]
    .sort((a, b) => Number(a.dataset.index) - Number(b.dataset.index))
    .map(item => item.querySelector('.name').textContent)`),
    ['effort', 'shell', 'direct'],
    'the settings list holds what can change: no profile, and the two shells that can move');
  assert.equal(await wide.js(`document.getElementById('palette-list').textContent.includes('undefined')`), false,
    'no row of the settings list prints `undefined` where a shell has no where yet');
  await wide.click('#palette-close');
  await wide.wait(`!(${paletteOpen})`);

  await wide.click('#chat-commands');
  await wide.wait(paletteOpen);
  assert.equal(await wide.js(`(() => {
    const list = document.getElementById('palette-list');
    return list.textContent.includes('undefined') ||
      [...list.querySelectorAll('.name')].some(name => name.textContent === 'profile');
  })()`), false, 'a palette with one profile offers no profile picker and prints no `undefined`');
  await wide.click('#palette-close');
  await wide.wait(`!(${paletteOpen})`);

  // ── The usage dialog: the page's words, drawn by the app's own sheet ──
  stage = 'stats dialog';
  await paletteRun('stats');
  await wide.wait(`document.querySelector('dialog.stats')?.open === true`);
  assert.deepEqual(await wide.js(`(() => {
    const dialog = document.querySelector('dialog.stats');
    const style = getComputedStyle(dialog);
    const words = [dialog.querySelector('.stats-title').textContent, dialog.querySelector('.stats-close').textContent,
      ...Array.from(dialog.querySelectorAll('.stats-choice'), button => button.textContent)];
    return {
      upper: words.filter(word => /^[A-Z]/.test(word)),
      bar: dialog.textContent.includes('|'),
      filter: dialog.querySelector('.stats-filter').placeholder,
      radius: style.borderTopLeftRadius,
      opaque: style.backgroundColor !== 'rgba(0, 0, 0, 0)',
      inline: dialog.querySelectorAll('[style]').length,
    };
  })()`), {upper: [], bar: false, filter: 'model', radius: '12px', opaque: true, inline: 0},
  'the usage dialog speaks the page voice on the page tokens, with no style of its own');
  await wide.js(`document.querySelector('dialog.stats').close()`);
  await wide.wait(`document.querySelector('dialog.stats')?.open === false`);

  // ── A title that is the way to the sessions, and the sessions themselves ──
  stage = 'session switcher';
  await wide.click('#chat-commands');
  await wide.wait(paletteOpen);
  await fill(wide, 'palette-query', 'go to session');
  await wide.click('#pal-opt-0');
  await wide.wait(`${paletteOpen} && document.getElementById('palette-heading').textContent === 'sessions'`);
  assert.equal(await wide.js(`document.querySelectorAll('#palette-list .palette-item').length`),
    await wide.js(`document.querySelectorAll(${JSON.stringify(roster)}).length`),
    'the switcher lists every session the sidebar does');
  assert.equal(await wide.js(`(() => {
    const rows = [...document.querySelectorAll(${JSON.stringify(roster)})];
    const items = [...document.querySelectorAll('#palette-list .palette-item')]
      .sort((a, b) => Number(a.dataset.index) - Number(b.dataset.index));
    return items.every((item, index) =>
      item.querySelector('.name').textContent === rows[index].querySelector('.title').textContent);
  })()`), true, 'each row in the switcher is the session in the sidebar, in its order');
  const switched = await wide.js(`(() => {
    const row = document.querySelector(${JSON.stringify(roster)});
    return {id: row.dataset.session, name: row.querySelector('.title').textContent};
  })()`);
  assert.equal(await wide.js(`document.querySelector('#pal-opt-0 .name').textContent`), switched.name);
  await wide.click('#pal-opt-0');
  await wide.wait(`!(${paletteOpen})`);
  await wide.wait(`${active}?.dataset.session === ${JSON.stringify(switched.id)}`);
  assert.equal(await wide.js(`${active}.querySelector('.title').textContent`), switched.name,
    'choosing a session in the switcher opens it');
  await wide.js(`document.querySelector('#roster .row[data-session=${JSON.stringify(grouped)}]').click()`);
  await wide.wait(`${active}?.dataset.session === ${JSON.stringify(grouped)}`);

  // ── A file from the device: attached, detached, attached and sent ──
  stage = 'device upload';
  const file = join(root, 'fixture note.txt');
  await fs.writeFile(file, 'a note from the device\n');
  const attach = async () => {
    const {root: documentRoot} = await call('DOM.getDocument', {depth: -1}, wide.sessionId);
    const {nodeId} = await call('DOM.querySelector', {nodeId: documentRoot.nodeId, selector: '#file-upload'}, wide.sessionId);
    await call('DOM.setFileInputFiles', {files: [file], nodeId}, wide.sessionId);
    await wide.wait(`document.querySelectorAll('#attachments .attachment-name').length === 1`);
  };
  await attach();
  assert.deepEqual(await wide.js(`(() => {
    const chip = document.querySelector('#attachments .attachment');
    return {
      shown: document.getElementById('attachments').checkVisibility(),
      name: chip.querySelector('.attachment-name').textContent,
      size: chip.querySelector('.attachment-size').textContent,
      off: chip.querySelector('[data-detach]') !== null,
      detach: document.getElementById('draft').value,
    };
  })()`), {shown: true, name: 'fixture-note.txt', size: '23 B', off: true, detach: ''},
  'a file picked on the device is a chip with the name it is stored and sent under, its size and a way off');
  await wide.click('#attachments .attachment [data-detach]');
  await wide.wait(`document.querySelectorAll('#attachments .attachment').length === 0`);
  assert.equal(await wide.js(`document.getElementById('attachments').hidden`), true,
    'the strip is gone once it holds nothing');

  await attach();
  await fill(wide, 'draft', 'Take this file with it');
  await wide.wait(enable('send'));
  await wide.click('#send');
  await wide.wait(contains('blocks', "Take this file with it"));
  await wide.wait(contains('blocks', 'Later fixture reply.'));
  assert.equal(await wide.js(`document.querySelectorAll('#attachments .attachment').length`), 0,
    'a prompt that carried the file leaves the strip empty');
  assert.equal(await wide.js(`document.getElementById('fault').hidden && !document.getElementById('transport').textContent.includes('larger')`),
    true, 'the prompt with a file from the device finished cleanly');

  // ── The prompts, walked from the keyboard and from the palette ──
  stage = 'prompt jumps';
  await fill(wide, 'draft', 'A second prompt');
  await wide.wait(enable('send'));
  await wide.click('#send');
  await wide.wait(`document.querySelectorAll('#blocks .block[data-kind="you"]').length === 3`);
  await wide.wait(contains('blocks', 'Later fixture reply.'));
  const promptLine = `(() => {
    const frame = document.getElementById('transcript').getBoundingClientRect();
    const prompts = [...document.querySelectorAll('#blocks .block[data-kind="you"]')];
    return {
      count: prompts.length,
      at: prompts.map(prompt => Math.round(prompt.getBoundingClientRect().top - frame.top)),
      end: document.getElementById('transcript').scrollTop + document.getElementById('transcript').clientHeight >=
        document.getElementById('transcript').scrollHeight - 1,
    };
  })()`;
  // A short frame, so a prompt can be the first line of what is read.
  await wide.js(`(() => {
    document.getElementById('transcript').style.cssText = 'flex:0 0 auto;height:120px';
  })()`);
  await wide.js('new Promise(settle => requestAnimationFrame(() => requestAnimationFrame(settle)))');
  await wide.js(`(() => {
    const transcript = document.getElementById('transcript');
    transcript.scrollTop = transcript.scrollHeight;
    transcript.dispatchEvent(new Event('scroll'));
  })()`);
  await wide.js('new Promise(settle => requestAnimationFrame(() => requestAnimationFrame(settle)))');
  const settle = () => wide.js('new Promise(settle => setTimeout(settle, 700))');
  const many = await wide.js(promptLine);
  assert.equal(many.count, 3, 'the conversation holds the prompts the jumps walk');
  assert.equal(many.end, true, 'the page was reading the end');
  assert.ok(many.at[0] < 0, 'and the first prompt it wrote is behind');

  await wide.press('ArrowUp', 9);
  await settle();
  const tailUp = await wide.js(promptLine);
  assert.ok(Math.abs(tailUp.at[2] - 48) <= 8 && tailUp.at[1] < 0,
    'Alt+Up puts the prompt the page was reading the answer of first in what is read');
  await wide.press('ArrowUp', 9);
  await settle();
  await wide.press('ArrowUp', 9);
  await settle();
  const firstAgain = await wide.js(promptLine);
  assert.ok(Math.abs(firstAgain.at[0] - 48) <= 8, 'and again to the first prompt it wrote');
  await wide.press('ArrowUp', 9);
  await settle();
  const noFurther = await wide.js(promptLine);
  assert.ok(Math.abs(noFurther.at[0] - 48) <= 8, 'where a jump further up stays');
  await wide.press('ArrowDown', 9);
  await settle();
  const downOne = await wide.js(promptLine);
  assert.ok(Math.abs(downOne.at[1] - 48) <= 8 && downOne.at[0] < 0,
    'Alt+Down puts the next prompt first, the one before it behind');
  await paletteRun('previous prompt');
  await settle();
  const palettePrev = await wide.js(promptLine);
  assert.ok(Math.abs(palettePrev.at[0] - 48) <= 8, 'the palette walks the prompts the same way');
  await paletteRun('next prompt');
  await settle();
  const paletteNext = await wide.js(promptLine);
  assert.ok(Math.abs(paletteNext.at[1] - 48) <= 8, 'and the other way round');
  await wide.press('ArrowDown', 9);
  await settle();
  await wide.press('ArrowDown', 9);
  await settle();
  const past = await wide.js(promptLine);
  assert.ok(Math.abs(past.at[2] - 48) <= 8 && past.at[1] < 0, 'and down to the last prompt it wrote');
  await wide.press('ArrowDown', 9);
  await settle();
  const pastMore = await wide.js(promptLine);
  assert.ok(Math.abs(pastMore.at[2] - 48) <= 8, 'where a jump further down stays');
  await wide.js(`document.getElementById('transcript').style.cssText = ''`);

  // ── A draft marks its row, and the readout counts what it copied ──
  stage = 'row marks and copy';
  await fill(wide, 'draft', 'a draft the row shows');
  await wide.wait(`document.getElementById('draft').value === 'a draft the row shows'`);
  await wide.wait(`${active}?.querySelector('.word-state').textContent === 'draft'`);
  assert.equal(await wide.js(`${active}.querySelector('.word-state').checkVisibility()`), true,
    'a row with a draft says so in its word');

  await call('Browser.grantPermissions', {origin: new URL(address).origin,
    permissions: ['clipboardReadWrite', 'clipboardSanitizedWrite']});
  await wide.js(`document.querySelector('#roster .row[data-session=${JSON.stringify(first)}]').click()`);
  await wide.wait(contains('blocks', 'First fixture chunk.'));
  await wide.click(copyReply);
  await wide.wait(`/^copied \\d+ lines$/.test(document.getElementById('transport').textContent)`);
  await wide.js(`document.querySelector('#roster .row[data-session=${JSON.stringify(grouped)}]').click()`);
  await wide.wait(`${active}?.dataset.session === ${JSON.stringify(grouped)}`);
  await wide.click(copyReply);
  await wide.wait(`/^copied \\d+ chars$/.test(document.getElementById('transport').textContent)`);

  // ── Keys: another session, the composer, and the prompt written before ──
  stage = 'keys';
  await wide.js(`document.getElementById('transcript').focus({preventScroll:true})`);
  const before = await wide.js(active + '.dataset.session');
  await wide.press(']', 1, 'BracketRight');
  await wide.wait(`${active}?.dataset.session !== ${JSON.stringify(before)}`);
  assert.deepEqual(await wide.js(`(() => {
    const rows = [...document.querySelectorAll(${JSON.stringify(roster)})];
    const ids = rows.map(row => row.dataset.session);
    const at = ids.indexOf(${JSON.stringify(before)});
    return {now: document.querySelector(${JSON.stringify(roster + '[aria-current=true]')}).dataset.session,
      next: ids[(at + 1) % ids.length]};
  })()`).then(pair => pair.now === pair.next), true, 'Alt+] opens the session after this one');
  await wide.press('[', 1, 'BracketLeft');
  await wide.wait(`${active}?.dataset.session === ${JSON.stringify(before)}`);

  // The terminal's two chords for that step are the page's as well: one hand
  // moving between the two clients keeps what it learned in either.
  await wide.press('.', 1, 'Period');
  await wide.wait(`${active}?.dataset.session !== ${JSON.stringify(before)}`);
  await wide.press(',', 1, 'Comma');
  await wide.wait(`${active}?.dataset.session === ${JSON.stringify(before)}`);

  // Alt+arrow is the same step from anywhere, the composer included: another
  // session asking is exactly what a person writing in this one wants to reach.
  const ranked = await wide.js(`Array.from(document.querySelectorAll(${JSON.stringify(roster)}), row => row.dataset.session)`);
  await wide.js(`document.getElementById('draft').focus()`);
  await wide.press('ArrowDown', 1);
  await wide.wait(`${active}?.dataset.session !== ${JSON.stringify(before)}`);
  assert.deepEqual(await wide.js(`(() => {
    const ids = Array.from(document.querySelectorAll(${JSON.stringify(roster)}), row => row.dataset.session);
    const now = document.querySelector(${JSON.stringify(roster + '[aria-current=true]')}).dataset.session;
    return {now, want: ids[(ids.indexOf(${JSON.stringify(before)}) + 1) % ids.length]};
  })()`).then(pair => pair.now === pair.want), true,
  'Alt+Down takes the next session the list ranks, from the composer itself');
  await wide.press('ArrowUp', 1);
  await wide.wait(`${active}?.dataset.session === ${JSON.stringify(before)}`);
  assert.equal(await wide.js('document.activeElement.id'), 'draft',
    'and the caret stays in the prompt it was written in');

  // One step past the last session wraps to the first, which is where a person
  // is needed fastest: the list is the owner's own rank.
  await wide.js(`document.querySelectorAll(${JSON.stringify(roster)})[document.querySelectorAll(${JSON.stringify(roster)}).length - 1].click()`);
  await wide.wait(`${active}?.dataset.session === ${JSON.stringify(ranked[ranked.length - 1])}`);
  await wide.press('ArrowDown', 1);
  await wide.wait(`${active}?.dataset.session === ${JSON.stringify(ranked[0])}`);
  assert.equal(await wide.js(active + '.dataset.session'), ranked[0],
    'the step past the last session lands on the first, so it wraps to what needs a person most');

  // Ctrl+Shift+arrow is the same step where the page is not taking a field's
  // keys: a draft keeps it for choosing words.
  await wide.js(`document.getElementById('draft').focus()`);
  await wide.press('ArrowRight', 10, 'ArrowRight');
  await wide.press('ArrowLeft', 10, 'ArrowLeft');
  assert.equal(await wide.js(active + '.dataset.session'), ranked[0],
    'a draft keeps Ctrl+Shift+arrow for its own words');
  await wide.js(`document.getElementById('transcript').focus({preventScroll:true})`);
  await wide.press('ArrowRight', 10, 'ArrowRight');
  await wide.wait(`${active}?.dataset.session !== ${JSON.stringify(ranked[0])}`);
  assert.equal(await wide.js(active + '.dataset.session'), ranked[1],
    'and the page takes it as the step to the next session');

  await wide.press('/', 0, 'Slash');
  assert.equal(await wide.js('document.activeElement.id'), 'draft', 'a bare slash puts the caret in the prompt');
  await fill(wide, 'draft', '');
  await wide.js(`document.getElementById('draft').setSelectionRange(0,0)`);
  await wide.press('ArrowUp', 0, 'ArrowUp');
  await wide.wait(paletteOpen);
  assert.equal(await wide.js(`document.getElementById('palette-heading').textContent.startsWith('recall')`), true,
    'up in an empty prompt asks for a prompt written before');
  await wide.click('#palette-close');
  await wide.wait(`!(${paletteOpen})`);
  await wide.close();

  // ── A horizontal swipe, on a touch-emulated narrow page of its own ──
  stage = 'swipe';
  const touch = await page(address, true);
  await call('Emulation.setTouchEmulationEnabled', {enabled:true, maxTouchPoints:5}, touch.sessionId);
  await touch.wait(online);
  await touch.wait(`document.querySelector(${JSON.stringify(roster)})`);
  await checkViewport(touch);
  assert.equal(await touch.js(view('conversation')), true,
    'a phone opening a bare address opens on the composer');
  await touch.click('#back');
  await touch.wait(`${view('roster')} && ${visible('sidebar')}`);
  const order = await touch.js(`Array.from(document.querySelectorAll(${JSON.stringify(roster)}), row => row.dataset.session)`);
  const at = order.indexOf(first);
  assert.ok(at >= 0 && order.length >= 3, 'the sessions a swipe can reach');
  const nextId = order[(at + 1) % order.length];
  const nameOf = id => touch.js(`document.querySelector('#roster .row[data-session=${JSON.stringify(id)}] .title').textContent`);
  const nowShowing = `${active}?.dataset.session`;
  await touch.click(`#roster .row[data-session=${JSON.stringify(first)}]`);
  await touch.wait(`${nowShowing} === ${JSON.stringify(first)}`);
  await touch.wait(`document.activeElement.id === 'transcript'`);

  await fill(touch, 'draft', 'a draft that outlives a swipe');
  await touch.wait(`document.getElementById('draft').value === 'a draft that outlives a swipe'`);
  // A touch keyboard's return key breaks the line; only the button sends.
  assert.equal(await touch.js(`matchMedia('(pointer: coarse)').matches`), true, 'the touch page is a coarse pointer');
  await touch.js(`document.getElementById('draft').focus()`);
  // The composer takes an Enter it sends on, so whether it sent is known the
  // moment the key lands, with no wait for the draft to clear.
  await touch.js(`addEventListener('keydown', event => { if (event.key === 'Enter') window.enterTaken = event.defaultPrevented; }, {once: true})`);
  await touch.press('Enter', 0, 'Enter');
  assert.equal(await touch.js(`window.enterTaken`), false, 'return on a touch keyboard sends nothing');
  assert.equal(await touch.js(`document.getElementById('draft').value`), 'a draft that outlives a swipe',
    'return on a touch keyboard keeps the draft');

  await touch.touch({type:'touchStart', x:330, y:320});
  await touch.touch({type:'touchMove', x:300, y:320});
  await touch.touch({type:'touchMove', x:250, y:320});
  assert.deepEqual(await touch.js(`(() => {
    const peek = document.getElementById('swipe-peek');
    return {
      shown: !peek.hidden && peek.checkVisibility(),
      name: peek.querySelector('.swipe-name').textContent,
      side: peek.dataset.side,
      inside: document.getElementById('viewport-wrap').contains(peek),
      narrow: document.documentElement.scrollWidth === innerWidth,
      still: getComputedStyle(peek).pointerEvents,
    };
  })()`), {shown:true, name: await nameOf(nextId), side:'right', inside:true, narrow:true, still:'none'},
  'a drag names the session it is heading for, in the wrap, and widens nothing');
  await touch.touch({type:'touchMove', x:100, y:320});
  await touch.touch({type:'touchEnd'});
  await touch.wait(`${nowShowing} === ${JSON.stringify(nextId)}`);
  assert.equal(await touch.js(`document.getElementById('swipe-peek').hidden`), true,
    'the peek goes with the gesture that showed it');
  assert.equal(await touch.js(titleNames), true, 'the conversation the swipe landed on names itself');

  await touch.touch({type:'touchStart', x:60, y:320});
  for (const x of [120, 200, 300, 360]) await touch.touch({type:'touchMove', x, y:320});
  await touch.touch({type:'touchEnd'});
  await touch.wait(`${nowShowing} === ${JSON.stringify(first)}`);
  assert.equal(await touch.js(`document.getElementById('draft').value`), 'a draft that outlives a swipe',
    'a draft survives the round trip through the session next to it');

  const pannable = await touch.js(`(() => {
    const pre = document.querySelector('#blocks .md pre');
    if (!pre) return null;
    pre.style.whiteSpace = 'pre';
    pre.textContent = 'x'.repeat(4000);
    pre.scrollIntoView({block:'center'});
    const box = pre.getBoundingClientRect();
    return {x: Math.round(box.left + Math.min(box.width - 8, 60)), y: Math.round(box.top + box.height / 2),
      over: pre.scrollWidth - pre.clientWidth};
  })()`);
  assert.ok(pannable !== null && pannable.over > 1000, "a line too long to fit is the pre's own to pan");
  await touch.touch({type:'touchStart', x:pannable.x, y:pannable.y});
  for (const x of [pannable.x - 40, pannable.x - 120, pannable.x - 220]) await touch.touch({type:'touchMove', x, y:pannable.y});
  await touch.touch({type:'touchEnd'});
  await touch.js('new Promise(settle => setTimeout(settle, 300))');
  assert.equal(await touch.js(nowShowing), first, 'a drag inside a line that pans sideways is the line\'s, not the page\'s');

  // A row at the edge that no sideways scroller reaches: a drag over one is
  // that scroller's to pan, and its overscroll the browser's.
  const edgeY = await touch.js(`(() => {
    const frame = document.getElementById('transcript').getBoundingClientRect();
    for (let y = Math.ceil(frame.top) + 8; y < frame.bottom - 8; y += 8) {
      if (!document.elementFromPoint(8, y)?.closest('pre, .table-scroll')) return y;
    }
    return null;
  })()`);
  assert.ok(edgeY !== null, 'some row of the edge is the page\'s own');
  await touch.touch({type:'touchStart', x:8, y:edgeY});
  await touch.touch({type:'touchMove', x:60, y:edgeY});
  await touch.touch({type:'touchMove', x:160, y:edgeY});
  assert.equal(await touch.js(`document.getElementById('swipe-peek').hidden`), true,
    'a drag from the very edge belongs to the OS, so no session is named');
  await touch.touch({type:'touchEnd'});
  await touch.js('new Promise(settle => setTimeout(settle, 300))');
  assert.equal(await touch.js(nowShowing), first, 'a swipe that starts at the edge turns nothing');
  await checkViewport(touch);
  await touch.close();

  // ── A home screen opens `?new`: the composer, the caret, and the word gone ──
  stage = 'home screen open';
  const start = await page(`${address}?new`, true);
  await start.wait(online);
  await start.wait(`document.querySelector(${JSON.stringify(roster)})`);
  assert.deepEqual(await start.js(`({
    view: document.getElementById('app').dataset.view,
    chosen: document.querySelector(${JSON.stringify(roster + '[aria-current=true]')}) !== null,
    caret: document.activeElement.id,
    search: location.search,
  })`), {view: 'conversation', chosen: false, caret: 'draft', search: ''},
  "a home screen's `?new` opens the composer with the caret there, and the address keeps no `new`");
  await start.close();

  assert.deepEqual(errors,[]);
  assert.equal(count, 23, 'the fixture answered every request the page made, and none twice');
  console.log(`Chromium workflow passed; ${count} local provider requests, Wasm ${bytes.byteLength} bytes.`);
} catch (error) {
  const key = address ? new URL(address).pathname : '';
  // What a run prints is the page's, not the machine it ran on: the address
  // a room is under, and where the person's own directory is.
  const redact = text => text
    .replaceAll(key || '@__never__@', '[private path]')
    .replaceAll(homedir(), '~');
  const named = child => [basename(child.spawnargs[0]), ...child.spawnargs.slice(1, 3)].join(' ');

  console.error(stage + ": " + redact(error.message));
  for (const [child, kept] of said) {
    const text = redact(kept.join('')).trim();

    if (text !== '') console.error(`${named(child)}: ${text}`);
  }
  process.exitCode = 1;
} finally {
  for (const socket of held) socket.destroy();
  for (const server of servers) { server.closeAllConnections(); server.close(); }
  const ends = children.map(child => child.exitCode !== null || child.signalCode !== null ? Promise.resolve() : once(child,'exit'));
  for (const child of children.reverse()) child.kill('SIGTERM');
  const hard = setTimeout(() => { for (const child of children) child.kill('SIGKILL'); }, 1500);
  await Promise.all(ends);
  clearTimeout(hard);
  // A browser still writing its profile as it dies can leave a directory the
  // sweep finds not empty yet: the scratch tree is the sweep's, not the
  // browser's last word.
  await fs.rm(root,{force:true,recursive:true,maxRetries:10,retryDelay:100});
}
