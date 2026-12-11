// Focus — UI thread. Deliberately framework-free: all data work happens in the
// Rust/WASM worker; this file only turns compact JSON rows into DOM.

// ------------------------------------------------------------------ worker RPC
const worker = new Worker(new URL("./worker.js", import.meta.url), { type: "module" });
const pending = new Map();
let seq = 0;
let readyResolve;
const ready = new Promise((r) => (readyResolve = r));
let storageKind = "?";

worker.onmessage = (e) => {
  const { id, r } = e.data;
  const o = JSON.parse(r);
  if (id === 0) {
    if (o.err !== undefined) return fatal(o.err);
    storageKind = o.ok.storage;
    // Restore this device's Focus before any screen queries (the worker runs messages in order).
    const fids = lsGet("focus", []);
    if (fids.length) rpc("focus.set", { ids: fids }).then((f) => { focusItems = f.items; drawFocusBar(); });
    readyResolve();
    return;
  }
  const p = pending.get(id);
  if (!p) return;
  pending.delete(id);
  if (e.data.bytes && o.ok) o.ok.bytes = e.data.bytes; // attachment downloads
  o.err !== undefined ? p.rej(new Error(o.err)) : p.res(o.ok);
};

// Counts calls that change data, so a screen can tell whether anything changed while it was open.
let writeSeq = 0;
const WRITE_OP = /^(undo|redo|attach\.put|attach\.delete)$|\.(update|set|setTags|complete|drop|delete|create|move|indent|outdent|toProject|reviewed|rename|addTime|setTimeZone|restore|undelete|use|save|apply|run|discard|import|importTodos)$/;
function rpc(op, args, transfer = []) {
  if (WRITE_OP.test(op)) writeSeq++;
  // Completing the item being timed stops the timer first, so its time counts.
  if (op === "task.complete" && args?.done !== false && typeof timerState === "function") {
    const tm = timerState();
    if (tm && (args.id === tm.id || args.ids?.includes(tm.id))) stopTimer();
  }
  return new Promise((res, rej) => {
    const id = ++seq;
    pending.set(id, { res, rej });
    worker.postMessage({ id, op, args }, transfer);
  });
}

// Mutations: run, refresh, schedule sync, surface errors.
async function mutate(op, args, { undo, quiet } = {}) {
  try {
    const r = await rpc(op, args);
    refresh();
    scheduleSync();
    if (undo) toast(undo, "Undo", () => rpc("undo").then(refresh));
    return r;
  } catch (err) {
    if (!quiet) toast(err.message, null, null, true);
    throw err;
  }
}

