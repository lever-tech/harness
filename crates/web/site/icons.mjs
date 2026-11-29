// Crisp 1.5px square-cap, miter-join monochrome SVG icons matching the 16x16 pixel mark.

const SVG_NS = 'http://www.w3.org/2000/svg';

const SHAPES = {
  copy: [
    ['rect', { x: '4.5', y: '4.5', width: '7', height: '7' }],
    ['path', { d: 'M9.5 4.5V2.5h-7v7h2' }],
  ],
  check: [
    ['path', { d: 'M2.5 7.5l3 3 6-6.5' }],
  ],
  // A straight bar and one left-pointing chevron: square caps and miter
  // joins only, so it reads as the mark's geometry and never as a curve.
  rewind: [
    ['path', { d: 'M4 3.5v7' }],
    ['path', { d: 'M10.5 3.5L6.5 7l4 3.5' }],
  ],
  fold: [
    ['path', { d: 'M5.5 3.5L9 7l-3.5 3.5' }],
  ],
  unfold: [
    ['path', { d: 'M3.5 5.5L7 9l3.5-3.5' }],
  ],
};

export function icon(name) {
  const svg = document.createElementNS(SVG_NS, 'svg');

  svg.setAttribute('class', 'ic');
  svg.setAttribute('viewBox', '0 0 14 14');
  svg.setAttribute('aria-hidden', 'true');

  for (const [tag, attrs] of SHAPES[name] ?? []) {
    const node = document.createElementNS(SVG_NS, tag);

    for (const [k, v] of Object.entries(attrs)) {
      node.setAttribute(k, v);
    }
    svg.append(node);
  }

  return svg;
}

export function flashCheck(button, fallbackName) {
  button.replaceChildren(icon('check'));
  setTimeout(() => {
    button.replaceChildren(icon(fallbackName));
  }, 1100);
}
