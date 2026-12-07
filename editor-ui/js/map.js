// The one Leaflet map, and the modes screens put it in: browsing stops (named
// when zoomed in), showing a route, dragging a stop, placing a new stop, picking
// a stop, selecting stops for a station, reviewing a suggested station, reviewing
// a suspected coordinate, comparing two stops, and the small read-only insets.
// Also what the person chose to see (stations, routes, stops, station links),
// the chooser for stops that share one point, stops drawn where the active draft
// puts them, and the thin lines that tie each station to its platforms.
import {
  TILE_URL, TILE_ATTRIBUTION, TILE_REFERRER_POLICY, DEFAULT_VIEW, STOPS_MIN_ZOOM, LABELS_MIN_ZOOM, LABEL_GROUP_METRES,
} from "./config.js";
import { get, enc } from "./api.js";
import { state, pref, setPref, subscribe } from "./state.js";
import { debounce, decodePolyline, h, haversine, normName, fmtMetres, plural } from "./util.js";
import { touchedStops, draftedParents, draftStamp, draftTitle } from "./overlay.js";
import { nearestOnLine, compareAlong, stretchOf } from "./line.js";

const L = window.L;
let map;
let lines;                    // canvas for what is drawn but never clicked
let dots;                     // canvas for everything clickable
const layers = {};
let clickHandler = null;      // overrides the default "open stop" click
let picking = null;           // while picking one stop: the mode and banner to go back to
let bannerNow = [null, null];
let selection = null;         // Set of stop ids highlighted for station selection
let placeCleanup = null;
let geofenceCleanup = null;   // off()s the map click listener a polygon edit adds, if any
let lineEditCleanup = null;   // off()s what editing a map line by hand listens to
let lastStops = [];
let draftStops = [];
let draftKey = "";
let loadSeq = 0;
const moveListeners = new Set();
// While a suggested station or a merge is on the map, its own labels come
// first: stops it names get no ordinary label, and ordinary labels keep clear
// of its labels.
let quietIds = new Set();
let reserved = [];            // [{lat, lon, text, side}]
const ACTION = "#0b6660", INK = "#14252a", MUTED = "#536569", DRAFT_FILL = "#f2b42c", DRAFT_RING = "#7a5000";
const DANGER = "#b42318", FOCUS = "#1f5fbf";
const MAX_STOPS = 2000;
// What the person chose to see (the Show control): remembered in this browser.
const visible = { stations: true, routes: true, stops: true, links: true };
let layerNote = null;
let focusRow = null;          // the stop the panel is about: drawn even when its kind is hidden
let drawn = [];               // the stops on the map now, as drawn (drafted positions included)
let drawnStamp = -1;
let linkStation = null;       // a review's station: its links stand out though no stop panel is open
// What is known of a station beyond the loaded area, once per session and feed:
// "<feed>|<station>" -> {row, platforms}. Stops in the area always come first.
const linkCache = new Map();
const linkFetching = new Set();
const linkFailed = new Map();
const LINK_RETRY_MS = 30000;
const LINK_FETCHES = 4;

const text = (s) => h("span", s);

export function initMap() {
  const saved = pref("mapView", null);
  map = L.map("map", { zoomControl: true }).setView(
    saved ? [saved.lat, saved.lon] : [DEFAULT_VIEW.lat, DEFAULT_VIEW.lon],
    saved ? saved.zoom : DEFAULT_VIEW.zoom);
  // Leaflet hit-tests a canvas only against its own layers, and a canvas takes
  // every click over it. A second canvas stacked above the stops (the focus ring
  // and route lines each made one) left the stops under it unclickable. So lines
  // and rings go in a pane below that ignores the pointer, and everything
  // clickable shares the one canvas above it.
  const linePane = map.createPane("lines");
  linePane.style.zIndex = "390";
  linePane.style.pointerEvents = "none";
  map.createPane("dots").style.zIndex = "420";
  lines = L.canvas({ pane: "lines", padding: 0.3 });
  dots = L.canvas({ pane: "dots", padding: 0.3 });
  // the base map (docs section 30): OpenStreetMap at once, unless this browser
  // chose Google, whose address (with a session) the server gives
  if (pref("mapTiles", null) !== "google") setBase("osm");
  for (const name of ["links", "multi", "route", "proposal", "offLine", "gpsTrips", "review", "reviewRoute", "coord", "pair", "focus", "context", "stops", "drafted", "proposals", "coordPoints", "candidates", "edit", "select", "place", "geofence", "lineEdit", "labels"]) {
    layers[name] = L.layerGroup().addTo(map);
  }
  initLayerControl();
  // a change added to the draft moves, renames or removes stops on the map too
  subscribe(() => { if (draftStamp() !== drawnStamp) drawStops(); });
  map.on("moveend", () => {
    const c = map.getCenter();
    setPref("mapView", { lat: c.lat, lon: c.lng, zoom: map.getZoom() });
    redrawLabels();
    loadStops();
    moveListeners.forEach((fn) => fn());
  });
  // The side panel changes width with what it shows, and pages hide the map
  // altogether; keep Leaflet's idea of the map size in step with its box, or
  // tiles cover only part of the map.
  new ResizeObserver(() => map.invalidateSize()).observe(map.getContainer());
  // Google's map under Leaflet's follows it (section 30)
  map.on("move zoomend viewreset resize", () => syncGoogle());
  map.on("zoomanim", (ev) => syncGoogle(ev.center, ev.zoom));
  loadStops();
  loadBaseMaps();
  return map;
}

// ------------------------------------------------------------------ base map
// docs section 30. OpenStreetMap, or Google Maps through the Maps JavaScript API
// when the deployment has a key: GET map-tiles says which a person sees first
// and gives the key. Google's map is a plain google.maps.Map in a box under the
// Leaflet map - its own controls and gestures off, no tiles of ours on top -
// that follows Leaflet's centre and zoom; Leaflet keeps every overlay and every
// click. Google draws its own logo and copyright. One Google map per page,
// kept when the person switches away and back: a map load is what Google bills.
// The person's choice is kept in this browser.
let base = null;              // OpenStreetMap's tile layer, while it is the base
let baseName = null;          // "osm" | "google"
let tiles = { default: "osm", google: null, google_error: null };
let gmap = null;              // the Google map, once made
let gbox = null;              // the box it is drawn in, under the Leaflet map
let googleLoad = null;        // the Maps JavaScript API loading, once asked for

const osmLayer = () => L.tileLayer(TILE_URL, { maxZoom: 19, attribution: TILE_ATTRIBUTION, referrerPolicy: TILE_REFERRER_POLICY, baseMap: "osm" });
// Google's roadmap is drawn to zoom 21 almost everywhere these cities are
const GOOGLE_MAX_ZOOM = 21;

export const baseMap = () => baseName;
export const baseMaps = () => ({ ...tiles, current: baseName });

function setBase(name) {
  if (name === "google" && !tiles.google) name = "osm";
  if (name === baseName) return;
  baseName = name;
  const box = map.getContainer();
  if (name === "osm") {
    if (gbox) gbox.hidden = true;
    box.classList.remove("on-google");
    base = osmLayer().addTo(map);
    base.bringToBack();
    map.setMaxZoom(19);
  } else {
    if (base) map.removeLayer(base);
    base = null;
    box.classList.add("on-google");
    map.setMaxZoom(GOOGLE_MAX_ZOOM);
    showGoogle();
  }
  updateBaseChooser();
}

// Choose the base map, remembered in this browser.
export function chooseBaseMap(name) {
  setPref("mapTiles", name);
  setBase(name);
}

// Google refused the key or its script did not load: OpenStreetMap, and why.
function googleFailed(reason) {
  tiles = { ...tiles, google: null, google_error: reason };
  if (gbox) gbox.hidden = true;
  if (baseName === "google") setBase("osm");
  updateBaseChooser();
}

// The Maps JavaScript API, loaded the first time Google is shown. Google calls
// gm_authFailure when the key is refused (not enabled for the Maps JavaScript
// API, not allowed on this host, billing off).
function loadGoogle(g) {
  if (googleLoad) return googleLoad;
  googleLoad = new Promise((resolve, reject) => {
    window.gm_authFailure = () => googleFailed("Google refused the key for the Maps JavaScript API. Check that the API is enabled for the key's project, billing is on, and the key allows this host.");
    window.__gimsGoogleReady = () => resolve();
    const src = new URL(g.script_url, location.href);
    src.searchParams.set("key", g.key);
    src.searchParams.set("v", "weekly");
    src.searchParams.set("loading", "async");
    src.searchParams.set("callback", "__gimsGoogleReady");
    if (g.language) src.searchParams.set("language", g.language);
    if (g.region) src.searchParams.set("region", g.region);
    const script = document.createElement("script");
    script.src = src.toString();
    script.async = true;
    script.onerror = () => reject(new Error("Google's map script could not be loaded."));
    document.head.append(script);
  });
  return googleLoad;
}

async function showGoogle() {
  const g = tiles.google;
  if (!g) return;
  if (!gbox) {
    gbox = h("div.map-google", { "aria-hidden": "true" });
    map.getContainer().parentElement.insertBefore(gbox, map.getContainer());
  }
  gbox.hidden = false;
  if (!gmap) {
    try {
      await loadGoogle(g);
      const { Map } = await window.google.maps.importLibrary("maps");
      if (gmap) return;
      const c = map.getCenter();
      gmap = new Map(gbox, {
        center: { lat: c.lat, lng: c.lng }, zoom: map.getZoom(), mapTypeId: "roadmap",
        // a picture under Leaflet: Leaflet moves it, nothing on it is clicked
        disableDefaultUI: true, gestureHandling: "none", keyboardShortcuts: false, clickableIcons: false,
        isFractionalZoomEnabled: false, backgroundColor: "#dfe7e5",
      });
    } catch (e) {
      googleFailed(e.message || "Google's map could not be loaded.");
      return;
    }
  }
  syncGoogle();
}

// Leaflet leads: Google's camera jumps to Leaflet's view as it moves, and to
// a zoom's end as the zoom starts, so the two arrive together.
function syncGoogle(center = map.getCenter(), zoom = map.getZoom()) {
  if (!gmap || baseName !== "google") return;
  gmap.moveCamera({ center: { lat: center.lat, lng: center.lng }, zoom });
}

async function loadBaseMaps() {
  try {
    tiles = await get("map-tiles");
  } catch {
    tiles = { default: "osm", google: null, google_error: null };
  }
  setBase(pref("mapTiles", null) || tiles.default || "osm");
  updateBaseChooser();
}

let baseChooser = null;
function updateBaseChooser() {
  if (!baseChooser) return;
  const offered = !!tiles.google || !!tiles.google_error;
  baseChooser.hidden = !offered;
  baseChooser.querySelectorAll("input[name=base-map]").forEach((r) => {
    r.checked = r.value === baseName;
    if (r.value === "google") r.disabled = !tiles.google;
  });
  const note = baseChooser.querySelector(".base-note");
  note.hidden = !tiles.google_error;
  note.textContent = tiles.google_error ? `Google Maps is not available now: ${tiles.google_error}` : "";
}

export const getMap = () => map;

export function invalidate() {
  if (map) setTimeout(() => map.invalidateSize(), 0);
}

export function onMoveEnd(fn) {
  moveListeners.add(fn);
  return () => moveListeners.delete(fn);
}

export function zoom() {
  return map.getZoom();
}

// minLat,minLon,maxLat,maxLon of what is on screen
export function bbox() {
  const b = map.getBounds();
  return [b.getSouth(), b.getWest(), b.getNorth(), b.getEast()].map((x) => x.toFixed(6)).join(",");
}

export function fitPoints(points, { maxZoom = 18, pad = 0.35 } = {}) {
  const pts = points.filter((p) => p && p.lat != null).map((p) => [p.lat, p.lon]);
  if (!pts.length) return;
  if (pts.length === 1) map.setView(pts[0], Math.max(map.getZoom(), Math.min(maxZoom, 17)));
  else map.fitBounds(L.latLngBounds(pts).pad(pad), { maxZoom });
}

