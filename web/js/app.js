// mpd-wui app entry: mounts views, wires the WebSocket status stream.
import { get, post, setNetworkErrorHook, setStallHook, describeError } from "./api.js";
import { config } from "./config.js";
import { mountNowPlaying, renderMiniPlayer } from "./nowplaying.js";
import { mountQueue } from "./queue.js";
import { mountLibrary } from "./library.js";
import { mountSettings } from "./settings.js";
import { defaultLibraryRoute, parseRoute, routeToHash } from "./router.js";
import { toast } from "./util.js";

function fail(err) {
  toast(describeError(err));
}

const state = {
  // Starts null (not "nowplaying") so the initial applyRoute always counts as a
  // switch and mounts the default view's pane. A pre-seeded "nowplaying" would
  // make the first apply a no-op, leaving the Now Playing page empty until the
  // user navigated away and back.
  view: null,
  snapshot: null,
  lastSync: 0,
};

// Screen wake lock: the app is built around media playback, and a phone
// screen turning off during a song wastes the playback. Request the lock while
// playing; release when paused/stopped. Best-effort — the API is not universal
// and locking while hidden can fail, so failures are swallowed and retried on
// resume.
let wakeLock = null;
async function syncWakeLock(playing) {
  if (!playing) {
    if (wakeLock) {
      try {
        wakeLock.release();
      } catch {
        // Already released.
      }
      wakeLock = null;
    }
    return;
  }
  if (wakeLock || !("wakeLock" in navigator)) return;
  try {
    wakeLock = await navigator.wakeLock.request("screen");
    wakeLock.addEventListener("release", () => {
      wakeLock = null;
    });
  } catch {
    wakeLock = null;
  }
}

const viewEl = document.getElementById("view");
const miniEl = document.getElementById("minibar");
const connEl = document.querySelector(".conn");
const bannerEl = document.getElementById("conn-banner");
const bannerMsg = document.querySelector("[data-banner-msg]");

// MPD reachability is distinct from the WebSocket link being open: the server
// can push a stale snapshot while MPD is down. The dot + banner surface the
// MPD state; nothing caches it across a reconnect (see the onopen probe).

// A probe can fail transiently — right after unlock the network is often
// still re-associating — and nothing else would retry it: a connected socket
// produces no new onopen, and Android frequently fires no `online` event when
// Wi-Fi returns. Without a retry the banner would stick on a healthy server
// until manual reload, reading as "reconnect failed" when it did not.
//
// While the banner is up, re-probes escalate: 2s after the previous failure,
// doubling up to a 30s cap. The tight early rungs catch the re-association
// window (seconds wide) as soon as it closes; the cap keeps a genuinely dead
// server or MPD calm — those self-heal via the authoritative
// `disconnected`/`reconnected` notices and the WebSocket backoff loop anyway.
// A success resets the ladder. Single-flighted, so a slow probe cannot stack
// up; and every server message that arrives while the banner is up triggers
// an immediate re-check — positive evidence the server is alive makes the
// last probe result stale, whatever rung the ladder is on. A *fresh* `status`
// frame goes one step further: it is proof about MPD itself, so it clears the
// banner outright instead of merely re-checking (see `proofCount` below).
const REPROBE_START_MS = 2_000;
const REPROBE_MAX_MS = 30_000;
let reprobeTimer = null;
let reprobeDelayMs = REPROBE_START_MS;
// Whether MPD is currently believed unreachable (banner showing). Drives only
// *when* to re-check — never skips a probe or substitutes for one. Two pieces
// of evidence can clear the banner: a successful probe, and a fresh `status`
// frame off the WebSocket (see `proofCount` below).
let bannerUp = false;

