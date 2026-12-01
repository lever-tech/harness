// Monochrome 14px icons on the mark's own geometry: 1.5px strokes, square
// caps and miter joins, so none of them reads as a curve.

const SVG_NS = 'http://www.w3.org/2000/svg';

const PATHS = {
  plus: 'M7 2.5v9M2.5 7h9',
  up: 'M7 11.5v-9M3.5 6L7 2.5 10.5 6',
  latest: 'M3.5 4L7 7.5 10.5 4M3 10.5h8',
  stop: 'M4 4h6v6H4z',
  x: 'M3.5 3.5l7 7M10.5 3.5l-7 7',
  check: 'M2.5 7.5l3 3 6-6.5',
  twist: 'M5.5 3.5L9 7l-3.5 3.5',
  prev: 'M8.5 3.5L5 7l3.5 3.5',
  next: 'M5.5 3.5L9 7l-3.5 3.5',
  find: 'M2.5 2.5h6v6h-6zM8.5 8.5l3 3',
  panel: 'M2.5 2.5h9v9h-9zM5.5 2.5v9',
  list: 'M2.5 4h9M2.5 7h9M2.5 10h9',
};

/** The icon `name`, hidden from assistive technology: its control is named. */
export function icon(name) {
  const svg = document.createElementNS(SVG_NS, 'svg');
  const path = document.createElementNS(SVG_NS, 'path');

  svg.setAttribute('class', name === 'twist' ? 'ic twisty' : 'ic');
  svg.setAttribute('viewBox', '0 0 14 14');
  svg.setAttribute('aria-hidden', 'true');
  path.setAttribute('d', PATHS[name] ?? '');
  svg.append(path);

  return svg;
}
