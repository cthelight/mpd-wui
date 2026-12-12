import { get, post } from "./api.js";
import { icon } from "./icons.js";
import { formatTime } from "./nowplaying.js";
import { escapeHtml, toast } from "./util.js";
import { COLLECTION_TYPES, defaultLibraryRoute, labelFor, routeToHash } from "./router.js";

function targetForValue(key, value) {
  if (key === "artist") return { artist: value };
  if (key === "albumartist") return { albumartist: value };
  if (key === "album") return { album: value };
  if (key === "genre") return { genre: value };
  if (key === "date") return { date: value };
  return { path: value };
}

// MPD reports the track as "3" or "3/12"; the list column only wants the
// disc-side number.
function trackNumber(song) {
  if (!song?.track) return "";
  return String(song.track).split("/")[0].trim();
}

function songData(song) {
  const title = song.title || song.file.split("/").pop() || song.file || "Unknown track";
  const subtitle = [song.artist, song.album].filter(Boolean).join(" — ");
  return {
    kind: "song",
    target: { path: song.file },
    title,
    subtitle,
    track: trackNumber(song),
    time: song.time,
    drill: false,
  };
}

function dirData(entry) {
  // MPD's `lsinfo` often omits per-directory `songcount`/`playtime`; only show
  // the subtitle for the values that are actually known (avoid "0 tracks · 0:00").
  const parts = [];
  if (entry.songcount != null) parts.push(`${entry.songcount} tracks`);
  if (entry.playtime != null) parts.push(formatTime(entry.playtime));
  return {
    kind: "dir",
    target: { path: entry.path },
    title: entry.path.split("/").pop() || entry.path,
    subtitle: parts.join(" · "),
    drill: true,
    path: entry.path,
  };
}

function fileData(entry) {
  const song = entry.song;
  const title = song
    ? song.title || entry.path.split("/").pop() || entry.path
    : entry.path.split("/").pop() || entry.path;
  const subtitle = song ? [song.artist, song.album].filter(Boolean).join(" — ") : "";
  return {
    kind: "song",
    target: { path: entry.path },
    title,
    subtitle,
    track: trackNumber(song),
    time: song?.time,
    drill: false,
  };
}

function hitData(hit) {
  if (hit.kind === "artist") {
    return {
      kind: "hit",
      icon: "artist",
      title: hit.name,
      subtitle: `${hit.count} tracks`,
      drill: true,
      target: { artist: hit.name },
      nav: { type: "artist", key: hit.key, name: hit.name },
    };
  }
  if (hit.kind === "album") {
    return {
      kind: "hit",
      icon: "album",
      title: hit.name,
      subtitle: [hit.artist, `${hit.count} tracks`].filter(Boolean).join(" — "),
      drill: true,
      // The row actions carry the album artist when known, matching the
      // three-frame drill below: a same-named album by another album artist
      // is a different set. Without the tag the hit indexes every song
      // tagged with the album name, and the drill is the unscoped album
      // view — so the unscoped target is the consistent one there.
      target: hit.artist ? { album: hit.name, albumartist: hit.artist } : { album: hit.name },
      nav: { type: "album", album: hit.name, albumartist: hit.artist ?? null },
    };
  }
  const row = songData(hit.song);
  row.kind = "hit";
  row.icon = "music";
  return row;
}

function valueData(targetKey, value, subtitle, drill, scope) {
  return {
    kind: "value",
    // `scope` carries the frame's tag constraint (e.g. the artist an album
    // is listed under) so the row's play/enqueue actions target exactly
    // what the frame shows, not every value with the same name.
    target: { ...targetForValue(targetKey, value), ...scope },
    title: value,
    subtitle,
    drill,
    targetKey,
  };
}

