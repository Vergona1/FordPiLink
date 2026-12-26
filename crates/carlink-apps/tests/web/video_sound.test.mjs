// Checks src/video_sound.js. Run: node --test crates/carlink-apps/tests/web/
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

const source = readFileSync(new URL("../../src/video_sound.js", import.meta.url), "utf8");

/** A page with videos; media events reach the window as in a browser. */
function page({ binding = true, frame = false } = {}) {
  const listeners = {};
  const videos = [];
  const said = [];
  const fire = (name) => (listeners[name] || []).forEach((f) => f());
  const world = {
    document: { querySelectorAll: () => videos },
    addEventListener: (name, f) => (listeners[name] ||= []).push(f),
  };
  world.window = world;
  world.top = frame ? {} : world;
  if (binding) world.carlinkVideoSound = (text) => said.push(text);
  const video = (state = {}) => {
    const own = new Set();
    const v = {
      paused: true, ended: false, muted: false, volume: 1, readyState: 4, isConnected: true,
      ...state,
      addEventListener: (_, f) => own.add(f),
      set(change, name) { Object.assign(v, change); fire(name); },
      play() { v.set({ paused: false, ended: false }, "playing"); },
      pause() { v.set({ paused: true }, "pause"); },
      take() {
        videos.splice(videos.indexOf(v), 1);
        Object.assign(v, { isConnected: false, paused: true });
        own.forEach((f) => f());
      },
    };
    videos.push(v);
    return v;
  };
  const run = () => vm.runInNewContext(source, world);
  return { said, video, fire, run };
}

test("a tap on a video, a pause and going on", () => {
  const p = page();
  p.run();
  const v = p.video();
  v.play();
  v.pause();
  v.play();
  assert.deepEqual(p.said, ["0", "1", "0", "1"]);
});

test("a muted preview says nothing until its sound is turned on", () => {
  const p = page();
  p.run();
  const v = p.video({ muted: true });
  v.play();
  assert.deepEqual(p.said, ["0"]);
  v.set({ muted: false, volume: 0 }, "volumechange");
  assert.deepEqual(p.said, ["0"]);
  v.set({ volume: 0.5 }, "volumechange");
  assert.deepEqual(p.said, ["0", "1"]);
  v.set({ muted: true }, "volumechange");
  assert.deepEqual(p.said, ["0", "1", "0"]);
});

test("a Short beside the paused player of the last page", () => {
  const p = page();
  p.run();
  p.video();
  const short = p.video();
  short.play();
  // The next Short in the same player.
  short.set({ paused: true, readyState: 0 }, "emptied");
  short.set({ readyState: 4 }, "canplay");
  short.play();
  short.take();
  assert.deepEqual(p.said, ["0", "1", "0", "1", "0"]);
});

test("the next video after the end of one", () => {
  const p = page();
  p.run();
  const v = p.video();
  v.play();
  v.set({ ended: true }, "ended");
  v.play();
  assert.deepEqual(p.said, ["0", "1", "0", "1"]);
});

test("another player that takes over is a new start", () => {
  const p = page();
  p.run();
  const [a, b] = [p.video(), p.video()];
  a.play();
  b.play();
  assert.deepEqual(p.said, ["0", "1"]);
  a.pause();
  assert.deepEqual(p.said, ["0", "1", "0", "1"]);
});

test("waiting for data is no pause, and no start before the first sound", () => {
  const p = page();
  p.run();
  const v = p.video({ readyState: 1 });
  v.set({ paused: false }, "volumechange");
  assert.deepEqual(p.said, ["0"]);
  v.set({ readyState: 4 }, "playing");
  v.set({ readyState: 2 }, "volumechange");
  v.set({ readyState: 4 }, "playing");
  assert.deepEqual(p.said, ["0", "1"]);
});

test("a video that plays already, and a page that is left and shown again", () => {
  const p = page();
  p.video({ paused: false });
  p.run();
  p.fire("pagehide");
  p.fire("pageshow");
  assert.deepEqual(p.said, ["1", "0", "1"]);
});

test("frames and a page without the function stay silent", () => {
  for (const kind of [{ frame: true }, { binding: false }]) {
    const p = page(kind);
    p.run();
    p.video().play();
    assert.deepEqual(p.said, []);
  }
});