// ------------------------------------------------------------------ utils
const $ = (s, el = document) => el.querySelector(s);
const ESC = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" };
const esc = (s) => String(s ?? "").replace(/[&<>"']/g, (c) => ESC[c]);
const DAY = 86400000;
const startOfDay = (ms) => { const d = new Date(ms); d.setHours(0, 0, 0, 0); return d.getTime(); };
const settings = { "due.hour": 17, "defer.hour": 0, "soon.days": 2, "plan.start": 9, "plan.end": 18, "plan.days": "12345" };
const lsGet = (k, d) => { try { const v = localStorage.getItem(k); return v ? JSON.parse(v) : d; } catch { return d; } };
const lsSet = (k, v) => { try { localStorage.setItem(k, JSON.stringify(v)); } catch {} };
// Running inside the iPhone or Android app (Capacitor, see native/): native haptics and notifications.
const NATIVE = !!window.Capacitor?.isNativePlatform?.();
const ANDROID = NATIVE && window.Capacitor.getPlatform?.() === "android";
const IOS_APP = NATIVE && !ANDROID;
const plugin = (name) => (NATIVE ? window.Capacitor.Plugins?.[name] : null);

// Date formatters are made once and reused: toLocale*String builds a new formatter on every
// call, which was a fifth of the time spent drawing a screen. A formatter captures the device's
// time zone when it's made, so they're rebuilt when that changes (deviceTzChanged).
const dtfs = new Map();
function dtf(o) {
  const k = JSON.stringify(o);
  let f = dtfs.get(k);
  if (!f) dtfs.set(k, (f = new Intl.DateTimeFormat(undefined, o)));
  return f;
}
const F_TIME = { hour: "numeric", minute: "2-digit" }, F_MD = { month: "short", day: "numeric" }, F_YMD = { year: "numeric", month: "short", day: "numeric" };
const F_WD = { weekday: "short" }, F_WMD = { weekday: "short", month: "short", day: "numeric" };
const fmtTime = (d) => dtf(F_TIME).format(d);
// Time zones: a project can show its dates in its own zone (e.g. a trip abroad).
// Re-read when the app comes back or once a minute: phones change zone when you land, and
// a project in the zone you're now in must stop showing as foreign ("9:00 AM Tokyo").
let DEVICE_TZ = Intl.DateTimeFormat().resolvedOptions().timeZone;
function deviceTzChanged() {
  const z = Intl.DateTimeFormat().resolvedOptions().timeZone;
  if (z === DEVICE_TZ) return false;
  DEVICE_TZ = z;
  dtfs.clear();
  return true;
}
const tzFmts = new Map();
function tzOffsetMin(tz, ms) {
  let f = tzFmts.get(tz);
  if (!f) {
    f = new Intl.DateTimeFormat("en-US", { timeZone: tz, hourCycle: "h23", year: "numeric", month: "numeric", day: "numeric", hour: "numeric", minute: "numeric", second: "numeric" });
    tzFmts.set(tz, f);
  }
  const p = {};
  for (const x of f.formatToParts(new Date(ms))) p[x.type] = x.value;
  return Math.round((Date.UTC(+p.year, +p.month - 1, +p.day, +p.hour % 24, +p.minute, +p.second) - Math.floor(ms / 1000) * 1000) / 60000);
}
const foreignTz = (tz) => !!tz && tz !== DEVICE_TZ;
// A timestamp moved so that local-time formatting shows the wall clock of `tz`.
const shiftTo = (ms, tz) => (foreignTz(tz) ? ms + (tzOffsetMin(tz, ms) + new Date(ms).getTimezoneOffset()) * 60000 : ms);
const tzCity = (tz) => tz.split("/").pop().replace(/_/g, " ");
// Dates are displayed with a trailing city ("8:00 AM Tokyo"); drop it before re-parsing an edited value.
const stripTz = (text, tz) => (foreignTz(tz) && text ? text.replace(new RegExp("\\s*" + tzCity(tz).replace(/[.*+?^${}()|[\]\\]/g, "\\$&") + "\\s*$", "i"), "") : text);

function fmtDate(ms, { time = true, tz } = {}) {
  if (ms == null) return "";
  const foreign = foreignTz(tz);
  if (foreign) ms = shiftTo(ms, tz);
  const d = new Date(ms);
  const today = startOfDay(foreign ? shiftTo(Date.now(), tz) : Date.now());
  const diff = Math.round((startOfDay(ms) - today) / DAY);
  let s;
  // "Today"/"Tomorrow"/weekdays would count from the other zone's calendar, which misleads
  // when it's a different day there; show plain dates instead.
  if (foreign) s = dtf(d.getFullYear() === new Date().getFullYear() ? F_MD : F_YMD).format(d);
  else if (diff === 0) s = "Today";
  else if (diff === 1) s = "Tomorrow";
  else if (diff === -1) s = "Yesterday";
  else if (diff > 1 && diff < 7) s = dtf(F_WD).format(d);
  else if (d.getFullYear() === new Date().getFullYear()) s = dtf(F_MD).format(d);
  else s = dtf(F_YMD).format(d);
  if (time && (d.getHours() || d.getMinutes())) s += " " + fmtTime(d) + (foreign ? " " + tzCity(tz) : "");
  return s;
}
function fmtFull(ms, tz) {
  if (ms == null) return "";
  const o = { weekday: "short", month: "short", day: "numeric", year: "numeric", hour: "numeric", minute: "2-digit" };
  if (!foreignTz(tz)) return dtf(o).format(ms);
  return dtf({ ...o, timeZone: tz }).format(ms) + " " + tzCity(tz);
}
const fmtEst = (m) => (m >= 60 ? `${Math.floor(m / 60)}h${m % 60 ? ` ${m % 60}m` : ""}` : `${m}m`);

const ICON = {
  inbox: '<path d="M3 13h5l2 3h4l2-3h5"/><path d="M5 5h14l2 8v6H3v-6z"/>',
  gantt: '<path d="M4 5h8M8 12h9M6 19h12"/><path d="M3 3v18"/>',
  plan: '<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/>',
  history: '<path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5M12 7v5l3 2"/>',
  forecast: '<rect x="3" y="5" width="18" height="16" rx="2"/><path d="M3 10h18M8 3v4M16 3v4"/>',
  flag: '<path d="M5 21V4M5 4h11l-2 4 2 4H5"/>',
  check: '<path d="M5 12.5l4.5 4.5L19 7"/>',
  projects: '<path d="M3 7h6l2 2h10v10H3z"/>',
  tags: '<path d="M3 12V4h8l10 10-8 8z"/><circle cx="7.5" cy="8.5" r="1.3"/>',
  review: '<path d="M21 12a9 9 0 1 1-3-6.7L21 8"/><path d="M21 3v5h-5"/>',
  done: '<circle cx="12" cy="12" r="9"/><path d="M8 12.5l3 3 5-6"/>',
  search: '<circle cx="11" cy="11" r="7"/><path d="M20 20l-4-4"/>',
  persp: '<circle cx="12" cy="12" r="3"/><path d="M2 12s4-7 10-7 10 7 10 7-4 7-10 7S2 12 2 12z"/>',
  gear: '<circle cx="12" cy="12" r="3"/><path d="M12 2v3M12 19v3M4.2 4.2l2.1 2.1M17.7 17.7l2.1 2.1M2 12h3M19 12h3M4.2 19.8l2.1-2.1M17.7 6.3l2.1-2.1"/>',
  sync: '<path d="M21 12a9 9 0 0 1-15.5 6.3L3 16M3 12a9 9 0 0 1 15.5-6.3L21 8"/><path d="M21 3v5h-5M3 21v-5h5"/>',
  pin: '<path d="M12 21s-6-5.6-6-11a6 6 0 0 1 12 0c0 5.4-6 11-6 11z"/><circle cx="12" cy="10" r="2.2"/>',
  sliders: '<path d="M4 7h10M18 7h2M4 17h4M12 17h8"/><circle cx="16" cy="7" r="2"/><circle cx="10" cy="17" r="2"/>',
  more: '<circle cx="5" cy="12" r="1.2"/><circle cx="12" cy="12" r="1.2"/><circle cx="19" cy="12" r="1.2"/>',
  close: '<path d="M6 6l12 12M18 6L6 18"/>',
  chev: '<path d="M9 6l6 6-6 6"/>',
  down: '<path d="M6 9l6 6 6-6"/>',
  note: '<path d="M5 4h10l4 4v12H5z"/><path d="M9 12h6M9 16h4"/>',
  repeat: '<path d="M17 2l3 3-3 3"/><path d="M4 11V9a4 4 0 0 1 4-4h12M7 22l-3-3 3-3"/><path d="M20 13v2a4 4 0 0 1-4 4H4"/>',
  folder: '<path d="M3 6h6l2 2h10v11H3z"/>',
  plus: '<path d="M12 5v14M5 12h14"/>',
  select: '<rect x="4" y="4" width="16" height="16" rx="3"/><path d="M8 12l3 3 5-6"/>',
  undo: '<path d="M9 14L4 9l5-5"/><path d="M4 9h11a5 5 0 0 1 0 10h-3"/>',
  redo: '<path d="M15 14l5-5-5-5"/><path d="M20 9H9a5 5 0 0 0 0 10h3"/>',
  clock: '<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/>',
  focus: '<circle cx="12" cy="12" r="8.5"/><circle cx="12" cy="12" r="4"/><circle cx="12" cy="12" r=".8"/>',
  proj: '<rect x="4" y="4" width="16" height="16" rx="4.5"/>',
  jump: '<path d="M4 6h10M4 12h7M4 18h10"/><path d="M15 9l4 3-4 3"/>',
  clip: '<path d="M20 11.5l-8 8a5 5 0 0 1-7-7l8.5-8.5a3.5 3.5 0 0 1 5 5L10 17.5a2 2 0 0 1-3-3l7.5-7.5"/>',
  file: '<path d="M6 3h8l4 4v14H6z"/><path d="M14 3v4h4"/>',
  tpl: '<rect x="4" y="3" width="16" height="18" rx="2"/><path d="M8 8h8M8 12h8M8 16h5"/>',
  bell: '<path d="M6 16V11a6 6 0 0 1 12 0v5l1.5 2h-15z"/><path d="M10 20.5a2 2 0 0 0 4 0"/>',
};
const icon = (n, cls = "") => `<svg class="${cls}" viewBox="0 0 24 24">${ICON[n]}</svg>`;

function toast(msg, action, fn, err) {
  const t = $("#toast");
  t.className = err ? "err" : "";
  t.innerHTML = `<span>${esc(msg)}</span>${action ? `<button>${esc(action)}</button>` : ""}`;
  t.hidden = false;
  if (action) t.querySelector("button").onclick = () => { t.hidden = true; fn(); };
  clearTimeout(toast.t);
  toast.t = setTimeout(() => (t.hidden = true), err ? 6000 : 4000);
}

function fatal(msg) {
  $("#main").innerHTML = `<div class="empty"><b>Couldn't start</b>${esc(msg)}</div>`;
}

// ------------------------------------------------------------------ routing
// Routes: home | list/<view>[/<id>] | projects | tags | forecast | search | settings | persp/<id>
const nav = { route: [], scroll: {} };
function parseHash() {
  const h = location.hash.replace(/^#\/?/, "");
  return h ? h.split("/").map(decodeURIComponent) : ["home"];
}
function go(...parts) {
  nav.scroll[location.hash] = $("#main").scrollTop;
  location.hash = "#/" + parts.map(encodeURIComponent).join("/");
}
addEventListener("hashchange", () => {
  exitSelect(); closeSheet(); closeDock(); cursor = null;
  const dir = navDirection(location.hash);
  // The swipe-back gesture moves the screens itself; it only needs the screen drawn.
  const drawn = edge.onRender;
  if (drawn) { edge.onRender = null; return drawn(render(true)); }
  slideTo(dir, () => render(true));
});
// history.length can't tell whether there's a screen to go back to (it counts forward entries
// and the whole desktop session), so this follows the app's own stack.
$("#back").onclick = () => (navStack.length > 1 ? history.back() : go("home"));

let current = null; // { render(), title, ctx }
let renderToken = 0;

async function render(fresh) {
  const r = parseHash();
  nav.route = r;
  const tok = ++renderToken;
  const [kind, a, b] = r;
  if (kind === "home" && desk.matches && !location.hash) { location.replace("#/list/inbox"); return; }
  $("#back").hidden = kind === "home" || desk.matches;
  drawSide();
  $("#fab").hidden = kind === "settings" || kind === "pedit";
  const screens = { home: Home, list: List, projects: Projects, tags: Tags, forecast: Forecast, plan: Plan, timeline: Timeline, search: Search, settings: Settings, pedit: PerspectiveEdit };
  main.classList.remove("reorder", "tl");
  current = (screens[kind] || Home)(a, b);
  await current.draw(tok);
  if (fresh && tok === renderToken) $("#main").scrollTop = nav.scroll[location.hash] || 0;
}

let inspPre = null; // { id, p }: item details fetched on press (see openInspector)
let refreshQueued = false;
function refresh() {
  inspPre = null; // prefetched item details may be stale now
  scheduleNativeSoon(); // every change redraws; the app's reminders follow (debounced)
  if (refreshQueued) return;
  refreshQueued = true;
  requestAnimationFrame(async () => {
    refreshQueued = false;
    if (current) await current.draw(renderToken);
    markCurrent(cursor);
    drawSide();
    updateBadge();
  });
}

function setHeader(title, actions = "") {
  $("#title").textContent = title;
  $("#hact").innerHTML = actions + syncButton();
}
function syncButton() {
  return settings["dav.url"] ? `<button class="hbtn ${syncing ? "spin" : ""}" data-act="sync" aria-label="Sync">${icon("sync")}</button>` : "";
}
$("#hdr").addEventListener("click", (e) => {
  const b = e.target.closest("[data-act]");
  if (!b) return;
  const act = b.dataset.act;
  if (act === "sync") syncNow(true);
  else current?.onHeader?.(act, b);
});

// ------------------------------------------------------------------ rows
function rowClass(r, now) {
  let c = "row s-" + r.s;
  if (r.ip) c += " ip";
  if (r.ch && !r.ip) c += " grp";
  if (r.f || r.ef) c += " f";
  if (r.du != null && r.s !== "x" && r.s !== "z") {
    if (r.du < now) c += " over";
    else if (r.du < now + settings["soon.days"] * DAY) c += " soon";
  }
  return c;
}

// Collapsed action groups (per device, like OmniFocus's own expanded state).
const collapsed = new Set(lsGet("collapsed", []));
function toggleCollapsed(id, open = collapsed.has(id)) {
  open ? collapsed.delete(id) : collapsed.add(id);
  lsSet("collapsed", [...collapsed]);
}

function rowHTML(r, now, opts = {}) {
  const meta = [];
  if (r.ip && r.ps && r.ps !== "active") meta.push(`<span>${esc({ inactive: "On Hold", done: "Completed", dropped: "Dropped" }[r.ps] || r.ps)}</span>`);
  if (r.p && !opts.hideProject) meta.push(`<span class="pj">${esc(r.p)}</span>`);
  else if (r.ib && opts.showInbox) meta.push(`<span class="pj">Inbox</span>`);
  if (r.tg) meta.push(`<span class="tg">${esc(r.tg)}</span>`);
  if (r.c != null) meta.push(`<span class="du">✓ ${esc(fmtDate(r.c, { tz: r.tz }))}</span>`);
  else {
    if (r.du != null) meta.push(`<span class="du">Due ${esc(fmtDate(r.du, { tz: r.tz }))}</span>`);
    if (r.df != null && r.df > now) meta.push(`<span class="du">Defer ${esc(fmtDate(r.df, { tz: r.tz }))}</span>`);
    if (r.pl != null) meta.push(`<span class="du">Plan ${esc(fmtDate(r.pl, { tz: r.tz }))}</span>`);
  }
  if (r.es) meta.push(`<span>${icon("clock")}${fmtEst(r.es)}</span>`);
  if (r.rp) meta.push(`<span>${icon("repeat")}</span>`);
  if (opts.sub) meta.push(`<span>${esc(opts.sub)}</span>`);
  if (r.no) meta.push(`<span>${icon("note")}</span>`);
  if (r.at) meta.push(`<span>${icon("clip")}</span>`);
  const side = opts.side != null ? [opts.side] : [];
  if (opts.side == null && r.ch) {
    side.push(opts.indent && !r.ip
      ? `<button class="disc${collapsed.has(r.id) ? "" : " open"}" data-act="disc" aria-label="${collapsed.has(r.id) ? "Expand" : "Collapse"} subtasks" aria-expanded="${!collapsed.has(r.id)}"><span>${r.ch}</span>${icon("chev")}</button>`
      : `<span>${r.ch}</span>`);
  }
  if (r.f) side.push(`<span class="flg"></span>`);
  else if (r.ef && opts.side == null) side.push(`<span class="flg inh"></span>`);
  if (opts.extra) side.push(opts.extra);
  const dp = opts.indent && r.dp ? ` style="--dp:${Math.min(r.dp - (opts.base || 0), 8)}"` : "";
  return `<div class="${rowClass(r, now)}${sel.ids.has(r.id) ? " sel" : ""}${r.id === cursor ? " cur" : ""}" data-id="${esc(r.id)}"${r.ip ? ' data-ip="1"' : ""}${dp}${!r.ip && desk.matches ? ' draggable="true"' : ""}>` +
    `<button class="chk" data-act="chk" aria-label="Complete"></button>` +
    `<div class="bd"><div class="nm"><span>${esc(r.n) || '<span style="color:var(--dim2)">Untitled</span>'}</span></div>${meta.length ? `<div class="mt">${meta.join("")}</div>` : ""}</div>` +
    (side.length ? `<div class="side">${side.join("")}</div>` : "") + (r.ip ? "" : `<span class="grip" aria-hidden="true"></span>`) + `</div>`;
}

function groupsHTML(groups, opts = {}) {
  const now = Date.now();
  let out = "";
  let n = 0;
  for (const g of groups) {
    if (!g.rows.length) continue;
    if (g.title) out += `<div class="gh${g.key === "overdue" || g.key === "!" ? " over" : ""}">${esc(g.title)} <span class="n">${g.rows.length}</span></div>`;
    let hideBelow = Infinity; // depth of the collapsed ancestor whose subtree we're skipping
    for (const r of g.rows) {
      const dp = r.dp || 0;
      if (opts.indent) {
        if (dp > hideBelow) continue;
        hideBelow = r.ch && !r.ip && collapsed.has(r.id) ? dp : Infinity;
      }
      out += rowHTML(r, now, opts);
    }
    n += g.rows.length;
  }
  return n ? out : `<div class="empty"><b>${esc(opts.emptyTitle || "Nothing here")}</b>${esc(opts.emptyText || "")}</div>`;
}

// Row interactions (delegated): tap → inspector, checkbox → complete, swipe, long-press → select.
const main = $("#main");
// iOS only shows :active (press feedback) on elements with a touch listener on the way up.
document.addEventListener("touchstart", () => {}, { passive: true });

// ------------------------------------------------------------------ motion
// Lists change in place: rows that stay slide to their new spots, new rows fade in, removed
// rows fade out underneath (FLIP). Screen changes slide like a navigation stack (slideTo).
// Everything is skipped under "reduce motion".
const reduceMotion = () => matchMedia("(prefers-reduced-motion: reduce)").matches;
const EASE = "cubic-bezier(.2,.8,.2,1)";
const pulseNext = new Map(); // row id → class to play once after the next redraw

// Haptic tick: vibrate where supported (Android); on iPhone, toggling a hidden
// <input switch> makes Safari (iOS 18+) play the system haptic.
function haptic(ms = 8) {
  const H = plugin("Haptics");
  if (H) return void H.impact({ style: ms >= 20 ? "HEAVY" : ms >= 12 ? "MEDIUM" : "LIGHT" }).catch(() => {});
  if (navigator.vibrate) return void navigator.vibrate(ms);
  if (!/iPhone|iPad/.test(navigator.userAgent)) return;
  const l = document.createElement("label");
  l.setAttribute("aria-hidden", "true");
  l.style.cssText = "position:fixed;left:-99px;opacity:0;pointer-events:none";
  l.innerHTML = '<input type="checkbox" switch>';
  document.body.append(l);
  l.click();
  l.remove();
}

function morph(html, el = main) {
  const route = location.hash;
  // Very long lists (e.g. Completed) skip it: measuring thousands of rows costs more than it's worth.
  const same = el.dataset.route === route && !reduceMotion() && !document.hidden && el.getElementsByClassName("row").length < 600;
  el.dataset.route = route;
  if (!same) { el.innerHTML = html; applyPulses(el); return; }
  const box = el.getBoundingClientRect();
  const keyOf = (n) => (n.classList.contains("gh") ? "gh:" + (n.firstChild?.textContent || "").trim() : n.dataset.id);
  const old = new Map();
  for (const n of el.querySelectorAll(".row[data-id], .gh")) {
    const r = n.getBoundingClientRect();
    if (r.bottom < box.top - 60 || r.top > box.bottom + 60) continue; // off screen: nothing to animate
    const k = keyOf(n);
    if (!old.has(k)) old.set(k, { n, top: r.top, left: r.left, w: r.width, h: r.height });
  }
  el.innerHTML = html;
  applyPulses(el);
  if (!old.size) return;
  const seen = new Set();
  for (const n of el.querySelectorAll(".row[data-id], .gh")) {
    const k = keyOf(n);
    const o = old.get(k);
    const r = n.getBoundingClientRect();
    if (r.bottom < box.top || r.top > box.bottom) { if (o) seen.add(k); continue; }
    if (!o || seen.has(k)) {
      if (!n.classList.contains("gh")) n.animate([{ opacity: 0, transform: "translateY(-8px)" }, { opacity: 1, transform: "none" }], { duration: 260, easing: EASE });
      continue;
    }
    seen.add(k);
    const dy = o.top - r.top;
    if (Math.abs(dy) > 1) n.animate([{ transform: `translateY(${dy}px)` }, { transform: "none" }], { duration: 320, easing: EASE });
  }
  // Removed rows: a snapshot fades out where the row was, under the rows sliding up.
  for (const [k, o] of old) {
    if (seen.has(k) || k.startsWith("gh:")) continue;
    const g = o.n;
    g.classList.add("ghost");
    Object.assign(g.style, { top: o.top - box.top + el.scrollTop + "px", left: o.left - box.left + "px", width: o.w + "px", height: o.h + "px" });
    el.prepend(g);
    g.animate([{ opacity: 1, transform: "none" }, { opacity: 0, transform: g.classList.contains("s-x") ? "translateX(24px)" : "scale(.97)" }], { duration: 240, easing: "ease-in", fill: "forwards" })
      .finished.then(() => g.remove(), () => g.remove());
  }
}
function applyPulses(el) {
  if (!pulseNext.size) return;
  for (const [id, cls] of pulseNext) el.querySelector(`.row[data-id="${CSS.escape(id)}"]`)?.classList.add(cls);
  pulseNext.clear();
}

// Navigation direction for the slide: back if we return to the previous screen.
const navStack = [location.hash];
function navDirection(hash) {
  if (navStack.length > 1 && navStack[navStack.length - 2] === hash) { navStack.pop(); return "back"; }
  if (navStack[navStack.length - 1] !== hash) navStack.push(hash);
  if (navStack.length > 50) navStack.shift();
  return "fwd";
}
// Screen changes slide like a navigation stack (a quick crossfade on the desktop layout). Done
// by hand rather than with View Transitions: those make the browser paint and capture the old
// screen before the new one is even built, which made every tap ~40 ms slower on a phone. Here
// the visible part of the old screen is copied into a layer over #main at once (so whatever the
// new screen draws meanwhile stays hidden), and when it's ready both start moving in that frame.
let slideEnd = null;
async function slideTo(dir, update) {
  slideEnd?.();
  if (reduceMotion() || document.hidden || main.classList.contains("tl")) return update();
  const layer = oldScreenLayer();
  const title = $("#title");
  const out = title.animate([{ opacity: 1 }, { opacity: 0 }], { duration: 90, fill: "forwards" });
  const anims = [out];
  let ended = false;
  const end = (slideEnd = () => {
    if (ended) return;
    ended = true;
    if (slideEnd === end) slideEnd = null;
    for (const a of anims) a.cancel();
    layer.remove();
    main.style.zIndex = "";
  });
  try {
    await update();
  } catch (err) {
    end();
    throw err;
  }
  if (ended) return;
  out.cancel();
  const D = 320, shadow = "-10px 0 30px rgba(0,0,0,.35)", noShadow = "-10px 0 30px rgba(0,0,0,0)";
  const run = (el, frames, o) => { const a = el.animate(frames, { duration: D, easing: EASE, ...o }); anims.push(a); return a; };
  run(title, [{ opacity: 0 }, { opacity: 1 }], { duration: 200, easing: "ease-out" });
  let last;
  if (desk.matches) {
    run(layer, [{ opacity: 1 }, { opacity: 0 }], { duration: 140, easing: "ease-out", fill: "forwards" });
    last = run(main, [{ opacity: 0 }, { opacity: 1 }], { duration: 200, easing: "ease-out" });
  } else if (dir === "back") {
    layer.style.zIndex = 3; // over the new screen's #sub too
    last = run(layer, [{ transform: "none", boxShadow: shadow }, { transform: "translateX(100%)", boxShadow: shadow }], { fill: "forwards" });
    run(main, [{ transform: "translateX(-28%)", opacity: 0.4 }, { transform: "none", opacity: 1 }]);
  } else {
    main.style.zIndex = 1;
    run(layer, [{ transform: "none", opacity: 1 }, { transform: "translateX(-28%)", opacity: 0.4 }], { fill: "forwards" });
    last = run(main, [{ transform: "translateX(100%)", boxShadow: shadow }, { transform: "none", boxShadow: noShadow }]);
  }
  last.finished.then(end, () => {});
}
// Swipe from the left edge to go back, following the finger, like a native navigation stack
// (phones, in the app or the installed web app; Safari tabs have their own edge gesture). The
// current screen's copy (oldScreenLayer) moves with the finger; the previous screen is drawn
// underneath as soon as the swipe starts. Let go past a third of the way, or flick, to go back.
const EDGE = 24;
const edge = { armed: false, on: false, onRender: null };
const swipeBackOK = () =>
  !desk.matches && (NATIVE || matchMedia("(display-mode: standalone)").matches) && navStack.length > 1 &&
  !$("#back").hidden && $("#sheet").hidden && !sel.on && !edge.on;
// The move and end listeners go on the touched element: drawing the previous screen replaces
// it, and a removed element's touch events no longer reach the document.
document.addEventListener("touchstart", (e) => {
  const t = e.touches[0];
  if (e.touches.length !== 1 || t.clientX > EDGE || !swipeBackOK()) return;
  Object.assign(edge, { armed: true, x0: t.clientX, y0: t.clientY, lastX: t.clientX, lastT: e.timeStamp, v: 0, p: 0 });
  const el = e.target;
  const end = () => {
    el.removeEventListener("touchmove", moveSwipeBack);
    el.removeEventListener("touchend", end);
    el.removeEventListener("touchcancel", end);
    endSwipeBack();
  };
  el.addEventListener("touchmove", moveSwipeBack, { passive: false });
  el.addEventListener("touchend", end);
  el.addEventListener("touchcancel", end);
}, { passive: true, capture: true });
function moveSwipeBack(e) {
  if (!edge.armed) return;
  const t = e.touches[0], dx = t.clientX - edge.x0, dy = t.clientY - edge.y0;
  if (!edge.on) {
    if (Math.abs(dy) > 10 && Math.abs(dy) > dx) return void (edge.armed = false); // a scroll
    if (dx < 8) return;
    beginSwipeBack();
  }
  e.preventDefault();
  const dt = Math.max(1, e.timeStamp - edge.lastT);
  edge.v = 0.6 * edge.v + 0.4 * ((t.clientX - edge.lastX) / dt);
  edge.lastX = t.clientX;
  edge.lastT = e.timeStamp;
  setSwipeBack(Math.min(1, Math.max(0, dx / innerWidth)));
}
function beginSwipeBack() {
  slideEnd?.();
  edge.on = true;
  edge.layer = oldScreenLayer();
  Object.assign(edge.layer.style, { zIndex: 3, boxShadow: "-10px 0 30px rgba(0,0,0,.35)" });
  edge.ready = false;
  main.style.opacity = "0"; // until the previous screen is drawn
  edge.drawn = new Promise((res) => {
    edge.onRender = (p) => Promise.resolve(p).catch(() => {}).then(() => { edge.ready = true; setSwipeBack(edge.p); res(); });
  });
  nav.scroll[location.hash] = main.scrollTop; // kept if the swipe is called off
  history.back();
}
function setSwipeBack(p) {
  edge.p = p;
  edge.layer.style.transform = `translateX(${p * 100}%)`;
  main.style.transform = `translateX(${-28 * (1 - p)}%)`;
  main.style.opacity = edge.ready ? String(0.4 + 0.6 * p) : "0";
}
function endSwipeBack() {
  if (!edge.armed) return;
  edge.armed = false;
  if (!edge.on) return;
  if (performance.now() - edge.lastT > 100) edge.v = 0; // held still before letting go: no flick
  const back = edge.v > 0.35 || (edge.p > 0.33 && edge.v > -0.2);
  const { layer, p } = edge;
  const o = { duration: 120 + 220 * (back ? 1 - p : p), easing: "cubic-bezier(.2,.8,.2,1)", fill: "forwards" };
  const a1 = layer.animate([{ transform: layer.style.transform }, { transform: back ? "translateX(100%)" : "none" }], o);
  const a2 = main.animate([{ transform: main.style.transform, opacity: main.style.opacity }, { transform: back ? "none" : "translateX(-28%)", opacity: back ? 1 : edge.ready ? 0.4 : 0 }], o);
  const cleanup = () => {
    a1.cancel();
    a2.cancel();
    layer.remove();
    main.style.transform = main.style.opacity = "";
    edge.on = false;
  };
  Promise.all([a1.finished, edge.drawn]).then(() => {
    if (back) return cleanup();
    // Called off: put the screen we left back, drawn under the copy, then drop the copy.
    edge.drawn = new Promise((res) => { edge.onRender = (q) => Promise.resolve(q).catch(() => {}).then(res); });
    history.forward();
    edge.drawn.then(cleanup);
  }, cleanup);
}
// A copy of what the screen shows now, in a fixed layer over it: the bar under the header
// (#sub, e.g. Available/Remaining/All) if there is one, and the children of #main in view.
function oldScreenLayer() {
  const st = main.scrollTop, h = main.clientHeight, r = main.getBoundingClientRect(), cs = getComputedStyle(main);
  const sub = $("#sub"), subH = sub.childElementCount ? sub.offsetHeight : 0;
  const top = subH ? sub.getBoundingClientRect().top : r.top;
  const layer = document.createElement("div");
  layer.className = "slide-old";
  layer.inert = true;
  Object.assign(layer.style, { top: top + "px", left: r.left + "px", width: r.width + "px", height: r.bottom - top + "px" });
  if (subH) {
    const sc = document.createElement("div");
    sc.className = "slide-sub";
    sc.style.height = subH + "px";
    for (const c of sub.children) sc.append(c.cloneNode(true));
    layer.append(sc);
  }
  const port = document.createElement("div");
  port.className = "slide-port";
  Object.assign(port.style, { height: r.height + "px", paddingLeft: cs.paddingLeft, paddingRight: cs.paddingRight });
  layer.append(port);
  const inner = document.createElement("div");
  inner.className = "slide-inner";
  let first = null;
  for (const c of main.children) {
    if (c.classList.contains("ghost")) continue;
    const top = c.offsetTop, bot = top + c.offsetHeight;
    if (bot <= st) continue;
    if (top >= st + h) break;
    if (first == null) first = top - (parseFloat(getComputedStyle(c).marginTop) || 0);
    inner.append(c.cloneNode(true));
  }
  inner.style.transform = `translateY(${(first ?? st) - st}px)`;
  port.append(inner);
  $("#app").append(layer);
  return layer;
}
let lastData = null; // last list payload, for selection helpers

main.addEventListener("click", (e) => {
  if (swipe.moved) return;
  const row = e.target.closest(".row");
  if (row) {
    const id = row.dataset.id;
    if (e.target.closest(".grip")) return;
    if (e.shiftKey && desk.matches) {
      // Range select from the anchor (last clicked/selected row) to here.
      const order = visibleRows().map((x) => x.dataset.id);
      const anchor = order.includes(sel.anchor) ? sel.anchor : order.includes(cursor) ? cursor : id;
      const [i, j] = [order.indexOf(anchor), order.indexOf(id)].sort((x, y) => x - y);
      if (!sel.on) enterSelect(null);
      order.slice(i, j + 1).forEach((x) => sel.ids.add(x));
      sel.anchor = anchor;
      main.querySelectorAll(".row").forEach((x) => x.classList.toggle("sel", sel.ids.has(x.dataset.id)));
      drawSelbar();
      return;
    }
    if ((e.metaKey || e.ctrlKey) && desk.matches) {
      if (!sel.on) enterSelect(id); else toggleSelect(id, row);
      sel.anchor = id;
      return;
    }
    if (e.target.closest('[data-act="disc"]')) {
      toggleCollapsed(id);
      haptic(5);
      return refresh();
    }
    if (sel.on) return toggleSelect(id, row);
    if (e.target.closest('[data-act="chk"]')) return completeRow(row);
    if (current?.onRow?.(id, row) === false) return;
    return openInspector(id);
  }
  const t = e.target.closest("[data-go],[data-act]");
  if (t) current?.onClick?.(t, e);
});

function findRow(id) {
  if (!lastData) return null;
  for (const g of lastData.groups) for (const r of g.rows) if (r.id === id) return r;
  return null;
}

// Like OmniFocus, a checked item stays a moment (struck through) before leaving the list, so
// a mis-tap can be undone in place and a run of checks doesn't make the list jump under your
// finger. Each check restarts the pause.
const linger = { t: 0 };
function lingerRefresh(ms = 1300) {
  clearTimeout(linger.t);
  linger.t = setTimeout(refresh, ms);
}
async function completeRow(row) {
  const id = row.dataset.id;
  const r = findRow(id);
  const done = !row.classList.contains("s-x");
  row.classList.add(done ? "s-x" : "s-a");
  row.classList.remove(done ? "s-a" : "s-x", "just-done");
  if (done) { void row.offsetWidth; row.classList.add("just-done"); }
  haptic(done ? 10 : 6);
  let res;
  try { res = await rpc("task.complete", { id, done }); }
  catch (err) { row.classList.toggle("s-x", !done); toast(err.message, null, null, true); return; }
  scheduleSync();
  updateBadge();
  if (done && r?.rp) pulseNext.set(id, "repeated");
  toast(done ? (r?.rp ? "Repeating — next occurrence scheduled" : "Completed") : "Marked incomplete", "Undo", () => rpc("undo").then(refresh));
  done ? lingerRefresh(r?.rp ? 700 : 1300) : refresh();
  return res;
}

// Swipe: right = complete, left = flag.
const swipe = { el: null, x0: 0, y0: 0, dx: 0, moved: false, active: false };
main.addEventListener("pointerdown", (e) => {
  const row = e.target.closest(".row");
  if (!row || sel.on || e.target.closest(".chk") || e.pointerType === "mouse") return; // mice drag instead
  if (e.clientX <= EDGE && swipeBackOK()) return; // the edge belongs to swipe-back
  Object.assign(swipe, { el: row, x0: e.clientX, y0: e.clientY, dx: 0, moved: false, active: false });
  clearTimeout(swipe.lp);
  swipe.lp = setTimeout(() => {
    if (!swipe.moved && swipe.el) {
      enterSelect(row.dataset.id);
      armTouchDrag(row, swipe.x0, swipe.y0, true); // keep holding and move to drag it
      swipe.el = null;
      swipe.moved = true;
      setTimeout(() => (swipe.moved = false), 400);
    }
  }, 520);
}, { passive: true });
main.addEventListener("pointermove", (e) => {
  if (!swipe.el) return;
  const dx = e.clientX - swipe.x0, dy = e.clientY - swipe.y0;
  if (!swipe.active) {
    if (Math.abs(dy) > 10) { clearTimeout(swipe.lp); swipe.el = null; return; }
    if (Math.abs(dx) > 12) { swipe.active = true; swipe.moved = true; clearTimeout(swipe.lp); swipe.el.classList.add("swiping"); }
    else return;
  }
  swipe.dx = dx;
  swipe.el.style.transform = `translateX(${dx}px)`;
  swipeReveal(swipe.el, dx);
}, { passive: true });
// What's under a swiped row: green with a check (complete) or orange with a flag. Crossing the
// threshold "arms" it with a haptic tick.
const SWIPE_AT = 90;
function swipeReveal(row, dx) {
  let u = swipe.under;
  if (!u) {
    u = swipe.under = document.createElement("div");
    u.className = "swipe-under";
    u.innerHTML = `<span class="l">${icon("check")}</span><span class="r">${icon("flag")}</span>`;
    row.before(u);
  }
  Object.assign(u.style, { top: row.offsetTop + "px", height: row.offsetHeight + "px" });
  const side = dx > 0 ? "done" : "flag";
  if (u.dataset.side !== side) { u.dataset.side = side; u.classList.remove("armed"); }
  const armed = Math.abs(dx) > SWIPE_AT;
  if (armed !== u.classList.contains("armed")) { u.classList.toggle("armed", armed); if (armed) haptic(8); }
  u.style.setProperty("--p", Math.min(Math.abs(dx) / SWIPE_AT, 1));
}
function endSwipe() {
  clearTimeout(swipe.lp);
  const el = swipe.el;
  swipe.el = null;
  if (!el || !swipe.active) return;
  el.classList.remove("swiping");
  el.classList.add("snap");
  el.style.transform = "";
  const under = swipe.under;
  swipe.under = null;
  if (under) { under.classList.add("out"); setTimeout(() => under.remove(), 220); }
  setTimeout(() => el.classList.remove("snap"), 220);
  const id = el.dataset.id;
  if (swipe.dx > SWIPE_AT) completeRow(el);
  else if (swipe.dx < -SWIPE_AT) {
    const r = findRow(id);
    if (!(r && r.f)) pulseNext.set(id, "flagpop");
    mutate("task.update", { id, patch: { flagged: !(r && r.f) } }, { undo: r && r.f ? "Unflagged" : "Flagged" });
  }
  setTimeout(() => (swipe.moved = false), 50);
}
main.addEventListener("pointerup", endSwipe);
main.addEventListener("pointercancel", endSwipe);

// ------------------------------------------------------------------ selection
const sel = { on: false, ids: new Set() };
function enterSelect(id) {
  sel.on = true;
  document.body.classList.add("selecting");
  sel.ids = new Set(id ? [id] : []);
  haptic(15);
  drawSelbar();
  main.querySelectorAll(".row").forEach((r) => r.classList.toggle("sel", sel.ids.has(r.dataset.id)));
}
function selectAll() {
  lastData?.groups.forEach((g) => g.rows.forEach((r) => sel.ids.add(r.id)));
  main.querySelectorAll(".row").forEach((r) => r.classList.add("sel"));
  drawSelbar();
}
function exitSelect() {
  if (!sel.on) return;
  sel.on = false;
  document.body.classList.remove("selecting");
  sel.ids.clear();
  $("#selbar").hidden = true;
  $("#fab").hidden = false;
  main.querySelectorAll(".row.sel").forEach((r) => r.classList.remove("sel"));
}
function toggleSelect(id, row) {
  sel.ids.has(id) ? sel.ids.delete(id) : sel.ids.add(id);
  row.classList.toggle("sel", sel.ids.has(id));
  drawSelbar();
}
function drawSelbar() {
  const b = $("#selbar");
  $("#fab").hidden = true;
  b.hidden = false;
  const n = sel.ids.size;
  b.innerHTML = `<button data-s="done">Done${n ? ` (${n})` : ""}</button><button data-s="flag">Flag</button><button data-s="defer">Defer</button><button data-s="move">Move</button><button data-s="tags">Tags</button><button data-s="more">More</button><button data-s="cancel">Cancel</button>`;
}
$("#selbar").addEventListener("click", async (e) => {
  const a = e.target.closest("[data-s]")?.dataset.s;
  if (!a) return;
  const ids = [...sel.ids];
  if (a === "cancel") return exitSelect();
  if (!ids.length) return toast("Select some items first");
  const batch = (ops, msg) => mutate("batch", { ops }, { undo: msg }).then(exitSelect);
  const dueBatch = (ms, msg = "Due date set") => batch(ids.map((id) => ({ op: "task.update", args: { id, patch: { due: ms } } }), msg));
  const estBatch = (min, msg = "Estimate set") => batch(ids.map((id) => ({ op: "task.update", args: { id, patch: { est: min } } }), msg));
  if (a === "done") batch(ids.map((id) => ({ op: "task.complete", args: { id } })), `Completed ${ids.length}`);
  if (a === "flag") {
    const allFlagged = ids.every((id) => findRow(id)?.f);
    batch(ids.map((id) => ({ op: "task.update", args: { id, patch: { flagged: !allFlagged } } })), allFlagged ? "Unflagged" : "Flagged");
  }
  if (a === "defer") {
    menuSheet("Defer until", [
      ["Tomorrow", () => startOfDay(Date.now()) + DAY + settings["defer.hour"] * 3600000],
      ["Next week", () => { const d = new Date(startOfDay(Date.now())); d.setDate(d.getDate() + ((8 - d.getDay()) % 7 || 7)); return d.getTime() + settings["defer.hour"] * 3600000; }],
      ["In a month", () => { const d = new Date(startOfDay(Date.now())); d.setMonth(d.getMonth() + 1); return d.getTime(); }],
      ["Remove defer date", () => null],
    ].map(([label, f]) => ({ label, fn: () => batch(ids.map((id) => ({ op: "task.update", args: { id, patch: { defer: f() } } })), "Deferred") })));
  }
  if (a === "move") pickDestination("Move to", null, (dest) => batch([{ op: "task.move", args: { ids, parent: dest } }], "Moved"));
  if (a === "tags") pickTags([], (tags) => batch(ids.map((id) => ({ op: "task.setTags", args: { id, tags } })), "Tags set"), "Set tags");
  if (a === "more") menuSheet(`${ids.length} selected`, [
    { label: "Indent: make subtasks of the item above", fn: () => batch([{ op: "task.indent", args: { ids } }], "Indented") },
    { label: "Outdent: move out of the parent", fn: () => batch([{ op: "task.outdent", args: { ids } }], "Outdented") },
    { label: "Due date…", fn: () => menuSheet("Due date", [
      { label: "Today", fn: () => dueBatch(startOfDay(Date.now()) + settings["due.hour"] * 3600000) },
      { label: "Tomorrow", fn: () => dueBatch(startOfDay(Date.now()) + DAY + settings["due.hour"] * 3600000) },
      { label: "Next week", fn: () => { const d = new Date(startOfDay(Date.now())); d.setDate(d.getDate() + ((8 - d.getDay()) % 7 || 7)); return dueBatch(d.getTime() + settings["due.hour"] * 3600000); } },
      { label: "In a month", fn: () => { const d = new Date(startOfDay(Date.now())); d.setMonth(d.getMonth() + 1); return dueBatch(d.getTime() + settings["due.hour"] * 3600000); } },
      { label: "Other date…", fn: () => promptSheet("Due date", "e.g. fri 2pm, +3d, dec 24", async (txt) => {
        const ms = await rpc("parseDate", { text: txt, defaultTime: [settings["due.hour"], 0] });
        ms == null ? toast("Not a date I understand", null, null, true) : dueBatch(ms);
      }) },
      { label: "Remove due date", fn: () => dueBatch(null, "Due date removed") },
    ]) },
    { label: "Estimate…", fn: () => menuSheet("Estimate", [
      { label: "15 minutes", fn: () => estBatch(15) },
      { label: "30 minutes", fn: () => estBatch(30) },
      { label: "1 hour", fn: () => estBatch(60) },
      { label: "2 hours", fn: () => estBatch(120) },
      { label: "Custom…", fn: () => promptSheet("Estimate", "e.g. 30m, 1h30m, 2d", (v) => {
        const ms = parseOffset(v);
        ms == null ? toast("Try something like 30m, 1h30m or 1d", null, null, true) : estBatch(Math.round(ms / 60000));
      }) },
      { label: "Remove estimate", fn: () => estBatch(null, "Estimate removed") },
    ]) },
    { label: "Copy as TaskPaper", fn: () => copyTaskPaper(ids).then(exitSelect) },
    { label: "Export CSV", fn: () => exportCsv(ids, `${ids.length} items`).then(exitSelect) },
    { label: "Drop", fn: () => batch(ids.map((id) => ({ op: "task.drop", args: { id } })), "Dropped") },
    { label: "Delete", warn: true, fn: () => batch([{ op: "task.delete", args: { ids } }], `Deleted ${ids.length}`) },
    { label: "Select all", fn: selectAll },
  ]);
});

// ------------------------------------------------------------------ screens
function Home() {
  return {
    async draw(tok) {
      setHeader("Focus", `<button class="hbtn" data-act="qo" aria-label="Quick Open">${icon("jump")}</button><button class="hbtn${focusItems.length ? " on" : ""}" data-act="focus" aria-label="Focus">${icon("focus")}</button><button class="hbtn" data-act="settings" aria-label="Settings">${icon("gear")}</button>`);
      $("#sub").innerHTML = "";
      const cached = lsGet("home", null);
      if (cached && !Home.drawn) paint(cached);
      await ready;
      const h = await rpc("home");
      if (tok !== renderToken) return;
      lsSet("home", h);
      Home.drawn = true;
      paint(h);
      function paint(h) {
        const tile = (go, ic, cls, label, cnt, extra = "") =>
          `<button class="tile" data-go="${go}"><div class="ti"><span class="${cls}">${icon(ic)}</span><span class="cnt ${extra}">${cnt || ""}</span></div><div class="lbl">${label}</div></button>`;
        const row = (go, ic, cls, label, cnt = "") => `<button class="navrow" data-go="${go}"><span class="${cls}">${icon(ic)}</span><span class="lbl">${esc(label)}</span><span class="cnt">${cnt || ""}</span>${icon("chev")}</button>`;
        main.innerHTML = `<div class="home">
          <div class="tiles">
            ${tile("list/inbox", "inbox", "c-inbox", "Inbox", h.inbox)}
            ${tile("forecast", "forecast", "c-forecast", "Forecast", (h.overdue || 0) + (h.dueSoon || 0), h.overdue ? "c-forecast" : "")}
            ${tile("list/flagged", "flag", "c-flag", "Flagged", h.flagged)}
            ${tile("list/review", "review", "c-review", "Review", h.review)}
          </div>
          <div class="navlist">
            ${row("plan", "plan", "c-forecast", "Plan My Day")}
            ${row("timeline", "gantt", "c-proj", "Timeline")}
            ${row("projects", "projects", "c-proj", "Projects")}
            ${row("tags", "tags", "c-tags", "Tags")}
            ${row("list/completed", "done", "c-done", "Completed")}
            ${row("search", "search", "c-search", "Search")}
          </div>
          <div class="sect">Perspectives</div>
          <div class="navlist">
            ${(h.perspectives || []).map((p) => row("list/perspective/" + p.id, "persp", "c-persp", (p.icon ? p.icon + " " : "") + p.name)).join("")}
            <button class="navrow" data-go="pedit/new"><span class="c-persp">${icon("plus")}</span><span class="lbl" style="color:var(--blue)">New Perspective</span></button>
          </div>
        </div>`;
      }
    },
    onClick(t) { if (t.dataset.go) go(...t.dataset.go.split("/")); },
    onHeader(act) {
      if (act === "settings") go("settings");
      if (act === "qo") quickOpen();
      if (act === "focus") focusPicker();
    },
  };
}

const SHOW_LABEL = { available: "Available", remaining: "Remaining", all: "All", first: "First Available" };

// View options (group/sort) for list screens, remembered per list on this device.
const GROUP_LABEL = { none: "None", project: "Project", due: "Due", defer: "Defer", planned: "Planned", flagged: "Flagged", tag: "Tag", added: "Added" };
const SORT_LABEL = { manual: "Default", due: "Due", defer: "Defer", planned: "Planned", name: "Name", flagged: "Flagged", est: "Duration", added: "Added" };
const VIEW_OPTS = new Set(["project", "task", "inbox", "flagged", "tag"]);
const voKey = (view, id) => `view.${view}.${id || ""}`;
const viewOpts = (view, id) => lsGet(voKey(view, id), null) || lsGet(`view.${view}`, null) || {};
const clearViewOpts = (view, id) => { localStorage.removeItem(voKey(view, id)); localStorage.removeItem(`view.${view}`); };

function viewSheet(view, id, applied) {
  const groups = Object.keys(GROUP_LABEL).filter((g) => !(g === "project" && (view === "project" || view === "task")));
  const body = () => {
    const cur = { ...applied(), ...viewOpts(view, id) };
    const chips = (kind, keys, labels) => `<div class="chips">${keys.map((k) => `<button class="chip${cur[kind] === k ? " on" : ""}" data-${kind}="${k}">${labels[k]}</button>`).join("")}</div>`;
    return `<div class="lab">Group by</div>${chips("group", groups, GROUP_LABEL)}
      <div class="lab" style="margin-top:16px">Sort by</div>${chips("sort", Object.keys(SORT_LABEL), SORT_LABEL)}
      <div class="actions">${view === "project" ? '<button class="btn" data-def>Use for all projects</button>' : ""}<button class="btn" data-reset>Reset</button></div>`;
  };
  const box = openSheet(sheetHead("View") + `<div class="sh-b vo-sheet">${body()}</div>`).querySelector(".vo-sheet");
  box.onclick = (e) => {
    const b = e.target.closest("[data-group],[data-sort],[data-reset],[data-def]");
    if (!b) return;
    const vo = { ...viewOpts(view, id) };
    if (b.dataset.group) vo.group = b.dataset.group;
    if (b.dataset.sort) vo.sort = b.dataset.sort;
    if ("reset" in b.dataset) clearViewOpts(view, id);
    else if ("def" in b.dataset) { lsSet(`view.${view}`, { ...applied(), ...vo }); localStorage.removeItem(voKey(view, id)); toast("Default for all projects"); }
    else lsSet(voKey(view, id), vo);
    box.innerHTML = body();
    refresh();
  };
}

function List(view, id) {
  const showKey = "show." + view;
  const defaults = { inbox: "remaining", flagged: "available", project: "remaining", task: "remaining", tag: "available" };
  const canShow = view in defaults;
  let show = lsGet(showKey, defaults[view] || "remaining");
  let base = 0;
  let applied = {};
  let viewTz = null;
  const ctx = () => {
    if (view === "project" || view === "task") return { parent: id, tz: viewTz };
    if (view === "tag" && id !== "untagged") return { tags: [id] };
    if (view === "flagged") return { flagged: true };
    return {};
  };
  return {
    ctx,
    async draw(tok) {
      const vo = VIEW_OPTS.has(view) ? viewOpts(view, id) : {};
      const cacheKey = "list:" + view + ":" + (id || "") + ":" + (vo.group || "") + (vo.sort || "");
      const opts = { hideProject: view === "project" || view === "task", indent: view === "project" || view === "task", showInbox: view !== "inbox" };
      const head = (title) => {
        const acts = [];
        if (VIEW_OPTS.has(view)) acts.push(`<button class="hbtn" data-act="view" aria-label="Group and sort">${icon("sliders")}</button>`);
        acts.push(`<button class="hbtn" data-act="more" aria-label="More">${icon("more")}</button>`);
        setHeader(title, acts.join(""));
        $("#sub").innerHTML = canShow
          ? `<div class="seg">${["available", "remaining", "all"].map((s) => `<button data-show="${s}" class="${s === show ? "on" : ""}">${SHOW_LABEL[s]}</button>`).join("")}</div>`
          : "";
      };
      const cached = lsGet(cacheKey, null);
      if (cached && !main.childElementCount) { head(cached.title); main.innerHTML = groupsHTML(cached.groups, opts); }
      await ready;
      let data;
      try {
        data = await rpc("list", { view, id, show, group: vo.group, sort: vo.sort });
      } catch (err) {
        if (tok === renderToken) main.innerHTML = `<div class="empty"><b>Not found</b>${esc(err.message)}</div>`;
        return;
      }
      if (tok !== renderToken) return;
      lastData = data;
      if (view === "task") {
        const first = data.groups[0]?.rows[0];
        base = first ? first.dp || 0 : 0;
      }
      opts.base = view === "task" ? base : view === "project" ? 1 : 0;
      if (data.flat) { opts.indent = false; opts.base = 0; }
      head(data.title);
      applied = { group: data.group, sort: data.sort };
      viewTz = data.tz || null;
      // When the defaults were changed, say what's applied, with a one-tap reset.
      if (vo.group || vo.sort) {
        const parts = [];
        if (data.group && data.group !== "none") parts.push(`Grouped by ${GROUP_LABEL[data.group] || data.group}`);
        if (data.sort && data.sort !== "manual") parts.push(`Sorted by ${SORT_LABEL[data.sort] || data.sort}`);
        if (parts.length) $("#sub").insertAdjacentHTML("beforeend", `<div class="vo">${esc(parts.join(" · "))}<button data-vo-reset>Reset</button></div>`);
      }
      const empties = {
        inbox: ["Inbox zero", "Capture anything with the + button."],
        flagged: ["No flagged items", "Swipe left on any action to flag it."],
        review: ["All caught up", "No projects need review today."],
        completed: ["Nothing completed recently", ""],
        project: ["No actions", "Add one with the + button."],
      };
      const [et, ex] = empties[view] || ["Nothing here", ""];
      let html = groupsHTML(data.groups, { ...opts, emptyTitle: et, emptyText: ex });
      if (view === "review" && data.groups[0]?.rows.length) {
        const now = Date.now();
        html = data.groups[0].rows.map((r) => rowHTML(r, now, { extra: `<button class="chip" data-act="reviewed" data-id="${esc(r.id)}">Reviewed</button>` })).join("");
      }
      if (view === "review") {
        const ins = await rpc("review.insights").catch(() => null);
        if (tok !== renderToken) return;
        if (ins) html = insightsHTML(ins) + html;
      }
      morph(html);
      if (view === "review" || view === "folder") oddsBadges(tok);
      main.classList.toggle("reorder", canReorder());
      lsSet(cacheKey, data.groups.reduce((n, g) => n + g.rows.length, 0) < 400 ? data : null);
    },
    onSub(e) {
      if (e.target.closest("[data-vo-reset]")) { clearViewOpts(view, id); refresh(); }
    },
    onClick(t, e) {
      if (t.dataset.act === "open") return openInspector(t.dataset.open);
      if (t.dataset.act === "goproj") return go("list", "project", t.dataset.pid);
      if (t.dataset.act === "goinbox") return go("list", "inbox");
      if (t.dataset.act === "ins-toggle") { lsSet("insOpen", !lsGet("insOpen", true)); return refresh(); }
      if (t.dataset.act === "reviewed") {
        e.stopPropagation();
        mutate("project.reviewed", { id: t.dataset.id }, { undo: "Marked reviewed" });
      }
    },
    onRow(rid, row) {
      if (view === "review" && row.dataset.ip) { go("list", "project", rid); return false; }
      if (view !== "project" && view !== "task" && row.dataset.ip) { go("list", "project", rid); return false; }
    },
    async onHeader(act) {
      if (act === "view") return viewSheet(view, id, () => applied);
      if (act !== "more") return;
      const items = [];
      const tops = () => (lastData?.groups || []).flatMap((g) => g.rows).filter((r) => !r.pa || !lastData.groups.some((g) => g.rows.some((x) => x.id === r.pa))).map((r) => r.id);
      if (view === "project" || view === "task") items.push({ label: view === "project" ? "Project info…" : "Group info…", fn: () => openInspector(id) });
      const parents = (lastData?.groups || []).flatMap((g) => g.rows).filter((r) => r.ch && !r.ip).map((r) => r.id);
      if ((view === "project" || view === "task") && parents.length && !lastData?.flat) {
        items.push({ label: "Collapse all", fn: () => { parents.forEach((p) => collapsed.add(p)); lsSet("collapsed", [...collapsed]); refresh(); } });
        items.push({ label: "Expand all", fn: () => { parents.forEach((p) => collapsed.delete(p)); lsSet("collapsed", [...collapsed]); refresh(); } });
      }
      if (view === "project") items.push({ label: "Timeline & forecast", fn: () => go("timeline", id) });
      if (view === "project") items.push({ label: "Update from calendar file…", fn: () => pickIcs((text, name) => itinerarySheet(text, name, { project: id })) });
      if (view === "project") items.push({ label: "Mark reviewed", fn: () => mutate("project.reviewed", { id }, { undo: "Marked reviewed" }) });
      if (view === "inbox") items.push({ label: "Clean up", fn: () => mutate("cleanup", {}).then((r) => toast(r.moved ? `Moved ${r.moved} items out of Inbox` : "Inbox is clean")) });
      if (view === "project" || view === "task") {
        items.push({ label: "Copy as TaskPaper", fn: () => copyTaskPaper([id]) });
        items.push({ label: "Export CSV", fn: () => exportCsv([id], lastData?.title) });
        items.push({ label: "Copy link", fn: () => copyLink(id) });
        items.push({ label: "Paste TaskPaper…", fn: () => pasteTaskPaper({ parent: id }, `Paste into ${lastData?.title || "project"}`) });
      } else if (["inbox", "flagged", "tag", "perspective", "search", "completed"].includes(view)) {
        items.push({ label: "Copy as TaskPaper", fn: () => copyTaskPaper(tops()) });
        items.push({ label: "Export CSV", fn: () => exportCsv(tops(), lastData?.title, view === "completed") });
      }
      if (view === "inbox") items.push({ label: "Paste TaskPaper…", fn: () => pasteTaskPaper({}) });
      if (view === "project") {
        const isTpl = (await rpc("templates").catch(() => ({ templates: [] }))).templates.some((x) => x.id === id);
        items.push(isTpl ? { label: "Use this template…", fn: () => useTemplate(id) } : { label: "Save as template", fn: () => saveAsTemplate(id) });
      }
      if (view === "perspective") items.push({ label: "Edit perspective…", fn: () => go("pedit", id) });
      if (view === "project" && !focusItems.some((x) => x.id === id)) items.push({ label: "Focus on this project", fn: () => setFocus([id]) });
      items.push({ label: focusItems.length ? "Change focus…" : "Focus…", fn: focusPicker });
      if (focusItems.length) items.push({ label: "Unfocus", fn: () => setFocus([]) });
      items.push({ label: "Select…", fn: () => enterSelect() });
      items.push({ label: "Undo", fn: () => rpc("undo").then((r) => { refresh(); if (!r.done) toast("Nothing to undo"); }) });
      items.push({ label: "Redo", fn: () => rpc("redo").then((r) => { refresh(); if (!r.done) toast("Nothing to redo"); }) });
      menuSheet(null, items);
    },
  };
}

$("#sub").addEventListener("click", (e) => {
  const b = e.target.closest("[data-show]");
  if (b) {
    const [kind, view] = nav.route;
    lsSet("show." + view, b.dataset.show);
    render();
    return;
  }
  current?.onSub?.(e);
});

function Projects() {
  const closed = new Set(lsGet("closedFolders", []));
  let showDone = false;
  return {
    ctx: () => ({ newProject: true }),
    async draw(tok) {
      setHeader("Projects", `<button class="hbtn" data-act="more" aria-label="More">${icon("more")}</button>`);
      $("#sub").innerHTML = "";
      await ready;
      const d = await rpc("projects", { all: showDone });
      if (tok !== renderToken) return;
      // Quick Open asked to show a folder: open it and its parents, then scroll to it.
      const reveal = sessionStorage.getItem("reveal");
      sessionStorage.removeItem("reveal");
      for (let f = reveal; f; f = d.folders.find((x) => x.id === f)?.parent) closed.delete(f);
      if (reveal) lsSet("closedFolders", [...closed]);
      const kids = new Map();
      const add = (k, v) => (kids.get(k) || kids.set(k, []).get(k)).push(v);
      d.folders.forEach((f) => add(f.parent || "", { t: "f", ...f }));
      d.projects.forEach((p) => add(p.folder || "", { t: "p", ...p }));
      const now = Date.now();
      const count = (fid) => (kids.get(fid) || []).reduce((n, x) => n + (x.t === "p" ? x.av : count(x.id)), 0);
      const out = [];
      const walk = (fid, depth) => {
        for (const x of kids.get(fid) || []) {
          if (x.t === "f") {
            if (x.dropped && !showDone) continue;
            const c = closed.has(x.id);
            out.push(`<button class="folder${c ? " closed" : ""}" data-act="folder" data-id="${esc(x.id)}" style="--dp:${depth}">${icon("down", "tw")}${icon("folder")}<span>${esc(x.name)}</span><span class="cnt">${count(x.id) || ""}</span></button>`);
            if (!c) walk(x.id, depth + 1);
          } else {
            const r = { id: x.id, n: x.name, s: x.done ? (x.ps === "dropped" ? "z" : "x") : x.ps === "inactive" ? "b" : x.df && x.df > now ? "d" : "a", ip: 1, ps: x.ps, f: x.f, du: x.du, dp: depth };
            const badges = (x.od ? `<span class="badge red">${x.od}</span>` : "") + (x.av ? `<span class="badge">${x.av}</span>` : "");
            const html = rowHTML(r, now, { indent: true, side: badges, sub: x.sl ? "single actions" : x.sq ? "sequential" : "" });
            out.push(html);
          }
        }
      };
      walk("", 0);
      morph(out.length ? out.join("") : `<div class="empty"><b>No projects yet</b>Tap + to create your first project.</div>`);
      oddsBadges(tok);
      const rv = reveal && main.querySelector(`.folder[data-id="${CSS.escape(reveal)}"]`);
      if (rv) { rv.scrollIntoView({ block: "center" }); rv.classList.add("flash"); }
    },
    onClick(t) {
      if (t.dataset.act === "folder") {
        const id = t.dataset.id;
        closed.has(id) ? closed.delete(id) : closed.add(id);
        lsSet("closedFolders", [...closed]);
        refresh();
      }
    },
    onRow(id) { go("list", "project", id); return false; },
    onHeader(act) {
      if (act !== "more") return;
      menuSheet(null, [
        { label: "New project", fn: () => quickEntry({ newProject: true }) },
        { label: "New from template…", fn: () => templatePicker() },
        { label: "Paste TaskPaper…", fn: () => pasteTaskPaper({}) },
        { label: "New folder", fn: () => promptSheet("New folder", "Folder name", (name) => mutate("folder.create", { name })) },
        { label: "Manage folders…", fn: () => manageFolders() },
        { label: focusItems.length ? "Change focus…" : "Focus…", fn: focusPicker },
        ...(focusItems.length ? [{ label: "Unfocus", fn: () => setFocus([]) }] : []),
        { label: showDone ? "Hide completed & dropped" : "Show completed & dropped", fn: () => { showDone = !showDone; refresh(); } },
      ]);
    },
  };
}

function Tags() {
  return {
    async draw(tok) {
      setHeader("Tags", `<button class="hbtn" data-act="new" aria-label="New tag">${icon("plus")}</button>`);
      $("#sub").innerHTML = "";
      await ready;
      const d = await rpc("tags");
      if (tok !== renderToken) return;
      const kids = new Map();
      d.tags.forEach((t) => (kids.get(t.parent || "") || kids.set(t.parent || "", []).get(t.parent || "")).push(t));
      const out = [];
      const walk = (pid, depth) => {
        for (const t of kids.get(pid) || []) {
          const st = t.status !== "active" ? `<span class="badge">${t.status === "onhold" ? "on hold" : "dropped"}</span>` : "";
          out.push(`<button class="navrow" data-go="list/tag/${esc(t.id)}" data-tag="${esc(t.id)}" style="padding-left:${14 + depth * 22}px"><span class="c-tags">${icon("tags")}</span><span class="lbl">${esc(t.name)}</span>${st}<span class="cnt">${t.av || ""}</span>${icon("chev")}</button>`);
          walk(t.id, depth + 1);
        }
      };
      walk("", 0);
      out.push(`<button class="navrow" data-go="list/tag/untagged"><span style="color:var(--dim)">${icon("tags")}</span><span class="lbl">Untagged</span><span class="cnt">${d.untagged || ""}</span>${icon("chev")}</button>`);
      main.innerHTML = `<div class="home"><div class="navlist">${out.join("")}</div><p style="color:var(--dim);font-size:13px;margin:0 4px">Long-press a tag to edit, nest, put on hold, or delete it.</p></div>`;
      // long-press tags for editing
      main.querySelectorAll("[data-tag]").forEach((el) => {
        let t;
        el.addEventListener("pointerdown", () => (t = setTimeout(() => { el.dataset.lp = "1"; editTag(d.tags.find((x) => x.id === el.dataset.tag), d.tags); }, 500)), { passive: true });
        ["pointerup", "pointercancel", "pointermove"].forEach((ev) => el.addEventListener(ev, () => clearTimeout(t), { passive: true }));
      });
    },
    onClick(t) {
      if (t.dataset.lp) { delete t.dataset.lp; return; }
      if (t.dataset.go) go(...t.dataset.go.split("/"));
    },
    onHeader(act) { if (act === "new") promptSheet("New tag", "Tag name", (name) => mutate("tag.create", { name })); },
  };
}

function editTag(tag, all) {
  const status = (s) => mutate("tag.update", { id: tag.id, patch: { status: s } });
  menuSheet(tag.name, [
    { label: "Rename…", fn: () => promptSheet("Rename tag", "Name", (name) => mutate("tag.update", { id: tag.id, patch: { name } }), tag.name) },
    { label: "Nest inside…", fn: () => menuSheet("Parent tag", [{ label: "— Top level —", fn: () => mutate("tag.update", { id: tag.id, patch: { parent: null } }) }, ...all.filter((t) => t.id !== tag.id).map((t) => ({ label: t.name, fn: () => mutate("tag.update", { id: tag.id, patch: { parent: t.id } }) }))]) },
    { label: "Active", on: tag.status === "active", fn: () => status("active") },
    { label: "On hold", on: tag.status === "onhold", fn: () => status("onhold") },
    { label: "Dropped", on: tag.status === "dropped", fn: () => status("dropped") },
    { label: "Delete tag", warn: true, fn: () => mutate("tag.delete", { id: tag.id }, { undo: "Tag deleted" }) },
  ]);
}

async function manageFolders() {
  const d = await rpc("projects", { all: true, unfocused: true });
  menuSheet("Folders", d.folders.map((f) => ({
    label: f.name + (f.dropped ? " (dropped)" : ""),
    fn: () => menuSheet(f.name, [
      { label: "Rename…", fn: () => promptSheet("Rename folder", "Name", (name) => mutate("folder.update", { id: f.id, patch: { name } }), f.name) },
      { label: "Move inside…", fn: () => menuSheet("Parent folder", [{ label: "— Top level —", fn: () => mutate("folder.update", { id: f.id, patch: { parent: null } }) }, ...d.folders.filter((x) => x.id !== f.id).map((x) => ({ label: x.name, fn: () => mutate("folder.update", { id: f.id, patch: { parent: x.id } }) }))]) },
      { label: f.dropped ? "Reactivate" : "Drop folder", fn: () => mutate("folder.update", { id: f.id, patch: { dropped: f.dropped ? null : Date.now() } }) },
      { label: "Delete folder (keeps projects)", warn: true, fn: () => mutate("folder.delete", { id: f.id }, { undo: "Folder deleted" }) },
    ]),
  })));
}

function eventsHTML(evs, day) {
  if (!evs.length) return "";
  const end = day + DAY;
  return `<div class="gh">Calendar <span class="n">${evs.length}</span></div>` + evs.map((e, i) => {
    const tm = e.ad ? "<b>all-day</b>"
      : `<b>${e.s < day ? "…" : esc(fmtTime(new Date(e.s)))}</b>${e.e > e.s ? `<span>${e.e >= end ? "…" : esc(fmtTime(new Date(e.e)))}</span>` : ""}`;
    const meta = [e.loc, e.cal].filter(Boolean).map(esc).join(" · ");
    return `<button class="ev" data-act="ev" data-i="${i}" style="--c:var(--${esc(e.c)})"><div class="tm">${tm}</div>` +
      `<div class="bd"><div class="nm">${esc(e.t)}</div><div class="mt">${meta}</div></div></button>`;
  }).join("");
}

function fmtEventWhen(e) {
  const s = new Date(e.s), en = new Date(e.e);
  const day = (d) => dtf(F_WMD).format(d);
  if (e.ad) {
    const last = new Date(e.e - 1);
    return startOfDay(e.e - 1) > startOfDay(e.s) ? `${day(s)} – ${day(last)} · all-day` : `${day(s)} · all-day`;
  }
  if (e.e <= e.s) return `${day(s)} · ${fmtTime(s)}`;
  return startOfDay(e.s) === startOfDay(e.e - 1) ? `${day(s)} · ${fmtTime(s)} – ${fmtTime(en)}` : `${day(s)} ${fmtTime(s)} – ${day(en)} ${fmtTime(en)}`;
}

function openEvent(e) {
  openSheet(sheetHead(e.t) + `<div class="evd" style="--c:var(--${esc(e.c)})">
      <div class="when">${esc(fmtEventWhen(e))}</div>
      ${e.loc ? `<div class="loc">${icon("pin")}${esc(e.loc)}</div>` : ""}
      <div class="cal"><span class="dot"></span>${esc(e.cal)}</div>
      ${e.no ? `<div class="note-box">${esc(e.no)}</div>` : ""}
      <div class="actions"><button class="btn pri" data-mk>Create action</button></div></div>`);
  $("#sheet [data-mk]").onclick = async () => {
    closeSheet();
    // Due at the event's start (or the default due time for all-day events).
    const due = e.ad ? startOfDay(e.s) + settings["due.hour"] * 3600000 : e.s;
    await mutate("task.create", { name: e.t, note: [e.loc, e.no].filter(Boolean).join("\n\n"), due }, { undo: "Action created" });
  };
}

function Forecast() {
  let day = lsGet("forecastDay", null);
  let events = [];
  if (day != null && day < startOfDay(Date.now())) day = null;
  return {
    async draw(tok) {
      await ready;
      const d = await rpc("list", { view: "forecast", day });
      if (tok !== renderToken) return;
      lastData = d;
      setHeader("Forecast", `<button class="hbtn" data-act="more" aria-label="More">${icon("more")}</button>`);
      const selDay = d.day;
      const today = startOfDay(Date.now());
      $("#sub").innerHTML = `<div class="strip">` +
        `<button class="day${d.strip.overdue ? " od" : ""}" data-day="${today}"><div class="w">Past</div><div class="d">${d.strip.overdue || "–"}</div><div class="c">due</div></button>` +
        d.strip.days.map((x) => `<button class="day${x.day === selDay ? " on" : ""}" data-day="${x.day}"><div class="w">${esc(x.dow)}</div><div class="d">${x.dom}</div><div class="c ${x.due ? "due" : ""}">${x.due || x.planned ? (x.due || "") + (x.planned ? (x.due ? "+" : "") + x.planned : "") : ""}</div><div class="e">${"•".repeat(Math.min(x.ev || 0, 3))}</div></button>`).join("") +
        `</div>`;
      events = d.events || [];
      const hasTasks = d.groups.some((g) => g.rows.length);
      morph(eventsHTML(events, selDay) + (hasTasks || !events.length
        ? groupsHTML(d.groups, { emptyTitle: "Nothing scheduled", emptyText: "Items due, planned, or becoming available on this day show here. Import calendars in Settings to see events.", showInbox: true })
        : ""));
      const on = $("#sub .day.on");
      if (on && !Forecast.scrolled) { on.scrollIntoView({ inline: "center", block: "nearest" }); Forecast.scrolled = true; }
    },
    onSub(e) {
      const b = e.target.closest("[data-day]");
      if (!b) return;
      day = +b.dataset.day;
      lsSet("forecastDay", day);
      refresh();
    },
    onClick(t) { if (t.dataset.act === "ev") openEvent(events[+t.dataset.i]); },
    ctx: () => ({ due: (day ?? startOfDay(Date.now())) + settings["due.hour"] * 3600000 }),
    onHeader() {
      menuSheet(null, [
        { label: "Select…", fn: () => enterSelect() },
        { label: "Today", fn: () => { day = null; lsSet("forecastDay", null); refresh(); } },
        { label: lastData?.forecastTag ? `Forecast tag: ${lastData.forecastTag.name}…` : "Forecast tag…", fn: pickForecastTag },
      ]);
    },
  };
}

// ------------------------------------------------------------------ day planner
// Today's (or tomorrow's) actions laid out around calendar events, inside work hours (see
// core plan.rs). Drag a block to plan it at that time (15-minute steps); tap to open it.
const PX_PER_MIN = 1.6;
function fmtClock(ms) { return dtf(F_TIME).format(ms); }
function fmtMins(m) { return m >= 60 ? `${Math.floor(m / 60)}h${m % 60 ? " " + (m % 60) + "m" : ""}` : `${m}m`; }
function Plan() {
  let tomorrow = lsGet("planTomorrow", false);
  let data = null;
  return {
    async draw(tok) {
      await ready;
      const day = startOfDay(Date.now()) + (tomorrow ? DAY + 3600000 * 3 : 0);
      const d = await rpc("plan.day", { day: startOfDay(day), start: settings["plan.start"] * 60, end: settings["plan.end"] * 60 });
      if (tok !== renderToken) return;
      data = d;
      lastData = { title: "Plan", groups: [] };
      setHeader("Plan My Day", `<button class="hbtn" data-act="more" aria-label="More">${icon("more")}</button>`);
      const t = d.totals;
      $("#sub").innerHTML = `<div class="plan-sub"><div class="seg"><button data-pday="0" class="${tomorrow ? "" : "on"}">Today</button><button data-pday="1" class="${tomorrow ? "on" : ""}">Tomorrow</button></div>
        <div class="plan-tot ${t.over ? "over" : ""}">${fmtMins(t.work)} of work · ${fmtMins(Math.max(0, t.free))} free${t.meetings ? ` · ${fmtMins(t.meetings)} in meetings` : ""}${t.over ? " · overbooked" : ""}</div></div>`;
      const top = d.start, mins = (d.end - d.start) / 60000;
      const y = (ms) => Math.round(((ms - top) / 60000) * PX_PER_MIN);
      const hours = [];
      for (let m = 0; m <= mins; m += 60) hours.push(`<div class="pl-h" style="top:${Math.round(m * PX_PER_MIN)}px"><span>${esc(fmtClock(top + m * 60000))}</span></div>`);
      const allDay = d.events.filter((e) => e.ad);
      const timed = d.events.filter((e) => !e.ad && e.e > d.start && e.s < d.end);
      const evs = timed.map((e) => {
        const s = Math.max(e.s, d.start), en = Math.min(e.e, d.end);
        return `<button class="pl-ev" data-act="ev" data-i="${d.events.indexOf(e)}" style="top:${y(s)}px;height:${Math.max(18, y(en) - y(s) - 2)}px;--c:var(--${esc(e.c)})"><b>${esc(e.t)}</b><small>${esc(fmtClock(e.s))}–${esc(fmtClock(e.e))}</small></button>`;
      }).join("");
      const blocks = d.blocks.filter((b) => b.e > d.start && b.s < d.end).map((b) => {
        const r = b.item;
        const s = Math.max(b.s, d.start), en = Math.min(b.e, d.end);
        const h = Math.max(22, y(en) - y(s) - 2);
        return `<div class="pl-b${b.fixed ? " fixed" : ""}${b.late ? " late" : ""}${r.f ? " flag" : ""}${h < 40 ? " short" : ""}" data-pid="${esc(r.id)}" data-s="${b.s}" data-e="${b.e}" style="top:${y(s)}px;height:${h}px">
          <button class="pl-chk" data-act="pdone" aria-label="Complete"></button><div class="pl-t"><b>${esc(r.n)}</b><small>${esc(fmtClock(b.s))} · ${fmtMins((b.e - b.s) / 60000)}${r.p ? " · " + esc(r.p) : ""}${b.late ? " · after due" : ""}${b.fixed ? " · planned" : ""}</small></div></div>`;
      }).join("");
      const nowLine = d.today && d.now > d.start && d.now < d.end ? `<div class="pl-now" style="top:${y(d.now)}px"></div>` : "";
      const un = d.unscheduled.length ? `<div class="sect" style="margin:18px 14px 6px">Doesn't fit (${d.unscheduled.length})</div>` + groupsHTML([{ key: "un", title: "", rows: d.unscheduled }]) : "";
      const empty = !d.blocks.length && !d.unscheduled.length;
      main.innerHTML = (allDay.length ? `<div class="pl-allday">${allDay.map((e) => `<button class="chip" data-act="ev" data-i="${d.events.indexOf(e)}" style="--c:var(--${esc(e.c)})">${esc(e.t)}</button>`).join("")}</div>` : "") +
        (empty ? `<div class="empty"><b>Nothing to plan</b>Items due, flagged, or planned for this day show here, fitted around your calendar.</div>` : "") +
        `<div class="pl" style="height:${Math.round(mins * PX_PER_MIN) + 24}px">${hours.join("")}${evs}${blocks}${nowLine}</div>` + un;
      main.querySelectorAll(".pl-b").forEach((el) => wirePlanBlock(el, d, y));
      if (!Plan.scrolled && d.today) { const n = $(".pl-now"); if (n) $("#main").scrollTop = Math.max(0, n.offsetTop - 120); Plan.scrolled = true; }
    },
    onSub(e) {
      const b = e.target.closest("[data-pday]");
      if (!b) return;
      tomorrow = b.dataset.pday === "1";
      lsSet("planTomorrow", tomorrow);
      refresh();
    },
    onClick(t) {
      if (t.dataset.act === "ev") openEvent(data.events[+t.dataset.i]);
      if (t.dataset.act === "pdone") {
        const id = t.closest(".pl-b").dataset.pid;
        t.closest(".pl-b").classList.add("done");
        setTimeout(() => mutate("task.complete", { id }, { undo: "Completed" }), 350);
      }
    },
    ctx: () => ({ due: startOfDay(Date.now()) + (tomorrow ? DAY : 0) + settings["due.hour"] * 3600000 }),
    onHeader() {
      menuSheet(null, [
        { label: `Work hours: ${settings["plan.start"]}:00–${settings["plan.end"]}:00…`, fn: () => setTimeout(workHoursSheet, 260) },
        { label: "Unplan everything on this day", fn: async () => {
          const ids = data.blocks.filter((b) => b.fixed && b.item.pl).map((b) => b.item.id);
          for (const id of ids) await rpc("task.update", { id, patch: { planned: null } });
          refresh(); scheduleSync();
          toast(ids.length ? `Cleared ${ids.length} planned time${ids.length === 1 ? "" : "s"}` : "Nothing was planned at a time");
        } },
      ]);
    },
  };
}
function workHoursSheet() {
  const sh = openSheet(`${sheetHead("Work hours")}<div class="sh-b"><div class="grid2">
    <div class="fld"><label>Start (hour)</label><input id="wh-s" inputmode="numeric" value="${settings["plan.start"]}"></div>
    <div class="fld"><label>End (hour)</label><input id="wh-e" inputmode="numeric" value="${settings["plan.end"]}"></div></div>
    <div class="fld"><label>Work days</label><div class="chips" id="wh-d">${["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"].map((d, i) => `<button class="chip${String(settings["plan.days"]).includes(i + 1) ? " on" : ""}" data-wd="${i + 1}">${d}</button>`).join("")}</div></div>
    <div class="hint">Plan My Day fills free time between these hours; Timeline forecasts also use the work days. Stored on this device.</div>
    <div class="actions"><button class="btn pri" id="wh-ok">Save</button></div></div>`);
  sh.querySelector("#wh-d").onclick = (e) => e.target.closest("[data-wd]")?.classList.toggle("on");
  sh.querySelector("#wh-ok").onclick = async () => {
    const days = [...sh.querySelectorAll("#wh-d .on")].map((b) => b.dataset.wd).join("") || "12345";
    settings["plan.days"] = days;
    await rpc("settings.set", { k: "plan.days", v: days });
    const s = Math.max(0, Math.min(23, parseInt(sh.querySelector("#wh-s").value, 10) || 0));
    const e = Math.max(s + 1, Math.min(24, parseInt(sh.querySelector("#wh-e").value, 10) || 0));
    settings["plan.start"] = s; settings["plan.end"] = e;
    await rpc("settings.set", { k: "plan.start", v: s });
    await rpc("settings.set", { k: "plan.end", v: e });
    closeSheet(); refresh();
  };
}
// Drag a planner block (vertical, 15-minute steps) to plan it there; a tap opens it.
function wirePlanBlock(el, d, y) {
  const SNAP = 15 * 60000;
  el.addEventListener("pointerdown", (e) => {
    if (e.button || e.target.closest(".pl-chk")) return;
    const y0 = e.clientY, s0 = +el.dataset.s, len = +el.dataset.e - s0;
    let moved = false, start = s0, timer = null;
    // Touch: hold briefly before dragging, so the timeline still scrolls.
    let armed = e.pointerType !== "touch";
    if (!armed) timer = setTimeout(() => { armed = true; el.classList.add("drag"); haptic(); }, 220);
    const move = (ev) => {
      const dy = ev.clientY - y0;
      if (!armed) { if (Math.abs(dy) > 8) cleanup(); return; }
      if (!moved && Math.abs(dy) < 4) return;
      if (!moved) { moved = true; el.setPointerCapture(ev.pointerId); el.classList.add("drag"); }
      ev.preventDefault();
      const raw = s0 + (dy / PX_PER_MIN) * 60000;
      start = Math.max(d.start, Math.min(d.end - Math.min(len, d.end - d.start), Math.round(raw / SNAP) * SNAP));
      el.style.top = y(start) + "px";
      el.querySelector("small").textContent = `${fmtClock(start)} · ${fmtMins(len / 60000)}`;
    };
    const cleanup = () => {
      clearTimeout(timer);
      el.removeEventListener("pointermove", move);
      el.removeEventListener("pointerup", up);
      el.removeEventListener("pointercancel", cleanup);
      el.classList.remove("drag");
    };
    const up = async () => {
      cleanup();
      if (!moved) return openInspector(el.dataset.pid);
      if (start === s0) return;
      await mutate("task.update", { id: el.dataset.pid, patch: { planned: start } }, { undo: `Planned for ${fmtClock(start)}` });
    };
    el.addEventListener("pointermove", move);
    el.addEventListener("pointerup", up);
    el.addEventListener("pointercancel", cleanup);
  });
  el.addEventListener("touchmove", (e) => { if (el.classList.contains("drag")) e.preventDefault(); }, { passive: false });
}

// ------------------------------------------------------------------ review insights
// What the data says about the system (core insights.rs), at the top of Review.
const daysAgo = (ms) => Math.max(0, Math.floor((Date.now() - ms) / DAY));
function insightsHTML(d) {
  const open = lsGet("insOpen", true);
  const sec = (title, items, note = "") => items.length ? `<div class="ins-s"><div class="ins-t">${title}</div>${items.join("")}${note}</div>` : "";
  const proj = (x, side) => `<button class="ins-i" data-act="goproj" data-pid="${esc(x.id)}"><span>${esc(x.name)}</span><small>${side}</small></button>`;
  const act = (x, side) => `<button class="ins-i" data-act="open" data-open="${esc(x.id)}"><span>${esc(x.name)}${x.project ? `<em>${esc(x.project)}</em>` : ""}</span><small>${side}</small></button>`;
  const w = d.weeks.map((x) => x.count), mx = Math.max(1, ...w);
  const avg = w.slice(0, 7).reduce((a, b) => a + b, 0) / 7;
  const bars = `<svg class="ins-bars" viewBox="0 0 160 36" style="width:160px;height:36px">${w.map((c, i) => `<rect x="${i * 20 + 2}" y="${34 - (c / mx) * 32}" width="16" height="${Math.max(1, (c / mx) * 32)}" rx="2" class="${i === 7 ? "now" : ""}"><title>${esc(fmtDay(d.weeks[i].start))}: ${c}</title></rect>`).join("")}</svg>`;
  const counts = [d.stalled.length && `${d.stalled.length} stalled`, d.stuck.length && `${d.stuck.length} with nothing next`, d.pushed.length && `${d.pushed.length} keep slipping`, d.staleCount && `${d.staleCount} untouched`].filter(Boolean);
  const historyYoung = d.historySince && Date.now() - d.historySince < 30 * DAY;
  const body = `
    <div class="ins-s ins-week">${bars}<div><b>${w[7]}</b> completed this week<br><small>${avg ? `${avg.toFixed(1)} a week over the 7 weeks before` : "none in the 7 weeks before"}${d.estimates.timed >= 5 ? ` · timed work takes ${d.estimates.factor.toFixed(2)}× its estimate` : ""}</small></div></div>
    ${sec(`Stalled: nothing done or changed in ${d.stalledDays}+ days`, d.stalled.map((x) => proj(x, `${daysAgo(x.last)} days · ${x.remaining} left`)))}
    ${sec("Nothing to do next", d.stuck.map((x) => proj(x, !x.remaining ? "no actions left: complete or drop?" : x.next_defer ? `deferred until ${esc(fmtDay(x.next_defer))}` : "everything is blocked")))}
    ${sec("Keeps getting pushed back", d.pushed.map((x) => act(x, `moved later ${x.times}×`)), `<div class="ins-n">Defer it on purpose, make it smaller, or drop it?</div>`)}
    ${sec(`Untouched for ${d.staleDays}+ days${d.staleCount > d.stale.length ? ` (${d.staleCount})` : ""}`, d.stale.map((x) => act(x, `${daysAgo(x.modified)} days`)))}
    ${d.inbox.count ? sec("Inbox", [`<button class="ins-i" data-act="goinbox"><span>${d.inbox.count} item${d.inbox.count === 1 ? "" : "s"} to process</span><small>oldest ${daysAgo(d.inbox.oldest)} day${daysAgo(d.inbox.oldest) === 1 ? "" : "s"}</small></button>`]) : ""}
    ${historyYoung && !d.pushed.length ? `<div class="ins-n">Items that keep getting pushed back show up as history builds (kept since ${esc(fmtDay(d.historySince))}).</div>` : ""}`;
  return `<div class="ins${open ? " open" : ""}"><button class="ins-h" data-act="ins-toggle"><b>Insights</b><small>${esc(counts.join(" · ") || "All good")}</small>${icon("chev")}</button>${open ? body : ""}</div>`;
}

// ------------------------------------------------------------------ timeline (Gantt + forecasts)
// A view of OmniFocus's own structure (see core sim.rs): sequential steps follow each other,
// you're one person, work fits around work hours and calendar events. Bars are the likely
// schedule; forecasts come from a Monte Carlo over estimate ranges and timed history.
const fmtDay = (ms) => dtf(F_MD).format(ms);
const fmtDayW = (ms) => dtf(F_WMD).format(ms);
const pct = (p) => `${Math.round(p * 100)}%`;
const oddsClass = (p) => (p >= 0.85 ? "good" : p >= 0.5 ? "mid" : "bad");
function fmtCompact(m) { return m >= 60 && m % 60 ? `${Math.floor(m / 60)}h${m % 60}m` : m >= 60 ? `${m / 60}h` : `${m}m`; }
function histSVG(h, w = 160, ht = 34, marks = []) {
  if (!h || !h.counts) return "";
  const mx = Math.max(...h.counts), bw = w / h.counts.length;
  const bars = h.counts.map((c, i) => `<rect x="${(i * bw + 1).toFixed(1)}" y="${(ht - (c / mx) * (ht - 2)).toFixed(1)}" width="${(bw - 2).toFixed(1)}" height="${((c / mx) * (ht - 2)).toFixed(1)}" rx="1"/>`).join("");
  const span = h.width * h.counts.length;
  const ms = marks.filter((m) => m.at != null).map((m) => { const x = Math.max(0, Math.min(w, ((m.at - h.from) / span) * w)); return `<line class="${m.cls}" x1="${x}" x2="${x}" y1="0" y2="${ht}"/>`; }).join("");
  return `<svg class="hist" viewBox="0 0 ${w} ${ht}" style="width:${w}px;height:${ht}px">${bars}${ms}</svg>`;
}
function Timeline(pid) {
  let zoom = lsGet("tlZoom", "day");
  let data = null;
  return {
    async draw(tok) {
      await ready;
      let d;
      try { await forecastOdds(); d = await rpc("timeline", pid ? { project: pid } : {}); } catch (err) {
        if (tok !== renderToken) return;
        setHeader("Timeline");
        $("#sub").innerHTML = "";
        main.innerHTML = `<div class="empty"><b>Nothing to forecast</b>${esc(err.message)}</div>`;
        return;
      }
      if (tok !== renderToken) return;
      data = d;
      lastData = { title: "Timeline", groups: [] };
      const m = d.meta;
      setHeader(pid ? d.project.name : "Timeline", `<button class="hbtn" data-act="more" aria-label="More">${icon("more")}</button>`);
      $("#sub").innerHTML = "";
      main.classList.add("tl");
      const DAYW = zoom === "week" ? 16 : 44, NAMEW = desk.matches ? 260 : 150, ROWH = 32;
      const t0 = startOfDay(m.now);
      const rows = pid ? d.rows : d.projects;
      let last = t0 + 14 * DAY;
      for (const r of rows) for (const k of ["finish", "p95", "due"]) if (r[k] && r[k] > last && r[k] - t0 < 400 * DAY) last = r[k];
      if (pid && d.project.p95) last = Math.max(last, d.project.p95);
      const days = Math.min(400, Math.ceil((last - t0) / DAY) + 3);
      const W = days * DAYW;
      const x = (ms) => ((ms - t0) / DAY) * DAYW;
      // Summary card.
      let card;
      const calib = m.timed >= 5 ? `Timed work runs ${m.factor.toFixed(2)}× your estimates (${m.timed} actions), so forecasts allow for that.` : m.timed ? `Time ${5 - m.timed} more actions with the timer and forecasts will learn how your estimates hold up.` : `Use the timer on actions (inspector → Planning) and forecasts will learn how long things really take.`;
      if (pid) {
        const p = d.project;
        const dueTxt = p.due ? ` · due ${esc(fmtDay(p.due))}` : "";
        card = `<div class="tl-card">
          <div class="tl-big">${p.finish ? `Likely done <b>${esc(fmtDayW(p.finish))}</b>` : "Can't be scheduled within two years"}${dueTxt}</div>
          ${p.p50 ? `<div class="tl-q"><span>50% by <b>${esc(fmtDay(p.p50))}</b></span><span>85% by <b>${esc(fmtDay(p.p85))}</b></span><span>95% by <b>${esc(fmtDay(p.p95))}</b></span>${p.onTime != null ? `<span class="odds ${oddsClass(p.onTime)}">${pct(p.onTime)} on time</span>` : ""}</div>` : ""}
          ${histSVG(p.hist, 220, 36, [{ at: p.due, cls: "due" }, { at: p.p85, cls: "p85" }])}
          ${d.drivers.length ? `<div class="tl-note">Biggest uncertainty: ${d.drivers.map((x) => `<button class="lnk" data-act="open" data-open="${esc(x.id)}">${esc(x.name)}</button>`).join(", ")}. Narrowing their estimate ranges sharpens the forecast.</div>` : ""}
          <div class="tl-note">${fmtMins(p.work)} of work${p.noEstimate ? ` · ${p.noEstimate} action${p.noEstimate === 1 ? " has" : "s have"} no estimate (30m assumed)` : ""}. ${calib}</div>
        </div>`;
      } else {
        const a = m.allDone;
        card = `<div class="tl-card">
          <div class="tl-big">${m.actions} remaining action${m.actions === 1 ? "" : "s"}${a.p50 ? `, likely all done <b>${esc(fmtDayW(a.p50))}</b>` : ""}</div>
          ${a.p85 ? `<div class="tl-q"><span>85% by <b>${esc(fmtDay(a.p85))}</b></span><span>95% by <b>${esc(fmtDay(a.p95))}</b></span><span>${m.workStart}:00–${m.workEnd}:00, ${esc(dayNames(m.workDays))}</span></div>` : ""}
          <div class="tl-note">One person working through everything, earliest due first, around your calendar. ${calib}</div>
        </div>`;
      }
      // Header and grid.
      const head = [], grid = [];
      for (let i = 0; i < days; i++) {
        const dt = new Date(t0 + i * DAY + 12 * 3600000);
        const wd = dt.getDay(), we = !String(m.workDays).includes(wd === 0 ? 7 : wd);
        if (we) grid.push(`<div class="tl-we" style="left:${i * DAYW}px;width:${DAYW}px"></div>`);
        if (zoom === "day") head.push(`<div class="tl-d${we ? " we" : ""}" style="left:${i * DAYW}px;width:${DAYW}px"><small>${"SMTWTFS"[wd]}</small>${dt.getDate()}</div>`);
        else if (wd === 1 || i === 0) head.push(`<div class="tl-d wk" style="left:${i * DAYW}px">${esc(fmtDay(dt))}</div>`);
      }
      const today = `<div class="tl-today" style="left:${x(m.now)}px"></div>` + (pid && d.project.due ? `<div class="tl-dueline" style="left:${x(d.project.due)}px" title="Project due ${esc(fmtFull(d.project.due))}"></div>` : "");
      // Rows.
      const body = rows.map((r, i) => {
        const y = i * ROWH;
        let name, bar = "";
        if (pid) {
          name = `<button class="tl-n${r.group ? " grp" : ""}" data-act="open" data-open="${esc(r.id)}" style="padding-left:${8 + r.depth * 12}px">${r.flagged ? '<span class="flg"></span>' : ""}<span>${esc(r.name)}</span>${r.waitsOn.length ? `<small title="Waits on ${esc(r.waitsOn.map((w) => w.name).join(", "))}">⇠</small>` : ""}</button>`;
          if (r.start != null) {
            const l = x(r.start), w = Math.max(r.group ? 2 : 4, x(r.finish) - l);
            const cls = r.group ? "grp" : `${r.late ? " late" : ""}${r.hasEst ? "" : " noest"}${r.sens >= 0.35 ? " risk" : ""}${r.planned ? " pinned" : ""}`;
            const tip = `${r.name}: ${fmtDayW(r.start)} → ${fmtDayW(r.finish)}${r.est != null ? ` · ${fmtCompact(r.est)}${r.lo != null ? ` (${fmtCompact(r.lo)}–${fmtCompact(r.hi)})` : ""}` : ""}${r.late ? " · after its due date" : ""}`;
            bar = `<div class="tl-b ${cls}" data-bid="${r.group ? "" : esc(r.id)}" data-s="${r.start}" style="left:${l}px;width:${w}px" title="${esc(tip)}"></div>`;
          } else bar = `<div class="tl-none">${r.waitsOn.length ? "Waits on something that isn't scheduled" : "Not within two years"}</div>`;
          if (r.due != null && !r.group && r.due !== d.project.due) bar += `<div class="tl-due${r.late ? " late" : ""}" style="left:${x(r.due)}px" title="Due ${esc(fmtFull(r.due))}"></div>`;
        } else {
          name = `<button class="tl-n" data-act="tl" data-tl="${esc(r.id)}"><span>${esc(r.name)}</span>${r.onTime != null ? `<span class="odds ${oddsClass(r.onTime)}">${pct(r.onTime)}</span>` : ""}</button>`;
          if (r.start != null && r.finish != null) {
            const l = x(r.start), w = Math.max(4, x(r.finish) - l);
            bar = `<div class="tl-b proj" data-act="tl" data-tl="${esc(r.id)}" style="left:${l}px;width:${w}px" title="${esc(`${r.name}: likely ${fmtDayW(r.start)} → ${fmtDayW(r.finish)}`)}"></div>`;
            if (r.p50 && r.p95) bar += `<div class="tl-wh" style="left:${x(r.p50)}px;width:${Math.max(1, x(r.p95) - x(r.p50))}px"><i style="left:${x(r.p85) - x(r.p50)}px"></i></div>`;
          } else bar = `<div class="tl-none">Not within two years</div>`;
          if (r.due != null) bar += `<div class="tl-due${r.onTime != null && r.onTime < 0.5 ? " late" : ""}" style="left:${x(r.due)}px" title="Due ${esc(fmtFull(r.due))}"></div>`;
        }
        return `<div class="tl-row" style="top:${y}px">${name}<div class="tl-track">${bar}</div></div>`;
      }).join("");
      // Arrows for links ("waits on") and sequential steps.
      let svg = "";
      if (pid) {
        const pos = new Map(d.rows.map((r, i) => [r.id, { r, i }]));
        const paths = d.edges.map((e) => {
          const a = pos.get(e.from), b = pos.get(e.to);
          if (!a || !b || a.r.finish == null || b.r.start == null) return "";
          const x1 = x(a.r.finish), y1 = a.i * ROWH + ROWH / 2, x2 = x(b.r.start), y2 = b.i * ROWH + ROWH / 2;
          const mid = Math.max(x1 + 6, Math.min(x2 - 6, x1 + 10));
          return `<path class="${e.kind}" d="M${x1} ${y1}H${mid}V${y2}H${x2 - 1}" marker-end="url(#ah-${e.kind})"/>`;
        }).join("");
        svg = `<svg class="tl-arrows" style="width:${W}px;height:${rows.length * ROWH}px"><defs>${["seq", "link"].map((k) => `<marker id="ah-${k}" class="${k}" viewBox="0 0 6 6" refX="5" refY="3" markerWidth="6" markerHeight="6" orient="auto"><path d="M0 0L6 3L0 6z"/></marker>`).join("")}</defs>${paths}</svg>`;
      }
      const prevScroll = main.querySelector(".tl-scroll");
      const keep = prevScroll ? [prevScroll.scrollLeft, prevScroll.scrollTop] : null;
      main.innerHTML = `<div class="tl-scroll" style="--nw:${NAMEW}px;--rh:${ROWH}px">
        <div class="tl-sticky-card" style="width:min(100%, 100vw)">${card}</div>
        <div class="tl-head" style="width:${W + NAMEW}px"><div class="tl-corner">${zoom === "day" ? "Days" : "Weeks"}</div><div class="tl-days" style="width:${W}px">${head.join("")}</div></div>
        <div class="tl-body" style="width:${W + NAMEW}px;height:${rows.length * ROWH}px">
          <div class="tl-grid" style="width:${W}px">${grid.join("")}${today}${svg}</div>${body}
        </div>
        ${!rows.length ? `<div class="empty"><b>Nothing to schedule</b>Active projects with remaining actions show here.</div>` : ""}
      </div>`;
      const sc = main.querySelector(".tl-scroll");
      if (keep) [sc.scrollLeft, sc.scrollTop] = keep;
      if (pid) main.querySelectorAll(".tl-b[data-bid]:not([data-bid=''])").forEach((el) => wireTimelineBar(el, x, DAYW, t0, m));
    },
    onClick(t, e) {
      const o = e.target.closest("[data-open]");
      if (o) return openInspector(o.dataset.open);
      const g = e.target.closest("[data-tl]");
      if (g) return go("timeline", g.dataset.tl);
    },
    onHeader() {
      menuSheet(null, [
        { label: zoom === "day" ? "Show weeks" : "Show days", fn: () => { zoom = zoom === "day" ? "week" : "day"; lsSet("tlZoom", zoom); refresh(); } },
        ...(pid && pid !== "__inbox" ? [{ label: "Open project", fn: () => go("list", "project", pid) }] : []),
        { label: `Work hours: ${settings["plan.start"]}:00–${settings["plan.end"]}:00, ${dayNames(settings["plan.days"])}…`, fn: () => setTimeout(workHoursSheet, 260) },
        { label: "How forecasts work", fn: () => setTimeout(forecastHelp, 260) },
      ]);
    },
    ctx: () => (pid && pid !== "__inbox" ? { parent: pid } : {}),
  };
}
function dayNames(days) {
  const s = String(days || "12345");
  if (s === "12345") return "weekdays";
  if (s === "1234567") return "every day";
  return [...s].map((d) => ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][+d - 1]).join(" ");
}
function forecastHelp() {
  openSheet(`${sheetHead("How forecasts work")}<div class="sh-b prose">
    <p>The timeline uses what's already in your projects: <b>sequential</b> projects and groups do one step after another, <b>parallel</b> ones don't, and an action can't start before its <b>defer</b> or <b>planned</b> date. Its length is its <b>estimate</b> (30 minutes if it has none).</p>
    <p>You're one person, so work happens one action at a time, inside your work hours and around timed calendar events, earliest due first, then flagged, then outline order.</p>
    <p>Forecasts replay that schedule 1,000 times with random durations: from an action's <b>estimate range</b> when it has one (type <code>~2h-6h</code> in quick entry, or set it in the inspector), otherwise from how your timed work compared to its estimates, otherwise allowing 0.8× to 2× the estimate. The dates show when 50%, 85% and 95% of the replays finished, and the odds how often every due date was met.</p>
    <p><b>Waits on</b> (inspector → Planning) links an action to any other item, in any project: it's blocked until that's done, and scheduled after it. OmniFocus doesn't see these links or ranges; everything else is ordinary OmniFocus data. Drag a bar to plan an action for that day.</p>
  </div>`, { full: true });
}
// Drag a Timeline bar sideways to plan the action for that day (at the start of work hours).
function wireTimelineBar(el, x, DAYW, t0, m) {
  el.addEventListener("pointerdown", (e) => {
    if (e.button) return;
    const x0 = e.clientX, l0 = parseFloat(el.style.left);
    let moved = false, armed = e.pointerType !== "touch", day = null, timer = null;
    if (!armed) timer = setTimeout(() => { armed = true; el.classList.add("drag"); haptic(); }, 250);
    const move = (ev) => {
      const dx = ev.clientX - x0;
      if (!armed) { if (Math.abs(dx) > 8 || Math.abs(ev.clientY - e.clientY) > 8) cleanup(); return; }
      if (!moved && Math.abs(dx) < 4) return;
      if (!moved) { moved = true; el.setPointerCapture(ev.pointerId); el.classList.add("drag"); }
      ev.preventDefault();
      const di = Math.max(0, Math.round((l0 + dx) / DAYW - 0.0001));
      day = di;
      el.style.left = di * DAYW + "px";
      el.dataset.tip = fmtDayW(t0 + di * DAY + 12 * 3600000);
    };
    const cleanup = () => {
      clearTimeout(timer);
      el.removeEventListener("pointermove", move);
      el.removeEventListener("pointerup", up);
      el.removeEventListener("pointercancel", cleanup);
      el.classList.remove("drag");
      delete el.dataset.tip;
    };
    const up = async () => {
      cleanup();
      if (!moved) return openInspector(el.dataset.bid);
      if (day == null) return;
      const d = new Date(t0 + day * DAY + 12 * 3600000);
      d.setHours(m.workStart, 0, 0, 0);
      await mutate("task.update", { id: el.dataset.bid, patch: { planned: d.getTime() } }, { undo: `Planned for ${fmtDayW(d.getTime())}` });
    };
    el.addEventListener("pointermove", move);
    el.addEventListener("pointerup", up);
    el.addEventListener("pointercancel", cleanup);
  });
  el.addEventListener("touchmove", (e) => { if (el.classList.contains("drag")) e.preventDefault(); }, { passive: false });
}
// On-time odds next to projects with due dates (Projects, Review). The forecast behind them is a
// simulation that can take a moment, so the last figures (kept across launches) are drawn with the
// list, in the same frame, and then refreshed in the background.
let oddsTimer = null;
let oddsCache = lsGet("odds", null);
function paintOdds(odds) {
  for (const row of main.querySelectorAll('.row[data-ip="1"]')) {
    const o = odds[row.dataset.id];
    let badge = row.querySelector(".odds");
    if (!o || o.onTime == null) { badge?.remove(); continue; }
    const cls = `odds ${oddsClass(o.onTime)}`, txt = `${pct(o.onTime)} on time`;
    const title = `Chance of meeting its due dates; likely done ${fmtDay(o.p50)}`;
    if (!badge) {
      const bd = row.querySelector(".bd");
      let mt = bd.querySelector(".mt");
      if (!mt) { mt = document.createElement("div"); mt.className = "mt"; bd.append(mt); }
      badge = document.createElement("span");
      mt.append(badge);
    }
    if (badge.className !== cls) badge.className = cls;
    if (badge.textContent !== txt) badge.textContent = txt;
    if (badge.title !== title) badge.title = title;
  }
}
// The forecast (timeline, odds badges) is ~100 ms of worker time at once, and a tap meanwhile
// would wait for it; asked for in slices of a few ms (Store::sim_step), taps go in between.
async function forecastOdds() {
  for (;;) {
    const r = await rpc("timeline.odds", { budget: 6 });
    if (!r?.pending) return r;
  }
}
function oddsBadges(tok) {
  if (oddsCache) paintOdds(oddsCache);
  clearTimeout(oddsTimer);
  oddsTimer = setTimeout(async () => {
    if (!main.querySelector('.row[data-ip="1"]') || tok !== renderToken) return;
    const odds = await forecastOdds().catch(() => null);
    if (!odds) return;
    oddsCache = odds;
    lsSet("odds", odds);
    if (tok === renderToken) paintOdds(odds);
  }, oddsCache ? 700 : 60); // with saved figures showing, let the slide and any next tap go first
}

// ------------------------------------------------------------------ planning (inspector) and timer
async function wirePlanning(insp, t) {
  const box = insp.querySelector("[data-planbox]");
  if (!box) return;
  const draw = async () => {
    const pl = await rpc("planning", { id: t.id }).catch(() => null);
    if (!pl) return (box.innerHTML = "");
    const tm = timerState();
    const running = tm && tm.id === t.id;
    const range = pl.lo != null && pl.hi != null ? `${fmtCompact(pl.lo)}-${fmtCompact(pl.hi)}` : "";
    box.innerHTML = `
      <div class="grid2"><div class="fld"><input data-range placeholder="Range, e.g. 30m-2h" value="${esc(range)}" autocomplete="off"><div class="hint" data-rhint>Shortest to longest it could take; the estimate is the likely time.</div></div>
      <div class="fld"><button class="chip${running ? " on" : ""}" data-timer>${running ? "■ Stop timer" : "▶ Start timer"}</button><div class="hint">${pl.spent ? `Timed ${fmtMins(Math.round(pl.spent / 60000))}` : "Not timed yet"}</div></div></div>
      <div class="chips">${pl.after.map((a) => `<span class="chip dep${a.done ? " done" : ""}"><button class="lnk" data-open="${esc(a.id)}">⇠ ${esc(a.name)}</button><button class="x" data-unlink="${esc(a.id)}" aria-label="Remove">×</button></span>`).join("")}<button class="chip" data-link>+ Waits on…</button></div>
      ${pl.waiting.length ? `<div class="hint">Waiting on this: ${pl.waiting.map((w) => `<button class="lnk" data-open="${esc(w.id)}">${esc(w.name)}</button>`).join(", ")}</div>` : ""}`;
    const ri = box.querySelector("[data-range]");
    ri.onchange = async () => {
      const v = ri.value.trim().replace(/\s+/g, "").replace(/[–—]/g, "-");
      const h = box.querySelector("[data-rhint]");
      try {
        if (!v) await rpc("planning.set", { id: t.id, lo: null, hi: null });
        else {
          const p = await rpc("quick.parse", { text: "x ~" + v });
          if (p.lo == null) throw new Error("Type a range like 30m-2h or 1-3h");
          await rpc("planning.set", { id: t.id, lo: p.lo, hi: p.hi });
          if (t.est == null || t.est < p.lo || t.est > p.hi) {
            await rpc("task.update", { id: t.id, patch: { est: p.est } });
            t.est = p.est;
            const ei = insp.querySelector('[data-f="est"]');
            if (ei) ei.value = p.est;
          }
        }
        scheduleSync();
        draw();
      } catch (err) { h.className = "hint bad"; h.textContent = err.message; }
    };
    box.querySelector("[data-timer]").onclick = () => { running ? stopTimer() : startTimer(t.id, t.name); setTimeout(draw, 50); };
    box.querySelector("[data-link]").onclick = () => pickDestination("Waits on", null, async (dest) => {
      if (!dest) return;
      try {
        await rpc("planning.set", { id: t.id, after: [...pl.after.map((a) => a.id), dest] });
        scheduleSync();
        refresh();
      } catch (err) { toast(err.message, null, null, true); }
      setTimeout(() => openInspector(t.id), 260);
    }, { allowInbox: false });
    box.querySelectorAll("[data-unlink]").forEach((b) => b.onclick = async () => {
      await rpc("planning.set", { id: t.id, after: pl.after.map((a) => a.id).filter((x) => x !== b.dataset.unlink) });
      scheduleSync(); refresh(); draw();
    });
    box.querySelectorAll("[data-open]").forEach((b) => b.onclick = () => openInspector(b.dataset.open));
  };
  draw();
}
function timerState() { return lsGet("timer", null); }
function startTimer(id, name) {
  if (timerState()) stopTimer();
  lsSet("timer", { id, name, start: Date.now() });
  drawTimer();
}
async function stopTimer() {
  const tm = timerState();
  if (!tm) return;
  localStorage.removeItem("timer");
  drawTimer();
  const ms = Date.now() - tm.start;
  if (ms < 30000) return toast("Timer stopped (under 30 seconds, not recorded)");
  try {
    await rpc("planning.addTime", { id: tm.id, ms });
    scheduleSync();
    toast(`Recorded ${fmtMins(Math.max(1, Math.round(ms / 60000)))} on ${tm.name}`);
  } catch (err) { toast(err.message, null, null, true); }
}
let timerTick = null;
function drawTimer() {
  let bar = $("#timerbar");
  const tm = timerState();
  clearInterval(timerTick);
  if (!tm) { if (bar) bar.hidden = true; return; }
  if (!bar) {
    bar = document.createElement("div");
    bar.id = "timerbar";
    document.body.append(bar);
    bar.addEventListener("click", (e) => { if (e.target.closest("[data-tstop]")) stopTimer(); else openInspector(timerState()?.id); });
  }
  bar.hidden = false;
  const paint = () => {
    const s = Math.floor((Date.now() - tm.start) / 1000);
    const hms = `${Math.floor(s / 3600) ? Math.floor(s / 3600) + ":" : ""}${String(Math.floor(s / 60) % 60).padStart(Math.floor(s / 3600) ? 2 : 1, "0")}:${String(s % 60).padStart(2, "0")}`;
    bar.innerHTML = `<span class="dot"></span><span class="nm">${esc(tm.name)}</span><span class="tm">${hms}</span><button data-tstop aria-label="Stop timer">Stop</button>`;
  };
  paint();
  timerTick = setInterval(paint, 1000);
}

// ------------------------------------------------------------------ history, archive
const HIST_FIELD = { name: "Name", completed: "Completed", dropped: "Dropped", pstatus: "Status", flagged: "Flagged", parent: "Location", folder: "Folder",
  defer: "Defer", due: "Due", planned: "Planned", est: "Duration", rrule: "Repeat", tags: "Tags", note: "Note", seq: "Sequential" };
function histVal(f, v) {
  if (v == null || v === "" || (Array.isArray(v) && !v.length)) return "—";
  if (["completed", "dropped", "defer", "due", "planned"].includes(f)) return fmtFull(v);
  if (f === "flagged" || f === "seq") return v ? "Yes" : "No";
  if (f === "est") return fmtMins(v);
  if (f === "tags") return v.join(", ");
  if (f === "note") { const s = String(v).replace(/\s+/g, " "); return s.length > 80 ? s.slice(0, 80) + "…" : s; }
  return String(v);
}
const HIST_SRC = { local: "On this device", sync: "From sync", archive: "Archived" };
async function historySheet(id) {
  const [h, t] = await Promise.all([rpc("history", { id }), rpc("task", { id }).catch(() => null)]);
  const vs = h.versions;
  const sh = openSheet(`${sheetHead("History")}<div class="sh-b hist">
    ${t ? `<div class="hint" style="margin:0 0 10px">${esc(t.name)}</div>` : ""}
    ${vs.length ? vs.map((v, i) => `<div class="hv">
      <div class="hv-h"><b>${esc(fmtFull(v.at))}</b><small>${v.deleted ? "Deleted" : v.created ? "Created" : HIST_SRC[v.src] || ""}${i === 0 && !v.deleted ? " · current" : ""}</small></div>
      ${v.created ? `<div class="hv-c">${esc(v.snap.name)}</div>` : v.changes.map((c) => `<div class="hv-c"><span>${esc(HIST_FIELD[c.field] || c.field)}</span> <s>${esc(histVal(c.field, c.from))}</s> → ${esc(histVal(c.field, c.to))}</div>`).join("")}
      ${i > 0 && !v.deleted && t ? `<button class="chip" data-hrestore="${v.modified}">Restore this version</button>` : ""}
    </div>`).join("") : `<div class="empty"><b>No history yet</b>Changes from now on are kept here (up to 100 versions per item).</div>`}
  </div>`, { full: true });
  sh.querySelectorAll("[data-hrestore]").forEach((b) => b.onclick = async () => {
    await mutate("history.restore", { id, modified: +b.dataset.hrestore }, { undo: "Restored" });
    closeSheet();
    setTimeout(() => openInspector(id), 260);
  });
}
async function recentlyDeleted() {
  const { items } = await rpc("history.deleted");
  const sh = openSheet(`${sheetHead("Recently Deleted")}<div class="sh-b">
    ${items.length ? `<div class="navlist">${items.map((x) => `<div class="navrow hd"><span class="lbl">${esc(x.name || "Untitled")}<small>${x.is_project ? "Project · " : ""}deleted ${esc(fmtFull(x.at))}</small></span><button class="chip" data-undel="${esc(x.id)}">Restore</button></div>`).join("")}</div>
      <div class="hint" style="margin-top:10px">Deleted items are kept for 180 days.</div>` : `<div class="empty"><b>Nothing deleted</b>Items deleted here or on your other devices can be restored for 180 days.</div>`}
  </div>`, { full: true });
  sh.querySelectorAll("[data-undel]").forEach((b) => b.onclick = async () => {
    await mutate("history.undelete", { id: b.dataset.undel });
    b.closest(".navrow").remove();
    toast("Restored", "Open", () => openInspector(b.dataset.undel));
  });
}
const ARCHIVE_AGES = [[30, "Older than 1 month"], [90, "Older than 3 months"], [182, "Older than 6 months"], [365, "Older than 1 year"], [730, "Older than 2 years"]];
async function archiveSheet(q = "") {
  const l = await rpc("archive.list", { q });
  const sh = openSheet(`${sheetHead("Archive")}<div class="sh-b">
    <div class="fld"><input id="ar-q" type="search" placeholder="Search the archive" value="${esc(q)}"></div>
    ${l.items.length ? `<div class="navlist">${l.items.map((x) => `<div class="navrow hd"><span class="lbl">${esc(x.item.name || "Untitled")}<small>${x.item.is_project ? "Project · " : x.item.project_name ? esc(x.item.project_name) + " · " : ""}${x.count > 1 ? x.count + " items · " : ""}${x.item.completed ? "completed " + esc(fmtDate(x.item.completed, { time: false })) : x.item.dropped ? "dropped " + esc(fmtDate(x.item.dropped, { time: false })) : ""}</small></span><button class="chip" data-arres="${esc(x.id)}">Restore</button></div>`).join("")}</div>
      ${l.total > l.items.length ? `<div class="hint">Showing ${l.items.length} of ${l.total}. Search to narrow it down.</div>` : ""}`
      : `<div class="empty"><b>${q ? "No matches" : "The archive is empty"}</b>${q ? "" : "Move completed and dropped items here to keep your database small. They stay searchable and can be restored."}</div>`}
    <div class="actions"><button class="btn" id="ar-run">Archive old items…</button></div>
  </div>`, { full: true });
  const qi = sh.querySelector("#ar-q");
  let tmr;
  qi.addEventListener("input", () => { clearTimeout(tmr); tmr = setTimeout(async () => { closeSheet(); setTimeout(() => archiveSheet(qi.value).then(() => { const n = $("#ar-q"); n?.focus(); n?.setSelectionRange(n.value.length, n.value.length); }), 10); }, 350); });
  sh.querySelectorAll("[data-arres]").forEach((b) => b.onclick = async () => {
    const r = await mutate("archive.restore", { id: b.dataset.arres });
    b.closest(".navrow").remove();
    toast(`Restored ${r.items} item${r.items === 1 ? "" : "s"}`, "Open", () => openInspector(b.dataset.arres));
  });
  sh.querySelector("#ar-run").onclick = async () => {
    const opts = await Promise.all(ARCHIVE_AGES.map(async ([days, label]) => ({ days, label, n: await rpc("archive.preview", { before: Date.now() - days * DAY }) })));
    menuSheet("Archive completed and dropped items", opts.map((o) => ({
      label: `${o.label} (${o.n.items} item${o.n.items === 1 ? "" : "s"})`,
      fn: () => {
        if (!o.n.items) return toast("Nothing that old to archive");
        setTimeout(() => menuSheet(`Archive ${o.n.items} item${o.n.items === 1 ? "" : "s"}? They're removed from your database (and from OmniFocus) and kept in Focus's archive.`, [
          { label: "Archive", warn: true, fn: async () => { const r = await mutate("archive.run", { before: Date.now() - o.days * DAY }); toast(`Archived ${r.items} item${r.items === 1 ? "" : "s"}`); } },
          { label: "Cancel" },
        ]), 260);
      },
    })));
  };
}
async function compactNow() {
  if (syncing) return toast("A sync is running — try again in a moment");
  if (!settings["dav.url"]) return toast("Set up WebDAV sync first");
  syncing = true;
  toast("Compacting…");
  try {
    const r = await rpc("sync", { compact: true });
    const c = r.compaction || {};
    if (c.compacted) toast(`Compacted: ${c.removed} transaction file${c.removed === 1 ? "" : "s"} merged into one`);
    else toast(c.error ? "Couldn't compact: " + c.error : c.reason === "already compact" ? "The database is already compact" : c.reason || "Not compacted", null, null, !!c.error);
  } catch (err) {
    toast(err.message, null, null, true);
  } finally {
    syncing = false;
    refresh();
  }
}

const SEARCH_EXAMPLES = ["due this week", "overdue", "flagged available", "<15m available", "no estimate", "completed last week", "deferred", "added last 7 days"];
function Search() {
  let q = sessionStorage.getItem("q") || "";
  let t, spec = null;
  return {
    async draw(tok) {
      setHeader("Search");
      if (!$("#sub input")) {
        $("#sub").innerHTML = `<div class="searchbar"><input type="search" placeholder="Search, or filter: due this week #tag !" autocomplete="off" enterkeyhint="search" value="${esc(q)}"></div><div class="sfilters" id="sfilters"></div>`;
        const inp = $("#sub input");
        inp.addEventListener("input", () => { q = inp.value; sessionStorage.setItem("q", q); clearTimeout(t); t = setTimeout(refresh, 60); });
        if (!q) setTimeout(() => inp.focus(), 50);
      }
      await ready;
      const chipsEl = $("#sfilters");
      if (!q.trim()) {
        spec = null;
        chipsEl.innerHTML = "";
        main.innerHTML = `<div class="empty"><b>Search everything</b>Matches names and notes. Add filters as you type, for example:
          <div class="chips" style="justify-content:center;margin-top:12px">${SEARCH_EXAMPLES.map((x) => `<button class="chip" data-act="sx" data-q="${esc(x)}">${esc(x)}</button>`).join("")}</div>
          <div style="margin-top:10px">Also <code>#tag</code>, <code>@project</code>, <code>not</code> or <code>-#tag</code>, <code>due before fri</code>, <code>planned tomorrow</code>, <code>over 1h</code>, <code>has note</code>, <code>repeating</code>, <code>everything</code>.</div></div>`;
        return;
      }
      const p = await rpc("search.parse", { text: q, soonDays: settings["soon.days"] });
      if (tok !== renderToken) return;
      const filtered = p.filters > 0;
      spec = filtered ? p.spec : null;
      chipsEl.innerHTML = p.chips.length ? p.chips.map((c) => `<span class="schip k-${esc(c.kind)}">${esc(c.label)}</span>`).join("") +
        (filtered ? `<button class="chip" data-save-persp>Save as perspective</button>` : "") : "";
      const sv = chipsEl.querySelector("[data-save-persp]");
      if (sv) sv.onclick = () => promptSheet("Save as perspective", "Name", async (name) => {
        const r = await mutate("perspective.save", { name: name || q, spec });
        toast(`Saved “${name || q}”`, "Open", () => go("list", "perspective", r.id));
      }, q);
      const d = filtered ? await rpc("list", { view: "preview", spec }) : await rpc("list", { view: "search", q });
      if (tok !== renderToken) return;
      lastData = { ...d, title: "Search" };
      morph(groupsHTML(d.groups, { emptyTitle: "No matches", emptyText: filtered ? "Nothing matches all of these filters." : "", showInbox: true }));
    },
    onClick(el) {
      if (el.dataset.act === "sx") { q = el.dataset.q; sessionStorage.setItem("q", q); const i = $("#sub input"); if (i) { i.value = q; i.focus(); } refresh(); }
    },
    onRow(id, row) { if (row.dataset.ip) { go("list", "project", id); return false; } },
  };
}

// ------------------------------------------------------------------ rich-text notes
// Notes keep OmniFocus formatting. The worker hands the inspector paragraphs of styled runs
// (see crates/core/src/richtext.rs); styles the editor doesn't know (fonts, colours,
// attachments) travel along untouched in data attributes.
const SAFE_URL = /^(https?:|mailto:|tel:|omnifocus:|x-apple|maps:|sms:|facetime)/i;
const safeUrl = (u) => (SAFE_URL.test(String(u).trim()) ? String(u).trim() : "#");
const URL_RE = /\bhttps?:\/\/[^\s<>"]+[^\s<>"'.,;:!?)\]]/g;
// Plain URLs become tappable while reading (marked data-auto, so they don't become real links).
const autolink = (s) => {
  let out = "", i = 0;
  for (const m of s.matchAll(URL_RE)) {
    out += esc(s.slice(i, m.index)) + `<a href="${esc(m[0])}" data-auto target="_blank" rel="noopener noreferrer">${esc(m[0])}</a>`;
    i = m.index + m[0].length;
  }
  return out + esc(s.slice(i));
};
function runHTML(r) {
  if (r.att) return `<span class="att" contenteditable="false" data-run="${esc(JSON.stringify(r))}">📎 ${esc(r.an || "attachment")}</span>`;
  let h = r.a ? esc(r.t) : autolink(r.t);
  if (r.x) h = `<span data-x="${esc(r.x)}">${h}</span>`;
  if (r.s) h = `<s>${h}</s>`;
  if (r.u) h = `<u>${h}</u>`;
  if (r.i) h = `<i>${h}</i>`;
  if (r.b) h = `<b>${h}</b>`;
  if (r.a) h = `<a href="${esc(safeUrl(r.a))}" data-href="${esc(r.a)}" target="_blank" rel="noopener noreferrer">${h}</a>`;
  return h;
}
function richHTML(rich, plain) {
  const paras = rich || (plain ? plain.split("\n").map((l) => ({ r: l ? [{ t: l }] : [] })) : []);
  return paras.map((p) => `<div${p.ps ? ` data-ps="${esc(p.ps)}"` : ""}>${p.r.map(runHTML).join("") || "<br>"}</div>`).join("");
}
const RUN_KEYS = ["b", "i", "u", "s", "a", "x"];
// Editor DOM → paragraphs of runs. Handles what browsers produce while editing: <div>/<p>
// blocks, <br> line breaks, <b>/<strong>, <span style="font-weight: bold">, and so on.
function serializeNote(root) {
  const paras = [];
  let cur = null;
  const para = (ps, block) => {
    if (block && cur?.blk && !cur.r.length) { if (ps) cur.ps = ps; return; }
    cur = { r: [], blk: block };
    if (ps) cur.ps = ps;
    paras.push(cur);
  };
  const push = (run) => {
    if (!cur) para();
    cur.blk = false;
    const last = cur.r[cur.r.length - 1];
    if (last && !last.att && !run.att && RUN_KEYS.every((k) => (last[k] || 0) === (run[k] || 0))) last.t += run.t;
    else cur.r.push(run);
  };
  const BLOCK = /^(DIV|P|LI|H[1-6]|BLOCKQUOTE|PRE|UL|OL|TR)$/;
  const walk = (node, st) => {
    for (const n of node.childNodes) {
      if (n.nodeType === 3) {
        const t = n.nodeValue.replace(/ /g, " ").replace(/​/g, "");
        t.split("\n").forEach((part, i) => { if (i) para(cur?.ps); if (part) push({ ...st, t: part }); });
        continue;
      }
      if (n.nodeType !== 1) continue;
      if (n.dataset.run) { try { push(JSON.parse(n.dataset.run)); } catch {} continue; }
      if (n.tagName === "BR") {
        const tail = !n.nextSibling && n.parentNode !== root;
        if (!tail) { if (!cur) para(); para(cur.ps); }
        continue;
      }
      const s = { ...st };
      const tg = n.tagName, cs = n.style;
      if (tg === "B" || tg === "STRONG" || /bold|[6-9]00/.test(cs.fontWeight)) s.b = 1;
      if (tg === "I" || tg === "EM" || cs.fontStyle === "italic") s.i = 1;
      if (tg === "U" || /underline/.test(cs.textDecoration || cs.textDecorationLine)) s.u = 1;
      if (tg === "S" || tg === "STRIKE" || tg === "DEL" || /line-through/.test(cs.textDecoration || cs.textDecorationLine)) s.s = 1;
      if (tg === "A" && !("auto" in n.dataset)) s.a = n.dataset.href || n.getAttribute("href") || "";
      if (n.dataset.x) s.x = n.dataset.x;
      if (BLOCK.test(tg)) { para(n.dataset.ps, true); walk(n, s); cur = null; }
      else walk(n, s);
    }
  };
  walk(root, {});
  paras.forEach((p) => delete p.blk);
  while (paras.length && !paras[paras.length - 1].r.length && !paras[paras.length - 1].ps) paras.pop();
  return paras;
}

// The note field: reads like text (links work), edits in place with a small toolbar.
function noteEditor(box, t, save) {
  const ed = box.querySelector(".rte-ed");
  const bar = box.querySelector(".rte-bar");
  const linkRow = box.querySelector(".rte-link");
  const linkIn = linkRow.querySelector("input");
  let saved = JSON.stringify(t.rich || serializeNote(ed));
  let range = null;
  const startEdit = () => {
    if (ed.isContentEditable) return;
    ed.contentEditable = "true";
    ed.querySelectorAll("a[data-auto]").forEach((a) => a.replaceWith(a.textContent)); // plain while editing
    ed.normalize();
    bar.hidden = false;
    try { document.execCommand("styleWithCSS", false, false); document.execCommand("defaultParagraphSeparator", false, "div"); } catch {}
  };
  const finish = () => {
    const paras = serializeNote(ed);
    const json = JSON.stringify(paras);
    ed.contentEditable = "false";
    bar.hidden = linkRow.hidden = true;
    ed.innerHTML = richHTML(paras);
    if (json !== saved) { saved = json; save(paras); }
  };
  ed.addEventListener("pointerdown", (e) => {
    if (e.target.closest("a") && !ed.isContentEditable) return; // follow the link
    startEdit();
    setTimeout(() => { if (document.activeElement !== ed) ed.focus(); }, 0);
  });
  ed.addEventListener("focus", startEdit);
  ed.addEventListener("click", (e) => {
    const a = e.target.closest("a");
    if (a && ed.isContentEditable && (e.metaKey || e.ctrlKey)) {
      const id = itemLinkId(a.getAttribute("href"));
      id ? openLinked(id) : window.open(a.href, "_blank", "noopener");
    }
  });
  box.addEventListener("focusout", (e) => {
    if (box.contains(e.relatedTarget)) return;
    setTimeout(() => { if (!box.contains(document.activeElement) && ed.isContentEditable) finish(); }, 0);
  });
  ed.addEventListener("paste", (e) => {
    e.preventDefault();
    document.execCommand("insertText", false, e.clipboardData.getData("text/plain"));
  });
  ed.addEventListener("keydown", (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") { e.preventDefault(); e.stopPropagation(); showLink(); }
  });
  const showLink = () => {
    const s = getSelection();
    range = s.rangeCount ? s.getRangeAt(0).cloneRange() : null;
    const a = range && (range.startContainer.parentElement?.closest("a"));
    linkIn.value = a ? a.dataset.href || a.getAttribute("href") : "";
    linkRow.hidden = false;
    linkIn.focus();
  };
  const applyLink = () => {
    let url = linkIn.value.trim();
    if (url && !/^[a-z][a-z0-9+.-]*:/i.test(url)) url = "https://" + url;
    ed.focus();
    if (range) { const s = getSelection(); s.removeAllRanges(); s.addRange(range); }
    if (!url) document.execCommand("unlink");
    else if (range && range.collapsed) document.execCommand("insertHTML", false, `<a href="${esc(url)}">${esc(url)}</a>`);
    else document.execCommand("createLink", false, url);
    linkRow.hidden = true;
  };
  bar.addEventListener("pointerdown", (e) => e.preventDefault()); // keep the text selection
  bar.addEventListener("click", (e) => {
    const b = e.target.closest("[data-cmd]");
    if (!b) return;
    if (b.dataset.cmd === "link") return showLink();
    document.execCommand(b.dataset.cmd);
  });
  linkIn.addEventListener("keydown", (e) => {
    if (e.key === "Enter") { e.preventDefault(); applyLink(); }
    if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); linkRow.hidden = true; ed.focus(); }
  });
  linkRow.querySelector("button").onclick = applyLink;
}
const noteFieldHTML = (t) => `<div class="fld rte"><label>Note</label>
  <div class="rte-bar" hidden><button data-cmd="bold" aria-label="Bold"><b>B</b></button><button data-cmd="italic" aria-label="Italic"><i>I</i></button><button data-cmd="underline" aria-label="Underline"><u>U</u></button><button data-cmd="strikeThrough" aria-label="Strikethrough"><s>S</s></button><button data-cmd="link" aria-label="Link">Link</button><button data-cmd="removeFormat" aria-label="Clear formatting">Clear</button></div>
  <div class="rte-link" hidden><input type="url" inputmode="url" autocapitalize="off" placeholder="https://… (empty removes the link)"><button class="btn">Set</button></div>
  <div class="rte-ed" data-ph="Notes" spellcheck="true" tabindex="0">${richHTML(t.rich, t.note)}</div></div>`;

// ------------------------------------------------------------------ app icon badge
// Shows a count on the home-screen icon: overdue, overdue + due soon, or flagged. Updated
// whenever the app is open (a web app can't run in the background without a push server).
// On iPhone, iOS only shows badges for apps allowed to send notifications.
const BADGE_LABEL = { off: "Off", overdue: "Overdue", due: "Overdue + due soon", flagged: "Flagged" };
const badgeMode = () => lsGet("badge", "due");
let badgeTimer;
function updateBadge() {
  clearTimeout(badgeTimer);
  badgeTimer = setTimeout(async () => {
    if (!("setAppBadge" in navigator)) return;
    const mode = badgeMode();
    try {
      if (mode === "off") return await navigator.clearAppBadge();
      await ready;
      const h = await rpc("home", { unfocused: true });
      const n = mode === "overdue" ? h.overdue : mode === "flagged" ? h.flagged : (h.overdue || 0) + (h.dueSoon || 0);
      n ? await navigator.setAppBadge(n) : await navigator.clearAppBadge();
    } catch {} // not permitted (iOS without notification permission) or unsupported
  }, 300);
}
const badgeStatus = () => {
  if (NATIVE) return "Not available in the app yet.";
  if (!("setAppBadge" in navigator)) return "This browser can't badge app icons. On iPhone, add Focus to the Home Screen first.";
  if (badgeMode() === "off") return "";
  if (!("Notification" in window)) return "Shown on the app icon while the app is open.";
  if (Notification.permission === "denied") return "Blocked: allow notifications for Focus in iOS Settings → Notifications to see the badge.";
  if (Notification.permission === "default") return "Tap “Allow badge” and accept: iOS only badges apps that may send notifications.";
  return "Updates whenever Focus is open or syncs.";
};
addEventListener("visibilitychange", () => { if (document.visibilityState === "hidden") updateBadge(); });

// ------------------------------------------------------------------ theme
// Dark (Wombat, the default) or light, or following the system. Per device. index.html applies it
// before first paint; this keeps it in step when the system appearance changes.
const THEME_LABEL = { system: "Match system", dark: "Dark", light: "Light" };
const themeMq = matchMedia("(prefers-color-scheme: light)");
function applyTheme() {
  const pref = lsGet("theme", "dark");
  const t = pref === "system" ? (themeMq.matches ? "light" : "dark") : pref;
  document.documentElement.dataset.theme = t;
  document.querySelector('meta[name="color-scheme"]')?.setAttribute("content", t);
  document.querySelector('meta[name="theme-color"]')?.setAttribute("content", t === "light" ? "#fbfaf6" : "#242424");
}
themeMq.addEventListener?.("change", applyTheme);
applyTheme();

// ------------------------------------------------------------------ notifications
// Reminders shown while Focus is open: in any window or tab on a computer, even hidden, but on
// iPhone only while it's on screen (iOS freezes background web apps). A web app can't schedule
// notifications ahead of time without a push server, so every open window checks every few
// seconds for items that came due since the last check. "notify.last" (shared by all windows
// of this device, under a lock) makes sure each reminder is shown once. Per device, not synced.
const NOTIFY_KINDS = { due: "Due", planned: "Planned", defer: "Becomes available" };
const notifyCfg = () => ({ on: false, kinds: ["due"], ...lsGet("notify", {}) });
// In the app, permission comes from iOS (checked at start and after asking).
let nativePerm = "prompt";
const notifyOn = () => notifyCfg().on && (NATIVE ? nativePerm === "granted" : "Notification" in window && Notification.permission === "granted");
async function askNotify() {
  const LN = plugin("LocalNotifications");
  if (LN) {
    nativePerm = (await LN.requestPermissions().catch(() => ({ display: "denied" }))).display;
    return;
  }
  if ("Notification" in window && Notification.permission === "default") await Notification.requestPermission().catch(() => {});
}
const CATCH_UP = 3 * DAY; // at most this far back after Focus was closed or the computer slept

async function showNotification(title, body, id) {
  const LN = plugin("LocalNotifications");
  if (LN) return LN.schedule({ notifications: [{ id: 1_000_000 + (Date.now() % 1_000_000), title, body, extra: { id }, schedule: { at: new Date(Date.now() + 1500) } }] });
  const opts = { body, tag: id ? "focus-" + id : "focus", data: { id }, icon: "icons/icon-192.png" };
  const reg = await navigator.serviceWorker?.getRegistration().catch(() => null);
  if (reg) return reg.showNotification(title, opts); // clicks: see sw.js → "open" message
  const n = new Notification(title, opts);
  n.onclick = () => { focus(); n.close(); if (id) openInspector(id); };
}

const REM_VERB = { due: "Due", planned: "Planned", defer: "Available" };

// iPhone app: hand iOS the upcoming reminders as local notifications (it keeps at most 64
// pending per app). Rescheduled only when the set changes.
const NATIVE_MAX = 60, NATIVE_AHEAD = 14 * DAY;
let nativeSig = "", nativeTimer = 0;
function scheduleNativeSoon() {
  if (!NATIVE) return;
  clearTimeout(nativeTimer);
  nativeTimer = setTimeout(scheduleNative, 1500);
}
async function scheduleNative() {
  const LN = plugin("LocalNotifications");
  if (!LN) return;
  try {
    await ready;
    let list = [];
    if (notifyOn()) {
      const now = Date.now();
      const r = await rpc("reminders", { from: now + 1000, to: now + NATIVE_AHEAD, kinds: [...notifyCfg().kinds, "alerts"] });
      const seen = new Set();
      list = r.items.filter((x) => x.at > now && !seen.has(x.id + ":" + x.at) && seen.add(x.id + ":" + x.at)).sort((a, b) => a.at - b.at).slice(0, NATIVE_MAX);
    }
    const sig = JSON.stringify(list.map((x) => [x.id, x.at, x.kind, x.name]));
    if (sig === nativeSig) return;
    const pending = (await LN.getPending()).notifications || [];
    if (pending.length) await LN.cancel({ notifications: pending.map((n) => ({ id: n.id })) });
    // Android: without exact-alarm access the plugin opens the "Alarms & reminders" settings
    // screen on every schedule call; the app declares USE_EXACT_ALARM, but fall back to inexact
    // times rather than ever bouncing the user to settings.
    const exact = !ANDROID || (await LN.checkExactNotificationSetting?.().catch(() => null))?.exact_alarm !== "denied";
    if (list.length) {
      await LN.schedule({
        notifications: list.map((x, i) => ({
          id: i + 1,
          title: x.name,
          body: (x.kind === "alert" ? (x.due != null ? `Due ${fmtDate(x.due, { tz: x.tz })}` : "Reminder") : `${REM_VERB[x.kind]} ${fmtDate(x.at, { tz: x.tz })}`) + (x.in ? " · " + x.in : ""),
          schedule: { at: new Date(x.at), allowWhileIdle: true },
          isExactNotification: exact,
          // iOS: a notification with no sound arrives silently, no buzz. The plugin only takes a
          // file name; one that isn't in the app makes iOS play its default sound. (Android
          // uses the channel's sound.)
          ...(ANDROID ? {} : { sound: "default.caf" }),
          extra: { id: x.id },
        })),
      });
    }
    nativeSig = sig;
  } catch (err) {
    console.warn("native reminders", err);
  }
}
if (NATIVE) {
  const LN = plugin("LocalNotifications");
  LN?.checkPermissions().then((p) => { nativePerm = p.display; scheduleNativeSoon(); }).catch(() => {});
  LN?.addListener("localNotificationActionPerformed", (e) => { const id = e.notification?.extra?.id; if (id) ready.then(() => openInspector(id)); });
}
async function checkReminders() {
  if (NATIVE) return scheduleNative(); // the OS delivers them; nothing to poll
  if (!notifyOn()) return;
  await ready;
  const run = async () => {
    const now = Date.now();
    const last = Math.min(lsGet("notify.last", 0), now);
    lsSet("notify.last", now);
    if (!last) return; // just turned on: start from now, don't replay history
    const r = await rpc("reminders", { from: Math.max(last, now - CATCH_UP), to: now, kinds: [...notifyCfg().kinds, "alerts"] });
    const seen = new Set();
    const items = r.items.filter((x) => !seen.has(x.id) && seen.add(x.id));
    if (items.length > 3) {
      const away = now - last > 5 * 60000;
      await showNotification(`${items.length} items ${away ? "came due while Focus was closed" : "need attention"}`,
        items.slice(0, 4).map((x) => x.name).join(", ") + (items.length > 4 ? "…" : ""), null);
      return;
    }
    for (const x of items) {
      const what = x.kind === "alert" ? (x.due != null ? `Due ${fmtDate(x.due, { tz: x.tz })}` : "Reminder") : `${REM_VERB[x.kind]} ${fmtDate(x.at, { tz: x.tz })}`;
      await showNotification(x.name, what + (x.in ? " · " + x.in : ""), x.id);
    }
  };
  try { navigator.locks ? await navigator.locks.request("focus-notify", run) : await run(); }
  catch (err) { console.warn("reminders", err); }
}
setInterval(checkReminders, 20000);
addEventListener("visibilitychange", () => { if (document.visibilityState === "visible") checkReminders(); });
navigator.serviceWorker?.addEventListener("message", (e) => { if (e.data?.open) openInspector(e.data.open); });

function setNotify(cfg) {
  const was = notifyCfg().on;
  lsSet("notify", cfg);
  if (cfg.on && !was) lsSet("notify.last", Date.now()); // only what comes due from now on
  if (!cfg.on) localStorage.removeItem("notify.last");
}
const notifyStatus = () => {
  if (NATIVE) {
    if (!notifyCfg().on) return "";
    if (nativePerm === "denied") return ANDROID ? "Blocked: allow notifications in Android Settings → Apps → Focus → Notifications." : "Blocked: allow notifications for Focus in iOS Settings → Notifications.";
    if (nativePerm !== "granted") return "Waiting for permission: turn the switch off and on to be asked again.";
    return "Scheduled on this iPhone, so they arrive when Focus is closed and offline. Opening Focus or any change refreshes the next 60.";
  }
  if (!("Notification" in window)) return "This browser can't show notifications. On iPhone, add Focus to the Home Screen first.";
  if (!notifyCfg().on) return "";
  if (Notification.permission === "denied") return "Blocked: allow notifications for this site in your browser or system settings.";
  if (Notification.permission === "default") return "Waiting for permission: turn the switch off and on to be asked again.";
  return "Shown while Focus is open in any window or tab, even in the background (on iPhone, only while it's on screen). Nothing fires while it's closed or the computer sleeps; you'll get a catch-up when it opens.";
};

// ------------------------------------------------------------------ focus mode
// Focus narrows every view (Flagged, Forecast, Tags, perspectives, Search, sidebar…) to a few
// projects or folders. Like OmniFocus, it's per device: kept in localStorage, never synced.
let focusItems = [];
const focusNames = () => focusItems.map((x) => x.name).join(", ");
async function setFocus(ids, { quiet } = {}) {
  const f = await rpc("focus.set", { ids });
  focusItems = f.items;
  lsSet("focus", focusItems.map((x) => x.id));
  // Cached screens were drawn under the old focus.
  Object.keys(localStorage).filter((k) => k === "home" || k.startsWith("list:")).forEach((k) => localStorage.removeItem(k));
  drawFocusBar();
  refresh();
  if (!quiet) toast(focusItems.length ? `Focused on ${focusNames()}` : "Unfocused", focusItems.length ? "Unfocus" : null, () => setFocus([]));
}
function drawFocusBar() {
  const b = $("#focusbar");
  b.hidden = !focusItems.length;
  document.body.classList.toggle("focused", !!focusItems.length);
  b.innerHTML = focusItems.length
    ? `<button class="fb-l" data-pick>${icon("focus")}<span>${esc(focusNames())}</span></button><button class="fb-x" data-unfocus>Unfocus</button>`
    : "";
}
$("#focusbar").onclick = (e) => {
  if (e.target.closest("[data-unfocus]")) setFocus([]);
  else if (e.target.closest("[data-pick]")) focusPicker();
};
// "Focus on this" for the current screen or row; otherwise the picker. Focused already: unfocus.
function focusHere(rowId) {
  if (focusItems.length) return setFocus([]);
  const [kind, view, id] = nav.route;
  const r = rowId ? findRow(rowId) : null;
  if (r?.ip) return setFocus([r.id]);
  if (kind === "list" && view === "project") return setFocus([id]);
  focusPicker();
}

// Folder/project tree for pickers: [{ id, name, folder, dp, path }] in outline order.
function outline(d) {
  const kids = new Map();
  const add = (k, x) => (kids.get(k) || kids.set(k, []).get(k)).push(x);
  d.folders.filter((f) => !f.dropped).forEach((f) => add(f.parent || "", { ...f, folder: true }));
  d.projects.filter((p) => !p.done).forEach((p) => add(p.folder || "", { ...p, folder: false }));
  const out = [];
  const walk = (k, dp, path) => (kids.get(k) || []).forEach((x) => {
    out.push({ id: x.id, name: x.name, folder: x.folder, hold: x.ps === "inactive", dp, path: path.join(" › ") });
    if (x.folder) walk(x.id, dp + 1, [...path, x.name]);
  });
  walk("", 0, []);
  return out;
}

async function focusPicker() {
  const d = await rpc("projects", { unfocused: true });
  const items = outline(d);
  const chosen = new Set(focusItems.map((x) => x.id));
  const sh = openSheet(`${sheetHead("Focus", '<button class="hbtn txt" data-done>Focus</button>')}<div class="searchbar"><input type="search" placeholder="Filter projects and folders" autocomplete="off"></div><div class="sh-b menu plist fpick"></div>`, { full: true });
  const list = sh.querySelector(".fpick");
  const inp = sh.querySelector("input");
  const draw = () => {
    const q = inp.value.trim().toLowerCase();
    const shown = q ? items.filter((x) => x.name.toLowerCase().includes(q) || x.path.toLowerCase().includes(q)) : items;
    list.innerHTML = (chosen.size ? `<button class="mi" data-clear style="color:var(--dim)">${icon("close")} Clear (show everything)</button>` : "") +
      shown.map((x) => `<button class="mi${chosen.has(x.id) ? " on" : ""}" data-id="${esc(x.id)}" style="--dp:${q ? 0 : x.dp}">${chosen.has(x.id) ? "☑" : "☐"} <span class="${x.folder ? "" : "c-proj"}">${icon(x.folder ? "folder" : "projects")}</span><span>${esc(x.name)}</span>${q && x.path ? `<small>${esc(x.path)}</small>` : x.hold ? "<small>on hold</small>" : ""}</button>`).join("") ||
      `<div class="empty">Nothing matches</div>`;
  };
  inp.addEventListener("input", draw);
  list.onclick = (e) => {
    if (e.target.closest("[data-clear]")) { chosen.clear(); return draw(); }
    const b = e.target.closest("[data-id]");
    if (!b) return;
    chosen.has(b.dataset.id) ? chosen.delete(b.dataset.id) : chosen.add(b.dataset.id);
    draw();
  };
  sh.querySelector("[data-done]").onclick = () => { closeSheet(); setFocus([...chosen]); };
  draw();
}

// ------------------------------------------------------------------ quick open
// ⌘O / Ctrl+O (or ⌘K): jump to any project, folder, tag or perspective by typing a few letters.
const QO_BUILTIN = [
  ["list/inbox", "inbox", "c-inbox", "Inbox"], ["forecast", "forecast", "c-forecast", "Forecast"],
  ["list/flagged", "flag", "c-flag", "Flagged"], ["list/review", "review", "c-review", "Review"],
  ["projects", "projects", "c-proj", "Projects"], ["tags", "tags", "c-tags", "Tags"],
  ["list/completed", "done", "c-done", "Completed"], ["search", "search", "c-search", "Search"],
  ["settings", "gear", "c-done", "Settings"],
];
// Subsequence match. Rewards word starts and runs, so "jt" finds "Japan Trip". Returns
// { score, hits } (matched character positions) or null.
function fuzzy(q, s) {
  const t = s.toLowerCase();
  const sub = t.indexOf(q);
  if (sub >= 0) {
    const ws = sub === 0 || /[\s\-_/›.(]/.test(t[sub - 1]);
    return { score: 100 + (ws ? 40 : 0) + (sub === 0 ? 20 : 0) - t.length * 0.1, hits: [...Array(q.length)].map((_, i) => sub + i) };
  }
  const hits = [];
  let score = 0, j = 0, prev = -2;
  for (let i = 0; i < t.length && j < q.length; i++) {
    if (t[i] !== q[j]) continue;
    const ws = i === 0 || /[\s\-_/›.(]/.test(t[i - 1]);
    score += 1 + (ws ? 8 : 0) + (i === prev + 1 ? 5 : 0);
    hits.push(i);
    prev = i;
    j++;
  }
  return j === q.length ? { score: score - t.length * 0.1, hits } : null;
}
const markHits = (s, hits) => [...s].map((c, i) => (hits.includes(i) ? `<b>${esc(c)}</b>` : esc(c))).join("");

async function quickOpen() {
  if ($("#sheet .qo")) return $("#sheet .qo input").focus();
  if ($("#sheet").classList.contains("on")) closeSheet();
  const sh = openSheet(`<div class="qo"><div class="searchbar qo-bar"><input type="search" placeholder="Go to project, folder, tag or perspective" autocomplete="off" autocapitalize="off" enterkeyhint="go" aria-label="Quick Open"><button class="hbtn txt" data-close>Cancel</button></div><div class="sh-b menu qol" role="listbox"></div><div class="qo-hint"><span><kbd>↑</kbd><kbd>↓</kbd> choose</span><span><kbd>Enter</kbd> open</span><span><kbd>⇧ Enter</kbd> focus</span></div></div>`, { full: !desk.matches });
  sh.classList.add("palette");
  const inp = sh.querySelector("input");
  const list = sh.querySelector(".qol");
  focusAfterSlide(sh, inp);
  const [h, pj, tg] = await Promise.all([rpc("home"), rpc("projects", { unfocused: true }), rpc("tags")]);
  const tagPath = (t) => { const p = []; let x = t.parent; while (x && p.length < 8) { const pt = tg.tags.find((y) => y.id === x); if (!pt) break; p.unshift(pt.name); x = pt.parent; } return p.join(" › "); };
  const all = [
    ...QO_BUILTIN.map(([go, ic, cls, name]) => ({ go, ic, cls, name, kind: "" })),
    ...(h.perspectives || []).map((p) => ({ go: "list/perspective/" + p.id, ic: "persp", cls: "c-persp", name: (p.icon ? p.icon + " " : "") + p.name, kind: "Perspective" })),
    ...outline(pj).map((x) => x.folder
      ? { go: "projects", reveal: x.id, ic: "folder", cls: "c-done", name: x.name, kind: x.path || "Folder", focus: x.id }
      : { go: "list/project/" + x.id, ic: "proj", cls: "c-proj", name: x.name, kind: x.path || (x.hold ? "On hold" : "Project"), focus: x.id }),
    ...tg.tags.filter((t) => t.status !== "dropped").map((t) => ({ go: "list/tag/" + t.id, ic: "tags", cls: "c-tags", name: t.name, kind: tagPath(t) || "Tag" })),
  ];
  let shown = [], act = 0;
  const draw = () => {
    const q = inp.value.trim().toLowerCase();
    shown = q
      ? all.map((x) => ({ x, m: fuzzy(q, x.name) })).filter((r) => r.m).sort((a, b) => b.m.score - a.m.score).slice(0, 60)
      : all.slice(0, 80).map((x) => ({ x, m: null }));
    act = Math.min(act, Math.max(0, shown.length - 1));
    list.innerHTML = shown.map(({ x, m }, i) =>
      `<button class="mi${i === act ? " act" : ""}" data-i="${i}" role="option"><span class="${x.cls}">${icon(x.ic)}</span><span class="qn">${m ? markHits(x.name, m.hits) : esc(x.name)}</span>${x.kind ? `<small>${esc(x.kind)}</small>` : ""}</button>`).join("") ||
      `<div class="empty">Nothing matches “${esc(inp.value.trim())}”</div>`;
  };
  const choose = (i, focus) => {
    const it = shown[i]?.x;
    if (!it) return;
    closeSheet();
    if (focus && it.focus) return setFocus([it.focus]);
    if (it.reveal) sessionStorage.setItem("reveal", it.reveal);
    const target = "#/" + it.go.split("/").map(encodeURIComponent).join("/");
    if (location.hash === target) render(); else go(...it.go.split("/"));
  };
  inp.addEventListener("input", () => { act = 0; draw(); });
  inp.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown" || e.key === "ArrowUp" || (e.ctrlKey && (e.key === "n" || e.key === "p"))) {
      e.preventDefault();
      act = (act + (e.key === "ArrowDown" || e.key === "n" ? 1 : -1) + shown.length) % Math.max(1, shown.length);
      list.querySelectorAll(".mi").forEach((b, i) => b.classList.toggle("act", i === act));
      list.querySelector(".mi.act")?.scrollIntoView({ block: "nearest" });
    } else if (e.key === "Enter") {
      e.preventDefault();
      choose(act, e.shiftKey);
    }
  });
  list.onclick = (e) => { const b = e.target.closest("[data-i]"); if (b) choose(+b.dataset.i, e.shiftKey); };
  draw();
}