// ------------------------------------------------------------------ stops
const loadStops = debounce(async () => {
  const hint = document.getElementById("map-hint");
  if (!state.feedId || !map) return;
  const mine = ++loadSeq;
  if (map.getZoom() < STOPS_MIN_ZOOM) {
    lastStops = [];
    hint.hidden = false;
    drawStops();
    return;
  }
  hint.hidden = true;
  const area = bbox();
  try {
    let items = [], cursor = null;
    do {
      const page = await get(`feeds/${enc(state.feedId)}/stops?bbox=${area}&limit=500${cursor ? `&cursor=${enc(cursor)}` : ""}`);
      if (mine !== loadSeq) return;
      items = items.concat(page.items);
      cursor = page.next_cursor;
    } while (cursor && items.length < MAX_STOPS);
    lastStops = items;
    drawStops();
  } catch {
    /* auth or network errors are announced by the api module */
  }
}, 200);

export function refreshStops() {
  if (map) loadStops();
}

export function loadedStops() {
  return lastStops;
}

// Stops the current draft creates: drawn in amber, clickable, labelled.
export function setDraftStops(stops) {
  const key = stops.map((s) => `${s.stop_id}@${s.lat},${s.lon},${s.name}`).join("|");
  if (key === draftKey) return;
  draftKey = key;
  draftStops = stops;
  if (map) drawStops();
}

function stopTooltip(s, stack = 1, station = null) {
  const bits = [s.name];
  if (s.platform_code) bits.push(s.platform_code);
  if (s.description) bits.push(s.description.length > 90 ? `${s.description.slice(0, 88)}…` : s.description);
  if (s.location_type === 1) bits.push("station");
  else if (s.draft) bits.push("new, in your draft");
  else if (s.route_count != null) bits.push(`${s.route_count} route${s.route_count === 1 ? "" : "s"}`);
  if (s.unserviceable) bits.push("out of use: no bus calls here");
  if (s.pending) bits.push(s.pending.gone ? `goes away in draft “${draftTitle()}”, still live` : `${s.pending.moved ? "moved" : "renamed"} in draft “${draftTitle()}”, not live`);
  if (station) bits.push(station.parent_station ? `joins station ${station.parent_station} in draft “${draftTitle()}”, not live` : `leaves its station in draft “${draftTitle()}”, still live`);
  if (stack > 1) bits.push(`and ${plural(stack - 1, "other stop")} at this point: click to choose`);
  return text(bits.join(" · "));
}

// ------------------------------------------------------------------ what is shown
// The Show control: stations, routes and stops, each on or off. A hidden kind
// stays hidden as the map moves and as stops load; what the panel is about (the
// open stop, a stop being picked) is drawn anyway, and the control says so.
function initLayerControl() {
  const saved = pref("mapLayers", null);
  for (const k of Object.keys(visible)) if (saved && typeof saved[k] === "boolean") visible[k] = saved[k];
  layerNote = h("p.layer-note", { role: "status", hidden: true });
  const box = (key, label) => h("label.check", { for: `show-${key}` },
    h("input", { type: "checkbox", id: `show-${key}`, checked: visible[key], on: { change: (ev) => setLayerVisible(key, ev.target.checked) } }), ` ${label}`);
  const Control = L.Control.extend({
    // under the zoom buttons: the map's left edge is in view whatever the window's width
    options: { position: "topleft" },
    onAdd() {
      const radio = (value, label) => h("label.check", { for: `base-map-${value}` },
        h("input", { type: "radio", name: "base-map", id: `base-map-${value}`, value, on: { change: () => chooseBaseMap(value) } }), ` ${label}`);
      // offered once the server says Google is set up (section 30)
      baseChooser = h("div.base-maps", { role: "radiogroup", "aria-label": "Base map", hidden: true },
        h("span.base-title", "Map"), radio("osm", "OpenStreetMap"), radio("google", "Google Maps"), h("p.base-note", { hidden: true }));
      const el = h("fieldset.layer-toggle.leaflet-bar", { "aria-label": "Show on the map" },
        h("legend", "Show"), box("stations", "Stations"), box("routes", "Routes"), box("stops", "Stops"), box("links", "Station links"), layerNote, baseChooser);
      L.DomEvent.disableClickPropagation(el);
      L.DomEvent.disableScrollPropagation(el);
      return el;
    },
  });
  new Control().addTo(map);
  applyRouteVisibility();
}

function applyRouteVisibility() {
  for (const name of ["route", "reviewRoute", "multi"]) {
    if (visible.routes && !map.hasLayer(layers[name])) map.addLayer(layers[name]);
    if (!visible.routes && map.hasLayer(layers[name])) map.removeLayer(layers[name]);
  }
}

export function layerVisibility() {
  return { ...visible };
}

export function setLayerVisible(key, on) {
  if (!(key in visible)) return;
  visible[key] = !!on;
  setPref("mapLayers", { ...visible });
  const input = document.getElementById(`show-${key}`);
  if (input) input.checked = visible[key];
  applyRouteVisibility();
  drawStops();
}

// a stop must be clicked (picking one, choosing a station's stops): hiding them would strand the task
const stopsNeeded = () => !!(selection || (clickHandler && !clickHandler.positionOnly));
const kindShown = (s) => (s.location_type === 1 ? visible.stations : visible.stops);

function updateLayerNote() {
  if (!layerNote) return;
  const notes = [];
  if (!visible.routes && layers.route.getLayers().length) notes.push("The open route is not drawn: Routes is off.");
  if (!visible.routes && layers.multi.getLayers().length) notes.push("The routes are not drawn: Routes is off.");
  if ((!visible.stops || !visible.stations) && stopsNeeded()) notes.push("Every stop is drawn while you choose one on the map.");
  else if (focusRow && !kindShown(focusRow)) notes.push(`Only the open ${focusRow.location_type === 1 ? "station" : "stop"} is drawn: ${focusRow.location_type === 1 ? "Stations" : "Stops"} is off.`);
  if (visible.links && visible.stations && !visible.stops && !stopsNeeded()) notes.push("Station links run to a station's stops: they are not drawn while Stops is off.");
  layerNote.hidden = !notes.length;
  layerNote.textContent = notes.join(" ");
}

// ------------------------------------------------------------------ stops sharing a point
// Many stops carry exactly the same coordinate, and a click only ever reaches
// the marker on top. One marker stands for the point, with how many stops it
// holds; clicking it lists them so any can be chosen.
const pointKey = (s) => `${Number(s.lat).toFixed(6)},${Number(s.lon).toFixed(6)}`;

function stackAt(s) {
  const key = pointKey(s);
  const stack = drawn.filter((x) => pointKey(x) === key);
  if (!stack.some((x) => x.stop_id === s.stop_id)) stack.push(s);
  return stack.sort((a, b) => (b.location_type === 1) - (a.location_type === 1) || (b.route_count || 0) - (a.route_count || 0) || String(a.stop_id).localeCompare(String(b.stop_id)));
}

function choose(s) {
  if (clickHandler) clickHandler(s);
  else location.hash = `#/stop/${enc(s.stop_id)}`;
}

function openStack(stack) {
  const at = stack[0];
  const el = h("div.stack-picker", { role: "group", "aria-label": `${stack.length} stops at this point` },
    h("p.stack-title", `${stack.length} stops share this point`),
    h("ul", stack.map((s) => h("li", h("button.stack-item", {
      type: "button", "data-stop": s.stop_id, "aria-pressed": selection ? String(selection.has(s.stop_id)) : null,
      on: { click: () => { map.closePopup(); choose(s); } },
    },
    h("span.stack-name", s.name || s.stop_id),
    h("span.stack-meta", [s.stop_id, s.location_type === 1 ? "station" : s.draft ? "new in your draft" : plural(s.route_count || 0, "route"),
      s.platform_code || null, s.parent_station ? `in station ${s.parent_station}` : null].filter(Boolean).join(" · ")))))));
  L.popup({ className: "stack-popup", maxWidth: 320, minWidth: 220, autoPan: true, closeButton: true })
    .setLatLng([at.lat, at.lon]).setContent(el).openOn(map);
  el.querySelector("button")?.focus({ preventScroll: true });
}

function stopClicked(s) {
  // a click that only wants the place (a review's pin) has nothing to choose between
  const stack = clickHandler && clickHandler.positionOnly ? [s] : stackAt(s);
  if (stack.length > 1) openStack(stack);
  else choose(stack[0] && stack[0].stop_id === s.stop_id ? stack[0] : s);
}

function drawStops() {
  layers.stops.clearLayers();
  drawnStamp = draftStamp();
  const forced = stopsNeeded();
  const pool = [...draftStops, ...lastStops];
  if (focusRow && !kindShown(focusRow) && !pool.some((s) => s.stop_id === focusRow.stop_id)) pool.push(focusRow);
  // stops the draft moves, renames or removes are drawn as the draft leaves them
  const drafted = touchedStops(pool);
  const seen = new Set();
  drawn = [];
  for (const live of pool) {
    if (seen.has(live.stop_id)) continue;
    seen.add(live.stop_id);
    const o = drafted.get(live.stop_id);
    const s = o ? { ...o.row, pending: o } : live;
    if (forced || kindShown(s) || (focusRow && focusRow.stop_id === s.stop_id)) drawn.push(s);
  }
  const joining = draftedParents(drawn);
  const points = new Map();
  for (const s of drawn) {
    const key = pointKey(s);
    if (!points.has(key)) points.set(key, []);
    points.get(key).push(s);
  }
  for (const stack of points.values()) {
    // the marker looks like the stop that matters most here: a selected one, a station, the busiest
    const s = stack.find((x) => selection && selection.has(x.stop_id)) || stackAt(stack[0])[0];
    const selected = selection && stack.some((x) => selection.has(x.stop_id));
    const isStation = s.location_type === 1;
    const amber = s.draft || (s.pending && !s.pending.gone);
    const going = s.pending && s.pending.gone;
    // out of use: still on the map, in grey, since no bus calls there
    const outOfUse = !!s.unserviceable && !amber && !going;
    const m = L.circleMarker([s.lat, s.lon], {
      renderer: dots,
      bubblingMouseEvents: false,
      radius: isStation || selected ? 8 : 6,
      color: selected ? ACTION : isStation ? INK : amber ? DRAFT_RING : going ? MUTED : outOfUse ? MUTED : "#ffffff",
      weight: selected ? 4 : 2,
      dashArray: going ? "2 3" : null,
      fillColor: amber ? DRAFT_FILL : going ? "#ffffff" : isStation ? "#ffffff" : selected ? ACTION
        : outOfUse ? MUTED : s.parent_station ? INK : ACTION,
      fillOpacity: 1,
      stopIds: stack.map((x) => x.stop_id),
    });
    m.bindTooltip(stopTooltip(s, stack.length, joining.get(s.stop_id)), { direction: "top", offset: [0, -6] });
    m.on("click", () => stopClicked(s));
    m.addTo(layers.stops);
    if (stack.length > 1) {
      L.marker([s.lat, s.lon], {
        icon: L.divIcon({ className: "stack-badge-wrap", html: `<span class="stack-badge">${stack.length}</span>`, iconSize: [0, 0] }),
        interactive: false, keyboard: false, stackOf: stack.length,
      }).addTo(layers.stops);
    }
  }
  // where a stop the draft moves is live now: a faint ring, tied to its drafted place
  for (const o of drafted.values()) {
    if (!o.moved || !drawn.some((s) => s.stop_id === o.live.stop_id)) continue;
    L.polyline([[o.live.lat, o.live.lon], [o.row.lat, o.row.lon]], { renderer: lines, color: DRAFT_RING, weight: 2, dashArray: "3 5", opacity: 0.8, interactive: false }).addTo(layers.stops);
    L.circleMarker([o.live.lat, o.live.lon], { renderer: lines, radius: 6, color: MUTED, weight: 2, dashArray: "2 3", fillColor: "#ffffff", fillOpacity: 0.7, interactive: false, ghostOf: o.live.stop_id }).addTo(layers.stops);
  }
  updateLayerNote();
  redrawLabels();
  drawLinks();
}