// Actions for playing/enqueuing the whole set the current view shows (an
// artist, an album, a genre, a folder, …) — see `setSetActions`. Starts
// hidden; the load functions attach the target when the view is scoped to
// exactly one set.
function setActionsHtml() {
  return `
    <div class="set-actions" data-set-actions hidden>
      <button type="button" class="set-play" data-set-act="play" title="Play all">${icon("play", 16)} Play all</button>
      <button type="button" class="row-btn" data-set-act="enqueue-next" title="Enqueue all next" aria-label="Enqueue all next">${icon("enqueueNext", 16)}</button>
      <button type="button" class="row-btn" data-set-act="enqueue-end" title="Enqueue all at end" aria-label="Enqueue all at end">${icon("enqueueEnd", 16)}</button>
    </div>`;
}

// Spoken description of the set a collection frame scopes to, for the
// Play all tooltip.
function collectionHint(type, value) {
  switch (type) {
    case "artist":
      return `Play all songs by ${value}`;
    case "albumartist":
      return `Play all songs by album artist ${value}`;
    case "album":
      return `Play all songs in album ${value}`;
    case "genre":
      return `Play all songs in the ${value} genre`;
    case "date":
      return `Play all songs from ${value}`;
    default:
      return `Play all songs tagged ${value}`;
  }
}

function rowHtml(data, index) {
  const iconName =
    data.icon ?? (data.kind === "dir" ? "folder" : data.kind === "value" ? "music" : "file");
  const focusable = data.drill ? ' tabindex="0" role="button"' : "";
  const track = data.track ? `<span class="row-track">${escapeHtml(data.track)}</span>` : "";
  return `
    <li class="row ${data.kind}${data.drill ? " drill" : ""}" data-index="${index}"${focusable}>
      <span class="row-icon">${icon(iconName, 18)}</span>
      <div class="row-meta">
        <span class="row-title" title="${escapeHtml(data.title)}">${track}${escapeHtml(data.title)}</span>
        ${data.subtitle ? `<span class="row-artist" title="${escapeHtml(data.subtitle)}">${escapeHtml(data.subtitle)}</span>` : ""}
      </div>
      <span class="row-time">${data.time ? formatTime(data.time) : ""}</span>
      <div class="row-actions">
        <button class="row-btn" data-row-act="enqueue-next" title="Enqueue next">${icon("enqueueNext", 16)}</button>
        <button class="row-btn" data-row-act="enqueue-end" title="Enqueue at end">${icon("enqueueEnd", 16)}</button>
        <button class="row-btn primary" data-row-act="play" title="Play">${icon("play", 16)}</button>
      </div>
    </li>
  `;
}

// Collections can be very large (an artist with thousands of tracks); render
// in pages so the DOM is not flooded with thousands of rows at once.
const PAGE = 200;

function appendShowMore(list, store) {
  list.querySelector(".show-more")?.remove();
  const remaining = store.rows.length - store.shown;
  if (remaining <= 0) return;
  const button = document.createElement("button");
  button.className = "show-more";
  button.type = "button";
  button.textContent = `Show ${Math.min(PAGE, remaining)} more (${remaining} left)`;
  button.addEventListener("click", () => {
    // Capture the pre-increment count: the new batch starts exactly where the
    // rendered rows end. Deriving it as `shown - PAGE` after the clamp would
    // re-append already-rendered rows whenever the final page is partial (a
    // 201-row list would append 200 rows, 199 of them duplicates).
    const start = store.shown;
    store.shown = Math.min(store.rows.length, store.shown + PAGE);
    const html = store.rows
      .slice(start, store.shown)
      .map((data, i) => rowHtml(data, start + i))
      .join("");
    list.insertAdjacentHTML("beforeend", html);
    appendShowMore(list, store);
  });
  list.appendChild(button);
}

function setRows(list, store, rows) {
  store.rows = rows;
  if (!rows.length) {
    list.innerHTML = `<div class="empty">No results</div>`;
    return;
  }
  store.shown = Math.min(PAGE, rows.length);
  list.innerHTML = rows.slice(0, store.shown).map((data, i) => rowHtml(data, i)).join("");
  appendShowMore(list, store);
}

function setMessage(list, store, message, className = "empty", onRetry) {
  store.rows = [];
  const box = document.createElement("div");
  box.className = className;
  box.textContent = message;
  list.innerHTML = "";
  list.append(box);
  // Errors get a retry affordance: without one, a failed load is a dead end
  // until the user happens to switch tabs and back.
  if (onRetry) {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "retry-link";
    button.textContent = "Retry";
    button.addEventListener("click", onRetry);
    list.append(button);
  }
}