// ------------------------------------------------------------------ sheets
let sheetStack = [];
// Desktop: wide windows get a sidebar, a docked inspector, hover and keyboard control.
const desk = matchMedia("(min-width: 1000px)");
let dockClose = null;
function openDock(html, onClose) {
  const d = $("#dock");
  const prev = dockClose;
  dockClose = onClose;
  d.innerHTML = html;
  d.hidden = false;
  document.body.classList.add("docked");
  if (prev && prev !== onClose) prev();
  return d;
}
function closeDock() {
  const d = $("#dock");
  if (d.hidden) return;
  if (document.activeElement && d.contains(document.activeElement)) document.activeElement.blur();
  d.hidden = true;
  d.innerHTML = "";
  document.body.classList.remove("docked");
  const cb = dockClose;
  dockClose = null;
  cb?.();
}
$("#dock").addEventListener("click", (e) => { if (e.target.closest("[data-close]")) closeDock(); });

function openSheet(html, { full = false, onClose, dock = false } = {}) {
  if (dock && desk.matches && $("#sheet").hidden) return openDock(html, onClose);
  const sh = $("#sheet");
  const sc = $("#scrim");
  sh.className = full ? "full" : "";
  sh.innerHTML = html;
  sh.hidden = sc.hidden = false;
  sheetStack.push(onClose);
  // Apply the closed position now so the slide starts in this frame rather than the next.
  void sh.offsetHeight;
  sh.classList.add("on");
  sc.classList.add("on");
  return sh;
}
// iOS pans the whole page to keep a focused field above the keyboard. A field focused while its
// sheet is still sliding up is low on the screen, where the keyboard goes, so the page jumped
// mid-slide ("slides up, glitches, slides up again"). Instead the keyboard is raised at once by
// focusing an invisible stand-in at the top of the screen (in the tap: iOS only shows the
// keyboard for focus inside a tap), and the real field takes over, keyboard still up, when the
// sheet is in place. Anything typed meanwhile moves over with it.
const touchUI = () => !desk.matches && matchMedia("(hover: none)").matches;
// An invisible field at the top of the screen, focused at once (inside the tap) to raise the
// keyboard where iOS has no reason to pan the page.
function standIn(el) {
  $(".focus-proxy")?.remove();
  const proxy = document.createElement("input");
  for (const a of ["type", "enterkeyhint", "autocapitalize", "autocomplete", "autocorrect", "inputmode", "spellcheck"]) {
    if (el.hasAttribute(a)) proxy.setAttribute(a, el.getAttribute(a));
  }
  proxy.className = "focus-proxy";
  proxy.tabIndex = -1;
  proxy.setAttribute("aria-hidden", "true");
  document.body.append(proxy);
  proxy.focus({ preventScroll: true });
  return proxy;
}
// The real field takes over (the keyboard stays up), with anything typed meanwhile added to it.
function handOver(proxy, el) {
  if (document.activeElement === proxy && el.isConnected && $("#sheet").contains(el)) {
    if (proxy.value) {
      el.value += proxy.value;
      el.dispatchEvent(new Event("input", { bubbles: true }));
    }
    el.focus({ preventScroll: true });
    try { el.setSelectionRange(el.value.length, el.value.length); } catch {}
  }
  proxy.remove();
}
function focusAfterSlide(sh, el) {
  if (!touchUI()) return el.focus({ preventScroll: true });
  const proxy = standIn(el);
  let done = false;
  const onEnd = (e) => { if (e.target === sh && e.propertyName === "transform") handoff(); };
  const handoff = () => {
    if (done) return;
    done = true;
    sh.removeEventListener("transitionend", onEnd);
    handOver(proxy, el);
  };
  sh.addEventListener("transitionend", onEnd);
  setTimeout(handoff, 450); // in case the transition doesn't end (interrupted, reduced motion)
}
// Tapping a field in a sheet (the inspector's dates, say) with no keyboard up: iOS panned the page
// to clear the rising keyboard while the sheet moved up to sit on it (:root.kb), so the two fought
// (jitter) and the field could end up under the keyboard. Instead: raise the keyboard with the
// stand-in, let the sheet settle above it, scroll the field into view inside the sheet, then hand
// over. Once the keyboard is up, moving between fields is left to iOS. (The caret goes to the end,
// not where the tap was.)
const TYPED = 'input:not([type]), input[type="text"], input[type="search"], input[type="url"], input[type="email"], input[type="number"], input[type="tel"], input[type="password"], textarea';
{
  const sh = $("#sheet");
  let t0 = null;
  sh.addEventListener("touchstart", (e) => {
    t0 = e.touches.length === 1 ? { x: e.touches[0].clientX, y: e.touches[0].clientY } : null;
  }, { passive: true });
  sh.addEventListener("touchend", (e) => {
    const el = e.target.closest?.(TYPED);
    const t = e.changedTouches[0];
    if (IOS_APP) return; // the app knows the keyboard's height up front: native focus, then revealFocused()
    if (!el || !t0 || el.readOnly || el.disabled || !touchUI() || !el.closest(".sh-b")) return;
    if (Math.hypot(t.clientX - t0.x, t.clientY - t0.y) > 10) return; // a scroll, not a tap
    if (document.activeElement?.matches?.("input, textarea, select, [contenteditable]")) return; // keyboard already up
    e.preventDefault(); // no native focus, so no pan
    const body = el.closest(".sh-b");
    body.classList.add("kb-pad"); // room to scroll even the last field above the keyboard (fit() removes it)
    const proxy = standIn(el);
    keyboardStarted().then(async () => {
      if (document.activeElement !== proxy) return proxy.remove(); // closed or tapped elsewhere meanwhile
      // iOS gives the keyboard's final size as it starts to rise, and the sheet is only now
      // shrinking to sit on it: aim for where the keyboard will be, and glide there with it.
      const vv = window.visualViewport;
      const bottom = Math.min(vv ? vv.offsetTop + vv.height : innerHeight, body.getBoundingClientRect().bottom);
      const r = el.getBoundingClientRect(), top = body.getBoundingClientRect().top;
      let to = body.scrollTop;
      if (r.bottom + 48 > bottom) to += r.bottom + 48 - bottom; // 48: the hint under a date field
      else if (r.top - 12 < top) to -= top - (r.top - 12);
      await glideScroll(body, to, 250);
      handOver(proxy, el);
    });
  }, { passive: false });
}
// Resolves when the keyboard starts to appear (the visual viewport resizes), or soon anyway (a
// hardware keyboard resizes nothing).
function keyboardStarted() {
  return new Promise((res) => {
    const vv = window.visualViewport;
    if (!vv) return setTimeout(res, 50);
    const done = () => { vv.removeEventListener("resize", done); clearTimeout(cap); res(); };
    vv.addEventListener("resize", done);
    const cap = setTimeout(done, 400);
  });
}
// Scroll in step with the keyboard (about its time; an ease-out like its curve).
function glideScroll(el, to, ms) {
  const from = el.scrollTop;
  if (Math.abs(to - from) < 1) return Promise.resolve();
  return new Promise((res) => {
    const t0 = performance.now();
    const f = (now) => {
      const t = Math.min(1, (now - t0) / ms);
      el.scrollTop = from + (to - from) * (1 - (1 - t) ** 3);
      t < 1 ? requestAnimationFrame(f) : res();
    };
    requestAnimationFrame(f);
  });
}
function closeSheet() {
  $(".focus-proxy")?.remove(); // closed mid-slide: drop the stand-in (and the keyboard)
  const sh = $("#sheet");
  if (sh.hidden) return closeDock();
  // With the keyboard up (Quick Open, Quick Entry), sliding down raced the keyboard going down
  // and the sheet resizing under it; fade out instead.
  if (document.documentElement.classList.contains("kb") || sh.classList.contains("palette")) sh.classList.add("fade-out");
  const cb = sheetStack.pop();
  sheetStack = [];
  if (document.activeElement && sh.contains(document.activeElement)) document.activeElement.blur();
  sh.classList.remove("on");
  $("#scrim").classList.remove("on");
  setTimeout(() => { if (!sh.classList.contains("on")) { sh.hidden = $("#scrim").hidden = true; sh.innerHTML = ""; } }, 320);
  cb?.();
}
$("#scrim").onclick = closeSheet;
// The on-screen keyboard: iOS keeps the page full height and pans it so a focused field shows,
// which pushed a sheet's top (Quick Open's search bar) off screen. Sheets are placed in the
// visible area instead: --vvt/--vvh are the visual viewport's top and height, --kb what the
// keyboard covers at the bottom. (Android and Chrome resize the page; there these stay 0.)
// The iPhone app does better: the Keyboard plugin takes the keyboard away from WebKit (no panning,
// no piecemeal viewport resizes) and reports its final height before it starts to move. Short
// sheets ride on top of it; full-height ones stay put and it slides over them, like native ones.
const KB = IOS_APP ? plugin("Keyboard") : null;
if (KB) {
  const rs = document.documentElement;
  rs.classList.add("kbn");
  KB.setAccessoryBarVisible({ isVisible: true }).catch(() => {}); // the plugin hides it by default
  const set = (h) => {
    rs.style.setProperty("--vvt", "0px");
    rs.style.setProperty("--vvh", innerHeight - h + "px");
    rs.style.setProperty("--kb", h + "px");
    rs.classList.toggle("kb", h > 0);
    if (!h) document.querySelectorAll(".kb-pad").forEach((b) => b.classList.remove("kb-pad"));
  };
  set(0);
  KB.addListener("keyboardWillShow", ({ keyboardHeight }) => {
    const h = Math.max(0, Math.round(keyboardHeight));
    set(h);
    revealFocused(h);
  });
  KB.addListener("keyboardWillHide", () => set(0));
} else if (window.visualViewport) {
  const vv = visualViewport, rs = document.documentElement;
  const fit = () => {
    const kb = Math.max(0, Math.round(innerHeight - vv.height - vv.offsetTop));
    rs.style.setProperty("--vvt", Math.round(vv.offsetTop) + "px");
    rs.style.setProperty("--vvh", Math.round(vv.height) + "px");
    rs.style.setProperty("--kb", kb + "px");
    // Only while typing: pinch zoom also moves the visual viewport.
    const typing = !!document.activeElement?.matches?.("input, textarea, select, [contenteditable]");
    const on = typing && (vv.offsetTop > 0 || kb > 0);
    rs.classList.toggle("kb", on);
    if (!typing && kb === 0) document.querySelectorAll(".kb-pad").forEach((b) => b.classList.remove("kb-pad"));
  };
  vv.addEventListener("resize", fit);
  vv.addEventListener("scroll", fit);
  fit();
}
// iPhone app: WebKit no longer scrolls a focused field into view, so glide it above where the
// keyboard is going, alongside the keyboard. Only as far as
// keeps the field's top in its scroller; in a note, it's the caret that has to show.
function revealFocused(kb) {
  const el = document.activeElement;
  if (!kb || !el?.matches?.("input, textarea, select, [contenteditable]") || el.classList.contains("focus-proxy")) return;
  const box = el.closest(".sh-b") || el.closest("#main");
  if (!box) return;
  let r = el.getBoundingClientRect();
  if (el.isContentEditable) {
    const s = getSelection();
    const c = s.rangeCount && el.contains(s.anchorNode) ? s.getRangeAt(0).getBoundingClientRect() : null;
    if (c?.height) r = c;
  }
  const below = el.matches("input") ? 48 : 16; // 48: the hint under a date field
  const need = Math.min(r.bottom + below - (innerHeight - kb), r.top - (box.getBoundingClientRect().top + 12));
  if (need <= 0) return;
  if (box.classList.contains("sh-b")) box.classList.add("kb-pad"); // room to scroll the field up (a short sheet is capped above the keyboard)
  glideScroll(box, box.scrollTop + need, 250);
}
// Pull a sheet down by its header to dismiss it.
{
  const sh = $("#sheet");
  let d = null;
  sh.addEventListener("pointerdown", (e) => {
    if (!e.target.closest(".sh-h") || e.target.closest("button, input, select, textarea") || e.pointerType === "mouse") return;
    d = { y0: e.clientY, t0: performance.now(), dy: 0 };
    sh.style.transition = "none";
  });
  addEventListener("pointermove", (e) => {
    if (!d) return;
    d.dy = Math.max(0, e.clientY - d.y0);
    sh.style.transform = `translateY(${d.dy}px)`;
    $("#scrim").style.opacity = String(Math.max(0, 1 - d.dy / 400));
  }, { passive: true });
  const end = () => {
    if (!d) return;
    const fast = d.dy / Math.max(1, performance.now() - d.t0) > 0.6;
    const close = d.dy > 120 || (fast && d.dy > 30);
    d = null;
    sh.style.transition = "";
    sh.style.transform = "";
    $("#scrim").style.opacity = "";
    if (close) closeSheet();
  };
  addEventListener("pointerup", end);
  addEventListener("pointercancel", end);
}
addEventListener("keydown", (e) => {
  if (e.key !== "Escape") return;
  if ($("#sheet").classList.contains("on") || !$("#dock").hidden) return closeSheet();
  if (sel.on) return exitSelect();
  markCurrent(null);
});
// Android back button: close a sheet or leave selection like Escape, else go back, else leave.
if (ANDROID) plugin("App")?.addListener("backButton", ({ canGoBack }) => {
  if ($("#sheet").classList.contains("on") || !$("#dock").hidden) return closeSheet();
  if (sel.on) return exitSelect();
  if (canGoBack) history.back();
  else plugin("App").exitApp();
});

