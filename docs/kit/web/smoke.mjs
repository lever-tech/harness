import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once, setMaxListeners } from 'node:events';
import { watch } from 'node:fs';
import * as fs from 'node:fs/promises';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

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
const roster = '#roster button';
const active = `document.querySelector(${JSON.stringify(roster + '[aria-current=true]')})`;
const allow = '#approval-controls [data-answer=allow]';
const view = pane => `document.getElementById('app').dataset.view === ${JSON.stringify(pane)}`;
const formOpen = 'document.getElementById("create-panel").open';
const createMarker = glyph => `getComputedStyle(document.getElementById('create-toggle'), '::marker').content.includes(${JSON.stringify(glyph)})`;
const visible = id => `document.getElementById(${JSON.stringify(id)}).checkVisibility()`;

async function createSession(page) {
  assert.equal(await page.js(formOpen), false);
  assert.equal(await page.js(visible('create-form')), false, 'closed setup is not visible');
  assert.equal(await page.js(createMarker('▸')), true);
  await page.click('#create-toggle');
  await page.wait(`${formOpen} && ${enable('create-submit')}`);
  assert.equal(await page.js(createMarker('▾')), true);
  await page.click('#create-submit');
  await page.wait(`${view('conversation')} && !${formOpen} && ${visible('composer')} && !${active}`);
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
    const send = document.getElementById('send').getBoundingClientRect();
    return !transcript.contains(input) && dock.contains(input) &&
      draft.height >= 44 && send.height >= 44 &&
      draft.top >= frame.top && Math.max(draft.bottom, send.bottom) <= Math.min(frame.bottom, innerHeight);
  })()`), true, 'the composer is visible in the dock below the transcript');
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
        !transcript.contains(document.getElementById('draft')) && dock.top >= frame.bottom - 1,
      draft: shown('draft'), send: shown('send'), stop: shown('stop'),
      phase: shown('phase'), latest: shown('latest'),
    };
  })()`);

  assert.equal(pinned.away, true, 'the reading position is away from the tail');
  assert.equal(pinned.outside, true, 'the dock stands outside and below the transcript');
  assert.equal(pinned.draft, true, 'the draft stays in reach away from the tail');
  assert.equal(pinned.send, true, 'Send stays in reach away from the tail');
  assert.equal(pinned.stop, true, 'Stop stays in reach away from the tail');
  assert.equal(pinned.phase, true, 'the phase stays in reach away from the tail');
  assert.equal(pinned.latest, true, 'the way back to the latest is above the dock');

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
  await fill(page, 'draft', '');
}

