// The picture alone on the whole screen, for videos and for Shorts.
//
// The document goes full screen, not a player: it is never taken out of the page,
// so the next video, the next Short and a page change inside the site keep it. Then
// everything is made invisible except the one <video> that shows, and that fills
// the window. This needs no name of the site. Nothing is copied or moved, so the
// picture plays on as it was. The site's own full screen button leads here too.
//
// `stand(true)` has to be called again and again while the car stands. Without it
// there is no full screen, and one that is there ends.
(() => {
  if (window.top !== window || window.__carlinkFull) { return; }

  const MARK = 'data-carlink-full';
  const LEASE_MS = 10000;
  const SHOW_MS = 4000;
  const TICK_MS = 250;
  // Pixels of the screen, as in the style guide.
  const BAR_PX = 148;
  const TAP_PX = 30;
  const SWIPE_PX = 110;

  const pure = {
    // What a page of the site shows, by its address.
    site: path => /^\/shorts\/./.test(path) ? 'short'
      : /^\/(watch|live|embed)(\/|$)/.test(path) ? 'video' : null,
    // What a finger meant that went this far (pixels of the screen).
    gesture: (dx, dy) => {
      const [x, y] = [Math.abs(dx), Math.abs(dy)];
      if (Math.max(x, y) <= TAP_PX) { return 'tap'; }
      if (y < SWIPE_PX || y < x * 1.5) { return null; }
      return dy < 0 ? 'next' : 'previous';
    },
    clock: seconds => {
      const s = Math.max(0, Math.floor(seconds));
      const two = n => String(n).padStart(2, '0');
      const [h, m] = [Math.floor(s / 3600), Math.floor(s / 60) % 60];
      return h ? `${h}:${two(m)}:${two(s % 60)}` : `${m}:${two(s % 60)}`;
    },
    // Where the button to full screen goes: beside an upright picture when there is
    // room, else in the upper right corner of the picture. `null`: it is off the screen.
    spot: (r, w, h, size, gap) => {
      const top = Math.max(r.top, 0);
      const bottom = Math.min(r.bottom, h);
      if (r.width < size * 2 || bottom - top < size + 2 * gap) { return null; }
      if (r.height > r.width && r.left >= size + 2 * gap) {
        return { x: r.left - gap - size, y: bottom - gap - size };
      }
      return { x: Math.min(r.right, w) - gap - size, y: top + gap };
    },
    // Which of the videos is the one that shows. The present one stays unless it has
    // stopped and another one plays.
    choose: list => {
      const area = v => v.width * v.height;
      const largest = of => of.filter(v => v.source && area(v) > 0)
        .sort((a, b) => area(b) - area(a))[0] ?? null;
      const now = list.find(v => v.current && v.source);
      const plays = largest(list.filter(v => v.playing));
      if (now && (now.playing || !plays)) { return now; }
      return plays ?? largest(list);
    },
  };

  const later = ms => new Promise(done => setTimeout(done, ms));
  const kind = () => pure.site(location.pathname);
  const full = () => !!document.fullscreenElement;

  let until = 0;
  let [left, refused] = [false, false];
  let [video, skip, lifted] = [null, null, null];
  let marked = [];
  let misses = 0;
  let ending = false;
  let place = null;
  const standing = () => performance.now() < until;

  // The page.

  const CSS = `
    html[${MARK}] { background: #000 !important; scrollbar-width: none !important;
      touch-action: none !important; overscroll-behavior: none !important; }
    html[${MARK}] * { visibility: hidden !important; }
    html[${MARK}], [${MARK}=path] { transform: none !important; translate: none !important;
      rotate: none !important; scale: none !important; filter: none !important;
      backdrop-filter: none !important; perspective: none !important; opacity: 1 !important;
      clip-path: none !important; mask: none !important; contain: none !important;
      container-type: normal !important; content-visibility: visible !important;
      will-change: auto !important; }
    html[${MARK}] [${MARK}=video] { visibility: visible !important; display: block !important;
      position: fixed !important; inset: 0 !important; width: 100% !important;
      height: 100% !important; min-width: 0 !important; min-height: 0 !important;
      max-width: none !important; max-height: none !important; margin: 0 !important;
      padding: 0 !important; border: 0 !important; border-radius: 0 !important;
      object-fit: contain !important; object-position: 50% 50% !important;
      background: #000 !important; transform: none !important; translate: none !important;
      rotate: none !important; scale: none !important; filter: none !important;
      clip-path: none !important; mask: none !important; opacity: 1 !important;
      z-index: 2147483000 !important; touch-action: none !important;
      transition: none !important; animation: none !important; }
    html[${MARK}] [${MARK}=skip] { visibility: visible !important; opacity: 1 !important;
      position: fixed !important; inset: auto 24px 120px auto !important;
      z-index: 2147483001 !important; }
    html[${MARK}] [${MARK}=skip] * { visibility: visible !important; }`;
  let styled = false;
  const style = () => {
    if (styled) { return; }
    const sheet = new CSSStyleSheet();
    sheet.replaceSync(CSS);
    document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
    styled = true;
  };

  const pick = () => {
    const all = [...(document.fullscreenElement ?? document).querySelectorAll('video')];
    return pure.choose(all.map(v => {
      const { width, height } = v.getBoundingClientRect();
      return { v, width, height, current: v === video, source: !!(v.currentSrc || v.srcObject),
               playing: !v.paused && !v.ended };
    }))?.v ?? null;
  };

  const above = e => {
    const list = [];
    for (let p = e.parentNode; p; p = p.parentNode ?? p.host) {
      if (p instanceof Element && p !== document.documentElement) { list.push(p); }
    }
    return list;
  };

  const unlift = () => {
    lifted?.removeAttribute('popover');
    lifted = null;
  };

  const undress = () => {
    marked.forEach(e => e.removeAttribute(MARK));
    marked = [];
    unlift();
    [video, skip, misses] = [null, null, 0];
    document.documentElement.removeAttribute(MARK);
  };

  // The way past an advertisement is the site's own button, for the finger itself.
  const skipButton = () =>
    [...document.querySelectorAll('button[class*="skip" i]')].find(b => {
      const r = b.getBoundingClientRect();
      return r.width > 20 && r.height > 10 && !b.disabled;
    }) ?? null;

  const dress = () => {
    const [v, s] = [pick(), skipButton()];
    if (!v) { return false; }
    const path = [...above(v), ...(s ? above(s) : [])];
    const wanted = [...new Set([...path, v, ...(s ? [s] : [])])];
    const same = v === video && s === skip && wanted.length === marked.length
      && wanted.every((e, i) => e === marked[i] && e.hasAttribute(MARK));
    if (same) { return true; }
    style();
    if (lifted !== v) { unlift(); }
    marked.forEach(e => e.removeAttribute(MARK));
    marked = wanted;
    path.forEach(e => e.setAttribute(MARK, 'path'));
    s?.setAttribute(MARK, 'skip');
    v.setAttribute(MARK, 'video');
    document.documentElement.setAttribute(MARK, 'page');
    [video, skip] = [v, s];
    return true;
  };

  // The picture is as large as the window, and it is seen.
  const filled = () => {
    if (!video?.isConnected) { return false; }
    const [r, w] = [video.getBoundingClientRect(), host.getBoundingClientRect()];
    const seen = getComputedStyle(video);
    return ['left', 'top', 'right', 'bottom'].every(side => Math.abs(r[side] - w[side]) <= 2)
      && w.width > 0 && seen.visibility === 'visible' && seen.display !== 'none';
  };

  // The second way, when something of the page still holds the picture: the layer
  // above the page.
  const lift = () => {
    if (!video || lifted) { return; }
    try {
      video.setAttribute('popover', 'manual');
      video.showPopover();
      lifted = video;
      raise();
    } catch { video.removeAttribute('popover'); }
  };

  const leave = async () => {
    for (let i = 0; i < 3 && full(); i += 1) {
      try { await document.exitFullscreen(); } catch { break; }
    }
    return !full();
  };

  const settle = async () => {
    for (const second of [false, true]) {
      if (second) { lift(); }
      for (let i = 0; i < 8; i += 1) {
        if (!full()) { return 'refused'; }
        if (dress() && filled()) { wake(); return 'full'; }
        await later(60);
      }
    }
    await leave();
    return 'refused';
  };

  const enter = async () => {
    if (!standing()) { return 'moving'; }
    if (!kind() || !pick()) { return 'none'; }
    if (full()) { return settle(); }
    try {
      // A window that does not answer must not hold up the one who asked.
      const slow = later(3000).then(() => { throw new Error('slow'); });
      await Promise.race([document.documentElement.requestFullscreen(), slow]);
    } catch { return 'refused'; }
    return settle();
  };

  // The site's own button does nothing while the car moves.
  for (const name of ['requestFullscreen', 'webkitRequestFullscreen', 'webkitRequestFullScreen']) {
    const real = Element.prototype[name];
    if (!real) { continue; }
    Element.prototype[name] = function (...args) {
      if (standing()) { return real.apply(this, args); }
      refused = true;
      return Promise.reject(new TypeError('Full screen is off while driving'));
    };
  }

  // The next Short: as a finger would do it, else the site's button, else its key.
  // Each gives back how to undo it, or `null` when it could not be tried.
  const ways = {
    scroll: way => {
      const box = above(video ?? document.body).find(e =>
        e.clientHeight >= innerHeight * 0.5 && e.scrollHeight > e.clientHeight + 40
        && /auto|scroll/.test(getComputedStyle(e).overflowY));
      if (!box) { return null; }
      const was = box.scrollTop;
      box.scrollBy({ top: way * box.clientHeight, behavior: 'instant' });
      return box.scrollTop === was ? null
        : () => box.scrollTo({ top: was, behavior: 'instant' });
    },
    button: way => {
      const name = way > 0 ? 'down' : 'up';
      const button = document.querySelector(`#navigation-button-${name} button`);
      button?.click();
      return button ? () => {} : null;
    },
    key: way => {
      const [key, keyCode] = way > 0 ? ['ArrowDown', 40] : ['ArrowUp', 38];
      for (const type of ['keydown', 'keyup']) {
        document.body.dispatchEvent(new KeyboardEvent(type,
          { key, code: key, keyCode, which: keyCode, bubbles: true, cancelable: true }));
      }
      return () => {};
    },
  };
  const turnOnce = async way => {
    if (!full() || kind() !== 'short') { return false; }
    const was = location.href;
    for (const go of [ways.scroll, ways.button, ways.key]) {
      const undo = go(way);
      for (let i = 0; undo && i < 30; i += 1) {
        if (location.href !== was) { return true; }
        await later(40);
      }
      undo?.();
    }
    return false;
  };
  // A second swipe waits for the first one; more than that is dropped.
  let [turns, turned] = [0, Promise.resolve()];
  const turn = way => {
    if (turns > 1) { return Promise.resolve(false); }
    turns += 1;
    turned = turned.then(() => turnOnce(way)).finally(() => { turns -= 1; });
    return turned;
  };

  const toggle = () => {
    if (!video) { return; }
    if (video.paused || video.ended) { video.play().catch(() => {}); } else { video.pause(); }
  };

  // Our own controls, built without HTML text: the site forbids that.

  const host = document.createElement('div');
  const inside = host.attachShadow({ mode: 'closed' });
  const looks = new CSSStyleSheet();
  looks.replaceSync(`
    * { box-sizing: border-box; margin: 0; padding: 0; }
    .all { position: absolute; inset: 0; pointer-events: none; color: #fff;
      font: 600 34px Inter, sans-serif; user-select: none; }
    button { width: 104px; height: 104px; flex: none; border: 0; border-radius: 52px;
      background: transparent; color: inherit; display: grid; place-items: center;
      pointer-events: auto; touch-action: manipulation; outline: none;
      -webkit-tap-highlight-color: transparent; }
    button:active { background: rgba(255, 255, 255, .18); }
    svg { width: 56px; height: 56px; fill: none; stroke: currentColor; stroke-width: 2;
      stroke-linecap: round; stroke-linejoin: round; }
    .enter { position: absolute; display: none; background: rgba(11, 11, 20, .8);
      border: 1px solid rgba(255, 255, 255, .14); }
    .enter:active { background: rgba(74, 74, 88, .95); }
    .bar { position: absolute; left: ${BAR_PX + 20}px; right: ${BAR_PX + 20}px; bottom: 32px;
      height: 120px; padding: 0 8px; display: flex; align-items: center; gap: 27px;
      border-radius: 60px; background: rgba(11, 11, 20, .8);
      border: 1px solid rgba(255, 255, 255, .14); pointer-events: auto; touch-action: none;
      opacity: 0; visibility: hidden; transition: opacity .2s, visibility .2s; }
    .bar.on { opacity: 1; visibility: visible; }
    .time { font-variant-numeric: tabular-nums; min-width: 2.2em; text-align: center; }
    .line { position: relative; flex: 1; height: 90px; touch-action: none; }
    .line::before, .done { content: ''; position: absolute; left: 0; top: 41px; height: 8px;
      border-radius: 4px; }
    .line::before { width: 100%; background: rgba(255, 255, 255, .3); }
    .done { width: 0; background: #82a6ff; }
    .live .line { visibility: hidden; }`);
  inside.adoptedStyleSheets = [looks];
  const make = (tag, name, parent) => {
    const e = document.createElement(tag);
    e.className = name;
    parent.append(e);
    return e;
  };
  const SIGNS = {
    grow: 'M4 9V4h5M15 4h5v5M20 15v5h-5M9 20H4v-5',
    shrink: 'M9 4v5H4M20 9h-5V4M15 20v-5h5M4 15h5v5',
    play: 'M8 5l11 7-11 7z',
    pause: 'M9 5v14M15 5v14',
  };
  const button = (name, sign, words, parent, act) => {
    const b = make('button', name, parent);
    const NS = 'http://www.w3.org/2000/svg';
    const svg = document.createElementNS(NS, 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    const path = document.createElementNS(NS, 'path');
    svg.append(path);
    b.append(svg);
    const draw = (sign, words) => {
      if (b.ariaLabel === words) { return; }
      path.setAttribute('d', SIGNS[sign]);
      b.ariaLabel = words;
    };
    draw(sign, words);
    b.addEventListener('click', act);
    return { b, draw };
  };
  const all = make('div', 'all', inside);
  const open = button('enter', 'grow', 'Full screen', all, () => { enter(); });
  const bar = make('div', 'bar', all);
  const play = button('play', 'pause', 'Pause', bar, () => { toggle(); wake(); });
  const at = make('div', 'time', bar);
  const line = make('div', 'line', bar);
  const done = make('div', 'done', line);
  const length = make('div', 'time', bar);
  button('leave', 'shrink', 'Close full screen', bar, () => { leave(); });
  // What is tapped here is not for the site.
  for (const type of ['pointerdown', 'pointerup', 'pointermove', 'mousedown', 'mouseup', 'click',
                      'dblclick', 'touchstart', 'touchmove', 'touchend', 'wheel']) {
    all.addEventListener(type, e => e.stopPropagation(), { passive: true });
  }

  let hideAt = 0;
  let sought = null;
  const awake = () => performance.now() < hideAt || sought !== null;
  const paint = () => {
    const on = full() && !!video && awake();
    bar.classList.toggle('on', on);
    if (!on) { return; }
    const ends = Number.isFinite(video.duration) && video.duration > 0;
    const now = sought ?? video.currentTime;
    bar.classList.toggle('live', !ends);
    at.textContent = ends ? pure.clock(now) : 'Live';
    length.textContent = ends ? pure.clock(video.duration) : '';
    done.style.width = ends ? `${Math.min(100, now / video.duration * 100)}%` : '0';
    const stopped = video.paused || video.ended;
    play.draw(stopped ? 'play' : 'pause', stopped ? 'Play' : 'Pause');
  };
  const wake = () => { hideAt = performance.now() + SHOW_MS; paint(); };

  // Lengths inside `all` are pixels of the screen; those of an event are the page's.
  const seekTo = e => {
    const [r, w] = [line.getBoundingClientRect(), all.getBoundingClientRect().width];
    if (!video || !Number.isFinite(video.duration) || !r.width) { return; }
    const part = (e.clientX * w / innerWidth - r.left) / r.width;
    sought = Math.min(1, Math.max(0, part)) * video.duration;
    paint();
  };
  line.addEventListener('pointerdown', e => { line.setPointerCapture(e.pointerId); seekTo(e); });
  line.addEventListener('pointermove', e => { if (sought !== null) { seekTo(e); } });
  line.addEventListener('pointerup', () => {
    if (sought !== null && video) { video.currentTime = sought; }
    sought = null;
    wake();
  });
  line.addEventListener('pointercancel', () => { sought = null; wake(); });

  // Over the page the host is a plain layer. Over a picture that fills the screen it
  // is above everything, whatever element is full screen.
  const HOST = { position: 'fixed', inset: '0', width: '100%', height: '100%', margin: '0',
    padding: '0', border: '0', background: 'transparent', overflow: 'visible', display: 'block',
    visibility: 'visible', 'pointer-events': 'none', 'z-index': '2147483647',
    'max-width': 'none', 'max-height': 'none' };
  for (const [name, value] of Object.entries(HOST)) {
    host.style.setProperty(name, value, 'important');
  }
  const raise = () => {
    try {
      host.setAttribute('popover', 'manual');
      if (host.matches(':popover-open')) { host.hidePopover(); }
      host.showPopover();
    } catch { /* By its order it is above the page at least. */ }
  };
  // Pixels of the screen in one pixel of the host: the page may be enlarged twice.
  const ratio = () => devicePixelRatio * (host.currentCSSZoom ?? 1);
  const attach = () => {
    if (!host.isConnected) { document.documentElement.append(host); }
    const zoom = String(1 / ratio());
    if (all.style.zoom !== zoom) { all.style.zoom = zoom; }
  };

  // The button over the page.
  const offer = () => {
    let spot = null;
    const v = !full() && standing() && kind() ? pick() : null;
    if (v) {
      const [w, one] = [host.getBoundingClientRect(), 1 / ratio()];
      spot = pure.spot(v.getBoundingClientRect(), w.width, w.height, 104 * one, 16 * one);
    }
    const next = spot && `${Math.round(spot.x * ratio())}px ${Math.round(spot.y * ratio())}px`;
    if (next === place) { return; }
    place = next;
    open.b.style.display = spot ? 'grid' : 'none';
    if (spot) { [open.b.style.left, open.b.style.top] = next.split(' '); }
  };

  // Fingers on the picture never reach the site.
  let down = null;
  const finger = e => {
    if (!full() || !video || !e.isTrusted || e.target === host || skip?.contains(e.target)) {
      return;
    }
    e.stopImmediatePropagation();
    if (e.cancelable) { e.preventDefault(); }
    if (e.type === 'pointerdown' && e.isPrimary) { down = [e.clientX, e.clientY]; }
    if (e.type === 'pointercancel') { down = null; }
    if (e.type !== 'pointerup' || !down || !e.isPrimary) { return; }
    const [dx, dy] = [e.clientX - down[0], e.clientY - down[1]];
    const meant = pure.gesture(dx * devicePixelRatio, dy * devicePixelRatio);
    down = null;
    const short = kind() === 'short';
    if (meant === 'tap') {
      if (short) { toggle(); wake(); } else if (awake()) { hideAt = 0; paint(); } else { wake(); }
    } else if (meant && short) {
      turn(meant === 'next' ? 1 : -1);
    }
  };
  for (const type of ['pointerdown', 'pointermove', 'pointerup', 'pointercancel', 'touchstart',
                      'touchmove', 'touchend', 'touchcancel', 'mousedown', 'mousemove', 'mouseup',
                      'click', 'dblclick', 'wheel']) {
    addEventListener(type, finger, { capture: true, passive: false });
  }

  // Leaving takes a moment; it is told once and asked for until it is done.
  const driveOff = () => {
    left ||= !ending;
    ending = true;
    leave();
  };
  const look = () => {
    if (!document.documentElement) { return; }
    attach();
    if (!full()) { offer(); return; }
    if (!standing()) { driveOff(); return; }
    misses = kind() && dress() && filled() ? 0 : misses + 1;
    // A page change or the next Short takes a moment.
    if (misses === 4) { lift(); }
    if (misses >= 20 || (misses > 0 && !kind())) { leave(); }
    paint();
  };
  document.addEventListener('fullscreenchange', () => {
    attach();
    hideAt = 0;
    if (!full()) {
      ending = false;
      undress();
      if (host.matches(':popover-open')) { host.hidePopover(); }
      host.removeAttribute('popover');
      paint();
      offer();
    } else if (standing()) {
      raise();
      dress();
      offer();
      wake();
    } else {
      driveOff();
    }
  }, true);
  document.addEventListener('play', () => { if (full()) { look(); } }, true);
  document.addEventListener('ended', () => { if (full()) { wake(); } }, true);
  addEventListener('scroll', () => { if (!full()) { offer(); } }, { capture: true, passive: true });
  addEventListener('resize', look);
  setInterval(look, TICK_MS);

  Object.defineProperty(window, '__carlinkFull', { value: Object.freeze({
    pure, enter, leave, turn,
    // Renews the leave to fill the screen, or ends it. Says what happened since.
    stand: on => {
      until = on ? performance.now() + LEASE_MS : 0;
      look();
      const said = { left, refused };
      [left, refused] = [false, false];
      return said;
    },
    // For the tests and for the check on the Pi.
    look: () => ({ full: full(), filled: full() && filled(), lifted: !!lifted, kind: kind(),
      standing: standing(), offered: place, awake: awake(), skip: !!skip,
      window: [innerWidth, innerHeight], screen: [screen.width, screen.height],
      picture: video ? [video.videoWidth, video.videoHeight] : null }),
  }) });
})();