const sheetHead = (title, right = "") =>
  `<div class="sh-h"><h2>${esc(title)}</h2>${right}<button class="hbtn" data-close aria-label="Close">${icon("close")}</button></div>`;
$("#sheet").addEventListener("click", (e) => { if (e.target.closest("[data-close]")) closeSheet(); });

function menuSheet(title, items) {
  const sh = openSheet(`${title ? sheetHead(title) : ""}<div class="sh-b menu">${items.map((it, i) => `<button class="mi${it.warn ? " warn" : ""}${it.on ? " on" : ""}" data-i="${i}">${it.html ? it.label : esc(it.label)}${it.on ? " ✓" : ""}</button>`).join("")}</div>`);
  sh.querySelector(".menu").onclick = (e) => {
    const b = e.target.closest("[data-i]");
    if (!b) return;
    const it = items[+b.dataset.i];
    closeSheet();
    if (it.fn) setTimeout(() => it.fn(), 260);
  };
}

function promptSheet(title, placeholder, fn, value = "") {
  const sh = openSheet(`${sheetHead(title)}<div class="sh-b"><form><input name="v" placeholder="${esc(placeholder)}" value="${esc(value)}" autocomplete="off" enterkeyhint="done"><div class="actions"><button class="btn pri">Save</button></div></form></div>`);
  const inp = sh.querySelector("input");
  focusAfterSlide(sh, inp);
  sh.querySelector("form").onsubmit = (e) => { e.preventDefault(); const v = inp.value.trim(); if (v) { closeSheet(); fn(v); } };
}

