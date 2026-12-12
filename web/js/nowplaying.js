// Now Playing view and the persistent mini-player.
import { artUrl } from "./api.js";
import { icon } from "./icons.js";
import { labelFor } from "./router.js";

export function formatTime(value) {
  const total = Math.max(0, Math.floor(Number(value) || 0));
  const minutes = Math.floor(total / 60);
  const seconds = total % 60;
  return `${minutes}:${String(seconds).padStart(2, "0")}`;
}

function displayTitle(song) {
  if (!song) return "Nothing playing";
  if (song.title) return song.title;
  return song.file.split("/").pop() || song.file || "Unknown track";
}

function displayArtist(song) {
  if (!song) return "";
  return song.artist || song.albumartist || "";
}

const FORMAT_BY_EXT = {
  flac: "FLAC",
  mp3: "MP3",
  ogg: "OGG",
  opus: "Opus",
  m4a: "M4A",
  aac: "AAC",
  wav: "WAV",
  wma: "WMA",
  aiff: "AIFF",
  aif: "AIFF",
  alac: "ALAC",
  webm: "WebM",
  dts: "DTS",
  ape: "APE",
  wv: "WavPack",
};

function formatOf(song) {
  if (!song?.file) return "";
  const ext = song.file.split(".").pop()?.toLowerCase() ?? "";
  return FORMAT_BY_EXT[ext] || "";
}

function formatSampleRate(hz) {
  const kHz = hz / 1000;
  return `${Number.isInteger(kHz) ? kHz : kHz.toFixed(1)} kHz`;
}

function formatChannels(channels) {
  if (channels === 1) return "mono";
  if (channels === 2) return "stereo";
  return `${channels}-ch`;
}

// MPD never reports the codec or bit depth, so the format label comes from
// the file extension; the rest comes from `status` (only present while
// playing).
function formatMetaLine(status, song) {
  const parts = [];
  const format = formatOf(song);
  if (format) parts.push(format);
  if (status.samplerate) parts.push(formatSampleRate(status.samplerate));
  if (status.bitrate) parts.push(`${status.bitrate} kbps`);
  if (status.channels) parts.push(formatChannels(status.channels));
  return parts.join(" · ");
}

function setArt(container, song) {
  const file = song?.file || "";
  // Rebuild only when the track actually changes: every command pushes a
  // fresh snapshot, and re-issuing the albumart request on each one wasted
  // requests and made the art flicker.
  if (container._artFile === file) return;
  container._artFile = file;

  const showPlaceholder = () => {
    container.classList.add("empty");
    container.innerHTML = icon("music", 42);
  };
  const url = artUrl(file);
  if (!url) {
    showPlaceholder();
    return;
  }
  // Placeholder up front; swap in the image once it has loaded so a slow
  // albumart fetch does not flash the empty state.
  showPlaceholder();
  const img = document.createElement("img");
  img.alt = "";
  img.src = url;
  img.addEventListener("load", () => {
    if (container._artFile !== file) return; // a newer track took over
    container.classList.remove("empty");
    container.innerHTML = "";
    container.appendChild(img);
  });
  img.addEventListener("error", () => {
    if (container._artFile !== file) return;
    showPlaceholder();
  });
}

function setPlayButton(button, state) {
  const playing = state === "play";
  button.innerHTML = icon(playing ? "pause" : "play", 22);
  button.title = playing ? "Pause" : "Play";
  button.setAttribute("aria-label", playing ? "Pause" : "Play");
}

function updateProgress(container, elapsed, duration) {
  const seek = container.querySelector("[data-seek]");
  // While the user drags the thumb, live updates must not yank it back.
  if (seek?.dataset.seeking) return;
  const cur = container.querySelector("[data-cur]");
  const total = container.querySelector("[data-total]");
  if (cur) cur.textContent = formatTime(elapsed);
  if (total) total.textContent = formatTime(duration);
  if (seek) {
    seek.disabled = !duration;
    if (duration > 0) {
      seek.value = String(Math.round((elapsed / duration) * 1000));
    } else {
      seek.value = "0";
    }
    seek.setAttribute("aria-valuetext", `${formatTime(elapsed)} of ${formatTime(duration)}`);
  }
}

function bindSeek(container, actions) {
  const seek = container.querySelector("[data-seek]");
  if (!seek) return;
  seek.addEventListener("pointerdown", () => {
    seek.dataset.seeking = "1";
  });
  const endSeek = () => {
    delete seek.dataset.seeking;
  };
  seek.addEventListener("pointerup", endSeek);
  seek.addEventListener("pointercancel", endSeek);
  seek.addEventListener("blur", endSeek);
  seek.addEventListener("input", () => {
    const duration = Number(seek.dataset.duration || 0);
    const elapsed = (Number(seek.value) / 1000) * duration;
    const cur = container.querySelector("[data-cur]");
    if (cur) cur.textContent = formatTime(elapsed);
  });
  seek.addEventListener("change", () => {
    const duration = Number(seek.dataset.duration || 0);
    if (!duration) return;
    const time = (Number(seek.value) / 1000) * duration;
    actions.seek(time);
  });
}

