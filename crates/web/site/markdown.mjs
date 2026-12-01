// Safe DOM renderer for `lh_markdown` token streams: zero raw HTML injection.

export const MARKUP_MOST = 16_384;

const ALLOWED = new Set([
  'p', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'blockquote', 'pre', 'code', 'ol', 'ul', 'li',
  'strong', 'em', 'del', 'table', 'thead', 'tbody', 'tr', 'th', 'td', 'a', 'span',
]);

export function httpLink(raw) {
  if (typeof raw !== 'string') return null;

  try {
    const url = new URL(raw);
    const reachable = url.protocol === 'https:' || url.protocol === 'http:' || url.protocol === 'mailto:';

    if (reachable && !url.username && !url.password) {
      return url.href;
    }
  } catch {
    return null;
  }

  return null;
}

function decorateDiff(pre) {
  const text = pre.textContent ?? '';
  const frag = document.createDocumentFragment();
  const lines = text.split('\n');

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    const cls =
      line.startsWith('+') && !line.startsWith('+++') ? 'diff-add'
      : line.startsWith('-') && !line.startsWith('---') ? 'diff-del'
      : line.startsWith('@@') ? 'diff-hdr'
      : '';

    if (cls) {
      const span = document.createElement('span');

      span.className = cls;
      span.textContent = i + 1 < lines.length ? `${line}\n` : line;
      frag.append(span);
    } else {
      frag.append(document.createTextNode(i + 1 < lines.length ? `${line}\n` : line));
    }
  }

  pre.replaceChildren(frag);
}

/**
 * Turn an `lh_markdown` token array into a safe DocumentFragment.
 * `onCopy(text, button)` handles code-block copy clicks.
 */
export function renderMarkdown(tokens, onCopy) {
  const root = document.createDocumentFragment();
  const stack = [root];
  const diffPres = [];

  for (const [op, value, attr] of tokens) {
    const parent = stack.at(-1);

    if (op === 't') {
      parent.append(document.createTextNode(value));
    } else if (op === '-' && stack.length > 1) {
      stack.pop();
    } else if (op === '+' && ALLOWED.has(value)) {
      const url = value === 'a' ? httpLink(attr) : null;
      const node = document.createElement(value === 'a' && url === null ? 'span' : value);

      if (url !== null) {
        node.href = url;
        node.target = '_blank';
        node.rel = 'noreferrer noopener';
      } else if (value === 'a') {
        // Still a link the writer wrote, and one the page will not follow: it
        // keeps a link's look, dotted, so it does not read as prose.
        node.dataset.link = 'off';
      }
      if (value === 'ol' && /^\d{1,9}$/.test(attr ?? '')) {
        node.start = Number(attr);
      }
      if ((value === 'th' || value === 'td') && ['left', 'center', 'right'].includes(attr)) {
        node.dataset.align = attr;
      }

      if (value === 'table') {
        const scroll = document.createElement('div');

        scroll.className = 'table-scroll';
        scroll.tabIndex = 0;
        scroll.setAttribute('role', 'region');
        scroll.setAttribute('aria-label', 'table');
        scroll.append(node);
        parent.append(scroll);
      } else if (value === 'pre') {
        const wrap = document.createElement('div');
        const copy = document.createElement('button');

        wrap.className = 'code-block';
        node.tabIndex = 0;
        node.setAttribute('role', 'region');
        node.setAttribute('aria-label', 'code');
        if (typeof attr === 'string' && attr !== '') {
          const lang = document.createElement('span');

          lang.className = 'code-lang';
          lang.textContent = attr;
          lang.setAttribute('aria-hidden', 'true');
          wrap.append(lang);

          if (attr === 'diff' || attr === 'patch') {
            diffPres.push(node);
          }
        }

        copy.type = 'button';
        copy.className = 'copy-button';
        copy.textContent = 'copy';
        copy.setAttribute('aria-label', 'copy code');
        copy.addEventListener('click', () => {
          onCopy?.(node.textContent ?? '', copy);
        });

        wrap.append(copy, node);
        parent.append(wrap);
      } else {
        parent.append(node);
      }
      stack.push(node);
    } else if (op === 'v' && (value === 'br' || value === 'hr')) {
      parent.append(document.createElement(value));
    }
  }

  for (const pre of diffPres) {
    decorateDiff(pre);
  }

  return root;
}
