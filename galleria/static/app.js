// galleria front end: directory listing and image display mode.
//
// URLs: "/a/b/" is the directory a/b; "/a/b/pic.jpg" displays pic.jpg.
// Moving between images replaces the history entry, so the browser's
// Back button (or Escape) returns to the directory listing.

"use strict";

const API = "/_galleria/";
const ZOOM_STEP = 1.25;

const app = document.getElementById("app");
const listCache = new Map();   // dir -> listing JSON
const lastViewed = new Map();  // dir -> image name last displayed
const rotated = new Map();     // "dir/name" -> version, bumped on rotate

let viewer = null;             // state of display mode, or null
let routeSeq = 0;              // bumped on every route(), to drop stale loads

// Sort order chosen with the column buttons: { key, desc } or null for
// the default (name for plain directories, newest first for images).
// Kept for the tab's session, so it survives visits to rendered pages.
const SORT_KEY = "galleria-sort";
let sortChoice = null;
try { sortChoice = JSON.parse(sessionStorage.getItem(SORT_KEY)); } catch (e) { /* none */ }

// ---------- helpers ----------

function encPath(rel) {
  return rel.split("/").filter(Boolean).map(encodeURIComponent).join("/");
}

function join(dir, name) {
  return dir ? dir + "/" + name : name;
}

function dirUrl(dir) {
  return "/" + (dir ? encPath(dir) + "/" : "");
}

function fileUrl(dir, name) {
  return "/" + encPath(join(dir, name));
}

// Cache-busted once a file has been rotated, so every reference to it
// (including ones already sitting in the browser's cache) is dropped
// in favor of a fresh fetch, for the rest of this page's session.
function rawUrl(dir, name) {
  const key = join(dir, name);
  const v = rotated.get(key);
  return API + "raw/" + encPath(key) + (v ? "?v=" + v : "");
}

function rotateUrl(dir, name, way) {
  return API + "rotate/" + encPath(join(dir, name)) + "?dir=" + way;
}

function el(tag, attrs, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k === "class") e.className = v;
    else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else e.setAttribute(k, v);
  }
  for (const k of kids) {
    if (k != null) e.append(k);
  }
  return e;
}

function fmtDate(secs) {
  if (!secs) return "";
  const d = new Date(secs * 1000);
  const p = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ` +
         `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

function fmtSize(n) {
  const units = ["B", "K", "M", "G", "T"];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) {
    n /= 1024;
    i++;
  }
  return (i === 0 ? n : n.toFixed(n < 10 ? 1 : 0)) + units[i];
}

async function fetchList(dir, fresh) {
  if (!fresh && listCache.has(dir)) return listCache.get(dir);
  const r = await fetch(API + "list/" + encPath(dir));
  if (!r.ok) throw new Error(`${r.status} ${r.statusText}`);
  const data = await r.json();
  listCache.set(dir, data);
  return data;
}

function currentPath() {
  return decodeURIComponent(location.pathname);
}

// ---------- sorting ----------

function sortFor(data) {
  if (sortChoice) return sortChoice;
  return data.mode === "media" ? { key: "date", desc: true } : { key: "name", desc: false };
}

function nameCmp(a, b) {
  const x = a.name.toLowerCase(), y = b.name.toLowerCase();
  return x < y ? -1 : x > y ? 1 : a.name < b.name ? -1 : a.name > b.name ? 1 : 0;
}

// Return a copy of the listing with dirs and files sorted.  Directories
// stay above files; their sizes mean nothing, so they sort by name then.
function sortListing(data) {
  const { key, desc } = sortFor(data);
  const cmp = (dirs) => (a, b) => {
    let c = 0;
    if (key === "date") c = a.mtime - b.mtime;
    else if (key === "size" && !dirs) c = a.size - b.size;
    if (c === 0) return nameCmp(a, b) * (key === "name" && desc ? -1 : 1);
    return desc ? -c : c;
  };
  return {
    ...data,
    dirs: [...data.dirs].sort(cmp(true)),
    files: [...data.files].sort(cmp(false)),
  };
}

function sortLabel(s) {
  switch (s.key) {
    case "date": return s.desc ? "newest first" : "oldest first";
    case "size": return s.desc ? "largest first" : "smallest first";
    default: return s.desc ? "by name, reversed" : "by name";
  }
}

function setSort(key, data) {
  const cur = sortFor(data);
  // Same column: flip.  New column: names ascend, dates and sizes
  // start with the newest/largest.
  sortChoice = cur.key === key ? { key, desc: !cur.desc } : { key, desc: key !== "name" };
  try { sessionStorage.setItem(SORT_KEY, JSON.stringify(sortChoice)); } catch (e) { /* ok */ }
  route();
}