// ------------------------------------------------------------------ station links
// A thin line from every station on the map to each of its platforms, so it is
// plain which stops belong to which station. They need Stations and "Station
// links" on, run to the platforms that are drawn, sit under the markers and take
// no clicks. The open station's (or the open platform's station's) stand out and
// the rest are faint. They follow the active draft: a stop or station the draft
// moves is tied where the draft puts it, a stop it takes into a station is tied
// to that station, one it takes out is not - each of those in the draft's amber,
// dashed, like everything else that is pending.
const linkKey = (sid) => `${state.feedId}|${sid}`;

function linkFocus() {
  if (linkStation) return linkStation;
  if (!focusRow) return null;
  if (focusRow.location_type === 1) return focusRow.stop_id;
  const drafted = draftedParents([focusRow]).get(focusRow.stop_id);
  return drafted ? drafted.parent_station : focusRow.parent_station || null;
}

// What the panel already read about a station is kept: a station's detail has
// its platforms, a platform's has its station's row.
function rememberStation(stop) {
  if (!stop || !stop.stop_id || !state.feedId) return;
  if (stop.location_type === 1 && Array.isArray(stop.children)) linkCache.set(linkKey(stop.stop_id), { row: stop, platforms: stop.children });
  else if (stop.parent && stop.parent.stop_id && !linkCache.has(linkKey(stop.parent.stop_id))) linkCache.set(linkKey(stop.parent.stop_id), { row: stop.parent, platforms: null });
}

// One read per station, ever: its row and platforms (the stop endpoint) when the
// station itself is out of the area, else its platforms (`?station=`).
function fetchStation(sid, haveRow) {
  const key = linkKey(sid);
  if (linkFetching.has(key) || linkFetching.size >= LINK_FETCHES) return;
  if (Date.now() - (linkFailed.get(key) || 0) < LINK_RETRY_MS) return;
  linkFetching.add(key);
  const feed = enc(state.feedId);
  const known = linkCache.get(key) || {};
  const read = haveRow
    ? get(`feeds/${feed}/stops?station=${enc(sid)}&limit=500`).then((page) => ({ row: known.row || null, platforms: page.items }))
    : get(`feeds/${feed}/stops/${enc(sid)}`).then((d) => ({ row: d, platforms: Array.isArray(d.children) ? d.children : [] }));
  read.then((entry) => linkCache.set(key, entry), () => linkFailed.set(key, Date.now()))
    .finally(() => { linkFetching.delete(key); redrawLinksSoon(); });
}

const redrawLinksSoon = debounce(() => { if (map) drawLinks(); }, 60);

function drawLinks() {
  layers.links.clearLayers();
  if (!visible.links || !visible.stations || map.getZoom() < STOPS_MIN_ZOOM) return;
  const at = new Map(drawn.map((s) => [s.stop_id, s]));
  const joining = draftedParents(drawn);
  const stations = new Map();           // station id -> Map(stop id -> {stop, pending})
  const group = (sid) => { if (!stations.has(sid)) stations.set(sid, new Map()); return stations.get(sid); };
  for (const s of drawn) {
    if (s.pending && s.pending.gone) continue;
    if (s.location_type === 1) { group(s.stop_id); continue; }
    const drafted = joining.get(s.stop_id);
    const sid = drafted ? drafted.parent_station : s.parent_station;
    if (sid) group(sid).set(s.stop_id, { stop: s, pending: !!drafted || !!(s.pending && s.pending.moved) });
  }
  const focus = linkFocus();
  for (const [sid, platforms] of stations) {
    const known = linkCache.get(linkKey(sid));
    // the station's point: where it is drawn, where the draft creates it, or where it was read
    let station = at.get(sid) || null;
    let pendingStation = !!(station && station.pending && station.pending.moved);
    if (!station) {
      const made = [...platforms.values()].map((x) => joining.get(x.stop.stop_id)).find((j) => j && j.change.op === "create" && j.change.after && j.change.after.lat != null);
      if (made) { station = { stop_id: sid, lat: made.change.after.lat, lon: made.change.after.lon }; pendingStation = true; }
    }
    if (!station && known && known.row) {
      const o = touchedStops([known.row]).get(sid);
      if (o && o.gone) continue;
      station = o ? o.row : known.row;
      pendingStation = !!(o && o.moved);
    }
    // platforms beyond the loaded area, once they have been read
    if (known && known.platforms && (visible.stops || stopsNeeded())) {
      const away = known.platforms.filter((c) => !at.has(c.stop_id) && !lastStops.some((x) => x.stop_id === c.stop_id));
      const moved = touchedStops(away);
      const leaving = draftedParents(away);
      for (const c of away) {
        const o = moved.get(c.stop_id);
        if ((o && o.gone) || leaving.has(c.stop_id)) continue;
        platforms.set(c.stop_id, { stop: o ? o.row : c, pending: !!(o && o.moved) });
      }
    }
    // is anything of this station still unread? Its point, or (by the count the
    // stop list gives a station) some of its platforms
    const live = at.get(sid);
    const have = lastStops.filter((x) => x.parent_station === sid).length;
    const count = live && live.platform_count != null ? live.platform_count : null;
    if (!station) fetchStation(sid, false);
    else if (live && !(known && known.platforms) && (count == null || have < count)) fetchStation(sid, true);
    if (!station || station.lat == null) continue;
    const strong = focus === sid;
    for (const { stop, pending } of platforms.values()) {
      const amber = pending || pendingStation;
      L.polyline([[station.lat, station.lon], [stop.lat, stop.lon]], {
        renderer: lines, interactive: false, color: amber ? DRAFT_RING : INK, weight: strong ? 3 : amber ? 2 : 1.5, opacity: strong ? 0.9 : amber ? 0.75 : 0.45,
        dashArray: amber ? "3 5" : null, stationLink: sid, platform: stop.stop_id, pendingLink: amber, strongLink: strong,
      }).addTo(layers.links);
    }
  }
}

// One label per place: the platforms of a station share the station's label,
// and same-named stops within LABEL_GROUP_METRES (the two kerbs of one road)
// share one. Stations, then the stops with most routes, get space first; a
// label that would overlap one already placed is left out (the stop still
// names itself on hover).
function labelGroups(stops) {
  const stations = new Map();
  const loose = [];
  for (const s of stops) {
    const sid = s.location_type === 1 ? s.stop_id : s.parent_station;
    if (!sid) { loose.push(s); continue; }
    if (!stations.has(sid)) stations.set(sid, { station: null, members: [] });
    const g = stations.get(sid);
    if (s.location_type === 1) g.station = s; else g.members.push(s);
  }
  const centre = (ms) => ({ lat: ms.reduce((a, m) => a + m.lat, 0) / ms.length, lon: ms.reduce((a, m) => a + m.lon, 0) / ms.length });
  const groups = [];
  for (const g of stations.values()) {
    const at = g.station || centre(g.members);
    groups.push({ name: (g.station || g.members[0]).name, lat: at.lat, lon: at.lon, weight: 1e6 + g.members.length });
  }
  const named = [];
  loose.sort((a, b) => (b.route_count || 0) - (a.route_count || 0));
  for (const s of loose) {
    const key = normName(s.name);
    const g = named.find((x) => x.key === key && haversine(x.lat, x.lon, s.lat, s.lon) <= LABEL_GROUP_METRES);
    if (g) {
      g.members.push(s);
      Object.assign(g, centre(g.members));
      g.weight += s.route_count || 0;
    } else {
      named.push({ key, name: s.name, lat: s.lat, lon: s.lon, members: [s], weight: s.route_count || 0 });
    }
  }
  // differently named stops on exactly one point would print over each other:
  // one label names the busiest and counts the rest (the marker lists them)
  const byPoint = new Map();
  for (const g of [...groups, ...named]) {
    const key = pointKey(g);
    const first = byPoint.get(key);
    if (!first) { byPoint.set(key, { ...g, extra: 0 }); continue; }
    const [top, other] = g.weight > first.weight ? [g, first] : [first, g];
    byPoint.set(key, { ...top, weight: top.weight + other.weight, extra: (first.extra || 0) + 1 });
  }
  return [...byPoint.values()].map((g) => (g.extra ? { ...g, name: `${g.name} +${g.extra}` } : g)).sort((a, b) => b.weight - a.weight);
}

const labelBox = (lat, lon, textValue, side = "right") => {
  const p = map.latLngToContainerPoint([lat, lon]);
  const w = Math.min(280, 12 + textValue.length * 7);
  return { x: side === "right" ? p.x + 10 : p.x - 14 - w, y: p.y - 10, w, h: 20 };
};

// Labels on the map now, by place, so a redraw keeps the ones that stay put
// (Leaflet takes a removed tooltip off the page only 200 ms later).
const shownLabels = new Map();

function redrawLabels() {
  if (!map) return;
  const want = new Map();
  if (map.getZoom() >= LABELS_MIN_ZOOM) {
    const bounds = map.getBounds().pad(0.05);
    const pool = drawn.filter((s) => bounds.contains([s.lat, s.lon]) && !quietIds.has(s.stop_id));
    const size = map.getSize();
    const placed = reserved.map((r) => labelBox(r.lat, r.lon, r.text, r.side));
    for (const g of labelGroups(pool)) {
      const p = map.latLngToContainerPoint([g.lat, g.lon]);
      const box = { x: p.x + 10, y: p.y - 10, w: Math.min(280, 12 + g.name.length * 7), h: 20 };
      if (box.x > size.x || box.y > size.y || box.x + box.w < 0 || box.y + box.h < 0) continue;
      if (placed.some((b) => b.x < box.x + box.w && box.x < b.x + b.w && b.y < box.y + box.h && box.y < b.y + b.h)) continue;
      placed.push(box);
      want.set(`${g.name}|${g.lat.toFixed(6)}|${g.lon.toFixed(6)}`, g);
    }
  }
  for (const [key, tooltip] of shownLabels) {
    if (!want.has(key)) {
      layers.labels.removeLayer(tooltip);
      shownLabels.delete(key);
    }
  }
  for (const [key, g] of want) {
    if (shownLabels.has(key)) continue;
    const tooltip = L.tooltip({ permanent: true, direction: "right", offset: [9, 0], className: "stop-label", interactive: false, opacity: 1 })
      .setLatLng([g.lat, g.lon]).setContent(text(g.name));
    layers.labels.addLayer(tooltip);
    shownLabels.set(key, tooltip);
  }
}

// ------------------------------------------------------------------ focus
export function focusStop(stop, { zoom: z = 17 } = {}) {
  layers.focus.clearLayers();
  const had = focusRow;
  focusRow = stop && stop.lat != null && stop.stop_id ? stop : null;
  rememberStation(stop);
  if (!stop || stop.lat == null) { drawLinks(); return; }
  L.circleMarker([stop.lat, stop.lon], { renderer: lines, radius: 14, color: ACTION, weight: 3, fill: false, interactive: false })
    .addTo(layers.focus);
  if (!map.getBounds().pad(-0.2).contains([stop.lat, stop.lon]) || map.getZoom() < STOPS_MIN_ZOOM) {
    map.setView([stop.lat, stop.lon], Math.max(map.getZoom(), z));
  }
  // with its kind hidden, the open stop is the one marker still drawn
  if ((focusRow && !kindShown(focusRow)) || (had && !kindShown(had))) drawStops();
  else { updateLayerNote(); drawLinks(); }
}

