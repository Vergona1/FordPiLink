// A page for Node.js that `page.js` runs in, and what it has to do there.
const went = [], heard = {};
const element = tag => ({
  tagName: tag, style: {}, children: [], isConnected: false,
  setAttribute() {}, hasAttribute() { return false; }, attachShadow() { return this; },
  append(...all) { for (const e of all) { e.isConnected = true; this.children.push(e); } },
  addEventListener(what, act) { this[what] = act; },
});
const window = globalThis;
window.top = window;
globalThis.location = { assign: u => went.push(u), reload: () => went.push('reload') };
globalThis.CSS = { escape: s => s };
globalThis.CSSStyleSheet = class { replaceSync() {} };
globalThis.MutationObserver = class { observe() {} };
globalThis.addEventListener = (what, act) => { heard[what] = act; };
globalThis.scrollY = 0;
globalThis.document = {
  adoptedStyleSheets: [], baseURI: 'https://starlink.com/account',
  documentElement: element('HTML'), createElement: element,
  createElementNS: (_, tag) => element(tag),
  querySelector: q => q.includes('"pay"') ? {} : null,
  addEventListener: (what, act) => { heard['document ' + what] = act; },
};
__SCRIPT__
const same = (what, got, want) => {
  if (JSON.stringify(got) !== JSON.stringify(want)) {
    console.error(what, got);
    process.exitCode = 1;
  }
};
same('open', window.open('/bills'), null);
window.open('javascript:alert(1)');
window.open('');
window.open();
same('went', went.splice(0), ['https://starlink.com/bills']);
for (const [target, want] of [['_blank', '_self'], ['other', '_self'], ['pay', 'pay'], ['', '']]) {
  const link = { tagName: 'A', target };
  heard.click({ composedPath: () => [{ tagName: 'SPAN' }, link] });
  same('link ' + target, link.target, want);
  const form = { target };
  heard.submit({ target: form });
  same('form ' + target, form.target, want);
}
heard['document DOMContentLoaded']();
const bar = document.documentElement.children[0];
for (const b of bar.children) { b.click({ stopPropagation() {} }); }
same('buttons', went, ['https://starlink.com/account', 'reload']);
const scroll = y => {
  globalThis.scrollY = y;
  heard.scroll({ target: document });
  return bar.style.opacity;
};
same('down', scroll(300), '0');
same('up', scroll(200), '1');
