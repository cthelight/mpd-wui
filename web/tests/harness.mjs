// Deterministic DOM/WebSocket/clock stub for driving web/js/app.js in Node.
//
// Virtual clock: setTimeout/setInterval/clearTimeout/clearInterval and
// performance.now() are replaced with an in-process scheduler, so lock/unlock
// cycles, heartbeat timeouts and backoff waits run instantly and reproducibly.
// Intervals re-arm on each tick. advance(ms) runs every job due within the
// window, in time order (with a runaway cap as a bug detector).
//
// The app keeps its own module-level state across events, which is the point:
// scenarios drive real user-like sequences (lock/unlock, close, messages,
// fetch failures) and assert behavior after each burst.

const NOW_START = 1_000_000_000;

// Real timers stay un-stubbed only for the safety of any external code;
// the app under test uses the virtual timers installed below.

// Handlers are registered once at module load; the active collectors are
// swapped per createApp call. (Registering per scenario would pile up
// process listeners and trip MaxListeners limits.)
let activeErrors = null;
let activeUnhandled = null;
process.on("uncaughtException", (err) => activeErrors?.push(err));
process.on("unhandledRejection", (err) => activeUnhandled?.push(err));

export async function createApp({ startNow = NOW_START, fetchBehavior: initialBehavior = "ok" } = {}) {
  let now = startNow;
  // jobs is an unsorted array; advance() picks the earliest non-cancelled job.
  // Interval jobs re-arm after firing (same id) unless the app cleared them.
  const jobs = [];
  const registry = new Map();
  let jobSeq = 0;

  const minWhen = () => {
    let best = Infinity;
    for (const j of jobs) if (!j.cancelled && j.when < best) best = j.when;
    return best;
  };

  function setTimeout(fn, ms = 0) {
    const id = ++jobSeq;
    const job = { id, when: now + Math.max(0, ms), fn, interval: null, cancelled: false };
    registry.set(id, job);
    jobs.push(job);
    return id;
  }

  function setInterval(fn, ms) {
    const id = ++jobSeq;
    const job = { id, when: now + Math.max(0, ms), fn, interval: ms, cancelled: false };
    registry.set(id, job);
    jobs.push(job);
    return id;
  }

  function cancelJob(id) {
    const job = registry.get(id);
    if (job) job.cancelled = true;
    const i = jobs.findIndex((j) => j.id === id);
    if (i >= 0) jobs.splice(i, 1);
  }

  function clearTimeout(id) { cancelJob(id); }
  function clearInterval(id) { cancelJob(id); }

  // Count pending interval jobs, for leak assertions.
  const intervalCount = () => jobs.filter((j) => j.interval && !j.cancelled).length;

  // Drain microtasks (promises created by event handlers). Microtask drains
  // are cheap and synchronous-ish; macrotasks are never needed — the app's
  // async paths only await fetch promises.
  async function flush() {
    for (let i = 0; i < 200; i++) {
      await Promise.resolve();
    }
  }

  // Run every job due within `ms`, in time order. After each batch, drain
  // microtasks so async handlers settle.
  async function advance(ms) {
    const target = now + ms;
    let iterations = 0;
    while (jobs.length && minWhen() <= target) {
      if (++iterations > 50_000) throw new Error("clock ran away — too many jobs");
      const min = minWhen();
      const job = jobs.find((j) => j.when === min && !j.cancelled);
      jobs.splice(jobs.indexOf(job), 1);
      now = job.when;
      try {
        job.fn();
      } catch (err) {
        throw new Error(`job threw: ${err?.stack || err}`);
      }
      // Re-arm unless the app cleared the interval inside the handler.
      if (job.interval && !job.cancelled) {
        job.when = now + job.interval;
        jobs.push(job);
      }
      await flush();
    }
    now = Math.max(now, target);
    await flush();
  }

  // Replace timers BEFORE the app imports and first calls them.
  globalThis.setTimeout = setTimeout;
  globalThis.setInterval = setInterval;
  globalThis.clearTimeout = clearTimeout;
  globalThis.clearInterval = clearInterval;

  // ---- browser stubs -----------------------------------------------------

  const listeners = { document: {}, window: {} };
  const sockets = [];

  const ELEMENT_FACTORY = () => {
    const el = {
      hidden: false, open: false, className: "", textContent: "", innerHTML: "",
      title: "", value: "", dataset: {}, style: {}, tagName: "DIV",
      classList: {
        _set: new Set(),
        add(c) { this._set.add(c); },
        remove(c) { this._set.delete(c); },
        toggle(c, force) { const want = force === undefined ? !this._set.has(c) : force; want ? this._set.add(c) : this._set.delete(c); },
        contains(c) { return this._set.has(c); },
      },
      addEventListener() {}, removeEventListener() {},
      remove() {}, focus() {}, appendChild() {},
      querySelector: () => ELEMENT_FACTORY(),
      querySelectorAll: () => [],
      setAttribute() {}, getAttribute: () => null,
      showModal() {}, close() {},
    };
    return el;
  };

  globalThis.window = {
    addEventListener: (t, cb) => { (listeners.window[t] ||= []).push(cb); },
    removeEventListener() {},
    matchMedia: () => ({ matches: false }),
    location: { protocol: "http:", host: "h", origin: "http://h", hash: "" },
  };
  globalThis.location = globalThis.window.location;
  globalThis.history = { pushState() {}, replaceState() {} };
  Object.defineProperty(globalThis, "navigator", {
    value: {
      wakeLock: { request: async () => ({ addEventListener() {}, release() {} }) },
    },
    configurable: true,
  });

  // getElementById memoizes per id so tests can inspect the elements the
  // app grabbed at import time (e.g. the outage banner).
  const byId = new Map();
  globalThis.document = {
    hidden: false,
    activeElement: null,
    querySelector: () => ELEMENT_FACTORY(),
    querySelectorAll: () => [],
    getElementById: (id) => {
      if (!byId.has(id)) byId.set(id, ELEMENT_FACTORY());
      return byId.get(id);
    },
    createElement: () => ELEMENT_FACTORY(),
    addEventListener: (t, cb) => { (listeners.document[t] ||= []).push(cb); },
    removeEventListener() {},
    body: ELEMENT_FACTORY(),
  };

  class FakeWS {
    static OPEN = 1;
    static CONNECTING = 0;
    static CLOSED = 3;
    constructor(url) {
      this.url = url;
      this.readyState = 0;
      this.onopen = null; this.onmessage = null; this.onclose = null; this.onerror = null;
      sockets.push(this);
    }
    close() {
      if (this.readyState === 3) return;
      this.readyState = 3;
      if (this.onclose) this.onclose();
    }
    open() {
      this.readyState = 1;
      if (this.onopen) this.onopen();
    }
    message(data) {
      if (this.onmessage) this.onmessage({ data });
    }
  }
  globalThis.WebSocket = FakeWS;
  globalThis.performance = { now: () => now };

  // fetchBehavior: "ok" | "http" | "network" | "abort"
  let fetchBehavior = initialBehavior;
  const fetches = [];
  globalThis.fetch = async () => {
    fetches.push({ when: now, behavior: fetchBehavior });
    if (fetchBehavior === "network") throw new TypeError("Failed to fetch");
    if (fetchBehavior === "http") return { ok: false, status: 502, statusText: "Bad gateway", json: async () => ({ error: "server down" }) };
    if (fetchBehavior === "empty") return { ok: true, status: 200, json: async () => ({ status: null, song: null }) };
    return { ok: true, status: 200, json: async () => ({ status: { state: "play", volume: 50, elapsed: 10, time: 100 }, song: { id: 1, title: "t", file: "f" } }) };
  };

  const errors = [];
  const unhandled = [];
  activeErrors = errors;
  activeUnhandled = unhandled;

  const appUrl = new URL("../js/app.js", import.meta.url);
  // Cache-bust so each scenario gets a fresh module instance.
  await import(`${appUrl.href}?run=${Math.random()}`);

  const lastSocket = () => sockets[sockets.length - 1];

  function fireDocument(type) {
    for (const cb of (listeners.document[type] || [])) cb();
  }
  function fireWindow(type) {
    for (const cb of (listeners.window[type] || [])) cb();
  }

  function liveSockets() {
    return sockets.filter((ws) => ws.readyState !== 3 && (ws.onopen || ws.onmessage || ws.onclose));
  }

  return {
    _debugIntervals: () => jobs.filter((j) => j.interval && !j.cancelled).map((j) => ({ id: j.id, interval: j.interval, when: j.when })),
    // Time
    now: () => now,
    advance,
    flush,
    intervalCount,
    jobCount: () => jobs.length,
    elementById: (id) => byId.get(id) ?? null,
    errors,
    unhandled,
    // Stubs
    sockets,
    lastSocket,
    liveSockets,
    fetches,
    document: globalThis.document,
    window: globalThis.window,
    errors,
    setFetchBehavior(b) { fetchBehavior = b; },
    // Events
    fireDocument,
    fireWindow,
    lock() {
      globalThis.document.hidden = true;
      fireDocument("visibilitychange");
    },
    unlock() {
      globalThis.document.hidden = false;
      fireDocument("visibilitychange");
    },
    online() { fireWindow("online"); },
    openCurrent() {
      const ws = lastSocket();
      if (ws && ws.readyState === 0) ws.open();
      return ws;
    },
    messageCurrent(type, fresh = true) {
      const ws = lastSocket();
      if (ws && ws.readyState === 1) ws.message(JSON.stringify({
        type,
        snapshot: {
          status: { state: "play", volume: 50, elapsed: 10, time: 100 },
          song: { id: 1, title: "t", file: "f", artist: "a" },
        },
        fresh,
      }));
      return ws;
    },
    closeCurrent() {
      const ws = lastSocket();
      if (ws) ws.close();
      return ws;
    },
    // Assertions for invariants
    assertNoLeaks() {
      const live = liveSockets();
      if (live.length > 1) throw new Error(`expected at most one live socket, got ${live.length}: ${live.map((w) => w.readyState).join(",")}`);
      // Intervals alive = one app tick + at most one guard per live socket.
      // Anything more means a leaked guard from an abandoned generation.
      const expected = 1 + live.length;
      const liveIntervals = intervalCount();
      if (liveIntervals > expected) throw new Error(`too many interval(s) alive: ${liveIntervals}, expected <= ${expected}`);
    },
    async settle() {
      // Drain real microtasks after the burst.
      await flush();
    },
  };
}