// A `status` frame the server just fetched from MPD (`fresh !== false`) is
// end-to-end proof: the server's command connection — the very channel the
// probe measures — answered, and the answer arrived over this socket. While
// the banner is up, that supersedes the last probe verdict directly; without
// it, a probe whose HTTP path is the broken part (a jammed fetch pool, a
// wedged response) could hold the banner on a server that is demonstrably
// pushing live state — "it stayed for a while; a refresh fixed it". The
// counter also retires any probe that started before the frame arrived (see
// `doProbeMpd`): its verdict describes a window the proof has superseded.
// The cached-fallback initial frame (`fresh === false`) proves nothing about
// MPD and is deliberately ignored here.
let proofCount = 0;

function scheduleReprobe() {
  if (reprobeTimer) return;
  reprobeTimer = setTimeout(() => {
    reprobeTimer = null;
    probeMpd();
  }, reprobeDelayMs);
}

function setMpd(up, message) {
  // The dot is color-only, so carry the state in an accessible label (and a
  // tooltip) as well; the banner below announces the outage as a live region.
  const label = up ? "MPD connected" : `MPD unreachable${message ? `: ${message}` : ""}`;
  // `bannerUp` tracks the *banner* — showing ⇔ MPD believed down — so it is
  // the negation of `up`. Inverting this once made the fresh-frame proof and
  // re-probe branches fire on a *healthy* connection: every command's status
  // frame re-synced all mounted views, reloading the visible list pane and
  // jumping it back to the top — while a real outage got neither branch.
  bannerUp = !up;
  if (connEl) {
    connEl.classList.toggle("up", up);
    connEl.setAttribute("aria-label", label);
    connEl.title = label;
  }
  if (!bannerEl) return;
  if (up) {
    bannerEl.hidden = true;
    if (reprobeTimer) {
      clearTimeout(reprobeTimer);
      reprobeTimer = null;
    }
    reprobeDelayMs = REPROBE_START_MS;
  } else {
    if (bannerMsg) bannerMsg.textContent = message || "MPD is unreachable";
    bannerEl.hidden = false;
    scheduleReprobe();
  }
}

// `/status` queues behind a dead command connection for up to the server's
// 60s command timeout, so bound the probe client-side to keep the banner
// responsive. A successful probe doubles as a state refresh. The resolved
// boolean tells the caller whether the server answered — on (re)connect, only
// a successful probe should trigger a view re-sync (see `socket.onopen`).
//
// Single-flight: the initial probe (loadInitial) and the WebSocket's onopen
// probe fire nearly simultaneously at startup; without this both would fetch
// `/status` back to back.
let probeInFlight = null;
function probeMpd() {
  if (probeInFlight) return probeInFlight;
  probeInFlight = doProbeMpd().finally(() => {
    probeInFlight = null;
  });
  return probeInFlight;
}

async function doProbeMpd() {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 8000);
  const proofAtStart = proofCount;
  try {
    setSnapshot(await get("/status", undefined, controller.signal));
    setMpd(true);
    return true;
  } catch (err) {
    // A fresh snapshot proved MPD alive after this probe started: the banner
    // was already cleared on that evidence, and this stale verdict must not
    // re-raise it — the HTTP path can be the broken part while MPD and the
    // socket are fine.
    if (proofCount !== proofAtStart) return false;
    // Push the next re-probe one rung out *before* setMpd, so the schedule it
    // creates uses the doubled delay: 2s, 4s, 8s, … up to the cap.
    reprobeDelayMs = Math.min(reprobeDelayMs * 2, REPROBE_MAX_MS);
    setMpd(false, describeError(err));
    return false;
  } finally {
    clearTimeout(timer);
  }
}

// While a command is in flight, disable the transport and mode buttons so a
// slow/hung request cannot be queued behind a flood of identical clicks.
let pending = 0;
function setPending(delta) {
  pending = Math.max(0, pending + delta);
  const busy = pending > 0;
  document.querySelectorAll(".ctl, .mode").forEach((button) => (button.disabled = busy));
}