// Destination picker: Inbox, projects, action groups.
async function pickDestination(title, currentId, fn, { allowInbox = true } = {}) {
  const sh = openSheet(`${sheetHead(title)}<div class="searchbar"><input type="search" placeholder="Find project or action" autocomplete="off"></div><div class="sh-b menu plist"></div>`, { full: true });
  const list = sh.querySelector(".plist");
  const inp = sh.querySelector("input");
  const draw = async () => {
    const d = await rpc("destinations", { q: inp.value });
    list.innerHTML = (allowInbox && !inp.value ? `<button class="mi${currentId === null ? " on" : ""}" data-id="">${icon("inbox")} Inbox</button>` : "") +
      d.map((x) => `<button class="mi${x.id === currentId ? " on" : ""}" data-id="${esc(x.id)}">${icon(x.ip ? "projects" : "chev")}<span>${esc(x.name)}</span>${x.ip ? "" : `<small>${esc(x.p)}</small>`}</button>`).join("") ||
      `<div class="empty">Nothing matches</div>`;
  };
  inp.addEventListener("input", draw);
  list.onclick = (e) => {
    const b = e.target.closest("[data-id]");
    if (!b) return;
    closeSheet();
    fn(b.dataset.id || null);
  };
  draw();
}

async function pickTags(selected, fn, title = "Tags") {
  const chosen = [...selected];
  const sh = openSheet(`${sheetHead(title, '<button class="hbtn txt" data-done>Done</button>')}<div class="searchbar"><input placeholder="Filter or create tag" autocomplete="off"></div><div class="sh-b menu plist"></div>`, { full: true });
  const list = sh.querySelector(".plist");
  const inp = sh.querySelector("input");
  let tags = (await rpc("tags")).tags;
  const depth = (t) => { let d = 0, p = t.parent; while (p && d < 8) { d++; p = tags.find((x) => x.id === p)?.parent; } return d; };
  const draw = () => {
    const q = inp.value.trim().toLowerCase();
    const shown = tags.filter((t) => !q || t.name.toLowerCase().includes(q));
    list.innerHTML = shown.map((t) => `<button class="mi${chosen.includes(t.id) ? " on" : ""}" data-id="${esc(t.id)}" style="--dp:${q ? 0 : depth(t)}">${chosen.includes(t.id) ? "☑" : "☐"} ${esc(t.name)}${t.status !== "active" ? `<small>${t.status}</small>` : ""}</button>`).join("") +
      (q && !tags.some((t) => t.name.toLowerCase() === q) ? `<button class="mi" data-new="1" style="color:var(--blue)">${icon("plus")} Create “${esc(inp.value.trim())}”</button>` : "");
  };
  inp.addEventListener("input", draw);
  list.onclick = async (e) => {
    const b = e.target.closest("[data-id],[data-new]");
    if (!b) return;
    if (b.dataset.new) {
      const r = await rpc("tag.create", { name: inp.value.trim() });
      chosen.push(r.id);
      tags = (await rpc("tags")).tags;
      inp.value = "";
    } else {
      const i = chosen.indexOf(b.dataset.id);
      i >= 0 ? chosen.splice(i, 1) : chosen.push(b.dataset.id);
    }
    draw();
  };
  sh.querySelector("[data-done]").onclick = () => { closeSheet(); fn(chosen); };
  draw();
}

