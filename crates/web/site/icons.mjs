// Monochrome 14px icons on the mark's own geometry: 1.5px strokes, square
// caps and miter joins, so none of them reads as a curve.
//
// Only the fold's chevron is built here. The page's controls carry their
// icons inline in `index.html`, beside the label each one belongs to.

const SVG_NS = 'http://www.w3.org/2000/svg';

const PATHS = {
  twist: 'M5.5 3.5L9 7l-3.5 3.5',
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
