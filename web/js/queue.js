// Queue view: full list, drag-to-reorder, click-to-play, remove, clear, shuffle.
import { get, post } from "./api.js";
import { icon } from "./icons.js";
import { formatTime } from "./nowplaying.js";
import { escapeHtml, toast, confirmDialog } from "./util.js";

function title(song) {
  return song.title || song.file.split("/").pop() || song.file || "Unknown track";
}

function artist(song) {
  return song.artist || song.albumartist || "";
}

function rowHtml(song, index, currentId, total) {
  const isCurrent = currentId != null && song.id == currentId;
  return `
    <li class="queue-row${isCurrent ? " current" : ""}" data-id="${song.id ?? ""}" data-index="${index}">
      <button class="queue-handle" type="button" title="Drag to reorder">${icon("grip", 16)}</button>
      <span class="queue-index">${index + 1}</span>
      <button class="row-btn" data-row-act="play" title="Play" aria-label="Play">${icon("play", 16)}</button>
      <div class="row-meta">
        <span class="row-title" title="${escapeHtml(title(song))}">${escapeHtml(title(song))}</span>
        <span class="row-artist" title="${escapeHtml(artist(song))}">${escapeHtml(artist(song))}</span>
      </div>
      <span class="row-time">${formatTime(song.time)}</span>
      <div class="row-move">
        <button class="row-btn" data-row-act="up" title="Move up" aria-label="Move up" ${index === 0 ? "disabled" : ""}>${icon("up", 16)}</button>
        <button class="row-btn" data-row-act="down" title="Move down" aria-label="Move down" ${index === total - 1 ? "disabled" : ""}>${icon("down", 16)}</button>
        <button class="row-btn" data-row-act="remove" title="Remove" aria-label="Remove">${icon("trash", 16)}</button>
      </div>
    </li>
  `;
}