function bindVolume(container, actions) {
  const volume = container.querySelector("[data-volume]");
  if (!volume) return;
  const label = container.querySelector("[data-volume-label]");
  volume.addEventListener("input", () => {
    // Reflect the drag immediately; the server snapshot re-syncs after.
    if (label) label.textContent = `${volume.value}%`;
  });
  volume.addEventListener("change", () => {
    actions.volume(Number(volume.value));
  });

  // MPD has no mute command; mute is "remember the level, set 0, restore
  // later". The remembered level lives on the container so repeated toggles
  // return to the same place.
  container.querySelector("[data-volume-mute]")?.addEventListener("click", () => {
    const current = container._volume ?? Number(volume.value) ?? 0;
    if (current > 0) {
      container._preMute = current;
      actions.volume(0);
    } else {
      actions.volume(container._preMute || 50);
    }
  });
}

function bindModes(container, actions) {
  container.querySelectorAll("[data-opt]").forEach((button) => {
    button.addEventListener("click", () => {
      const key = button.dataset.opt;
      actions.toggleOption(key);
    });
  });
}

function bindTransport(container, actions) {
  container.querySelectorAll("[data-act]").forEach((button) => {
    button.addEventListener("click", () => {
      const act = button.dataset.act;
      if (act === "playpause") actions.playPause();
      if (act === "next") actions.next();
      if (act === "previous") actions.previous();
      if (act === "stop") actions.stop();
    });
  });
}

function makeUpdate(container) {
  return function update(snapshot) {
    const status = snapshot.status;
    const song = snapshot.song;
    // Remembered so the library-link buttons can read the current song on
    // click (the markup itself is static).
    container._song = song;

    setArt(container.querySelector("[data-art]"), song);
    const title = container.querySelector("[data-title]");
    const artist = container.querySelector("[data-artist]");
    const album = container.querySelector("[data-album]");
    if (title) title.textContent = displayTitle(song);
    if (artist) {
      // In Now Playing these are link buttons: hide the one whose value is
      // missing (the album line deliberately has no albumartist fallback —
      // it links to the album, so a fallback would link nowhere).
      artist.textContent = displayArtist(song);
      if (artist.tagName === "BUTTON") artist.hidden = !artist.textContent;
    }
    if (album) {
      album.textContent = song?.album || "";
      if (album.tagName === "BUTTON") album.hidden = !album.textContent;
    }
    const format = container.querySelector("[data-format]");
    if (format) format.textContent = formatMetaLine(status, song);

    const playButton = container.querySelector("[data-act=playpause]");
    if (playButton) setPlayButton(playButton, status.state);

    const volume = container.querySelector("[data-volume]");
    if (volume) {
      // MPD volumes can exceed 100 (mixer amplification); the slider clamps
      // its thumb, the readout shows the real level.
      const value = Math.max(0, Math.round(Number(status.volume) || 0));
      container._volume = value;
      volume.value = String(Math.min(100, value));
      const label = container.querySelector("[data-volume-label]");
      if (label) label.textContent = `${value}%`;
      const muteBtn = container.querySelector("[data-volume-mute]");
      const muted = value === 0;
      if (muteBtn && muteBtn._muted !== muted) {
        muteBtn._muted = muted;
        muteBtn.innerHTML = icon(muted ? "volumeMuted" : "volume", 18);
        muteBtn.title = muted ? "Unmute" : "Mute";
        muteBtn.setAttribute("aria-label", muted ? "Unmute" : "Mute");
        muteBtn.setAttribute("aria-pressed", muted ? "true" : "false");
      }
    }

    container.querySelectorAll("[data-opt]").forEach((button) => {
      const on = Boolean(status[button.dataset.opt]);
      button.classList.toggle("on", on);
      button.setAttribute("aria-pressed", on ? "true" : "false");
    });

    updateProgress(container, status.elapsed || 0, status.time || 0);
    const seek = container.querySelector("[data-seek]");
    if (seek) seek.dataset.duration = String(status.time || 0);
  };
}

function makeProgress(container) {
  return function progress(elapsed) {
    const seek = container.querySelector("[data-seek]");
    const duration = Number(seek?.dataset.duration || 0);
    updateProgress(container, elapsed, duration);
  };
}