// ---------- routing ----------

function navigate(url, replace, state) {
  if (replace) history.replaceState(state || null, "", url);
  else history.pushState(state || null, "", url);
  route();
}

function route() {
  routeSeq++;
  const path = currentPath();
  if (path.endsWith("/")) {
    showDir(path.replace(/^\/+|\/+$/g, ""));
  } else {
    const rel = path.replace(/^\/+/, "");
    const slash = rel.lastIndexOf("/");
    const dir = slash < 0 ? "" : rel.slice(0, slash);
    showImage(dir, rel.slice(slash + 1));
  }
}

window.addEventListener("popstate", route);

// Intercept clicks on in-app links so they don't reload the page.
document.addEventListener("click", (ev) => {
  const a = ev.target.closest("a[data-spa]");
  if (!a || ev.metaKey || ev.ctrlKey || ev.shiftKey || ev.altKey || ev.button !== 0) return;
  ev.preventDefault();
  navigate(a.getAttribute("href"), false, a.dataset.spa === "image" ? { fromList: true } : null);
});

// ---------- list mode ----------

function crumbs(dir) {
  const c = el("div", { class: "crumbs" });
  c.append(el("a", { href: "/", "data-spa": "dir" }, "/"));
  let acc = "";
  const parts = dir ? dir.split("/") : [];
  parts.forEach((p, i) => {
    acc = join(acc, p);
    if (i > 0) c.append(el("span", { class: "sep" }, "/"));
    if (i === parts.length - 1) c.append(el("span", {}, p));
    else c.append(el("a", { href: dirUrl(acc), "data-spa": "dir" }, p));
  });
  return c;
}

async function showDir(dir) {
  leaveViewer();
  document.title = "galleria: /" + dir;
  const box = el("div", { class: "listing" }, crumbs(dir));
  app.replaceChildren(box);
  const seq = routeSeq;

  let data;
  try {
    data = await fetchList(dir, true);
  } catch (e) {
    box.append(el("div", { class: "error" }, "Cannot list directory: " + e.message));
    return;
  }
  if (seq !== routeSeq) return; // user moved on while we were loading

  const sort = sortFor(data);
  const raw = data;
  data = sortListing(data);
  const media = data.mode === "media";
  const nfiles = data.files.length;
  let what = "file";
  if (media) {
    const hasImage = data.files.some((f) => f.image);
    const hasVideo = data.files.some((f) => f.video);
    what = hasImage && hasVideo ? "item" : hasVideo ? "video" : "image";
  }
  box.append(el("div", { class: "summary" },
    `${data.dirs.length} director${data.dirs.length === 1 ? "y" : "ies"}, ` +
    `${nfiles} ${what}${nfiles === 1 ? "" : "s"}, ${sortLabel(sort)}`));

  if (dir) {
    const parent = dir.includes("/") ? dir.slice(0, dir.lastIndexOf("/")) : "";
    data = { ...data, dirs: [{ name: "..", up: parent }, ...data.dirs] };
  }

  if (data.dirs.length === 0 && nfiles === 0) {
    box.append(el("div", { class: "empty" }, "Empty directory."));
    return;
  }

  const table = el("table", { class: "entries" });
  const head = (key, label) => {
    const on = sort.key === key;
    return el("th", { class: key },
      el("button", {
        type: "button",
        class: on ? (sort.desc ? "on desc" : "on asc") : "",
        title: `Sort by ${key}`,
        onclick: () => setSort(key, raw),
      }, label));
  };
  table.append(el("thead", {}, el("tr", {},
    head("name", "Name"), head("date", "Date"), head("size", "Size"))));
  let current = null;

  for (const d of data.dirs) {
    const href = d.up !== undefined ? dirUrl(d.up) : dirUrl(join(dir, d.name));
    table.append(el("tr", { class: "dir" },
      el("td", { class: "name" }, el("a", { href, "data-spa": "dir" }, d.name)),
      el("td", { class: "date" }, fmtDate(d.mtime)),
      el("td", { class: "size" }, "")));
  }

  for (const f of data.files) {
    const attrs = { href: fileUrl(dir, f.name) };
    if (f.image || f.video) attrs["data-spa"] = "image";
    const tr = el("tr", { class: (f.image || f.video) ? "media" : "file" },
      el("td", { class: "name" }, el("a", attrs, f.name)),
      el("td", { class: "date" }, fmtDate(f.mtime)),
      el("td", { class: "size" }, fmtSize(f.size)));
    if (media && lastViewed.get(dir) === f.name) {
      tr.classList.add("current");
      current = tr;
    }
    table.append(tr);
  }
  box.append(table);
  if (current) current.scrollIntoView({ block: "center" });
}

// ---------- display mode ----------

