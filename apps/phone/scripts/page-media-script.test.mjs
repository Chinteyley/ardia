import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import v8 from "node:v8";
import vm from "node:vm";

const repository = join(dirname(fileURLToPath(import.meta.url)), "../../..");
const swift = readFileSync(join(repository, "packages/phone/ios/ArdiaKit/Sources/ArdiaBrowser/Web/PageMediaScript.swift"), "utf8");
const swiftConstant = (name) => swift.match(new RegExp(`static let ${name} = "([^"]+)"`))[1];
const iphoneTransport = swift.split('static let transport = #"""\n')[1].split('\n  """#')[0].replaceAll("\\#(commandName)", swiftConstant("commandName")).replaceAll("\\#(handlerName)", swiftConstant("handlerName"));
const core = readFileSync(join(repository, "packages/phone/ios/ArdiaKit/Sources/ArdiaShared/Scripts/PageMedia/ardia-page-media.js"), "utf8");
const iphonePausedHoldMs = String(Number(swift.match(/public static let pausedHold: TimeInterval = ([0-9.]+)/)[1]) * 1000);
const body = core.replace("__ARDIA_MEDIA_TRANSPORT__", iphoneTransport).replaceAll("__ARDIA_MEDIA_PAUSED_HOLD_MS__", iphonePausedHoldMs);
const scriptFor = (keepsPlaying) => body.replaceAll("__ARDIA_MEDIA_KEEPS_PLAYING__", String(keepsPlaying));
const androidSource = (name) => readFileSync(join(repository, `packages/phone/android/src/main/java/com/ardia/browser/${name}.kt`), "utf8");
const androidScript = androidSource("PageMediaScript");
const androidPrefix = androidScript.match(/const val PREFIX = "([^"]+)"/)[1];
const soundSource = androidSource("PageSound");
const soundPauseMessage = soundSource.match(/const val PREFIX = "([^"]+)"/)[1] + soundSource.match(/const val PAUSE = "([^"]+)"/)[1];
const kotlinNumber = (source, name) => Number(source.match(new RegExp(`const val ${name} = ([0-9_]+)L?`))[1].replaceAll("_", ""));
assert.match(androidScript, /PAUSED_HOLD_MS = SoundHold\.GRACE_MILLIS/);
const androidPausedHoldMs = String(kotlinNumber(androidSource("SoundHold"), "GRACE_MILLIS"));
const androidTransport = androidScript.split('val transport: String = """\n')[1].split('\n""".trim()')[0].replaceAll("$PREFIX", androidPrefix).replaceAll("${PageSound.PAUSE_MESSAGE}", soundPauseMessage);
assert.doesNotMatch(androidTransport, /\$/);
const androidBody = core.replace("__ARDIA_MEDIA_TRANSPORT__", androidTransport).replaceAll("__ARDIA_MEDIA_PAUSED_HOLD_MS__", androidPausedHoldMs).replaceAll("__ARDIA_MEDIA_KEEPS_PLAYING__", "false");
const firstReportHead = androidPrefix + JSON.parse(`"${androidSource("PageMediaMessage").match(/FIRST_REPORT_HEAD = PageMediaScript\.PREFIX \+ "((?:[^"\\]|\\.)*)"/)[1]}"`);

v8.setFlagsFromString("--expose-gc");
const collect = vm.runInNewContext("gc");

function page({ keepsPlaying = true, android = false } = {}) {
  const mutationObservers = [];
  class MutationObserver {
    constructor(callback) {
      this.callback = callback;
      mutationObservers.push(this);
    }
    observe() {}
  }
  let hidden = true;
  const timers = [];
  let clock = 0;
  const sent = [];
  const posted = [];
  class Event {
    constructor(type, options = {}) {
      this.type = type;
      Object.assign(this, options);
    }
    stopImmediatePropagation() {
      this.stopped = true;
    }
  }
  class Target {
    constructor() {
      this.listeners = new Map();
    }
    addEventListener(name, listener) {
      this.listeners.set(name, [...(this.listeners.get(name) ?? []), listener]);
    }
    dispatchEvent(event) {
      if (!event.target) event.target = this;
      for (const listener of this.listeners.get(event.type) ?? []) {
        listener(event);
        if (event.stopped) break;
      }
      return true;
    }
  }
  class Document extends Target {
    get hidden() {
      return hidden;
    }
    get visibilityState() {
      return hidden ? "hidden" : "visible";
    }
    get baseURI() {
      return "https://media.example/";
    }
  }
  class Media extends Target {
    constructor(duration = 120) {
      super();
      this.stopped = true;
      this.length = duration;
      this.isConnected = true;
      this.displays = [];
      const element = this;
      const values = new Map();
      this.style = {
        getPropertyValue: (name) => values.get(name)?.[0] ?? "",
        getPropertyPriority: (name) => values.get(name)?.[1] ?? "",
        setProperty: (name, value, priority = "") => {
          values.set(name, [value, priority]);
          if (name === "display") element.displays.push(value);
        },
        removeProperty: (name) => {
          values.delete(name);
          if (name === "display") element.displays.push("");
        },
      };
    }
    get offsetWidth() {
      return 640;
    }
    get paused() {
      return this.stopped;
    }
    get ended() {
      return this.finished === true;
    }
    get muted() {
      return false;
    }
    get volume() {
      return 1;
    }
    get currentTime() {
      return this.time ?? 0;
    }
    set currentTime(value) {
      (this.seeks ??= []).push(value);
      this.time = value;
      for (const name of ["seeking", "timeupdate", "seeked"]) this.dispatchEvent(new Event(name));
    }
    get seekable() {
      const ranges = this.ranges ?? [[0, this.length]];
      return { length: ranges.length, start: (index) => ranges[index][0], end: (index) => ranges[index][1] };
    }
    get duration() {
      return this.length;
    }
    get playbackRate() {
      return 1;
    }
    webkitSupportsPresentationMode(mode) {
      return mode === "picture-in-picture";
    }
    webkitSetPresentationMode(mode) {
      if (this.webkitPresentationMode === mode) return;
      this.webkitPresentationMode = mode;
      this.dispatchEvent(new Event("webkitpresentationmodechanged"));
    }
    play() {
      if (this.refuses) return Promise.reject(new Error("NotAllowedError"));
      if (this.hangs) return new Promise(() => {});
      this.stopped = false;
      this.dispatchEvent(new Event("play"));
      this.dispatchEvent(new Event("playing"));
      return Promise.resolve();
    }
    pause() {
      this.stopped = true;
      this.dispatchEvent(new Event("pause"));
    }
  }
  class Video extends Media {}
  const document = new Document();
  const window = new Target();
  class MediaSession {
    constructor() {
      this.handlers = new Map();
    }
    setActionHandler(action, handler) {
      this.handlers.set(action, handler);
    }
  }
  const mediaSession = new MediaSession();
  window.MediaSession = MediaSession;
  window.webkit = { messageHandlers: { ardiaMedia: { postMessage: (body) => sent.push({ ...body }) } } };
  window.HTMLMediaElement = Media;
  const bridgeListeners = [];
  const ardiaPage = { postMessage: (text) => {
    posted.push(text);
    if (text.startsWith(androidPrefix)) sent.push(JSON.parse(text.slice(androidPrefix.length)));
  }, addEventListener: (name, listener) => { if (name === "message") bridgeListeners.push(listener); } };
  const deliver = (order) => bridgeListeners.forEach((listener) => listener({ data: androidPrefix + JSON.stringify(order) }));
  const deliverRaw = (data) => bridgeListeners.forEach((listener) => listener({ data }));
  const context = vm.createContext({ ...(android ? { ardiaPage } : {}), window, document, Document, HTMLMediaElement: Media, HTMLVideoElement: Video, MediaSession, navigator: { mediaSession }, MutationObserver, performance: { now: () => clock }, console, Event, URL, queueMicrotask, Math, JSON, Map, Set, WeakMap, WeakSet, Object, Array, Number, String, isFinite, setTimeout: (run, delay = 0) => { timerIds += 1; timers.push({ id: timerIds, run, at: clock + delay }); return timerIds; }, requestAnimationFrame: (run) => { timerIds += 1; timers.push({ id: timerIds, run: () => run(clock), at: clock + 16 }); return timerIds; }, clearTimeout: (id) => { const at = timers.findIndex((one) => one.id === id); if (at >= 0) timers.splice(at, 1); }, Date: class extends Date {
    static now() {
      return clock;
    }
  } });
  vm.runInContext(android ? androidBody : scriptFor(keepsPlaying), context);
  let timerIds = 0;
  const flush = (ms = 0) => {
    const end = clock + ms;
    for (let guard = 0; guard < 10_000; guard += 1) {
      timers.sort((a, b) => a.at - b.at);
      if (!timers.length || timers[0].at > end) break;
      const next = timers.shift();
      clock = next.at;
      next.run();
    }
    clock = end;
  };
  const token = sent.find((one) => one.type === "hello")?.token;
  const command = (name, ...args) => window.__ardiaMediaCommand(token, name, ...args);
  const wait = (ms) => {
    clock += ms;
  };
  const show = () => {
    hidden = false;
    const event = new Event("visibilitychange");
    event.target = document;
    window.dispatchEvent(event);
  };
  const hide = () => {
    hidden = true;
    const event = new Event("visibilitychange");
    event.target = document;
    window.dispatchEvent(event);
  };
  const leave = () => {
    window.dispatchEvent(new Event("pagehide"));
  };
  return { Media, Video, Event, flush, sent, posted, deliver, deliverRaw, command, now: () => clock, wait, mediaSession, show, hide, leave, tap: (name = "pointerdown", isTrusted = true) => window.dispatchEvent(new Event(name, { isTrusted })), remove: (element) => { element.isConnected = false; mutationObservers.forEach((one) => one.callback([{ removedNodes: [element] }])); }, pendingTimers: () => timers.length };
}

async function retained(refs) {
  let alive = refs.length;
  for (let pass = 0; pass < 8 && alive > 0; pass += 1) {
    await new Promise(setImmediate);
    collect({ type: "major", execution: "sync" });
    alive = refs.filter((ref) => ref.deref()).length;
  }
  return alive;
}

test("a burst of long sounds that all stop leaves at most the 8 listed and the current one held, with no new play needed", async () => {
  const { Media, flush } = page();
  let burst = Array.from({ length: 100 }, () => new Media());
  for (const one of burst) {
    one.play();
    flush();
  }
  for (const one of burst) one.pause();
  flush();
  const refs = burst.map((one) => new WeakRef(one));
  burst = null;
  const alive = await retained(refs);
  assert.ok(alive <= 9, `${alive} of 100 still held`);
});

test("long sounds still playing are all kept, however many short ones come after", async () => {
  const { Media, flush, sent } = page();
  const playing = Array.from({ length: 10 }, () => new Media());
  for (const one of playing) {
    one.play();
    flush();
  }
  for (let ding = 0; ding < 20; ding += 1) {
    const short = new Media(1);
    short.play();
    flush();
    short.pause();
    flush();
  }
  playing.at(-1).pause();
  flush();
  assert.equal(sent.filter((body) => body.type === "media").at(-1).state, "playing");
});

const NATIVE_AHEAD = 100_000;

function departing() {
  const one = page({ keepsPlaying: false });
  const music = new one.Media();
  const stream = new one.Media();
  music.play();
  stream.play();
  one.flush();
  const native = () => one.now() + NATIVE_AHEAD;
  one.command("sync", 0, 0, native());
  return { ...one, music, stream, native };
}

function departLate(one, generation, busyMs) {
  const sentAt = one.native();
  one.wait(busyMs);
  const paused = one.command("depart", 0, generation, sentAt);
  one.flush();
  return { sentAt, ranAt: one.native(), paused };
}

const undone = (sent) => sent.filter((one) => one.type === "undone");

const browserPauses = (one, element) => { element.stopped = true; element.dispatchEvent(new one.Event("pause")); };
const browserResumes = (one, element) => { element.stopped = false; element.dispatchEvent(new one.Event("play")); element.dispatchEvent(new one.Event("playing")); };

function androidDeparting() {
  const one = page({ android: true });
  const token = one.sent.find((body) => body.type === "hello").token;
  const music = new one.Media();
  const stream = new one.Media();
  music.play();
  stream.play();
  one.flush();
  let asked = 100;
  const act = (name, seconds = 0, stamp = 0) => {
    asked += 1;
    one.deliver({ token, name, seconds, stamp, clock: one.now() + NATIVE_AHEAD, answer: asked });
    one.flush();
    return one.sent.filter((body) => body.type === "answer" && body.answer === asked).at(-1)?.value;
  };
  act("sync");
  return { ...one, token, music, stream, act };
}

test("a departure that runs after Ardia came back is undone by the return that names it", async () => {
  const one = departing();
  const { ranAt, paused } = departLate(one, 7, 4000);
  assert.equal(paused, 2);
  assert.equal(one.music.paused, true);
  assert.equal(one.command("returned", 0, 7, ranAt - 2000), true);
  await Promise.resolve();
  one.flush();
  assert.equal(one.music.paused, false);
  assert.equal(one.stream.paused, false);
  await new Promise(setImmediate);
  assert.deepEqual(undone(one.sent).map(({ generation, resumed, refused }) => ({ generation, resumed, refused })), [{ generation: 7, resumed: 2, refused: 0 }]);
});

test("a departure that ran before the return stays paused, even though its answer came late", async () => {
  const one = departing();
  const { ranAt } = departLate(one, 7, 4000);
  one.command("returned", 0, 7, ranAt + 500);
  await new Promise(setImmediate);
  one.flush();
  assert.equal(one.music.paused, true);
  assert.equal(one.stream.paused, true);
  assert.deepEqual(undone(one.sent), []);
});

test("without a clock reading from Ardia before the departure, nothing can be proven and the pause stays", async () => {
  const one = page({ keepsPlaying: false });
  const music = new one.Media();
  music.play();
  one.flush();
  one.wait(4000);
  one.command("depart", 0, 7, 50);
  one.command("returned", 0, 7, 60);
  await new Promise(setImmediate);
  one.flush();
  assert.equal(music.paused, true);
});

test("a departure that runs long after it was sent still pauses while Ardia is away", () => {
  const one = departing();
  const { paused } = departLate(one, 7, 60_000);
  assert.equal(paused, 2);
  assert.equal(one.music.paused, true);
  assert.equal(one.stream.paused, true);
});

test("a return that names another departure, or none, leaves the pause alone", () => {
  const one = departing();
  const { ranAt } = departLate(one, 7, 4000);
  one.command("returned", 0, 8, ranAt - 2000);
  one.flush();
  assert.equal(one.music.paused, true);
  one.command("returned", 0, 0, ranAt - 2000);
  one.flush();
  assert.equal(one.music.paused, true);
});

test("the page pausing an element again after the departure keeps it paused, even with no event", async () => {
  const one = departing();
  const { ranAt } = departLate(one, 7, 4000);
  one.music.pause();
  one.command("returned", 0, 7, ranAt - 2000);
  await new Promise(setImmediate);
  one.flush();
  assert.equal(one.music.paused, true);
  assert.equal(one.stream.paused, false);
});

test("a Media Session pause or stop after the departure keeps everything it paused paused", async () => {
  for (const action of ["pause", "stop"]) {
    const one = departing();
    let called = 0;
    navigatorSession(one).setActionHandler(action, () => {
      called += 1;
    });
    const { ranAt } = departLate(one, 7, 4000);
    one.mediaSession.handlers.get(action)({ action });
    assert.equal(called, 1);
    one.command("returned", 0, 7, ranAt - 2000);
    await new Promise(setImmediate);
    one.flush();
    assert.equal(one.music.paused, true, action);
    assert.equal(one.stream.paused, true, action);
  }
});

test("an element played again since the departure, then paused by the page, stays paused on return", async () => {
  const one = departing();
  const { ranAt } = departLate(one, 7, 4000);
  one.music.play();
  one.flush();
  one.music.pause();
  one.flush();
  one.command("returned", 0, 7, ranAt - 2000);
  await new Promise(setImmediate);
  one.flush();
  assert.equal(one.music.paused, true);
  assert.equal(one.stream.paused, false);
});

test("only what the follow-up paused after the return is resumed, not what the first pass paused while away", async () => {
  const one = departing();
  one.command("depart", 2, 7, one.native());
  one.flush();
  const late = new one.Media();
  late.play();
  one.flush();
  one.wait(1500);
  const { ranAt, paused } = departLate(one, 7, 4000);
  assert.equal(paused, 1);
  one.command("returned", 0, 7, ranAt - 2000);
  await new Promise(setImmediate);
  one.flush();
  assert.equal(one.music.paused, true);
  assert.equal(one.stream.paused, true);
  assert.equal(late.paused, false);
});

test("a refused resume is reported as refused, and a return with nothing to resume reports nothing", async () => {
  const one = departing();
  one.music.refuses = true;
  const { ranAt } = departLate(one, 7, 4000);
  one.command("returned", 0, 7, ranAt - 2000);
  await new Promise(setImmediate);
  assert.deepEqual(undone(one.sent).map(({ resumed, refused }) => ({ resumed, refused })), [{ resumed: 1, refused: 1 }]);
  const two = departing();
  two.command("returned", 0, 7, two.native());
  await new Promise(setImmediate);
  assert.deepEqual(undone(two.sent), []);
});

test("an automatic Picture in Picture request that runs after the return is taken back inline; a manual one is not", () => {
  const one = page({ keepsPlaying: false });
  const video = new one.Video();
  video.audioTracks = { length: 1 };
  video.play();
  one.flush();
  one.command("sync", 0, 0, one.now() + NATIVE_AHEAD);
  const sentAt = one.now() + NATIVE_AHEAD;
  one.wait(3000);
  assert.equal(one.command("pictureInPicture", 0, 7, sentAt), true);
  assert.equal(video.webkitPresentationMode, "picture-in-picture");
  one.command("returned", 0, 7, one.now() + NATIVE_AHEAD - 1000);
  one.flush();
  assert.equal(video.webkitPresentationMode, "inline");
  one.command("pictureInPicture", 0, 0, one.now() + NATIVE_AHEAD);
  one.command("returned", 0, 7, one.now() + NATIVE_AHEAD);
  one.flush();
  assert.equal(video.webkitPresentationMode, "picture-in-picture");
});

function navigatorSession(one) {
  return one.mediaSession;
}

test("an automatic Picture in Picture that only starts after the return is still taken back inline", () => {
  const one = page({ keepsPlaying: false });
  const video = new one.Video();
  video.audioTracks = { length: 1 };
  let start = null;
  video.webkitSetPresentationMode = function (mode) {
    if (mode === "picture-in-picture") {
      start = () => one.Video.prototype.webkitSetPresentationMode.call(video, mode);
      return;
    }
    one.Video.prototype.webkitSetPresentationMode.call(video, mode);
  };
  video.play();
  one.flush();
  one.command("sync", 0, 0, one.now() + NATIVE_AHEAD);
  one.command("pictureInPicture", 0, 7, one.now() + NATIVE_AHEAD);
  one.command("returned", 0, 7, one.now() + NATIVE_AHEAD);
  one.wait(500);
  start();
  one.flush();
  assert.equal(video.webkitPresentationMode, "inline");
});

function floatingVideo() {
  const one = page({ keepsPlaying: false });
  const video = new one.Video();
  video.audioTracks = { length: 1 };
  video.play();
  one.flush();
  one.command("sync", 0, 0, one.now() + NATIVE_AHEAD);
  return { ...one, video };
}

test("once the automatic Picture in Picture is back inline, the page's own Picture in Picture stays up, through either request", () => {
  for (const ask of ["webkitSetPresentationMode", "requestPictureInPicture"]) {
    const one = floatingVideo();
    one.video.requestPictureInPicture = function () {
      this.webkitSetPresentationMode("picture-in-picture");
      return Promise.resolve();
    };
    one.command("pictureInPicture", 0, 7, one.now() + NATIVE_AHEAD);
    assert.equal(one.video.webkitPresentationMode, "picture-in-picture");
    one.command("returned", 0, 7, one.now() + NATIVE_AHEAD);
    one.flush();
    assert.equal(one.video.webkitPresentationMode, "inline", ask);
    one.wait(1000);
    if (ask === "webkitSetPresentationMode") one.video.webkitSetPresentationMode("picture-in-picture");
    else one.video.requestPictureInPicture();
    one.flush();
    assert.equal(one.video.webkitPresentationMode, "picture-in-picture", ask);
  }
});

test("once a late automatic Picture in Picture has been taken back, the page's own one right after stays up", () => {
  const one = floatingVideo();
  let start = null;
  one.video.webkitSetPresentationMode = function (mode) {
    if (mode === "picture-in-picture" && !start) {
      start = () => one.Video.prototype.webkitSetPresentationMode.call(one.video, mode);
      return;
    }
    one.Video.prototype.webkitSetPresentationMode.call(one.video, mode);
  };
  one.command("pictureInPicture", 0, 7, one.now() + NATIVE_AHEAD);
  one.command("returned", 0, 7, one.now() + NATIVE_AHEAD);
  one.wait(300);
  start();
  one.flush();
  assert.equal(one.video.webkitPresentationMode, "inline");
  one.wait(300);
  one.video.webkitSetPresentationMode("picture-in-picture");
  one.flush();
  assert.equal(one.video.webkitPresentationMode, "picture-in-picture");
});

test("an automatic request that never started stops being watched after its window", () => {
  const one = floatingVideo();
  one.video.webkitSetPresentationMode = function () {};
  one.command("pictureInPicture", 0, 7, one.now() + NATIVE_AHEAD);
  one.command("returned", 0, 7, one.now() + NATIVE_AHEAD);
  one.wait(3500);
  one.Video.prototype.webkitSetPresentationMode.call(one.video, "picture-in-picture");
  one.flush();
  assert.equal(one.video.webkitPresentationMode, "picture-in-picture");
});

test("the mini player's Picture in Picture after a completed automatic return stays up", () => {
  const one = floatingVideo();
  one.command("pictureInPicture", 0, 7, one.now() + NATIVE_AHEAD);
  one.command("returned", 0, 7, one.now() + NATIVE_AHEAD);
  one.flush();
  one.wait(500);
  assert.equal(one.command("pictureInPicture", 0, 0, one.now() + NATIVE_AHEAD), true);
  one.flush();
  assert.equal(one.video.webkitPresentationMode, "picture-in-picture");
});

function shownVideo() {
  const one = page({ keepsPlaying: true });
  const video = new one.Video();
  video.audioTracks = { length: 1 };
  video.play();
  one.flush();
  return { ...one, video };
}

test("a video back inline from Picture in Picture has its renderer rebuilt once the page shows, and keeps playing", () => {
  const one = shownVideo();
  one.video.webkitSetPresentationMode("picture-in-picture");
  one.flush();
  one.video.webkitSetPresentationMode("inline");
  one.flush(100);
  assert.deepEqual(one.video.displays, []);
  one.show();
  one.flush(100);
  assert.deepEqual(one.video.displays, ["none", ""]);
  one.flush(1000);
  assert.deepEqual(one.video.displays, ["none", "", "none", ""]);
  assert.equal(one.video.paused, false);
  one.flush(5000);
  assert.equal(one.video.displays.length, 4);
});

test("leaving full screen rebuilds the renderer too, and a page's own display value comes back as it was", () => {
  const one = shownVideo();
  one.show();
  one.video.style.setProperty("display", "block", "important");
  one.video.displays.length = 0;
  one.video.webkitDisplayingFullscreen = true;
  one.video.dispatchEvent(new one.Event("webkitbeginfullscreen"));
  one.flush();
  one.video.webkitDisplayingFullscreen = false;
  one.video.dispatchEvent(new one.Event("webkitendfullscreen"));
  one.flush(100);
  assert.deepEqual(one.video.displays, ["none", "block"]);
  assert.equal(one.video.style.getPropertyPriority("display"), "important");
});

test("a video that never left the page, or is still in Picture in Picture, is left alone", () => {
  const one = shownVideo();
  one.show();
  one.video.dispatchEvent(new one.Event("webkitpresentationmodechanged"));
  one.flush(2000);
  assert.deepEqual(one.video.displays, []);
  one.video.webkitSetPresentationMode("picture-in-picture");
  one.flush(2000);
  assert.deepEqual(one.video.displays, []);
});

function keptPlaying() {
  const one = page({ keepsPlaying: true });
  const video = new one.Video();
  video.audioTracks = { length: 1 };
  video.play();
  one.flush();
  const pausedByWebKit = () => {
    video.stopped = true;
    video.dispatchEvent(new one.Event("pause"));
    one.flush();
  };
  return { ...one, video, pausedByWebKit };
}

test("a pause WebKit makes when Ardia enters the background long after it went inactive, as locking the screen does, is undone", async () => {
  const one = keptPlaying();
  one.command("leave", 0);
  one.flush(6000);
  one.pausedByWebKit();
  assert.equal(one.video.paused, true);
  one.wait(300);
  assert.equal(one.command("leave", 0), true);
  await Promise.resolve();
  one.flush();
  assert.equal(one.video.paused, false);
});

test("a pause the page or the Lock Screen's Media Session asked for is not undone when Ardia enters the background", async () => {
  for (const how of ["page", "session"]) {
    const one = keptPlaying();
    let handled = 0;
    one.mediaSession.setActionHandler("pause", () => {
      handled += 1;
      one.video.stopped = true;
      one.video.dispatchEvent(new one.Event("pause"));
    });
    one.command("leave", 0);
    one.flush(6000);
    if (how === "page") one.video.pause();
    else one.mediaSession.handlers.get("pause")({ action: "pause" });
    one.flush();
    one.wait(300);
    assert.equal(one.command("leave", 0), false, how);
    await Promise.resolve();
    one.flush();
    assert.equal(one.video.paused, true, how);
  }
});

test("a pause more than two seconds before Ardia enters the background is left alone, and nothing is resumed with Keep playing off", async () => {
  const one = keptPlaying();
  one.pausedByWebKit();
  one.wait(2500);
  assert.equal(one.command("leave", 0), false);
  one.flush();
  assert.equal(one.video.paused, true);
  const off = page({ keepsPlaying: false });
  const video = new off.Video();
  video.audioTracks = { length: 1 };
  video.play();
  off.flush();
  video.stopped = true;
  video.dispatchEvent(new off.Event("pause"));
  assert.equal(off.command("leave", 0), false);
  off.flush();
  assert.equal(video.paused, true);
});

test("an unasked pause followed by a pause the page, its Media Session or the mini player asks for is not undone on leave", async () => {
  for (const how of ["page", "session", "mini player"]) {
    const one = keptPlaying();
    one.mediaSession.setActionHandler("pause", () => {});
    one.pausedByWebKit();
    one.wait(300);
    if (how === "page") one.video.pause();
    else if (how === "session") one.mediaSession.handlers.get("pause")({ action: "pause" });
    else one.command("pause", 0);
    one.wait(300);
    assert.equal(one.command("leave", 0), false, how);
    await Promise.resolve();
    one.flush();
    assert.equal(one.video.paused, true, how);
  }
});

test("the second redraw waits while the page is hidden and runs once it shows", () => {
  const one = shownVideo();
  one.show();
  one.video.webkitSetPresentationMode("picture-in-picture");
  one.flush();
  one.video.webkitSetPresentationMode("inline");
  one.flush(100);
  assert.deepEqual(one.video.displays, ["none", ""]);
  one.hide();
  one.flush(2000);
  assert.deepEqual(one.video.displays, ["none", ""]);
  one.show();
  one.flush(2000);
  assert.deepEqual(one.video.displays.slice(2, 4), ["none", ""]);
});

test("a report command sends the current state again, so native can renew what a page said, and nothing else changes", () => {
  const { Media, flush, sent, command } = page({ keepsPlaying: false });
  const song = new Media();
  song.play();
  flush();
  const before = sent.filter((body) => body.type === "media").length;
  flush();
  assert.equal(sent.filter((body) => body.type === "media").length, before);
  assert.equal(command("report"), true);
  flush();
  const reports = sent.filter((body) => body.type === "media");
  assert.equal(reports.length, before + 1);
  assert.equal(reports.at(-1).state, "playing");
  assert.equal(song.paused, false);
});

test("artwork longer than the limit is skipped, never cut down to a different address", () => {
  const { Media, flush, sent, command, mediaSession } = page({ keepsPlaying: false });
  mediaSession.metadata = { title: "Song", artist: "Band", artwork: [{ src: `https://a.example/${"x".repeat(3000)}.png`, sizes: "192x192" }, { src: "https://b.example/cover.png", sizes: "96x96" }] };
  const song = new Media();
  song.play();
  flush();
  command("report");
  flush();
  assert.equal(sent.filter((body) => body.type === "media").at(-1).artwork, "https://b.example/cover.png");
});

test("a video that ends on its own inside the leave window is not started again from the beginning", async () => {
  const one = keptPlaying();
  one.command("leave", 0);
  one.wait(1000);
  let plays = 0;
  Object.defineProperty(one.video, "refuses", { configurable: true, get() { plays += 1; return false; } });
  one.video.finished = true;
  one.video.time = one.video.duration;
  one.pausedByWebKit();
  one.video.dispatchEvent(new one.Event("ended"));
  for (let turn = 0; turn < 4; turn += 1) await new Promise(setImmediate);
  one.flush(1000);
  for (let turn = 0; turn < 4; turn += 1) await new Promise(setImmediate);
  assert.equal(plays, 0);
  assert.equal(one.video.paused, true);
  assert.equal(one.sent.some((body) => body.type === "left" && body.outcome !== "held"), false);
});

test("a video that ends inside the leave window is not kept looking visible when the page is hidden", async () => {
  const one = keptPlaying();
  one.show();
  one.command("leave", 0);
  one.wait(1000);
  one.video.finished = true;
  one.video.time = one.video.duration;
  one.pausedByWebKit();
  one.video.dispatchEvent(new one.Event("ended"));
  one.flush(0);
  one.hide();
  one.flush(0);
  assert.equal(one.sent.some((body) => body.type === "left" && body.outcome === "held"), false);
});

test("a refused resume is not tried again once the leave window has closed", async () => {
  const one = keptPlaying();
  one.command("leave", 0);
  one.wait(3975);
  let plays = 0;
  Object.defineProperty(one.video, "refuses", { configurable: true, get() { plays += 1; return true; } });
  one.pausedByWebKit();
  for (let turn = 0; turn < 4; turn += 1) await new Promise(setImmediate);
  one.flush(1000);
  for (let turn = 0; turn < 4; turn += 1) await new Promise(setImmediate);
  one.flush(1000);
  assert.equal(plays, 1);
  assert.ok(one.sent.some((body) => body.type === "left" && body.outcome === "refused"));
  assert.ok(one.sent.filter((body) => body.type === "left").every((body) => !("departure" in body)), "iPhone's stampless leave sends left as before");
});

test("a leave that names its departure is echoed in every left that resolves it, so a late refusal is told apart from the next departure's", async () => {
  const one = keptPlaying();
  one.command("leave", 0, 4);
  one.wait(3975);
  Object.defineProperty(one.video, "refuses", { configurable: true, get() { return true; } });
  one.pausedByWebKit();
  for (let turn = 0; turn < 4; turn += 1) await new Promise(setImmediate);
  one.flush(1000);
  for (let turn = 0; turn < 4; turn += 1) await new Promise(setImmediate);
  const refused = one.sent.filter((body) => body.type === "left" && body.outcome === "refused");
  assert.ok(refused.length > 0);
  for (const body of refused) assert.equal(body.departure, 4);
  const again = keptPlaying();
  again.command("leave", 0, 9);
  again.pausedByWebKit();
  for (let turn = 0; turn < 4; turn += 1) await new Promise(setImmediate);
  again.flush(0);
  const resumed = again.sent.filter((body) => body.type === "left" && body.outcome === "resumed");
  assert.ok(resumed.length > 0, JSON.stringify(again.sent.slice(-3)));
  for (const body of resumed) assert.equal(body.departure, 9);
});

test("on Android every media report starts with the head the Kotlin first-report peek reads, and nothing else does", () => {
  const { Media, flush, posted, leave } = page({ android: true });
  assert.equal(firstReportHead, 'ardiaMedia:{"type":"media","token":"');
  const one = new Media();
  one.play();
  flush();
  one.pause();
  flush();
  leave();
  flush();
  const types = posted.map((text) => JSON.parse(text.slice(androidPrefix.length)).type);
  const media = posted.filter((text) => JSON.parse(text.slice(androidPrefix.length)).type === "media");
  assert.ok(media.length >= 3, `${posted.length} messages, ${media.length} media reports`);
  assert.equal(JSON.parse(media.at(-1).slice(androidPrefix.length)).state, "none");
  assert.ok(types.includes("hello") && types.includes("gone"), types.join(" "));
  for (const text of media) assert.ok(text.startsWith(firstReportHead), text.slice(0, 60));
  for (const text of posted.filter((one) => !media.includes(one))) assert.ok(!text.startsWith(firstReportHead), text.slice(0, 60));
  const token = media[0].slice(firstReportHead.length).split('"')[0];
  assert.match(token, /^[0-9a-z]{6,16}$/);
});

test("on Android a depart order is answered with what it paused, and its generation and clock reach the script", async () => {
  const { Media, flush, sent, deliver, wait } = page({ android: true });
  const token = sent.find((one) => one.type === "hello").token;
  const one = new Media();
  one.play();
  flush();
  deliver({ token, name: "sync", clock: 10_000 });
  deliver({ token, name: "depart", seconds: 0, stamp: 5, clock: 10_000, answer: 7 });
  flush();
  const answer = sent.find((message) => message.type === "answer");
  assert.deepEqual(answer, { type: "answer", token, answer: 7, value: 1 });
  assert.equal(one.paused, true);
  wait(50);
  deliver({ token, name: "returned", stamp: 5, clock: 9_000 });
  flush(1_000);
  await new Promise(setImmediate);
  flush(1_000);
  assert.equal(one.paused, false);
  assert.ok(sent.some((message) => message.type === "undone" && message.generation === 5 && message.resumed === 1), JSON.stringify(sent.slice(-4)));
  deliver({ token, name: "report", answer: 8 });
  flush();
  assert.deepEqual(sent.filter((message) => message.type === "answer").at(-1), { type: "answer", token, answer: 8, value: 1 });
  deliver({ token: "someoneelse", name: "depart", seconds: 0, stamp: 6, clock: 20_000, answer: 9 });
  flush();
  assert.deepEqual(sent.filter((message) => message.type === "answer").at(-1), { type: "answer", token: "someoneelse", answer: 9, value: 0 });
  assert.equal(one.paused, false);
});

test("a video that ends is reported paused with ended true, and a pause at the very end is not ended", () => {
  const { Media, Event, flush, sent } = page({ android: true });
  const reports = () => sent.filter((message) => message.type === "media");
  const near = new Media(90);
  near.play();
  flush();
  near.stopped = true;
  near.time = 89.8;
  near.dispatchEvent(new Event("pause"));
  flush(0);
  assert.equal(reports().at(-1).state, "paused");
  assert.equal(reports().at(-1).ended, false);
  near.play();
  flush(0);
  assert.equal(reports().at(-1).ended, false);
  near.stopped = true;
  near.finished = true;
  near.time = 90;
  near.dispatchEvent(new Event("pause"));
  near.dispatchEvent(new Event("ended"));
  flush(0);
  const ending = reports().at(-1);
  assert.equal(ending.state, "paused");
  assert.equal(ending.ended, true);
  assert.equal(ending.position, 90);
  flush(60_000);
  assert.equal(reports().at(-1).state, "paused");
});

test("iPhone's report parser reads fields by name, so the ended field reaches iPhone and is ignored there", () => {
  const parser = readFileSync(join(repository, "packages/phone/ios/ArdiaKit/Sources/ArdiaBrowser/Web/PageMediaReport.swift"), "utf8");
  assert.match(parser, /guard let fields = body as\? \[String: Any\]/);
  assert.equal(/"ended"/.test(parser), false);
});

const androidPlaying = (keepsPlaying) => {
  const one = page({ android: true, keepsPlaying });
  const token = one.sent.find((body) => body.type === "hello").token;
  one.deliver({ token, name: "keepPlaying", seconds: keepsPlaying ? 1 : 0 });
  const video = new one.Video(90);
  video.audioTracks = { length: 1 };
  video.play();
  one.flush();
  let plays = 0;
  Object.defineProperty(video, "refuses", { configurable: true, get() { plays += 1; return false; } });
  const pausedBySound = () => { video.stopped = true; video.dispatchEvent(new one.Event("pause")); one.flush(); };
  return { ...one, token, video, plays: () => plays, pausedBySound };
};

test("on Android the sound pause closes the leave window in the frame it reaches, so the recovery can't undo that pause", async () => {
  const kept = androidPlaying(true);
  kept.deliver({ token: kept.token, name: "leave", clock: 0 });
  kept.wait(500);
  kept.deliverRaw("sound:pause");
  kept.pausedBySound();
  for (let turn = 0; turn < 4; turn += 1) await new Promise(setImmediate);
  kept.flush(1000);
  assert.equal(kept.plays(), 0);
  assert.equal(kept.video.paused, true);
  const unpaused = androidPlaying(true);
  unpaused.deliver({ token: unpaused.token, name: "leave", clock: 0 });
  unpaused.wait(500);
  unpaused.pausedBySound();
  for (let turn = 0; turn < 4; turn += 1) await new Promise(setImmediate);
  assert.equal(unpaused.plays(), 1);
});

test("with Keep playing off, depart and then the sound pause need no stand-down: no leave window opens, so nothing plays again", async () => {
  const off = androidPlaying(false);
  off.deliver({ token: off.token, name: "depart", seconds: 0, stamp: 3, clock: 0, answer: 4 });
  off.deliverRaw("sound:pause");
  off.pausedBySound();
  for (let turn = 0; turn < 4; turn += 1) await new Promise(setImmediate);
  off.flush(5000);
  assert.equal(off.plays(), 0);
  assert.equal(off.video.paused, true);
});

test("a pause that names another playback does nothing", () => {
  const one = androidPlaying(true);
  const playback = one.sent.filter((body) => body.type === "media").at(-1).playback;
  one.deliver({ token: one.token, name: "pause", stamp: playback + 1, answer: 6 });
  assert.equal(one.sent.filter((body) => body.type === "answer").at(-1).value, 0);
  assert.equal(one.video.paused, false);
  one.deliver({ token: one.token, name: "pause", stamp: playback, answer: 7 });
  assert.equal(one.sent.filter((body) => body.type === "answer").at(-1).value, 1);
  assert.equal(one.video.paused, true);
});

const engineResumes = (one, ...elements) => elements.forEach((element) => browserResumes(one, element));
const allPaused = (...elements) => elements.every((element) => element.paused);
const leaveAndReturn = (one, generation) => { one.act("depart", 0, generation); one.act("returned", 0, generation); };

const orders = { "its pause event delivered before the departure": "event", "its pause event held while hidden": "silent" };
for (const [order, browserFirst] of Object.entries(orders)) {
  test(`on Android with Keep playing off, what was playing when Ardia left stays paused when the engine resumes its own hidden pause (${order})`, () => {
    const one = androidDeparting();
    if (browserFirst === "event") { browserPauses(one, one.music); one.wait(300); }
    if (browserFirst === "silent") { one.music.stopped = true; one.wait(300); }
    one.act("depart", 0, 7);
    one.wait(20_000);
    one.act("returned", 0, 7);
    engineResumes(one, one.music);
    assert.equal(allPaused(one.music, one.stream), true);
  });
}

for (const count of [5, 10]) {
  test(`on Android ${count} players the engine paused before the departure all stay paused on return`, () => {
    const one = androidDeparting();
    const players = Array.from({ length: count }, () => new one.Media());
    for (const element of players) { element.play(); one.flush(); }
    for (const element of players) browserPauses(one, element);
    leaveAndReturn(one, 7);
    engineResumes(one, ...players);
    assert.equal(allPaused(...players), true);
  });
}

test("on Android the engine's resume is held whenever it is processed, frozen or not, and the claim runs no timer", () => {
  for (const late of [200, 3_000, 30_000, 600_000]) {
    for (const frozen of [true, false]) {
      const one = androidDeparting();
      browserPauses(one, one.music);
      one.wait(5_000);
      const timers = one.pendingTimers();
      leaveAndReturn(one, 7);
      assert.ok(one.pendingTimers() <= timers);
      if (frozen) one.wait(late);
      else one.flush(late);
      engineResumes(one, one.music);
      assert.equal(one.music.paused, true, `resume processed ${late} ms after the return, ${frozen ? "frozen" : "running"}`);
    }
  }
});

test("on Android a claim absorbs one unasked play and is spent: the next one, a hardware play key, plays", () => {
  const one = androidDeparting();
  browserPauses(one, one.music);
  leaveAndReturn(one, 7);
  engineResumes(one, one.music);
  assert.equal(one.music.paused, true);
  engineResumes(one, one.music);
  assert.equal(one.music.paused, false);
});

test("on Android a frame that never gets returned still holds the engine's resume once", () => {
  const one = androidDeparting();
  browserPauses(one, one.music);
  one.act("depart", 0, 7);
  one.flush(600_000);
  engineResumes(one, one.music);
  assert.equal(one.music.paused, true);
});

test("on Android leaving again before the engine's resume carries the claim over, its pause event delivered or still held", () => {
  for (const held of [false, true]) {
    const one = androidDeparting();
    if (held) one.music.stopped = true;
    else browserPauses(one, one.music);
    leaveAndReturn(one, 7);
    leaveAndReturn(one, 8);
    engineResumes(one, one.music);
    assert.equal(one.music.paused, true, held ? "held" : "delivered");
  }
});

test("on Android the page's own pause, its event delivered, is not claimed", () => {
  const one = androidDeparting();
  one.music.pause();
  one.wait(5_000);
  leaveAndReturn(one, 7);
  engineResumes(one, one.music);
  assert.equal(one.music.paused, false);
});

test("on Android only trusted input releases the claims: a tap before leaving or a synthetic event doesn't, a click alone does", () => {
  const one = androidDeparting();
  one.tap();
  browserPauses(one, one.music);
  leaveAndReturn(one, 7);
  one.tap("pointerdown", false);
  one.tap("click", false);
  engineResumes(one, one.music);
  assert.equal(one.music.paused, true);
  const clicked = androidDeparting();
  browserPauses(clicked, clicked.music);
  leaveAndReturn(clicked, 7);
  clicked.tap("click");
  engineResumes(clicked, clicked.music);
  clicked.flush(5_000);
  assert.equal(clicked.music.paused, false, "the person's play stays playing");
  for (const name of ["pointerdown", "keydown"]) {
    const other = androidDeparting();
    browserPauses(other, other.music);
    leaveAndReturn(other, 7);
    other.tap(name);
    engineResumes(other, other.music);
    assert.equal(other.music.paused, false, name);
  }
});

test("on Android the page's play(), Ardia's play command, a new source, removal from the document, Keep playing on and navigating release a claim", () => {
  const release = {
    "the page's play()": (one) => one.music.play(),
    "a new source or load()": (one) => one.music.dispatchEvent(new one.Event("emptied")),
    "removal, even reattached before playing": (one) => { one.remove(one.music); one.music.isConnected = true; },
    "Keep playing turning on": (one) => one.act("keepPlaying", 1),
    "a navigation": (one) => one.leave(),
  };
  for (const [what, act] of Object.entries(release)) {
    const one = androidDeparting();
    browserPauses(one, one.music);
    leaveAndReturn(one, 7);
    act(one);
    engineResumes(one, one.music);
    assert.equal(one.music.paused, false, what);
  }
});

test("on Android Ardia's play command releases the claim of what it plays", () => {
  const one = androidDeparting();
  browserPauses(one, one.music);
  browserPauses(one, one.stream);
  leaveAndReturn(one, 7);
  assert.equal(one.act("play"), 1);
  assert.equal(one.music.paused && one.stream.paused, false);
});

test("on Android a page that restarts itself with play() when it shows again is not held back, as on iPhone", () => {
  const one = androidDeparting();
  browserPauses(one, one.music);
  leaveAndReturn(one, 7);
  one.show();
  one.music.play();
  assert.equal(one.music.paused, false);
});

test("on Android a play clears an old unasked pause, so the page's own pause whose event is still queued isn't claimed", () => {
  const one = androidDeparting();
  browserPauses(one, one.music);
  one.wait(5_000);
  one.music.play();
  one.wait(5_000);
  const deliver = one.music.dispatchEvent;
  one.music.dispatchEvent = () => true;
  one.music.pause();
  one.music.dispatchEvent = deliver;
  leaveAndReturn(one, 7);
  engineResumes(one, one.music);
  assert.equal(one.music.paused, false);
});

test("on Android an element the departure paused and the person played again is claimed when the engine pauses it at the next leave", () => {
  const one = androidDeparting();
  leaveAndReturn(one, 7);
  one.music.play();
  one.wait(5_000);
  one.music.stopped = true;
  leaveAndReturn(one, 8);
  engineResumes(one, one.music);
  assert.equal(one.music.paused, true);
});

test("on Android a second departure answers 0 and claims are not counted", () => {
  const one = androidDeparting();
  one.music.stopped = true;
  assert.equal(one.act("depart", 0, 7), 1);
  assert.equal(one.act("depart", 0, 7), 0);
});

test("on Android a repeated departure keeps when the first one paused, so a return before it still undoes that pause", () => {
  const one = androidDeparting();
  const departedAt = one.now() + NATIVE_AHEAD;
  one.act("depart", 0, 7);
  one.act("depart", 0, 7);
  one.deliver({ token: one.token, name: "returned", stamp: 7, clock: departedAt - 2_000 });
  one.flush();
  assert.equal(one.music.paused || one.stream.paused, false);
});

test("on iPhone the departure claims nothing it didn't pause, answers as on main and holds nothing back", () => {
  const one = departing();
  one.music.stopped = true;
  one.wait(300);
  assert.equal(one.command("depart", 0, 7, one.native()), 1);
  assert.equal(one.command("depart", 0, 7, one.native()), 0);
  one.command("returned", 0, 7, one.native());
  browserResumes(one, one.music);
  assert.equal(one.music.paused, false);
});

const engineHidesDetached = (one, count) => {
  const detached = Array.from({ length: count }, () => new one.Media());
  for (const element of detached) { element.isConnected = false; element.play(); one.flush(); }
  for (const element of detached) browserPauses(one, element);
  for (let filler = 0; filler < 12; filler += 1) { const other = new one.Media(); other.play(); one.flush(); other.pause(); one.flush(); }
  return detached;
};

test("on Android detached players the engine paused are claimed and held, and nothing keeps them alive, even with no return", async () => {
  const one = androidDeparting();
  let detached = engineHidesDetached(one, 6);
  one.act("depart", 0, 7);
  const refs = detached.map((element) => new WeakRef(element));
  detached = null;
  assert.ok((await retained(refs)) <= 1);
  const held = androidDeparting();
  const players = engineHidesDetached(held, 3);
  leaveAndReturn(held, 7);
  engineResumes(held, ...players);
  assert.equal(allPaused(...players), true);
});

test("on iPhone unasked pauses are not collected: only main's single last-unasked slot holds one", async () => {
  const one = departing();
  const refs = engineHidesDetached(one, 4).map((element) => new WeakRef(element));
  assert.ok((await retained(refs)) <= 1);
});

function androidOnePlayer() {
  const one = page({ android: true });
  const token = one.sent.find((body) => body.type === "hello").token;
  const video = new one.Media();
  video.play();
  one.flush();
  let asked = 500;
  const act = (name, seconds = 0, stamp = 0) => {
    asked += 1;
    one.deliver({ token, name, seconds, stamp, clock: one.now() + NATIVE_AHEAD, answer: asked });
    one.flush();
    return one.sent.filter((body) => body.type === "answer" && body.answer === asked).at(-1)?.value;
  };
  return { ...one, video, act };
}

for (const delivered of [true, false]) {
  test(`on Android the controls' Pause of a video the engine already paused holds against the engine's resume on return (its pause event ${delivered ? "delivered" : "held"})`, () => {
    const one = androidOnePlayer();
    if (delivered) browserPauses(one, one.video);
    else one.video.stopped = true;
    one.wait(8_000);
    one.act("pause");
    one.wait(10_000);
    browserResumes(one, one.video);
    assert.equal(one.video.paused, true, "the engine's resume on return");
    one.tap();
    browserResumes(one, one.video);
    assert.equal(one.video.paused, false, "the person's play after the return");
  });
}

test("on Android the sound pause claims a video the engine already paused in its frame", () => {
  const one = androidOnePlayer();
  one.video.stopped = true;
  one.deliverRaw(soundPauseMessage);
  browserResumes(one, one.video);
  assert.equal(one.video.paused, true);
});

test("on Android the controls' Pause of a playing video is a real pause and claims nothing, so the next play isn't swallowed", () => {
  const one = androidOnePlayer();
  one.act("pause");
  assert.equal(one.video.paused, true);
  browserResumes(one, one.video);
  assert.equal(one.video.paused, false);
  const sound = androidOnePlayer();
  sound.video.pause();
  sound.wait(5_000);
  sound.deliverRaw(soundPauseMessage);
  browserResumes(sound, sound.video);
  assert.equal(sound.video.paused, false);  const audible = androidOnePlayer();
  audible.deliverRaw(soundPauseMessage);
  audible.video.pause();
  audible.wait(5_000);
  browserResumes(audible, audible.video);
  assert.equal(audible.video.paused, false, "the sound pause's own pause of a playing video claims nothing");
  const card = androidOnePlayer();
  cardPause(card, card.video);
  card.wait(5_000);
  browserResumes(card, card.video);
  assert.equal(card.video.paused, false, "the card's Pause: the record's pause, then the sound pause, claims nothing");
});

const cardPause = (one, video, order = one.act) => {
  order("pause");
  one.deliverRaw(soundPauseMessage);
  if (!video.paused) video.pause();
};

function awayCardPause({ android = true, before = () => {}, during = () => {}, after = () => {} } = {}) {
  const one = android ? androidOnePlayer() : departing();
  const video = android ? one.video : one.music;
  const order = (name, seconds = 0, stamp = 0) => android ? one.act(name, seconds, stamp) : one.command(name, seconds, stamp, one.native());
  order("keepPlaying", 1);
  video.time = 3;
  before(one, video);
  order("leave", 0, 7);
  video.time = 13;
  one.wait(10_000);
  cardPause(one, video, order);
  during(one, video);
  one.wait(5_000);
  order("returned");
  order("returned");
  after(one, video);
  one.flush(1_000);
  return { one, video };
}

test("on Android a video the controls paused while away is repainted once on return, a millisecond past its own position, and stays paused", () => {
  const seen = [];
  const { one, video } = awayCardPause({ during: (one, video) => ["play", "seeking", "timeupdate", "seeked"].forEach((name) => video.addEventListener(name, () => seen.push(name))) });
  assert.deepEqual(video.seeks, [13 + 0.001]);
  assert.equal(video.paused, true);
  assert.deepEqual(seen, ["seeking", "timeupdate", "seeked"]);
  one.act("leave", 0, 8);
  one.act("returned");
  one.flush(1_000);
  assert.deepEqual(video.seeks, [13 + 0.001], "a later leave and return");
});

test("on Android the repaint waits a few frames after the return, since a seek as the app resumes draws nothing, and checks the video again then", () => {
  let atReturn;
  const { video } = awayCardPause({ after: (one, video) => { atReturn = video.seeks; one.flush(5 * 16); assert.equal(video.seeks, undefined, "five frames after the return"); } });
  assert.equal(atReturn, undefined, "at the return");
  assert.deepEqual(video.seeks, [13 + 0.001]);
  const played = awayCardPause({ after: (one, video) => { video.play(); one.flush(); } });
  assert.equal(played.video.seeks, undefined, "played again by the page in those frames");
});

test("on Android a video the page moved while away is repainted where it is on return", () => {
  assert.deepEqual(awayCardPause({ during: (one, video) => { video.time = 20; } }).video.seeks, [20 + 0.001]);
});

test("on Android the repaint steps back a millisecond at the end of what can be sought, and never seeks to the end", () => {
  assert.deepEqual(awayCardPause({ before: (one, video) => { video.ranges = [[0, 13]]; } }).video.seeks, [13 - 0.001]);
  assert.deepEqual(awayCardPause({ before: (one, video) => { video.length = 13; } }).video.seeks, [13 - 0.001]);
  assert.deepEqual(awayCardPause({ before: (one, video) => { video.length = 13 + 0.001; } }).video.seeks, [13 - 0.001]);
  assert.deepEqual(awayCardPause({ before: (one, video) => { video.length = 13 + 0.001; video.ranges = [[0, 200]]; } }).video.seeks, [13 - 0.001]);
});

const untouched = {
  "claimed: the engine had paused it before the controls' Pause": { before: (one, video) => { browserPauses(one, video); one.wait(8_000); } },
  "live: its duration is unbounded": { before: (one, video) => { video.length = Infinity; } },
  "not seekable": { before: (one, video) => { video.ranges = []; } },
  "in a window that moved past its position": { during: (one, video) => { video.ranges = [[20, 60]]; }, before: (one, video) => { video.ranges = [[0, 40]]; } },
  "played again by the page before the return": { during: (one, video) => { video.play(); one.flush(); } },
  "removed from the document": { during: (one, video) => { one.remove(video); } },
  "detached without a removal record": { during: (one, video) => { video.isConnected = false; } },
  "playing again with no event yet": { during: (one, video) => { video.stopped = false; } },
  "ended": { during: (one, video) => { video.finished = true; } },
  "in a range of one instant": { during: (one, video) => { video.ranges = [[13, 13]]; } },
  "claimed by a second Pause after the first": { during: (one, video) => { one.wait(2_000); one.act("pause"); } },
};
for (const [name, { before, during }] of Object.entries(untouched)) {
  test(`on Android the return leaves alone a video that is ${name}`, () => {
    const { video } = awayCardPause({ before, during });
    assert.equal(video.seeks, undefined);
  });
}

test("on Android a video the page paused while away is left alone on return", () => {
  const one = androidOnePlayer();
  one.act("keepPlaying", 1);
  one.video.time = 3;
  one.act("leave", 0, 7);
  one.video.time = 13;
  one.wait(10_000);
  one.video.pause();
  one.wait(5_000);
  one.act("returned");
  one.flush(1_000);
  assert.equal(one.video.seeks, undefined);
});

test("on Android with Keep playing off, the card's Pause holds a video the engine paused right after the page's own pause and play, against the engine's resume", () => {
  const one = androidOnePlayer();
  one.video.pause();
  one.flush();
  one.wait(200);
  one.video.play();
  one.flush();
  one.wait(300);
  browserPauses(one, one.video);
  one.act("depart", 0, 7);
  one.wait(200);
  cardPause(one, one.video);
  one.wait(5_000);
  one.act("returned", 0, 7);
  browserResumes(one, one.video);
  assert.equal(one.video.paused, true);
});

test("on Android a video whose source the page replaced while away is left alone on return, even paused at the same time", () => {
  const { video } = awayCardPause({ during: (one, video) => { video.time = 13; video.ranges = [[0, 120]]; video.dispatchEvent(new one.Event("emptied")); video.dispatchEvent(new one.Event("loadedmetadata")); } });
  assert.equal(video.seeks, undefined);
});

test("on Android a leave during the frames before the repaint keeps it for the next return, which seeks once", () => {
  const { one, video } = awayCardPause({ after: (one, video) => { one.flush(3 * 16); one.act("leave", 0, 8); one.flush(1_000); assert.equal(video.seeks, undefined, "while away again"); } });
  assert.equal(video.seeks, undefined, "still away");
  one.act("returned");
  one.flush(1_000);
  assert.deepEqual(video.seeks, [13 + 0.001]);
});

test("on Android two Pauses for different videos while away repaint the latest one", () => {
  const one = androidOnePlayer();
  one.act("keepPlaying", 1);
  one.act("leave", 0, 7);
  one.video.time = 13;
  cardPause(one, one.video);
  const other = new one.Media();
  other.play();
  one.flush(4_000);
  other.time = 40;
  cardPause(one, other);
  one.act("returned");
  one.flush(1_000);
  assert.deepEqual([one.video.seeks, other.seeks], [undefined, [40 + 0.001]]);
});

for (const [name, drop] of Object.entries({
  "emptied": (one, video) => video.dispatchEvent(new one.Event("emptied")),
  "playing": (one, video) => video.dispatchEvent(new one.Event("playing")),
  "removal, even when put back": (one, video) => { one.remove(video); video.isConnected = true; },
  "a play event alone": (one, video) => video.dispatchEvent(new one.Event("play")),
  "pagehide": (one) => one.leave(),
})) {
  test(`on Android the mark is dropped by ${name}`, () => {
    const { video } = awayCardPause({ during: drop });
    assert.equal(video.seeks, undefined);
  });
}

test("on Android a Pause after the return marks nothing for the next return", () => {
  const one = androidOnePlayer();
  one.act("keepPlaying", 1);
  one.act("leave", 0, 7);
  one.act("returned");
  one.flush(1_000);
  one.video.time = 13;
  cardPause(one, one.video);
  one.act("returned");
  one.flush(1_000);
  assert.equal(one.video.seeks, undefined);
});

test("on Android the controls' Pause in the app with no departure repaints nothing on a later return without a leave", () => {
  const one = androidOnePlayer();
  one.act("keepPlaying", 1);
  one.video.time = 13;
  cardPause(one, one.video);
  one.wait(5_000);
  one.act("returned");
  one.flush(1_000);
  assert.equal(one.video.seeks, undefined);
});

test("on iPhone the return repaints nothing, as on main", () => {
  const { video } = awayCardPause({ android: false });
  assert.equal(video.seeks, undefined);
});

test("on iPhone the controls' Pause of an already paused video claims nothing, as on main", () => {
  const one = departing();
  one.music.stopped = true;
  one.command("pause");
  browserResumes(one, one.music);
  assert.equal(one.music.paused, false);
});