export function clearFocus() {
  layers.focus.clearLayers();
  layers.drafted.clearLayers();
  layers.context.clearLayers();
  const had = focusRow;
  focusRow = null;
  if (had && !kindShown(had)) drawStops();
  else { updateLayerNote(); drawLinks(); }
}

// A stop as its draft leaves it, beside where it is live: a faint ring on the
// live point tied to an amber marker on each drafted one. `points` are
// [{lat, lon, label}] (overlay.draftedPoints), `live` the live position or null.
export function showDrafted(points, { live = null } = {}) {
  layers.drafted.clearLayers();
  if (!points || !points.length) return;
  const label = (p, words, cls) => L.tooltip({ permanent: true, direction: "left", offset: [-12, 0], className: `coord-label ${cls}`, interactive: false, opacity: 1 })
    .setLatLng([p.lat, p.lon]).setContent(text(words)).addTo(layers.drafted);
  if (live) {
    L.circleMarker([live.lat, live.lon], { renderer: lines, radius: 8, color: MUTED, weight: 2, dashArray: "3 4", fillColor: "#ffffff", fillOpacity: 0.8, interactive: false, draftedKind: "live" }).addTo(layers.drafted);
    label(live, "Live position", "muted");
  }
  for (const p of points) {
    if (live) L.polyline([[live.lat, live.lon], [p.lat, p.lon]], { renderer: lines, color: DRAFT_RING, weight: 2, dashArray: "4 6", interactive: false }).addTo(layers.drafted);
    L.circleMarker([p.lat, p.lon], { renderer: lines, radius: 9, color: DRAFT_RING, weight: 3, fillColor: DRAFT_FILL, fillOpacity: 1, interactive: false, draftedKind: "drafted" }).addTo(layers.drafted);
    label(p, p.label || "In the draft", "drafted");
  }
}

// Stops worth a glance beside the open one (same-named stops nearby): a faint
// halo under the ordinary markers. The halo takes no clicks, so the stop's own
// marker (and the chooser, where several share the point) keeps working.
export function showFaint(stops) {
  layers.context.clearLayers();
  for (const s of stops || []) {
    if (s.lat == null) continue;
    L.circleMarker([s.lat, s.lon], { renderer: lines, radius: 12, color: FOCUS, weight: 2, opacity: 0.6, dashArray: "3 4", fillColor: FOCUS, fillOpacity: 0.14, interactive: false, faintStop: s.stop_id })
      .addTo(layers.context);
  }
}

// ------------------------------------------------------------------ routes
/// The layer group of that name, made the first time it is asked for. Most are
/// made at startup; a page that draws several lines at once (stages beside each
/// other on a review) names one per line and gets them this way.
function groupFor(name) {
  if (!layers[name]) layers[name] = L.layerGroup().addTo(map);
  return layers[name];
}

export function showRoute(route, { fit = true, layer = "route", dashed = false, color, weight = 5, markers = true } = {}) {
  const group = groupFor(layer);
  group.clearLayers();
  const served = route.rows.filter((r) => r.stop_type !== "ROUTE CORRECTION" && r.lat != null);
  let line = null;
  if (route.encoded_polyline) {
    try { line = decodePolyline(route.encoded_polyline); } catch { line = null; }
  }
  const lineColor = color || route.color || INK;
  if (line && line.length > 1) {
    L.polyline(line, { renderer: lines, color: lineColor, weight, opacity: 0.85, dashArray: dashed ? "8 8" : null, interactive: false, routeLine: layer }).addTo(group);
  } else if (served.length > 1) {
    L.polyline(served.map((r) => [r.lat, r.lon]), { renderer: lines, color: lineColor, weight: Math.max(2, weight - 2), opacity: 0.6, dashArray: "4 8", interactive: false, routeLine: layer }).addTo(group);
  }
  if (markers) {
    route.rows.forEach((r, i) => {
      if (r.stop_type === "ROUTE CORRECTION") {
        if (r.marker_lat == null) return;
        L.marker([r.marker_lat, r.marker_lon], {
          icon: L.divIcon({ className: "", html: '<div class="marker-pin"></div>', iconSize: [10, 10] }),
          keyboard: false, interactive: false,
        }).addTo(group);
        return;
      }
      if (r.lat == null) return;
      const isNew = r.stop_type === "NEW STOP";
      L.circleMarker([r.lat, r.lon], {
        renderer: dots,
        bubblingMouseEvents: false,
        routeStop: layer,
        radius: isNew ? 7 : 5,
        color: r.stop_type === "JUMP STOP" ? MUTED : INK,
        weight: 2,
        dashArray: r.stop_type === "JUMP STOP" ? "2 2" : null,
        fillColor: isNew ? INK : "#ffffff",
        fillOpacity: 1,
      })
        .bindTooltip(text(`${i + 1}. ${r.stop_name || r.stop_id}${isNew ? ` (stage ${r.stage_no})` : ""}`), { direction: "top" })
        .on("click", () => stopClicked({ stop_id: r.stop_id, name: r.stop_name, lat: r.lat, lon: r.lon, parent_station: r.parent_station, location_type: 0 }))
        .addTo(group);
    });
  }
  if (fit) {
    const pts = line && line.length > 1 ? line : served.map((r) => [r.lat, r.lon]);
    if (pts.length) map.fitBounds(L.latLngBounds(pts).pad(0.08), { maxZoom: 16 });
  }
  updateLayerNote();
}

export function clearRoute(layer = "route") {
  if (layers[layer]) layers[layer].clearLayers();
  updateLayerNote();
}

// Several routes at once (docs section 29), each in its own colour:
// [{key, route, color, dashed}]. A route's map line, or dashed through its
// stops when it has none; a chip with its number where it starts; and, with
// `stops`, its stops in its colour. `focus` (a key) draws that route on top,
// thicker, and fades the rest. Cleared by endModes(), like any page's overlay.
export function showRoutes(list, { focus = null, stops = false, fit = false } = {}) {
  const group = layers.multi;
  group.clearLayers();
  const order = [...list].sort((a, b) => (a.key === focus) - (b.key === focus));
  for (const item of order) {
    const { route, color } = item;
    const faded = focus != null && item.key !== focus;
    const served = (route.rows || []).filter((r) => r.stop_type !== "ROUTE CORRECTION" && r.lat != null);
    const line = routeLine(route);
    const pts = line || served.map((r) => [r.lat, r.lon]);
    if (pts.length > 1) {
      L.polyline(pts, {
        renderer: lines, color, weight: item.key === focus ? 7 : 4, opacity: faded ? 0.25 : 0.9,
        // past the palette's ten colours a route is told apart by its dashes:
        // a line solid or long-dashed, no line short-dashed or dash-dotted
        dashArray: !line ? (item.dashed ? "10 4 2 4" : "3 7") : item.dashed ? "12 6" : null, interactive: false, multiRoute: item.key,
      }).addTo(group);
    }
    if (stops) {
      served.forEach((r) => {
        L.circleMarker([r.lat, r.lon], {
          renderer: dots, bubblingMouseEvents: false, radius: 4, color, weight: 2, fillColor: "#ffffff", fillOpacity: 1,
          opacity: faded ? 0.35 : 1, multiStop: item.key,
        })
          .bindTooltip(text(`${route.short_name || route.route_id}: ${r.stop_name || r.stop_id}`), { direction: "top" })
          .on("click", () => stopClicked({ stop_id: r.stop_id, name: r.stop_name, lat: r.lat, lon: r.lon, parent_station: r.parent_station, location_type: 0 }))
          .addTo(group);
      });
    }
    if (pts.length) {
      L.marker(pts[0], {
        icon: L.divIcon({ className: "", html: h("span.route-chip", { style: `background:${color}` }, route.short_name || route.route_id), iconSize: null }),
        interactive: false, keyboard: false, opacity: faded ? 0.4 : 1, zIndexOffset: item.key === focus ? 1000 : 0, routeChip: item.key,
      }).addTo(group);
    }
  }
  if (fit) fitRoutes(list);
  updateLayerNote();
}

// A route's map line as points, or null when it has none to draw.
function routeLine(route) {
  try {
    const line = route.encoded_polyline ? decodePolyline(route.encoded_polyline) : null;
    return line && line.length > 1 ? line : null;
  } catch {
    return null;
  }
}

// Fit the map to the routes of a showRoutes() list: their lines, or their stops.
export function fitRoutes(list) {
  const all = [];
  for (const { route } of list) {
    const line = routeLine(route);
    if (line) all.push(...line);
    else (route.rows || []).forEach((r) => { if (r.lat != null && r.stop_type !== "ROUTE CORRECTION") all.push([r.lat, r.lon]); });
  }
  if (all.length) map.fitBounds(L.latLngBounds(all).pad(0.08), { maxZoom: 16 });
}

// A day's trips from the buses' GPS (docs section 17.8), each in its own
// colour; the chosen one (an index into `trips`) thicker and on top, the rest
// faded. Cleared with clearRoute("gpsTrips").
export const TRIP_COLORS = ["#1f5fbf", "#b42318", "#0b6660", "#a15c00", "#6b3fa0", "#c2410c", "#0e7490", "#be185d", "#4d7c0f", "#374151"];
// `ends`: mark where each line starts (a hollow dot) and ends (a filled one),
// for a bus's runs, where which way it drove is the point.
export function showGpsTrips(trips, { selected = null, fit = false, ends = false } = {}) {
  const group = layers.gpsTrips;
  group.clearLayers();
  const all = [];
  const order = trips.map((_, i) => i).sort((a, b) => (a === selected) - (b === selected));
  for (const i of order) {
    let pts = null;
    try { pts = decodePolyline(trips[i].encoded_polyline); } catch { pts = null; }
    if (!pts || pts.length < 2) continue;
    const on = selected === i;
    const color = TRIP_COLORS[i % TRIP_COLORS.length];
    const opacity = selected == null || on ? 0.85 : 0.2;
    L.polyline(pts, {
      renderer: lines, color, weight: on ? 6 : 3, opacity, interactive: false, gpsTrip: i,
    }).addTo(group);
    if (ends) {
      L.circleMarker(pts[0], { renderer: lines, radius: on ? 7 : 5, color, weight: 3, opacity, fillColor: "#ffffff", fillOpacity: opacity, interactive: false, gpsTripEnd: "start" }).addTo(group);
      L.circleMarker(pts[pts.length - 1], { renderer: lines, radius: on ? 7 : 5, color, weight: 2, opacity, fillColor: color, fillOpacity: opacity, interactive: false, gpsTripEnd: "end" }).addTo(group);
    }
    all.push(...pts);
  }
  if (fit && all.length) map.fitBounds(L.latLngBounds(all).pad(0.08), { maxZoom: 16 });
  updateLayerNote();
}

// ------------------------------------------------------------------ modes
function banner(message, onCancel) {
  bannerNow = [message, onCancel];
  const el = document.getElementById("map-banner");
  if (!message) {
    el.hidden = true;
    el.replaceChildren();
    return;
  }
  el.replaceChildren(h("span", message),
    ...(onCancel ? [h("button.btn.quiet.small", { type: "button", on: { click: onCancel } }, "Cancel")] : []));
  el.hidden = false;
}

export function endModes() {
  clickHandler = null;
  picking = null;
  selection = null;
  linkStation = null;
  if (placeCleanup) placeCleanup();
  placeCleanup = null;
  if (geofenceCleanup) geofenceCleanup();
  geofenceCleanup = null;
  if (lineEditCleanup) lineEditCleanup();
  lineEditCleanup = null;
  for (const name of ["edit", "select", "candidates", "pair", "review", "reviewRoute", "proposals", "coord", "coordPoints", "drafted", "context", "proposal", "offLine", "geofence", "lineEdit", "multi"]) layers[name].clearLayers();
  map.closePopup();
  quietIds = new Set();
  reserved = [];
  banner(null);
  drawStops();
}

// ---------------------------------------------------------- geofence shapes