async function showImage(dir, name) {
  const seq = routeSeq;
  let data;
  try {
    data = await fetchList(dir, false);
  } catch (e) {
    leaveViewer();
    app.replaceChildren(el("div", { class: "listing" }, crumbs(dir),
      el("div", { class: "error" }, "Cannot list directory: " + e.message)));
    return;
  }
  // Step through the media files in the same order as the listing shows them.
  let images = sortListing(data).files.filter((f) => f.image || f.video);
  let index = images.findIndex((f) => f.name === name);
  if (index < 0) {
    // Maybe the file is new; refresh the listing once.
    try {
      data = await fetchList(dir, true);
      images = sortListing(data).files.filter((f) => f.image || f.video);
      index = images.findIndex((f) => f.name === name);
    } catch (e) { /* fall through */ }
  }
  if (seq !== routeSeq) return;
  if (index < 0) {
    leaveViewer();
    app.replaceChildren(el("div", { class: "listing" }, crumbs(dir),
      el("div", { class: "error" }, "Image not found: " + name)));
    return;
  }

  if (!viewer) enterViewer();
  viewer.dir = dir;
  viewer.images = images;
  viewer.index = index;
  lastViewed.set(dir, name);
  loadCurrent();
}

function enterViewer() {
  const box = el("div", { class: "viewer" });
  const info = el("div", { class: "info hidden" });
  app.replaceChildren(box, info);
  viewer = {
    box, info,
    img: null,
    video: false,      // true when the current media is a <video>
    nw: 0, nh: 0,
    scale: null,       // null = fitted to the display
    dir: "", images: [], index: 0,
    token: 0,
    infoPinned: false,
    infoTimer: 0,
  };
  box.addEventListener("click", onViewerClick);
}

function leaveViewer() {
  if (!viewer) return;
  clearTimeout(viewer.infoTimer);
  viewer = null;
}

function loadCurrent() {
  const v = viewer;
  const f = v.images[v.index];
  const token = ++v.token;
  document.title = f.name;
  v.video = !!f.video;

  const media = v.video ? document.createElement("video") : new Image();
  media.draggable = false;
  if (v.video) {
    media.controls = true;
    media.playsInline = true;
    media.preload = "metadata";
  } else {
    media.alt = f.name;
  }
  const ready = () => {
    if (viewer !== v || token !== v.token) return;
    v.img = media;
    v.nw = (v.video ? media.videoWidth : media.naturalWidth) || 300;
    v.nh = (v.video ? media.videoHeight : media.naturalHeight) || 150;
    v.scale = null;
    v.box.replaceChildren(media);
    applyZoom();
    v.box.scrollTo(0, 0);
    showInfo();
  };
  const failed = () => {
    if (viewer !== v || token !== v.token) return;
    v.img = null;
    v.box.replaceChildren(el("div", { class: "error", style: "margin:auto" },
      "Cannot load " + f.name));
    showInfo();
  };
  if (v.video) {
    media.addEventListener("loadedmetadata", ready);
    media.addEventListener("error", failed);
  } else {
    media.onload = ready;
    media.onerror = failed;
  }
  media.src = rawUrl(v.dir, f.name);

  // Warm the cache for neighbouring images; videos are fetched on demand.
  for (const i of [v.index + 1, v.index - 1]) {
    const n = v.images[i];
    if (n && !n.video) new Image().src = rawUrl(v.dir, n.name);
  }
}

function fitScale(v) {
  return Math.min(v.box.clientWidth / v.nw, v.box.clientHeight / v.nh);
}

function effectiveScale(v) {
  return v.scale === null ? fitScale(v) : v.scale;
}

function applyZoom() {
  const v = viewer;
  if (!v || !v.img) return;
  const s = effectiveScale(v);
  v.img.style.width = v.nw * s + "px";
  v.img.style.height = v.nh * s + "px";
  v.box.classList.toggle("zoomed", v.scale !== null);
  updateInfo();
}

// Change the zoom, keeping the image point under (cx, cy) -- viewer
// coordinates -- at the same place on screen.
function zoomTo(scale, cx, cy) {
  const v = viewer;
  if (!v || !v.img) return;
  const box = v.box;
  const before = effectiveScale(v);
  const fx = (box.scrollLeft + cx - v.img.offsetLeft) / (v.nw * before);
  const fy = (box.scrollTop + cy - v.img.offsetTop) / (v.nh * before);
  v.scale = scale;
  applyZoom();
  const after = effectiveScale(v);
  box.scrollLeft = fx * v.nw * after + v.img.offsetLeft - cx;
  box.scrollTop = fy * v.nh * after + v.img.offsetTop - cy;
}