function send(path, body) {
  setPending(1);
  post(path, body)
    .catch((err) => {
      fail(err);
      // The command did not land — and the UI may be showing a state MPD
      // never applied or never confirmed: a tap can race the wake, with the
      // snapshot predating the lock (playPause decides play-vs-pause from
      // it). Re-sync so the next tap decides against the truth, the same
      // contract the optimistic actions below keep.
      get("/status").then(setSnapshot).catch(() => {});
    })
    .finally(() => setPending(-1));
}

const actions = {
  playPause() {
    const status = state.snapshot?.status;
    if (!status) {
      // No snapshot yet (first load during an outage): the transport buttons
      // are visible from the start, so a silent no-op reads as a broken
      // control. Say what is happening instead.
      toast("Still connecting to MPD — try again in a moment");
      return;
    }
    if (status.state === "play") send("/pause", { state: true });
    else send("/play", {});
  },
  next() {
    send("/next", {});
  },
  previous() {
    send("/previous", {});
  },
  stop() {
    send("/stop", {});
  },
  seek(time) {
    // Optimistic: move the playhead immediately, then resync from the server
    // if MPD rejects the seek (same pattern as `toggleOption` below).
    if (state.snapshot) {
      state.snapshot.status.elapsed = time;
      state.lastSync = performance.now();
      mountedViews.forEach((view) => view.progress(time));
    }
    setPending(1);
    post("/seek", { time })
      .catch((err) => {
        fail(err);
        get("/status").then(setSnapshot).catch(() => {});
      })
      .finally(() => setPending(-1));
  },
  volume(value) {
    if (state.snapshot) state.snapshot.status.volume = value;
    setPending(1);
    post("/volume", { value })
      .catch((err) => {
        fail(err);
        get("/status").then(setSnapshot).catch(() => {});
      })
      .finally(() => setPending(-1));
  },
  toggleOption(key) {
    if (!state.snapshot) return;
    const next = !state.snapshot.status[key];
    state.snapshot.status[key] = next;
    renderSnapshot();
    setPending(1);
    post("/options", { [key]: next })
      .catch((err) => {
        // The command failed: re-sync with the server instead of keeping
        // a state MPD never applied.
        fail(err);
        get("/status").then(setSnapshot).catch(() => {});
      })
      .finally(() => setPending(-1));
  },
};

let mountedViews = [];
let miniView = renderMiniPlayer(miniEl, actions, navigate);
mountedViews.push(miniView);

function renderSnapshot() {
  if (!state.snapshot) return;
  for (const view of mountedViews) {
    try {
      view.update(state.snapshot);
    } catch (err) {
      // A view must not take down the snapshot stream for every other view.
      console.error("view update failed", err);
    }
  }
}

const announceEl = document.getElementById("np-announce");
// Track changes are otherwise a silent text swap; announce them through the
// hidden live region so screen-reader users hear what started playing.
let lastAnnouncedSong = null;

function setSnapshot(snapshot) {
  state.snapshot = snapshot;
  state.lastSync = performance.now();
  renderSnapshot();
  syncWakeLock(snapshot?.status?.state === "play");
  const song = snapshot?.song;
  const name = song?.title || (song?.file ? song.file.split("/").pop() : "");
  const shortName = name.length > 60 ? name.slice(0, 60) + "…" : name;
  document.title = shortName ? `${shortName} · ${config.appTitle}` : config.appTitle;

  // Only announce when the song itself changes — status snapshots arrive on
  // every play/pause/seek, and repeating the same title would be noise.
  const songKey = song ? `${song.id ?? ""}|${song.file ?? ""}` : null;
  if (announceEl && songKey !== lastAnnouncedSong) {
    lastAnnouncedSong = songKey;
    announceEl.textContent = song
      ? `Now playing: ${name}${song.artist ? ` — ${song.artist}` : ""}`
      : "Stopped";
  }
}

function interpolatedElapsed() {
  const status = state.snapshot?.status;
  if (!status) return 0;
  if (status.state !== "play") return status.elapsed || 0;
  const delta = (performance.now() - state.lastSync) / 1000;
  const elapsed = (status.elapsed || 0) + delta;
  return status.time ? Math.min(elapsed, status.time) : elapsed;
}