async function checkMarkdown(page) {
  assert.equal(await page.js(`(() => {
    const prose = document.querySelector('.prose');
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

async function exercise({direct, viaProxy, drop, finish, finishCall, requests, owner}) {
  const desktop = await direct();
  await desktop.wait(online);
  assert.equal(await desktop.js(visible('connection')), false);
  assert.equal(await desktop.js(visible('composer')), false);
  await createSession(desktop);
  assert.equal(await desktop.js(visible('roster-pane')), true);
  await checkViewport(desktop);
  assert.equal(await desktop.js(`document.querySelectorAll(${JSON.stringify(roster)}).length`), 0);
  await fill(desktop, 'draft', 'A single handheld prompt');
  await desktop.wait(enable('send'));
  await desktop.click('#send');
  await desktop.wait(contains('blocks', 'First fixture chunk.'));
  await checkComposer(desktop);
  await checkMarkdown(desktop);
  assert.equal(await desktop.js(`(() => {
    const reasoning = document.querySelector('.block[data-kind="thought"] details');
    return !reasoning.open && reasoning.querySelector('summary').textContent === 'thinking · First reasoning line.' &&
      reasoning.querySelector('pre').textContent.includes('Second reasoning line.');
  })()`), true, 'reasoning has a stable one-line preview without losing its full text');
  await checkViewport(desktop);
  await checkPinned(desktop);

  let mobile = await viaProxy();
  await mobile.wait(online);
  await mobile.wait(`document.querySelector(${JSON.stringify(roster)})`);
  assert.equal(await mobile.js(visible('roster-pane')), true);
  assert.equal(await mobile.js(visible('conversation-pane')), false);
  await mobile.click(roster);
  await mobile.wait(`${active} && document.activeElement.id === 'conversation-heading'`);
  assert.equal(await mobile.js("document.title === document.getElementById('conversation-heading').textContent + ' · lh'"), true);
  assert.equal(await mobile.js(visible('roster-pane')), false);
  await checkViewport(mobile);
  const first = await mobile.js(active + '.dataset.session');
  await mobile.wait(contains('blocks', 'First fixture chunk.'));
  await checkPinned(mobile);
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
  await mobile.wait("document.activeElement.id === 'conversation-heading'");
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
  assert.equal(await mobile.js(`getComputedStyle(document.querySelector('.block[data-kind="call"][data-active="true"] summary'), '::after').animationName`), 'progress-turn');
  assert.equal(await mobile.js(`getComputedStyle(document.getElementById('phase'), '::before').animationName`), 'progress-turn');
  await mobile.js(`(() => {
    const transcript = document.getElementById('transcript');
    transcript.scrollTop = 80;
    transcript.dispatchEvent(new Event('scroll'));
  })()`);
  await mobile.wait(`${visible('latest')} && document.getElementById('transcript').scrollTop === 80`);
  finishCall();
  await mobile.wait(contains('approval-arguments', 'printf approved'));
  await mobile.wait(contains('latest', 'Review approval'));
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
  for (const id of ['approval-tool', 'approval-arguments', 'approval-why']) {
    assert.equal(await mobile.js(visible(id)), true);
  }
  assert.equal(await mobile.js(`(() => {
    const stop = document.getElementById('stop');
    return document.getElementById('transcript').contains(document.getElementById('approval')) &&
      !document.getElementById('approval').contains(stop) &&
      document.getElementById('dock').contains(stop) && stop.checkVisibility() &&
      stop.closest('form') === null;
  })()`), true, 'the consent details stay in the transcript and Stop stays reachable in the dock');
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
  await fill(mobile, 'draft', 'quiet');
  await fill(mobile, 'draft', '');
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
  assert.equal(await mobile.js('document.activeElement.id'), 'transcript',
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

  await fill(mobile, 'draft', 'Stop this turn');
  await mobile.wait(enable('send'));
  await mobile.click('#send');
  await mobile.wait(contains('blocks', 'Still running until stopped.'));
  await mobile.wait(enable('stop'));
  await mobile.click('#stop');
  await mobile.wait(contains('blocks', 'cancelled'));
  await mobile.wait('document.getElementById("stop").hidden && document.getElementById("phase").hidden');
  assert.equal(requests(),4);
  await checkDraftBounds(mobile);
  await checkLocalRecovery(mobile, owner);
  await mobile.close();
  assert.equal(requests(),19);
}

async function checkDraftBounds(page) {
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

  // Seed saved sessions so the roster remains a way back to every draft.
  for (let index = 0; index < 15; index += 1) {
    await page.click('#back');
    await createSession(page);
    await fill(page, 'draft', 'Seed ' + index);
    await page.wait(enable('send'));
    await page.click('#send');
    await page.wait(contains('blocks', 'Seed reply.'));
  }
  const ids = await page.js(`Array.from(document.querySelectorAll(${JSON.stringify(roster)}), row => row.dataset.session)`);
  assert.equal(ids.length, 17);
  const choose = async id => {
    await page.click('#back');
    const selector = `${roster}[data-session=${JSON.stringify(id)}]`;
    await page.click(selector);
    await page.wait(`document.querySelector(${JSON.stringify(selector)}).getAttribute('aria-current') === 'true'`);
  };
  for (const id of ids.slice(0,16)) {
    await choose(id);
    await fill(page, 'draft', 'Unsent ' + id);
    assert.equal(await page.js('document.getElementById("draft").value'), 'Unsent ' + id);
  }
  await choose(ids[16]);
  await page.wait(contains('draft-limit', '16 sessions hold drafts.'));
  assert.equal(await page.js('document.getElementById("draft").readOnly'), true);
  await choose(ids[0]);
  assert.equal(await page.js('document.getElementById("draft").value'), 'Unsent ' + ids[0]);
  await fill(page, 'draft', '');
  await choose(ids[16]);
  assert.equal(await page.js('document.getElementById("draft").readOnly'), false);
  await fill(page, 'draft', 'A freed slot');
  assert.equal(await page.js('document.getElementById("draft").value'), 'A freed slot');
}

// A session that leaves the list takes its row, not its draft: the text is
// held in the page under the id it had, and comes back with it. A deleted
// session has no id to return to, so its text is the person's to copy or
// discard, and a session nothing was sent to has no row and still a way back.
async function checkLocalRecovery(page, owner) {
  const heldText = `document.querySelector('#recovery-items [data-kind="draft"] .held-text')?.textContent ?? null`;
  const heldSession = `document.querySelector('#recovery-items [data-kind="draft"] .held-session')?.textContent ?? null`;
  const openShown = `document.querySelectorAll('#recovery-items [data-kind="draft"] button[data-act=open]:not([hidden])').length`;
  const listed = id => `document.querySelector(${JSON.stringify(roster + '[data-session=' + JSON.stringify(id) + ']')})`;
  const ids = await page.js(`Array.from(document.querySelectorAll(${JSON.stringify(roster)}), row => row.dataset.session)`);
  const back = async () => {
    if (await page.js(view('conversation'))) await page.click('#back');
  };
  const choose = async id => {
    await back();
    await page.click(`${roster}[data-session=${JSON.stringify(id)}]`);
    await page.wait(`${active}?.dataset.session === ${JSON.stringify(id)}`);
  };
  const seeded = [];

  for (const id of ids) {
    await choose(id);

    const value = await page.js('document.getElementById("draft").value');

    if (value !== '') seeded.push({ id, value });
  }

  assert.ok(seeded.length >= 2, 'the drafts above are still in their sessions');

  const [kept, gone] = seeded;

  // Put away: out of the list and back with the draft it had, under its id.
  await choose(kept.id);
  await owner('archive', kept.id);
  await page.wait(`${view('roster')} && ${visible('recovery')}`);
  assert.equal(await page.js(heldSession), kept.id, 'the held draft keeps the id the session had');
  assert.equal(await page.js(heldText), kept.value);
  assert.equal(await page.js(openShown), 0, 'a session the list does not hold is none to open');
  await owner('restore', kept.id);
  await page.wait(listed(kept.id));
  await choose(kept.id);
  assert.equal(await page.js('document.getElementById("draft").value'), kept.value);

  // Deleted: no id to return to, and the text is still the person's.
  await choose(gone.id);
  await owner('delete', gone.id);
  await page.wait(`${view('roster')} && ${visible('recovery')}`);
  assert.equal(await page.js(heldText), gone.value);
  assert.equal(await page.js(openShown), 0);
  await page.click('#recovery-items [data-kind="draft"] button[data-act=copy]');
  await page.wait(`/(copied|selected)/i.test(document.getElementById('transport').textContent)`);
  await page.click('#recovery-items [data-kind="draft"] button[data-act=discard]');
  await page.wait(`!${visible('recovery')}`);

  // A session nothing was sent to is in no list, and its draft is the way back.
  await back();
  await createSession(page);
  await fill(page, 'draft', 'Created but not sent');
  await page.wait(enable('send'));
  await page.click('#back');
  await page.wait(`${visible('recovery')} && ${openShown} === 1`);
  await page.click('#recovery-items [data-kind="draft"] button[data-act=open]');
  await page.wait(`${view('conversation')} && document.getElementById('draft').value === 'Created but not sent'`);
  await page.click('#back');
  await page.click('#recovery-items [data-kind="draft"] button[data-act=discard]');
  await page.wait(`!${visible('recovery')}`);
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
const cutoff = AbortSignal.timeout(35000);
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
      model:{id:'fixture',provider:{endpoint:`http://127.0.0.1:${provider}/v1/chat/completions`,allow_http:true,api_key_command:'echo fixture',wire:'chat_completions'}},
      // A launcher is one word a line, so /bin/sh takes the call as its script.
      shells:{shell:'printf "/bin/sh\\n-c\\n"'}, policy:{shell:['ask .*']},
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
  run(resolve(binary), ['daemon', ...common,'--rest','0'], 'ignore', env);
  try { await bounded(ready); } finally { dir.close(); }
  stage = "bridge address";
  const bridge = run(resolve(binary), ['serve', ...common, '--listen','127.0.0.1:0'], ['ignore','pipe','ignore'], env);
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
  await rootPage.arrayBuffer();
  const wasm = await bounded(fetch(new URL('web.wasm', address)));
  assert.equal(wasm.headers.get('content-type'), 'application/wasm');
  const bytes = await wasm.arrayBuffer();
  assert.equal(new Uint8Array(bytes)[1], 97);
  assert.equal((await bounded(fetch(new URL('/web.wasm', address)))).status, 404);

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
    const wait = async condition => js(`new Promise((resolve, reject) => {
      const timer = setTimeout(() => { observer.disconnect(); reject(Error('waiting for ${condition.replaceAll('`','').replaceAll("'",'')}; ' + ['connection','transport','notice'].map(id=>document.getElementById(id)?.textContent).join(' | '))); }, 8000);
      const check = () => {if (${condition}) { clearTimeout(timer); observer.disconnect(); resolve(true); }};
      const observer = new MutationObserver(check);
      observer.observe(document,{subtree:true,childList:true,attributes:true,characterData:true});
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
      await call('Input.dispatchMouseEvent',{type:'mousePressed',...position,button:'left',clickCount:1},sessionId);
      await call('Input.dispatchMouseEvent',{type:'mouseReleased',...position,button:'left',clickCount:1},sessionId);
    };
    return {js,wait,click,type:text=>call('Input.insertText',{text},sessionId),close:()=>call('Target.closeTarget',{targetId})};
  };
  await exercise({
    direct:() => page(address,false), viaProxy:() => page(`http://127.0.0.1:${proxy}/workspace/`,true),
    owner: async (command, id) => {
      const child = run(resolve(binary), [command, ...common, id], 'ignore', env);
      const [code] = await once(child, 'exit');
      assert.equal(code, 0, `${command} ${id} exited ${code}`);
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
  assert.deepEqual(errors,[]);
  console.log(`Chromium workflow passed; ${count} local provider requests, Wasm ${bytes.byteLength} bytes.`);
} catch (error) {
  const key = address ? new URL(address).pathname : '';
  const report = error.message.replaceAll(key || '@__never__@', '[private path]');
  console.error(stage + ": " + report);
  process.exitCode = 1;
} finally {
  for (const socket of held) socket.destroy();
  for (const server of servers) { server.closeAllConnections(); server.close(); }
  const ends = children.map(child => child.exitCode !== null || child.signalCode !== null ? Promise.resolve() : once(child,'exit'));
  for (const child of children.reverse()) child.kill('SIGTERM');
  const hard = setTimeout(() => { for (const child of children) child.kill('SIGKILL'); }, 1500);
  await Promise.all(ends);
  clearTimeout(hard);
  await fs.rm(root,{force:true,recursive:true});
}