function onViewerClick(ev) {
  const v = viewer;
  if (!v || !v.img || v.video) return; // let native video controls handle clicks
  if (v.scale === null) {
    const r = v.box.getBoundingClientRect();
    zoomTo(1, ev.clientX - r.left, ev.clientY - r.top);
  } else {
    v.scale = null;
    applyZoom();
  }
  showInfo();
}

function zoomStep(factor) {
  const v = viewer;
  if (!v || !v.img) return;
  const s = Math.min(64, Math.max(0.02, effectiveScale(v) * factor));
  zoomTo(s, v.box.clientWidth / 2, v.box.clientHeight / 2);
  showInfo();
}

function step(delta) {
  const v = viewer;
  if (!v) return;
  const i = v.index + delta;
  if (i < 0 || i >= v.images.length) {
    showInfo(i < 0 ? "first image" : "last image");
    return;
  }
  v.index = i;
  const name = v.images[i].name;
  lastViewed.set(v.dir, name);
  history.replaceState(history.state, "", fileUrl(v.dir, name));
  loadCurrent();
}

// The logical equivalent of "gexif --verbose --backup --rotate <way>"
// on the current file: back it up to "name~", then rewrite its EXIF
// Orientation in place.
async function rotateCurrent(way) {
  const v = viewer;
  if (!v || v.video) return;
  const f = v.images[v.index];
  showInfo("rotating...");
  try {
    const r = await fetch(rotateUrl(v.dir, f.name, way), { method: "POST" });
    if (!r.ok) throw new Error((await r.text()).trim() || `${r.status} ${r.statusText}`);
  } catch (e) {
    showInfo("rotate failed: " + e.message);
    return;
  }
  rotated.set(join(v.dir, f.name), Date.now());
  listCache.delete(v.dir);
  if (viewer === v && v.images[v.index] === f) {
    loadCurrent();
  }
}

function backToList() {
  const v = viewer;
  if (!v) return;
  if (history.state && history.state.fromList) history.back();
  else navigate(dirUrl(v.dir), false);
}

function updateInfo(note) {
  const v = viewer;
  if (!v) return;
  const f = v.images[v.index];
  const pct = v.img ? Math.round(effectiveScale(v) * 100) + "%" : "";
  const dims = v.img ? `${v.nw}x${v.nh}` : "";
  v.info.replaceChildren(
    el("span", { class: "name" }, f.name),
    el("span", {}, `${v.index + 1} / ${v.images.length}`),
    el("span", {}, fmtDate(f.mtime)),
    el("span", {}, dims),
    el("span", {}, v.scale === null ? `fit (${pct})` : pct),
    el("span", { class: "grow" }),
    note ? el("span", {}, note) : null);
}

function showInfo(note) {
  const v = viewer;
  if (!v) return;
  updateInfo(note);
  v.info.classList.remove("hidden");
  clearTimeout(v.infoTimer);
  if (!v.infoPinned) {
    v.infoTimer = setTimeout(() => v.info.classList.add("hidden"), 2000);
  }
}

window.addEventListener("resize", () => {
  if (viewer && viewer.scale === null) applyZoom();
});

document.addEventListener("keydown", (ev) => {
  if (!viewer) return;
  const cmd = ev.metaKey || ev.ctrlKey;

  if (cmd) {
    if (ev.key === "=" || ev.key === "+") {
      ev.preventDefault();
      zoomStep(ZOOM_STEP);
    } else if (ev.key === "-" || ev.key === "_") {
      ev.preventDefault();
      zoomStep(1 / ZOOM_STEP);
    } else if (ev.key === "0") {
      ev.preventDefault();
      viewer.scale = null;
      applyZoom();
      showInfo();
    } else if (ev.key === "ArrowRight") {
      ev.preventDefault();
      rotateCurrent("right");
    } else if (ev.key === "ArrowLeft") {
      ev.preventDefault();
      rotateCurrent("left");
    }
    return;
  }
  if (ev.altKey) return;

  switch (ev.key) {
    case "ArrowRight":
    case "ArrowDown":
    case "PageDown":
      ev.preventDefault();
      step(1);
      break;
    case " ":
      ev.preventDefault();
      step(ev.shiftKey ? -1 : 1);
      break;
    case "ArrowLeft":
    case "ArrowUp":
    case "PageUp":
    case "Tab":
      ev.preventDefault();
      step(-1);
      break;
    case "Home":
      ev.preventDefault();
      step(-viewer.index);
      break;
    case "End":
      ev.preventDefault();
      step(viewer.images.length - 1 - viewer.index);
      break;
    case "Escape":
    case "Backspace":
      ev.preventDefault();
      backToList();
      break;
    case "i":
      viewer.infoPinned = !viewer.infoPinned;
      showInfo();
      break;
  }
});

route();