export function mountNowPlaying(container, actions, navigate) {
  container.innerHTML = `
    <section class="np">
      <div class="np-art" data-art></div>
      <div class="np-meta">
        <h1 class="np-title" data-title>Nothing playing</h1>
        <p class="np-artist"><button type="button" class="np-link" data-artist hidden></button></p>
        <p class="np-album"><button type="button" class="np-link" data-album hidden></button></p>
        <p class="np-format" data-format></p>
      </div>
      <div class="np-progress">
        <span class="time" data-cur>0:00</span>
        <input type="range" min="0" max="1000" value="0" data-seek aria-label="Seek" />
        <span class="time" data-total>0:00</span>
      </div>
      <div class="np-controls">
        <button class="ctl" data-act="previous" title="Previous" aria-label="Previous">${icon("previous", 22)}</button>
        <button class="ctl primary" data-act="playpause" title="Play" aria-label="Play">${icon("play", 24)}</button>
        <button class="ctl" data-act="next" title="Next" aria-label="Next">${icon("next", 22)}</button>
        <button class="ctl" data-act="stop" title="Stop" aria-label="Stop">${icon("stop", 20)}</button>
      </div>
      <div class="np-extra">
        <div class="volume">
          <button type="button" class="volume-mute" data-volume-mute title="Mute" aria-label="Mute">${icon("volume", 18)}</button>
          <input type="range" min="0" max="100" value="0" data-volume aria-label="Volume" />
          <span class="volume-label" data-volume-label>0%</span>
        </div>
        <div class="modes">
          <button class="mode" data-opt="random">Random</button>
          <button class="mode" data-opt="repeat">Repeat</button>
          <button class="mode" data-opt="single">Single</button>
          <button class="mode" data-opt="consume">Consume</button>
        </div>
      </div>
    </section>
  `;
  bindTransport(container, actions);
  bindVolume(container, actions);
  bindModes(container, actions);
  bindSeek(container, actions);

  // Artist/album names double as links into the Library, drilled straight to
  // the matching collection frame (artist → their albums, album → its songs).
  // The album drill goes through the album artist when known, so same-named
  // albums by different artists stay distinguishable.
  container.querySelector("[data-artist]")?.addEventListener("click", () => {
    const song = container._song;
    const name = song?.artist || song?.albumartist;
    const key = song?.artist ? "artist" : "albumartist";
    if (!name || !navigate) return;
    navigate({
      view: "library",
      mode: key,
      coll: [
        { key, label: labelFor(key) },
        { key, value: name, label: name },
      ],
    });
  });
  container.querySelector("[data-album]")?.addEventListener("click", () => {
    const song = container._song;
    if (!song?.album || !navigate) return;
    // Only the AlbumArtist tag keys into the album-artist collection: its
    // album list is filtered by AlbumArtist, so drilling there with an
    // Artist value would land on an empty page. Without the tag, use the
    // unscoped album view instead — the same rule search-hit drilling
    // follows in library.js.
    const coll = song.albumartist
      ? [
          { key: "albumartist", label: labelFor("albumartist") },
          { key: "albumartist", value: song.albumartist, label: song.albumartist },
          { key: "album", value: song.album, label: song.album },
        ]
      : [{ key: "album", label: labelFor("album") }, { key: "album", value: song.album, label: song.album }];
    navigate({ view: "library", mode: coll[0].key, coll });
  });

  return {
    update: makeUpdate(container),
    progress: makeProgress(container),
  };
}

export function renderMiniPlayer(container, actions, navigate) {
  container.innerHTML = `
    <div class="mini">
      <div class="mini-art" data-art title="Show Now Playing"></div>
      <div class="mini-meta" data-meta title="Show Now Playing">
        <span class="mini-title" data-title>Nothing playing</span>
        <span class="mini-artist" data-artist></span>
      </div>
      <div class="mini-progress">
        <span class="time" data-cur>0:00</span>
        <input type="range" min="0" max="1000" value="0" data-seek aria-label="Seek (mini player)" />
        <span class="time" data-total>0:00</span>
      </div>
      <div class="mini-controls">
        <button class="ctl small" data-act="previous" title="Previous (mini player)" aria-label="Previous (mini player)">${icon("previous", 18)}</button>
        <button class="ctl small primary" data-act="playpause" title="Play (mini player)" aria-label="Play (mini player)">${icon("play", 18)}</button>
        <button class="ctl small" data-act="next" title="Next (mini player)" aria-label="Next (mini player)">${icon("next", 18)}</button>
      </div>
    </div>
  `;
  bindTransport(container, actions);
  bindSeek(container, actions);
  // The mini-player is the always-visible "what's playing" surface, so its art
  // and track info double as a shortcut back to the Now Playing view from any
  // other view. On Now Playing itself navigate() bails early (same hash).
  const goNowPlaying = () => navigate({ view: "nowplaying" });
  container.querySelector(".mini-art")?.addEventListener("click", goNowPlaying);
  container.querySelector(".mini-meta")?.addEventListener("click", goNowPlaying);
  return {
    update: makeUpdate(container),
    progress: makeProgress(container),
  };
}