// ------------------------------------------------------------------ quick entry
function quickEntry(ctx = current?.ctx?.() || {}) {
  const isProject = !!ctx.newProject;
  let tzQ = ctx.tz ?? null; // the destination project's time zone (refreshed when the project is known)
  const fD = (ms, o = {}) => fmtDate(ms, { ...o, tz: tzQ });
  const fF = (ms) => fmtFull(ms, tzQ);
  const pD = (a) => rpc("parseDate", { ...a, text: stripTz(a.text, tzQ), tz: tzQ });
  const state = { name: "", flagged: !!ctx.flagged, tags: ctx.tags || [], parent: ctx.parent ?? null, due: ctx.due ?? null, defer: null };
  const sh = openSheet(`${sheetHead(isProject ? "New Project" : "New Action")}
    <div class="sh-b">
      <div class="qe-row"><div class="qe-hl-wrap"><div class="qe-hl" aria-hidden="true"></div><textarea rows="1" placeholder="${isProject ? "Project name" : "What needs doing?  Try: Call Sam fri 2pm #Phone !"}" enterkeyhint="done"></textarea></div></div>
      ${isProject ? "" : `<div class="qe-parsed" id="qe-parsed"></div>`}
      <div class="chips" id="qe-chips"></div>
      <div class="fld" style="margin-top:12px"><input id="qe-date" placeholder="Due: tom, fri 3pm, +2d…" autocomplete="off"><div class="hint" id="qe-hint"></div></div>
      ${isProject ? `<div class="seg" style="margin:0 0 12px" id="qe-type"><button class="on" data-t="parallel">Parallel</button><button data-t="seq">Sequential</button><button data-t="single">Single Actions</button></div>` : ""}
      <div class="actions"><button class="btn" id="qe-more">Save &amp; New</button><button class="btn pri" id="qe-save">Save</button></div>
    </div>`);
  const ta = sh.querySelector("textarea");
  const hl = sh.querySelector(".qe-hl");
  focusAfterSlide(sh, ta);
  // Natural-language entry (actions): highlight what's understood, list it under the field.
  let parsed = null, parseSeq = 0;
  const drawParse = () => {
    const text = ta.value;
    let html = "", at = 0;
    for (const sp of parsed?.spans || []) {
      if (sp.s < at) continue;
      html += esc(text.slice(at, sp.s)) + `<mark class="k-${sp.kind}">${esc(text.slice(sp.s, sp.e))}</mark>`;
      at = sp.e;
    }
    hl.innerHTML = html + esc(text.slice(at)) + "\n";
    hl.scrollTop = ta.scrollTop;
    const box = sh.querySelector("#qe-parsed");
    if (!box) return;
    const p = parsed, bits = [];
    if (p) {
      if (p.project) bits.push(`<span class="k-project">${esc(p.project.name)}</span>`);
      for (const t of p.tags) bits.push(`<span class="k-tag">${esc(t.name)}${t.new ? " (new)" : ""}</span>`);
      if (p.due) bits.push(`<span class="k-due">Due ${esc(fmtFull(p.due, p.tz))}</span>`);
      if (p.defer) bits.push(`<span class="k-defer">Defer ${esc(fmtFull(p.defer, p.tz))}</span>`);
      if (p.planned) bits.push(`<span class="k-planned">Plan ${esc(fmtFull(p.planned, p.tz))}</span>`);
      if (p.flagged) bits.push(`<span class="k-flag">⚑ Flagged</span>`);
      if (p.est) bits.push(`<span class="k-est">${p.est >= 60 ? Math.floor(p.est / 60) + "h" + (p.est % 60 ? " " + (p.est % 60) + "m" : "") : p.est + "m"}</span>`);
      if (p.note) bits.push(`<span class="k-note">Note</span>`);
    }
    box.innerHTML = bits.join("");
    box.classList.toggle("on", bits.length > 0);
  };
  const reparse = async () => {
    if (isProject) return drawParse();
    const seq = ++parseSeq;
    const text = ta.value;
    const r = text.trim() ? await rpc("quick.parse", { text, dueHour: settings["due.hour"], deferHour: settings["defer.hour"], project: state.parent }).catch(() => null) : null;
    if (seq !== parseSeq) return;
    parsed = r && r.spans.length ? r : null;
    drawParse();
  };
  ta.addEventListener("input", () => { ta.style.height = "auto"; ta.style.height = ta.scrollHeight + "px"; drawParse(); reparse(); });
  ta.addEventListener("scroll", () => { hl.scrollTop = ta.scrollTop; });
  let ptype = "parallel";
  sh.querySelector("#qe-type")?.addEventListener("click", (e) => {
    const b = e.target.closest("[data-t]");
    if (!b) return;
    ptype = b.dataset.t;
    sh.querySelectorAll("#qe-type button").forEach((x) => x.classList.toggle("on", x === b));
  });
  let parentName = null;
  const chips = async () => {
    if (state.parent && parentName === null) {
      const pt = await rpc("task", { id: state.parent }).catch(() => ({}));
      parentName = pt.name || "";
      tzQ = pt.tz || null;
    } else if (!state.parent) tzQ = null;
    const tagNames = state.tags.length ? (await rpc("tags")).tags.filter((t) => state.tags.includes(t.id)).map((t) => t.name) : [];
    sh.querySelector("#qe-chips").innerHTML = (isProject ? "" : `<button class="chip" data-c="proj">${esc(state.parent ? parentName : "Inbox")}</button>`) +
      `<button class="chip ${state.tags.length ? "tag" : ""}" data-c="tags">${tagNames.length ? esc(tagNames.join(", ")) : "+ Tags"}</button>` +
      `<button class="chip ${state.flagged ? "on" : ""}" data-c="flag">⚑ Flag</button>` +
      `<button class="chip" data-c="defer">${state.defer ? "Defer " + esc(fD(state.defer)) : "+ Defer"}</button>`;
  };
  chips();
  sh.querySelector("#qe-chips").onclick = (e) => {
    const c = e.target.closest("[data-c]")?.dataset.c;
    if (c === "flag") { state.flagged = !state.flagged; chips(); }
    // Nested pickers reuse the sheet; reopen quick entry afterwards with the state preserved.
    const reopen = () => setTimeout(() => { quickEntry({ ...ctx, ...state, _name: ta.value }); }, 260);
    if (c === "proj") { const name = ta.value; pickDestination("Project", state.parent, (d) => { state.parent = d; reopen(); }); state._name = name; }
    if (c === "tags") pickTags(state.tags, (t) => { state.tags = t; reopen(); });
    if (c === "defer") promptSheet("Defer until", "tom, mon, +3d…", async (txt) => { state.defer = await pD({ text: txt, defaultTime: [settings["defer.hour"], 0] }); reopen(); });
  };
  if (ctx._name) { ta.value = ctx._name; reparse(); }
  const dateInp = sh.querySelector("#qe-date");
  if (state.due) { dateInp.value = fD(state.due); sh.querySelector("#qe-hint").textContent = fF(state.due); }
  dateInp.addEventListener("input", async () => {
    const v = dateInp.value.trim();
    const h = sh.querySelector("#qe-hint");
    if (!v) { state.due = null; h.textContent = ""; return; }
    const ms = await pD({ text: v, defaultTime: [settings["due.hour"], 0] });
    state.due = ms;
    h.className = "hint " + (ms ? "ok" : "bad");
    h.textContent = ms ? "Due " + fF(ms) : "Not a date I understand";
  });
  const save = async (again) => {
    const name = ta.value.trim();
    if (!name) return ta.focus();
    if (isProject) {
      await mutate("project.create", { name, tags: state.tags, flagged: state.flagged, due: state.due, defer: state.defer, seq: ptype === "seq", singleton: ptype === "single", folder: ctx.folder || null });
    } else {
      const p = parsed;
      const tags = [...state.tags];
      for (const t of p?.tags || []) {
        const id = t.id || (await mutate("tag.create", { name: t.name }, { quiet: true })).id;
        if (id && !tags.includes(id)) tags.push(id);
      }
      await mutate("task.create", {
        name: (p?.name || name).trim() || name, parent: p?.project?.id || state.parent, tags,
        flagged: state.flagged || !!p?.flagged, due: p?.due ?? state.due, defer: p?.defer ?? state.defer,
        planned: p?.planned ?? null, est: p?.est ?? null, note: p?.note || "",
      }).then((r) => { if (p?.lo != null) return rpc("planning.set", { id: r.id, lo: p.lo, hi: p.hi }); });
    }
    parsed = null;
    if (again) { ta.value = ""; drawParse(); ta.focus(); toast("Saved"); } else closeSheet();
  };
  sh.querySelector("#qe-save").onclick = () => save(false);
  sh.querySelector("#qe-more").onclick = () => save(true);
  ta.addEventListener("keydown", (e) => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); save(false); } });
}
$("#fab").onclick = () => {
  if (nav.route[0] === "projects") return quickEntry({ newProject: true });
  quickEntry();
};

// ------------------------------------------------------------------ inspector
const REPEAT_PRESETS = [
  ["", "Never"],
  ["FREQ=DAILY", "Daily"],
  ["FREQ=WEEKLY", "Weekly"],
  ["FREQ=WEEKLY;INTERVAL=2", "Every 2 weeks"],
  ["FREQ=MONTHLY", "Monthly"],
  ["FREQ=YEARLY", "Yearly"],
  ["custom", "Custom…"],
];
const WD = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"];

const COMMON_TZ = ["UTC", "America/Los_Angeles", "America/Denver", "America/Chicago", "America/New_York", "Europe/London", "Europe/Paris", "Europe/Berlin", "Asia/Kolkata", "Asia/Shanghai", "Asia/Seoul", "Asia/Tokyo", "Australia/Sydney", "Pacific/Auckland"];
function tzOptions(cur) {
  let zones = typeof Intl.supportedValuesOf === "function" ? Intl.supportedValuesOf("timeZone") : COMMON_TZ;
  if (cur && !zones.includes(cur)) zones = [cur, ...zones];
  return `<option value="">Device time (${esc(tzCity(DEVICE_TZ))})</option>` +
    zones.map((z) => `<option value="${esc(z)}" ${z === cur ? "selected" : ""}>${esc(z.replace(/_/g, " "))}</option>`).join("");
}

// An item's details are fetched when the finger (or mouse button) goes down on its row, so
// they're usually ready by the time it lifts; any change since then (refresh) discards them.
main.addEventListener("pointerdown", (e) => {
  const row = e.target.closest(".row[data-id]:not([data-ip])");
  if (!row || sel.on || e.target.closest("button, .grip")) return;
  const id = row.dataset.id;
  if (inspPre?.id === id) return;
  inspPre = { id, p: rpc("task", { id }) };
  inspPre.p.catch(() => {});
}, { passive: true });
async function openInspector(id) {
  let t;
  const pre = inspPre?.id === id ? inspPre.p : null;
  inspPre = null;
  try { t = await (pre || rpc("task", { id })); } catch (err) { return toast(err.message, null, null, true); }
  const w0 = writeSeq; // edits here save without redrawing the list; closing redraws if any were made
  markCurrent(id);
  const isP = t.is_project;
  // Dates show and parse in the project's time zone, if it has one.
  const fD = (ms, o = {}) => fmtDate(ms, { ...o, tz: t.tz });
  const fF = (ms) => fmtFull(ms, t.tz);
  const pD = (a) => rpc("parseDate", { ...a, text: stripTz(a.text, t.tz), tz: t.tz });
  const dateField = (key, label, val, hour) => `
    <div class="fld"><label>${label}</label>
      <input data-date="${key}" data-hour="${hour}" placeholder="None" value="${esc(val != null ? fD(val) : "")}" autocomplete="off">
      <div class="hint" data-hint="${key}">${val != null ? esc(fF(val)) : ""}</div>
      <div class="chips">
        <button class="chip" data-quick="${key}" data-v="today">Today</button><button class="chip" data-quick="${key}" data-v="tom">Tomorrow</button>
        <button class="chip" data-quick="${key}" data-v="+1w">Next week</button><button class="chip" data-quick="${key}" data-v="">Clear</button>
      </div></div>`;
  const rr = t.rrule || "";
  const preset = REPEAT_PRESETS.some(([v]) => v === rr) ? rr : "custom";
  const sh = openSheet(`${sheetHead(isP ? "Project" : t.children ? "Action Group" : "Action", `<button class="hbtn" data-act="imore" aria-label="More">${icon("more")}</button>`)}
  <div class="sh-b" id="insp">
    <div class="fld"><textarea class="nameinput" data-f="name" rows="1" placeholder="Name">${esc(t.name)}</textarea></div>
    <div class="toggle"><span>Flagged</span><button class="sw flag ${t.flagged ? "on" : ""}" data-sw="flagged" aria-label="Flagged"></button></div>
    ${isP ? `
      <div class="fld"><label>Status</label><div class="seg" style="margin:0" data-seg="pstatus">${[["active", "Active"], ["inactive", "On Hold"], ["done", "Completed"], ["dropped", "Dropped"]].map(([v, l]) => `<button data-v="${v}" class="${(t.pstatus || "active") === v ? "on" : ""}">${l}</button>`).join("")}</div></div>
      <div class="fld"><label>Type</label><div class="seg" style="margin:0" data-seg="ptype">${[["parallel", "Parallel"], ["seq", "Sequential"], ["single", "Single Actions"]].map(([v, l]) => `<button data-v="${v}" class="${(t.singleton ? "single" : t.seq ? "seq" : "parallel") === v ? "on" : ""}">${l}</button>`).join("")}</div></div>
      <div class="fld"><label>Folder</label><button class="pick" data-pick="folder"><span class="v ${t.folder_name ? "" : "none"}">${esc(t.folder_name || "None")}</span>${icon("chev")}</button></div>
    ` : `
      <div class="fld"><label>Project</label><button class="pick" data-pick="project"><span class="v ${t.parent ? "" : "none"}">${esc(t.parent_name || (t.inbox ? "Inbox" : "None"))}</span>${icon("chev")}</button></div>
    `}
    <div class="fld"><label>Tags</label><button class="pick" data-pick="tags"><span class="v ${t.tags.length ? "" : "none"}">${esc(t.tags.map((x) => x.name).join(", ") || "None")}</span>${icon("chev")}</button></div>
    <div class="grid2">${dateField("defer", "Defer until", t.defer, settings["defer.hour"])}${dateField("due", "Due", t.due, settings["due.hour"])}</div>
    ${dateField("planned", "Planned", t.planned, 9)}
    ${t.eff_due != null && t.due == null ? `<div class="hint" style="margin:-8px 2px 12px;font:12px var(--mono);color:var(--dim)">Inherits due ${esc(fF(t.eff_due))}</div>` : ""}
    <div class="fld"><label>Alerts</label><div class="chips alerts" data-alerts>${alertsHTML(t)}</div></div>
    <div class="grid2">
      <div class="fld"><label>Estimate (min)</label><input data-f="est" inputmode="numeric" pattern="[0-9]*" placeholder="None" value="${t.est ?? ""}"></div>
      <div class="fld"><label>Repeat</label><select data-repeat>${REPEAT_PRESETS.map(([v, l]) => `<option value="${v}" ${v === preset ? "selected" : ""}>${l}</option>`).join("")}</select></div>
    </div>
    <div id="rep-extra"></div>
    ${t.children || isP ? "" : `<div class="fld"><label>Planning</label><div class="plan-box" data-planbox><div class="hint">Loading…</div></div></div>`}
    ${!isP && t.children ? `<div class="toggle"><span>Sequential</span><button class="sw ${t.seq ? "on" : ""}" data-sw="seq"></button></div>` : ""}
    ${t.children || isP ? `<div class="toggle"><span>Complete with last action</span><button class="sw ${t.cbc ? "on" : ""}" data-sw="cbc"></button></div>` : ""}
    ${isP ? `<div class="grid2"><div class="fld"><label>Review every</label><input data-f="review_every" value="${esc((t.review_every || "1w").replace(/^[@~]/, ""))}" placeholder="1w"></div>
       <div class="fld"><label>Next review</label><input data-date="next_review" data-hour="9" value="${esc(t.next_review != null ? fD(t.next_review, { time: false }) : "")}" placeholder="None"><div class="hint" data-hint="next_review"></div></div></div>
       <div class="fld"><label>Time zone</label><select data-tz>${tzOptions(t.tz)}</select>
         <div class="hint">Dates in this project show, and are typed, in this zone. Times stay exact moments, so they sync correctly everywhere.</div></div>` : ""}
    ${isP ? "" : `<div class="fld"><label>Subtasks</label><div class="subs" data-subs>${t.children ? '<div class="hint">Loading…</div>' : ""}</div>
      <button class="chip" data-a="sub">+ Add subtask</button></div>`}
    ${noteFieldHTML(t)}
    <div class="fld"><label>Attachments</label><div class="atts" data-atts>${attsHTML(t.attachments)}</div>
      <label class="chip">+ Add file<input type="file" multiple hidden data-attfile></label></div>
    <div class="actions">
      ${t.completed ? `<button class="btn" data-a="uncomplete">Mark Incomplete</button>` : `<button class="btn ok" data-a="complete">Complete</button>`}
      ${t.dropped || t.pstatus === "dropped" ? `<button class="btn" data-a="undrop">Reactivate</button>` : `<button class="btn" data-a="drop">Drop</button>`}
      ${isP ? `<button class="btn" data-a="open">Open Project</button>` : ""}
      ${t.children && !isP ? `<button class="btn" data-a="open">Open Group</button>` : ""}
      ${isP ? `<button class="btn" data-a="sub">Add Action</button>` : ""}
    </div>
    <div class="meta-line">Added ${esc(fF(t.added))}<br>Modified ${esc(fF(t.modified))}${t.completed ? `<br>Completed ${esc(fF(t.completed))}` : ""}${t.blocked ? "<br>Blocked (sequential, on hold, tag on hold, or waiting on another item)" : ""}${t.last_review ? `<br>Last reviewed ${esc(fF(t.last_review))}` : ""}</div>
  </div>`, { full: true, dock: true, onClose: () => { if (writeSeq !== w0) refresh(); } });

  const patch = (p) => rpc("task.update", { id, patch: p }).then(() => { scheduleSync(); Object.assign(t, p); }).catch((err) => toast(err.message, null, null, true));
  const insp = sh.querySelector("#insp");
  noteEditor(insp.querySelector(".rte"), t, (rich) => patch({ rich }).then(() => { t.note = rich.map((p) => p.r.map((r) => r.t).join("")).join("\n"); refresh(); }));
  wireAttachments(insp, t);
  wireAlerts(insp, t, pD, fF);
  wirePlanning(insp, t);
  const subsEl = insp.querySelector("[data-subs]");
  if (subsEl && t.children) {
    rpc("list", { view: "task", id, show: "all" }).then((d) => {
      const rows = d.groups.flatMap((g) => g.rows).filter((r) => r.id !== id);
      const base = Math.min(...rows.map((r) => r.dp || 0));
      const now = Date.now();
      subsEl.innerHTML = rows.map((r) => rowHTML(r, now, { indent: true, base, hideProject: true })).join("");
    }).catch(() => (subsEl.innerHTML = ""));
    subsEl.addEventListener("click", async (e) => {
      const row = e.target.closest(".row");
      if (!row) return;
      e.stopPropagation();
      if (e.target.closest('[data-act="chk"]')) {
        const done = !row.classList.contains("s-x");
        row.classList.toggle("s-x", done);
        await mutate("task.complete", { id: row.dataset.id, done }, { undo: done ? "Completed" : "Marked incomplete" });
        return;
      }
      openInspector(row.dataset.id);
    });
  }
  const tzSel = insp.querySelector("[data-tz]");
  if (tzSel) tzSel.onchange = async () => {
    await rpc("project.setTimeZone", { id, tz: tzSel.value || null });
    scheduleSync();
    refresh();
    toast(tzSel.value ? `Showing ${t.name} in ${tzCity(tzSel.value)} time` : `${t.name} uses device time`);
    openInspector(id);
  };
  const nameTa = insp.querySelector('[data-f="name"]');
  const grow = () => { nameTa.style.height = "auto"; nameTa.style.height = nameTa.scrollHeight + "px"; };
  grow();
  nameTa.addEventListener("input", grow);
  nameTa.addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); nameTa.blur(); } });
  insp.querySelectorAll("[data-f]").forEach((el) => el.addEventListener("change", () => {
    const f = el.dataset.f;
    let v = el.value;
    if (f === "est") v = v.trim() ? Math.max(0, parseInt(v, 10) || 0) : null;
    if (f === "review_every") v = v.trim() || "1w";
    patch({ [f]: v });
  }));
  // Natural-language dates with live preview; commit on change/blur.
  const parsed = {};
  insp.querySelectorAll("[data-date]").forEach((el) => {
    const key = el.dataset.date;
    const hint = insp.querySelector(`[data-hint="${key}"]`);
    el.addEventListener("input", async () => {
      const v = el.value.trim();
      if (!v) { parsed[key] = null; hint.textContent = ""; return; }
      const ms = await pD({ text: v, defaultTime: [+el.dataset.hour, 0] });
      parsed[key] = ms;
      hint.className = "hint " + (ms ? "ok" : "bad");
      hint.textContent = ms ? fF(ms) : "Not a date I understand";
    });
    el.addEventListener("change", () => {
      const v = el.value.trim();
      if (v && !parsed[key]) return;
      const ms = v ? parsed[key] : null;
      patch({ [key]: ms });
      el.value = ms != null ? fD(ms) : "";
      hint.className = "hint";
      hint.textContent = ms != null ? fF(ms) : "";
    });
  });
  insp.addEventListener("click", async (e) => {
    const q = e.target.closest("[data-quick]");
    if (q) {
      const key = q.dataset.quick;
      const el = insp.querySelector(`[data-date="${key}"]`);
      const ms = q.dataset.v ? await pD({ text: q.dataset.v, defaultTime: [+el.dataset.hour, 0] }) : null;
      patch({ [key]: ms });
      el.value = ms != null ? fD(ms) : "";
      insp.querySelector(`[data-hint="${key}"]`).textContent = ms != null ? fF(ms) : "";
      return;
    }
    const swb = e.target.closest("[data-sw]");
    if (swb) {
      const on = !swb.classList.contains("on");
      swb.classList.toggle("on", on);
      patch({ [swb.dataset.sw]: on });
      return;
    }
    const segb = e.target.closest("[data-seg] [data-v]");
    if (segb) {
      const seg = segb.parentElement.dataset.seg;
      segb.parentElement.querySelectorAll("button").forEach((b) => b.classList.toggle("on", b === segb));
      const v = segb.dataset.v;
      if (seg === "pstatus") {
        if (v === "done") await rpc("task.complete", { id, done: true });
        else if (v === "dropped") await rpc("task.drop", { id, dropped: true });
        else {
          if (t.completed) await rpc("task.complete", { id, done: false });
          if (t.dropped) await rpc("task.drop", { id, dropped: false });
          await rpc("task.update", { id, patch: { pstatus: v } });
        }
        scheduleSync();
      }
      if (seg === "ptype") patch({ seq: v === "seq", singleton: v === "single" });
      return;
    }
    const pk = e.target.closest("[data-pick]")?.dataset.pick;
    if (pk === "project") pickDestination("Move to", t.parent, async (dest) => { await mutate("task.move", { ids: [id], parent: dest }); openInspector(id); });
    if (pk === "tags") pickTags(t.tags.map((x) => x.id), async (tags) => { await mutate("task.setTags", { id, tags }); openInspector(id); });
    if (pk === "folder") {
      const d = await rpc("projects", {});
      menuSheet("Folder", [{ label: "None", fn: async () => { await mutate("project.move", { id, folder: null }); openInspector(id); } },
        ...d.folders.map((f) => ({ label: f.name, on: f.id === t.folder, fn: async () => { await mutate("project.move", { id, folder: f.id }); openInspector(id); } }))]);
    }
    const a = e.target.closest("[data-a]")?.dataset.a;
    if (a === "complete") {
      closeSheet();
      const row = main.querySelector(`.row[data-id="${CSS.escape(id)}"]`);
      row && !row.classList.contains("s-x") ? setTimeout(() => completeRow(row), 180) : mutate("task.complete", { id, done: true }, { undo: "Completed" });
    }
    if (a === "uncomplete") { await mutate("task.complete", { id, done: false }); openInspector(id); }
    if (a === "drop") { closeSheet(); mutate("task.drop", { id, dropped: true }, { undo: "Dropped" }); }
    if (a === "undrop") { await mutate("task.drop", { id, dropped: false }); openInspector(id); }
    if (a === "open") { closeSheet(); go("list", isP ? "project" : "task", id); }
    if (a === "sub") { if (collapsed.has(id)) toggleCollapsed(id, true); closeSheet(); setTimeout(() => quickEntry({ parent: id, tz: t.tz }), 260); }
  });
  // Repeat editor
  const repSel = insp.querySelector("[data-repeat]");
  const repExtra = insp.querySelector("#rep-extra");
  const drawRep = () => {
    const v = repSel.value;
    if (!v) { repExtra.innerHTML = ""; return; }
    const cur = t.rrule || v;
    const byday = (/BYDAY=([^;]+)/.exec(cur)?.[1] || "").split(",").filter(Boolean);
    repExtra.innerHTML = `
      ${v === "custom" ? `<div class="fld"><label>Rule (RRULE)</label><input data-rrule value="${esc(t.rrule || "FREQ=WEEKLY;BYDAY=MO,WE,FR")}" autocomplete="off" autocapitalize="characters"></div>` : ""}
      ${/WEEKLY/.test(v === "custom" ? cur : v) ? `<div class="fld"><label>On days</label><div class="days">${WD.map((d) => `<button data-wd="${d}" class="${byday.includes(d) ? "on" : ""}">${d[0]}${d[1].toLowerCase()}</button>`).join("")}</div></div>` : ""}
      <div class="fld"><label>Repeat from</label><select data-rmethod>
        <option value="fixed" ${(t.rmethod || "fixed") === "fixed" ? "selected" : ""}>Fixed schedule (due again on schedule)</option>
        <option value="due-after-completion" ${t.rmethod === "due-after-completion" ? "selected" : ""}>Due again after completion</option>
        <option value="start-after-completion" ${t.rmethod === "start-after-completion" ? "selected" : ""}>Defer again after completion</option>
      </select><div class="hint">${esc(t.repeat_text || "")}</div></div>`;
  };
  drawRep();
  const saveRule = async (rule) => {
    const method = repExtra.querySelector("[data-rmethod]")?.value || t.rmethod || "fixed";
    await patch({ rrule: rule || null, rmethod: rule ? method : null });
    t.rrule = rule || null;
    t.rmethod = rule ? method : null;
    if (rule && t.due == null && t.defer == null && t.planned == null) toast("Tip: repeating items need a due or defer date");
    if (rule) { t.repeat_text = await rpc("describeRepeat", { rrule: rule, method }); const h = repExtra.querySelector(".hint"); if (h) h.textContent = t.repeat_text; }
  };
  repSel.addEventListener("change", () => {
    const v = repSel.value;
    if (v !== "custom") { saveRule(v); t.rrule = v || null; }
    drawRep();
  });
  repExtra.addEventListener("change", (e) => {
    if (e.target.matches("[data-rrule]")) saveRule(e.target.value.trim().toUpperCase());
    if (e.target.matches("[data-rmethod]")) saveRule(t.rrule);
  });
  repExtra.addEventListener("click", (e) => {
    const b = e.target.closest("[data-wd]");
    if (!b) return;
    b.classList.toggle("on");
    const days = [...repExtra.querySelectorAll("[data-wd].on")].map((x) => x.dataset.wd);
    let rule = (t.rrule || repSel.value || "FREQ=WEEKLY").replace(/;?BYDAY=[^;]*/, "");
    if (days.length) rule += ";BYDAY=" + days.join(",");
    saveRule(rule);
    const ri = repExtra.querySelector("[data-rrule]");
    if (ri) ri.value = rule;
  });
  sh.querySelector('[data-act="imore"]').onclick = () => {
    const items = [];
    if (!isP) items.push({ label: "Convert to project", fn: () => mutate("task.toProject", { id }).then(() => toast("Converted to project")) });
    items.push({ label: "Copy link", fn: () => copyLink(id) });
    items.push({ label: "Duplicate", fn: async () => { const r = await mutate("task.create", { name: t.name, note: t.note, ...(t.rich ? { rich: t.rich } : {}), parent: t.parent, flagged: t.flagged, due: t.due, defer: t.defer, est: t.est, tags: t.tags.map((x) => x.id), after: id, copyAttachmentsFrom: id }); openInspector(r.id); } });
    items.push({ label: "History…", fn: () => setTimeout(() => historySheet(id), 260) });
    items.push({ label: "Delete", warn: true, fn: () => mutate("task.delete", { ids: [id] }, { undo: "Deleted" }) });
    menuSheet(null, items);
  };
}

// ------------------------------------------------------------------ custom alerts
// Extra reminders on an item, relative to its due date or at a fixed time. Shown by the
// in-app notifications (see checkReminders). Synced through WebDAV; not part of undo.
const ALERT_PRESETS = [[0, "At due time"], [15 * 60000, "15 minutes before"], [3600000, "1 hour before"], [DAY, "1 day before"]];
function fmtBefore(ms) {
  if (!ms) return "At due time";
  const u = ms % DAY === 0 ? [ms / DAY, "day"] : ms % 3600000 === 0 ? [ms / 3600000, "hour"] : [Math.round(ms / 60000), "minute"];
  return `${u[0]} ${u[1]}${u[0] === 1 ? "" : "s"} before due`;
}
// "30m", "2h", "1h 30m", "3d", "1w" → ms (null if not understood)
function parseOffset(text) {
  const re = /(\d+(?:\.\d+)?)\s*(m|mins?|minutes?|h|hrs?|hours?|d|days?|w|wks?|weeks?)\b/gi;
  const unit = { m: 60000, h: 3600000, d: DAY, w: 7 * DAY };
  let total = 0, any = false, m;
  while ((m = re.exec(text))) { total += parseFloat(m[1]) * unit[m[2][0].toLowerCase()]; any = true; }
  return any && text.replace(re, "").trim() === "" ? Math.round(total) : null;
}
function alertsHTML(t) {
  const due = t.due ?? t.eff_due;
  return (t.alerts || []).map((a, i) => {
    const label = a.before != null
      ? fmtBefore(a.before) + (due != null ? ` · ${fmtDate(due - a.before, { tz: t.tz })}` : " (no due date)")
      : fmtDate(a.at, { tz: t.tz });
    return `<span class="chip alert${a.at != null && a.at < Date.now() ? " past" : ""}">${icon("bell")}<span>${esc(label)}</span><button data-alert-rm="${i}" aria-label="Remove alert">×</button></span>`;
  }).join("") + `<button class="chip" data-alert-add>+ Add alert</button>`;
}
function wireAlerts(insp, t, pD, fF) {
  const box = insp.querySelector("[data-alerts]");
  if (!box) return;
  const save = async (list) => {
    try { t.alerts = await rpc("alerts.set", { id: t.id, alerts: list }); } catch (err) { return toast(err.message, null, null, true); }
    scheduleSync();
    if (!notifyOn() && list.length) toast("Alerts show as notifications: turn them on in Settings", "Settings", () => go("settings"));
  };
  box.onclick = async (e) => {
    const rm = e.target.closest("[data-alert-rm]");
    if (rm) {
      await save(t.alerts.filter((_, i) => i !== +rm.dataset.alertRm));
      box.innerHTML = alertsHTML(t);
      return;
    }
    if (!e.target.closest("[data-alert-add]")) return;
    const due = t.due ?? t.eff_due;
    const add = async (a) => { await save([...(t.alerts || []), a]); openInspector(t.id); };
    menuSheet("Add alert", [
      ...ALERT_PRESETS.map(([ms, label]) => ({ label: due != null ? `${label} (${fmtDate(due - ms, { tz: t.tz })})` : `${label} due`, fn: () => add({ before: ms }) })),
      { label: "Before due…", fn: () => promptSheet("Before due", "e.g. 30m, 2h, 3d", (v) => {
        const ms = parseOffset(v);
        ms == null ? toast("Try something like 30m, 2h or 1d", null, null, true) : add({ before: ms });
      }) },
      { label: "At a time…", fn: () => promptSheet("Alert at", "e.g. tomorrow 9am, fri 2pm", async (v) => {
        const ms = await pD({ text: v, defaultTime: [9, 0] });
        ms == null ? toast("Not a date I understand", null, null, true) : add({ at: ms });
      }) },
    ]);
  };
}