// Each main view is mounted once (lazily) into its own pane and kept alive, so
// switching tabs preserves scroll position and in-flight state (browse path,
// collection stack, search query) instead of tearing the view down.
const viewPanes = {};

function ensureView(name) {
  if (viewPanes[name]) return;
  const pane = document.createElement("div");
  pane.className = "view-pane";
  // Complete the tablist pattern: each pane is the tabpanel its tab points
  // at (see `aria-controls` in index.html).
  pane.id = `panel-${name}`;
  pane.setAttribute("role", "tabpanel");
  pane.setAttribute("aria-labelledby", `tab-${name}`);
  pane.hidden = true;
  viewEl.appendChild(pane);
  viewPanes[name] = pane;

  if (name === "nowplaying") {
    const view = mountNowPlaying(pane, actions, navigate);
    if (state.snapshot) view.update(state.snapshot);
    mountedViews.push(view);
  } else if (name === "queue") {
    mountedViews.push(mountQueue(pane, state, navigate));
  } else if (name === "library") {
    // The pane is only mounted while it is the active view, so the current
    // route is a library route; passing it in makes a deep link apply its
    // full state instead of loading the default tab first.
    libraryView = mountLibrary(pane, navigate, currentRoute);
    mountedViews.push(libraryView);
  } else if (name === "settings") {
    mountedViews.push(mountSettings(pane));
  }
}

function renderView() {
  ensureView(state.view);
  for (const name in viewPanes) viewPanes[name].hidden = name !== state.view;
}

// Navigation is driven by the location hash (see router.js): every view
// change is a history entry, so the browser back/forward buttons undo (and
// redo) navigation steps, and any view reloads and shares as a URL.
let currentHash = "";
let currentRoute = null;
let libraryView = null;

function applyRoute(route) {
  currentRoute = route;
  const switched = route.view !== state.view;
  state.view = route.view;
  // Synced on every apply (not just on a switch) so the first apply — which
  // may re-select an already-active tab — still lands on a consistent state.
  // The tabindex roams with the selection (WAI-ARIA tabs pattern): only the
  // active tab is in the tab order, arrow keys move between them (below).
  document.querySelectorAll(".tab").forEach((button) => {
    const active = button.dataset.view === route.view;
    button.classList.toggle("active", active);
    button.setAttribute("aria-selected", active ? "true" : "false");
    button.tabIndex = active ? 0 : -1;
  });
  if (switched) renderView();
  if (route.view === "library") libraryView?.restore(route);
}

function navigate(route, replace = false) {
  const hash = routeToHash(route);
  if (hash === currentHash) return false;
  if (replace) history.replaceState(null, "", hash);
  else history.pushState(null, "", hash);
  currentHash = hash;
  applyRoute(route);
  return true;
}

// Reconnect cannot rely on `onclose` alone. When the phone locks — or the
// network switches/half-drops — the TCP link can die *silently*: no close
// frame is exchanged, and the browser keeps the socket object OPEN forever,
// because this page never sends anything on it (the stream is server→client)
// and protocol-level pings are answered below JavaScript. That used to leave
// the app sitting on a dead socket after unlock — "permanently disconnected"
// until a manual reload.
//
// The liveness layer below covers the gap with one loop per connection
// generation and one entry point (`dial`). The pieces it relies on:
//
// 1. The server sends an app-level `heartbeat` message every 30s (see
//    crates/mpd-api/src/ws.rs), so link freshness is measurable in JS.
// 2. A per-socket guard closes it on a stale beat or an outstayed handshake
//    (network half-up after wake).
// 3. `visibilitychange`/`online` wake up immediately on unlock/connectivity
//    return and redial with a much shorter staleness threshold than the
//    guard, because after a lock of any length a dead socket must not keep
//    the UI looking alive (see RESUME_STALE_MS below).
// 4. A network-level API failure reclaims the socket outright (see the
//    `setNetworkErrorHook` registration below): the HTTP path and the
//    WebSocket ride the same origin and path, so a failed fetch while the
//    socket reports OPEN is proof the socket is a zombie.
// 5. While the MPD banner is up, probes retry on an escalating ladder and
//    every server message triggers an immediate re-check, so a probe that
//    failed during the network's re-association window cannot stick the
//    banner on a healthy server (see the re-probe block above).
// 6. A `status` frame the server just fetched from MPD (`fresh`) is
//    end-to-end proof — the command connection answered and the frame
//    arrived — so while the banner is up it clears the banner directly,
//    instead of re-probing through an HTTP path that may be the broken part
//    (see `proofCount` above).

