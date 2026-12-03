(() => {
  const transport = __ARDIA_MEDIA_TRANSPORT__;
  if (!transport) return;
  const stringify = JSON.stringify;
  const send = (body) => { try { transport.post(body); } catch (_) {} };
  const token = (Math.random().toString(36) + "0000000000").slice(2, 12);
  const Media = window.HTMLMediaElement;
  if (!Media) return;
  const own = (proto, name) => { try { return Object.getOwnPropertyDescriptor(proto, name); } catch (_) { return undefined; } };
  const docProto = Document.prototype;
  const visibility = own(docProto, "visibilityState");
  const hiddenDesc = own(docProto, "hidden");
  const webkitVisibility = own(docProto, "webkitVisibilityState");
  const webkitHidden = own(docProto, "webkitHidden");
  const reallyHidden = () => { try { return hiddenDesc ? hiddenDesc.get.call(document) === true : false; } catch (_) { return false; } };
  const nextFrame = typeof window.requestAnimationFrame === "function" ? window.requestAnimationFrame.bind(window) : (run) => setTimeout(run, 16);
  const REDRAW_AGAIN_MS = 600;
  const presented = new WeakSet();
  const toRedraw = new Set();
  let redrawQueued = false;
  const reseat = (element) => {
    try {
      if (!element.isConnected || element.webkitPresentationMode === "picture-in-picture" || element.webkitDisplayingFullscreen === true) return;
      const style = element.style;
      const before = style.getPropertyValue("display");
      const priority = style.getPropertyPriority("display");
      style.setProperty("display", "none", "important");
      void element.offsetWidth;
      if (before) style.setProperty("display", before, priority);
      else style.removeProperty("display");
    } catch (_) {}
  };
  const redrawSoon = () => {
    if (!toRedraw.size || redrawQueued || reallyHidden()) return;
    redrawQueued = true;
    nextFrame(() => nextFrame(() => {
      redrawQueued = false;
      if (reallyHidden()) return;
      const due = Array.from(toRedraw);
      due.forEach(reseat);
      setTimeout(() => {
        if (reallyHidden()) return;
        due.forEach((one) => {
          if (!toRedraw.delete(one)) return;
          reseat(one);
        });
      }, REDRAW_AGAIN_MS);
    }));
  };
  const notePresentation = (element) => {
    if (element.webkitPresentationMode === "picture-in-picture" || element.webkitDisplayingFullscreen === true || document.pictureInPictureElement === element) {
      presented.add(element);
      toRedraw.delete(element);
    } else if (presented.has(element)) {
      presented.delete(element);
      toRedraw.add(element);
      redrawSoon();
    }
  };
  const elementPaused = own(Media.prototype, "paused");
  const elementEnded = own(Media.prototype, "ended");
  const elementMuted = own(Media.prototype, "muted");
  const elementVolume = own(Media.prototype, "volume");
  const elementTime = own(Media.prototype, "currentTime");
  const elementDuration = own(Media.prototype, "duration");
  const elementRate = own(Media.prototype, "playbackRate");
  const originalPlay = Media.prototype.play;
  const originalPause = Media.prototype.pause;
  const clockSource = typeof performance === "object" && performance && typeof performance.now === "function" ? performance : null;
  const pageNow = clockSource ? clockSource.now.bind(clockSource) : null;
  const read = (descriptor, element, fallback) => { try { return descriptor ? descriptor.get.call(element) : fallback; } catch (_) { return fallback; } };
  const isPaused = (element) => read(elementPaused, element, true) !== false;
  const isEnded = (element) => read(elementEnded, element, false) === true;
  const isPlaying = (element) => !!element && !isPaused(element) && !isEnded(element);
  let keepsPlaying = __ARDIA_MEDIA_KEEPS_PLAYING__;
  const PAUSED_HOLD_MS = __ARDIA_MEDIA_PAUSED_HOLD_MS__;
  const ENDED_HOLD_MS = 1000;
  const RECENT_LIMIT = 8;
  let held = false;
  let holdVersion = 0;
  let holdWhy = "";
  let leaving = null;
  const playbackIds = new WeakMap();
  let playbacks = 0;
  const playbackOf = (element) => {
    if (!element) return 0;
    if (!playbackIds.has(element)) { playbacks = playbacks >= 2147483646 ? 1 : playbacks + 1; playbackIds.set(element, playbacks); }
    return playbackIds.get(element);
  };
  const otherPlayback = (element, stamp) => generationOf(stamp) > 0 && generationOf(stamp) !== playbackOf(element);
  let departed = null;
  const ASKED_PAUSE_MS = 1000;
  const CAUGHT_PAUSE_MS = 2000;
  const askedPause = new WeakMap();
  let sessionPauseAt = -Infinity;
  let unaskedPause = null;
  const engine = transport.claimsHiddenPauses === true && typeof WeakRef === "function" ? { claims: new WeakMap(), era: 0, pausedHere: new WeakSet(), unasked: new WeakMap(), refs: new Set(), watching: false, away: false, turn: 0, mark: null } : null;
  const claimed = (element) => !!engine && engine.claims.get(element) === engine.era, unclaim = (element) => { if (engine) engine.claims.delete(element); }, releaseClaims = () => { if (engine) engine.era += 1; };
  const noteUnasked = (element, paused) => {
    const ref = engine && engine.unasked.get(element);
    if (ref && !paused) { engine.refs.delete(ref); engine.unasked.delete(element); }
    if (!engine || !paused || ref) return;
    engine.refs.forEach((one) => { if (!one.deref()) engine.refs.delete(one); }); const made = new WeakRef(element); engine.unasked.set(element, made); engine.refs.add(made);
  };
  const unmark = (one) => { if (engine && engine.mark && engine.mark.deref() === one) engine.mark = null; }, removed = (node) => { unclaim(node); unmark(node); if (node && typeof node.querySelectorAll === "function") node.querySelectorAll("audio, video").forEach((one) => { unclaim(one); unmark(one); }); };
  const watchRemovals = () => { if (!engine.watching && typeof MutationObserver === "function") try { new MutationObserver((records) => records.forEach((record) => record.removedNodes.forEach(removed))).observe(document, { childList: true, subtree: true }); engine.watching = true; } catch (_) {} }, claim = (element) => { engine.claims.set(element, engine.era); watchRemovals(); };
  const engineHeld = (one) => !!engine && !isPlaying(one) && !isEnded(one) && !engine.pausedHere.has(one) && (engine.unasked.has(one) || (playingNow.has(one) && Date.now() - (askedPause.get(one) ?? -Infinity) > ASKED_PAUSE_MS));
  const RETURN_SETTLE_FRAMES = 6, repaintTarget = (one) => { const at = Number(read(elementTime, one, NaN)), duration = Number(read(elementDuration, one, NaN)), ranges = one.seekable; if (!isFinite(at) || !isFinite(duration)) return NaN; for (let index = 0; index < ranges.length; index += 1) { const start = ranges.start(index), end = Math.min(ranges.end(index), duration); if (start <= at && at <= end) return at + 0.001 < end ? at + 0.001 : at - 0.001 >= start ? at - 0.001 : NaN; } return NaN; };
  const repaint = (turn, frames) => { if (frames > 0 && typeof requestAnimationFrame === "function") return requestAnimationFrame(() => repaint(turn, frames - 1)); if (engine.turn !== turn) return; const one = engine.mark && engine.mark.deref(); engine.mark = null; try { const to = one && one.isConnected && !claimed(one) && isPaused(one) && !isEnded(one) ? repaintTarget(one) : NaN; if (isFinite(to)) elementTime.set.call(one, to); } catch (_) {} };
  if (engine) ["pointerdown", "keydown", "click"].forEach((name) => window.addEventListener(name, (event) => { if (event.isTrusted) releaseClaims(); }, true));
  let autoFloat = null;
  let nativeLead = -Infinity;
  const PROOF_MARGIN_MS = 5;
  const AUTO_FLOAT_WATCH_MS = 3000;
  const hereNow = () => { try { const here = pageNow ? Number(pageNow()) : NaN; return isFinite(here) ? here : NaN; } catch (_) { return NaN; } };
  const noteNativeClock = (clock) => {
    const sent = Number(clock);
    const here = hereNow();
    if (isFinite(sent) && sent > 0 && isFinite(here)) nativeLead = Math.max(nativeLead, sent - here);
  };
  const nativeNow = () => {
    const here = hereNow();
    return isFinite(here) && isFinite(nativeLead) ? here + nativeLead : -Infinity;
  };
  const generationOf = (stamp) => Number.isSafeInteger(Number(stamp)) && Number(stamp) > 0 ? Number(stamp) : 0;
  const takeBackInline = (element) => {
    try {
      if (element.webkitPresentationMode === "picture-in-picture") element.webkitSetPresentationMode("inline");
      else if (document.pictureInPictureElement === element && typeof document.exitPictureInPicture === "function") document.exitPictureInPicture().catch(() => {});
    } catch (_) {}
  };
  const resumeUndone = (elements, generation) => {
    let resumed = 0;
    let refused = 0;
    let left = elements.length;
    const settled = (played) => {
      if (played) resumed += 1;
      else refused += 1;
      left -= 1;
      if (left === 0) send({ type: "undone", token, generation, resumed, refused });
    };
    elements.forEach((one) => {
      let answer;
      try { answer = originalPlay.call(one); } catch (_) { settled(false); return; }
      if (answer && typeof answer.then === "function") answer.then(() => settled(true), () => settled(false));
      else settled(true);
    });
  };
  let plays = 0;
  let current = null;
  const recent = [];
  const playingNow = new Set();
  const wired = new WeakMap();
  const heard = new WeakSet();
  const fresh = new WeakSet();
  const recovering = new WeakSet();
  const actions = new Map();
  let lastSent = "";
  let scheduled = false;

  const hasAudio = (element) => {
    if (read(elementMuted, element, true) || Number(read(elementVolume, element, 0)) <= 0) return false;
    if (typeof element.webkitAudioDecodedByteCount === "number" && element.webkitAudioDecodedByteCount > 0) return true;
    if (element.audioTracks && element.audioTracks.length > 0) return true;
    return !(element instanceof HTMLVideoElement);
  };
  const sessionSaysPlaying = () => { try { return navigator.mediaSession && navigator.mediaSession.playbackState !== "none"; } catch (_) { return false; } };
  const longEnough = (element) => {
    const duration = Number(read(elementDuration, element, 0));
    if (duration === Infinity || duration > 5) return true;
    return !(duration > 0) && sessionSaysPlaying();
  };
  const attached = (element) => !(element instanceof HTMLVideoElement) || element.isConnected !== false;
  const controllable = (element) => !!element && attached(element) && heard.has(element) && longEnough(element);

  const pick = () => {
    let chosen = null;
    for (let at = recent.length - 1; at >= 0; at -= 1) {
      if (controllable(recent[at]) && isPlaying(recent[at])) { chosen = recent[at]; break; }
    }
    if (!chosen && current && controllable(current)) chosen = current;
    if (chosen && fresh.has(chosen)) { fresh.delete(chosen); plays += 1; }
    current = chosen;
    return chosen;
  };
  const forgetElement = (element) => {
    const at = recent.indexOf(element);
    if (at >= 0) recent.splice(at, 1);
    if (current === element) current = null;
  };

  const metadata = () => {
    try {
      const data = navigator.mediaSession && navigator.mediaSession.metadata;
      if (!data) return { title: "", artist: "", artwork: "" };
      const art = Array.prototype.slice.call(data.artwork || [], 0, 12).map((item) => {
        const size = String(item && item.sizes || "").split(/\s+/).map((one) => parseInt(one, 10) || 0).reduce((a, b) => Math.max(a, b), 0);
        let src = "";
        try { src = new URL(String(item && item.src || ""), document.baseURI).href; } catch (_) {}
        return { src, size };
      }).filter((item) => item.src.startsWith("https:") && item.src.length <= 2048);
      art.sort((a, b) => Math.abs(a.size - 192) - Math.abs(b.size - 192));
      return { title: String(data.title || "").slice(0, 400), artist: String(data.artist || "").slice(0, 400), artwork: art.length ? art[0].src : "" };
    } catch (_) {
      return { title: "", artist: "", artwork: "" };
    }
  };

  const fullscreenHolds = (element) => { try { const shown = document.fullscreenElement; return !!shown && (shown === element || shown.contains(element)); } catch (_) { return false; } }; document.addEventListener("fullscreenchange", () => schedule(), true);
  const inPictureInPicture = (element) => {
    try {
      if (element.webkitPresentationMode === "picture-in-picture") return true;
      return document.pictureInPictureElement === element;
    } catch (_) { return false; }
  };
  const canPictureInPicture = (element) => {
    if (!(element instanceof HTMLVideoElement) || !(element.videoWidth > 0)) return false;
    try {
      if (typeof element.webkitSupportsPresentationMode === "function") return element.webkitSupportsPresentationMode("picture-in-picture");
      return document.pictureInPictureEnabled === true;
    } catch (_) { return false; }
  };

  const report = () => {
    scheduled = false;
    const element = pick();
    settleHold(element);
    const body = { type: "media", token, state: "none", plays, keepsPlaying };
    if (element) {
      const meta = metadata();
      const duration = Number(read(elementDuration, element, 0));
      body.state = isPlaying(element) ? "playing" : "paused";
      body.hasVideo = element instanceof HTMLVideoElement && element.videoWidth > 0;
      body.title = meta.title;
      body.artist = meta.artist;
      body.artwork = meta.artwork;
      body.duration = isFinite(duration) && duration > 0 ? duration : 0;
      body.position = Number(read(elementTime, element, 0)) || 0;
      body.rate = Number(read(elementRate, element, 1)) || 0;
      body.canPrevious = actions.has("previoustrack");
      body.canNext = actions.has("nexttrack");
      body.playback = playbackOf(element);
      body.canPictureInPicture = canPictureInPicture(element);
      body.inPictureInPicture = inPictureInPicture(element);
      body.isFullscreen = element.webkitDisplayingFullscreen === true || fullscreenHolds(element); if (body.hasVideo) { try { body.aspect = Number(element.videoWidth) / Number(element.videoHeight) || 0; } catch (_) { body.aspect = 0; } }
      body.ended = isEnded(element);
    }
    const rounded = body.position;
    body.position = Math.round(rounded || 0);
    const key = stringify(body);
    body.position = rounded || 0;
    if (key === lastSent) return;
    lastSent = key;
    send(body);
  };
  const schedule = () => {
    if (scheduled) return;
    scheduled = true;
    setTimeout(report, 0);
  };

  const unhold = () => {
    held = false;
    holdVersion += 1;
    holdWhy = "";
  };
  const release = () => {
    if (!held) return;
    unhold();
    leaving = null;
    if (reallyHidden()) document.dispatchEvent(new Event("visibilitychange", { bubbles: true }));
  };
  function settleHold(element) {
    const why = !held || isPlaying(element) ? "" : element && !isEnded(element) ? "paused" : "ended";
    if (why === holdWhy) return;
    holdWhy = why;
    holdVersion += 1;
    if (!why) return;
    const version = holdVersion;
    setTimeout(() => {
      if (version !== holdVersion || isPlaying(pick())) return;
      release();
    }, why === "paused" ? PAUSED_HOLD_MS : ENDED_HOLD_MS);
  }

  const RESUME_RETRIES_MS = [60, 150, 400];
  const leftFor = (trip, outcome) => trip.departure > 0 ? { type: "left", token, outcome, departure: trip.departure } : { type: "left", token, outcome };
  const resume = (element, attempt) => {
    const trip = leaving;
    if (!element || !trip || trip.element !== element || trip.resumed || trip.resuming || !isPaused(element) || isEnded(element)) return;
    if (attempt > 0 && Date.now() >= trip.until) {
      send(leftFor(trip, "refused"));
      return;
    }
    trip.resuming = true;
    recovering.add(element);
    const failed = () => {
      trip.resuming = false;
      recovering.delete(element);
      const wait = RESUME_RETRIES_MS[attempt];
      if (wait !== undefined && leaving === trip && Date.now() < trip.until) setTimeout(() => resume(element, attempt + 1), wait);
      else send(leftFor(trip, "refused"));
    };
    let answer;
    try { answer = originalPlay.call(element); } catch (_) { answer = null; }
    if (answer && typeof answer.then === "function") {
      answer.then(() => { trip.resuming = false; trip.resumed = true; send(leftFor(trip, "resumed")); }, failed);
    } else if (answer === null) {
      failed();
    } else {
      trip.resuming = false;
      trip.resumed = true;
    }
  };

  function trimRecent() {
    while (recent.length > RECENT_LIMIT) {
      const idle = recent.findIndex((one) => !(isPlaying(one) && controllable(one)));
      if (idle < 0) break;
      recent.splice(idle, 1);
    }
  }
  const started = (element) => {
    const at = recent.indexOf(element);
    if (at >= 0) recent.splice(at, 1);
    recent.push(element);
    trimRecent();
    if (recovering.has(element)) { recovering.delete(element); return; }
    if (current !== element || lastSent.indexOf('"state":"paused"') >= 0) fresh.add(element);
  };
  const listenForSound = (element) => {
    [600, 1500, 3500].forEach((delay) => setTimeout(() => {
      if (heard.has(element) || !isPlaying(element) || !hasAudio(element)) return;
      heard.add(element);
      started(element);
      schedule();
    }, delay));
  };
  const listen = (element) => {
    const known = wired.get(element);
    if (known) return known;
    const changed = (event) => {
      const kind = event.type;
      if (isPlaying(element)) playingNow.add(element);
      else playingNow.delete(element);
      trimRecent();
      if (kind === "play" && claimed(element)) {
        unclaim(element);
        askedPause.set(element, Date.now());
        try { originalPause.call(element); } catch (_) {}
      } else if (kind === "play" && departed) departed.elements.delete(element);
      if (kind === "play" && engine) { engine.pausedHere.delete(element); noteUnasked(element, false); }
      if (kind === "emptied") unclaim(element); if (kind === "play" || kind === "playing" || kind === "emptied") unmark(element);
      const unaskedNow = kind === "pause" && Date.now() - Math.max(askedPause.get(element) ?? -Infinity, sessionPauseAt) > ASKED_PAUSE_MS;
      if (unaskedNow) unaskedPause = { element, at: Date.now() };
      if (kind === "pause") noteUnasked(element, unaskedNow);
      if (kind === "webkitpresentationmodechanged" || kind === "enterpictureinpicture" || kind === "leavepictureinpicture" || kind === "webkitbeginfullscreen" || kind === "webkitendfullscreen") notePresentation(element);
      if ((kind === "webkitpresentationmodechanged" || kind === "enterpictureinpicture") && autoFloat && autoFloat.element === element && autoFloat.returnedUntil > -Infinity && inPictureInPicture(element)) {
        const late = autoFloat.returnedUntil > hereNow();
        autoFloat = null;
        if (late) takeBackInline(element);
      }
      if (kind === "playing" || kind === "play") {
        if (hasAudio(element)) heard.add(element);
        else if (kind === "playing") listenForSound(element);
        if (kind === "playing" && heard.has(element)) started(element);
      } else if (kind === "volumechange" && isPlaying(element) && hasAudio(element) && !heard.has(element)) {
        heard.add(element);
        started(element);
      } else if (kind === "pause" && leaving && leaving.element === element && !leaving.resumed && Date.now() < leaving.until && !isEnded(element)) {
        queueMicrotask(() => resume(element, 0));
      } else if (kind === "emptied") {
        playbackIds.delete(element);
        if (!element.currentSrc) forgetElement(element);
      }
      schedule();
    };
    wired.set(element, changed);
    ["play", "playing", "pause", "ended", "emptied", "durationchange", "loadedmetadata", "volumechange", "ratechange", "seeked", "resize", "enterpictureinpicture", "leavepictureinpicture", "webkitpresentationmodechanged", "webkitbeginfullscreen", "webkitendfullscreen"].forEach((name) => element.addEventListener(name, changed, { passive: true }));
    return null;
  };
  ["play", "playing", "volumechange", "loadedmetadata"].forEach((name) => document.addEventListener(name, (event) => {
    const target = event.target;
    if (!(target instanceof Media) || wired.has(target)) return;
    listen(target);
    const changed = wired.get(target);
    if (changed) changed({ type: name });
  }, { capture: true, passive: true }));
  Media.prototype.pause = function () {
    if (this instanceof Media) askedPause.set(this, Date.now());
    if (departed && this instanceof Media) departed.elements.delete(this);
    return originalPause.apply(this, arguments);
  };
  Media.prototype.play = function () {
    if (this instanceof Media) listen(this);
    unclaim(this);
    return originalPlay.apply(this, arguments);
  };

  const session = window.MediaSession && window.MediaSession.prototype;
  if (session) {
    const setAction = session.setActionHandler;
    if (typeof setAction === "function") {
      session.setActionHandler = function (action, handler) {
        const name = String(action);
        const stops = (name === "pause" || name === "stop") && typeof handler === "function";
        const given = stops ? function () { sessionPauseAt = Date.now(); if (departed) departed.elements.clear(); return handler.apply(this, arguments); } : handler;
        const answer = setAction.apply(this, [action, given].concat(Array.prototype.slice.call(arguments, 2)));
        if (this === navigator.mediaSession) {
          if (typeof handler === "function") actions.set(String(action), handler);
          else actions.delete(String(action));
          schedule();
        }
        return answer;
      };
    }
    ["metadata", "playbackState"].forEach((name) => {
      const descriptor = own(session, name);
      if (!descriptor || !descriptor.set || !descriptor.configurable) return;
      Object.defineProperty(session, name, {
        configurable: true,
        enumerable: descriptor.enumerable,
        get() { return descriptor.get.call(this); },
        set(value) { descriptor.set.call(this, value); schedule(); },
      });
    });
  }

  const shownAs = (descriptor, visible) => descriptor && descriptor.get && descriptor.configurable && {
    configurable: true,
    enumerable: descriptor.enumerable,
    get() { return held && this === document ? visible : descriptor.get.call(this); },
  };
  [["visibilityState", visibility, "visible"], ["hidden", hiddenDesc, false], ["webkitVisibilityState", webkitVisibility, "visible"], ["webkitHidden", webkitHidden, false]].forEach(([name, descriptor, visible]) => {
    const replacement = shownAs(descriptor, visible);
    if (replacement) Object.defineProperty(docProto, name, replacement);
  });
  const playingOrLeaving = () => {
    const element = pick();
    if (isPlaying(element)) return true;
    return !!(leaving && leaving.element === element && !leaving.resumed && Date.now() < leaving.until && !isEnded(element));
  };
  const onVisibility = (event) => {
    if (event.target !== document) return;
    if (!reallyHidden()) redrawSoon();
    if (reallyHidden()) {
      if (!held && keepsPlaying && playingOrLeaving()) {
        held = true;
        event.stopImmediatePropagation();
        send({ type: "left", token, outcome: "held" });
        if (leaving && isPaused(leaving.element)) resume(leaving.element, 0);
        settleHold(pick());
      } else if (held) {
        event.stopImmediatePropagation();
      }
    } else if (held) {
      unhold();
      event.stopImmediatePropagation();
    }
  };
  window.addEventListener("visibilitychange", onVisibility, true);
  window.addEventListener("pagehide", () => { unhold(); leaving = null; departed = null; releaseClaims(); if (engine) engine.mark = null; autoFloat = null; lastSent = ""; send({ type: "media", token, state: "none", plays, keepsPlaying }); send({ type: "gone", token }); }, true);
  window.addEventListener("pageshow", (event) => { if (event.persisted) { send({ type: "hello", token, keepsPlaying }); schedule(); } }, true);
  window.addEventListener("webkitvisibilitychange", (event) => { if (held) event.stopImmediatePropagation(); }, true);

  const command = (from, name, seconds, stamp, clock) => {
    if (from !== token) return false;
    noteNativeClock(clock);
    const element = pick();
    switch (name) {
      case "leave": {
        const playing = isPlaying(element);
        const askedSince = !!unaskedPause && Math.max(askedPause.get(unaskedPause.element) ?? -Infinity, sessionPauseAt) >= unaskedPause.at;
        const caught = !playing && keepsPlaying && !!element && !!unaskedPause && !askedSince && unaskedPause.element === element && Date.now() - unaskedPause.at < CAUGHT_PAUSE_MS && !isEnded(element);
        leaving = (playing || caught) && keepsPlaying ? { element, until: Date.now() + 4000, resumed: false, departure: generationOf(stamp) } : null;
        if (caught) resume(element, 0);
        if (engine) { engine.away = true; engine.turn += 1; }
        lastSent = "";
        schedule();
        return playing || caught;
      }
      case "returned": {
        const undo = generationOf(stamp);
        const back = Number(clock);
        const record = departed && undo > 0 && departed.generation === undo ? departed : null;
        departed = null;
        leaving = null;
        if (held && !reallyHidden()) unhold();
        if (engine) { engine.away = false; engine.turn += 1; if (engine.mark) repaint(engine.turn, RETURN_SETTLE_FRAMES); }
        if (autoFloat && undo > 0 && autoFloat.generation === undo) {
          if (inPictureInPicture(autoFloat.element)) {
            const floating = autoFloat.element;
            autoFloat = null;
            takeBackInline(floating);
          } else {
            autoFloat.returnedUntil = hereNow() + AUTO_FLOAT_WATCH_MS;
          }
        }
        if (record && isFinite(back)) {
          const due = [];
          record.elements.forEach((ranAt, one) => { if (ranAt > back + PROOF_MARGIN_MS && isPaused(one) && !isEnded(one)) due.push(one); });
          if (due.length) resumeUndone(due, undo);
        }
        lastSent = "";
        schedule();
        return true;
      }
      case "sync":
        return true;
      case "report":
        lastSent = "";
        schedule();
        return true;
      case "keepPlaying":
        keepsPlaying = Number(seconds) === 1;
        if (!keepsPlaying) { leaving = null; release(); }
        if (keepsPlaying) releaseClaims();
        return true;
      case "depart": {
        const generation = generationOf(stamp);
        if (!departed || departed.generation !== generation) departed = { generation, elements: new Map() };
        const ranAt = nativeNow();
        const flags = Number(seconds) || 0;
        const spared = flags & 1 ? element : null;
        const everyOne = new Set(playingNow);
        if (engine) engine.refs.forEach((ref) => { const one = ref.deref(); if (one) everyOne.add(one); else engine.refs.delete(ref); });
        try { document.querySelectorAll("audio, video").forEach((one) => everyOne.add(one)); } catch (_) {}
        let paused = 0;
        everyOne.forEach((one) => {
          if (engine && !(flags & 4 && fullscreenHolds(one)) && !isPlaying(one) && !isEnded(one) && !engine.pausedHere.has(one) && (engine.unasked.has(one) || (playingNow.has(one) && Date.now() - (askedPause.get(one) ?? -Infinity) > ASKED_PAUSE_MS))) claim(one);
          if (!isPlaying(one)) { playingNow.delete(one); return; }
          if (one === spared || inPictureInPicture(one) || (flags & 2 && one.webkitDisplayingFullscreen === true) || (flags & 4 && fullscreenHolds(one))) return;
          try { originalPause.call(one); paused += 1; departed.elements.set(one, ranAt); if (engine) engine.pausedHere.add(one); } catch (_) {}
        });
        leaving = null;
        return paused;
      }
      case "previous":
      case "next": {
        if (otherPlayback(element, stamp)) return false;
        const handler = actions.get(name === "previous" ? "previoustrack" : "nexttrack");
        if (!handler) return false;
        try { handler.call(navigator.mediaSession, { action: name === "previous" ? "previoustrack" : "nexttrack" }); } catch (_) {}
        return true;
      }
    }
    if (!element) { lastSent = ""; schedule(); return false; }
    switch (name) {
      case "play": {
        if (otherPlayback(element, stamp)) return false; else unclaim(element);
        const refused = () => { lastSent = ""; schedule(); };
        let answer;
        try { answer = originalPlay.call(element); } catch (_) { refused(); return false; }
        if (answer && typeof answer.catch === "function") answer.catch(refused);
        return true;
      }
      case "pause":
        if (otherPlayback(element, stamp)) return false;
        leaving = null;
        const alreadyPaused = !!engine && !!element && isPaused(element) && !isEnded(element);
        if (element) askedPause.set(element, Date.now());
        if (departed) departed.elements.delete(element);
        try { originalPause.call(element); } catch (_) {}
        if (alreadyPaused) claim(element); else if (engine && engine.away && element) { engine.mark = new WeakRef(element); watchRemovals(); }
        return true;
      case "skip": {
        if (otherPlayback(element, stamp)) return false;
        const step = Number(seconds);
        if (!isFinite(step) || Math.abs(step) > 30) return false;
        const duration = Number(read(elementDuration, element, 0));
        const now = Number(read(elementTime, element, 0)) || 0;
        const target = Math.max(0, isFinite(duration) && duration > 0 ? Math.min(duration - 0.25, now + step) : now + step);
        try { elementTime.set.call(element, target); } catch (_) {}
        schedule();
        return true;
      }
      case "pictureInPicture": {
        const generation = generationOf(stamp);
        autoFloat = generation > 0 ? { generation, element, returnedUntil: -Infinity } : null;
        try {
          if (typeof element.webkitSetPresentationMode === "function" && element.webkitSupportsPresentationMode("picture-in-picture")) element.webkitSetPresentationMode("picture-in-picture");
          else if (typeof element.requestPictureInPicture === "function") element.requestPictureInPicture().catch(() => schedule());
          else return false;
        } catch (_) { return false; }
        return true;
      }
      case "leavePictureInPicture":
        try {
          if (element.webkitPresentationMode === "picture-in-picture") element.webkitSetPresentationMode("inline");
          else if (document.pictureInPictureElement && typeof document.exitPictureInPicture === "function") document.exitPictureInPicture().catch(() => {});
        } catch (_) {}
        return true;
    }
    return false;
  };
  transport.listen(command);
  if (typeof transport.soundPaused === "function") transport.soundPaused(() => { leaving = null; if (engine) [...playingNow, ...[...engine.refs].map((ref) => ref.deref())].forEach((one) => { if (one && engineHeld(one)) claim(one); }); });
  send({ type: "hello", token, keepsPlaying });
})();
