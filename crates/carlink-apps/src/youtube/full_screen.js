// The picture alone on the whole screen, for videos and for Shorts.
//
// The window goes over the whole screen, not a player: nothing is taken out of the page,
// so the next video, the next Short and a page change inside the site keep it. The
// Fullscreen API would show "press Esc" over the picture; it is only the second way. Then
// everything is made invisible except the one <video> that shows, and that fills
// the window. This needs no name of the site. Nothing is copied or moved, so the
// picture plays on as it was. The site's own full screen button leads here too.
//
// A Short follows the finger to the next one, and with autoplay on the next one comes
// when it has played to its end, on the normal page as well.
(() => {
  if (window.top !== window || window.__carlinkFull) { return; }

  const MARK = 'data-carlink-full';
  const SHOW_MS = 4000;
  const TICK_MS = 250;
  // Pixels of the screen, as in the style guide.
  const BAR_PX = 148;
  const TAP_PX = 30;
  // A swipe is fast (pixels in a millisecond) and at least this long, or it goes over
  // this part of the picture.
  const SWIPE_PX = 55;
  const FAST = 0.35;
  const FAR = 0.3;
  // The spring of a page that is let go, as in the style guide.
  const SPRING = 2 * Math.PI / 300;
  // A Short that has ended waits so long for the site, and one stays at least so long.
  const END_MS = 150;
  const STAY_MS = 2000;
  // After a swipe on the page the site gets this long to name the Short that is there.
  const SCROLL_MS = 1000;

  const pure = {
    // What a page of the site shows, by its address.
    site: path => /^\/shorts\/./.test(path) ? 'short'
      : /^\/(watch|live|embed)(\/|$)/.test(path) ? 'video' : null,
    // Where a finger leads that went `dy` down in `ms` and left with `speed` (pixels of
    // the screen, in a millisecond): 1 the next Short, -1 the one before, 0 back.
    swipe: (dy, ms, speed, height) => {
      const way = dy < 0 ? 1 : -1;
      const far = Math.abs(dy);
      const fast = -way * (ms <= 300 ? dy / Math.max(ms, 1) : speed);
      if (far >= SWIPE_PX && fast >= FAST) { return way; }
      return far >= height * FAR && fast > -FAST ? way : 0;
    },
    // How long a Short may show nothing, after `n` others that did not either.
    patience: n => Math.min(60000, 10000 * 2 ** n),
    // Where a spring without bounce is after `ms`, from `from` with `speed`, to `to`.
    spring: (from, speed, to, ms) => {
      const away = from - to;
      return to + (away + (speed + SPRING * away) * ms) * Math.exp(-SPRING * ms);
    },
    clock: seconds => {
      const s = Math.max(0, Math.floor(seconds));
      const two = n => String(n).padStart(2, '0');
      const [h, m] = [Math.floor(s / 3600), Math.floor(s / 60) % 60];
      return h ? `${h}:${two(m)}:${two(s % 60)}` : `${m}:${two(s % 60)}`;
    },
    // Where the button to full screen goes: beside an upright picture, from its lower
    // end up, else in the picture, from the upper right corner. It covers nothing of
    // `taken`, or as little as can be, and stays where it is (`now`) while that is free.
    // `null`: the picture is off the screen.
    spot: (r, w, h, size, gap, taken = [], now = null) => {
      const top = Math.max(r.top, 0);
      const bottom = Math.min(r.bottom, h);
      if (r.width < size * 2 || bottom - top < size + 2 * gap) { return null; }
      const covered = ({ x, y }) => taken.reduce((sum, t) => {
        const wide = Math.min(x + size + gap / 2, t.right) - Math.max(x - gap / 2, t.left);
        const high = Math.min(y + size + gap / 2, t.bottom) - Math.max(y - gap / 2, t.top);
        return sum + Math.max(wide, 0) * Math.max(high, 0);
      }, 0);
      if (now && covered(now) === 0) { return now; }
      const spots = [];
      const [low, step] = [bottom - gap - size, size / 4];
      const column = x => {
        for (let y = low; y >= top + gap; y -= step) { spots.push({ x, y }); }
      };
      if (r.height > r.width) {
        if (r.left >= size + 2 * gap) { column(r.left - gap - size); }
        for (let x = r.right + gap; x + size + gap <= w; x += step) { column(x); }
      }
      const left = Math.max(r.left, 0) + gap;
      for (let y = top + gap; y <= low; y += step) {
        for (let x = Math.min(r.right, w) - gap - size; x >= left; x -= step) {
          spots.push({ x, y });
        }
      }
      let [best, least] = [null, Infinity];
      for (const s of spots) {
        const c = covered(s);
        if (c < least) { [best, least] = [s, c]; }
        if (c === 0) { break; }
      }
      return best;
    },
    // Which of the videos is the one that shows. The present one stays unless it has
    // stopped and another one plays. A Short that was scrolled away comes last.
    choose: list => {
      const area = v => v.width * v.height;
      const largest = of => of.filter(v => v.source && area(v) > 0)
        .sort((a, b) => !!a.away - !!b.away || area(b) - area(a))[0] ?? null;
      const now = list.find(v => v.current && v.source);
      const plays = largest(list.filter(v => v.playing));
      if (now && (now.playing || !plays)) { return now; }
      return plays ?? largest(list);
    },
  };

  const later = ms => new Promise(done => setTimeout(done, ms));
  const kind = () => pure.site(location.pathname);

  // Our way to the window (`window.rs`) comes a moment after the page.
  let way = null;
  const askWindow = to => {
    if (window.__carlinkWindow) {
      way = window.__carlinkWindow;
      delete window.__carlinkWindow;
    }
    way?.(to);
  };
  const wide = matchMedia('(display-mode: fullscreen)');
  let [wanted, entering] = [false, null];
  const full = () => wanted && (wide.matches || !!document.fullscreenElement);
  // Asked until it is so. The answer counts, not only what is seen: the window may still
  // be on its way to where it was asked to be before.
  // A newer wish ends an older one.
  let [answer, moves] = [null, 0];
  const move = async (to, ms) => {
    moves += 1;
    const mine = moves;
    const since = performance.now();
    const there = () => answer === to && wide.matches === to;
    answer = null;
    while (mine === moves && !there() && performance.now() - since < ms) {
      askWindow(to ? 'full' : 'page');
      for (let i = 0; i < 6 && !there(); i += 1) { await later(50); }
    }
    return mine === moves && there();
  };

  let [video, skip, lifted] = [null, null, null];
  let marked = [];
  let misses = 0;
  let place = null;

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
      const { top, width, height } = v.getBoundingClientRect();
      const middle = top + height / 2;
      const away = kind() === 'short' && (middle < 0 || middle > innerHeight);
      return { v, width, height, away, current: v === video, source: !!(v.currentSrc || v.srcObject),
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
    shift(0);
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
    wanted = false;
    changed();
    if (document.fullscreenElement) {
      await Promise.race([document.exitFullscreen().catch(() => {}), later(1000)]);
    }
    return move(false, 2000);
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

  const request = Element.prototype.requestFullscreen;
  const fill = async () => {
    if (!kind() || !pick()) { return 'none'; }
    const mine = moves + 1;
    if (!full() && !await move(true, 1500)) {
      // Left again in the meantime.
      if (moves !== mine) { return 'refused'; }
      try {
        // A window that does not answer must not hold up the one who asked.
        const slow = later(2000).then(() => { throw new Error('slow'); });
        await Promise.race([request.call(document.documentElement), slow]);
      } catch { return 'refused'; }
    }
    wanted = true;
    changed();
    return settle();
  };
  const enter = () => {
    entering ??= fill().finally(() => { entering = null; });
    return entering;
  };
  // The site's own button.
  const asked = () => (navigator.userActivation?.isActive ? enter() : Promise.resolve('none'))
    .then(done => { if (done !== 'full') { throw new TypeError('Not allowed'); } });
  for (const name of ['requestFullscreen', 'webkitRequestFullscreen', 'webkitRequestFullScreen']) {
    Element.prototype[name] = asked;
  }

  // The Short that moves with the finger, and the picture of its neighbour.

  let [part, shifted, before] = [0, null, null];
  // Moves the picture by a part of the height of the screen. 0 leaves no trace.
  const shift = to => {
    if (shifted && (to === 0 || shifted !== video)) {
      shifted.style.setProperty('transform', ...before);
      shifted = null;
    }
    if (to !== 0 && video && !shifted) {
      const { style } = video;
      before = [style.getPropertyValue('transform'), style.getPropertyPriority('transform')];
      shifted = video;
    }
    shifted?.style.setProperty('transform', `translateY(${to * 100}%)`, 'important');
    part = to;
    near.style.display = to === 0 ? 'none' : 'block';
    if (to === 0) { near.dataset.way = ''; return; }
    const way = to < 0 ? 1 : -1;
    if (near.dataset.way !== String(way)) {
      near.dataset.way = String(way);
      near.style.backgroundImage = neighbour(way) ?? 'none';
    }
    near.style.transform = `translateY(${(to + way) * 100}%)`;
  };

  // The still picture that the page has for the Short beside this one, if any.
  const neighbour = way => {
    const least = innerHeight * innerHeight * 0.1;
    for (const e of above(video)) {
      const next = way > 0 ? e.nextElementSibling : e.previousElementSibling;
      const [here, there] = [e.getBoundingClientRect(), next?.getBoundingClientRect()];
      if (!there || (there.top - here.top) * way < innerHeight * 0.5) { continue; }
      let [image, largest] = [null, least];
      for (const p of next.querySelectorAll('img, video, [style*="background-image"]')) {
        const { width, height } = p.getBoundingClientRect();
        const url = p.tagName === 'IMG' ? p.currentSrc : p.poster;
        const shows = url ? `url(${JSON.stringify(url)})` : p.style.backgroundImage;
        if (shows && width * height > largest) { [image, largest] = [shows, width * height]; }
      }
      if (image) { return image; }
    }
    return null;
  };

  const frame = () => new Promise(done => {
    // A window that nobody sees gets no pictures.
    const slow = setTimeout(done, 50);
    requestAnimationFrame(() => { clearTimeout(slow); done(); });
  });
  // Lets the picture go to its place, with the speed of the finger. A finger that takes
  // hold of it, or another movement, ends this one.
  let slides = 0;
  const slide = async (to, speed = 0) => {
    slides += 1;
    const [mine, from, since] = [slides, part, performance.now()];
    while (full() && video && !document.hidden) {
      const ms = performance.now() - since;
      const at = pure.spring(from, speed, to, ms);
      if (ms > 500 || Math.abs(at - to) < 0.004) { break; }
      shift(Math.max(-1, Math.min(1, at)));
      await frame();
      if (mine !== slides) { return; }
    }
    shift(full() ? to : 0);
  };

  // The next Short: as a finger would do it, else the site's button, else its key.
  // Each gives back how to undo it and whether it holds, or `null` when it could not
  // be tried.
  const scroller = v => above(v ?? document.body).find(e =>
    e.clientHeight >= innerHeight * 0.5 && e.scrollHeight > e.clientHeight + 40
    && /auto|scroll/.test(getComputedStyle(e).overflowY));
  const snaps = box => getComputedStyle(box).scrollSnapType !== 'none';
  // Where the list comes to, or `null` at its end.
  const room = (box, way) => {
    const end = box.scrollHeight - box.clientHeight;
    const to = Math.max(0, Math.min(end, box.scrollTop + way * box.clientHeight));
    return Math.abs(to - box.scrollTop) < 2 ? null : to;
  };
  const ways = {
    scroll: (way, v) => {
      const box = scroller(v);
      const to = box ? room(box, way) : null;
      if (to === null) { return null; }
      const was = box.scrollTop;
      box.scrollTo({ top: to, behavior: full() ? 'instant' : 'smooth' });
      // An entry without a video, such as an advertisement, may have no address. The
      // list stands on it, not always as far as it was sent.
      const holds = () => snaps(box) && (box.scrollTop - was) * way > box.clientHeight / 2;
      return { undo: () => box.scrollTo({ top: was, behavior: 'instant' }), holds };
    },
    button: way => {
      const name = way > 0 ? 'down' : 'up';
      const button = document.querySelector(`#navigation-button-${name} button`);
      button?.click();
      return button ? {} : null;
    },
    key: way => {
      const [key, keyCode] = way > 0 ? ['ArrowDown', 40] : ['ArrowUp', 38];
      for (const type of ['keydown', 'keyup']) {
        document.body.dispatchEvent(new KeyboardEvent(type,
          { key, code: key, keyCode, which: keyCode, bubbles: true, cancelable: true }));
      }
      return {};
    },
  };
  const source = v => v?.currentSrc || v?.srcObject || null;
  const turnedFrom = was => {
    if (location.href !== was.href) { return true; }
    const v = pick();
    return !!v && !v.paused && !!source(v) && (v !== was.v || source(v) !== was.source);
  };
  const step = async (way, was) => {
    for (const go of [ways.scroll, ways.button, ways.key]) {
      const gone = go(way, was.v);
      // What cannot be undone gets more time: a slow site would turn twice.
      for (let i = 0; gone && i < (gone.undo ? 30 : 75); i += 1) {
        if (turnedFrom(was)) { return true; }
        await later(40);
      }
      if (gone?.holds?.()) { return true; }
      gone?.undo?.();
    }
    return false;
  };
  // The new Short is at its place as soon as it has a picture.
  const arrive = async was => {
    for (let i = 0; full() && i < 40; i += 1) {
      const other = dress() && (video !== was.v || source(video) !== was.source);
      if (other && video.readyState >= 2) { break; }
      await later(40);
    }
    shift(0);
  };
  const turnOnce = async (way, speed, auto) => {
    if (kind() !== 'short') { shift(0); return false; }
    const v = pick();
    const was = { href: location.href, v, source: source(v) };
    const list = scroller(v);
    if (list && snaps(list) && room(list, way) === null) {
      // The last one.
      await slide(0, speed);
      return false;
    }
    if (full()) { await slide(-way, speed); }
    // A call may have come in the meantime, or the site went on by itself.
    const off = auto && (hushed || held || location.href !== was.href);
    if (off || !await step(way, was)) {
      await slide(0);
      return false;
    }
    come();
    here.turned = true;
    if (full()) { await arrive(was); }
    return true;
  };
  // A second swipe waits for the first one; more than that is dropped. Who asks from
  // outside waits `most` ms at the longest: a page that is silent counts as dead.
  let [turns, turned] = [0, Promise.resolve()];
  const turn = (way, most = 60000, speed = 0, auto = false) => {
    if (turns > 1) { return Promise.resolve(false); }
    if (!auto) { hushed = false; }
    turns += 1;
    turned = turned.then(() => turnOnce(way, speed, auto))
      .catch(() => { shift(0); return false; })
      .finally(() => { turns -= 1; });
    return Promise.race([turned, later(most).then(() => false)]);
  };

  // Autoplay of Shorts. What is kept comes with each look of the player at the page;
  // what a finger chose here holds until it is kept.

  let [kept, chosen] = [false, null];
  // A call, the assistant or the car has the sound.
  let held = false;
  // The player was told to pause while a Short was on its way: the new one is silent too.
  let hushed = false;
  // Somebody paused before anything was seen.
  let stopped = false;
  // The Short that is there: since when, how much of it was seen, since when it stands.
  let here = { href: '', at: 0, seen: 0, time: 0, still: 0 };
  // When it ended, and how many showed nothing.
  let [over, blanks] = [null, 0];
  let [going, wentAt] = [false, -1e9];
  let [touchedAt, scrolledAt] = [null, -1e9];
  const unlooped = new Set();

  const goesOn = () => chosen ?? kept;
  // The end of a touch is lost when what it touched has gone.
  const touched = () => touchedAt !== null && performance.now() - touchedAt < 10000;
  const come = () => {
    const now = performance.now();
    here = { href: location.href, at: now, seen: 0, still: now,
             // The last video may stand there for a while yet.
             time: pick()?.currentTime ?? 0 };
    over = null;
    if (!hushed) { stopped = false; }
  };
  // A Short is on its way: nothing plays for a moment, and yet it goes on.
  const coming = () => going || turns > 0 || over !== null
    || (!!here.turned && here.seen === 0 && performance.now() - here.at < 10000);
  const typing = () => {
    let e = document.activeElement;
    while (e?.shadowRoot?.activeElement) { e = e.shadowRoot.activeElement; }
    return !!e && (/^(INPUT|TEXTAREA)$/.test(e.tagName) || e.isContentEditable);
  };
  const start = it => { it.play().catch(() => {}); };
  const quiet = () => held || hushed || stopped;
  // A Short that repeats has no end. All but `v` repeat again; the one that shows does so
  // at once if it has ended, one that was left stays silent.
  const unloop = v => {
    for (const other of unlooped) {
      if (other === v) { continue; }
      // One that repeats never says that it has ended.
      const { ended } = other;
      other.loop = true;
      unlooped.delete(other);
      const shows = !v && kind() === 'short' && other === pick();
      if (ended && shows && !quiet()) { start(other); }
    }
    if (v?.loop) {
      v.loop = false;
      unlooped.add(v);
    }
  };
  const goOn = () => {
    const now = performance.now();
    const short = kind() === 'short';
    if (short && location.href !== here.href) { come(); }
    const v = short ? pick() : null;
    const on = short && goesOn() && !held && !typing();
    unloop(on ? v : null);
    if (v && v.currentTime !== here.time) {
      const seen = v.currentTime - here.time;
      if (seen > 0 && seen < 2) { here.seen += seen; }
      // The site may repeat it by itself.
      const again = v.duration > 2 && here.time > v.duration - 0.6 && v.currentTime < 0.6;
      if (again && here.seen > 1) { over ??= now; }
      [here.time, here.still] = [v.currentTime, now];
    }
    if (!on) {
      over = null;
      here.still = now;
      return;
    }
    if (here.seen >= 1) { blanks = 0; }
    if (v?.ended && here.seen > 0) { over ??= now; }
    if (quiet() || (v?.paused && !v.ended && here.seen > 0)) {
      over = null;
      here.still = now;
    }
    if (touched() || sought !== null || turns > 0) {
      here.still = now;
      return;
    }
    const ended = over !== null && now - over >= END_MS;
    const blank = now - here.still >= pure.patience(blanks);
    if (!(ended || blank) || now - here.at < STAY_MS || now - scrolledAt < SCROLL_MS) {
      return;
    }
    if (!ended) { blanks += 1; }
    [over, here.still, going] = [null, now, true];
    const { href } = location;
    turn(1, 60000, 0, true).then(done => {
      [going, wentAt] = [false, performance.now()];
      // It was the last one, or the site is stuck: it repeats, and is tried again.
      const same = v?.isConnected && location.href === href;
      if (!done && same && v.ended && !quiet()) { start(v); }
    });
  };

  const toggle = () => {
    if (!video) { return; }
    [over, hushed] = [null, false];
    stopped = !(video.paused || video.ended);
    if (stopped) { video.pause(); } else { start(video); }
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
    .near { position: absolute; inset: 0; display: none;
      background: #000 center / contain no-repeat; }
    .back { position: absolute; left: ${BAR_PX + 20}px; top: 24px; display: none; opacity: .7;
      background: rgba(11, 11, 20, .8); border: 1px solid rgba(255, 255, 255, .14);
      transition: opacity .2s; }
    .back:active { background: rgba(74, 74, 88, .95); }
    .full .back { display: grid; }
    .full .bar.on ~ .back { opacity: 1; }
    .auto { width: auto; padding: 0 20px; display: none; grid-auto-flow: column; gap: 20px;
      font: inherit; }
    .short .auto { display: grid; }
    .track { width: 110px; height: 64px; border-radius: 32px; background: rgba(190, 190, 196, .5);
      position: relative; }
    .track::before { content: ''; position: absolute; left: 5px; top: 5px; width: 54px;
      height: 54px; border-radius: 27px; background: #fff; }
    .auto[aria-checked=true] .track { background: #82a6ff; }
    .auto[aria-checked=true] .track::before { left: 51px; background: #0b0b14; }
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
    back: 'M15 5l-7 7 7 7',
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
  const near = make('div', 'near', all);
  const open = button('enter', 'grow', 'Full screen', all, () => { enter(); });
  const bar = make('div', 'bar', all);
  const play = button('play', 'pause', 'Pause', bar, () => { toggle(); wake(); });
  const at = make('div', 'time', bar);
  const line = make('div', 'line', bar);
  const done = make('div', 'done', line);
  const length = make('div', 'time', bar);
  const auto = make('button', 'auto', bar);
  auto.role = 'switch';
  make('span', 'words', auto).textContent = 'Autoplay';
  make('span', 'track', auto);
  auto.addEventListener('click', () => {
    chosen = !goesOn();
    wake();
  });
  // The way out is always there, one tap away.
  button('back', 'back', 'Leave full screen', all, () => { leave(); });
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
    all.classList.toggle('full', full());
    all.classList.toggle('short', kind() === 'short');
    auto.ariaChecked = String(goesOn());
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

  // Where the page has words, or something to tap, that can be seen now.
  const PRESS = 'a, button, input, textarea, select, [role=button], [role=link], [role=slider]';
  const occupied = r => {
    const list = [];
    const add = t => {
      if (t.width > 0 && t.height > 0 && t.bottom > 0 && t.top < innerHeight
          && t.right > 0 && t.left < innerWidth) { list.push(t); }
    };
    const shown = e => e.checkVisibility({ visibilityProperty: true });
    for (const e of document.querySelectorAll(PRESS)) {
      const t = e.getBoundingClientRect();
      // The whole picture may be a link: that is no button.
      const surface = t.width >= r.width * 0.9 && t.height >= r.height * 0.5;
      if (!surface && shown(e)) { add(t); }
    }
    const words = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
    const range = document.createRange();
    while (words.nextNode()) {
      const [text, e] = [words.currentNode, words.currentNode.parentElement];
      if (!text.data.trim()) { continue; }
      const box = e.getBoundingClientRect();
      if (box.top > innerHeight || box.bottom < 0 || !shown(e)) { continue; }
      // A long title is cut off by one of the elements around it.
      let [x0, y0, x1, y1] = [0, 0, innerWidth, innerHeight];
      for (let [p, i] = [e, 0]; p && i < 4; p = p.parentElement, i += 1) {
        const { overflowX, display } = getComputedStyle(p);
        if (overflowX === 'visible' || display === 'inline') { continue; }
        const c = p.getBoundingClientRect();
        [x0, y0] = [Math.max(x0, c.left), Math.max(y0, c.top)];
        [x1, y1] = [Math.min(x1, c.right), Math.min(y1, c.bottom)];
      }
      range.selectNodeContents(text);
      for (const t of range.getClientRects()) {
        const [left, top] = [Math.max(t.left, x0), Math.max(t.top, y0)];
        const [right, bottom] = [Math.min(t.right, x1), Math.min(t.bottom, y1)];
        add({ left, top, right, bottom, width: right - left, height: bottom - top });
      }
    }
    return list;
  };

  // The button over the page. While the page scrolls it goes with the picture, and it is
  // looked where there is room when that has come to rest, and once a second.
  let [slot, seenAt, lookedAt] = [null, '', -1e9];
  const offer = (rests = true) => {
    let spot = null;
    const v = !full() && kind() ? pick() : null;
    if (v) {
      const [w, one, r] = [host.getBoundingClientRect(), 1 / ratio(), v.getBoundingClientRect()];
      const [size, gap] = [104 * one, 16 * one];
      const at = [location.href, r.left, r.top, r.width, r.height, w.width, w.height].join();
      const moved = at !== seenAt;
      spot = slot && { x: r.left + slot.x, y: r.top + slot.y };
      if (rests && (moved || performance.now() - lookedAt > 1000)) {
        [seenAt, lookedAt] = [at, performance.now()];
        const now = moved ? null : spot;
        spot = pure.spot(r, w.width, w.height, size, gap, occupied(r), now);
        slot = spot && { x: spot.x - r.left, y: spot.y - r.top };
      }
      if (spot && (spot.y < 0 || spot.y + size > w.height)) { spot = null; }
    } else {
      [slot, seenAt] = [null, ''];
    }
    const next = spot && `${Math.round(spot.x * ratio())}px ${Math.round(spot.y * ratio())}px`;
    if (next === place) { return; }
    place = next;
    open.b.style.display = spot ? 'grid' : 'none';
    if (spot) { [open.b.style.left, open.b.style.top] = next.split(' '); }
  };

  // A finger anywhere on the page. A list that begins to scroll keeps these events.
  for (const type of ['touchstart', 'touchmove', 'touchend', 'touchcancel']) {
    addEventListener(type, e => {
      if (!e.isTrusted) { return; }
      touchedAt = e.touches.length ? performance.now() : null;
      if (type === 'touchstart') { hushed = false; }
    }, { capture: true, passive: true });
  }

  // Fingers on the picture never reach the site.
  let down = null;
  const drag = e => {
    const [dx, dy] = [e.clientX - down.x, e.clientY - down.y];
    const edge = TAP_PX / devicePixelRatio;
    if (!down.axis && Math.max(Math.abs(dx), Math.abs(dy)) > edge) {
      down.axis = Math.abs(dy) >= Math.abs(dx) ? 'y' : 'x';
      down.edge = Math.sign(dy) * edge;
    }
    const { path } = down;
    path.push([e.timeStamp, dy]);
    while (path.length > 2 && e.timeStamp - path[1][0] > 80) { path.shift(); }
    if (down.axis !== 'y' || !down.follows || turns > 0) { return; }
    let to = down.from + (dy - down.edge) / innerHeight;
    const box = scroller(video);
    // Nothing comes there: it gives way a little.
    if (box && room(box, to < 0 ? 1 : -1) === null) { to *= 0.3; }
    shift(Math.max(-1, Math.min(1, to)));
  };
  const drop = e => {
    drag(e);
    const { axis, path, at, late, y } = down;
    down = null;
    const short = kind() === 'short';
    // Taken hold of on its way, and let go again.
    if ((axis !== 'y' || !short) && turns === 0 && part !== 0) { slide(0); }
    if (!axis) {
      if (short) { toggle(); wake(); } else if (awake()) { hideAt = 0; paint(); } else { wake(); }
      return;
    }
    if (!short || axis !== 'y') { return; }
    const [dy, px] = [e.clientY - y, devicePixelRatio];
    const speed = (dy - path[0][1]) / Math.max(e.timeStamp - path[0][0], 1);
    const way = pure.swipe(dy * px, e.timeStamp - at, speed * px, innerHeight * px);
    if (way !== 0 && !(late && way === 1)) {
      turn(way, 60000, speed / innerHeight);
    } else if (turns === 0) {
      // Not far enough, or meant for the Short that autoplay has just taken away.
      slide(0, speed / innerHeight);
    }
  };
  const finger = e => {
    if (!full() || !video || !e.isTrusted || e.target === host || skip?.contains(e.target)) {
      return;
    }
    e.stopImmediatePropagation();
    if (e.cancelable) { e.preventDefault(); }
    if (!e.isPrimary) { return; }
    if (e.type === 'pointerdown') {
      if (turns === 0) { slides += 1; }
      down = { x: e.clientX, y: e.clientY, at: e.timeStamp, path: [[e.timeStamp, 0]],
               from: turns === 0 ? part : 0,
               follows: kind() === 'short' && turns === 0,
               late: going || performance.now() - wentAt < 300 };
    } else if (down && e.type === 'pointermove') {
      drag(e);
    } else if (down && e.type === 'pointerup') {
      drop(e);
    } else if (down && e.type === 'pointercancel') {
      down = null;
      if (turns === 0) { slide(0); }
    }
  };
  for (const type of ['pointerdown', 'pointermove', 'pointerup', 'pointercancel', 'touchstart',
                      'touchmove', 'touchend', 'touchcancel', 'mousedown', 'mousemove', 'mouseup',
                      'click', 'dblclick', 'wheel']) {
    addEventListener(type, finger, { capture: true, passive: false });
  }

  const look = () => {
    if (!document.documentElement) { return; }
    attach();
    goOn();
    changed();
    if (!full()) {
      // A new page in a window that is still over everything.
      if (wide.matches && !entering) { askWindow('page'); }
      offer();
      return;
    }
    misses = kind() && dress() && (part !== 0 || filled()) ? 0 : misses + 1;
    // A page change or the next Short takes a moment.
    if (misses === 4) { lift(); }
    if (misses >= 20 || (misses > 0 && !kind())) { leave(); }
    paint();
  };
  let filling = false;
  const changed = () => {
    if (filling === full()) { return; }
    filling = !filling;
    attach();
    hideAt = 0;
    if (!filling) {
      wanted = false;
      [sought, down] = [null, null];
      undress();
      if (host.matches(':popover-open')) { host.hidePopover(); }
      host.removeAttribute('popover');
      paint();
      offer();
    } else {
      raise();
      dress();
      offer();
      wake();
    }
  };
  // Another app came to the front, or the browser itself ended it.
  document.addEventListener('fullscreenchange', changed, true);
  wide.addEventListener('change', changed);
  document.addEventListener('play', e => {
    if (kind() === 'short') {
      if (hushed) { e.target.pause(); } else { stopped = false; }
    }
    if (full()) { look(); }
  }, true);
  document.addEventListener('ended', () => {
    if (kind() === 'short' && goesOn()) {
      look();
      setTimeout(look, END_MS + 10);
    } else if (full()) { wake(); }
  }, true);
  addEventListener('scroll', () => {
    scrolledAt = performance.now();
    if (!full()) { offer(false); }
  }, { capture: true, passive: true });
  addEventListener('resize', look);
  setInterval(look, TICK_MS);

  Object.defineProperty(window, '__carlinkFull', { value: Object.freeze({
    pure, enter, leave, turn, full,
    // From `window.rs`: the window is where it was asked to be.
    placed: to => { answer = to; },
    // Whether the next Short comes by itself, and whether something else has the sound.
    // Answers what a finger chose here and is not kept yet, and whether a Short is on
    // its way.
    follow: (keep, hold) => {
      [kept, held] = [keep, hold];
      if (chosen === kept) { chosen = null; }
      paint();
      return { chosen, going: kind() === 'short' && coming() && !hushed && !stopped };
    },
    // The player pauses, or plays again.
    hush: on => {
      hushed = on && kind() === 'short' && coming();
      [over, stopped] = [null, on];
      return true;
    },
    // The Short that shows.
    short: () => (kind() === 'short' ? pick() : null),
    // For the tests and for the check on the Pi.
    look: () => ({ full: full(), filled: full() && filled(), lifted: !!lifted, kind: kind(),
      offered: place, awake: awake(), skip: !!skip, autoplay: goesOn(), held, moved: part,
      beside: part !== 0 && near.style.backgroundImage !== 'none',
      window: [innerWidth, innerHeight], screen: [screen.width, screen.height],
      picture: video ? [video.videoWidth, video.videoHeight] : null }),
  }) });
})();