// One owner per connection generation. The loop owns socket creation,
// handshake timeout, stale-heartbeat timeout and backoff — callers that need
// the link re-established (resume, connectivity, network error) bump the
// generation and restart the loop rather than each running their own check.
//
// A silently dead socket is found two ways: the per-socket guard closes it
// (stale beat, outstayed handshake), and wake/online handlers redial
// immediately rather than waiting out the guard tick.
//
// Liveness timestamps use the monotonic performance.now() clock, never the
// wall clock: NTP re-syncs (common right after a phone unlocks and the
// network re-establishes) can jump it backwards, which would freeze the
// staleness checks on a link that is in fact dead.
const HEARTBEAT_TIMEOUT_MS = 120_000;
// A handshake that never completes means the network is half-up — common
// right after a phone wakes from lock. Give up and back off rather than
// waiting on the browser's own (much longer) TCP timeout.
const CONNECT_TIMEOUT_MS = 15_000;
const GUARD_INTERVAL_MS = 10_000;
// Resume threshold: one missed 30s beat plus margin. The guard's 120s is
// deliberately slow for a link observed mid-session, but far too slow after
// a lock: a socket that died silently during a short lock would keep the UI
// looking alive (green dot, interpolated progress) for up to two minutes.
// A link that truly survived the freeze shows a recent beat — heartbeats
// received while hidden are dispatched on resume — so anything older gets
// replaced; one wasted handshake beats two minutes of dead UI.
const RESUME_STALE_MS = 45_000;

let socket = null; // The live socket; null while it is dead or abandoned
let generation = 0; // Bumped on every restart; guards the loop's handlers
let lastBeat = 0; // When the current socket last sent anything
let wsOpenedAt = 0; // When the current socket was created (handshake cap)
let guard = null; // Interval id for the live socket's guard; cleared immediately on abandon

function dispatchMessage(data) {
  let message;
  try {
    message = JSON.parse(data);
  } catch {
    return;
  }
  // A fresh status frame is end-to-end proof that MPD answered the server's
  // command connection and the answer reached us. If the outage banner is
  // up, clear it on that evidence now — the probe's HTTP path may be the
  // very part that is broken, and re-probing through it could never clear
  // the banner. Runs before the re-probe trigger below, so a frame that
  // clears the banner does not also fire a redundant probe.
  if (message.type === "status" && message.snapshot && message.fresh !== false && bannerUp) {
    proofCount += 1;
    setMpd(true);
    // Notices missed while the path was down are lost — `database-changed`
    // included — so re-sync the list views: the same contract a successful
    // onopen probe keeps.
    mountedViews.forEach((view) => view.refresh?.());
  }
  // Positive evidence the server is reachable: if the outage banner is
  // still up, the last probe result is stale — re-check now instead of
  // waiting for the next ladder rung. Runs before the dispatch below, so a
  // `disconnected` notice (which raises the banner in the same dispatch)
  // does not immediately trigger a probe; single-flight dedupes the rest.
  if (bannerUp) probeMpd();
  if (message.type === "status" && message.snapshot) {
    setSnapshot(message.snapshot);
  } else if (message.type === "disconnected") {
    // Server→MPD command connection lost; authoritative for MPD health.
    setMpd(false, "MPD connection lost");
  } else if (message.type === "reconnected") {
    setMpd(true);
  } else if (message.type === "database-changed") {
    mountedViews.forEach((view) => view.refresh?.());
  }
}