const GEOFENCE_HANDLE = L.divIcon({ className: "", html: '<div class="geofence-handle"></div>', iconSize: [12, 12] });
const GEOFENCE_VERTEX = L.divIcon({ className: "", html: '<div class="geofence-vertex"></div>', iconSize: [14, 14] });

export function destPoint(lat, lon, distM, bearingDeg) {
  const R = 6371000, br = (bearingDeg * Math.PI) / 180;
  const la1 = (lat * Math.PI) / 180, lo1 = (lon * Math.PI) / 180;
  const d = distM / R;
  const la2 = Math.asin(Math.sin(la1) * Math.cos(d) + Math.cos(la1) * Math.sin(d) * Math.cos(br));
  const lo2 = lo1 + Math.atan2(Math.sin(br) * Math.sin(d) * Math.cos(la1), Math.cos(d) - Math.sin(la1) * Math.sin(la2));
  return { lat: (la2 * 180) / Math.PI, lon: (((lo2 * 180) / Math.PI + 540) % 360) - 180 };
}

// A stop's geofence, read-only: the circle or polygon it already has, drawn
// for context while browsing. Cleared by the next endModes() (a new stop, a
// route shown, an edit started), same as every other contextual overlay.
export function showGeofence(geofence) {
  layers.geofence.clearLayers();
  if (!geofence) return;
  if (geofence.shape === "polygon" && geofence.polygon) {
    L.polygon(geofence.polygon.map((p) => [p.lat, p.lon]), { renderer: lines, color: ACTION, weight: 2, fillColor: ACTION, fillOpacity: 0.08, interactive: false })
      .addTo(layers.geofence);
  } else if (geofence.radius_m) {
    L.circle([geofence.lat, geofence.lon], { renderer: lines, radius: geofence.radius_m, color: ACTION, weight: 2, fillColor: ACTION, fillOpacity: 0.08, interactive: false })
      .addTo(layers.geofence);
  }
}

// Edit a circular geofence: drag the centre pin to move it, drag the small
// handle to resize. onChange({lat, lon, radius_m}) fires on every drag.
// Returns set(lat, lon, radius_m) so typed values move the shapes too.
export function editGeofenceCircle(center, radiusM, onChange) {
  endModes();
  const circle = L.circle([center.lat, center.lon], { renderer: lines, radius: radiusM, color: ACTION, weight: 2, fillColor: ACTION, fillOpacity: 0.12 }).addTo(layers.geofence);
  const centerPin = L.marker([center.lat, center.lon], {
    draggable: true, autoPan: true,
    icon: L.divIcon({ className: "", html: '<div class="stop-pin"></div>', iconSize: [16, 16] }),
    title: "Drag to move the centre",
  }).addTo(layers.geofence);
  const edge = destPoint(center.lat, center.lon, radiusM, 90);
  const handle = L.marker([edge.lat, edge.lon], {
    draggable: true, autoPan: true, icon: GEOFENCE_HANDLE, title: "Drag to resize the radius",
  }).addTo(layers.geofence);
  const fire = () => {
    const c = centerPin.getLatLng();
    onChange({ lat: c.lat, lon: c.lng, radius_m: Math.round(circle.getRadius()) });
  };
  let lastCenter = centerPin.getLatLng();
  centerPin.on("drag", () => {
    const c = centerPin.getLatLng();
    circle.setLatLng(c);
    // Move the handle by the same offset as the centre, so it keeps pointing
    // the same way and the radius (their distance apart) does not change.
    const h = handle.getLatLng();
    handle.setLatLng([h.lat + (c.lat - lastCenter.lat), h.lng + (c.lng - lastCenter.lng)]);
    lastCenter = c;
    fire();
  });
  handle.on("drag", () => {
    const c = circle.getLatLng();
    const r = Math.max(1, c.distanceTo(handle.getLatLng()));
    circle.setRadius(r);
    fire();
  });
  banner("Drag the centre pin to move the geofence, or the small handle to resize it.", null);
  return (lat, lon, radius_m) => {
    circle.setLatLng([lat, lon]);
    circle.setRadius(radius_m);
    centerPin.setLatLng([lat, lon]);
    lastCenter = L.latLng(lat, lon);
    const e = destPoint(lat, lon, radius_m, 90);
    handle.setLatLng([e.lat, e.lon]);
  };
}

// Edit a custom-shape geofence: click the map to add a point, drag a point to
// move it, double-click a point to remove it (at least 3 must remain).
// onChange([{lat, lon}, ...]) fires on every change. Returns
// replace([{lat, lon}, ...]) so a shape switch or typed edit redraws it.
export function editGeofencePolygon(points, onChange) {
  endModes();
  let pts = points.map((p) => ({ lat: p.lat, lon: p.lon }));
  const poly = L.polygon(pts.map((p) => [p.lat, p.lon]), { renderer: lines, color: ACTION, weight: 2, fillColor: ACTION, fillOpacity: 0.12 }).addTo(layers.geofence);
  let handles = [];
  const redraw = () => poly.setLatLngs(pts.map((p) => [p.lat, p.lon]));
  const fire = () => onChange(pts.map((p) => ({ ...p })));
  function rebuildHandles() {
    handles.forEach((m) => layers.geofence.removeLayer(m));
    handles = pts.map((p, i) => {
      const m = L.marker([p.lat, p.lon], { draggable: true, autoPan: true, icon: GEOFENCE_VERTEX, title: "Drag to move, double-click to remove" }).addTo(layers.geofence);
      m.on("drag", () => { const ll = m.getLatLng(); pts[i] = { lat: ll.lat, lon: ll.lng }; redraw(); fire(); });
      m.on("dblclick", () => {
        if (pts.length <= 3) { banner("A custom shape needs at least 3 points.", null); return; }
        pts.splice(i, 1);
        redraw();
        rebuildHandles();
        fire();
      });
      return m;
    });
  }
  rebuildHandles();
  const onMapClick = (ev) => {
    pts.push({ lat: ev.latlng.lat, lon: ev.latlng.lng });
    redraw();
    rebuildHandles();
    fire();
  };
  map.on("click", onMapClick);
  geofenceCleanup = () => map.off("click", onMapClick);
  banner("Click the map to add a point, drag a point to move it, double-click a point to remove it.", null);
  return (newPoints) => {
    pts = newPoints.map((p) => ({ lat: p.lat, lon: p.lon }));
    redraw();
    rebuildHandles();
  };
}

// ---------------------------------------------------------- a map line by hand
// docs section 28. Stops the line passes by, ringed in red with how far.
export function showOffLine(stops) {
  layers.offLine.clearLayers();
  for (const s of stops || []) {
    L.circleMarker([s.lat, s.lon], { renderer: lines, radius: 13, color: DANGER, weight: 2.5, dashArray: "4 3", fill: false, interactive: false, offLine: s.stop_id })
      .addTo(layers.offLine);
  }
}

// Handles are drawn for the points on screen, up to this many: a GPS line has
// thousands, and zooming in is how to reach one.
export const LINE_HANDLES_MAX = 400;
const LINE_VERTEX = L.divIcon({ className: "", html: '<div class="line-vertex"></div>', iconSize: [12, 12] });
const LINE_MID = L.divIcon({ className: "", html: '<div class="line-mid"></div>', iconSize: [10, 10] });
const stretchIcon = (text, cls) => L.divIcon({ className: "", html: `<div class="${cls}">${text}</div>`, iconSize: [22, 22] });
// how near the line, on screen, a click must be to pick a place on it
const PICK_PX = 30;

