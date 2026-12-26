// Tells carlinkd when a video on the page starts and stops to be heard. Runs in
// a world of its own (see video_sound.rs), so the site neither sees it nor can
// call it. Only a "1" or a "0" leaves the page.
(() => {
  // Without the function the car asks the page for its status instead.
  if (window !== window.top || typeof carlinkVideoSound !== 'function') return;
  const hearable = (v) => !v.paused && !v.ended && !v.muted && v.volume > 0;
  let current = null;
  let told;
  const tell = (on) => {
    if (on === told) return;
    told = on;
    carlinkVideoSound(on ? '1' : '0');
  };
  const look = () => {
    // A video that waits for data is not paused: it stays the current one.
    if (current && !(current.isConnected && hearable(current))) {
      current = null;
      // Said even when another one plays already: that is a new start.
      tell(false);
    }
    if (!current) {
      const starts = (v) => hearable(v) && v.readyState >= 3;
      current = [...document.querySelectorAll('video')].find(starts) || null;
      // A video that is taken off the page tells only itself that it stopped.
      if (current) current.addEventListener('pause', look);
    }
    tell(current !== null);
  };
  // Media events do not bubble, but they are captured on their way down.
  for (const name of ['playing', 'pause', 'ended', 'emptied', 'volumechange']) {
    addEventListener(name, look, true);
  }
  addEventListener('pageshow', look);
  addEventListener('pagehide', () => { current = null; tell(false); });
  look();
})();