function dial() {
  // Abandon any current generation and start a fresh attempt. Safe to call
  // at any time — stale generation checks make the old callbacks no-ops.
  generation += 1;
  const gen = generation;
  let attempts = 0;

  const old = socket;
  if (old) {
    old.onopen = null;
    old.onmessage = null;
    old.onclose = null;
    old.onerror = null;
    if (guard !== null) {
      clearInterval(guard);
      guard = null;
    }
    try {
      old.close();
    } catch {
      // Already closed or closing — nothing to do.
    }
  }
  socket = null;

  let ws;
  try {
    ws = new WebSocket(config.wsUrl(location.protocol, location.host));
  } catch {
    // Synchronous construction failure must not kill the loop — same
    // contract as every other transient failure.
    attempts += 1;
    setTimeout(() => {
      if (gen === generation) dial();
    }, Math.min(750 * 2 ** (attempts - 1), 10_000));
    return;
  }
  socket = ws;
  wsOpenedAt = performance.now();
  lastBeat = wsOpenedAt;

  // One guard for THIS socket: close it on a stale beat or an outstayed
  // handshake. dial() clears it immediately on abandonment, so an abandoned
  // socket never leaves an interval ticking.
  guard = setInterval(() => {
    if (gen !== generation) {
      clearInterval(guard);
      guard = null;
      return;
    }
    if (ws.readyState === WebSocket.OPEN && performance.now() - lastBeat > HEARTBEAT_TIMEOUT_MS) {
      ws.close();
    } else if (ws.readyState === WebSocket.CONNECTING && performance.now() - wsOpenedAt > CONNECT_TIMEOUT_MS) {
      ws.close();
    }
  }, GUARD_INTERVAL_MS);

  ws.onopen = () => {
    if (gen !== generation) return;
    lastBeat = performance.now();
    attempts = 0;
    // A successful handshake is direct evidence the network just came up —
    // TCP connected and the HTTP upgrade completed. Reset the re-probe
    // ladder so failures right after the wake retry tight (2s) instead of
    // inheriting a rung escalated by fast failures during the down window;
    // a probe that fails from here escalates again from the fresh rung.
    reprobeDelayMs = REPROBE_START_MS;
    // The link is up, but MPD's state is unknown: `disconnected`/
    // `reconnected` notices travel over this very link, so the ones
    // delivered while it was dead are lost and no cached value survives a
    // reconnect. Probe on every (re)open; the probe is single-flighted,
    // so the startup pair (loadInitial + onopen) still costs one request.
    // On success, also re-sync the mounted list views: notices missed
    // while the link was dead are lost — `database-changed` included,
    // which is what normally refreshes them — so after an outage the
    // views could otherwise show pre-outage state indefinitely.
    probeMpd().then((up) => {
      if (up && gen === generation) {
        mountedViews.forEach((view) => view.refresh?.());
      }
    });
  };
  ws.onmessage = (event) => {
    if (gen !== generation) return;
    lastBeat = performance.now();
    dispatchMessage(event.data);
  };
  ws.onclose = () => {
    if (gen !== generation) return;
    clearInterval(guard);
    guard = null;
    socket = null;
    // The link dropped. MPD state is unknown until we reach the server again
    // (the next onopen probes); surface that now, then back off and redial.
    setMpd(false, "Lost connection to mpd-wui");
    attempts += 1;
    setTimeout(() => {
      if (gen === generation) dial();
    }, Math.min(750 * 2 ** (attempts - 1), 10_000));
  };
}