// Edit a route's map line: drag a point to move it, drag the faint handle
// halfway along a segment to bend the line there, double-click (or right-click)
// a point to remove it. And redraw a stretch: pick where it starts and ends on
// the line, click the points it should pass, and the panel replaces it.
//
// points: [[lat, lon], ...]. Callbacks:
//   onChange(points, label)  one finished edit, one step to undo
//   onView({inView, shown, picking})  how many of the line's points are on
//                            screen, and how many have handles: none past
//                            LINE_HANDLES_MAX, nor while picking a stretch
//   onStretch(s)             the stretch being picked changed: null when none,
//                            else {stage: "start" | "end" | "vias", vias: n}
// Returns {replace(points), startStretch(), stretch(), endStretch()}.
export function editLine(points, { onChange, onView = () => {}, onStretch = () => {} }) {
  endModes();
  let pts = points.map((p) => [p[0], p[1]]);
  const group = layers.lineEdit;
  const line = L.polyline(pts, { renderer: lines, color: ACTION, weight: 5, opacity: 0.9, interactive: false, lineEdit: true }).addTo(group);
  const handles = L.layerGroup().addTo(group);
  const marks = L.layerGroup().addTo(group);
  // drawing on (section 31): a dashed guide from where the next stretch
  // starts to the pointer, and a ring at that start
  const rubber = L.polyline([], { renderer: lines, color: FOCUS, weight: 2, dashArray: "4 6", interactive: false, drawGuide: true }).addTo(group);
  const anchor = L.circleMarker([0, 0], { renderer: lines, radius: 7, color: FOCUS, weight: 3, fillColor: "#fff", fillOpacity: 1, interactive: false, drawAnchor: true });
  let dragging = false;
  let stretch = null;           // {stage, from, to, vias: [[lat, lon]]}
  let draw = null;              // {from: [lat, lon], onClick(lat, lon)}
  let cleaned = false;

  const commit = (label) => onChange(pts.map((p) => [p[0], p[1]]), label);

  function rebuild() {
    if (dragging || cleaned) return;
    handles.clearLayers();
    const view = map.getBounds().pad(0.1);
    const inView = [];
    for (let i = 0; i < pts.length; i++) if (view.contains(pts[i])) inView.push(i);
    // picking a stretch or drawing: clicks are for that, not handles
    if (stretch || draw || inView.length > LINE_HANDLES_MAX) { onView({ inView: inView.length, shown: 0, picking: !!(stretch || draw) }); return; }
    const on = new Set(inView);
    for (let i = 0; i < pts.length - 1; i++) {
      if (!on.has(i) && !on.has(i + 1)) continue;
      // room for a handle between the two: no clutter on a dense GPS line
      if (map.latLngToContainerPoint(pts[i]).distanceTo(map.latLngToContainerPoint(pts[i + 1])) >= 28) addMid(i);
    }
    for (const i of inView) addVertex(i);
    onView({ inView: inView.length, shown: inView.length });
  }

  function addVertex(i) {
    const m = L.marker(pts[i], {
      draggable: true, autoPan: true, icon: LINE_VERTEX, keyboard: false, lineVertex: i,
      title: "Drag to move this point of the line. Double-click to remove it.",
    }).addTo(handles);
    m.on("dragstart", () => { dragging = true; });
    m.on("drag", () => { const ll = m.getLatLng(); pts[i] = [ll.lat, ll.lng]; line.setLatLngs(pts); });
    m.on("dragend", () => { dragging = false; commit("moved a point of the map line"); rebuild(); });
    const remove = (ev) => {
      if (ev && ev.originalEvent) L.DomEvent.stop(ev.originalEvent);
      if (pts.length <= 2) { banner("A map line needs at least two points. Drag this one instead.", null); return; }
      pts.splice(i, 1);
      line.setLatLngs(pts);
      commit("removed a point of the map line");
      rebuild();
    };
    m.on("dblclick", remove);
    m.on("contextmenu", remove);
  }

  function addMid(i) {
    const mid = [(pts[i][0] + pts[i + 1][0]) / 2, (pts[i][1] + pts[i + 1][1]) / 2];
    const m = L.marker(mid, { draggable: true, autoPan: true, icon: LINE_MID, keyboard: false, lineMid: i, title: "Drag to bend the line here" }).addTo(handles);
    m.on("dragstart", () => { dragging = true; pts.splice(i + 1, 0, mid.slice()); });
    m.on("drag", () => { const ll = m.getLatLng(); pts[i + 1] = [ll.lat, ll.lng]; line.setLatLngs(pts); });
    m.on("dragend", () => { dragging = false; commit("bent the map line"); rebuild(); });
  }

  // ---- a stretch to redraw
  const SAY = {
    start: "Click the teal line where the stretch to redraw starts.",
    end: "Now click the line where the stretch ends.",
    vias: "Click the map where the line should go instead, in order: as many points as it needs, or none. Drag a point to move it, double-click to remove it. Then choose in the panel.",
  };
  const told = () => (stretch ? { stage: stretch.stage, vias: stretch.vias.length } : null);
  const cancelStretch = () => { endStretch(); onStretch(null); };

  function drawStretch() {
    marks.clearLayers();
    if (!stretch) return;
    const { from, to, vias } = stretch;
    if (from && to) {
      L.polyline(stretchOf(pts, from, to), { renderer: lines, color: DANGER, weight: 8, opacity: 0.55, interactive: false, stretchOld: true }).addTo(marks);
      L.polyline([[from.lat, from.lon], ...vias, [to.lat, to.lon]], { renderer: lines, color: FOCUS, weight: 3, dashArray: "6 6", interactive: false, stretchNew: true }).addTo(marks);
    }
    if (from) L.marker([from.lat, from.lon], { icon: stretchIcon("A", "stretch-end"), interactive: false, keyboard: false }).addTo(marks);
    if (to) L.marker([to.lat, to.lon], { icon: stretchIcon("B", "stretch-end"), interactive: false, keyboard: false }).addTo(marks);
    vias.forEach((v, k) => {
      const m = L.marker(v, { draggable: true, autoPan: true, keyboard: false, icon: stretchIcon(String(k + 1), "stretch-via"), stretchVia: k, title: "Drag to move, double-click to remove" }).addTo(marks);
      m.on("dragend", () => { const ll = m.getLatLng(); vias[k] = [ll.lat, ll.lng]; drawStretch(); onStretch(told()); });
      m.on("dblclick", (ev) => { L.DomEvent.stop(ev.originalEvent); vias.splice(k, 1); drawStretch(); onStretch(told()); });
    });
  }

  function clicked(lat, lon) {
    if (draw) { draw.onClick(lat, lon); return; }
    if (!stretch) return;
    if (stretch.stage === "vias") {
      stretch.vias.push([lat, lon]);
    } else {
      const at = nearestOnLine(pts, lat, lon);
      if (!at || map.latLngToContainerPoint([at.lat, at.lon]).distanceTo(map.latLngToContainerPoint([lat, lon])) > PICK_PX) {
        banner(`That is not on the line. ${SAY[stretch.stage]}`, cancelStretch);
        return;
      }
      if (stretch.stage === "start") {
        stretch.from = at;
        stretch.stage = "end";
      } else {
        // picked the end first: the stretch is the same
        stretch.to = at;
        if (compareAlong(stretch.to, stretch.from) < 0) [stretch.from, stretch.to] = [stretch.to, stretch.from];
        stretch.stage = "vias";
      }
    }
    banner(SAY[stretch.stage], cancelStretch);
    drawStretch();
    onStretch(told());
  }

  const onMapClick = (ev) => clicked(ev.latlng.lat, ev.latlng.lng);
  const onMoved = () => rebuild();
  const onPointer = (ev) => { if (draw && draw.from) rubber.setLatLngs([draw.from, [ev.latlng.lat, ev.latlng.lng]]); };
  map.on("click", onMapClick);
  map.on("moveend", onMoved);
  map.on("mousemove", onPointer);

  // Draw on from a point (section 31): every click on the map - or a stop's
  // dot - is handed to onClick(lat, lon), which adds the stretch to it and
  // moves the start of the next one with setDrawFrom. Cancel or endDraw()
  // stops. The line can change meanwhile (each stretch is an edit).
  function startDraw({ from, message, onClick, onCancel = () => {} }) {
    if (stretch) { endStretch(); onStretch(null); }
    draw = { from, onClick, message };
    clickHandler = Object.assign((s) => clicked(s.lat, s.lon), { positionOnly: true });
    map.doubleClickZoom.disable();
    banner(message, () => { endDraw(); onCancel(); });
    setDrawFrom(from);
    rebuild();
  }
  function setDrawFrom(from) {
    if (!draw) return;
    draw.from = from;
    rubber.setLatLngs([]);
    if (from) anchor.setLatLng(from).addTo(group);
    else anchor.remove();
  }
  function endDraw() {
    if (!draw) return;
    draw = null;
    clickHandler = null;
    map.doubleClickZoom.enable();
    rubber.setLatLngs([]);
    anchor.remove();
    banner(BANNER, null);
    rebuild();
  }

  function startStretch() {
    endDraw();
    stretch = { stage: "start", from: null, to: null, vias: [] };
    // a stop's dot is a place like any other while picking
    clickHandler = Object.assign((s) => clicked(s.lat, s.lon), { positionOnly: true });
    // points placed in quick succession are points, not a zoom
    map.doubleClickZoom.disable();
    banner(SAY.start, cancelStretch);
    drawStretch();
    rebuild();
    onStretch(told());
  }
  function endStretch() {
    if (!stretch) return;
    stretch = null;
    clickHandler = null;
    map.doubleClickZoom.enable();
    marks.clearLayers();
    banner(BANNER, null);
    rebuild();
  }

  const BANNER = "Drag a point of the teal line to move it, or a faint point between two to bend it. Double-click a point to remove it.";
  banner(BANNER, null);
  lineEditCleanup = () => {
    cleaned = true;
    map.doubleClickZoom.enable();
    map.off("click", onMapClick);
    map.off("moveend", onMoved);
    map.off("mousemove", onPointer);
  };
  rebuild();
  return {
    replace(newPoints) {
      pts = newPoints.map((p) => [p[0], p[1]]);
      line.setLatLngs(pts);
      // the places picked were on the line as it was
      if (stretch) { endStretch(); onStretch(null); }
      rebuild();
    },
    startStretch,
    startDraw,
    setDrawFrom,
    endDraw,
    drawing: () => !!draw,
    stretch: () => (stretch && stretch.from && stretch.to ? { from: stretch.from, to: stretch.to, vias: stretch.vias.map((v) => [v[0], v[1]]) } : null),
    endStretch,
    points: () => pts.map((p) => [p[0], p[1]]),
  };
}

// Drag a stop to a new place. onMove(lat, lon) fires as it moves, onDone(lat,
// lon) once when the drag ends (one step to undo); returns setPosition(lat, lon)
// so typed coordinates can move the pin.
export function dragStop(stop, onMove, onDone = null) {
  endModes();
  L.circleMarker([stop.lat, stop.lon], { renderer: lines, radius: 7, color: MUTED, weight: 2, fillColor: "#fff", fillOpacity: 1, interactive: false })
    .addTo(layers.edit);
  const pin = L.marker([stop.lat, stop.lon], {
    draggable: true,
    autoPan: true,
    icon: L.divIcon({ className: "", html: '<div class="stop-pin"></div>', iconSize: [16, 16] }),
    title: "Drag to move this stop",
  }).addTo(layers.edit);
  const link = L.polyline([[stop.lat, stop.lon], [stop.lat, stop.lon]], { renderer: lines, color: ACTION, dashArray: "4 6", weight: 2, interactive: false }).addTo(layers.edit);
  const update = (lat, lon) => link.setLatLngs([[stop.lat, stop.lon], [lat, lon]]);
  pin.on("drag", () => { const p = pin.getLatLng(); update(p.lat, p.lng); onMove(p.lat, p.lng); });
  if (onDone) pin.on("dragend", () => { const p = pin.getLatLng(); onDone(p.lat, p.lng); });
  focusStop(stop);
  banner("Drag the teal pin to the right kerb, or type the coordinates.", null);
  return (lat, lon) => { pin.setLatLng([lat, lon]); update(lat, lon); };
}

// Click the map to place a new stop; the pin can then be dragged. onPlace(lat,
// lon) fires on every placement, onDone(lat, lon) once per click or finished drag
// (one step to undo). Returns set(lat, lon) for typed positions; set(null) takes
// the pin off again.
// Bring a point into view, close enough to see the kerb.
export function centerOn(lat, lon, { zoom: z = 18 } = {}) {
  map.setView([lat, lon], Math.max(map.getZoom(), z));
}

export function placePoint(onPlace, { at = null, onDone = null } = {}) {
  endModes();
  const box = map.getContainer();
  let pin = null;
  const put = (lat, lon) => {
    if (!pin) {
      pin = L.marker([lat, lon], {
        draggable: true, autoPan: true, title: "The new stop. Drag to adjust.",
        icon: L.divIcon({ className: "", html: '<div class="stop-pin new"></div>', iconSize: [18, 18] }),
      }).addTo(layers.place);
      pin.on("drag", () => { const p = pin.getLatLng(); onPlace(p.lat, p.lng); });
      if (onDone) pin.on("dragend", () => { const p = pin.getLatLng(); onDone(p.lat, p.lng); });
    } else {
      pin.setLatLng([lat, lon]);
    }
    banner("Drag the amber pin to the kerb, or click the map to move it.", null);
  };
  const onClick = (ev) => { put(ev.latlng.lat, ev.latlng.lng); onPlace(ev.latlng.lat, ev.latlng.lng); if (onDone) onDone(ev.latlng.lat, ev.latlng.lng); };
  map.on("click", onClick);
  box.classList.add("placing");
  placeCleanup = () => { map.off("click", onClick); box.classList.remove("placing"); layers.place.clearLayers(); };
  if (at) {
    put(at.lat, at.lon);
    if (!map.getBounds().contains([at.lat, at.lon])) map.setView([at.lat, at.lon], Math.max(map.getZoom(), 17));
  } else {
    banner("Click the map where buses stop to place the new stop.", null);
  }
  return (lat, lon) => {
    if (lat == null) {
      if (pin) layers.place.removeLayer(pin);
      pin = null;
      banner("Click the map where buses stop to place the new stop.", null);
      return;
    }
    put(lat, lon);
    if (!map.getBounds().pad(-0.1).contains([lat, lon])) map.panTo([lat, lon]);
  };
}

// Click a stop (from the stop layer or a shown route) to pick it. Whatever mode
// the map was in (selecting a station's stops, say) comes back afterwards.
export function pickStop(message, onPick, onCancel) {
  if (!picking) picking = { handler: clickHandler, banner: bannerNow };
  clickHandler = (s) => { cancelPick(); onPick(s); };
  banner(message, () => { cancelPick(); if (onCancel) onCancel(); });
}

export function cancelPick() {
  if (!picking) return;
  clickHandler = picking.handler;
  banner(...picking.banner);
  picking = null;
}

// Station selection: clicks toggle membership, the station pin can be dragged.
export function selectStops(initialIds, onToggle) {
  selection = new Set(initialIds);
  clickHandler = (s) => {
    if (s.location_type === 1) return;
    if (selection.has(s.stop_id)) selection.delete(s.stop_id);
    else selection.add(s.stop_id);
    drawStops();
    onToggle(s, selection.has(s.stop_id));
  };
  banner("Click stops to add them to the station or take them out.", null);
  drawStops();
  return {
    set(ids) { selection = new Set(ids); drawStops(); },
  };
}

export function stationPin(lat, lon, onMove, onDone = null) {
  layers.select.clearLayers();
  const pin = L.marker([lat, lon], {
    draggable: true,
    icon: L.divIcon({ className: "", html: '<div class="station-pin"></div>', iconSize: [18, 18] }),
    title: "Drag to place the station",
  }).addTo(layers.select);
  pin.on("drag", () => { const p = pin.getLatLng(); onMove(p.lat, p.lng); });
  if (onDone) pin.on("dragend", () => { const p = pin.getLatLng(); onDone(p.lat, p.lng); });
  return (la, lo) => pin.setLatLng([la, lo]);
}