// ------------------------------------------------------------------ links
// Every item has a link (…/?open=<id>) that opens it in Focus; links to OmniFocus items
// (omnifocus:///task/<id>) open the same item here when it's in this database. ?add=…
// creates an action, like OmniFocus's omnifocus:///add.
const itemLink = (id) => `${location.origin}${location.pathname}?open=${encodeURIComponent(id)}`;
function itemLinkId(href) {
  const of = /^omnifocus:\/\/\/?task\/([^/?#]+)/i.exec(href || "");
  if (of) return decodeURIComponent(of[1]);
  try {
    const u = new URL(href, location.href);
    if (u.origin === location.origin && u.pathname === location.pathname) return u.searchParams.get("open");
  } catch {}
  return null;
}
async function copyText(text, msg) {
  try { await navigator.clipboard.writeText(text); toast(msg); }
  catch {
    const sh = openSheet(`${sheetHead("Copy")}<div class="sh-b"><textarea class="tp" readonly style="min-height:90px">${esc(text)}</textarea><div class="hint">Select all and copy.</div></div>`);
    const ta = sh.querySelector("textarea");
    setTimeout(() => { ta.focus(); ta.select(); }, 60);
  }
}
const copyLink = (id) => copyText(itemLink(id), "Link copied");
async function openLinked(id) {
  try { await rpc("task", { id }); } catch { return toast("That item isn't in this database", null, null, true); }
  openInspector(id);
}
document.addEventListener("click", (e) => {
  const a = e.target.closest("a[href]");
  if (!a || a.hasAttribute("download") || a.closest("[contenteditable=true]")) return;
  const id = itemLinkId(a.getAttribute("href"));
  if (!id) return;
  e.preventDefault();
  e.stopPropagation();
  openLinked(id);
}, true);

// ?add&name=…[&note=…&due=…&defer=…&planned=…&flagged=1&tags=A,B&project=…&estimate=30m&autosave=1]
async function addFromUrl(q) {
  const name = (q.get("name") || "").trim();
  if (!name) return toast("The add link has no name", null, null, true);
  const warn = [];
  const date = async (k, hour) => {
    const v = q.get(k);
    if (!v) return null;
    const ms = await rpc("parseDate", { text: v, defaultTime: [hour, 0] });
    if (ms == null) warn.push(`couldn't read ${k} “${v}”`);
    return ms;
  };
  const args = { name, note: q.get("note") || "", flagged: /^(1|true|yes)$/i.test(q.get("flagged") || q.get("flag") || ""),
    due: await date("due", settings["due.hour"]), defer: await date("defer", settings["defer.hour"]), planned: await date("planned", 9) };
  const est = q.get("estimate");
  if (est) { const ms = parseOffset(est) ?? (+est ? +est * 60000 : null); ms ? (args.est = Math.round(ms / 60000)) : warn.push(`couldn't read estimate “${est}”`); }
  let where = "Inbox";
  const pq = (q.get("project") || "").trim();
  if (pq) {
    const d = await rpc("destinations", { q: pq });
    const hit = d.find((x) => x.ip && x.name.toLowerCase() === pq.toLowerCase()) || d.find((x) => x.ip);
    if (hit) { args.parent = hit.id; where = hit.name; } else warn.push(`no project “${pq}”, adding to Inbox`);
  }
  const tq = (q.get("tags") || q.get("context") || "").split(",").map((x) => x.trim()).filter(Boolean);
  if (tq.length) {
    const all = (await rpc("tags")).tags;
    args.tags = [];
    for (const n of tq) {
      const hit = all.find((x) => x.name.toLowerCase() === n.toLowerCase());
      hit ? args.tags.push(hit.id) : warn.push(`no tag “${n}”`);
    }
  }
  const create = async () => {
    const r = await mutate("task.create", args, { undo: "Added" });
    toast(`Added to ${where}${warn.length ? " · " + warn.join(", ") : ""}`, "Open", () => openInspector(r.id));
  };
  if (/^(1|true|yes)$/i.test(q.get("autosave") || "")) return create();
  const row = (k, v) => (v ? `<dt>${k}</dt><dd>${esc(v)}</dd>` : "");
  const tagNames = tq.filter((n) => !warn.includes(`no tag “${n}”`)).join(", ");
  const sh = openSheet(`${sheetHead("Add action from link")}<div class="sh-b">
    <dl class="kv">${row("Name", name)}${row("Where", where)}${row("Due", args.due != null ? fmtFull(args.due) : "")}${row("Defer", args.defer != null ? fmtFull(args.defer) : "")}
      ${row("Planned", args.planned != null ? fmtFull(args.planned) : "")}${row("Tags", tagNames)}${row("Estimate", args.est ? fmtEst(args.est) : "")}${row("Flagged", args.flagged ? "Yes" : "")}${row("Note", args.note)}</dl>
    ${warn.length ? `<div class="hint" style="color:var(--red);margin-top:8px">${esc(warn.join("; "))}</div>` : ""}
    <div class="actions"><button class="btn" data-x>Cancel</button><button class="btn pri" data-ok>Add</button></div></div>`);
  sh.querySelector("[data-x]").onclick = () => closeSheet();
  sh.querySelector("[data-ok]").onclick = () => { closeSheet(); create(); };
}

// ------------------------------------------------------------------ CSV export
async function saveFile(name, text, type) {
  const file = new File([text], name, { type });
  if (matchMedia("(pointer: coarse)").matches && navigator.canShare?.({ files: [file] })) {
    try { return await navigator.share({ files: [file], title: name }); } catch (err) { if (err.name === "AbortError") return; }
  }
  const url = URL.createObjectURL(file);
  const a = Object.assign(document.createElement("a"), { href: url, download: name });
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 30000);
}
async function exportCsv(ids, title, all = false) {
  if (ids && !ids.length) return toast("Nothing to export");
  let r;
  try { r = await rpc("export.csv", { ids: ids || [], all }); } catch (err) { return toast(err.message, null, null, true); }
  const safe = (title || "Focus").replace(/[\\/:*?"<>|]+/g, " ").trim() || "Focus";
  await saveFile(`${safe} ${new Date().toISOString().slice(0, 10)}.csv`, "﻿" + r.text, "text/csv");
  toast(`Exported ${r.rows} row${r.rows === 1 ? "" : "s"}`);
}

// ------------------------------------------------------------------ attachments
// Files live in the worker's SQLite (bytes cross as transferred ArrayBuffers) and sync
// through WebDAV next to the database, encrypted with it. See crates/core/src/attach.rs.
const MAX_ATTACH = 50 * 1024 * 1024;
const fmtSize = (n) => (n < 1024 ? `${n} B` : n < 1048576 ? `${(n / 1024).toFixed(n < 10240 ? 1 : 0)} KB` : `${(n / 1048576).toFixed(1)} MB`);
const EXT_MIME = { pdf: "application/pdf", png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", gif: "image/gif", webp: "image/webp",
  heic: "image/heic", svg: "image/svg+xml", txt: "text/plain", md: "text/markdown", csv: "text/csv", json: "application/json",
  ics: "text/calendar", mp4: "video/mp4", mov: "video/quicktime", m4a: "audio/mp4", mp3: "audio/mpeg", wav: "audio/wav" };
const mimeOf = (a) => a.mime || EXT_MIME[(a.name.split(".").pop() || "").toLowerCase()] || "application/octet-stream";
const thumbs = new Map(); // attachment id → object URL (images only, kept for the session)

function attsHTML(list) {
  if (!list?.length) return "";
  return list.map((a) => {
    const img = mimeOf(a).startsWith("image/") && a.local;
    return `<button class="att-i" data-att="${esc(a.id)}">${img ? `<span class="th" data-thumb="${esc(a.id)}"></span>` : `<span class="th">${icon("file")}</span>`}` +
      `<span class="an"><b>${esc(a.name)}</b><small>${esc(fmtSize(a.size))}${a.local ? "" : " · syncing…"}</small></span></button>`;
  }).join("");
}

async function attachmentBlob(a) {
  const r = await rpc("attach.get", { id: a.id });
  return r.found ? new Blob([r.bytes], { type: mimeOf(a) }) : null;
}

async function fillThumbs(box, list) {
  for (const a of list || []) {
    const el = box.querySelector(`[data-thumb="${CSS.escape(a.id)}"]`);
    if (!el) continue;
    let url = thumbs.get(a.id);
    if (!url) {
      const b = await attachmentBlob(a).catch(() => null);
      if (!b) continue;
      url = URL.createObjectURL(b);
      thumbs.set(a.id, url);
    }
    el.style.backgroundImage = `url("${url}")`;
  }
}

async function addAttachments(task, files) {
  let n = 0;
  for (const f of files) {
    if (f.size > MAX_ATTACH) { toast(`${f.name} is over ${MAX_ATTACH / 1048576} MB`, null, null, true); continue; }
    const bytes = await f.arrayBuffer();
    const name = f.name && f.name !== "image.png" ? f.name : `Pasted ${new Date().toISOString().slice(0, 16).replace("T", " ")}.${(f.type.split("/")[1] || "bin").replace("jpeg", "jpg")}`;
    try {
      await rpc("attach.put", { meta: { task, name, mime: f.type }, bytes }, [bytes]);
      n++;
    } catch (err) { toast(err.message, null, null, true); }
  }
  if (n) { scheduleSync(); refresh(); toast(n === 1 ? "Attached" : `Attached ${n} files`); }
  return n;
}

// Inspector section: list, add (picker, paste, drop), open.
function wireAttachments(insp, t) {
  const box = insp.querySelector("[data-atts]");
  const redraw = async () => {
    t.attachments = await rpc("attachments", { task: t.id });
    box.innerHTML = attsHTML(t.attachments);
    fillThumbs(box, t.attachments);
  };
  fillThumbs(box, t.attachments);
  insp.querySelector("[data-attfile]").onchange = async (e) => {
    const files = [...e.target.files];
    e.target.value = "";
    if (await addAttachments(t.id, files)) redraw();
  };
  box.onclick = (e) => {
    const b = e.target.closest("[data-att]");
    if (!b) return;
    e.stopPropagation();
    const a = t.attachments.find((x) => x.id === b.dataset.att);
    if (a) openAttachment(a, t);
  };
  // Pasting a file or screenshot anywhere in the inspector (outside text fields) attaches it.
  insp.addEventListener("paste", async (e) => {
    const files = [...(e.clipboardData?.files || [])];
    if (!files.length) return;
    e.preventDefault();
    if (await addAttachments(t.id, files)) redraw();
  });
  insp.addEventListener("dragover", (e) => { if (e.dataTransfer?.types.includes("Files")) { e.preventDefault(); insp.classList.add("dropping"); } });
  insp.addEventListener("dragleave", (e) => { if (!insp.contains(e.relatedTarget)) insp.classList.remove("dropping"); });
  insp.addEventListener("drop", async (e) => {
    if (!e.dataTransfer?.files.length) return;
    e.preventDefault();
    insp.classList.remove("dropping");
    if (await addAttachments(t.id, [...e.dataTransfer.files])) redraw();
  });
}

async function openAttachment(a, t) {
  const blob = await attachmentBlob(a);
  if (!blob) return toast("This file hasn't downloaded to this device yet. Sync, then try again.");
  const url = URL.createObjectURL(blob);
  const m = mimeOf(a);
  const file = new File([blob], a.name, { type: m });
  const canShare = !!navigator.canShare?.({ files: [file] });
  let body;
  if (m.startsWith("image/")) body = `<img class="att-view" src="${url}" alt="${esc(a.name)}">`;
  else if (m === "application/pdf") body = `<iframe class="att-view pdf" src="${url}" title="${esc(a.name)}"></iframe>`;
  else if (m.startsWith("video/")) body = `<video class="att-view" src="${url}" controls playsinline></video>`;
  else if (m.startsWith("audio/")) body = `<audio src="${url}" controls style="width:100%"></audio>`;
  else if ((m.startsWith("text/") || m === "application/json") && a.size < 512 * 1024) body = `<pre class="att-text">${esc(await blob.text())}</pre>`;
  else body = `<div class="empty"><b>No preview</b>${esc(m)}</div>`;
  const sh = openSheet(`${sheetHead(a.name)}<div class="sh-b">${body}
    <div class="meta-line">${esc(fmtSize(a.size))} · added ${esc(fmtFull(a.added))}</div>
    <div class="actions">
      ${canShare ? `<button class="btn pri" data-aa="share">Share…</button>` : ""}
      <a class="btn${canShare ? "" : " pri"}" href="${url}" download="${esc(a.name)}">Save</a>
      ${desk.matches ? `<a class="btn" href="${url}" target="_blank" rel="noopener">Open in new tab</a>` : ""}
      <button class="btn" data-aa="rename">Rename</button>
      <button class="btn warn" data-aa="remove">Remove</button>
    </div></div>`, { full: true, onClose: () => { setTimeout(() => URL.revokeObjectURL(url), 60000); if (t) openInspector(t.id); } });
  sh.querySelector(".actions").onclick = async (e) => {
    const act = e.target.closest("[data-aa]")?.dataset.aa;
    if (act === "share") navigator.share({ files: [file], title: a.name }).catch(() => {});
    if (act === "rename") promptSheet("Rename", "File name", async (name) => {
      await rpc("attachment.rename", { id: a.id, name });
      scheduleSync();
      if (t) openInspector(t.id);
    }, a.name);
    if (act === "remove") menuSheet(`Remove ${a.name}?`, [{ label: "Remove attachment", warn: true, fn: async () => {
      await rpc("attachment.delete", { id: a.id });
      thumbs.delete(a.id);
      scheduleSync();
      refresh();
      toast("Attachment removed");
      if (t) openInspector(t.id);
    } }]);
  };
}

// ------------------------------------------------------------------ forecast tag
async function pickForecastTag() {
  const [d, prefs] = await Promise.all([rpc("tags"), rpc("prefs")]);
  const byId = new Map(d.tags.map((x) => [x.id, x]));
  const path = (x) => { const p = []; for (let c = x; c; c = byId.get(c.parent)) p.unshift(c.name); return p.join(" : "); };
  const cur = prefs.forecastTag || null;
  const set = async (v) => {
    await rpc("pref.set", { k: "forecastTag", v });
    scheduleSync();
    refresh();
    toast(v ? `Items tagged ${byId.get(v)?.name} show in Forecast today` : "Forecast tag cleared");
  };
  menuSheet("Forecast tag", [
    { label: "None", on: !cur, fn: () => set(null) },
    ...d.tags.filter((x) => x.status !== "dropped").map((x) => ({ label: path(x), on: x.id === cur, fn: () => set(x.id) })),
  ]);
}

// ------------------------------------------------------------------ TaskPaper
async function copyTaskPaper(ids) {
  if (!ids.length) return toast("Nothing to copy");
  let r;
  try { r = await rpc("taskpaper.export", { ids }); } catch (err) { return toast(err.message, null, null, true); }
  try {
    await navigator.clipboard.writeText(r.text);
    toast(`Copied ${r.items === 1 ? "as" : `${r.items} items as`} TaskPaper`);
  } catch {
    // No clipboard access (permissions, or the tap's gesture expired): show it to copy by hand.
    const sh = openSheet(`${sheetHead("TaskPaper")}<div class="sh-b"><textarea class="tp" readonly>${esc(r.text)}</textarea>
      <div class="hint">Select all and copy.</div></div>`, { full: true });
    const ta = sh.querySelector("textarea");
    setTimeout(() => { ta.focus(); ta.select(); }, 60);
  }
}

// target: { parent } (paste into a project/group) or {} (projects at top level, actions to the Inbox).
function pasteTaskPaper(target = {}, title = "Paste TaskPaper") {
  const into = target.parent ? "Actions go into this item; lines ending in “:” become action groups." :
    "Lines ending in “:” at the top become projects; other items go to the Inbox.";
  const sh = openSheet(`${sheetHead(title)}<div class="sh-b"><textarea class="tp" placeholder="Project:\n\t- Action @due(tomorrow 5pm) @tags(Errands)\n\t\tA note\n\t- Another @flagged @estimate(30m)"></textarea>
    <div class="hint">${esc(into)} Indent with tabs or spaces to nest.</div>
    <div class="actions">${navigator.clipboard?.readText ? `<button class="btn" data-tp="clip">Paste from clipboard</button>` : ""}<button class="btn pri" data-tp="go">Add</button></div></div>`, { full: true });
  const ta = sh.querySelector("textarea");
  focusAfterSlide(sh, ta);
  // Tab indents instead of leaving the field.
  ta.addEventListener("keydown", (e) => { if (e.key === "Tab") { e.preventDefault(); document.execCommand("insertText", false, "\t"); } });
  sh.querySelector(".actions").onclick = async (e) => {
    const b = e.target.closest("[data-tp]")?.dataset.tp;
    if (b === "clip") { try { ta.value = await navigator.clipboard.readText(); } catch { toast("Clipboard access was blocked; paste into the box instead"); } }
    if (b !== "go") return;
    if (!ta.value.trim()) return toast("Paste some text first");
    try {
      const r = await mutate("taskpaper.import", { text: ta.value, parent: target.parent || null, dueHour: settings["due.hour"], deferHour: settings["defer.hour"] });
      closeSheet();
      const parts = [];
      if (r.projects) parts.push(`${r.projects} project${r.projects === 1 ? "" : "s"}`);
      if (r.actions) parts.push(`${r.actions} action${r.actions === 1 ? "" : "s"}`);
      toast(`Added ${parts.join(" and ")}${r.tags ? `, ${r.tags} new tag${r.tags === 1 ? "" : "s"}` : ""}`, "Undo", () => rpc("undo").then(refresh));
      if (r.warnings?.length) setTimeout(() => toast(r.warnings[0] + (r.warnings.length > 1 ? ` (+${r.warnings.length - 1} more)` : ""), null, null, true), 4200);
      if (r.projects === 1 && !target.parent) go("list", "project", r.ids[0]);
    } catch {}
  };
}

// ------------------------------------------------------------------ templates
async function saveAsTemplate(id) {
  const r = await mutate("template.save", { id });
  toast("Saved to the Templates folder", "Open", () => go("list", "project", r.id));
}

async function templatePicker() {
  const d = await rpc("templates");
  if (!d.templates.length) return toast("No templates yet: open a project, then ⋯ → Save as template");
  menuSheet("New from template", d.templates.map((x) => ({ label: x.name, fn: () => useTemplate(x.id) })));
}

async function useTemplate(id) {
  const [info, pj, tl] = await Promise.all([rpc("template.info", { id }), rpc("projects", { unfocused: true }), rpc("templates")]);
  const fById = new Map(pj.folders.map((f) => [f.id, f]));
  const inTemplates = (f) => { for (let c = f; c; c = fById.get(c.parent)) if (c.id === tl.folder) return true; return false; };
  const fpath = (f) => { const p = []; for (let c = f; c; c = fById.get(c.parent)) p.unshift(c.name); return p.join(" ▸ "); };
  const folders = pj.folders.filter((f) => !f.dropped && !inTemplates(f));
  const anchorLabel = { due: "Due", defer: "Defer until", first: "Starts" }[info.anchorKind] || "Date";
  const sh = openSheet(`${sheetHead("New from template")}<div class="sh-b"><form id="tplf">
    <div class="fld"><label>Project name</label><input name="name" value="${esc(info.name)}" autocomplete="off"></div>
    ${info.placeholders.map((p, i) => `<div class="fld"><label>${esc(p)}</label><input data-ph="${i}" autocomplete="off"></div>`).join("")}
    ${info.anchor != null ? `<div class="fld"><label>${esc(anchorLabel)}</label><input data-anchor placeholder="${esc(fmtDate(info.anchor))} (as in the template)" autocomplete="off">
      <div class="hint" data-anchor-hint>Other dates move with this one. Leave empty to keep the template's dates.</div></div>` : ""}
    <div class="fld"><label>Folder</label><select name="folder"><option value="">None</option>${folders.map((f) => `<option value="${esc(f.id)}">${esc(fpath(f))}</option>`).join("")}</select></div>
    <div class="actions"><button class="btn pri">Create project</button></div></form></div>`, { full: true });
  let anchor = null;
  const ai = sh.querySelector("[data-anchor]");
  if (ai) ai.addEventListener("input", async () => {
    const hint = sh.querySelector("[data-anchor-hint]");
    const v = ai.value.trim();
    anchor = v ? await rpc("parseDate", { text: v, defaultTime: [new Date(info.anchor).getHours(), new Date(info.anchor).getMinutes()] }) : null;
    hint.className = "hint " + (!v ? "" : anchor ? "ok" : "bad");
    hint.textContent = !v ? "Other dates move with this one. Leave empty to keep the template's dates." : anchor ? fmtFull(anchor) : "Not a date I understand";
  });
  sh.querySelector("form").onsubmit = async (e) => {
    e.preventDefault();
    if (ai?.value.trim() && !anchor) return toast("That date isn't one I understand", null, null, true);
    const fd = new FormData(e.target);
    const values = {};
    info.placeholders.forEach((p, i) => { values[p] = sh.querySelector(`[data-ph="${i}"]`).value; });
    const r = await mutate("template.use", { id, values, anchor, name: fd.get("name"), folder: fd.get("folder") || null });
    closeSheet();
    toast(`Created from template (${r.items} item${r.items === 1 ? "" : "s"})`, "Undo", () => rpc("undo").then(() => { go("projects"); refresh(); }));
    go("list", "project", r.id);
  };
}

// ------------------------------------------------------------------ perspectives
const RULE_TYPES = {
  avail: { label: "Availability", def: { avail: "available" } },
  flagged: { label: "Flagged", def: { flagged: true } },
  tags: { label: "Has tag", def: { tags: [], mode: "any" } },
  untagged: { label: "Untagged", def: { untagged: true } },
  in: { label: "In project / folder", def: { in: [] } },
  inbox: { label: "In Inbox", def: { inbox: true } },
  date: { label: "Date", def: { date: "due", op: "next", days: 7 } },
  est_max: { label: "Estimate at most", def: { est_max: 15 } },
  no_est: { label: "No estimate", def: { no_est: true } },
  text: { label: "Text contains", def: { text: "" } },
  note: { label: "Has note", def: { note: true } },
  repeat: { label: "Repeating", def: { repeat: true } },
  kind: { label: "Item type", def: { kind: "leaf" } },
  none: { label: "None of (sub-rules)", def: { none: [] } },
  any: { label: "Any of (sub-rules)", def: { any: [] } },
};
const ruleType = (r) => Object.keys(RULE_TYPES).find((k) => k in r) || "avail";

function PerspectiveEdit(id) {
  let spec = { filter: { all: [{ avail: "available" }] }, group: "project", sort: "manual" };
  let name = "", emoji = "";
  let tags = [], projects = [], folders = [];
  let loaded = false;
  return {
    async draw(tok) {
      setHeader(id === "new" ? "New Perspective" : "Edit Perspective", `<button class="hbtn txt" data-act="save">Save</button>`);
      $("#sub").innerHTML = "";
      await ready;
      if (!loaded) {
        if (id !== "new") {
          const p = await rpc("perspective", { id });
          spec = p.spec; name = p.name; emoji = p.icon;
          if (!spec.filter || !(spec.filter.all || spec.filter.any)) spec.filter = { all: spec.filter ? [spec.filter] : [] };
        }
        tags = (await rpc("tags")).tags;
        const pr = await rpc("projects", {});
        projects = pr.projects; folders = pr.folders;
        loaded = true;
      }
      if (tok !== renderToken) return;
      const comb = spec.filter.any ? "any" : "all";
      const rules = spec.filter[comb];
      const ruleHTML = (r, path) => {
        const t = ruleType(r);
        let body = "";
        const sel = (k, opts, v) => `<select data-k="${k}" data-p="${path}">${opts.map(([o, l]) => `<option value="${o}" ${String(v) === String(o) ? "selected" : ""}>${l}</option>`).join("")}</select>`;
        if (t === "avail") body = sel("avail", [["available", "Available"], ["first", "First available"], ["remaining", "Remaining"], ["deferred", "Deferred"], ["blocked", "Blocked"], ["completed", "Completed"], ["dropped", "Dropped"], ["all", "Any status"]], r.avail);
        if (t === "flagged") body = sel("flagged", [["true", "Is flagged"], ["false", "Not flagged"]], r.flagged);
        if (t === "tags") body = sel("mode", [["any", "Any of"], ["all", "All of"]], r.mode || "any") + `<select multiple data-k="tags" data-p="${path}" size="4">${tags.map((g) => `<option value="${esc(g.id)}" ${r.tags.includes(g.id) ? "selected" : ""}>${esc(g.name)}</option>`).join("")}</select>`;
        if (t === "in") body = `<select multiple data-k="in" data-p="${path}" size="5">${folders.map((f) => `<option value="${esc(f.id)}" ${r.in.includes(f.id) ? "selected" : ""}>📁 ${esc(f.name)}</option>`).join("")}${projects.map((p) => `<option value="${esc(p.id)}" ${r.in.includes(p.id) ? "selected" : ""}>${esc(p.name)}</option>`).join("")}</select>`;
        if (t === "date") body = `<div class="grid2">${sel("date", [["due", "Due"], ["defer", "Defer"], ["planned", "Planned"], ["completed", "Completed"], ["added", "Added"], ["modified", "Changed"]], r.date)}${sel("op", [["next", "In the next…"], ["last", "In the last…"], ["today", "Today"], ["overdue", "Past"], ["any", "Has date"], ["none", "No date"]], r.op)}</div>` + (["next", "last"].includes(r.op) ? `<input data-k="days" data-p="${path}" inputmode="numeric" value="${r.days ?? 7}" placeholder="days">` : "");
        if (t === "est_max") body = `<input data-k="est_max" data-p="${path}" inputmode="numeric" value="${r.est_max}" placeholder="minutes">`;
        if (t === "text") body = `<input data-k="text" data-p="${path}" value="${esc(r.text)}" placeholder="words">`;
        if (t === "inbox") body = sel("inbox", [["true", "In Inbox"], ["false", "Not in Inbox"]], r.inbox);
        if (t === "kind") body = sel("kind", [["leaf", "Actions (no sub-actions)"], ["action", "Actions & groups"], ["group", "Action groups"], ["project", "Projects"]], r.kind);
        if (t === "none" || t === "any") body = `<div style="padding-left:10px;border-left:2px solid var(--line)">${(r[t] || []).map((sr, i) => ruleHTML(sr, path + "." + t + "." + i)).join("")}<button class="chip" data-addsub="${path}.${t}">+ Sub-rule</button></div>`;
        return `<div class="rule"><div class="rh"><select data-type="${path}">${Object.entries(RULE_TYPES).map(([k, v]) => `<option value="${k}" ${k === t ? "selected" : ""}>${v.label}</option>`).join("")}</select><button class="x" data-del="${path}" aria-label="Remove">×</button></div>${body}</div>`;
      };
      main.innerHTML = `<div class="home">
        <div class="grid2" style="grid-template-columns:64px 1fr"><div class="fld"><label>Icon</label><input id="pe-icon" value="${esc(emoji)}" maxlength="4" placeholder="✦"></div>
        <div class="fld"><label>Name</label><input id="pe-name" value="${esc(name)}" placeholder="My Perspective"></div></div>
        <div class="fld"><label>Show items matching</label><div class="seg" style="margin:0" id="pe-comb"><button data-c="all" class="${comb === "all" ? "on" : ""}">All rules</button><button data-c="any" class="${comb === "any" ? "on" : ""}">Any rule</button></div></div>
        <div id="pe-rules">${rules.map((r, i) => ruleHTML(r, "filter." + comb + "." + i)).join("")}</div>
        <button class="btn" data-add style="width:100%;margin-bottom:16px">+ Add rule</button>
        <div class="grid2">
          <div class="fld"><label>Group by</label><select id="pe-group">${[["project", "Project"], ["tag", "Tag"], ["due", "Due"], ["defer", "Defer"], ["planned", "Planned"], ["flagged", "Flagged"], ["completed", "Completed"], ["added", "Added"], ["none", "None"]].map(([v, l]) => `<option value="${v}" ${spec.group === v ? "selected" : ""}>${l}</option>`).join("")}</select></div>
          <div class="fld"><label>Sort by</label><select id="pe-sort">${[["manual", "Project order"], ["due", "Due"], ["defer", "Defer"], ["planned", "Planned"], ["name", "Name"], ["flagged", "Flagged"], ["est", "Estimate"], ["added", "Added"], ["modified", "Changed"], ["completed", "Completed"]].map(([v, l]) => `<option value="${v}" ${spec.sort === v ? "selected" : ""}>${l}</option>`).join("")}</select></div>
        </div>
        <div class="sect" id="pe-count" style="margin-top:6px">Preview</div>
        <div id="pe-preview" style="margin:0 -12px"></div>
        ${id !== "new" ? `<button class="btn warn" data-delp style="width:100%;margin-top:16px">Delete perspective</button>` : ""}
      </div>`;
      preview();
    },
    onClick(t) {},
    onHeader(act) { if (act === "save") save(); },
  };
  function at(path) {
    const parts = path.split(".");
    let o = spec;
    for (const p of parts.slice(0, -1)) o = o[p];
    return [o, parts[parts.length - 1]];
  }
  async function preview() {
    try {
      const d = await rpc("list", { view: "preview", spec: { ...spec, limit: 60 } });
      const n = d.groups.reduce((n, g) => n + g.rows.length, 0);
      $("#pe-count").textContent = `Preview · ${n}${n >= 60 ? "+" : ""} items`;
      $("#pe-preview").innerHTML = groupsHTML(d.groups, { emptyTitle: "No matching items" });
    } catch (err) {
      $("#pe-count").textContent = "Preview · " + err.message;
    }
  }
  async function save() {
    name = $("#pe-name").value.trim() || "Perspective";
    emoji = $("#pe-icon").value.trim();
    const r = await mutate("perspective.save", { id: id === "new" ? undefined : id, name, icon: emoji, spec });
    lsSet("home", null);
    location.replace("#/list/perspective/" + r.id);
  }
  // Wire editor events once per mount.
  main.oninput = main.onchange = (e) => {
    if (!nav.route[0].startsWith("pedit")) return;
    const el = e.target;
    if (el.id === "pe-group") spec.group = el.value;
    else if (el.id === "pe-sort") spec.sort = el.value;
    else if (el.dataset.type && e.type === "change") {
      const [o, k] = at(el.dataset.type);
      o[k] = structuredClone(RULE_TYPES[el.value].def);
      return refresh();
    } else if (el.dataset.k) {
      const [o, k] = at(el.dataset.p + ".x");
      const key = el.dataset.k;
      if (el.multiple) o[key] = [...el.selectedOptions].map((x) => x.value);
      else if (["flagged", "inbox"].includes(key)) o[key] = el.value === "true";
      else if (["days", "est_max"].includes(key)) o[key] = parseInt(el.value, 10) || 0;
      else o[key] = el.value;
      void k;
      if (key === "op" && e.type === "change") return refresh();
    } else return;
    clearTimeout(preview.t);
    preview.t = setTimeout(preview, 120);
  };
  main.onclick = (e) => {
    if (!nav.route[0].startsWith("pedit")) return;
    const comb = spec.filter.any ? "any" : "all";
    const c = e.target.closest("[data-c]");
    if (c) { const rules = spec.filter[comb]; spec.filter = { [c.dataset.c]: rules }; return refresh(); }
    if (e.target.closest("[data-add]")) { spec.filter[comb].push({ avail: "available" }); return refresh(); }
    const sub = e.target.closest("[data-addsub]");
    if (sub) { const [o, k] = at(sub.dataset.addsub); o[k].push({ flagged: true }); return refresh(); }
    const del = e.target.closest("[data-del]");
    if (del) { const [o, k] = at(del.dataset.del); o.splice(+k, 1); return refresh(); }
    if (e.target.closest("[data-delp]")) mutate("perspective.delete", { id }).then(() => { lsSet("home", null); location.replace("#/home"); });
  };
}

// ------------------------------------------------------------------ settings & sync
let syncing = false;
let syncTimer;
let lastSyncError = null;
function scheduleSync() {
  if (!settings["dav.url"]) return;
  clearTimeout(syncTimer);
  syncTimer = setTimeout(() => syncNow(false), 4000);
}
async function syncNow(manual) {
  if (syncing || !settings["dav.url"]) return;
  if (!navigator.onLine) { if (manual) toast("Offline — will sync when back online"); return; }
  syncing = true;
  document.querySelector('[data-act="sync"]')?.classList.add("spin");
  try {
    const r = await rpc("sync");
    lastSyncError = null;
    if (r.applied || r.pushed || r.archive?.pulled || r.compaction?.compacted || r.calendars?.pulled || r.calendars?.removed || r.perspectives?.pulled || r.perspectives?.removed || r.richBackfill) refresh();
    updateBadge();
    scheduleNativeSoon();
    if (manual) toast(`Synced${r.encrypted ? " 🔒" : ""} · ${r.applied} in, ${r.pushed} out · ${r.ms} ms`);
  } catch (err) {
    lastSyncError = err.message;
    if (manual) toast(err.message, null, null, true);
  } finally {
    syncing = false;
    document.querySelector('[data-act="sync"]')?.classList.remove("spin");
    if (nav.route[0] === "settings") refresh();
  }
}

function Settings() {
  return {
    async draw(tok) {
      setHeader("Settings");
      $("#sub").innerHTML = "";
      await ready;
      const [s, stats, cals, prefs, tg] = await Promise.all([rpc("settings"), rpc("stats"), rpc("calendars"), rpc("prefs"), rpc("tags")]);
      const ftag = tg.tags.find((x) => x.id === prefs.forecastTag);
      if (tok !== renderToken) return;
      const last = s["sync.last"] ? fmtFull(+s["sync.last"]) : "never";
      main.innerHTML = `<div class="home">
        <div class="sect">WebDAV sync</div>
        <form id="dav">
          <div class="fld"><label>Server URL</label><input name="dav.url" type="url" inputmode="url" autocapitalize="off" autocorrect="off" placeholder="https://dav.example.com/files/me/" value="${esc(s["dav.url"] || "")}"></div>
          <div class="grid2"><div class="fld"><label>Username</label><input name="dav.user" autocapitalize="off" autocorrect="off" autocomplete="username" value="${esc(s["dav.user"] || "")}"></div>
          <div class="fld"><label>Password</label><input name="dav.pass" type="password" autocomplete="current-password" value="${esc(s["dav.pass"] || "")}"></div></div>
          <div class="fld"><label>Database folder</label><input name="dav.dir" autocapitalize="off" autocorrect="off" placeholder="OmniFocus.ofocus" value="${esc(s["dav.dir"] || "")}"></div>
          <div class="fld"><label>Encryption passphrase</label><input name="dav.passphrase" type="password" autocomplete="off" placeholder="Same as password" value="${esc(s["dav.passphrase"] || "")}"><div class="hint">Used for encrypted OmniFocus databases. Leave empty to use the password.</div></div>
          <div class="toggle"><span>Encrypt new databases</span><button type="button" class="sw ${s["dav.encrypt"] === false || s["dav.encrypt"] === "false" ? "" : "on"}" data-encrypt aria-label="Encrypt new databases"></button></div>
          <div class="actions"><button class="btn pri">Save &amp; Sync</button></div>
          <div class="hint" style="margin-top:10px;font:12px var(--mono);color:${lastSyncError ? "var(--red)" : "var(--dim)"}">${esc(lastSyncError || "Last sync: " + last)}</div>
        </form>
        <div class="sect" style="margin-top:22px">Calendars</div>
        <div class="cals">${cals.map((c) => `<div class="calr" style="--c:var(--${esc(c.color)})">
            <button class="nm" data-cal="${c.id}"><span class="dot"></span><span><b>${esc(c.name)}</b><small>${c.events} event${c.events === 1 ? "" : "s"}${c.todos ? ` · ${c.todos} to-do${c.todos === 1 ? "" : "s"}` : ""} · ${esc(fmtDate(c.imported, { time: false }))}</small></span></button>
            <button type="button" class="sw ${c.visible ? "on" : ""}" data-calvis="${c.id}" aria-label="Show ${esc(c.name)} in Forecast"></button></div>`).join("")}</div>
        <div class="actions"><label class="btn">Import .ics file<input type="file" id="icsfile" accept=".ics,text/calendar" multiple hidden></label></div>
        <div class="hint" style="margin:8px 2px 0;font:12px var(--mono);color:var(--dim)">Events show in Forecast. Calendars sync through WebDAV (encrypted with the database); re-import a file to update it.</div>
        <div class="sect" style="margin-top:22px">Forecast</div>
        <div class="fld"><label>Forecast tag</label><button class="pick" data-ftag><span class="v ${ftag ? "" : "none"}">${esc(ftag?.name || "None")}</span>${icon("chev")}</button>
          <div class="hint">Actions with this tag show in Forecast's Today, whatever their dates. Syncs to your other devices.</div></div>
        <div class="sect" style="margin-top:22px">Appearance</div>
        <div class="fld"><select data-theme>${Object.entries(THEME_LABEL).map(([k, v]) => `<option value="${k}" ${lsGet("theme", "dark") === k ? "selected" : ""}>${v}</option>`).join("")}</select></div>
        <div class="sect" style="margin-top:22px">Notifications</div>
        <div class="toggle"><span>Remind me</span><button type="button" class="sw ${notifyCfg().on ? "on" : ""}" data-notify aria-label="Notifications"></button></div>
        <div class="chips" style="margin:8px 0 0">${Object.entries(NOTIFY_KINDS).map(([k, v]) => `<button class="chip${notifyCfg().kinds.includes(k) ? " on" : ""}" data-nkind="${k}">${v}</button>`).join("")}
          ${notifyOn() ? `<button class="chip" data-ntest>Send a test</button>` : ""}</div>
        <div class="hint" style="margin:8px 2px 0;font:12px var(--mono);color:var(--dim)">${esc(notifyStatus())}</div>
        <div class="sect" style="margin-top:22px">App icon badge</div>
        <div class="fld"><select data-badge>${Object.entries(BADGE_LABEL).map(([k, v]) => `<option value="${k}" ${badgeMode() === k ? "selected" : ""}>${v}</option>`).join("")}</select>
          <div class="hint" data-badge-hint>${esc(badgeStatus())}</div></div>
        ${"Notification" in window && "setAppBadge" in navigator && Notification.permission === "default" && badgeMode() !== "off" ? `<div class="actions" style="margin-top:0"><button class="btn" data-badge-allow>Allow badge</button></div>` : ""}
        <div class="sect" style="margin-top:22px">Defaults</div>
        <div class="grid2">
          <div class="fld"><label>Due time (hour)</label><input data-set="due.hour" inputmode="numeric" value="${settings["due.hour"]}"></div>
          <div class="fld"><label>Defer time (hour)</label><input data-set="defer.hour" inputmode="numeric" value="${settings["defer.hour"]}"></div>
          <div class="fld"><label>Due soon (days)</label><input data-set="soon.days" inputmode="numeric" value="${settings["soon.days"]}"></div>
        </div>
        <div class="sect" style="margin-top:12px">Data</div>
        <div class="actions" style="margin-top:0;flex-wrap:wrap"><button class="btn" data-deleted>Recently Deleted</button><button class="btn" data-archive>Archive…</button>
          <button class="btn" data-compact>Compact database</button><button class="btn" data-csv>Export as CSV</button></div>
        <div class="hint" style="margin:8px 2px 0;font:12px var(--mono);color:var(--dim)">${stats.archived ? `${stats.archived} archived tree${stats.archived === 1 ? "" : "s"}. ` : ""}Compacting merges the server's ${stats.txFiles} transaction file${stats.txFiles === 1 ? "" : "s"} into one, as OmniFocus does; it also happens on its own once there are ${100}.${s["sync.compacted"] ? " Last compacted " + esc(fmtFull(+s["sync.compacted"])) + "." : ""}</div>
        <div class="sect" style="margin-top:12px">About</div>
        <dl class="kv"><dt>Version</dt><dd><span id="ver">…</span> <button class="chip" data-update style="margin-left:6px">Check for updates</button></dd><dt>Storage</dt><dd>${esc(storageKind === "opfs" ? "SQLite on OPFS (persistent)" : "In-memory (not persisted!)")}</dd>
          <dt>Items</dt><dd>${stats.tasks} tasks · ${stats.tags} tags · ${stats.folders} folders</dd>
          <dt>Unsynced</dt><dd>${stats.dirty} changes</dd></dl>
        <div class="note-box" style="margin-top:16px">Your browser must be allowed to talk to the WebDAV server: serve this app from the same origin as the server, or enable CORS for <code>${esc(location.origin)}</code> (methods <code>PROPFIND, GET, PUT, DELETE, MKCOL</code>; headers <code>Authorization, Depth, Content-Type</code>). Credentials are stored on this device only.</div>
      </div>`;
      $("[data-ftag]").onclick = pickForecastTag;
      $("[data-deleted]").onclick = recentlyDeleted;
      $("[data-archive]").onclick = () => archiveSheet();
      $("[data-compact]").onclick = compactNow;
      $("[data-theme]").onchange = (e) => { lsSet("theme", e.target.value); applyTheme(); };
      $("[data-csv]").onclick = () => menuSheet("Export as CSV", [
        { label: "Remaining items", fn: () => exportCsv(null, "Focus") },
        { label: "Everything, including completed and dropped", fn: () => exportCsv(null, "Focus (all)", true) },
      ]);
      $("[data-encrypt]").onclick = async (e) => {
        const on = !e.currentTarget.classList.contains("on");
        e.currentTarget.classList.toggle("on", on);
        await rpc("settings.set", { k: "dav.encrypt", v: on });
      };
      $("[data-notify]").onclick = async (e) => {
        const on = !e.currentTarget.classList.contains("on");
        if (on) await askNotify();
        setNotify({ ...notifyCfg(), on });
        scheduleNative();
        if (on && !notifyOn()) toast(notifyStatus(), null, null, true);
        updateBadge();
        refresh();
      };
      main.querySelectorAll("[data-nkind]").forEach((b) => b.onclick = () => {
        const c = notifyCfg();
        const k = b.dataset.nkind;
        const kinds = c.kinds.includes(k) ? c.kinds.filter((x) => x !== k) : [...c.kinds, k];
        setNotify({ ...c, kinds });
        scheduleNative();
        refresh();
      });
      const nt = $("[data-ntest]");
      if (nt) nt.onclick = () => showNotification("Focus", "Notifications are working.", null).catch((err) => toast(err.message, null, null, true));
      $("[data-badge]").onchange = async (e) => {
        lsSet("badge", e.target.value);
        // iOS: badges need notification permission, and asking needs this tap.
        if (e.target.value !== "off" && "Notification" in window && Notification.permission === "default") await Notification.requestPermission().catch(() => {});
        updateBadge();
        refresh();
      };
      const allow = $("[data-badge-allow]");
      if (allow) allow.onclick = async () => { await Notification.requestPermission().catch(() => {}); updateBadge(); refresh(); };
      swVersion().then((v) => { const el = $("#ver"); if (el) el.textContent = v ? v.slice(0, 10) : "dev"; });
      $("[data-update]").onclick = async (e) => {
        const b = e.currentTarget;
        b.disabled = true;
        b.textContent = "Checking…";
        const found = await checkForUpdate();
        if (found) { b.textContent = "Updating…"; toast("Downloading update — the app will reload"); }
        else { b.disabled = false; b.textContent = "Check for updates"; toast(upd.reg ? "You're up to date" : "Updates aren't available here"); }
      };
      $("#icsfile").onchange = async (e) => {
        for (const f of e.target.files) await importIcs(f);
        e.target.value = "";
      };
      main.querySelectorAll("[data-calvis]").forEach((b) => b.onclick = async () => {
        const on = !b.classList.contains("on");
        b.classList.toggle("on", on);
        await calRpc("calendar.update", { id: +b.dataset.calvis, visible: on });
      });
      main.querySelectorAll("[data-cal]").forEach((b) => b.onclick = () => {
        const c = cals.find((x) => x.id === +b.dataset.cal);
        menuSheet(c.name, [
          ...(c.todos ? [{ label: `Import ${c.todos} to-do${c.todos === 1 ? "" : "s"} to Inbox`, fn: () => importTodos(c.id, c.todos) }] : []),
          { label: "Rename…", fn: () => promptSheet("Rename calendar", "Name", async (name) => { await calRpc("calendar.update", { id: c.id, name }); refresh(); }, c.name) },
          { label: "Color…", fn: () => menuSheet("Color", CAL_COLORS.map((col) => ({ label: `<span class="cdot" style="background:var(--${col})"></span>${col}`, html: true, fn: async () => { await calRpc("calendar.update", { id: c.id, color: col }); refresh(); } }))) },
          { label: "Delete", warn: true, fn: async () => { await calRpc("calendar.delete", { id: c.id }); toast(`Removed ${c.name}`); refresh(); } },
        ]);
      });
      $("#dav").onsubmit = async (e) => {
        e.preventDefault();
        const fd = new FormData(e.target);
        for (const [k, v] of fd) { await rpc("settings.set", { k, v: String(v).trim() }); settings[k] = String(v).trim(); }
        await syncNow(true);
      };
      main.querySelectorAll("[data-set]").forEach((el) => el.addEventListener("change", async () => {
        const v = Math.max(0, Math.min(el.dataset.set === "soon.days" ? 30 : 23, parseInt(el.value, 10) || 0));
        settings[el.dataset.set] = v;
        el.value = v;
        await rpc("settings.set", { k: el.dataset.set, v });
      }));
    },
  };
}

// ------------------------------------------------------------------ calendars
// Calendar changes sync like task edits (they live in WebDAV next to the database).
async function calRpc(op, args) {
  const r = await rpc(op, args);
  scheduleSync();
  return r;
}

const CAL_COLORS = ["blue", "green", "purple", "tan", "lime", "red", "soon", "flag"];

async function importIcs(file) {
  try {
    if (file.size > 32 * 1024 * 1024) throw new Error("That file is too large (32 MB max).");
    const text = await file.text(), name = file.name.replace(/\.ics$/i, "");
    // A newer version of an itinerary: update its project and the calendar together.
    const p = await rpc("itinerary.preview", { text, name }).catch(() => null);
    if (p?.project) return itinerarySheet(text, name, { preview: p, fromCalendar: true });
    const r = await calRpc("calendar.import", { name, text });
    toast(`${r.replaced ? "Updated" : "Imported"} ${r.name}: ${r.events} event${r.events === 1 ? "" : "s"}`, r.events && !r.todos ? "Add as project" : null,
      () => itinerarySheet(text, name, { calendarDone: true }));
    refresh();
    if (r.todos) {
      menuSheet(`${r.name} has ${r.todos} to-do${r.todos === 1 ? "" : "s"}`, [
        { label: "Import as Inbox actions", fn: () => importTodos(r.id, r.todos) },
        { label: "Not now" },
      ]);
    }
  } catch (err) {
    toast(err.message || String(err), null, null, true);
  }
}

// ------------------------------------------------------------------ itineraries
// A calendar file as a project of actions that updates itself (core itinerary.rs).
function pickIcs(fn) {
  const inp = document.createElement("input");
  inp.type = "file";
  inp.accept = ".ics,text/calendar";
  inp.onchange = async () => { const f = inp.files[0]; if (f) fn(await f.text(), f.name.replace(/\.ics$/i, "")); };
  inp.click();
}
async function itinerarySheet(text, name, { project, preview, fromCalendar, calendarDone } = {}) {
  let p;
  try { p = preview || await rpc("itinerary.preview", { text, name, project }); }
  catch (err) { return toast(err.message || String(err), null, null, true); }
  const pr = p.project;
  const zone = pr?.tz || p.tz;
  const when = (ms) => (ms == null ? "" : fmtDate(ms, { tz: zone }));
  const nothing = pr && !p.add.length && !p.update.length && !p.remove.length;
  const FIELD = { name: "name", due: "time", est: "length", note: "note" };
  const list = (title, items, side, open = false) => items.length ? `<details class="it-sec"${open ? " open" : ""}><summary>${title} <b>${items.length}</b></summary>${items.map((x) => `<div class="it-row"><span>${esc(x.name)}</span><small>${esc(side(x))}</small></div>`).join("")}</details>` : "";
  const tzOffer = p.tz && !pr?.tz && p.tz !== DEVICE_TZ;
  const html = `${sheetHead(pr ? `Update “${pr.name}”` : `“${p.calendar}” as a project`)}<div class="sh-b itin">
    ${pr ? `<p class="it-sum">${nothing ? "Already up to date with this file." : [p.add.length && `${p.add.length} to add`, p.update.length && `${p.update.length} to update`, p.remove.length && `${p.remove.length} to remove`].filter(Boolean).join(" · ")}${p.unchanged ? ` <span>· ${p.unchanged} unchanged</span>` : ""}</p>
      ${pr.linked ? "" : `<p class="it-note">First update: actions are matched to events by name. After this, they're matched by the event, so renames are followed too.</p>`}`
      : `<p class="it-sum">${p.events} event${p.events === 1 ? "" : "s"} become actions, due when they start, with their length as the estimate.</p>
      <label class="it-f">Project name<input name="np" value="${esc(p.calendar)}" autocomplete="off"></label>`}
    ${list("Add", p.add, (x) => when(x.due), !pr || p.add.length <= 8)}
    ${list("Update", p.update, (x) => x.fields.map((f) => FIELD[f]).join(", "), p.update.length <= 8)}
    ${list("Remove", p.remove, () => "")}
    ${list("Left alone", p.skipped, (x) => x.why, true)}
    ${p.remove.length || p.skipped.length ? `<p class="it-note">Actions you changed or completed are never removed or overwritten.</p>` : ""}
    <div class="it-opts">
      ${calendarDone ? "" : `<label><input type="checkbox" name="cal" checked> ${fromCalendar ? "Update" : "Also update"} “${esc(p.calendar)}” in Calendars</label>`}
      ${tzOffer ? `<label><input type="checkbox" name="tz" checked> Show this project's times in ${esc(tzCity(p.tz))} time</label>` : ""}
    </div>
    <div class="actions">
      ${nothing ? `<button class="btn pri" data-it="go">${fromCalendar ? "Update calendar" : "Done"}</button>` : `<button class="btn pri" data-it="go">${pr ? "Update project" : "Create project"}</button>`}
      <button class="btn" data-it="other">${pr ? "Different project…" : "Add to existing project…"}</button>
      ${fromCalendar ? `<button class="btn" data-it="calonly">Just the calendar</button>` : ""}
    </div></div>`;
  const sh = openSheet(html, { full: true });
  const opt = (n) => sh.querySelector(`[name=${n}]`)?.checked;
  sh.onclick = async (e) => {
    const b = e.target.closest("[data-it]");
    if (!b) return;
    if (b.dataset.it === "other") {
      return pickDestination("Update which project?", pr?.id ?? null, (id) => id && itinerarySheet(text, name, { project: id, fromCalendar, calendarDone }), { allowInbox: false });
    }
    if (b.dataset.it === "calonly") {
      closeSheet();
      const r = await calRpc("calendar.import", { name, text });
      toast(`Updated ${r.name}: ${r.events} events`);
      return refresh();
    }
    const cal = !calendarDone && opt("cal");
    if (nothing) {
      closeSheet();
      if (cal) { const r = await calRpc("calendar.import", { name, text }); toast(`Updated ${r.name}`); refresh(); }
      return;
    }
    b.disabled = true;
    const np = sh.querySelector("[name=np]")?.value.trim();
    try {
      const r = await mutate("itinerary.apply", { text, name, project: pr?.id, newProject: pr ? undefined : np || p.calendar, tz: opt("tz") ? p.tz : undefined, calendar: cal }, { quiet: true });
      closeSheet();
      const parts = [r.added && `${r.added} added`, r.updated && `${r.updated} updated`, r.removed && `${r.removed} removed`].filter(Boolean);
      toast(`${pr ? `Updated ${pr.name}` : `Created ${np || p.calendar}`}${parts.length ? `: ${parts.join(", ")}` : ""}`, "Undo", () => rpc("undo").then(refresh));
      go("list", "project", r.project);
    } catch (err) {
      b.disabled = false;
      toast(err.message || String(err), null, null, true);
    }
  };
}

async function importTodos(id, n) {
  const r = await mutate("calendar.importTodos", { id });
  toast(`Added ${r.created} action${r.created === 1 ? "" : "s"} to Inbox`, "Undo", () => rpc("undo").then(refresh));
}

// Installed desktop PWAs can open .ics files directly (manifest file_handlers).
if ("launchQueue" in window) {
  window.launchQueue.setConsumer(async (p) => {
    await ready;
    for (const h of p.files || []) await importIcs(await h.getFile());
    go("forecast");
  });
}

// ------------------------------------------------------------------ desktop
let cursor = null; // keyboard/inspector "current row"
function markCurrent(id) {
  cursor = id;
  main.querySelectorAll(".row.cur").forEach((r) => r.classList.remove("cur"));
  if (id) main.querySelector(`.row[data-id="${CSS.escape(id)}"]`)?.classList.add("cur");
}

let sideQueued = false;
function drawSide() {
  const side = $("#side");
  side.hidden = !desk.matches;
  if (!desk.matches || sideQueued) return;
  sideQueued = true;
  setTimeout(async () => {
    sideQueued = false;
    await ready;
    const [h, pj] = await Promise.all([rpc("home"), rpc("projects", {})]);
    const here = location.hash.replace(/^#\/?/, "") || "home";
    const item = (go, ic, cls, label, cnt = "", extra = "") =>
      `<button class="sn${here === go ? " on" : ""}" data-go="${esc(go)}"><span class="${cls}">${icon(ic)}</span><span class="lbl">${esc(label)}</span><span class="cnt ${extra}">${cnt || ""}</span></button>`;
    // Projects, nested under their folders.
    const kids = new Map();
    const add = (k, x) => (kids.get(k) || kids.set(k, []).get(k)).push(x);
    pj.folders.filter((f) => !f.dropped).forEach((f) => add(f.parent || "", { t: "f", ...f }));
    pj.projects.filter((p) => p.pstatus !== "done" && p.pstatus !== "dropped").forEach((p) => add(p.folder || "", { t: "p", ...p }));
    const walk = (k, dp) => (kids.get(k) || []).map((x) => x.t === "f"
      ? `<div class="sf" style="--dp:${dp}">${icon("folder")}<span>${esc(x.name)}</span></div>` + walk(x.id, dp + 1)
      : `<button class="sn sp${here === "list/project/" + x.id ? " on" : ""}" data-go="list/project/${esc(x.id)}" style="--dp:${dp}"><span class="pdot${x.pstatus === "inactive" ? " hold" : ""}"></span><span class="lbl">${esc(x.name)}</span><span class="cnt">${x.av || ""}</span></button>`).join("");
    side.innerHTML = `<div class="sh">Focus</div>
      ${item("list/inbox", "inbox", "c-inbox", "Inbox", h.inbox)}
      ${item("forecast", "forecast", "c-forecast", "Forecast", (h.overdue || 0) + (h.dueSoon || 0), h.overdue ? "over" : "")}
      ${item("list/flagged", "flag", "c-flag", "Flagged", h.flagged)}
      ${item("list/review", "review", "c-review", "Review", h.review)}
      ${item("plan", "plan", "c-forecast", "Plan My Day")}
      ${item("timeline", "gantt", "c-proj", "Timeline")}
      ${item("projects", "projects", "c-proj", "Projects")}
      ${item("tags", "tags", "c-tags", "Tags")}
      ${item("list/completed", "done", "c-done", "Completed")}
      ${item("search", "search", "c-search", "Search")}
      ${(h.perspectives || []).length ? `<div class="ss">Perspectives</div>` + h.perspectives.map((p) => item("list/perspective/" + p.id, "persp", "c-persp", (p.icon ? p.icon + " " : "") + p.name)).join("") : ""}
      <div class="ss">Projects</div>${walk("", 0)}
      <div class="sfoot"><button class="sn" data-qo><span class="c-search">${icon("jump")}</span><span class="lbl">Quick Open</span><span class="cnt">${/Mac|iP/.test(navigator.platform) ? "⌘O" : "Ctrl O"}</span></button><button class="sn${focusItems.length ? " on" : ""}" data-focus><span class="c-proj">${icon("focus")}</span><span class="lbl">${focusItems.length ? "Change focus…" : "Focus…"}</span><span class="cnt">⇧F</span></button>${item("settings", "gear", "c-done", "Settings")}<button class="sn" data-keys><span class="c-done">${icon("note")}</span><span class="lbl">Keyboard shortcuts</span><span class="cnt">?</span></button></div>`;
  }, 30);
}
$("#side").addEventListener("click", (e) => {
  if (e.target.closest("[data-keys]")) return keyHelp();
  if (e.target.closest("[data-qo]")) return quickOpen();
  if (e.target.closest("[data-focus]")) return focusPicker();
  const b = e.target.closest("[data-go]");
  if (b) go(...b.dataset.go.split("/"));
});
desk.addEventListener("change", () => {
  if (!desk.matches) { closeDock(); stackOnHome(); }
  render();
});
// The desktop layout has no Home screen (the sidebar is the menu), and its history is a string
// of sidebar picks. When the window narrows to the phone layout, put Home under the current
// screen so back goes to the menu, as it would had you navigated there on a phone.
function stackOnHome() {
  const here = location.hash;
  navStack.length = 0;
  if (!here || here === "#/home") return void navStack.push(here);
  history.replaceState(history.state, "", "#/home");
  history.pushState(null, "", here);
  navStack.push("#/home", here);
}

const KEYS = [
  ["j / ↓", "Next item"], ["k / ↑", "Previous item"], ["Enter", "Open item (inspector)"],
  ["Space", "Complete / uncomplete"], ["f", "Flag / unflag"], ["n", "New action"],
  ["Tab", "Indent (make subtask)"], ["⇧ Tab", "Outdent"], ["← / →", "Collapse / expand subtasks"],
  ["⌫ / Delete", "Delete"], ["⌘/Ctrl Z", "Undo"], ["⇧⌘/Ctrl Z", "Redo"],
  ["⌘/Ctrl click", "Select several"], ["Right-click", "Item menu"],
  ["⌘/Ctrl O  or  ⌘/Ctrl K", "Quick Open"], ["⇧F", "Focus on this project / unfocus"],
  ["/", "Search"], ["1 – 6", "Inbox, Forecast, Flagged, Review, Projects, Tags"], ["s", "Sync now"], ["Esc", "Close / deselect"],
];
function keyHelp() {
  openSheet(sheetHead("Keyboard shortcuts") + `<div class="sh-b"><dl class="keys">${KEYS.map(([k, v]) => `<dt><kbd>${esc(k)}</kbd></dt><dd>${esc(v)}</dd>`).join("")}</dl></div>`);
}

const visibleRows = () => [...main.querySelectorAll(".row")];
function moveCursor(step) {
  const rows = visibleRows();
  if (!rows.length) return;
  let i = rows.findIndex((r) => r.dataset.id === cursor);
  i = i < 0 ? (step > 0 ? 0 : rows.length - 1) : Math.max(0, Math.min(rows.length - 1, i + step));
  markCurrent(rows[i].dataset.id);
  rows[i].scrollIntoView({ block: "nearest" });
  if (!$("#dock").hidden) openInspector(rows[i].dataset.id); // follow along, like a mail client
}
const targets = () => (sel.on && sel.ids.size ? [...sel.ids] : cursor ? [cursor] : []);

function rowMenu(id) {
  const r = findRow(id);
  if (!r) return;
  markCurrent(id);
  const ids = sel.on && sel.ids.has(id) ? [...sel.ids] : [id];
  const after = (p) => p.then(() => sel.on && exitSelect());
  const n = ids.length > 1 ? ` ${ids.length} items` : "";
  menuSheet(ids.length > 1 ? `${ids.length} selected` : r.n || "Untitled", [
    ...(ids.length === 1 ? [{ label: "Open", fn: () => openInspector(id) }] : []),
    { label: (r.s === "x" ? "Mark incomplete" : "Complete") + n, fn: () => after(mutate("batch", { ops: ids.map((i) => ({ op: "task.complete", args: { id: i, done: r.s !== "x" } })) }, { undo: "Done" })) },
    { label: (r.f ? "Unflag" : "Flag") + n, fn: () => after(mutate("batch", { ops: ids.map((i) => ({ op: "task.update", args: { id: i, patch: { flagged: !r.f } } })) }, { undo: r.f ? "Unflagged" : "Flagged" })) },
    ...(ids.length === 1 && r.ip ? [{ label: "Focus on this project", fn: () => setFocus([id]) }] : []),
    ...(ids.length === 1 && !r.ip ? [{ label: "Add subtask", fn: () => { if (collapsed.has(id)) toggleCollapsed(id, true); quickEntry({ parent: id, tz: r.tz }); } }] : []),
    ...(r.ip ? [] : [
      { label: "Indent", fn: () => after(mutate("task.indent", { ids }, { undo: "Indented" })) },
      { label: "Outdent", fn: () => after(mutate("task.outdent", { ids }, { undo: "Outdented" })) },
      { label: "Move to…", fn: () => pickDestination("Move to", null, (dest) => after(mutate("task.move", { ids, parent: dest }, { undo: "Moved" }))) },
    ]),
    { label: "Copy as TaskPaper", fn: () => after(copyTaskPaper(ids)) },
    ...(ids.length === 1 ? [{ label: "Copy link", fn: () => copyLink(id) }] : []),
    { label: "Delete" + n, warn: true, fn: () => after(mutate("task.delete", { ids }, { undo: "Deleted" })) },
  ]);
}
main.addEventListener("contextmenu", (e) => {
  const row = e.target.closest(".row");
  if (!row || !desk.matches) return;
  e.preventDefault();
  rowMenu(row.dataset.id);
});

addEventListener("keydown", async (e) => {
  if ((e.metaKey || e.ctrlKey) && !e.altKey && !e.shiftKey && (e.key === "o" || e.key === "k")) {
    // Works from anywhere, even while typing; but don't yank away an open editor sheet.
    if ($("#sheet").classList.contains("on") && !$("#sheet .qo")) return;
    e.preventDefault();
    return quickOpen();
  }
  const tag = e.target.tagName;
  const typing = tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || e.target.isContentEditable;
  if (typing || $("#sheet").classList.contains("on") || e.altKey) return;
  const mod = e.metaKey || e.ctrlKey;
  const k = e.key;
  if (mod) {
    if (k.toLowerCase() === "z" || k === "y") {
      e.preventDefault();
      await rpc(e.shiftKey || k === "y" ? "redo" : "undo").catch(() => {});
      refresh();
      if (!$("#dock").hidden && cursor) openInspector(cursor);
    }
    return;
  }
  const r = cursor ? findRow(cursor) : null;
  const go1 = { 1: "list/inbox", 2: "forecast", 3: "list/flagged", 4: "list/review", 5: "projects", 6: "tags" }[k];
  const handled = () => e.preventDefault();
  if (k === "j" || k === "ArrowDown") { handled(); moveCursor(1); }
  else if (k === "k" || k === "ArrowUp") { handled(); moveCursor(-1); }
  else if (k === "Enter" && cursor) { handled(); main.querySelector(`.row[data-id="${CSS.escape(cursor)}"] .bd`)?.click(); }
  else if ((k === " " || k === "x") && cursor) {
    handled();
    const row = main.querySelector(`.row[data-id="${CSS.escape(cursor)}"]`);
    if (row) completeRow(row);
  }
  else if (k === "f" && targets().length) {
    handled();
    const flag = !(r && r.f);
    mutate("batch", { ops: targets().map((id) => ({ op: "task.update", args: { id, patch: { flagged: flag } } })) }, { undo: flag ? "Flagged" : "Unflagged" });
  }
  else if (k === "Tab" && targets().length) {
    handled();
    mutate(e.shiftKey ? "task.outdent" : "task.indent", { ids: targets() }, { undo: e.shiftKey ? "Outdented" : "Indented" }).catch(() => {});
  }
  else if ((k === "ArrowLeft" || k === "ArrowRight") && r?.ch && !r.ip) {
    handled();
    if ((k === "ArrowLeft") !== collapsed.has(cursor)) { toggleCollapsed(cursor); refresh(); }
  }
  else if ((k === "Backspace" || k === "Delete") && targets().length) {
    handled();
    const ids = targets();
    const rows = visibleRows().map((x) => x.dataset.id);
    const next = rows[rows.indexOf(ids[ids.length - 1]) + 1] || rows[rows.indexOf(ids[0]) - 1] || null;
    await mutate("task.delete", { ids }, { undo: ids.length > 1 ? `Deleted ${ids.length}` : "Deleted" });
    exitSelect();
    closeDock();
    markCurrent(next);
  }
  else if (k === "n") { handled(); quickEntry(); }
  else if (k === "F") { handled(); focusHere(cursor); }
  else if (k === "/") { handled(); go("search"); }
  else if (k === "s") { handled(); syncNow(true); }
  else if (k === "?") { handled(); keyHelp(); }
  else if (go1) { handled(); go(...go1.split("/")); }
});

// Shift-click shouldn't select text.
main.addEventListener("mousedown", (e) => { if (e.shiftKey && e.target.closest(".row")) e.preventDefault(); });

// ---- drag and drop (mouse): reorder, nest, or drop onto a project/Inbox in the sidebar
const drag = { ids: null, target: null, pos: null };
const canReorder = () => {
  const [kind, view] = nav.route;
  return kind === "list" && ["project", "task", "inbox"].includes(view) && lastData && !lastData.flat;
};
const clearDropMarks = () => document.querySelectorAll(".drop-before,.drop-after,.drop-into,.sn.drop").forEach((x) => x.classList.remove("drop-before", "drop-after", "drop-into", "drop"));
main.addEventListener("dragstart", (e) => {
  const row = e.target.closest?.(".row");
  if (!row || row.dataset.ip) return;
  const id = row.dataset.id;
  const order = visibleRows().map((x) => x.dataset.id);
  drag.ids = (sel.on && sel.ids.has(id) ? [...sel.ids] : [id]).sort((a, b) => order.indexOf(a) - order.indexOf(b));
  e.dataTransfer.effectAllowed = "move";
  e.dataTransfer.setData("text/plain", findRow(id)?.n || "");
  if (drag.ids.length > 1) {
    const ghost = document.createElement("div");
    ghost.className = "drag-ghost";
    ghost.textContent = `${drag.ids.length} items`;
    document.body.append(ghost);
    e.dataTransfer.setDragImage(ghost, 10, 10);
    setTimeout(() => ghost.remove(), 0);
  }
  requestAnimationFrame(() => drag.ids?.forEach((x) => main.querySelector(`.row[data-id="${CSS.escape(x)}"]`)?.classList.add("dragging")));
});
main.addEventListener("dragover", (e) => {
  if (!drag.ids) return;
  clearDropMarks();
  const row = e.target.closest(".row");
  if (!row || !canReorder() || drag.ids.includes(row.dataset.id) || row.dataset.ip) return;
  drag.pos = dropPos(row, e.clientY);
  drag.target = row.dataset.id;
  e.preventDefault();
  e.dataTransfer.dropEffect = "move";
  row.classList.add("drop-" + drag.pos);
});
// Move dragged rows before/after/into a target row (shared by mouse and touch dragging).
function moveDragged(ids, targetId, pos) {
  const t = findRow(targetId);
  if (!t) return Promise.resolve();
  let args;
  const openKids = t.ch && !collapsed.has(t.id);
  if (pos === "into") {
    args = { ids, parent: t.id };
    if (collapsed.has(t.id)) toggleCollapsed(t.id, true);
  } else if (pos === "after" && openKids) {
    args = { ids, parent: t.id, position: "top" }; // the line sits above its first visible child
  } else {
    args = { ids, parent: t.pa ?? null, [pos]: t.id };
  }
  return mutate("task.move", args, { undo: pos === "into" ? "Made subtask" : "Moved" }).catch(() => {});
}
const dropPos = (row, clientY) => {
  const rc = row.getBoundingClientRect();
  const y = (clientY - rc.top) / rc.height;
  return y < 0.28 ? "before" : y > 0.72 ? "after" : "into";
};
main.addEventListener("drop", (e) => {
  if (!drag.ids || !drag.target) return;
  e.preventDefault();
  moveDragged(drag.ids, drag.target, drag.pos).then(() => sel.on && exitSelect());
});

// ---- touch drag-to-reorder: hold a row and drag it, or drag the ≡ grip while selecting.
// Same drop targets as the mouse: top/bottom edge of a row = before/after, middle = subtask.
const tdrag = { armed: null, instant: false, fromLp: false, ids: null, ghost: null, y0: 0, x: 0, y: 0, target: null, pos: null, raf: 0 };
function armTouchDrag(row, x, y, fromLp) {
  if (!row || row.dataset.ip || !canReorder()) return;
  Object.assign(tdrag, { armed: { row, x, y }, fromLp });
}
function startTouchDrag(row, y) {
  const id = row.dataset.id;
  const order = visibleRows().map((x) => x.dataset.id);
  tdrag.ids = (sel.on && sel.ids.has(id) ? [...sel.ids] : [id]).filter((i) => order.includes(i) && !findRow(i)?.ip).sort((a, b) => order.indexOf(a) - order.indexOf(b));
  if (!tdrag.ids.length) tdrag.ids = [id];
  const rc = row.getBoundingClientRect();
  const g = row.cloneNode(true);
  g.classList.add("tghost");
  g.classList.remove("sel", "cur");
  Object.assign(g.style, { left: rc.left + "px", top: rc.top + "px", width: rc.width + "px" });
  if (tdrag.ids.length > 1) g.insertAdjacentHTML("beforeend", `<span class="tcount">${tdrag.ids.length}</span>`);
  document.body.append(g);
  tdrag.ghost = g;
  tdrag.y0 = y;
  tdrag.armed = null;
  tdrag.ids.forEach((x) => main.querySelector(`.row[data-id="${CSS.escape(x)}"]`)?.classList.add("dragging"));
  haptic(10);
  const tick = () => {
    if (!tdrag.ghost) return;
    // Auto-scroll near the top and bottom edges of the list.
    const r = main.getBoundingClientRect();
    const edge = 70;
    const v = tdrag.y < r.top + edge ? -(r.top + edge - tdrag.y) / 5 : tdrag.y > r.bottom - edge ? (tdrag.y - (r.bottom - edge)) / 5 : 0;
    if (v) { main.scrollTop += v; moveTouchDrag(tdrag.x, tdrag.y); }
    tdrag.raf = requestAnimationFrame(tick);
  };
  tdrag.raf = requestAnimationFrame(tick);
}
function moveTouchDrag(x, y) {
  tdrag.x = x;
  tdrag.y = y;
  tdrag.ghost.style.transform = `translateY(${y - tdrag.y0}px) scale(1.02)`;
  clearDropMarks();
  tdrag.target = null;
  const row = document.elementFromPoint(x, y)?.closest?.(".row");
  if (!row || !main.contains(row) || row.dataset.ip || tdrag.ids.includes(row.dataset.id)) return;
  tdrag.target = row.dataset.id;
  tdrag.pos = dropPos(row, y);
  row.classList.add("drop-" + tdrag.pos);
}
function endTouchDrag(drop) {
  cancelAnimationFrame(tdrag.raf);
  tdrag.ghost?.remove();
  clearDropMarks();
  main.querySelectorAll(".dragging").forEach((x) => x.classList.remove("dragging"));
  const { ids, target, pos, fromLp } = tdrag;
  Object.assign(tdrag, { ghost: null, ids: null, target: null, armed: null, instant: false });
  // A hold-and-drag shouldn't leave you in selection mode for the one row you moved.
  const after = () => { if (fromLp && sel.on && sel.ids.size <= 1) exitSelect(); };
  if (drop && target) moveDragged(ids, target, pos).then(after);
  else after();
  swipe.moved = true; // swallow the click that follows the touch
  setTimeout(() => (swipe.moved = false), 400);
}
main.addEventListener("touchstart", (e) => {
  const grip = e.target.closest(".grip");
  if (grip && sel.on && e.touches.length === 1) {
    const t = e.touches[0];
    armTouchDrag(grip.closest(".row"), t.clientX, t.clientY, false);
    tdrag.instant = !!tdrag.armed;
  }
}, { passive: true });
main.addEventListener("touchmove", (e) => {
  const t = e.touches[0];
  if (tdrag.ghost) { e.preventDefault(); moveTouchDrag(t.clientX, t.clientY); return; }
  if (!tdrag.armed) return;
  e.preventDefault(); // held: this finger drags instead of scrolling
  if (tdrag.instant || Math.hypot(t.clientX - tdrag.armed.x, t.clientY - tdrag.armed.y) > 6) {
    startTouchDrag(tdrag.armed.row, tdrag.armed.y);
    moveTouchDrag(t.clientX, t.clientY);
  }
}, { passive: false });
const touchEnd = (e) => {
  if (tdrag.ghost) endTouchDrag(e.type === "touchend");
  tdrag.armed = null;
  tdrag.instant = false;
};
main.addEventListener("touchend", touchEnd);
main.addEventListener("touchcancel", touchEnd);
addEventListener("dragend", () => {
  clearDropMarks();
  main.querySelectorAll(".dragging").forEach((x) => x.classList.remove("dragging"));
  drag.ids = drag.target = drag.pos = null;
});
$("#side").addEventListener("dragover", (e) => {
  if (!drag.ids) return;
  clearDropMarks();
  const b = e.target.closest('.sn.sp, .sn[data-go="list/inbox"]');
  if (!b) return;
  e.preventDefault();
  e.dataTransfer.dropEffect = "move";
  b.classList.add("drop");
});
$("#side").addEventListener("drop", (e) => {
  const b = e.target.closest('.sn.sp, .sn[data-go="list/inbox"]');
  if (!b || !drag.ids) return;
  e.preventDefault();
  const dest = b.dataset.go === "list/inbox" ? null : b.dataset.go.split("/")[2];
  const name = b.querySelector(".lbl").textContent;
  const ids = drag.ids;
  mutate("task.move", { ids, parent: dest }, { undo: `Moved to ${name}` }).then(() => sel.on && exitSelect(), () => {});
});

// ------------------------------------------------------------------ boot
(async () => {
  render(true);
  await ready;
  const s = await rpc("settings");
  Object.assign(settings, Object.fromEntries(Object.entries(s).filter(([k]) => !k.startsWith("sync."))));
  if (settings["dav.url"]) {
    refresh(); // redraw header with the sync button
    syncNow(false);
    setInterval(() => document.visibilityState === "visible" && syncNow(false), 5 * 60000);
  }
  if (navigator.storage?.persist) navigator.storage.persist().catch(() => {});
  updateBadge();
  const q = new URLSearchParams(location.search);
  if (q.has("open") || q.has("add")) {
    history.replaceState(null, "", location.pathname + location.hash);
    if (q.has("add")) addFromUrl(q); else openLinked(q.get("open"));
  }
  checkReminders();
})();
// ------------------------------------------------------------------ updates
// The service worker installs a new version as soon as it sees one (skipWaiting +
// clients.claim); the page then reloads into it at a safe moment: while hidden, or
// when no sheet is open, nothing is focused, and no sync or write is in flight.
const upd = { reg: null, hadController: false, pending: false };

function swVersion() {
  const c = navigator.serviceWorker?.controller;
  if (!c) return Promise.resolve(null);
  return new Promise((res) => {
    const ch = new MessageChannel();
    ch.port1.onmessage = (e) => res(e.data);
    c.postMessage("version", [ch.port2]);
    setTimeout(() => res(null), 1500);
  });
}

const idle = () => $("#sheet").hidden && !sel.on && !syncing && pending.size === 0 &&
  !/^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement?.tagName || "");

function applyUpdate() {
  if (document.visibilityState === "hidden" || idle()) location.reload();
  else { upd.pending = true; setTimeout(applyUpdate, 1500); }
}

async function checkForUpdate() {
  if (!upd.reg) return false;
  try { await upd.reg.update(); } catch { return false; }
  return !!(upd.reg.installing || upd.reg.waiting);
}

if ("serviceWorker" in navigator && location.protocol !== "file:" && !NATIVE) {
  upd.hadController = !!navigator.serviceWorker.controller;
  navigator.serviceWorker.addEventListener("controllerchange", () => {
    // The first install also takes control; only a replacement means new code.
    if (upd.hadController) applyUpdate();
    upd.hadController = true;
  });
  addEventListener("load", () => navigator.serviceWorker.register("sw.js").then((r) => { upd.reg = r; }).catch(() => {}));
  setInterval(() => document.visibilityState === "visible" && checkForUpdate(), 30 * 60000);
}

document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "hidden" && upd.pending) location.reload();
  if (document.visibilityState === "visible") {
    if (deviceTzChanged()) toast(`Time zone changed: showing ${tzCity(DEVICE_TZ)} time`);
    refresh(); syncNow(false); checkForUpdate();
  }
});
setInterval(() => {
  if (document.visibilityState === "visible" && deviceTzChanged()) { toast(`Time zone changed: showing ${tzCity(DEVICE_TZ)} time`); refresh(); }
}, 60000);
addEventListener("online", () => syncNow(false));

drawTimer();
// Debug/perf hook for testing: window.__focus.rpc(op, args)
window.__focus = { rpc, ready, checkForUpdate, swVersion, checkReminders, importIcs };