// Back to the foreground (unlock, tab refocus) or connectivity returning:
// the link may have died while the page was frozen, so act now instead of
// waiting out the guard tick.
//
// - A fresh OPEN socket (beat within RESUME_STALE_MS) survived the freeze:
//   probe as a canary. Its failure path reclaims the socket through the
//   network-error hook below, and any other failure raises the banner (which
//   retries on the ladder).
// - Anything else (dead, CONNECTING outstayed, stale): redial now. The
//   backoff delay exists to space retries against a dead server; a wake
//   just proved we can reach it.
function wakeUp() {
  syncWakeLock(state.snapshot?.status?.state === "play");
  if (socket && socket.readyState === WebSocket.OPEN && performance.now() - lastBeat <= RESUME_STALE_MS) {
    probeMpd();
    return;
  }
  dial();
}

document.addEventListener("visibilitychange", () => {
  if (document.hidden) return;
  wakeUp();
});

window.addEventListener("online", wakeUp);

// The API layer reports network-level failures (fetch rejected before any
// HTTP response): the path to the server is broken, and the WebSocket rides
// the same path — a socket still reporting OPEN is almost certainly a zombie.
// Reclaim it immediately instead of waiting for its heartbeats to age out;
// this turns "tap a control after unlock, get an error toast, UI stays dead"
// into an instant reconnect. HTTP error statuses and timeouts deliberately do
// not fire this (a wedged MPD must not churn a healthy WebSocket).
setNetworkErrorHook(() => {
  if (socket?.readyState === WebSocket.OPEN) dial();
});

function loadInitial() {
  probeMpd();
}

// The library tab resumes the library where it was left (active tab, files
// path, collection drill or search), since its pane is kept alive.
function libraryRoute() {
  return libraryView?.route() ?? defaultLibraryRoute();
}

document.querySelectorAll(".tab").forEach((button) => {
  button.addEventListener("click", () => {
    const view = button.dataset.view;
    navigate(view === "library" ? libraryRoute() : { view });
  });
});

// Keyboard support for the tablist: arrows/Home/End move focus and activate,
// as the WAI-ARIA tabs pattern requires. stopPropagation keeps the global
// seek/volume arrow shortcuts from swallowing the keys while a tab has focus.
const tablist = document.querySelector(".tabs");
tablist?.addEventListener("keydown", (event) => {
  const tabs = [...tablist.querySelectorAll(".tab")];
  const pos = tabs.indexOf(document.activeElement);
  if (pos < 0) return;
  let next;
  switch (event.key) {
    case "ArrowRight":
      next = (pos + 1) % tabs.length;
      break;
    case "ArrowLeft":
      next = (pos - 1 + tabs.length) % tabs.length;
      break;
    case "Home":
      next = 0;
      break;
    case "End":
      next = tabs.length - 1;
      break;
    default:
      return;
  }
  event.preventDefault();
  event.stopPropagation();
  tabs[next].focus();
  tabs[next].click();
});

// The wordmark is the app's home affordance: clicking it returns to the Now
// Playing view, matching the mini-player's art/track-info shortcut.
document.querySelector(".wordmark")?.addEventListener("click", () => {
  navigate({ view: "nowplaying" });
});

// Mobile keyboard: 100dvh already shrinks #app to the visible viewport; this
// only makes sure the focused field stays visible (the browser may not scroll
// a programmatic focus when the keyboard opens).
if (window.visualViewport) {
  window.visualViewport.addEventListener("resize", () => {
    const el = document.activeElement;
    if (el && !el.closest(".topbar, .minibar") && typeof el.scrollIntoView === "function") {
      el.scrollIntoView({ block: "nearest" });
    }
  });
}

// Skip link: focus the main region so keyboard users do not have to tab
// through the whole topbar. A button (not href="#view") because the hash is
// the app's router — a fragment link would navigate views.
document.querySelector("[data-skip]")?.addEventListener("click", () => viewEl.focus());

document.querySelector("[data-banner-retry]")?.addEventListener("click", () => {
  probeMpd();
});