// Search results or suggestions for a stop picker, numbered like the list.
// Clicking one picks it. Returns highlight(stopId).
export function showCandidates(stops, onPick) {
  layers.candidates.clearLayers();
  const rings = new Map();
  stops.forEach((s, i) => {
    if (s.lat == null) return;
    const ring = L.circleMarker([s.lat, s.lon], {
      renderer: dots, bubblingMouseEvents: false, radius: 11, color: ACTION, weight: 3, fillColor: "#ffffff", fillOpacity: 0.55,
    }).bindTooltip(text(String(i + 1)), { permanent: true, direction: "center", className: "candidate-label", interactive: false })
      .on("click", () => onPick(s))
      .addTo(layers.candidates);
    rings.set(s.stop_id, ring);
  });
  // Hovering a result rings it AND brings it into view. Recolouring alone says
  // nothing when the stop is off the screen, which is the usual case: the list
  // is ranked by name, not by what the map happens to be showing.
  return (stopId) => {
    rings.forEach((r, id) => r.setStyle({
      color: id === stopId ? "#1f5fbf" : ACTION,
      weight: id === stopId ? 5 : 3,
    }));
    const at = stops.find((s) => s.stop_id === stopId && s.lat != null);
    if (!at) return;
    const point = L.latLng(at.lat, at.lon);
    if (!map.getBounds().pad(-0.2).contains(point) || map.getZoom() < STOPS_MIN_ZOOM) {
      map.setView(point, Math.max(map.getZoom(), 16));
    }
  };
}

export function clearCandidates() {
  layers.candidates.clearLayers();
}

// ------------------------------------------------------------------ station proposals
// The suggested stations in a list, as small dark squares; the open one is ringed.
export function showProposalPoints(items, { selectedId = null, onOpen } = {}) {
  layers.proposals.clearLayers();
  for (const p of items) {
    const selected = p.proposal_id === selectedId;
    L.marker([p.lat, p.lon], {
      icon: L.divIcon({ className: "", html: `<div class="proposal-pin ${p.status}${selected ? " selected" : ""}"></div>`, iconSize: [14, 14] }),
      title: `Suggested station: ${p.name}`,
      keyboard: false,
      zIndexOffset: selected ? 500 : 0,
    }).on("click", () => onOpen(p)).addTo(layers.proposals);
  }
}

// One suggested station being reviewed: the station point (draggable when
// editable), each member kerb ringed with its platform label, and a dashed tie
// from the point to each member. Returns {update(point, members), showRoute(route)}.
export function showReview({ lat, lon, members, editable, onMovePoint, onMoveDone = null, stationId = null }) {
  layers.review.clearLayers();
  layers.reviewRoute.clearLayers();
  // once the suggestion is a station (in the draft, or live), its links stand out
  linkStation = stationId;
  drawLinks();
  const ties = L.layerGroup().addTo(layers.review);
  // one label per member, updated in place: Leaflet removes a tooltip 200 ms
  // after it is taken off the map, so redrawing them on every keystroke would
  // leave fading copies behind
  const labelGroup = L.layerGroup().addTo(layers.review);
  const labels = [];
  let lastReserved = "";
  let point = { lat, lon };
  let current = members;
  const pin = L.marker([lat, lon], {
    draggable: !!editable,
    icon: L.divIcon({ className: "", html: '<div class="station-pin"></div>', iconSize: [18, 18] }),
    title: editable ? "The station point. Drag to move it." : "The station point",
    keyboard: false,
    zIndexOffset: 1000,
  }).addTo(layers.review);
  if (editable) pin.on("drag", () => { const p = pin.getLatLng(); point = { lat: p.lat, lon: p.lng }; draw(); onMovePoint(p.lat, p.lng); });
  if (editable && onMoveDone) pin.on("dragend", () => { const p = pin.getLatLng(); onMoveDone(p.lat, p.lng); });
  const draw = () => {
    ties.clearLayers();
    quietIds = new Set(current.map((m) => m.stop_id).filter(Boolean));
    reserved = current.map((m) => ({ lat: m.lat, lon: m.lon, text: m.label || "No platform label", side: m.lon >= point.lon ? "right" : "left" }));
    const reservedKey = JSON.stringify(reserved);
    if (reservedKey !== lastReserved) {
      lastReserved = reservedKey;
      redrawLabels();
    }
    current.forEach((m, i) => {
      const color = m.dropped ? MUTED : ACTION;
      L.polyline([[point.lat, point.lon], [m.lat, m.lon]], { renderer: lines, color, weight: 2, dashArray: "3 6", interactive: false }).addTo(ties);
      L.circleMarker([m.lat, m.lon], { renderer: lines, radius: 12, color, weight: m.dropped ? 2 : 3, dashArray: m.dropped ? "3 4" : null, fill: false, interactive: false })
        .addTo(ties);
      const side = m.lon >= point.lon ? "right" : "left";
      const words = m.dropped ? `${m.label || "No label"} (dropped)` : m.label || "No platform label";
      let label = labels[i];
      if (label && label.options.direction !== side) {
        labelGroup.removeLayer(label);
        label = null;
      }
      if (!label) {
        label = L.tooltip({ permanent: true, direction: side, offset: [side === "right" ? 14 : -14, 0], className: "member-label", interactive: false, opacity: 1 });
        labels[i] = label;
        label.setLatLng([m.lat, m.lon]).setContent(text(words));
        labelGroup.addLayer(label);
      } else {
        label.setLatLng([m.lat, m.lon]);
        if (label.getElement()?.textContent !== words) label.setContent(text(words));
      }
      label.getElement()?.classList.toggle("dropped", !!m.dropped);
    });
    labels.splice(current.length).forEach((l) => labelGroup.removeLayer(l));
  };
  draw();
  fitPoints([point, ...members], { maxZoom: 19, pad: 0.6 });
  return {
    update(nextPoint, nextMembers) {
      if (nextPoint) { point = nextPoint; pin.setLatLng([point.lat, point.lon]); }
      if (nextMembers) current = nextMembers;
      draw();
    },
    showRoute(route) {
      if (!route) { layers.reviewRoute.clearLayers(); return; }
      showRoute(route, { layer: "reviewRoute", fit: false, color: "#1f5fbf", weight: 4, markers: false });
    },
  };
}

// ------------------------------------------------------------------ coordinate reviews
const REVIEW_STATUSES = new Set(["pending", "approved", "committed", "confirmed", "superseded"]);

// The reviews in a list, as small round pins; the open one is ringed.
export function showReviewPoints(items, { selectedId = null, onOpen } = {}) {
  layers.coordPoints.clearLayers();
  for (const r of items) {
    const status = REVIEW_STATUSES.has(r.status) ? r.status : "";
    const selected = r.review_id === selectedId;
    L.marker([r.lat, r.lon], {
      icon: L.divIcon({ className: "", html: `<div class="coord-pin ${status}${selected ? " selected" : ""}"></div>`, iconSize: [14, 14] }),
      title: `Coordinate to review: ${r.stop_name}`,
      keyboard: false,
      zIndexOffset: selected ? 500 : 0,
    }).on("click", () => onOpen(r)).addTo(layers.coordPoints);
  }
}

// How a route's legs are drawn: through the stop as it is now (red), faded where
// the new point takes the route away, and to the new point for a move (teal), a
// split (blue) or a move already in a draft (amber). `legKind` lets tests count them.
const LEG_STYLE = {
  now: { color: DANGER, weight: 3, opacity: 0.8 },
  was: { color: MUTED, weight: 2, opacity: 0.6, dashArray: "4 6" },
  move: { color: ACTION, weight: 4, opacity: 0.9 },
  split: { color: FOCUS, weight: 4, opacity: 0.9 },
  drafted: { color: DRAFT_RING, weight: 4, opacity: 0.85 },
};

