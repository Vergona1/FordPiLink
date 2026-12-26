// Runs in every page of the Starlink account window before the page itself.
(() => {
  addEventListener('contextmenu', e => e.preventDefault(), true);
  try {
    const sheet = new CSSStyleSheet();
    // Targets for a finger, and letters that do not get smaller than the text around.
    sheet.replaceSync(`
      * { cursor: none !important }
      button, [role=button], select, textarea,
      input:not([type=checkbox]):not([type=radio]):not([type=range]):not([type=hidden]) {
        min-height: 44px }
      input, select, textarea { font-size: max(16px, 1em) }`);
    document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
  } catch (e) {}
  // A frame inside the page (a payment, a captcha) keeps its ways.
  if (window.top !== window) { return; }

  // There is one window. What would open another one opens here instead.
  const here = target => !target || /^_(self|top|parent)$/i.test(target)
    || document.querySelector(`iframe[name="${CSS.escape(target)}"]`) !== null;
  window.open = url => {
    if (!url) { return null; }
    try {
      const to = new URL(url, document.baseURI);
      if (to.protocol === 'https:') { location.assign(to.href); }
    } catch (e) {}
    return null;
  };
  addEventListener('click', e => {
    const link = e.composedPath().find(n => n.tagName === 'A' || n.tagName === 'AREA');
    if (link && !here(link.target)) { link.target = '_self'; }
  }, true);
  addEventListener('submit', e => {
    if (!here(e.target.target)) { e.target.target = '_self'; }
  }, true);

  // Two buttons at the right edge: the start page, and load again.
  const SIGNS = {
    'Start page': ['M4 11 12 4l8 7', 'M6 10v9h12v-9'],
    'Load again': ['M19 12a7 7 0 1 1-2.2-5.1', 'M19 4v4.5h-4.5'],
  };
  const make = (tag, attrs) => {
    const e = document.createElementNS('http://www.w3.org/2000/svg', tag);
    for (const [name, value] of Object.entries(attrs)) { e.setAttribute(name, value); }
    return e;
  };
  const button = (label, act) => {
    const b = document.createElement('button');
    b.setAttribute('aria-label', label);
    const svg = make('svg', { viewBox: '0 0 24 24', width: '28', height: '28', fill: 'none',
      stroke: 'currentColor', 'stroke-width': '2', 'stroke-linecap': 'round',
      'stroke-linejoin': 'round' });
    for (const d of SIGNS[label]) { svg.append(make('path', { d })); }
    b.append(svg);
    b.addEventListener('click', e => { e.stopPropagation(); act(); });
    return b;
  };
  const bar = document.createElement('div');
  Object.assign(bar.style, { position: 'fixed', right: '10px', top: '50%', zIndex: '2147483647',
    transform: 'translateY(-50%)', transition: 'opacity .2s', borderRadius: '30px',
    background: 'rgba(28, 30, 32, .92)', boxShadow: '0 0 0 1px rgba(255, 255, 255, .28)' });
  const inside = bar.attachShadow({ mode: 'closed' });
  try {
    const sheet = new CSSStyleSheet();
    // On a slow link only the button itself can say that it was touched.
    sheet.replaceSync(`
      button { display: block; width: 60px; height: 60px; padding: 16px; border: 0;
        border-radius: 30px; background: transparent; color: #fff; cursor: none;
        outline: none; -webkit-tap-highlight-color: transparent }
      button:active { background: rgba(255, 255, 255, .22) }`);
    inside.adoptedStyleSheets = [sheet];
  } catch (e) {}
  inside.append(
    button('Start page', () => location.assign(__CARLINK_HOME__)),
    button('Load again', () => location.reload()));
  const show = on => {
    bar.style.opacity = on ? '1' : '0';
    bar.style.pointerEvents = on ? 'auto' : 'none';
  };
  // Away while one reads on, there again on the way back.
  const seen = new WeakMap();
  addEventListener('scroll', e => {
    const at = e.target === document ? scrollY : e.target.scrollTop ?? 0;
    const before = seen.get(e.target) ?? 0;
    if (Math.abs(at - before) < 6) { return; }
    seen.set(e.target, at);
    show(at < before || at <= 0);
  }, { capture: true, passive: true });
  const put = () => {
    const root = document.documentElement;
    if (root && !bar.isConnected && !root.hasAttribute('data-carlink')) { root.append(bar); }
  };
  document.addEventListener('DOMContentLoaded', () => {
    put();
    // A site that draws itself anew may take it away.
    new MutationObserver(put).observe(document.documentElement, { childList: true });
  });
})();