// Keyboard-shortcuts help dialog. showModal() gives us focus trapping and
// Escape-to-close for free; clicking the backdrop (the dialog element itself)
// also closes it.
const shortcutsDialog = document.getElementById("shortcuts-dialog");
function openShortcuts() {
  if (shortcutsDialog && !shortcutsDialog.open) shortcutsDialog.showModal();
}
document.querySelector("[data-help]")?.addEventListener("click", openShortcuts);
shortcutsDialog?.querySelector("[data-close]")?.addEventListener("click", () => shortcutsDialog.close());
shortcutsDialog?.addEventListener("click", (event) => {
  if (event.target === shortcutsDialog) shortcutsDialog.close();
});

// Keys typed into a field must never trigger a shortcut.
function isTextEntry(target) {
  return Boolean(target?.closest?.("input, textarea, select, [contenteditable='true']"));
}

// Controls that consume Space/arrows natively (buttons, links, tabs, switches,
// focusable rows). The global shortcuts must not steal those keys from them —
// otherwise a focused button cannot be activated with Space and a focused list
// row cannot be navigated with the arrow keys.
function controlOwnsKey(target) {
  return Boolean(
    target?.closest?.(
      "button, a[href], summary, [role='button'], [role='tab'], [role='switch'], " +
        "[role='option'], [role='menuitem'], [tabindex]"
    )
  );
}

function seekBy(delta) {
  const status = state.snapshot?.status;
  if (!status?.time) return;
  const elapsed = (status.elapsed || 0) + delta;
  actions.seek(Math.min(status.time, Math.max(0, elapsed)));
}

function adjustVolume(delta) {
  const current = state.snapshot?.status?.volume ?? 0;
  actions.volume(Math.min(100, Math.max(0, current + delta)));
}

// Global playback shortcuts. They fire only when focus is not in a text field
// and, for Space/arrows, not on a control that uses those keys itself; the
// letter shortcuts (n/p/s/r) conflict with nothing, so they stay available.
document.addEventListener("keydown", (event) => {
  if (event.metaKey || event.ctrlKey || event.altKey) return;
  // Let focused rows (library drill rows) handle Enter/Space themselves.
  if (event.defaultPrevented) return;
  if (isTextEntry(event.target)) return;
  const owns = controlOwnsKey(event.target);
  switch (event.key) {
    case " ":
      if (owns) return;
      event.preventDefault();
      actions.playPause();
      break;
    case "ArrowLeft":
      if (owns) return;
      event.preventDefault();
      seekBy(-10);
      break;
    case "ArrowRight":
      if (owns) return;
      event.preventDefault();
      seekBy(10);
      break;
    case "ArrowUp":
      if (owns) return;
      event.preventDefault();
      adjustVolume(5);
      break;
    case "ArrowDown":
      if (owns) return;
      event.preventDefault();
      adjustVolume(-5);
      break;
    case "n":
    case "N":
      actions.next();
      break;
    case "p":
    case "P":
      actions.previous();
      break;
    case "s":
    case "S":
      actions.stop();
      break;
    case "r":
    case "R":
      actions.toggleOption("repeat");
      break;
    case "?":
      openShortcuts();
      break;
  }
});

function onHistoryChange() {
  // Back/forward (popstate) and a hand-edited hash (hashchange) both land
  // here; the hash guard makes the double-fire of a single traversal a no-op.
  const hash = location.hash;
  if (hash === currentHash) return;
  currentHash = hash;
  applyRoute(parseRoute(hash));
}
window.addEventListener("popstate", onHistoryChange);
window.addEventListener("hashchange", onHistoryChange);

// Initial route: a reloaded or shared deep link applies immediately, and the
// hash is normalized so the bar always reflects the current view.
{
  const route = parseRoute(location.hash);
  currentHash = routeToHash(route);
  if (location.hash !== currentHash) history.replaceState(null, "", currentHash);
  applyRoute(route);
}
loadInitial();
dial();

setInterval(() => {
  if (document.hidden || !state.snapshot) return;
  const elapsed = interpolatedElapsed();
  for (const view of mountedViews) {
    try {
      view.progress(elapsed);
    } catch (err) {
      console.error("view progress failed", err);
    }
  }
}, 250);