// One suspected coordinate: the stop's point now, where it was when the review
// was loaded, the raw MTC point, the suggestion, the raw points of the stops its
// routes came from, the stops sharing its point, and each route's previous ->
// stop -> next legs beside the straight line the bus would take without the
// stop, so a detour is plain to see. With `onPlace(lat, lon, how)`, a click on
// the map or on a stop, or dragging the pin, sets a new point.
// A finished drag also reports once as onPlace(lat, lon, "dragend").
// Returns {setLegs(specs), setPin(point), setDrafted(points), setSharing(stops), setCandidates(stops, onPick), fit(points)};
// a leg spec is {prev, next, via: {lat, lon}, kind, routes: [route numbers]}.
export function showPositionReview({ stopId, current, loaded = null, raw = null, suggestion = null, origins = [], onPlace = null, stationId = null }) {
  layers.coord.clearLayers();
  // the reviewed stop's station, when it is a platform: its links stand out
  linkStation = stationId;
  drawLinks();
  const direct = L.layerGroup().addTo(layers.coord);
  const legs = L.layerGroup().addTo(layers.coord);
  const ends = L.layerGroup().addTo(layers.coord);
  const marks = L.layerGroup().addTo(layers.coord);
  const sharingGroup = L.layerGroup().addTo(layers.coord);
  const draftedGroup = L.layerGroup().addTo(layers.coord);
  let fixedLabels = [], sharingLabels = [], draftedLabels = [], pinLabel = null;
  let sharingIds = [];
  const box = map.getContainer();

  const labelAt = (group, lat, lon, words, cls, side = "right") => {
    L.tooltip({ permanent: true, direction: side, offset: [side === "right" ? 14 : -14, 0], className: `coord-label ${cls}`, interactive: false, opacity: 1 })
      .setLatLng([lat, lon]).setContent(text(words)).addTo(group);
    return { lat, lon, text: words, side };
  };
  const pinIcon = (cls) => L.divIcon({ className: "", html: `<div class="${cls}"></div>`, iconSize: [14, 14] });
  // ordinary stop labels stay clear of this review's labels, and do not repeat its stops
  const reserve = () => {
    quietIds = new Set([stopId, ...sharingIds]);
    reserved = [...fixedLabels, ...sharingLabels, ...draftedLabels, pinLabel].filter(Boolean);
    redrawLabels();
  };

  L.circleMarker([current.lat, current.lon], { renderer: lines, radius: 13, color: DANGER, weight: 3, fill: false, interactive: false }).addTo(marks);
  fixedLabels.push(labelAt(marks, current.lat, current.lon, "Now", "now", "left"));
  if (loaded && haversine(loaded.lat, loaded.lon, current.lat, current.lon) > 5) {
    L.circleMarker([loaded.lat, loaded.lon], { renderer: lines, radius: 9, color: MUTED, weight: 2, dashArray: "3 4", fill: false, interactive: false }).addTo(marks);
    fixedLabels.push(labelAt(marks, loaded.lat, loaded.lon, "When loaded", "muted", "left"));
  }
  if (raw) {
    L.marker([raw.lat, raw.lon], { icon: pinIcon("raw-pin"), keyboard: false, interactive: false }).addTo(marks);
    const nearSuggestion = suggestion && haversine(raw.lat, raw.lon, suggestion.lat, suggestion.lon) < 30;
    fixedLabels.push(labelAt(marks, raw.lat, raw.lon, "MTC raw point", "raw", nearSuggestion ? "left" : "right"));
  }
  if (suggestion) {
    L.marker([suggestion.lat, suggestion.lon], { icon: pinIcon("suggest-pin"), keyboard: false, interactive: false }).addTo(marks);
    const source = suggestion.source || "";
    fixedLabels.push(labelAt(marks, suggestion.lat, suggestion.lon, `Suggestion${source ? `: ${source.length > 60 ? `${source.slice(0, 58)}…` : source}` : ""}`, "suggest"));
  }
  for (const o of origins) {
    L.marker([o.lat, o.lon], { icon: pinIcon("raw-pin origin"), keyboard: false, interactive: false }).addTo(marks);
    fixedLabels.push(labelAt(marks, o.lat, o.lon, o.label, "raw"));
  }

  let pin = null, pinLine = null;
  if (onPlace) {
    const onClick = (ev) => onPlace(ev.latlng.lat, ev.latlng.lng, "click");
    map.on("click", onClick);
    box.classList.add("placing");
    // only the place matters here, so stops sharing a point need no chooser
    clickHandler = Object.assign((s) => onPlace(s.lat, s.lon, "stop"), { positionOnly: true });
    placeCleanup = () => { map.off("click", onClick); box.classList.remove("placing"); };
  }
  const candidateGroup = L.layerGroup().addTo(layers.coord);
  reserve();

  return {
    setLegs(specs) {
      direct.clearLayers();
      legs.clearLayers();
      ends.clearLayers();
      const drawn = new Set(), straight = new Set(), stops = new Map();
      for (const s of specs) {
        const key = `${s.kind}|${s.prev?.stop_id}|${s.next?.stop_id}|${s.via.lat.toFixed(6)},${s.via.lon.toFixed(6)}`;
        for (const end of [s.prev, s.next]) {
          if (!end) continue;
          if (!stops.has(end.stop_id)) stops.set(end.stop_id, { end, routes: new Set() });
          (s.routes || []).forEach((x) => stops.get(end.stop_id).routes.add(x));
        }
        if (drawn.has(key)) continue;
        drawn.add(key);
        const pts = [s.prev && [s.prev.lat, s.prev.lon], [s.via.lat, s.via.lon], s.next && [s.next.lat, s.next.lon]].filter(Boolean);
        if (pts.length > 1) L.polyline(pts, { renderer: lines, interactive: false, legKind: s.kind, ...LEG_STYLE[s.kind] }).addTo(legs);
        const pair = s.prev && s.next ? `${s.prev.stop_id}|${s.next.stop_id}` : null;
        if (pair && !straight.has(pair)) {
          straight.add(pair);
          L.polyline([[s.prev.lat, s.prev.lon], [s.next.lat, s.next.lon]], { renderer: lines, color: INK, weight: 1.5, opacity: 0.5, dashArray: "2 5", interactive: false, legKind: "direct" }).addTo(direct);
        }
      }
      for (const { end, routes } of stops.values()) {
        const m = L.circleMarker([end.lat, end.lon], { renderer: dots, bubblingMouseEvents: false, radius: 5, color: INK, weight: 2, fillColor: "#ffffff", fillOpacity: 1 })
          .bindTooltip(text(`${end.name} (${end.stop_id})${routes.size ? `, next to this stop on ${[...routes].slice(0, 8).join(", ")}${routes.size > 8 ? "…" : ""}` : ""}`), { direction: "top" });
        if (onPlace) m.on("click", () => onPlace(end.lat, end.lon, "stop"));
        m.addTo(ends);
      }
    },
    setPin(p) {
      if (!p) {
        if (pin) { layers.coord.removeLayer(pin); layers.coord.removeLayer(pinLine); }
        pin = null;
        pinLine = null;
        pinLabel = null;
        reserve();
        return;
      }
      // the pin's label goes on the side away from a label already there (the
      // suggestion's, when the pin is put on the suggestion)
      const at = map.latLngToContainerPoint([p.lat, p.lon]);
      const side = [...fixedLabels, ...sharingLabels].some((l) => l.side === "right" && map.latLngToContainerPoint([l.lat, l.lon]).distanceTo(at) < 24) ? "left" : "right";
      const bindLabel = () => pin.unbindTooltip().bindTooltip(text("New position"), {
        permanent: true, direction: side, offset: [side === "right" ? 12 : -12, 0], className: "coord-label new", interactive: false,
      });
      if (!pin) {
        pin = L.marker([p.lat, p.lon], {
          draggable: !!onPlace, autoPan: true, keyboard: false, zIndexOffset: 1000, title: "The new position. Drag it to the kerb.",
          icon: L.divIcon({ className: "", html: '<div class="stop-pin"></div>', iconSize: [16, 16] }),
        });
        pinLine = L.polyline([[current.lat, current.lon], [p.lat, p.lon]], { renderer: lines, color: ACTION, weight: 2, dashArray: "4 6", interactive: false }).addTo(layers.coord);
        bindLabel();
        pin.addTo(layers.coord);
        pin.on("drag", () => {
          const q = pin.getLatLng();
          pinLine.setLatLngs([[current.lat, current.lon], [q.lat, q.lng]]);
          onPlace(q.lat, q.lng, "drag");
        });
        pin.on("dragend", () => {
          const q = pin.getLatLng();
          pinLabel = { lat: q.lat, lon: q.lng, text: "New position", side: pinLabel ? pinLabel.side : "right" };
          reserve();
          onPlace(q.lat, q.lng, "dragend");
        });
      } else {
        pin.setLatLng([p.lat, p.lon]);
        pinLine.setLatLngs([[current.lat, current.lon], [p.lat, p.lon]]);
        if (!pinLabel || pinLabel.side !== side) bindLabel();
      }
      pinLabel = { lat: p.lat, lon: p.lon, text: "New position", side };
      reserve();
    },
    // one marker per action already in the review's draft (a move, or a split's
    // new stop); `points` is an array of {lat, lon, label}, or empty/null to clear
    setDrafted(points) {
      draftedGroup.clearLayers();
      draftedLabels = [];
      for (const p of points || []) {
        L.circleMarker([p.lat, p.lon], { renderer: lines, radius: 8, color: DRAFT_RING, weight: 3, fillColor: DRAFT_FILL, fillOpacity: 1, interactive: false }).addTo(draftedGroup);
        draftedLabels.push(labelAt(draftedGroup, p.lat, p.lon, p.label || "In the draft", "drafted"));
      }
      reserve();
    },
    // stops that share (or shared) the point: one label for those still on it
    setSharing(stops) {
      sharingGroup.clearLayers();
      sharingLabels = [];
      const same = stops.filter((s) => s.lat != null && haversine(s.lat, s.lon, current.lat, current.lon) <= 3);
      sharingIds = same.map((s) => s.stop_id);
      if (same.length) {
        const names = same.slice(0, 2).map((s) => s.name).join(", ");
        sharingLabels.push(labelAt(sharingGroup, current.lat, current.lon, `Same point: ${names}${same.length > 2 ? ` +${same.length - 2}` : ""}`, "muted"));
      }
      stops.filter((s) => s.lat != null && !same.includes(s)).forEach((s) => {
        L.circleMarker([s.lat, s.lon], { renderer: lines, radius: 6, color: INK, weight: 2, fillColor: "#ffffff", fillOpacity: 1, interactive: false }).addTo(sharingGroup);
        sharingLabels.push(labelAt(sharingGroup, s.lat, s.lon, s.name, "muted"));
      });
      reserve();
    },
    // same-named stops the review offers as the right place, numbered like the
    // panel's list: teal where the routes would fit, grey where they would not
    setCandidates(stops, onPick) {
      candidateGroup.clearLayers();
      (stops || []).forEach((s, i) => {
        if (s.lat == null) return;
        const color = s.verdict === "fits" ? ACTION : MUTED;
        const ring = L.circleMarker([s.lat, s.lon], { renderer: dots, bubblingMouseEvents: false, radius: 11, color, weight: 3, fillColor: "#ffffff", fillOpacity: 0.6, candidateStop: s.stop_id })
          .bindTooltip(text(String(i + 1)), { permanent: true, direction: "center", className: "candidate-label", interactive: false });
        if (onPick) ring.on("click", () => onPick(s));
        ring.addTo(candidateGroup);
      });
    },
    fit(points, { maxZoom = 18 } = {}) {
      fitPoints(points, { maxZoom, pad: 0.25 });
    },
  };
}

// Two stops side by side for a merge: the one that stays and the one that goes.
export function showPair(keep, drop) {
  showGroup(keep, drop ? [drop] : []);
}

// A stop merge: the stop that stays, and the ones that go, each tied to it.
export function showGroup(keep, drops) {
  layers.pair.clearLayers();
  if (!keep || !drops.length) return;
  quietIds = new Set([keep.stop_id, ...drops.map((d) => d.stop_id)]);
  // the kept stop's label on the side away from the others
  const side = (s) => (s === keep ? (drops.every((d) => d.lon >= keep.lon) ? "left" : "right") : s.lon >= keep.lon ? "right" : "left");
  const label = (s) => (s === keep ? `Stays: ${s.stop_id}` : `Goes: ${s.stop_id}`);
  reserved = [keep, ...drops].map((s) => ({ lat: s.lat, lon: s.lon, text: label(s), side: side(s) }));
  for (const d of drops) {
    L.polyline([[keep.lat, keep.lon], [d.lat, d.lon]], { renderer: lines, color: INK, weight: 2, dashArray: "4 6", interactive: false }).addTo(layers.pair);
  }
  // stops on the same spot and side stack their labels instead of hiding each other
  const placed = [];
  for (const s of [keep, ...drops]) {
    const left = side(s) === "left";
    const under = placed.filter((p) => p.left === left && Math.abs(p.lat - s.lat) < 0.00002 && Math.abs(p.lon - s.lon) < 0.00002).length;
    placed.push({ lat: s.lat, lon: s.lon, left });
    L.circleMarker([s.lat, s.lon], { renderer: lines, radius: 13, color: s === keep ? ACTION : "#b42318", weight: 3, fill: false, interactive: false }).addTo(layers.pair);
    L.tooltip({ permanent: true, direction: left ? "left" : "right", offset: [left ? -15 : 15, under * 26], className: "member-label", interactive: false, opacity: 1 })
      .setLatLng([s.lat, s.lon]).setContent(text(label(s))).addTo(layers.pair);
  }
  fitPoints([keep, ...drops], { maxZoom: 19, pad: 0.8 });
  redrawLabels();
}

// ------------------------------------------------------------------ insets
// A small read-only map: points and lines, fitted. A point may carry `color`,
// `label` (permanent) or `title` (on hover), and `onClick`.
export function inset(el, { points = [], lines: paths = [], maxZoom = 18 }) {
  const m = L.map(el, { zoomControl: false, attributionControl: false, dragging: true, scrollWheelZoom: false });
  const canvas = L.canvas({ padding: 0.2 });
  L.tileLayer(TILE_URL, { maxZoom: 19, referrerPolicy: TILE_REFERRER_POLICY }).addTo(m);
  const all = [];
  for (const ln of paths) {
    if (ln.pts.length > 1) {
      L.polyline(ln.pts, { renderer: canvas, color: ln.color || INK, weight: ln.weight || 4, dashArray: ln.dashed ? "6 6" : null, opacity: 0.85, interactive: false }).addTo(m);
      all.push(...ln.pts);
    }
  }
  for (const p of points) {
    const color = p.color || (p.kind === "before" ? MUTED : ACTION);
    const marker = L.circleMarker([p.lat, p.lon], {
      renderer: canvas, radius: p.radius || 7, weight: p.weight ?? 3, color: p.ring || color,
      fillColor: p.kind === "before" ? "#fff" : color, fillOpacity: 1, interactive: !!(p.onClick || p.title),
    });
    if (p.label) marker.bindTooltip(text(p.label), { permanent: true, direction: "top", className: "member-label" });
    else if (p.title) marker.bindTooltip(text(p.title), { direction: "top" });
    if (p.onClick) marker.on("click", p.onClick);
    marker.addTo(m);
    all.push([p.lat, p.lon]);
  }
  if (all.length) m.fitBounds(L.latLngBounds(all).pad(0.4), { maxZoom });
  // by the time this fires the change list may have re-rendered and dropped this
  // inset (map.remove()'d, its container gone): invalidateSize on a removed map
  // throws deep in Leaflet, so skip it once the container is no longer attached
  setTimeout(() => { if (document.body.contains(el)) m.invalidateSize(); }, 50);
  return m;
}

// A human sentence for the distance between two points.
export function apart(a, b) {
  return fmtMetres(haversine(a.lat, a.lon, b.lat, b.lon));
}