async function queueTarget(target, play, button, position = "end") {
  if (!target) {
    toast("Nothing to queue", { type: "info" });
    return;
  }
  const original = button.innerHTML;
  button.disabled = true;
  try {
    await post("/queue/add", { targets: [target], play, position });
  } catch (err) {
    toast(err?.message || String(err));
  } finally {
    button.disabled = false;
    button.innerHTML = original;
  }
}

function bindList(list, store, onDrill) {
  list.addEventListener("click", (event) => {
    const row = event.target.closest(".row");
    if (!row) return;
    const data = store.rows[Number(row.dataset.index)];
    if (!data) return;
    const action = event.target.closest("[data-row-act]");
    if (action) {
      if (action.dataset.rowAct === "enqueue-next")
        queueTarget(data.target, false, action, "after_current");
      if (action.dataset.rowAct === "enqueue-end") queueTarget(data.target, false, action, "end");
      if (action.dataset.rowAct === "play") queueTarget(data.target, true, action);
      return;
    }
    if (data.drill) onDrill(data);
  });

  // Keyboard activation for focusable drill rows (Enter/Space), plus arrow-key
  // navigation between them. preventDefault also stops the app-level shortcut
  // handler from firing for the same key.
  list.addEventListener("keydown", (event) => {
    const row = event.target.closest?.(".row");
    if (event.key === "Enter" || event.key === " ") {
      if (!row || event.target !== row) return;
      const data = store.rows[Number(row.dataset.index)];
      if (!data) return;
      event.preventDefault();
      if (data.drill) onDrill(data);
      return;
    }
    if (
      event.key === "ArrowDown" ||
      event.key === "ArrowUp" ||
      event.key === "Home" ||
      event.key === "End"
    ) {
      // Navigate among the list's focusable (drill) rows; the global handler
      // yields arrows to these rows, so this is what makes them reachable.
      const rows = [...list.querySelectorAll('.row[role="button"]')];
      if (!rows.length) return;
      const current = rows.indexOf(row);
      let next;
      if (event.key === "Home") next = 0;
      else if (event.key === "End") next = rows.length - 1;
      else if (event.key === "ArrowDown") next = Math.min(rows.length - 1, current + 1);
      else next = Math.max(0, current - 1);
      if (current < 0) next = 0;
      event.preventDefault();
      rows[next]?.focus();
    }
  });
}