export function mountQueue(container, state) {
  container.innerHTML = `
    <section class="queue-view">
      <header class="queue-header">
        <h1>Queue</h1>
        <div class="queue-actions">
          <button data-queue-act="shuffle" title="Shuffle">${icon("shuffle", 16)} Shuffle</button>
          <button data-queue-act="clear" title="Clear">${icon("trash", 16)} Clear</button>
        </div>
      </header>
      <ol class="queue-list" data-list></ol>
      <div class="queue-footer">
        <span data-count class="queue-count"></span>
      </div>
    </section>
  `;

  const section = container.querySelector(".queue-view");
  const list = container.querySelector("[data-list]");
  const count = container.querySelector("[data-count]");
  const dropSlot = document.createElement("li");
  dropSlot.className = "queue-drop-slot";
  dropSlot.hidden = true;
  list.appendChild(dropSlot);

  let songs = [];
  let version = null;
  let refreshToken = 0;
  let dragging = null;
  let dropTarget = null;
  let rowRects = [];

  function currentId() {
    return state.snapshot?.song?.id ?? null;
  }

  // Viewport-relative row centers, cached so dragover does not force a layout
  // read per row. Invalidated whenever the list, its layout or the scroll
  // position changes.
  let rectScrollTop = null;
  function refreshRects() {
    rectScrollTop = container.scrollTop;
    rowRects = [...list.querySelectorAll(".queue-row")].map((row) => {
      const rect = row.getBoundingClientRect();
      return { row, mid: rect.top + rect.height / 2 };
    });
  }

  const invalidateRects = () => {
    rowRects = [];
    rectScrollTop = null;
  };

  function render() {
    list.innerHTML = songs.map((song, i) => rowHtml(song, i, currentId(), songs.length)).join("");
    // render() wipes the list; re-home the drop slot and drop any pending target.
    // A live drag re-places the slot on the next dragover.
    list.appendChild(dropSlot);
    dropSlot.hidden = true;
    dropTarget = null;
    count.textContent = `${songs.length} tracks`;
    refreshRects();
  }

  // A snapshot with an unchanged playlist version only moves the playhead
  // (MPD does not bump the version when a track starts), so patch the
  // highlight instead of re-rendering the whole list.
  function patchCurrent() {
    const id = currentId();
    const was = list.querySelector(".queue-row.current");
    if (was && id != null && was.dataset.id === String(id)) return;
    if (was) was.classList.remove("current");
    if (id == null) return;
    list.querySelector(`.queue-row[data-id="${id}"]`)?.classList.add("current");
  }

  async function refresh() {
    const token = ++refreshToken;
    try {
      const page = await get("/playlist");
      if (token !== refreshToken) return;
      songs = page;
      render();
    } catch (err) {
      if (token !== refreshToken) return;
      // With nothing to show, surface the failure; otherwise keep the (stale)
      // list and let the toast inform the user. Either way the next snapshot
      // or manual refresh retries.
      const message = escapeHtml(err?.message || String(err));
      if (!songs.length) {
        list.innerHTML = `<div class="error">Failed to load queue: ${message}</div>`;
        list.appendChild(dropSlot);
        dropSlot.hidden = true;
      } else {
        toast(err?.message || String(err));
      }
    }
  }

  async function act(action, extra = {}) {
    try {
      if (action === "shuffle") await post("/queue/shuffle", {});
      if (action === "clear") await post("/queue/clear", {});
      if (action === "remove") await post("/queue/remove", { ids: [extra.id] });
      if (action === "move") await post("/queue/move", { id: extra.id, to: extra.to });
      await refresh();
    } catch (err) {
      toast(err?.message || String(err));
    }
  }

  // Remove a song, then offer an undo that re-adds it. The re-add appends to
  // the end (MPD does not report the new id from `add`, so the original
  // position is not recoverable); having the song back beats losing it.
  async function removeSong(song) {
    try {
      await post("/queue/remove", { ids: [song.id] });
      await refresh();
      toast(`Removed "${title(song)}"`, {
        type: "info",
        action: {
          label: "Undo",
          onAction: async () => {
            try {
              await post("/queue/add", {
                targets: [{ path: song.file }],
                play: false,
                position: "end",
              });
              await refresh();
            } catch (err) {
              toast(err?.message || String(err));
            }
          },
        },
      });
    } catch (err) {
      toast(err?.message || String(err));
    }
  }

  list.addEventListener("click", (event) => {
    if (event.target.closest(".queue-handle")) return;
    const button = event.target.closest("[data-row-act]");
    const row = event.target.closest(".queue-row");
    if (!row) return;
    const id = Number(row.dataset.id);
    const index = Number(row.dataset.index);
    const action = button?.dataset.rowAct;
    if (action === "remove") {
      const song = songs.find((item) => item.id === id) || songs[index];
      if (song) removeSong(song);
    } else if (action === "up") {
      act("move", { id, to: index - 1 });
    } else if (action === "down") {
      act("move", { id, to: index + 1 });
    } else if (action === "play" || !action) {
      // Play this song. A plain click/press plays it but keeps the rest of the
      // queue (the expected default); Shift-click is the explicit "play only
      // this" affordance that replaces the queue with it. Prefer the stable
      // playlist id: a positional index can be invalidated by a concurrent
      // queue change before this request reaches MPD.
      const rawId = row.dataset.id;
      const clear = event.shiftKey;
      const body = rawId !== "" ? { id: Number(rawId), clear } : { position: index, clear };
      post("/play", body).catch((err) => toast(err?.message || String(err)));
    }
  });

  container.querySelector("[data-queue-act=shuffle]").addEventListener("click", async () => {
    const ok = await confirmDialog({
      title: "Shuffle the queue?",
      message: "This randomises the current order, which cannot be undone.",
      confirmLabel: "Shuffle",
    });
    if (ok) act("shuffle");
  });
  container.querySelector("[data-queue-act=clear]").addEventListener("click", async () => {
    const ok = await confirmDialog({
      title: "Clear the queue?",
      message: "This removes every song from the queue.",
      confirmLabel: "Clear",
      danger: true,
    });
    if (ok) act("clear");
  });

  // Fetch the whole queue on mount: the app may already hold a snapshot
  // (from /status or WS), but no new snapshot arrives unless MPD changes,
  // so an idle MPD would otherwise leave the list empty.
  version = state.snapshot?.status?.playlist_version ?? null;
  refresh();

  // Reordering is initiated from the grip handle only; the row is made
  // draggable for the duration of that press so clicks and text selection
  // on the rest of the row keep working as before. Any drag is preceded by a
  // mousedown on the list, so clearing here keeps the attribute honest.
  const clearDraggable = () =>
    list.querySelectorAll(".queue-row[draggable]").forEach((row) => row.removeAttribute("draggable"));

  list.addEventListener("mousedown", (event) => {
    clearDraggable();
    const handle = event.target.closest(".queue-handle");
    if (handle) handle.closest(".queue-row")?.setAttribute("draggable", "true");
  });

  list.addEventListener("mouseup", clearDraggable);

  list.addEventListener("dragstart", (event) => {
    const row = event.target.closest(".queue-row");
    if (!row) return;
    const rawId = row.dataset.id;
    if (rawId === "") {
      // Without a stable playlist id there is nothing to move by (a
      // positional move would race concurrent queue changes); skip the drag.
      event.preventDefault();
      return;
    }
    dragging = { id: Number(rawId) };
    row.classList.add("dragging");
    section.classList.add("is-dragging");
    refreshRects();
    event.dataTransfer.effectAllowed = "move";
    event.dataTransfer.setData("text/plain", rawId);
  });

  function clearDragState() {
    dragging = null;
    dropTarget = null;
    dropSlot.hidden = true;
    section.classList.remove("is-dragging");
    list.querySelectorAll(".queue-row.dragging").forEach((row) => row.classList.remove("dragging"));
    clearDraggable();
    invalidateRects();
  }

  list.addEventListener("dragend", clearDragState);

  // Row whose center is closest to the pointer; also resolves the gaps
  // between rows, the header and the area below the last row.
  function nearestRow(y) {
    if (!rowRects.length || rectScrollTop !== container.scrollTop) refreshRects();
    let best = null;
    let bestDist = Infinity;
    for (const { row, mid } of rowRects) {
      const dist = Math.abs(y - mid);
      if (dist < bestDist) {
        bestDist = dist;
        best = row;
      }
    }
    return best;
  }

  function setDropTarget(row, after) {
    if (dropTarget && dropTarget.row === row && dropTarget.after === after) return;
    dropTarget = { row, after };
    dropSlot.hidden = false;
    // insertBefore(node, node) is a no-op, so this is safe when the slot
    // already sits in the requested position.
    list.insertBefore(dropSlot, after ? row.nextSibling : row);
    // The slot shifts the rows below it; drop the stale centers.
    invalidateRects();
  }

  section.addEventListener("dragover", (event) => {
    if (!dragging) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = "move";
    const row = nearestRow(event.clientY);
    if (!row) return;
    const entry = rowRects.find((item) => item.row === row);
    setDropTarget(row, event.clientY > (entry ? entry.mid : 0));
  });

  section.addEventListener("drop", (event) => {
    event.preventDefault();
    if (!dragging || !dropTarget) return;
    // Resolve both ends by id at drop time: the list may have re-rendered
    // mid-drag (a `playlist_version` bump), which shifts every index the
    // rows were captured with. Rows without a stable playlist id fall back
    // to their DOM index; a target that vanished mid-drag aborts the drop.
    const fromIndex = songs.findIndex((song) => song.id === dragging.id);
    const targetRawId = dropTarget.row.dataset.id;
    const targetIndex =
      targetRawId === ""
        ? Number(dropTarget.row.dataset.index)
        : songs.findIndex((song) => song.id === Number(targetRawId));
    if (fromIndex < 0 || !Number.isInteger(targetIndex) || targetIndex < 0) {
      clearDragState();
      return;
    }
    let to = dropTarget.after ? targetIndex + 1 : targetIndex;
    if (fromIndex < to) to -= 1;
    if (to !== fromIndex) act("move", { id: dragging.id, to });
  });

  return {
    update(snapshot) {
      if (!snapshot?.status) return;
      const newVersion = snapshot.status.playlist_version;
      if (version === null || newVersion !== version) {
        version = newVersion;
        refresh();
      } else {
        patchCurrent();
      }
    },
    progress() {},
    refresh,
  };
}