export function mountLibrary(container, navigate, initialRoute) {
  container.innerHTML = `
    <section class="library">
      <h1 class="visually-hidden">Library</h1>
      <div class="library-search">
        <label class="search-box">
          ${icon("search", 18)}
          <input type="search" data-search placeholder="Search songs, artists, albums" aria-label="Search" />
        </label>
      </div>
      <nav class="library-tabs" data-tabs>
        ${COLLECTION_TYPES.map(
          (item, i) =>
            `<button class="lib-tab${i === 0 ? " active" : ""}" data-mode="${item.key}">${item.label}</button>`
        ).join("")}
        <button class="lib-tab" data-mode="browse">Files</button>
      </nav>
      <div class="library-body">
        <section class="lib-pane" data-pane="browse">
          <div class="pane-header">
            <nav class="breadcrumb" aria-label="Breadcrumb" data-browse-crumb></nav>
            ${setActionsHtml()}
          </div>
          <div class="list" data-browse-list></div>
        </section>
        <section class="lib-pane" data-pane="collections" hidden>
          <div class="pane-header">
            <nav class="breadcrumb" aria-label="Breadcrumb" data-coll-crumb></nav>
            ${setActionsHtml()}
          </div>
          <div class="list" data-coll-list></div>
        </section>
        <section class="lib-pane" data-pane="search" hidden>
          <div class="search-bar">
            <div class="breadcrumb" data-search-crumb>Search results</div>
            <div class="search-kinds" data-search-kinds>
              <button type="button" class="search-kind active" data-kind="track">Songs</button>
              <button type="button" class="search-kind active" data-kind="artist">Artists</button>
              <button type="button" class="search-kind active" data-kind="album">Albums</button>
            </div>
          </div>
          <div class="list" data-search-list></div>
        </section>
      </div>
    </section>
  `;

  const searchInput = container.querySelector("[data-search]");
  const tabs = container.querySelector("[data-tabs]");
  const browsePane = container.querySelector('[data-pane="browse"]');
  const collPane = container.querySelector('[data-pane="collections"]');
  const searchPane = container.querySelector('[data-pane="search"]');
  const browseCrumb = container.querySelector("[data-browse-crumb]");
  const browseList = container.querySelector("[data-browse-list]");
  const collCrumb = container.querySelector("[data-coll-crumb]");
  const collList = container.querySelector("[data-coll-list]");
  const searchCrumb = container.querySelector("[data-search-crumb]");
  const searchList = container.querySelector("[data-search-list]");
  const browseActions = container.querySelector('[data-pane="browse"] [data-set-actions]');
  const collActions = container.querySelector('[data-pane="collections"] [data-set-actions]');

  // Attach (or clear) the set-level play/enqueue actions. The target rides on
  // the element so the click handler below reads whatever is current.
  function setSetActions(group, target, hint) {
    if (!group) return;
    group._target = target || null;
    group.hidden = !target;
    if (target) {
      // Playing a set replaces the queue; say so before the click, not after.
      group.querySelector("[data-set-act=play]").title = `${hint} (replaces the queue)`;
    }
  }

  async function runSetAction(group, act) {
    const target = group._target;
    if (!target) return;
    const buttons = [...group.querySelectorAll("button")];
    buttons.forEach((button) => (button.disabled = true));
    try {
      await post("/queue/add", {
        targets: [target],
        play: act === "play",
        position: act === "enqueue-next" ? "after_current" : "end",
      });
    } catch (err) {
      toast(err?.message || String(err));
    } finally {
      buttons.forEach((button) => (button.disabled = false));
    }
  }

  for (const group of [browseActions, collActions]) {
    group?.addEventListener("click", (event) => {
      const button = event.target.closest("[data-set-act]");
      if (!button || button.disabled) return;
      runSetAction(group, button.dataset.setAct);
    });
  }

  const browseStore = { rows: [] };
  const collStore = { rows: [] };
  const searchStore = { rows: [] };

  let activeMode = "artist";
  let browsePath = "";
  let browseToken = 0;
  let collStack = [];
  let collToken = 0;

  // Each tab keeps its own state (files path / collection drill stack), so
  // switching tabs and back resumes each one exactly where it was left.
  const modeStates = {};
  function stateFor(mode) {
    return (
      modeStates[mode] ??
      (modeStates[mode] =
        mode === "browse"
          ? { browsePath: "" }
          : { coll: [{ key: mode, label: labelFor(mode) }] })
    );
  }
  let searchTimer;
  let searchController;
  // Which result kinds a search may return (all on by default). Toggled by the
  // chips in the search pane and kept for the view's lifetime; deliberately
  // out of the URL so toggling never pushes a history entry.
  const searchKinds = { track: true, artist: true, album: true };
  // The last route this view applied; empty until the first restore so the
  // mount-time initial route always takes effect.
  let appliedHash = "";

  function showMode() {
    browsePane.hidden = activeMode !== "browse";
    collPane.hidden = activeMode === "browse";
    searchPane.hidden = true;
    tabs.hidden = false;
    container.querySelectorAll("[data-mode]").forEach((button) => {
      button.classList.toggle("active", button.dataset.mode === activeMode);
    });
  }

  function renderBrowseBreadcrumb(path) {
    browseCrumb.innerHTML = "";
    // The current place is not a link: render it as plain text carrying
    // aria-current, so it is not a dead-end tab stop.
    const atRoot = !path;
    const root = document.createElement(atRoot ? "span" : "button");
    root.className = "crumb" + (atRoot ? " current" : "");
    if (atRoot) root.setAttribute("aria-current", "page");
    root.textContent = "Music";
    if (!atRoot) root.addEventListener("click", () => navigateBrowse(""));
    browseCrumb.append(root);
    if (atRoot) return;

    const parts = path.split("/");
    let prefix = "";
    parts.forEach((part, index) => {
      const sep = document.createElement("span");
      sep.className = "sep";
      sep.textContent = "/";
      browseCrumb.append(sep);

      prefix = prefix ? `${prefix}/${part}` : part;
      const isLast = index === parts.length - 1;
      const crumb = document.createElement(isLast ? "span" : "button");
      crumb.className = "crumb" + (isLast ? " current" : "");
      if (isLast) crumb.setAttribute("aria-current", "page");
      crumb.textContent = part;
      if (!isLast) crumb.addEventListener("click", () => navigateBrowse(prefix));
      browseCrumb.append(crumb);
    });
  }

  async function loadBrowse() {
    const token = ++browseToken;
    renderBrowseBreadcrumb(browsePath);
    setMessage(browseList, browseStore, "Loading…");
    // A stale target must not survive into the new directory's load.
    setSetActions(browseActions, null);
    try {
      const browse = await get("/browse", { path: browsePath || undefined });
      if (token !== browseToken) return;
      const rows = [];
      // ".." first: the breadcrumb can go up too, but an explicit row at the
      // top of the list is easier to find and reachable by arrow-key row
      // navigation.
      if (browsePath) {
        const parent = browsePath.split("/").slice(0, -1).join("/");
        rows.push({
          kind: "dir",
          icon: "up",
          target: { path: parent },
          title: "..",
          subtitle: "",
          drill: true,
          path: parent,
        });
      }
      rows.push(...browse.directories.map(dirData), ...browse.files.map(fileData));
      setRows(browseList, browseStore, rows);
      // MPD's `add` on a directory is recursive, so a folder target covers the
      // whole subtree. The library root is not one set — no actions there —
      // and neither is an empty folder: the add would contribute nothing and
      // the backend rejects it. (The ".." row is not content.)
      if (browsePath && browse.directories.length + browse.files.length) {
        setSetActions(browseActions, { path: browsePath }, `Play all songs in ${browsePath}`);
      }
    } catch (err) {
      if (token !== browseToken) return;
      setMessage(browseList, browseStore, err.message, "error", () => loadBrowse());
    }
  }

  function navigateBrowse(path) {
    navigate({ view: "library", mode: "browse", browsePath: path });
  }

  function renderCollBreadcrumb() {
    collCrumb.innerHTML = "";
    if (!collStack.length) {
      const label = document.createElement("span");
      label.className = "crumb current";
      label.setAttribute("aria-current", "page");
      label.textContent = labelFor(activeMode);
      collCrumb.append(label);
      return;
    }

    collStack.forEach((frame, index) => {
      if (index > 0) {
        const sep = document.createElement("span");
        sep.className = "sep";
        sep.textContent = "/";
        collCrumb.append(sep);
      }
      // The last frame is the current place: plain text with aria-current,
      // not a button that goes nowhere.
      const isCurrent = index === collStack.length - 1;
      const crumb = document.createElement(isCurrent ? "span" : "button");
      crumb.className = "crumb" + (isCurrent ? " current" : "");
      crumb.textContent = frame.label;
      if (isCurrent) {
        crumb.setAttribute("aria-current", "page");
      } else {
        crumb.addEventListener("click", () => {
          navigate({
            view: "library",
            mode: collStack[0].key,
            coll: collStack.slice(0, index + 1),
          });
        });
      }
      collCrumb.append(crumb);
    });
  }

  async function loadCollection() {
    const token = ++collToken;
    renderCollBreadcrumb();
    // A stale target must not survive into the next frame's load.
    setSetActions(collActions, null);
    if (!collStack.length) {
      setMessage(collList, collStore, "Choose a collection");
      return;
    }

    setMessage(collList, collStore, "Loading…");
    const type = collStack[0].key;
    try {
      if (collStack.length === 1) {
        // Top level lists collection values, not one set: no actions.
        const values = await get("/list", { type });
        if (token !== collToken) return;
        setRows(collList, collStore, values.map((value) => valueData(type, value, "", true)));
      } else if (collStack.length === 2) {
        const value = collStack[1].value;
        let rows;
        if (type === "artist" || type === "albumartist") {
          const albums = await get("/list", { type: "album", [type]: value });
          if (token !== collToken) return;
          const context = type === "artist" ? `Artist: ${value}` : `Album artist: ${value}`;
          // The album rows carry the frame's scope, so their play/enqueue
          // actions target this artist's copy of a same-named album.
          rows = albums.map((album) =>
            valueData("album", album, context, true, { [type]: value })
          );
        } else {
          const hits = await get("/search", { [type]: value });
          if (token !== collToken) return;
          rows = hits.map(hitData);
        }
        setRows(collList, collStore, rows);
        // One frame in: the whole collection value is the set — every song by
        // the artist, in the album, in the genre, … An empty frame renders no
        // rows and the backend rejects a target that adds no songs, so the
        // actions stay hidden rather than offering a guaranteed-error button.
        setSetActions(
          collActions,
          rows.length ? { [type]: value } : null,
          collectionHint(type, value)
        );
      } else {
        const parentValue = collStack[1].value;
        const album = collStack[2].value;
        const hits = await get("/search", { [type]: parentValue, album });
        if (token !== collToken) return;
        const rows = hits.map(hitData);
        setRows(collList, collStore, rows);
        // An album reached through an artist or album-artist frame: the
        // compound target scopes the album by that artist, so same-named
        // albums by different artists stay apart. (`type` is the frame's tag
        // — only "artist" and "albumartist" can drill to a third frame.)
        // Hidden when the frame rendered nothing — see the level-2 note.
        setSetActions(
          collActions,
          rows.length ? { album, [type]: parentValue } : null,
          `Play all songs in album ${album} by ${parentValue}`
        );
      }
    } catch (err) {
      if (token !== collToken) return;
      setMessage(collList, collStore, err.message, "error", () => loadCollection());
    }
  }

  function selectCollValue(data) {
    navigate({
      view: "library",
      mode: collStack[0].key,
      coll: [...collStack, { key: data.targetKey, value: data.title, label: data.title }],
    });
  }

  // Jump from a search hit straight to the collection that shows the item in
  // full: an artist lists their albums; an album lists its songs.
  function drillIntoSearchHit(nav) {
    let coll;
    if (nav.type === "artist") {
      coll = [
        { key: nav.key, label: labelFor(nav.key) },
        { key: nav.key, value: nav.name, label: nav.name },
      ];
    } else if (nav.albumartist) {
      coll = [
        { key: "albumartist", label: labelFor("albumartist") },
        { key: "albumartist", value: nav.albumartist, label: nav.albumartist },
        { key: "album", value: nav.album, label: nav.album },
      ];
    } else {
      coll = [
        { key: "album", label: labelFor("album") },
        { key: "album", value: nav.album, label: nav.album },
      ];
    }
    navigate({ view: "library", mode: coll[0].key, coll });
  }

  // The route this view is currently showing: the search query when the
  // search pane is up, otherwise the active tab's state (files path or
  // collection stack; each stays alive while searching).
  function preSearchRoute() {
    return activeMode === "browse"
      ? { view: "library", mode: "browse", browsePath }
      : { view: "library", mode: activeMode, coll: collStack };
  }

  function route() {
    const query = searchInput.value.trim();
    return query ? { view: "library", mode: "search", query } : preSearchRoute();
  }

  function showSearch() {
    browsePane.hidden = true;
    collPane.hidden = true;
    searchPane.hidden = false;
    tabs.hidden = true;
  }

  // The kinds currently enabled, as the comma list the search API expects.
  function enabledKinds() {
    return Object.keys(searchKinds).filter((kind) => searchKinds[kind]);
  }

  function startSearch(query) {
    clearTimeout(searchTimer);
    searchController?.abort();
    searchCrumb.textContent = `Search: ${query}`;

    const enabled = enabledKinds();
    if (!enabled.length) {
      // Nothing to match. api.js omits empty params, so sending no kinds would
      // mean "all" to the server — show an empty state instead of searching
      // everything.
      setMessage(searchList, searchStore, "No result types selected");
      return;
    }

    setMessage(searchList, searchStore, "Searching…");

    searchTimer = setTimeout(async () => {
      const controller = new AbortController();
      searchController = controller;
      try {
        const hits = await get(
          "/search",
          { q: query, kinds: enabled.join(",") },
          controller.signal
        );
        if (controller !== searchController) return;
        setRows(searchList, searchStore, hits.map(hitData));
      } catch (err) {
        if (err.name === "AbortError") return;
        setMessage(searchList, searchStore, err.message, "error", () => startSearch(query));
      }
    }, 250);
  }

  function onSearchInput() {
    const query = searchInput.value.trim();
    if (query) {
      // The first keystroke pushes a history entry (so back exits the search
      // in one step, to the view shown before searching); further keystrokes
      // replace that entry instead of stacking one per character.
      const alreadySearching = appliedHash.startsWith("#library/search?");
      // A no-op navigate means the entry already holds this query; re-run the
      // search directly (this is also the refresh() path).
      if (!navigate({ view: "library", mode: "search", query }, alreadySearching))
        startSearch(query);
    } else {
      navigate(preSearchRoute(), true);
    }
  }

  // Apply a route (initial load, tab resume, or back/forward). Comparing
  // hashes makes re-applying the current view a no-op, which keeps the
  // kept-alive state (scroll, "show more" pages) intact.
  function restore(route) {
    const hash = routeToHash(route);
    if (hash === appliedHash) return;
    appliedHash = hash;
    if (route.mode === "search") {
      searchInput.value = route.query;
      showSearch();
      startSearch(route.query);
      return;
    }
    searchInput.value = "";
    activeMode = route.mode;
    showMode();
    const state = stateFor(activeMode);
    if (activeMode === "browse") {
      state.browsePath = route.browsePath || "";
      browsePath = state.browsePath;
      loadBrowse();
    } else {
      state.coll = route.coll?.length ? route.coll : state.coll;
      collStack = state.coll;
      loadCollection();
    }
  }

  bindList(browseList, browseStore, (data) => navigateBrowse(data.path));
  bindList(collList, collStore, selectCollValue);
  bindList(searchList, searchStore, (data) => drillIntoSearchHit(data.nav));

  container.querySelectorAll("[data-mode]").forEach((button) => {
    button.addEventListener("click", () => {
      const mode = button.dataset.mode;
      const state = stateFor(mode);
      navigate(
        mode === "browse"
          ? { view: "library", mode: "browse", browsePath: state.browsePath }
          : { view: "library", mode, coll: state.coll }
      );
    });
  });

  searchInput.addEventListener("input", onSearchInput);

  // Escape exits the search: clear the query and step back to the tab that
  // was showing (replacing the search's history entry, so the back button
  // does not re-enter the search).
  searchInput.addEventListener("keydown", (event) => {
    if (event.key !== "Escape") return;
    event.preventDefault();
    searchInput.value = "";
    navigate(preSearchRoute(), true);
  });

  // Toggling a kind re-runs the current search (debounced) without touching the
  // URL, so history is unaffected.
  container.querySelectorAll("[data-search-kinds] [data-kind]").forEach((button) => {
    button.addEventListener("click", () => {
      const kind = button.dataset.kind;
      searchKinds[kind] = !searchKinds[kind];
      button.classList.toggle("active", searchKinds[kind]);
      const query = searchInput.value.trim();
      if (query) startSearch(query);
    });
  });

  // The app passes the route the user arrived on (a deep link, or the default
  // Artists tab on a first visit) so the initial load matches the URL.
  restore(initialRoute ?? defaultLibraryRoute());

  function refresh() {
    if (!searchPane.hidden) startSearch(searchInput.value.trim());
    else if (activeMode === "browse") loadBrowse();
    else loadCollection();
  }

  return {
    update() {},
    progress() {},
    refresh,
    restore,
    route,
  };
}
