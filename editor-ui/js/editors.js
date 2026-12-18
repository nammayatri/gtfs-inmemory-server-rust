// Edit screens. Each builds a change and hands it to drafts.addChange(); none
// of them writes live data.
import { get, post, enc, ApiError } from "./api.js";
import { state, setLeaveGuard, usesStages } from "./state.js";
import {
  h, clear, toast, confirmDialog, modal, debounce, fmtMetres, haversine, myLocation, LOCATION_ROUGH_METRES, STOP_TYPE_LABEL, SERVED_EXCLUDE,
  validateRows, renumberStages, stageOpeners, decodePolyline, plural, fmtCount, ID_RE, ID_RULE,
  PLATFORM_PLACEHOLDER, PLATFORM_HELP, descriptionField, lastStageLength,
} from "./util.js";
import * as map from "./map.js";
import { addChange, existingChange, createdChange, requireDraft, updateChange } from "./drafts.js";
import { fileSpec, fieldsForm, cellText } from "./gtfs.js";
import { stopPicker } from "./picker.js";
import { showStop, showRoute } from "./explore.js";
import { undoScope } from "./undo.js";
import {
  encodePolyline, tidy, lineLength, nearestOnLine, spliceStretch, throughStops, stopsOffLine, OFF_LINE_M,
  viaStopStretch, trimToStops, simplify, parseLineFile, toGeoJSON, toGPX, toKML,
} from "./line.js";
import { foldPlatforms, stationNames, platformsNote } from "./context.js";

const panel = () => document.getElementById("panel");
const round7 = (x) => Math.round(x * 1e7) / 1e7;

// A problem's identity independent of row position, so the same problem before
// and after an edit can be matched (counted, like the server's grading).
function problemKey(p, rows) {
  const r = rows[p.index] || {};
  return `${p.code}|${r.stop_id || r.marker_id || ""}|${r.stage_no ?? ""}|${r.stage_name ?? ""}`;
}

function gradeProblems(problems, rows, liveKeys) {
  const remaining = [...liveKeys];
  return problems.map((p) => {
    const i = remaining.indexOf(problemKey(p, rows));
    if (i < 0) return p;
    remaining.splice(i, 1);
    return { ...p, existing: true };
  });
}

export function problemList(problems) {
  if (!problems || !problems.length) return null;
  const errors = problems.filter((p) => p.level !== "warning");
  const warnings = problems.filter((p) => p.level === "warning");
  return [
    errors.length ? h("div.notice.error", { role: "alert" }, h("p", h("strong", "Fix before submitting")), h("ul", errors.map((p) => h("li", p.message)))) : null,
    warnings.length ? h("div.notice.warning", h("p", h("strong", "Check")), h("ul", warnings.map((p) => h("li", p.message)))) : null,
  ];
}

// Unsaved work in a panel: asks before the page is left, cleared on save/cancel.
// A save that the server accepts with problems is still saved: the change is in
// the draft, so the guard is cleared too, and set again by the next edit.
function guard(what) {
  let dirty = false;
  setLeaveGuard(() => (dirty ? what : null));
  return {
    touch() { dirty = true; },
    done() { dirty = false; setLeaveGuard(null); },
  };
}

// ------------------------------------------------------------------ stop
// The rest of a stop's or route's GTFS fields (section 18), in a section of
// its own under the editor's usual fields: built from the spec, started from
// what the detail read says (`gtfs`) with the draft's change laid over it.
// Returns {el, read(live, prior)} where read gives the fields to send or
// {errors}; a field put back to what is live is sent when the draft changes it.
function gtfsSection(file, fields, live, prior, idPrefix, intro) {
  const start = { ...(live || {}) };
  if (prior) for (const k of fields) if (k in prior) start[k] = prior[k];
  let form = null;
  const el = h("details.gtfs-more", h("summary", "More GTFS fields"), h("p.empty", "Loading…"));
  fileSpec(file).then((fs) => {
    form = fieldsForm(fs, fields, start, idPrefix);
    clear(el, h("summary", "More GTFS fields"), h("p.hint", intro), form.el);
  }).catch(() => clear(el, h("summary", "More GTFS fields"), h("p.notice.error", "The GTFS reference could not be read; these fields keep what they have.")));
  const read = () => {
    if (!form) return { after: {} };
    const { values, errors } = form.read();
    if (errors.length) return { errors };
    const after = {};
    for (const [k, v] of Object.entries(values)) {
      const was = live ? live[k] ?? null : null;
      const drafted = !!(prior && k in prior);
      if (cellText(v) !== cellText(was) || (drafted && cellText(v) !== cellText(prior[k]))) after[k] = v;
    }
    return { after };
  };
  return { el, read };
}

const STOP_GTFS = ["tts_stop_name", "zone_id", "stop_url", "stop_timezone", "wheelchair_boarding", "level_id", "stop_access"];
const ROUTE_GTFS = ["route_desc", "route_url", "route_sort_order", "continuous_pickup", "continuous_drop_off", "network_id", "agency_id", "route_type"];

export async function editStop(stop) {
  if (!(await requireDraft())) return;
  const prior = existingChange("stop", stop.stop_id);
  const start = { name: stop.name, lat: stop.lat, lon: stop.lon, platform_code: stop.platform_code || "", description: stop.description || "", regional_name: stop.regional_name || "", unserviceable: !!stop.unserviceable, is_depot: !!stop.is_depot, ...(prior ? prior.after : {}) };
  const description = descriptionField("stop-description", start.description);
  const f = {
    name: h("input", { type: "text", id: "stop-name", value: start.name }),
    lat: h("input", { type: "number", id: "stop-lat", step: "any", value: String(start.lat) }),
    lon: h("input", { type: "number", id: "stop-lon", step: "any", value: String(start.lon) }),
    platform_code: h("input", { type: "text", id: "stop-platform", value: start.platform_code || "", maxlength: "120", placeholder: PLATFORM_PLACEHOLDER }),
    unserviceable: h("input", { type: "checkbox", id: "stop-unserviceable", checked: !!start.unserviceable }),
    is_depot: h("input", { type: "checkbox", id: "stop-is-depot", checked: !!start.is_depot }),
    description: description.input,
    regional_name: h("input", { type: "text", id: "stop-regional", value: start.regional_name || "", lang: "ta" }),
  };
  const unsaved = guard(`Your changes to ${stop.name} are not in the draft yet.`);
  // an entrance, node or boarding area says what it is and where it stands; a
  // platform's station is set by a station change
  const more = gtfsSection("stops.txt", stop.location_type > 1 ? [...STOP_GTFS, "location_type", "parent_station"] : STOP_GTFS,
    stop.gtfs, prior && prior.after, "stop-gtfs", "Fields of stops.txt the feed may carry: the name read aloud, fare zone, web page, time zone, step-free boarding, level and access.");
  const moved = h("p.hint", { "aria-live": "polite" });
  const problems = h("div");
  // a finished drag of the pin, and each field once left, is one step to undo
  const history = undoScope("this stop");
  const syncFields = history.fields([[f.name, "the name"], [f.lat, "the latitude"], [f.lon, "the longitude"],
    [f.platform_code, "the platform label"], [f.description, "the description"], [f.regional_name, "the Tamil name"]]);
  let placed = { lat: f.lat.value, lon: f.lon.value };     // as text, so undoing restores it exactly
  const putPin = (p) => {
    placed = p;
    f.lat.value = p.lat;
    f.lon.value = p.lon;
    syncFields();
    setPin(Number(p.lat), Number(p.lon));
    unsaved.touch();
    showMoved();
  };
  const setPin = map.dragStop(stop, (lat, lon) => {
    f.lat.value = lat.toFixed(7);
    f.lon.value = lon.toFixed(7);
    unsaved.touch();
    showMoved();
  }, (lat, lon) => {
    const before = placed, after = { lat: lat.toFixed(7), lon: lon.toFixed(7) };
    placed = after;
    syncFields();
    history.push({ label: "moved the pin", undo: () => putPin(before), redo: () => putPin(after) });
  });
  function showMoved() {
    const lat = Number(f.lat.value), lon = Number(f.lon.value);
    if (!Number.isFinite(lat) || !Number.isFinite(lon)) { moved.textContent = "Enter numbers for both coordinates."; return; }
    const d = haversine(stop.lat, stop.lon, lat, lon);
    moved.textContent = d < 0.5 ? "Not moved." : `Moved ${fmtMetres(d)} from where it is now.`;
    moved.className = d > 500 ? "notice warning" : "hint";
    if (d > 500) moved.textContent += " That is far for a kerb fix; check it is the same place.";
  }
  const typed = debounce(() => {
    const lat = Number(f.lat.value), lon = Number(f.lon.value);
    if (Number.isFinite(lat) && Number.isFinite(lon)) { setPin(lat, lon); placed = { lat: f.lat.value, lon: f.lon.value }; }
    showMoved();
  }, 300);
  f.lat.addEventListener("input", typed);
  f.lon.addEventListener("input", typed);
  if (prior) setPin(Number(start.lat), Number(start.lon));
  showMoved();

  // Standing at the stop is the surest way to fix a wrong point: one press puts
  // it where you are, as one step to undo.
  const locStatus = h("p.hint", { "aria-live": "polite" });
  const locBtn = h("button.btn.secondary.small", { type: "button" }, "Use my location");
  let locSeq = 0;
  locBtn.addEventListener("click", async () => {
    const mine = ++locSeq;
    locBtn.disabled = true;
    locStatus.textContent = "Finding your location…";
    try {
      const at = await myLocation({ fresh: true });
      if (mine !== locSeq || !document.body.contains(f.lat)) return;
      const before = placed, after = { lat: at.lat.toFixed(7), lon: at.lon.toFixed(7) };
      putPin(after);
      map.centerOn(at.lat, at.lon);
      history.push({ label: "used your location", undo: () => putPin(before), redo: () => putPin(after) });
      const rough = at.accuracy > LOCATION_ROUGH_METRES;
      clear(locStatus, rough ? h("strong", `Moved to your location, but it is only accurate to about ${fmtMetres(at.accuracy)}. `)
        : `Moved to your location (accurate to about ${fmtMetres(at.accuracy)}). `,
        rough ? "Check the pin and drag it to the kerb." : "Drag the pin if the kerb is a little off.");
    } catch (e) {
      if (mine !== locSeq || !document.body.contains(f.lat)) return;
      locStatus.textContent = `${e.message} Drag the pin on the map instead.`;
    } finally {
      if (mine === locSeq) locBtn.disabled = false;
    }
  });

  const cancel = () => { unsaved.done(); map.endModes(); showStop(stop.stop_id); };
  const save = async (ev) => {
    ev.preventDefault();
    const after = {};
    const name = f.name.value.trim();
    if (!name) { clear(problems, h("p.notice.error", "A stop needs a name.")); f.name.focus(); return; }
    if (name !== stop.name) after.name = name;
    const lat = Number(f.lat.value), lon = Number(f.lon.value);
    if (lat !== stop.lat || lon !== stop.lon) { after.lat = lat; after.lon = lon; }
    for (const k of ["platform_code", "description", "regional_name"]) {
      const v = f[k].value.trim() || null;
      // put back to what is live, a value the draft already changes still has to be sent
      const drafted = !!(prior && prior.after && k in prior.after);
      if (v !== (stop[k] || null) || (drafted && v !== (prior.after[k] ?? null))) after[k] = v;
    }
    // out of use is a flag, so it is sent only when it turns over
    const wasOut = prior && prior.after && "unserviceable" in prior.after
      ? !!prior.after.unserviceable : !!stop.unserviceable;
    if (f.unserviceable.checked !== wasOut) after.unserviceable = f.unserviceable.checked;
    // depot is a flag too, independent of whether a geofence exists for it yet (docs section 24)
    const wasDepot = prior && prior.after && "is_depot" in prior.after
      ? !!prior.after.is_depot : !!stop.is_depot;
    if (f.is_depot.checked !== wasDepot) after.is_depot = f.is_depot.checked;
    const extra = more.read();
    if (extra.errors) { clear(problems, h("div.notice.error", h("ul", extra.errors.map((e) => h("li", e))))); return; }
    Object.assign(after, extra.after);
    if (!Object.keys(after).length) { clear(problems, h("p.notice", "Nothing has changed yet.")); return; }
    try {
      const res = await addChange({ entity: "stop", op: "update", entity_key: stop.stop_id, after, base_row_version: stop.row_version });
      if (!res) return;
      unsaved.done();
      history.clear();
      if (res.problems.some((p) => p.level === "error")) { clear(problems, problemList(res.problems)); return; }
      map.endModes();
      showStop(stop.stop_id);
    } catch (e) {
      clear(problems, h("p.notice.error", e.message));
    }
  };

  clear(panel(), h("form", { novalidate: true, on: { submit: save, input: () => unsaved.touch() } },
    h("section.section",
      h("button.btn.quiet.small", { type: "button", style: "justify-self:start", on: { click: cancel } }, "Back to the stop"),
      h("h1", `Edit ${stop.name}`),
      h("p.ids", `Stop ${stop.stop_id}. Changes go into draft "${state.draft.title}".`),
      h("label.field", { for: "stop-name" }, h("span", "Name passengers see"), f.name),
      h("div.field-row",
        h("label.field", { for: "stop-lat" }, h("span", "Latitude"), f.lat),
        h("label.field", { for: "stop-lon" }, h("span", "Longitude"), f.lon)),
      moved,
      h("p.hint", "Drag the teal pin on the map to the kerb where the bus stops."),
      h("div.btn-row", locBtn),
      locStatus,
      history.buttons(),
      h("div.field-row",
        h("label.field", { for: "stop-platform" }, h("span", "Platform label (optional)"), f.platform_code),
        h("label.field", { for: "stop-regional" }, h("span", "Tamil name (optional)"), f.regional_name)),
      h("p.hint", { id: "stop-platform-help" }, PLATFORM_HELP),
      h("label.field.inline", { for: "stop-unserviceable" },
        f.unserviceable,
        h("span", "Out of use for now"),
        h("span.hint", "No bus calls there and the app does not show it, in search or on its routes, until this is cleared. Journeys are routed around it. Its times come back exactly as they were.")),
      h("label.field.inline", { for: "stop-is-depot" },
        f.is_depot,
        h("span", "This stop is a depot"),
        h("span.hint", "Independent of whether a geofence boundary has been surveyed for it yet — you can flag this now and add the geofence later from the stop page.")),
      description.el,
      more.el,
      problems),
    h("div.sticky-actions", h("div.btn-row",
      h("button.btn", { type: "submit" }, prior ? "Update in draft" : "Add to draft"),
      h("button.btn.secondary", { type: "button", on: { click: cancel } }, "Cancel"))),
  ));
  f.name.focus();
}

export async function deleteStop(stop) {
  if (!(await requireDraft())) return;
  const ok = await confirmDialog("Delete this stop?", `${stop.name} (${stop.stop_id}) is not used by any route. Deleting it takes it out of the feed once the draft is committed.`, { confirm: "Add deletion to draft", danger: true });
  if (!ok) return;
  try {
    await addChange({ entity: "stop", op: "delete", entity_key: stop.stop_id, after: null, base_row_version: stop.row_version }, { merge: false });
    showStop(stop.stop_id);
  } catch (e) {
    toast(e.message, "error");
  }
}

// ------------------------------------------------------------------ geofence (docs section 24)
// A stop's surveyed circular boundary. `existing` is the live geofence row for
// this stop if one exists, or null/undefined for a brand-new one — same
// create-vs-update split every other editor here uses, keyed by stop_id since
// a stop has at most one geofence (0034_geofence.sql).
function geofenceCentroid(points) {
  const n = points.length;
  return { lat: points.reduce((s, p) => s + p.lat, 0) / n, lon: points.reduce((s, p) => s + p.lon, 0) / n };
}

// A default shape to start dragging from when switching between the two -
// not a projection either preserves exactly, just a reasonable place to begin.
function circleToPolygon(lat, lon, radius_m, n = 8) {
  return Array.from({ length: n }, (_, i) => map.destPoint(lat, lon, radius_m, (360 / n) * i));
}
function polygonToCircle(points) {
  const c = geofenceCentroid(points);
  const radius_m = Math.round(points.reduce((s, p) => s + haversine(c.lat, c.lon, p.lat, p.lon), 0) / points.length);
  return { lat: c.lat, lon: c.lon, radius_m: Math.max(1, radius_m) };
}

// A stop's geofence: a circle by default (centre + radius, the common case -
// gps-processor's own detection is radius-based, docs section 24), or a
// custom shape traced on the map for a depot fence or a footprint a disc
// does not fit. Switching between the two while editing converts the current
// shape into a starting point for the other, rather than losing it.
export async function editGeofence(stop, existing) {
  if (!(await requireDraft())) return;
  const prior = existingChange("geofence", stop.stop_id);
  const draftAfter = prior ? prior.after : {};
  const base = existing || { shape: "circle", lat: stop.lat, lon: stop.lon, radius_m: 100, polygon: null };
  let shape = draftAfter.shape || base.shape || "circle";
  let circleState = {
    lat: draftAfter.lat ?? (base.shape === "circle" ? base.lat : stop.lat),
    lon: draftAfter.lon ?? (base.shape === "circle" ? base.lon : stop.lon),
    radius_m: draftAfter.radius_m ?? (base.shape === "circle" ? base.radius_m : 100),
  };
  let polygonState = draftAfter.polygon || (base.shape === "polygon" ? base.polygon : null)
    || circleToPolygon(circleState.lat, circleState.lon, circleState.radius_m);

  const unsaved = guard(`Your changes to ${stop.name}’s geofence are not in the draft yet.`);
  const problems = h("div");
  const cancel = () => { unsaved.done(); map.endModes(); showStop(stop.stop_id); };

  const save = async (ev) => {
    ev.preventDefault();
    let after;
    if (shape === "circle") {
      const { lat, lon, radius_m } = circleState;
      if (!Number.isFinite(lat) || lat < -90 || lat > 90) { clear(problems, h("p.notice.error", "Latitude must be a number between -90 and 90.")); return; }
      if (!Number.isFinite(lon) || lon < -180 || lon > 180) { clear(problems, h("p.notice.error", "Longitude must be a number between -180 and 180.")); return; }
      if (!Number.isFinite(radius_m) || radius_m <= 0) { clear(problems, h("p.notice.error", "Radius must be a whole number of metres greater than zero.")); return; }
      after = { lat, lon, shape: "circle", radius_m: Math.round(radius_m) };
    } else {
      if (polygonState.length < 3) { clear(problems, h("p.notice.error", "A custom shape needs at least 3 points.")); return; }
      const c = geofenceCentroid(polygonState);
      after = { lat: c.lat, lon: c.lon, shape: "polygon", polygon: polygonState };
    }
    try {
      // A geofence's key is the stop's own id, never freshly minted, so unlike
      // a new stop or route, re-submitting this form before the draft commits
      // must update the one pending "create" rather than stack another.
      const res = existing
        ? await addChange({ entity: "geofence", op: "update", entity_key: stop.stop_id, after, base_row_version: existing.row_version })
        : await addChange({ entity: "geofence", op: "create", entity_key: stop.stop_id, after: { stop_id: stop.stop_id, ...after } }, { sameAs: () => true });
      if (!res) return;
      unsaved.done();
      map.endModes();
      if (res.problems.some((p) => p.level === "error")) { clear(problems, problemList(res.problems)); return; }
      showStop(stop.stop_id);
    } catch (e) {
      clear(problems, h("p.notice.error", e.message));
    }
  };

  // A shape switch rebuilds the whole panel (different fields, a different
  // map mode). A drag, a typed value or a point add/remove must not: tearing
  // the Leaflet layer down mid-drag would cut the gesture off, so those only
  // update this shape's own small pieces in place.
  function buildCircleFields() {
    const f = {
      lat: h("input", { type: "number", id: "geofence-lat", step: "any", value: String(circleState.lat) }),
      lon: h("input", { type: "number", id: "geofence-lon", step: "any", value: String(circleState.lon) }),
      radius_m: h("input", { type: "number", id: "geofence-radius", step: "1", min: "1", value: String(Math.round(circleState.radius_m)) }),
    };
    const setShapes = map.editGeofenceCircle(circleState, circleState.radius_m, (c) => {
      circleState = c;
      f.lat.value = c.lat.toFixed(7);
      f.lon.value = c.lon.toFixed(7);
      f.radius_m.value = String(c.radius_m);
      unsaved.touch();
    });
    const typed = debounce(() => {
      const lat = Number(f.lat.value), lon = Number(f.lon.value), radius_m = Number(f.radius_m.value);
      if (!Number.isFinite(lat) || !Number.isFinite(lon) || !Number.isFinite(radius_m) || radius_m <= 0) return;
      circleState = { lat, lon, radius_m };
      setShapes(lat, lon, radius_m);
      unsaved.touch();
    }, 300);
    f.lat.addEventListener("input", typed);
    f.lon.addEventListener("input", typed);
    f.radius_m.addEventListener("input", typed);
    return h("div",
      h("div.field-row",
        h("label.field", { for: "geofence-lat" }, h("span", "Latitude"), f.lat),
        h("label.field", { for: "geofence-lon" }, h("span", "Longitude"), f.lon)),
      h("label.field", { for: "geofence-radius" }, h("span", "Radius (metres)"), f.radius_m),
      h("p.hint", "Drag the pin on the map to move it, or the small handle to resize the radius - or type exact values here."));
  }

  function buildPolygonFields() {
    const hint = h("p.hint");
    const list = h("ul.plain-list");
    const refresh = () => {
      hint.textContent = `${polygonState.length} points. Click the map to add one, drag a point to move it, double-click a point to remove it.`;
      clear(list, ...polygonState.map((p, i) => h("li",
        h("span.mono", `${p.lat.toFixed(6)}, ${p.lon.toFixed(6)}`),
        polygonState.length > 3 ? h("button.btn.quiet.small", {
          type: "button",
          on: { click: () => { polygonState = polygonState.filter((_, j) => j !== i); setShapes(polygonState); refresh(); unsaved.touch(); } },
        }, "Remove") : null,
      )));
    };
    const setShapes = map.editGeofencePolygon(polygonState, (pts) => { polygonState = pts; refresh(); unsaved.touch(); });
    refresh();
    return h("div", hint, list);
  }

  const switchTo = (newShape) => {
    if (newShape === shape) return;
    if (newShape === "polygon") polygonState = circleToPolygon(circleState.lat, circleState.lon, circleState.radius_m);
    else circleState = polygonToCircle(polygonState);
    shape = newShape;
    unsaved.touch();
    renderAll();
  };

  function renderAll() {
    clear(panel(), h("form", { novalidate: true, on: { submit: save } },
      h("section.section",
        h("button.btn.quiet.small", { type: "button", style: "justify-self:start", on: { click: cancel } }, "Back to the stop"),
        h("h1", existing ? `Edit geofence for ${stop.name}` : `Add geofence for ${stop.name}`),
        h("p.ids", `Stop ${stop.stop_id}. Changes go into draft "${state.draft.title}".`),
        h("p.hint", "The boundary gps-processor checks a vehicle against to detect arrival, dwell and departure here. A circle fits most stops; draw a custom shape for a depot fence or a footprint a disc does not fit."),
        h("div.btn-row",
          h("button.btn" + (shape === "circle" ? "" : ".secondary"), { type: "button", "aria-pressed": String(shape === "circle"), on: { click: () => switchTo("circle") } }, "Circle"),
          h("button.btn" + (shape === "polygon" ? "" : ".secondary"), { type: "button", "aria-pressed": String(shape === "polygon"), on: { click: () => switchTo("polygon") } }, "Custom shape")),
        shape === "circle" ? buildCircleFields() : buildPolygonFields(),
        problems),
      h("div.sticky-actions", h("div.btn-row",
        h("button.btn", { type: "submit" }, existing ? "Update in draft" : "Add to draft"),
        h("button.btn.secondary", { type: "button", on: { click: cancel } }, "Cancel"))),
    ));
  }
  renderAll();
}

export async function deleteGeofence(stop, existing) {
  if (!(await requireDraft())) return;
  const ok = await confirmDialog("Delete this geofence?", `Removes the surveyed boundary for ${stop.name}. The stop itself, and its depot flag if set, are not affected.`, { confirm: "Add deletion to draft", danger: true });
  if (!ok) return;
  try {
    await addChange({ entity: "geofence", op: "delete", entity_key: stop.stop_id, after: null, base_row_version: existing.row_version }, { merge: false });
    showStop(stop.stop_id);
  } catch (e) {
    toast(e.message, "error");
  }
}

// ------------------------------------------------------------------ route stop list
// stop_name and lat/lon are for display; stop_name_override (a route's own
// spelling of the stop) and provider_id are data and go back to the server, as
// do the GTFS fields a row may carry (section 16) - only where it has them.
const GTFS_ROW_FIELDS = ["stop_headsign", "pickup_type", "drop_off_type", "timepoint"];
const gtfsFields = (r) => Object.fromEntries(GTFS_ROW_FIELDS.filter((k) => r[k] != null).map((k) => [k, r[k]]));
const toRow = (r) => ({
  stop_id: r.stop_id, stop_name: r.stop_name, lat: r.lat, lon: r.lon, parent_station: r.parent_station,
  stop_type: r.stop_type, stage_no: r.stage_no, stage_name: r.stage_name,
  marker_id: r.marker_id, marker_name: r.marker_name, marker_lat: r.marker_lat, marker_lon: r.marker_lon,
  stop_name_override: r.stop_name_override ?? null, provider_id: r.provider_id ?? null,
  ...gtfsFields(r),
});

// `created`: the route itself is new in the draft, so there is no live list.
export async function editRouteRows(route, { created = false } = {}) {
  if (!(await requireDraft())) return;
  const prior = existingChange("route_stops", route.route_id);
  let baseHash = route.rows_hash;
  let rows = route.rows.map(toRow);
  // Problems the live route already has are shown as warnings: an edit is only
  // blocked by what it introduces (the server grades the same way).
  const liveRows = created ? [] : route.rows.map(toRow);
  const liveProblems = created ? [] : validateRows(liveRows).map((p) => problemKey(p, liveRows));
  // The list as the draft has it, not only after a stop list change: on a feed
  // built from stages the draft changes stages, and a stop added through them
  // (one new in the draft, too) is in the list the next time it is opened.
  if (!created && state.draft) {
    try {
      const preview = await get(`change-sets/${enc(state.draft.change_set_id)}/preview/routes/${enc(route.route_id)}`);
      rows = preview.rows.map(toRow);
    } catch (e) {
      toast(e.message, "error");
    }
  }
  if (prior) baseHash = prior.after.base_rows_hash || baseHash;
  const label = route.short_name || route.route_id;
  const unsaved = guard(`Your changes to the stops of route ${label} are not in the draft yet.`);
  let active = null;            // {kind: "insert", at} or {kind: "change", index}
  let activePicker = null;
  let serverProblems = null;
  const typedName = new WeakSet(); // rows whose stage name was typed ("Other name…")
  const list = h("ol.stops");
  const summary = h("div", { "aria-live": "polite" });
  const fixAllBtn = h("button.btn.secondary.small", { type: "button", hidden: true }, "Set every intermediate stop to its stage");

  // Every row operation is one step to undo: the list before and after it. The
  // steps go when the list is saved into the draft.
  const history = undoScope("the stop list");
  const copyRows = (from) => from.map((r) => { const c = { ...r }; if (typedName.has(r)) typedName.add(c); return c; });
  let snap = copyRows(rows);
  const restore = (to) => {
    rows = copyRows(to);
    snap = to;
    active = null;
    serverProblems = null;
    unsaved.touch();
    redraw();
  };
  const edited = (label = "changed the stop list") => {
    serverProblems = null;
    unsaved.touch();
    const before = snap, after = copyRows(rows);
    snap = after;
    history.push({ label, undo: () => restore(before), redo: () => restore(after) });
  };

  // stage names this route already uses, in route order, for the stage name choice
  const stageNames = () => {
    const seen = new Set();
    return [...rows, ...liveRows].filter((r) => r.stop_type !== "ROUTE CORRECTION").map((r) => (r.stage_name || "").trim())
      .filter((n) => n && !seen.has(n) && seen.add(n));
  };

  const redraw = ({ refit = false, focus = null } = {}) => {
    const all = gradeProblems(validateRows(rows), rows, liveProblems);
    const problems = all.filter((p) => !p.existing);
    const existing = all.filter((p) => p.existing);
    const byRow = new Map();
    all.forEach((p) => { if (!byRow.has(p.index)) byRow.set(p.index, []); byRow.get(p.index).push(p); });
    const fixable = all.filter((p) => p.fix);
    fixAllBtn.hidden = fixable.length < 2;
    const jump = (p) => (p.index < 0 ? p.message : h("a", { href: `#row-${p.index}`, on: { click: (ev) => { ev.preventDefault(); document.getElementById(`row-${p.index}`)?.focus(); } } }, p.message));
    clear(summary,
      problems.length
        ? h("div.notice.error", h("p", h("strong", `${plural(problems.length, "problem")} to fix before submitting`)),
            h("ul", problems.slice(0, 6).map((p) => h("li", jump(p)))),
            problems.length > 6 ? h("p", `and ${problems.length - 6} more, marked in red below.`) : null)
        : existing.length || !rows.length ? null : h("p.notice.ok", "The fare stages are consistent."),
      existing.length
        ? h("div.notice.warning", h("p", h("strong", `${plural(existing.length, "problem")} already in the live route`)),
            h("p", "These do not stop you submitting, but please fix them if you can."),
            h("ul", existing.slice(0, 6).map((p) => h("li", jump(p)))),
            existing.length > 6 ? h("p", `and ${existing.length - 6} more, marked in amber below.`) : null)
        : null,
      problemList(serverProblems));
    if (activePicker) activePicker.close();
    activePicker = null;
    const items = [];
    if (!rows.length) items.push(h("li.empty-route", h("p", "This route has no stops yet. Add the first stop; it starts fare stage 1.")));
    items.push(slot(0));
    rows.forEach((r, i) => {
      items.push(rowEditor(r, i, byRow.get(i) || []));
      if (i < rows.length - 1) items.push(slot(i + 1));
    });
    if (rows.length) items.push(slot(rows.length));
    clear(list, items);
    map.showRoute({ ...route, rows }, { fit: refit && rows.some((r) => r.lat != null) });
    if (activePicker) activePicker.focus();
    else if (focus) document.getElementById(focus)?.focus();
  };

  // the row that opened the stage row i is in: a stage stop, or a jump stop
  // with a stage of its own
  const stageBefore = (i) => {
    const opens = stageOpeners(rows);
    for (let k = i; k >= 0; k--) if (opens[k]) return rows[k];
    return null;
  };

  // A stop near where the new or changed row goes, to rank suggestions by.
  const nearFor = (at, skip = -1) => {
    for (let k = at - 1; k >= 0; k--) if (k !== skip && rows[k].lat != null) return { lat: rows[k].lat, lon: rows[k].lon, label: `stop ${k + 1}` };
    for (let k = at; k < rows.length; k++) if (k !== skip && rows[k].lat != null) return { lat: rows[k].lat, lon: rows[k].lon, label: `stop ${k + 1}` };
    return null;
  };

  function slotLabel(at) {
    if (!rows.length) return ["Add the first stop", "Add the first stop"];
    if (at === 0) return ["Add a stop at the start", "Add a stop before stop 1"];
    if (at === rows.length) return ["Add a stop at the end", `Add a stop after stop ${rows.length}`];
    return ["Add stop here", `Add a stop between stop ${at} and stop ${at + 1}`];
  }

  function slot(at) {
    const [visible, spoken] = slotLabel(at);
    if (active && active.kind === "insert" && active.at === at) {
      const near = nearFor(at);
      // the stops either side are never offered: a stop twice in a row is not allowed
      const neighbours = [rows[at - 1], rows[at]].filter((r) => r && r.stop_id).map((r) => r.stop_id);
      activePicker = stopPicker({
        title: spoken,
        near,
        exclude: neighbours,
        excludeReason: "it is already next to this place in the route, and a bus cannot stop at one stop twice in a row.",
        mapMessage: `Click the stop to add ${at === rows.length ? "at the end" : at === 0 ? "at the start" : `after stop ${at}`}.`,
        onPick: (s) => insertAt(at, s),
        onCancel: () => { active = null; redraw({ focus: `add-${at}` }); },
      });
      return h("li.add-slot.open", activePicker.el);
    }
    const edge = at === 0 || at === rows.length;
    return h("li.add-slot", { class: edge ? "edge" : "" },
      h("button.add-stop", { type: "button", id: `add-${at}`, "aria-label": spoken, on: { click: () => { active = { kind: "insert", at }; redraw(); } } },
        h("span.plus", { "aria-hidden": "true" }, "+"), visible));
  }

  function insertAt(at, stop) {
    const servedBefore = rows.slice(0, at).some((r) => !SERVED_EXCLUDE.has(r.stop_type));
    const st = stageBefore(at - 1);
    const next = rows[at];
    const row = {
      stop_id: stop.stop_id, stop_name: stop.name, lat: stop.lat, lon: stop.lon, parent_station: stop.parent_station || null,
      stop_type: servedBefore ? "INTERMEDIATE STOP" : "NEW STOP",
      stage_no: servedBefore && st ? st.stage_no : next ? next.stage_no ?? 1 : 1,
      stage_name: servedBefore && st ? st.stage_name : stop.name,
      marker_id: null, marker_name: null, marker_lat: null, marker_lon: null,
      stop_name_override: null, provider_id: null, draft: !!stop.draft,
    };
    rows.splice(at, 0, row);
    active = null;
    edited(`added ${stop.name} as stop ${at + 1}`);
    redraw({ focus: `row-${at}` });
    toast(`Added ${stop.name} as stop ${at + 1}${row.stop_type === "NEW STOP" ? ", starting a fare stage" : ""}.`);
  }

  function changeStop(i, stop) {
    const r = rows[i];
    const dropped = r.stop_name_override;
    Object.assign(r, {
      stop_id: stop.stop_id, stop_name: stop.name, lat: stop.lat, lon: stop.lon, parent_station: stop.parent_station || null,
      stop_name_override: null, draft: !!stop.draft,
    });
    active = null;
    edited(`changed stop ${i + 1} to ${stop.name}`);
    redraw({ focus: `row-${i}` });
    toast(`Stop ${i + 1} is now ${stop.name} (${stop.stop_id}).${dropped ? ` The route's own spelling "${dropped}" was for the old stop and is removed.` : ""}`);
  }

  // Changing a stage stop's (or a jump stop's) number or name carries along the
  // rows after it in its stage that matched it, so the fare rule keeps holding.
  function setStage(i, patch) {
    const r = rows[i];
    const opens = stageOpeners(rows);
    const old = { stage_no: r.stage_no, stage_name: r.stage_name };
    Object.assign(r, patch);
    if (r.stop_type === "NEW STOP" || r.stop_type === "JUMP STOP") {
      for (let k = i + 1; k < rows.length && !opens[k]; k++) {
        if (String(rows[k].stage_no) === String(old.stage_no) && (rows[k].stage_name || "") === (old.stage_name || "")) {
          rows[k].stage_no = r.stage_no;
          rows[k].stage_name = r.stage_name;
        }
      }
    }
    edited(`changed the fare stage at stop ${i + 1}`);
    redraw();
  }

  // A jump stop's stage number is optional. Left empty, the stop is in the
  // stage before it; a number of its own opens that stage, named after the stop
  // until another name is chosen.
  function setJumpStage(i, value) {
    const r = rows[i];
    const open = stageBefore(i - 1);
    const no = value === "" ? null : Number(value);
    if (no === null || (open && no === Number(open.stage_no))) {
      setStage(i, open ? { stage_no: open.stage_no, stage_name: open.stage_name } : { stage_no: null });
    } else if (open && String(r.stage_no) === String(open.stage_no)) {
      setStage(i, { stage_no: no, stage_name: (r.stop_name || "").trim() || r.stage_name });
    } else {
      setStage(i, { stage_no: no });
    }
  }

  function stageNameControl(r, i) {
    const own = (r.stop_name || "").trim();
    const current = r.stage_name || "";
    const typed = typedName.has(r);
    const others = stageNames().filter((n) => n !== own);
    const select = h("select.stage-name-select", {
      id: `stage-name-${i}`, "aria-label": `Stage name at stop ${i + 1}`,
      on: {
        change: (ev) => {
          const v = ev.target.value;
          if (v === "other") {
            typedName.add(r);
            redraw({ focus: `stage-other-${i}` });
            return;
          }
          typedName.delete(r);
          setStage(i, { stage_name: v.slice(5) });
        },
      },
    },
    own ? h("optgroup", { label: "This stop's name" }, h("option", { value: `name:${own}`, selected: !typed && current === own }, own)) : null,
    others.length ? h("optgroup", { label: "Stage names on this route" }, others.map((n) => h("option", { value: `name:${n}`, selected: !typed && current === n }, n))) : null,
    current ? null : h("option", { value: "name:", selected: !typed }, "(no stage name yet)"),
    h("option", { value: "other", selected: typed }, "Other name…"));
    const other = typed
      ? h("input.stage-name-input", {
          type: "text", id: `stage-other-${i}`, value: current, "aria-label": `Other stage name at stop ${i + 1}`,
          placeholder: "Type the stage name", on: { change: (ev) => setStage(i, { stage_name: ev.target.value.trim() }) },
        })
      : null;
    return [select, other];
  }

  function rowEditor(r, i, problems) {
    const isMarker = r.stop_type === "ROUTE CORRECTION";
    const kind = { "NEW STOP": "new", "JUMP STOP": "jump", "ROUTE CORRECTION": "marker" }[r.stop_type] || "";
    let detail;
    if (isMarker) {
      detail = h("span.meta", "Bends the map line. Not a stop passengers can use.");
    } else {
      const type = h("select", { "aria-label": `Type of stop ${i + 1}`, on: { change: (ev) => {
        const t = ev.target.value;
        if (t === "INTERMEDIATE STOP") {
          const st = stageBefore(i - 1);
          Object.assign(rows[i], { stop_type: t }, st ? { stage_no: st.stage_no, stage_name: st.stage_name } : {});
        } else {
          Object.assign(rows[i], { stop_type: t });
        }
        edited(`changed the type of stop ${i + 1}`);
        redraw({ focus: null });
      } } }, ["NEW STOP", "INTERMEDIATE STOP", "JUMP STOP"].map((t) => h("option", { value: t, selected: t === r.stop_type }, STOP_TYPE_LABEL[t])),
      r.stop_type === "HIDDEN STOP" ? h("option", { value: "HIDDEN STOP", selected: true }, STOP_TYPE_LABEL["HIDDEN STOP"]) : null);
      const line = [type];
      if (r.stop_type === "NEW STOP") {
        line.push(
          h("label.inline", { for: `stage-no-${i}` }, "stage"),
          h("input.stage-no-input", { type: "number", min: "0", id: `stage-no-${i}`, value: String(r.stage_no ?? ""), "aria-label": `Stage number at stop ${i + 1}`,
            on: { change: (ev) => setStage(i, { stage_no: ev.target.value === "" ? null : Number(ev.target.value) }) } }),
          ...stageNameControl(r, i));
      } else if (r.stop_type === "JUMP STOP") {
        const open = stageBefore(i - 1);
        const own = !open || String(r.stage_no) !== String(open.stage_no);
        line.push(
          h("label.inline", { for: `stage-no-${i}` }, "stage"),
          h("input.stage-no-input", { type: "number", min: "0", id: `stage-no-${i}`, value: own ? String(r.stage_no ?? "") : "", placeholder: "none",
            "aria-label": `Stage number at stop ${i + 1}, optional`, "aria-describedby": own ? null : `stage-hint-${i}`,
            on: { change: (ev) => setJumpStage(i, ev.target.value) } }),
          ...(own
            ? stageNameControl(r, i)
            : [h("span.meta", { id: `stage-hint-${i}` }, open ? `optional; in stage ${open.stage_no}, ${open.stage_name || "no name"}` : "optional")]));
      } else {
        line.push(h("span.meta", `stage ${r.stage_no ?? "?"}, ${r.stage_name || "no name"}`));
      }
      detail = h("div.row-edit-line", line);
    }
    const errs = problems.map((p) => h(p.existing ? "span.row-warning" : "span.row-error", p.message, p.fix
      ? [" ", h("button.btn.quiet.small", { type: "button", on: { click: () => { Object.assign(rows[i], p.fix); edited(`set stop ${i + 1} to stage ${p.fix.stage_no}`); redraw(); } } }, `Use stage ${p.fix.stage_no}`)]
      : null));
    const rowState = problems.some((p) => !p.existing) ? "has-error" : problems.length ? "has-warning" : "";
    const changing = active && active.kind === "change" && active.index === i;
    let pickerEl = null;
    if (changing) {
      activePicker = stopPicker({
        title: `Change stop ${i + 1} (${r.stop_name || r.stop_id}) to`,
        near: r.lat != null ? { lat: r.lat, lon: r.lon, label: "the current stop" } : nearFor(i, i),
        exclude: [rows[i - 1], r, rows[i + 1]].filter((x) => x && x.stop_id).map((x) => x.stop_id),
        excludeReason: "it is this stop or the one next to it, and a bus cannot stop at one stop twice in a row.",
        mapMessage: `Click the stop to use as stop ${i + 1}.`,
        onPick: (s) => changeStop(i, s),
        onCancel: () => { active = null; redraw({ focus: `change-${i}` }); },
      });
      pickerEl = activePicker.el;
    }
    const meta = [r.stop_id, r.parent_station ? `in station ${r.parent_station}` : null, r.draft ? "new in your draft" : null,
      r.stop_name_override ? "this route's own spelling" : null].filter(Boolean).join(" · ");
    return h("li.row", { class: `${kind} ${rowState}`, id: `row-${i}`, tabindex: "-1" },
      h("span.node", { "aria-hidden": "true" }),
      h("div.row-edit",
        h("div.row-head",
          h("span.seq", String(i + 1)),
          h("span.name", isMarker ? `Map shaping point: ${r.marker_name || r.marker_id}` : `${r.stop_name || r.stop_id}`),
          tools(i)),
        isMarker ? null : h("div.row-sub", h("span.meta", meta),
          h("button.btn.quiet.small", { type: "button", id: `change-${i}`, "aria-expanded": String(changing),
            on: { click: () => { active = changing ? null : { kind: "change", index: i }; redraw({ focus: `change-${i}` }); } } }, "Change stop")),
        detail, errs, pickerEl));
  }

  function move(i, delta) {
    const j = i + delta;
    if (j < 0 || j >= rows.length) return;
    [rows[i], rows[j]] = [rows[j], rows[i]];
    active = null;
    edited(`moved stop ${i + 1} ${delta < 0 ? "up" : "down"}`);
    redraw({ focus: `row-${j}` });
  }

  function tools(i) {
    return h("div.row-tools",
      h("button.icon-btn", { type: "button", title: "Move up", "aria-label": `Move stop ${i + 1} up`, disabled: i === 0, on: { click: () => move(i, -1) } }, "↑"),
      h("button.icon-btn", { type: "button", title: "Move down", "aria-label": `Move stop ${i + 1} down`, disabled: i === rows.length - 1, on: { click: () => move(i, 1) } }, "↓"),
      h("button.icon-btn", { type: "button", title: "Remove from the route", "aria-label": `Remove stop ${i + 1}`, on: { click: () => {
        const [gone] = rows.splice(i, 1);
        active = null;
        edited(`removed ${gone.stop_name || gone.marker_name || "a row"}`);
        redraw({ focus: rows.length ? `row-${Math.min(i, rows.length - 1)}` : "add-0" });
        toast(`Removed ${gone.stop_name || gone.marker_name || "the row"} from the route.`);
      } } }, "×"));
  }

  fixAllBtn.addEventListener("click", () => {
    validateRows(rows).filter((p) => p.fix).forEach((p) => Object.assign(rows[p.index], p.fix));
    edited("set every intermediate stop to its stage");
    redraw();
  });

  async function renumber() {
    const opens = stageOpeners(rows);
    const firstStage = rows.find((r, i) => opens[i]);
    if (!firstStage) { toast("There are no stage stops to number yet.", "error"); return; }
    const stages = opens.filter(Boolean).length;
    const from = await modal("Renumber stages in order", (close) => {
      const startIn = h("input", { type: "number", id: "renumber-start", min: "0", value: String(Number.parseInt(firstStage.stage_no, 10) || 1) });
      const preview = h("p", { "aria-live": "polite" });
      const show = () => {
        const s = Number.parseInt(startIn.value, 10);
        if (Number.isNaN(s)) { preview.textContent = "Enter the number of the first stage."; return; }
        const { changed } = renumberStages(rows, s);
        preview.textContent = changed
          ? `The ${plural(stages, "stage")} will be numbered ${s} to ${s + stages - 1}. ${plural(changed, "stop")} will change.`
          : "The stages are already numbered in order from that number. Nothing will change.";
      };
      startIn.addEventListener("input", show);
      show();
      return h("form", { style: "display:grid;gap:12px", on: { submit: (ev) => { ev.preventDefault(); const s = Number.parseInt(startIn.value, 10); if (!Number.isNaN(s)) close(s); } } },
        h("p", "Stage stops, and jump stops with a stage of their own, are numbered one after another in route order. Every other stop then takes the number and name of the stage it is in."),
        h("p.notice.warning", "Fares depend on how many stages apart two stops are. If this route skips a stage number on purpose, check the fare chart before renumbering."),
        h("label.field", { for: "renumber-start" }, h("span", "Number of the first stage"), startIn),
        preview,
        h("div.btn-row", h("button.btn", { type: "submit" }, "Renumber stages"), h("button.btn.secondary", { type: "button", on: { click: () => close(undefined) } }, "Cancel")));
    });
    if (from === undefined) return;
    const { rows: next, changed } = renumberStages(rows, from);
    if (!changed) { toast("The stages were already numbered in order."); return; }
    rows.forEach((r, i) => Object.assign(r, { stage_no: next[i].stage_no, stage_name: next[i].stage_name }));
    edited("renumbered the stages");
    redraw();
    toast(`Stages renumbered: ${plural(changed, "stop")} changed.`);
  }

  const cancel = () => {
    unsaved.done();
    map.endModes();
    showRoute(route.route_id, { preview: created });
  };
  // The edit as changes to the route's stages. Returns true when it was handled
  // here (saved, refused or cancelled), false when the route has no stages and
  // the ordinary stop-list change applies.
  const saveThroughStages = async (payload) => {
    // only a feed served from its stages has any; everywhere else the route is
    // its stop list and the ordinary change applies
    if (!usesStages()) return false;
    // the route's stages as the draft has them: a route new in the draft has
    // none live, and a stage the draft made or changed is the one to edit
    let info;
    try {
      info = await get(state.draft
        ? `change-sets/${enc(state.draft.change_set_id)}/preview/routes/${enc(route.route_id)}/stages`
        : `feeds/${enc(state.feedId)}/routes/${enc(route.route_id)}/stages`);
    } catch {
      return false;
    }
    if (!info.has_stages) return false;
    if (!info.in_sync) {
      toast("This route's stop list was changed outside its stages. Choose its stages again first (Change stages), then edit its stops.", "error");
      return true;
    }

    // the edited list, cut into fare stages the way the stages themselves are
    const runs = [];
    for (const r of payload) {
      const last = runs[runs.length - 1];
      if (last && last.stage_no === r.stage_no) last.rows.push(r);
      else runs.push({ stage_no: r.stage_no, stage_name: r.stage_name, rows: [r] });
    }
    const stages = info.stages || [];
    // Adding or taking away a whole fare stage is a change to WHICH stages the
    // route runs, which is what Change stages is for; here the stages stay and
    // only the stops inside them move.
    if (runs.length !== stages.length || runs.some((run, i) => run.stage_no !== stages[i].stage_no)) {
      toast(`Route ${label} runs ${plural(stages.length, "fare stage")} and this list has ${runs.length}. To add, remove or reorder a fare stage use Change stages; here you change the stops inside one.`, "error");
      return true;
    }

    const asStage = (r) => ({
      stop_id: r.stop_id, stop_type: r.stop_type,
      marker_id: r.marker_id ?? null, marker_name: r.marker_name ?? null,
      marker_lat: r.marker_lat ?? null, marker_lon: r.marker_lon ?? null,
      stop_name_override: r.stop_name_override ?? null,
    });
    const sig = (list) => JSON.stringify(list.map((r) => [r.stop_id || null, r.stop_type, r.marker_id || null, r.stop_name_override || null]));
    // The route ends at its last stage's stage stop (docs section 19): what it
    // shows of that stage is the rows up to there, and the stops the stage lists
    // after it are other routes'. So that is what the edited list is set against,
    // and a stop added after it would never be called at.
    const lastAt = stages.length - 1;
    const lastRun = runs[lastAt].rows;
    if (lastAt > 0 && lastStageLength(lastRun) < lastRun.length) {
      const extra = lastRun.slice(lastStageLength(lastRun)).filter((r) => r.stop_id);
      toast(`Route ${label} ends at the stage stop of its last fare stage, ${stages[lastAt].name}. ${extra.length ? `Take ${plural(extra.length, "stop")} off the end (${extra.map((r) => r.stop_id).join(", ")}), or add` : "Add"} the next fare stage with Change stages to go on.`, "error");
      return true;
    }
    const changed = [];
    runs.forEach((run, i) => {
      const next = run.rows.map(asStage);
      const had = stages[i].rows || [];
      const cut = i === lastAt && i > 0 ? lastStageLength(had) : had.length;
      // what the stage lists past this route's end stays for the routes going on
      if (sig(next) !== sig(had.slice(0, cut))) changed.push({ stage: stages[i], rows: next, tail: had.slice(cut).map(asStage) });
    });
    if (!changed.length) {
      toast("Nothing in the stop list changed.");
      return true;
    }

    // A stage is shared. Editing it from one route's page would quietly change
    // every other route that runs it, so which is meant is asked, not assumed.
    const shared = changed.filter((c) => (c.stage.route_count || 0) > 1);
    let everyRoute = false;
    if (shared.length) {
      const others = shared.map((c) => `${c.stage.name} (${plural(c.stage.route_count, "route")})`).join(", ");
      const choice = await modal(`Change ${plural(changed.length, "stage")} of route ${label}?`, () => h("div",
        h("p", `${plural(changed.length, "fare stage")} of this route ${changed.length === 1 ? "has" : "have"} different stops now: `,
          h("strong", changed.map((c) => c.stage.name).join(", ")), "."),
        h("p", h("strong", `${shared.length === 1 ? "It is" : `${shared.length} of them are`} shared with other routes: `), others, "."),
        h("p.hint", "\u201cOnly this route\u201d gives route ", label, " a stage of its own with these stops and leaves every other route as it is. \u201cEvery route\u201d changes the shared stage itself, so all of them get these stops.")), {
        actions: [
          (close) => h("button.btn.secondary", { type: "button", on: { click: () => close(undefined) } }, "Cancel"),
          (close) => h("button.btn.secondary", { type: "button", on: { click: () => close("all") } }, "Every route using it"),
          (close) => h("button.btn", { type: "button", on: { click: () => close("one") } }, "Only this route"),
        ],
      });
      if (!choice) return true;
      everyRoute = choice === "all";
    }

    let done = 0;
    for (const c of changed) {
      const key = c.stage.stage_key || c.stage.stage_id;
      const alone = (c.stage.route_count || 0) <= 1;
      const res = alone || everyRoute
        // the stage itself changes, for every route running it
        ? await addChange({ entity: "stage", op: "update", entity_key: key, after: { rows: c.rows.concat(c.tail) } })
        // this route alone moves onto a stage of its own carrying these stops
        : await addChange({
          entity: "stage", op: "split", entity_key: "",
          after: {
            name: c.stage.name, direction: c.stage.direction || null, description: null,
            from_stage_id: key, routes: [route.route_id], rows: c.rows,
          },
        }, { merge: false });
      if (!res) return true;
      const bad = (res.problems || []).find((pb) => pb.level === "error");
      if (bad) {
        serverProblems = res.problems;
        redraw();
        summary.scrollIntoView({ block: "nearest" });
        toast(`${c.stage.name}: ${bad.message}`, "error");
        return true;
      }
      done += 1;
    }
    unsaved.done();
    history.clear();
    map.endModes();
    toast(`${plural(done, "stage")} of route ${label} ${done === 1 ? "is" : "are"} changed in your draft.`, "ok");
    showRoute(route.route_id, { preview: true });
    return true;
  };

  const save = async () => {
    const marker = (r) => r.stop_type === "ROUTE CORRECTION";
    const payload = rows.map((r) => ({
      stop_id: marker(r) ? null : r.stop_id, stop_type: r.stop_type,
      stage_no: r.stage_no, stage_name: r.stage_name,
      marker_id: marker(r) ? r.marker_id || null : null, marker_name: marker(r) ? r.marker_name || null : null,
      marker_lat: marker(r) ? r.marker_lat ?? null : null, marker_lon: marker(r) ? r.marker_lon ?? null : null,
      stop_name_override: marker(r) ? null : r.stop_name_override ?? null,
      provider_id: r.provider_id ?? null,
      ...(marker(r) ? {} : gtfsFields(r)),
    }));
    try {
      // A route built from stages does not own its stop list: the list is what
      // its stages say. So an edit made here is an edit to those stages, and is
      // written as one - a route_stops change would be refused, and rightly,
      // since it would leave the route saying one thing and its stages another.
      if (await saveThroughStages(payload)) return;
      const res = await addChange({ entity: "route_stops", op: "replace", entity_key: route.route_id, after: { rows: payload, base_rows_hash: baseHash } });
      if (!res) return;
      unsaved.done();
      history.clear();
      serverProblems = res.problems;
      if (res.problems.some((p) => p.level === "error")) {
        redraw();
        summary.scrollIntoView({ block: "nearest" });
        return;
      }
      map.endModes();
      if (created) location.hash = `#/route/${enc(route.route_id)}?draft=1`;
      else showRoute(route.route_id, { preview: true });
    } catch (e) {
      toast(e.message, "error");
    }
  };

  clear(panel(),
    h("section.section",
      h("button.btn.quiet.small", { type: "button", style: "justify-self:start", on: { click: cancel } }, "Back to the route"),
      h("h1", created ? `Stops of the new route ${label}` : `Edit stops of ${label}`),
      h("p", route.long_name || ""),
      created ? h("p.notice.draft", "This route is new in your draft. Add its stops in order: the first stop starts fare stage 1.") : null,
      h("p.hint", "A stage stop starts a fare stage. Every intermediate stop after it carries the same stage number and name, or passengers are charged the wrong fare. A jump stop's stage number is optional: give it one and it starts that stage, leave it empty and it is in the stage before it. Changing a stage's number or name updates the stops in its stage."),
      summary,
      h("div.btn-row", h("button.btn.secondary.small", { type: "button", on: { click: renumber } }, "Renumber stages in order"), fixAllBtn),
      history.buttons()),
    h("section.section", h("div.ladder.editing", list)),
    h("div.sticky-actions", h("div.btn-row",
      h("button.btn", { type: "button", on: { click: save } }, prior ? "Update in draft" : "Add to draft"),
      h("button.btn.secondary", { type: "button", on: { click: cancel } }, "Cancel"))),
  );
  redraw({ refit: true });
}

// ------------------------------------------------------------------ route details
// What goes into the draft: the line and where it came from, never the
// evidence shown beside it.
const lineChange = (line) => ({ encoded_polyline: line.encoded_polyline, polyline_source: line.polyline_source });

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

// "12–26 Sep", "28 Aug – 10 Sep"
export function dayRange(from, to) {
  const d = (s) => { const [, m, day] = String(s || "").split("-").map(Number); return { m: MONTHS[(m || 1) - 1], day }; };
  if (!from || !to) return "";
  const a = d(from), b = d(to);
  return a.m === b.m ? `${a.day}–${b.day} ${b.m}` : `${a.day} ${a.m} – ${b.day} ${b.m}`;
}

// "31 runs by 12 buses, 12–26 Sep, 94% of stops on the line, snapped by OSRM"
export function gpsEvidenceText(ev) {
  const pct = (x) => `${Math.round((Number(x) || 0) * 100)}%`;
  const snapped = ev.matched === "osrm" ? "snapped by OSRM"
    : ev.matched === "partial" ? `partly snapped by OSRM (${pct(ev.matched_share)} of the line; the rest is the GPS path)`
      : ev.osrm_error ? "not snapped: OSRM failed, so this is the GPS path as recorded" : "not snapped to roads: this is the GPS path as recorded";
  return `${plural(ev.runs_used || 0, "run")} by ${plural(ev.buses || 0, "bus", "buses")}, ${dayRange(ev.from, ev.to)}, ${pct(ev.stop_coverage)} of stops on the line, ${snapped}`;
}

function gpsEvidence(ev) {
  const low = (Number(ev.stop_coverage) || 0) < 0.8;
  return h("div",
    h("p.hint", { "data-gps-evidence": "" }, `${gpsEvidenceText(ev)}.`),
    low ? h("p.notice.warning", "Many of this route's stops are not on the line the buses drove: check the stops' positions and order before using it.") : null,
    ev.osrm_error ? h("p.hint", `OSRM said: ${ev.osrm_error}`) : null);
}

const OSRM_REASON = {
  no_segment: "Check that stop's position: it is not near any road the router knows. Or suggest the line from GPS instead.",
  no_route: "Check those two stops' positions and order. Or suggest the line from GPS instead.",
  timeout: "The road router did not answer in time. Try again in a minute, or suggest the line from GPS.",
  unreachable: "The road router could not be reached. Try again in a minute, or suggest the line from GPS.",
  http_error: "The road router refused the request. Suggest the line from GPS instead.",
};

function osrmFailure(e) {
  const reason = e.details && e.details.reason;
  return [h("p.notice.error", e.message), OSRM_REASON[reason] ? h("p.hint", { "data-failure-reason": reason }, OSRM_REASON[reason]) : null];
}

function gpsFailure(e) {
  const d = e.details || {};
  if (e.code === "gps_not_enough_runs") {
    const saw = d.bus_days === 0
      ? `No bus on route id ${d.route_id || "this"} was seen near these stops between ${dayRange(d.from, d.to)}.`
      : `Of ${plural(d.runs_seen || 0, "bus run")} seen between ${dayRange(d.from, d.to)}, ${d.runs_used || 0} passed this route's stops in order; at least ${d.min_runs || 3} are needed.`;
    return [h("p.notice.error", { "data-failure-reason": e.code }, saw),
      d.stopped === "budget"
        ? h("p.hint", { "data-stopped": "budget" }, `Reading stopped at its time limit, after ${plural(d.days_read || 0, "day")}. The GPS store may be slow right now; try again later.`)
        : h("p.hint", "Check that buses ran this route id (trips assigned to it), and the stops' order and positions, or route the line through the stops instead.")];
  }
  const hint = {
    gps_unavailable: "Map lines from GPS are not set up for this feed. Route the line through the stops instead.",
    gps_timeout: "Reading the GPS took too long. The GPS store may be slow right now; try again later.",
    job_lost: "The server reading the GPS restarted. Ask again.",
    gps_query_failed: "The GPS store could not be read. Try again in a minute.",
    gps_bad_route_id: "This route's id cannot be used to find its buses.",
  }[e.code];
  return [h("p.notice.error", { "data-failure-reason": e.code }, e.message), hint ? h("p.hint", hint) : null];
}

export async function editRouteDetails(route, { created = false } = {}) {
  if (!(await requireDraft())) return;
  const createChange = created ? createdChange("route", route.route_id) : null;
  const prior = existingChange("route", route.route_id);
  const base = createChange ? createChange.after : route;
  const start = { short_name: base.short_name || "", long_name: base.long_name || "", color: base.color || "", active: base.active !== false, route_tag: base.route_tag || "", ...(prior && !createChange ? prior.after : {}) };
  let proposed = prior && prior.after.encoded_polyline ? { encoded_polyline: prior.after.encoded_polyline, polyline_source: prior.after.polyline_source } : null;
  // The route's stops as the draft has them: what a line is drawn with,
  // checked against, and drawn through when there is none to start from.
  // Read before the panel is built, so nothing uses the live list meanwhile.
  let rows = route.rows || [];
  if (!created && state.draft) {
    try {
      const p = await get(`change-sets/${enc(state.draft.change_set_id)}/preview/routes/${enc(route.route_id)}`);
      if (p && Array.isArray(p.rows)) rows = p.rows;
    } catch { /* the live stops, then */ }
  }
  // the map editor while the line is edited by hand (docs section 28)
  let editing = null;
  const pointsOf = (encoded) => { try { return encoded ? decodePolyline(encoded) : []; } catch { return []; } };
  const savedPoints = () => pointsOf(route.encoded_polyline);
  // what editing starts from, or goes back to when every edit is undone
  const baseline = () => { const s = savedPoints(); return s.length >= 2 ? s : throughStops(rows); };
  const shownPoints = () => (proposed ? pointsOf(proposed.encoded_polyline) : editing ? baseline() : savedPoints());
  // GIMS keeps an inactive route out of its lists only for a feed it serves
  // from these tables (docs section 18.17): the nightly build has no such thing
  const config = created ? {} : await get(`feeds/${enc(state.feedId)}/config`).catch(() => ({}));
  const fromBuild = !!config.data_source && config.data_source !== "db";
  const unsaved = guard(`Your changes to route ${route.short_name || route.route_id} are not in the draft yet.`);
  const f = {
    short_name: h("input", { type: "text", id: "route-short", value: start.short_name }),
    long_name: h("input", { type: "text", id: "route-long", value: start.long_name }),
    color: h("input", { type: "text", id: "route-color", value: start.color || "", placeholder: "#0B6660", maxlength: "7" }),
    active: h("input", { type: "checkbox", id: "route-active", checked: start.active !== false, "aria-describedby": "route-active-hint",
      disabled: fromBuild && start.active !== false }),
    route_tag: h("input", { type: "text", id: "route-tag", value: start.route_tag, placeholder: "e.g. METRO_FEEDER", "aria-describedby": "route-tag-hint" }),
  };
  const swatch = h("input", { type: "color", value: /^#[0-9a-f]{6}$/i.test(start.color) ? start.color : "#14252a", "aria-label": "Pick a colour" });
  swatch.addEventListener("input", () => { f.color.value = swatch.value.toUpperCase(); unsaved.touch(); });
  f.color.addEventListener("input", () => { if (/^#[0-9a-f]{6}$/i.test(f.color.value)) swatch.value = f.color.value; });
  const lineStatus = h("div");
  const problems = h("div");
  const more = gtfsSection("routes.txt", ROUTE_GTFS, createChange ? createChange.after : route.gtfs, createChange ? null : prior && prior.after, "route-gtfs",
    "Fields of routes.txt the feed may carry: a description, a web page, the order apps list routes in, continuous stopping, its network, agency and type.");
  const history = undoScope("this route");
  history.fields([[f.short_name, "the route number"], [f.long_name, "the route name"], [f.color, "the colour"], [f.active, "whether it is active"], [f.route_tag, "the fare tag"]]);
  // a colour picked from the swatch is one step, like a typed one
  swatch.addEventListener("change", () => f.color.dispatchEvent(new Event("change", { bubbles: true })));
  const setLine = (line, label) => {
    const before = proposed;
    proposed = line;
    history.push({ label, undo: () => { proposed = before; unsaved.touch(); showProposal(); }, redo: () => { proposed = line; unsaved.touch(); showProposal(); } });
    showProposal();
  };

  const showProposal = () => {
    if (editing) {
      editing.replace(shownPoints());
      // drawing on: the next stretch starts where the line now ends (an undo moves it)
      if (drawing && drawing.which !== "fresh") {
        const pts = shownPoints();
        drawing.from = drawing.which === "start" ? pts[0] : pts[pts.length - 1];
        editing.setDrawFrom(drawing.from);
      }
      checkStops();
      clear(lineStatus, proposed
        ? [h("p.notice.ok", { "data-line-stats": "" }, `Map line edited by hand: ${fmtMetres(lineLength(shownPoints()))}, ${plural(shownPoints().length, "point")}. It is saved when you add these changes to the draft.`),
          h("button.btn.quiet.small", { type: "button", on: { click: () => setLine(null, "discarded the new map line") } }, "Discard the new map line")]
        : h("p.hint", "Not changed yet."));
      return;
    }
    checkStops();
    if (!proposed) {
      map.clearRoute("proposal");
      clear(lineStatus, h("p.hint", route.encoded_polyline ? "This route has a saved map line." : "This route has no map line yet."));
      return;
    }
    // with the stops as the draft has them: the ones the line was drawn through
    map.showRoute({ ...route, rows, encoded_polyline: proposed.encoded_polyline }, { layer: "proposal", dashed: true, color: "#0b6660", fit: true });
    let km = "";
    try {
      const pts = decodePolyline(proposed.encoded_polyline);
      let d = 0;
      for (let i = 1; i < pts.length; i++) d += haversine(pts[i - 1][0], pts[i - 1][1], pts[i][0], pts[i][1]);
      km = fmtMetres(d);
    } catch { /* shown as-is */ }
    const from = { gps: "from GPS", osrm: "through the stops", manual: "edited by hand" }[proposed.polyline_source] || "";
    clear(lineStatus, h("p.notice.ok", `New map line ready (${km}${from ? `, ${from}` : ""}), shown dashed in teal. It is saved when you add these changes to the draft.`),
      proposed.evidence ? gpsEvidence(proposed.evidence) : null,
      h("button.btn.quiet.small", { type: "button", on: { click: () => setLine(null, "discarded the new map line") } }, "Discard the new map line"));
  };

  // ---- the stops the line passes by (docs section 27): what GIMS would flag
  const lineCheck = h("div", { "data-line-check": "" });
  const checkStops = () => {
    const pts = shownPoints();
    const off = stopsOffLine(pts, rows);
    map.showOffLine(off);
    if (pts.length < 2) { clear(lineCheck); return; }
    if (!off.length) {
      const boarded = rows.filter((r) => !SERVED_EXCLUDE.has(r.stop_type) && r.lat != null).length;
      clear(lineCheck, h("p.hint", { "data-off-line": "0" }, `All ${plural(boarded, "stop")} of this route are within ${OFF_LINE_M} m of this line.`));
      return;
    }
    const show = (s) => {
      const at = nearestOnLine(pts, s.lat, s.lon);
      map.fitPoints([s, at], { maxZoom: 18, pad: 0.6 });
    };
    clear(lineCheck, h("div.notice.warning", { "data-off-line": String(off.length) },
      h("p", `${plural(off.length, "stop")} ${off.length === 1 ? "is" : "are"} more than ${OFF_LINE_M} m from this line (ringed in red on the map): passengers are told the bus may not stop there. If the buses do stop there, bend the line to pass them.`),
      h("ul.off-line", off.map((s) => h("li",
        h("button.btn.quiet.small", { type: "button", "data-off-stop": s.stop_id, on: { click: () => show(s) } }, `${s.index + 1}. ${s.name}`),
        h("span.meta", ` ${fmtMetres(s.distM)} from the line`),
        // the one-click fix, while the line is edited (section 31)
        editing ? h("button.btn.quiet.small", { type: "button", "data-tool": "via-stop", "data-via-stop": s.stop_id, on: { click: () => throughStop(s) } }, "Route through it") : null)))));
  };

  // ---- editing the line by hand (docs section 28)
  const manualLine = (pts) => ({ encoded_polyline: encodePolyline(pts), polyline_source: "manual", evidence: null });
  const edited = (pts, label) => {
    const clean = tidy(pts);
    if (clean.length < 2) { showProposal(); return; }
    unsaved.touch();
    setLine(manualLine(clean), label);
  };
  const editBox = h("div", { "data-line-edit": "" });
  const viewHint = h("p.hint", { "aria-live": "polite" });
  const stretchBox = h("div", { "data-stretch": "" });
  const onView = ({ inView, shown, picking }) => {
    viewHint.textContent = picking ? "" : inView > shown
      ? `Zoom in to move points. ${fmtCount(inView)} of the line's points are on the map; they show once there are ${map.LINE_HANDLES_MAX} or fewer.`
      : inView ? "" : "None of the line's points are on the map. Zoom out or move the map to reach the line.";
  };
  let routing = false;
  const followRoads = async () => {
    const st = editing && editing.stretch();
    if (!st || routing) return;
    routing = true;
    stretchBox.querySelectorAll("button").forEach((b) => { b.disabled = true; });
    const status = stretchBox.querySelector("[data-stretch-status]");
    if (status) clear(status, h("p.hint", "Asking the road router for the way through your points…"));
    try {
      const points = [[st.from.lat, st.from.lon], ...st.vias, [st.to.lat, st.to.lon]].map(([lat, lon]) => ({ lat, lon }));
      const res = await post(`feeds/${enc(state.feedId)}/polyline:road`, { points });
      // the line changed meanwhile (an undo, the stretch cancelled): A and B
      // were places on the line as it was
      if (!editing || JSON.stringify(editing.stretch()) !== JSON.stringify(st)) {
        if (status && status.isConnected) clear(status, h("p.hint", "The stretch changed while the road router answered. Choose again."));
        return;
      }
      edited(spliceStretch(editing.points(), st.from, st.to, decodePolyline(res.encoded_polyline)), "redrew a stretch along the roads");
    } catch (e) {
      if (status && status.isConnected) {
        clear(status, h("p.notice.error", e.message),
          h("p.hint", "Move or add a point so the way is on roads the router knows, or choose Straight lines."));
        stretchBox.scrollIntoView({ block: "nearest" });
      }
    } finally {
      routing = false;
      stretchBox.querySelectorAll("button").forEach((b) => { b.disabled = false; });
    }
  };
  const straightLines = () => {
    const st = editing && editing.stretch();
    if (!st) return;
    edited(spliceStretch(editing.points(), st.from, st.to, st.vias), "redrew a stretch with straight lines");
  };
  const cancelStretch = () => { if (editing) editing.endStretch(); drawStretch(null); };
  const drawStretch = (s) => {
    if (!s) { clear(stretchBox); return; }
    const cancelBtn = h("button.btn.quiet.small", { type: "button", on: { click: cancelStretch } }, "Cancel the stretch");
    if (s.stage !== "vias") {
      clear(stretchBox, h("div.notice", h("p", s.stage === "start"
        ? "Click the line on the map where the stretch to redraw starts."
        : "Now click the line where the stretch ends. It is marked A and B, and shown in red."), cancelBtn));
      return;
    }
    clear(stretchBox, h("div.notice",
      h("p", `The stretch from A to B, in red, is replaced. ${s.vias ? `${plural(s.vias, "point")} placed. ` : ""}Click the map where the line should go instead, in order, for example along the service road. Then:`),
      h("div.btn-row",
        h("button.btn", { type: "button", on: { click: followRoads } }, "Follow the roads"),
        h("button.btn.secondary", { type: "button", on: { click: straightLines } }, s.vias ? "Straight lines through my points" : "A straight line from A to B"),
        cancelBtn),
      h("div", { "data-stretch-status": "" })));
    // the choice is in the panel, likely scrolled away while working on the map
    stretchBox.scrollIntoView({ block: "nearest" });
  };
  // ---- the toolkit (docs section 31)
  const toolStatus = h("div", { "data-tool-status": "", "aria-live": "polite" });
  const say = (...nodes) => { clear(toolStatus, ...nodes); toolStatus.scrollIntoView({ block: "nearest" }); };
  const linePts = () => (editing ? editing.points() : shownPoints());
  const sameLine = (a, b) => encodePolyline(a) === encodePolyline(b);
  // one tool that waits on the server at a time
  let toolBusy = false;
  const busyTool = async (fn) => {
    if (toolBusy) return;
    toolBusy = true;
    editBox.querySelectorAll("button[data-tool]").forEach((b) => { b.disabled = true; });
    lineCheck.querySelectorAll("button[data-tool]").forEach((b) => { b.disabled = true; });
    try { await fn(); } catch (e) { say(h("p.notice.error", e.message)); } finally {
      toolBusy = false;
      editBox.querySelectorAll("button[data-tool]").forEach((b) => { b.disabled = false; });
      lineCheck.querySelectorAll("button[data-tool]").forEach((b) => { b.disabled = false; });
    }
  };
  const roadThrough = async (points) => decodePolyline((await post(`feeds/${enc(state.feedId)}/polyline:road`,
    { points: points.map(([lat, lon]) => ({ lat, lon })) })).encoded_polyline);
  const firstStop = () => rows.find((r) => !SERVED_EXCLUDE.has(r.stop_type) && r.lat != null);

  // Draw on: from the end, back from the start, or a new line from the first
  // stop. Each click adds a stretch, by road or straight; one undo each.
  let drawing = null;            // {which: "end" | "start" | "fresh", from}
  let drawBy = "roads";
  const drawQueue = [];
  let drawRouting = false;
  const drawBox = h("div", { "data-draw": "" });
  const stopDrawing = () => {
    if (!drawing) return;
    drawing = null;
    drawQueue.length = 0;
    if (editing) editing.endDraw();
    clear(drawBox);
  };
  const startDrawing = (which) => {
    if (!editing) return;
    stopDrawing();
    const pts = linePts();
    let from;
    if (which === "fresh") {
      const f = firstStop();
      if (!f) { say(h("p.notice.error", "This route has no stop with a position to start from.")); return; }
      from = [f.lat, f.lon];
    } else {
      from = which === "start" ? pts[0] : pts[pts.length - 1];
    }
    drawing = { which, from };
    const message = which === "start"
      ? "Click the map back along the route from the line's start. Each click adds a stretch."
      : which === "fresh" ? "Click the map along the route from the first stop. The first click replaces the line." : "Click the map along the route from the line's end. Each click adds a stretch.";
    editing.startDraw({ from, message, onClick: drawClick, onCancel: () => { drawing = null; drawQueue.length = 0; clear(drawBox); } });
    clear(drawBox, h("div.notice", { "data-drawing": which },
      h("p", `${message} ${drawBy === "roads" ? "Each stretch follows the roads." : "Each stretch is a straight line."} The dashed line shows where the next one starts.`),
      h("div.btn-row", h("button.btn.secondary.small", { type: "button", on: { click: stopDrawing } }, "Stop drawing"))));
    drawBox.scrollIntoView({ block: "nearest" });
  };
  async function drawClick(lat, lon) {
    if (!drawing) return;
    drawQueue.push([lat, lon]);
    if (drawRouting) return;
    drawRouting = true;
    try {
      while (drawQueue.length && drawing && editing) {
        const to = drawQueue.shift();
        const { which, from } = drawing;
        const ends = which === "start" ? [to, from] : [from, to];
        let stretch;
        if (drawBy === "roads") {
          say(h("p.hint", "Asking the road router for the way…"));
          try {
            stretch = await roadThrough(ends);
          } catch (e) {
            drawQueue.length = 0;
            say(h("p.notice.error", e.message), h("p.hint", "Click nearer a road, or draw this stretch with straight lines."));
            break;
          }
          clear(toolStatus);
        } else {
          stretch = ends;
        }
        if (!drawing || !editing) break;
        const pts = linePts();
        let next, label;
        if (which === "fresh") {
          next = stretch;
          label = "started the line again from the first stop";
          drawing.which = "end";
        } else if (which === "start") {
          next = [...stretch, ...pts];
          label = "drew the line on back from its start";
        } else {
          next = [...pts, ...stretch];
          label = "drew the line on from its end";
        }
        edited(next, label);
      }
    } finally {
      drawRouting = false;
    }
  }
  const drawByRadio = (value, label) => h("label.check", { for: `draw-by-${value}` },
    h("input", { type: "radio", name: "draw-by", id: `draw-by-${value}`, value, checked: drawBy === value, on: { change: () => { drawBy = value; } } }), ` ${label}`);

  // through a stop the line passes by: the stretch 150 m either side of where
  // it passes nearest, by road through the stop
  const throughStop = (s) => busyTool(async () => {
    const pts = linePts();
    const st = viaStopStretch(pts, s.lat, s.lon, 150);
    if (!st) return;
    say(h("p.hint", `Asking the road router for a way through ${s.name}…`));
    let routed;
    try {
      routed = await roadThrough([[st.from.lat, st.from.lon], [s.lat, s.lon], [st.to.lat, st.to.lon]]);
    } catch (e) {
      say(h("p.notice.error", e.message), h("p.hint", "Redraw that stretch by hand instead, with straight lines if need be."));
      return;
    }
    if (!editing || !sameLine(pts, linePts())) { say(h("p.hint", "The line changed while the road router answered. Try again.")); return; }
    edited(spliceStretch(pts, st.from, st.to, routed), `took the line through ${s.name}`);
    say(h("p.notice.ok", `The line now goes through ${s.name}.`));
  });

  const snapToRoads = () => busyTool(async () => {
    const pts = linePts();
    say(h("p.hint", "Fitting the line to the roads…"));
    let res;
    try {
      res = await post(`feeds/${enc(state.feedId)}/polyline:snap`, { encoded_polyline: encodePolyline(pts) });
    } catch (e) {
      say(h("p.notice.error", e.message));
      return;
    }
    if (!editing || !sameLine(pts, linePts())) { say(h("p.hint", "The line changed while the road router answered. Try again.")); return; }
    if (res.quality === "none") {
      say(h("p.notice.error", `The road router could not fit the line to the roads${res.error ? `: ${res.error}` : ""}. It is as it was.`));
      return;
    }
    edited(decodePolyline(res.encoded_polyline), "snapped the line to the roads");
    const kept = res.kept_as_drawn ? ` ${plural(res.kept_as_drawn, "stretch", "stretches")} the router would have moved onto another road ${res.kept_as_drawn === 1 ? "is" : "are"} kept as drawn.` : "";
    say(h("p.notice.ok", { "data-snapped": String(res.matched_share) }, `Snapped ${Math.round((res.matched_share || 0) * 100)}% of the line to the roads.${kept} Undo puts it back.`));
  });

  const simplifyBy = h("input", { type: "number", id: "simplify-m", min: "1", max: "50", step: "1", value: "5", "aria-label": "Within how many metres" });
  const simplifyLine = () => {
    const pts = linePts();
    const m = Math.max(1, Math.min(50, Number(simplifyBy.value) || 5));
    const out = simplify(pts, m);
    if (out.length === pts.length) { say(h("p.hint", `Nothing to take away within ${m} m.`)); return; }
    edited(out, `simplified the line within ${m} m`);
    say(h("p.notice.ok", `${fmtCount(pts.length)} points down to ${fmtCount(out.length)}, the line everywhere within ${m} m of where it was.`));
  };

  const trimLine = () => {
    const pts = linePts();
    const out = trimToStops(pts, rows);
    if (sameLine(out, pts)) { say(h("p.hint", "The line does not run past the first or the last stop.")); return; }
    edited(out, "trimmed the line to its first and last stops");
    say(h("p.notice.ok", `Cut ${fmtMetres(lineLength(pts) - lineLength(out))} that ran past the first and last stops.`));
  };

  const reverseLine = () => {
    edited([...linePts()].reverse(), "reversed the line");
    say(h("p.notice.ok", "The line now runs the other way."));
  };

  // another route's line: its opposite direction, reversed, is often most of this one
  const copyBox = h("div", { "data-copy": "" });
  const openCopy = () => {
    if (copyBox.childNodes.length) { clear(copyBox); return; }
    const input = h("input", { type: "search", id: "copy-route-search", placeholder: "Route number or name", autocomplete: "off", "aria-label": "Route to copy the line of" });
    const reverse = h("input", { type: "checkbox", id: "copy-reverse", checked: true });
    const found = h("ul.list.routes-map-results", { hidden: true });
    let seq = 0;
    const choose = (r) => busyTool(async () => {
      const other = await get(`feeds/${enc(state.feedId)}/routes/${enc(r.route_id)}`);
      const pts = pointsOf(other.encoded_polyline);
      if (pts.length < 2) { say(h("p.notice.error", `Route ${other.short_name || r.route_id} has no map line to copy.`)); return; }
      edited(reverse.checked ? [...pts].reverse() : pts, `copied route ${other.short_name || r.route_id}'s line${reverse.checked ? ", reversed" : ""}`);
      clear(copyBox);
      say(h("p.notice.ok", `Copied route ${other.short_name || r.route_id}'s line (${r.route_id})${reverse.checked ? ", reversed" : ""}: ${fmtMetres(lineLength(pts))}. Undo puts this route's back.`));
    });
    input.addEventListener("input", debounce(async () => {
      const q = input.value.trim();
      if (!q) { found.hidden = true; return; }
      const mine = ++seq;
      const page = await get(`feeds/${enc(state.feedId)}/routes?q=${enc(q)}&limit=10`).catch(() => ({ items: [] }));
      if (mine !== seq) return;
      const items = (page.items || []).filter((r) => r.route_id !== route.route_id);
      clear(found, items.length ? items.map((r) => h("li.list-item.routes-map-result", { "data-route": r.route_id },
        h("span.key", r.short_name || r.route_id),
        h("button.btn.quiet.small", { type: "button", disabled: !r.has_polyline, on: { click: () => choose(r) } }, r.long_name || `Route ${r.route_id}`),
        h("span.hint", r.has_polyline ? "" : "no map line"),
        h("span.sub", `Route id ${r.route_id}`))) : h("li.empty", `No other route matches "${q}".`));
      found.hidden = false;
    }, 200));
    clear(copyBox, h("div.notice",
      h("label.field", { for: "copy-route-search" }, h("span", "Copy the map line of route"), input),
      h("label.check", { for: "copy-reverse" }, reverse, " Reversed: it runs the other way (the opposite direction's line)"),
      found));
    input.focus();
  };

  const fileInput = h("input", { type: "file", id: "line-file", accept: ".geojson,.json,.gpx,.kml,.txt,application/geo+json,application/gpx+xml,application/vnd.google-earth.kml+xml,text/plain", hidden: true });
  fileInput.addEventListener("change", async () => {
    const file = fileInput.files && fileInput.files[0];
    fileInput.value = "";
    if (!file) return;
    try {
      if (file.size > 20 * 1024 * 1024) throw new Error("The file is over 20 MB.");
      const { points, format } = parseLineFile(await file.text(), file.name);
      edited(points, `imported a line from ${file.name}`);
      say(h("p.notice.ok", `Imported the ${format} line from ${file.name}: ${fmtMetres(lineLength(points))}, ${plural(points.length, "point")}.`));
    } catch (e) {
      say(h("p.notice.error", `${file.name}: ${e.message}`), h("p.hint", "A line is read from GeoJSON (a LineString), GPX (a track or a route), KML (a LineString), an encoded polyline or lat,lon lines."));
    }
  });
  const exportAs = (kind) => {
    const pts = linePts();
    const name = `Route ${route.short_name || route.route_id}`;
    const [ext, type, text] = {
      geojson: ["geojson", "application/geo+json", () => toGeoJSON(pts, { route_id: route.route_id, short_name: route.short_name || null })],
      gpx: ["gpx", "application/gpx+xml", () => toGPX(pts, name)],
      kml: ["kml", "application/vnd.google-earth.kml+xml", () => toKML(pts, name)],
    }[kind];
    const url = URL.createObjectURL(new Blob([text()], { type }));
    const a = h("a", { href: url, download: `route-${route.route_id}-line.${ext}`, style: "display:none" });
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 10000);
  };

  const tool = (id, label, onClick, title = null) => h("button.btn.secondary.small", { type: "button", "data-tool": id, title, on: { click: onClick } }, label);
  const toolkit = () => h("div.toolkit", { "data-toolkit": "" },
    h("div.tool-group", h("h3", "Draw"),
      h("div.btn-row",
        tool("draw-end", "Draw on from the end", () => startDrawing("end")),
        tool("draw-start", "Draw back from the start", () => startDrawing("start")),
        tool("draw-fresh", "Start again from the first stop", () => startDrawing("fresh"))),
      h("div.btn-row", { role: "radiogroup", "aria-label": "Each stretch drawn" }, drawByRadio("roads", "Follow the roads"), drawByRadio("straight", "Straight lines")),
      drawBox,
      h("div.btn-row", tool("stretch", "Redraw a stretch", () => { stopDrawing(); if (editing) editing.startStretch(); }))),
    h("div.tool-group", h("h3", "Tidy"),
      h("div.btn-row",
        tool("snap", "Snap to the roads", snapToRoads, "Fit a line traced by hand to the roads it follows"),
        tool("trim", "Trim to the first and last stop", trimLine),
        tool("reverse", "Reverse", reverseLine)),
      h("div.btn-row",
        tool("simplify", "Simplify", simplifyLine, "Take away points the line does not need"),
        h("label.inline-field", { for: "simplify-m" }, "within ", simplifyBy, " m"))),
    h("div.tool-group", h("h3", "From elsewhere"),
      h("div.btn-row",
        tool("copy", "Copy another route's line", openCopy),
        tool("import", "Import a file", () => fileInput.click()),
        fileInput),
      copyBox,
      h("div.btn-row", h("span.hint", "Export:"),
        tool("export-geojson", "GeoJSON", () => exportAs("geojson")),
        tool("export-gpx", "GPX", () => exportAs("gpx")),
        tool("export-kml", "KML", () => exportAs("kml")))));

  const startEditing = () => {
    if (editing || asking) return;
    const start = shownPoints().length >= 2 ? shownPoints() : throughStops(rows);
    if (start.length < 2) {
      clear(editBox, h("p.notice.error", "There is no line to edit, and fewer than two of this route's stops have a position to draw one through."));
      return;
    }
    suggestButtons.forEach((b) => { b.disabled = true; });
    editButton.hidden = true;
    editing = map.editLine(start, { onChange: edited, onView, onStretch: drawStretch });
    clear(editBox,
      h("p.hint", "Drag a point of the teal line to move it, or a faint point between two to bend the line there. Double-click a point to remove it. Or use a tool below; every change is one undo."),
      viewHint,
      toolkit(),
      stretchBox,
      toolStatus,
      h("div.btn-row", h("button.btn", { type: "button", on: { click: stopEditing } }, "Done editing")),
      h("p.hint", "A line edited here is kept as drawn: the weekly map line from GPS no longer replaces it. To hand the route back to it, suggest a line from GPS instead."));
    // no line yet: the one through the stops is the first edit
    if (!proposed && savedPoints().length < 2) edited(start, "drew a map line through the stops");
    else showProposal();
    editBox.scrollIntoView({ block: "nearest" });
  };
  const stopEditing = () => {
    if (!editing) return;
    stopDrawing();
    editing = null;
    map.endModes();
    clear(editBox);
    editButton.hidden = false;
    suggestButtons.forEach((b) => { b.disabled = false; });
    showProposal();
  };

  // one suggestion at a time: a second click while the first is out would
  // only queue behind it on the server. `fetchLine(status)` gets the line, or
  // null when the person stopped waiting.
  let asking = false;
  const ask = async (waiting, label, fail, fetchLine) => {
    if (asking) return;
    asking = true;
    [...suggestButtons, editButton].forEach((b) => { b.disabled = true; });
    const status = h("p.hint", { "aria-live": "polite" }, waiting);
    clear(lineStatus, status);
    try {
      const res = await fetchLine(status);
      if (!res) return;
      unsaved.touch();
      setLine({ encoded_polyline: res.encoded_polyline, polyline_source: res.polyline_source, evidence: res.evidence || null }, label);
    } catch (e) {
      clear(lineStatus, ...fail(e));
    } finally {
      asking = false;
      suggestButtons.forEach((b) => { b.disabled = !!editing; });
      editButton.disabled = false;
    }
  };
  const linePath = (path) => `feeds/${enc(state.feedId)}/routes/${enc(route.route_id)}/${path}?change_set=${enc(state.draft.change_set_id)}`;
  const suggest = () => ask("Asking the road router for a line through the stops…", "suggested a map line through the stops", osrmFailure,
    () => post(linePath("polyline:osrm")));
  // A line from GPS is read in the background (docs section 17.10): the
  // request answers at once with a job, polled here for as long as reading
  // the buses' GPS takes - minutes, when the GPS store is slow.
  const gpsJob = async (status) => {
    const { job_id } = await post(`${linePath("polyline:gps")}&background=true`);
    const said = status.textContent;
    const started = Date.now();
    let stopped = false;
    const stop = h("button.btn.quiet.small", { type: "button", on: { click: () => { stopped = true; } } }, "Stop waiting");
    lineStatus.append(stop);
    for (;;) {
      await new Promise((resolve) => setTimeout(resolve, 2000));
      // the editor was closed, or the person stopped waiting
      if (!lineStatus.isConnected) return null;
      if (stopped) {
        clear(lineStatus, h("p.hint", "Stopped waiting. The GPS is still being read: ask again in a while and the line comes from what it read."));
        return null;
      }
      const job = await get(`feeds/${enc(state.feedId)}/gps-jobs/${enc(job_id)}`);
      if (job.status === "done") return job.report;
      if (job.status !== "running") {
        const e = job.error || {};
        throw new ApiError(e.status || 500, e.code || "gps_failed", e.message || "Reading the GPS failed.", e.details);
      }
      const s = Math.round((Date.now() - started) / 1000);
      status.textContent = `${said} ${s < 60 ? `${s} s` : `${Math.floor(s / 60)} min ${s % 60} s`}`;
    }
  };
  // how far back the feed's GPS looks (docs section 17), as /auth/me says
  const gpsDays = ((state.feeds.find((f) => f.gtfs_id === state.feedId) || {}).gps || {}).days || 7;
  const suggestGps = () => ask(`Reading where the buses on route id ${route.route_id} drove over the last ${gpsDays} days. This can take a few minutes; you can go on editing meanwhile.`,
    "suggested a map line from GPS", gpsFailure, gpsJob);
  const suggestButtons = [
    h("button.btn.secondary", { type: "button", on: { click: suggest } }, "Route through stops"),
    h("button.btn.secondary", { type: "button", on: { click: suggestGps } }, `Suggest from GPS (last ${gpsDays} days)`),
  ];
  const editButton = h("button.btn.secondary#edit-line", { type: "button", on: { click: startEditing } }, "Edit the line on the map");

  const cancel = () => { unsaved.done(); map.clearRoute("proposal"); showRoute(route.route_id, { preview: created }); };
  const save = async (ev) => {
    ev.preventDefault();
    const color = f.color.value.trim().toUpperCase();
    if (color && !/^#[0-9A-F]{6}$/.test(color)) {
      clear(problems, h("p.notice.error", "Colour must be # followed by six hex digits, for example #0B6660."));
      f.color.setAttribute("aria-invalid", "true");
      return;
    }
    const extra = more.read();
    if (extra.errors) { clear(problems, h("div.notice.error", h("ul", extra.errors.map((e) => h("li", e))))); return; }
    try {
      let res = null;
      if (createChange) {
        // a route new in this draft: its name and colour are part of the create
        const short = f.short_name.value.trim();
        if (!short) { clear(problems, h("p.notice.error", "A route needs a route number.")); return; }
        const after = { ...createChange.after, short_name: short };
        const long = f.long_name.value.trim();
        if (long) after.long_name = long; else delete after.long_name;
        if (color) after.color = color; else delete after.color;
        for (const [k, v] of Object.entries(extra.after)) {
          if (v === null) delete after[k]; else after[k] = v;
        }
        res = await updateChange(createChange, after);
        if (proposed) res = await addChange({ entity: "route", op: "update", entity_key: route.route_id, after: lineChange(proposed) });
      } else {
        const after = {};
        for (const k of ["short_name", "long_name"]) {
          const v = f[k].value.trim();
          if (v !== (route[k] || "")) after[k] = v;
        }
        if ((color || null) !== (route.color ? route.color.toUpperCase() : null)) after.color = color || null;
        // sent back too when the draft had changed it, so ticking it again undoes that
        if (f.active.checked !== (route.active !== false) || (prior && "active" in prior.after)) after.active = f.active.checked;
        const tag = f.route_tag.value.trim();
        if ((tag || null) !== (route.route_tag || null) || (prior && "route_tag" in prior.after)) after.route_tag = tag || null;
        if (proposed) Object.assign(after, lineChange(proposed));
        Object.assign(after, extra.after);
        if (!Object.keys(after).length) { clear(problems, h("p.notice", "Nothing has changed yet.")); return; }
        res = await addChange({ entity: "route", op: "update", entity_key: route.route_id, after, base_row_version: route.row_version });
      }
      if (!res) return;
      unsaved.done();
      history.clear();
      if (res.problems.some((p) => p.level === "error")) { clear(problems, problemList(res.problems)); return; }
      map.clearRoute("proposal");
      showRoute(route.route_id, { preview: true });
    } catch (e) {
      clear(problems, h("p.notice.error", e.message));
    }
  };

  clear(panel(), h("form", { novalidate: true, on: { submit: save, input: () => unsaved.touch() } },
    h("section.section",
      h("button.btn.quiet.small", { type: "button", style: "justify-self:start", on: { click: cancel } }, "Back to the route"),
      h("h1", `Edit route ${route.short_name || route.route_id}`),
      created ? h("p.notice.draft", "This route is new in your draft; its number, name and colour are updated there.") : null,
      h("label.field", { for: "route-short" }, h("span", "Route number"), f.short_name),
      h("label.field", { for: "route-long" }, h("span", "Route name"), f.long_name),
      h("label.field", { for: "route-color" }, h("span", "Colour on maps (optional)"), h("div.btn-row", swatch, h("div", { style: "flex:1" }, f.color))),
      created ? null : [
        h("label.check", { for: "route-active" }, f.active, "Active: listed for passengers"),
        h("p.hint", { id: "route-active-hint" }, fromBuild && start.active !== false
          ? "This feed's routes are served from the nightly build, which has no inactive routes. To make a route inactive, first switch the feed to these tables in Feed settings."
          : "Untick to make the route inactive. GIMS then leaves it out of every list: the route list, route search, the routes at a stop or between two stops, and the published GTFS zip. Asked for by its id, it still answers, with its stops and trips. Nothing else about it changes."),
        h("label.field", { for: "route-tag" }, h("span", "Fare tag (optional)"), f.route_tag),
        h("p.hint", { id: "route-tag-hint" }, "Free text, not a fixed list: it only has to match, letter for letter once trimmed, a tag already in the city's fare grid (frfs_gtfs_stage_fare). A route with no tag is priced at the city's catch-all fare. Leave blank to clear it."),
      ],
      history.buttons(),
      more.el,
    ),
    h("section.section",
      h("h2", "Map line"),
      h("p.hint", `The map line is the road path drawn between the stops. The road router can suggest one through this route's stops, or the buses can: the path this route's buses drove in the last ${gpsDays} days, snapped to the roads. Or edit it on the map by hand.`),
      lineStatus,
      lineCheck,
      h("div.btn-row", ...suggestButtons, editButton),
      editBox,
      problems),
    h("div.sticky-actions", h("div.btn-row",
      h("button.btn", { type: "submit" }, prior || createChange ? "Update in draft" : "Add to draft"),
      h("button.btn.secondary", { type: "button", on: { click: cancel } }, "Cancel"))),
  ));
  showProposal();
}

// ------------------------------------------------------------------ stations
// Create (station null, from some stops or from none) or edit a station: its
// name, id, point, member stops and each member's platform label.
export async function editStation(station, initialStops = []) {
  if (!(await requireDraft())) return;
  const creating = !station;
  const members = new Map();       // stop_id -> {stop_id, name, lat, lon, platform_code}
  if (station) station.children.forEach((c) => members.set(c.stop_id, { ...c }));
  initialStops.forEach((s) => members.set(s.stop_id, { ...s }));
  const prior = station ? existingChange("station", station.stop_id) : null;
  if (prior && prior.after && Array.isArray(prior.after.members)) {
    prior.after.members.forEach((m) => { if (members.has(m.stop_id)) members.get(m.stop_id).platform_code = m.platform_code; });
  }
  const firstId = () => [...members.keys()][0];
  let lat = station ? station.lat : null, lon = station ? station.lon : null;
  if (prior && prior.after && prior.after.lat != null) { lat = prior.after.lat; lon = prior.after.lon; }
  let idTyped = false, placedByHand = !creating;
  const unsaved = guard(creating ? "The new station is not in the draft yet." : `Your changes to station ${station.name} are not in the draft yet.`);
  const idInput = h("input", { type: "text", id: "station-id", value: creating ? (firstId() ? `stn_${firstId()}` : "") : station.stop_id, disabled: !creating, placeholder: "Filled in from the first stop" });
  idInput.addEventListener("input", () => { idTyped = true; });
  const first = [...members.values()][0];
  const nameInput = h("input", { type: "text", id: "station-name", value: (prior && prior.after && prior.after.name) || (station ? station.name : first ? first.name : "") });
  const startDescription = prior && prior.after && "description" in prior.after ? prior.after.description : station ? station.description : "";
  const description = descriptionField("station-description", startDescription, "station");
  const latIn = h("input", { type: "number", step: "any", id: "station-lat", value: lat != null ? String(lat) : "" });
  const lonIn = h("input", { type: "number", step: "any", id: "station-lon", value: lon != null ? String(lon) : "" });
  const memberList = h("ul.list.member-list");
  const suggestions = h("div");
  const finder = h("div");
  const problems = h("div");

  // The stops in the station, their labels and the station point: each change to
  // them is one step to undo, the whole of it before and after. Name and id are
  // fields, a step each once left.
  const history = undoScope("the station");
  const syncFields = history.fields([[nameInput, "the station name"], [idInput, "the station id"], [description.input, "the description"], [latIn, "the latitude"], [lonIn, "the longitude"]]);
  const names = new Map();         // station names for the suggestions, looked up once
  const take = () => ({ members: [...members.values()].map((m) => ({ ...m })), lat: latIn.value, lon: lonIn.value, id: idInput.value, name: nameInput.value, placedByHand });
  let snap = null;
  const remember = (label) => {
    if (!snap) return;
    const before = snap, after = take();
    snap = after;
    syncFields();
    history.push({ label, undo: () => putBack(before), redo: () => putBack(after) });
  };
  function putBack(st) {
    members.clear();
    st.members.forEach((m) => members.set(m.stop_id, { ...m }));
    latIn.value = st.lat;
    lonIn.value = st.lon;
    idInput.value = st.id;
    nameInput.value = st.name;
    placedByHand = st.placedByHand;
    snap = st;
    syncFields();
    selector.set([...members.keys()]);
    if (st.lat !== "" && st.lon !== "") pin(Number(st.lat), Number(st.lon));
    unsaved.touch();
    suggestedFor = null;
    loadSuggestions();
    drawMembers();
  }

  let setPin = null;
  const pin = (la, lo) => {
    if (setPin) setPin(la, lo);
    else setPin = map.stationPin(la, lo, (a, b) => { latIn.value = a.toFixed(7); lonIn.value = b.toFixed(7); placedByHand = true; unsaved.touch(); },
      () => remember("moved the station point"));
  };
  const selector = map.selectStops([...members.keys()], (s, added) => {
    if (added) members.set(s.stop_id, { ...s }); else members.delete(s.stop_id);
    membersChanged(added ? `added ${s.name} to the station` : `took ${s.name} out of the station`);
  });
  if (lat != null) pin(lat, lon);
  [latIn, lonIn].forEach((el) => el.addEventListener("input", debounce(() => {
    const la = Number(latIn.value), lo = Number(lonIn.value);
    if (latIn.value !== "" && lonIn.value !== "" && Number.isFinite(la) && Number.isFinite(lo)) { placedByHand = true; pin(la, lo); }
  }, 300)));

  function centre() {
    const ms = [...members.values()].filter((m) => m.lat != null);
    if (!ms.length) return;
    const la = ms.reduce((a, m) => a + m.lat, 0) / ms.length, lo = ms.reduce((a, m) => a + m.lon, 0) / ms.length;
    latIn.value = la.toFixed(7); lonIn.value = lo.toFixed(7);
    pin(la, lo);
  }

  function membersChanged(label = "changed the station's stops") {
    unsaved.touch();
    if (creating && !idTyped) idInput.value = firstId() ? `stn_${firstId()}` : "";
    if (creating && !nameInput.value.trim() && members.size) nameInput.value = [...members.values()][0].name;
    if (creating && !placedByHand) centre();
    remember(label);
    loadSuggestions();
    drawMembers();
  }

  function drawMembers() {
    clear(memberList, members.size
      ? [...members.values()].map((m) => h("li.member-row",
          h("div.member-row-head",
            h("span", h("strong", m.name), h("span.meta", ` ${m.stop_id}`)),
            h("button.btn.quiet.small", { type: "button", "aria-label": `Take ${m.name} (${m.stop_id}) out of the station`,
              on: { click: () => { members.delete(m.stop_id); selector.set([...members.keys()]); membersChanged(`took ${m.name} out of the station`); } } }, "Take out")),
          h("label.field", { for: `platform-${m.stop_id}` }, h("span", "Platform label (optional)"),
            h("input", { type: "text", id: `platform-${m.stop_id}`, maxlength: "120", value: m.platform_code || "", placeholder: PLATFORM_PLACEHOLDER,
              on: { input: (ev) => { m.platform_code = ev.target.value; unsaved.touch(); }, change: () => remember(`changed the platform label of ${m.name}`) } }))))
      : h("p.empty", "No stops yet. Click the stops of this place on the map (for example both sides of the road)."));
  }

  // adding a stop without the map: search by name or id
  function openFinder() {
    const any = [...members.values()][0];
    const picker = stopPicker({
      title: "Find a stop to add to the station",
      near: any ? { lat: any.lat, lon: any.lon, label: any.name } : null,
      exclude: [...members.keys()],
      excludeReason: "it is already in the station.",
      includeDraft: false,
      mapMessage: "Click the stop to add to the station.",
      onPick: (s) => {
        members.set(s.stop_id, { ...s });
        selector.set([...members.keys()]);
        clear(finder, finderButton());
        membersChanged(`added ${s.name} to the station`);
        document.getElementById(`platform-${s.stop_id}`)?.focus();
      },
      onCancel: () => { clear(finder, finderButton()); finder.querySelector("button")?.focus(); },
    });
    clear(finder, picker.el);
    picker.focus();
  }
  const finderButton = () => h("button.btn.secondary.small", { type: "button", on: { click: openFinder } }, "Find a stop to add");

  let suggestedFor = null;
  function loadSuggestions() {
    const id = firstId();
    if (!id || id === suggestedFor) { if (!id) clear(suggestions); return; }
    suggestedFor = id;
    get(`feeds/${enc(state.feedId)}/stops/${enc(id)}`).then(async (d) => {
      const open = d.nearby.filter((n) => n.location_type === 0 && !members.has(n.stop_id));
      // a platform of another station cannot join this one: say whose it is, once
      const taken = open.filter((n) => n.parent_station && (!station || n.parent_station !== station.stop_id));
      const near = open.filter((n) => !taken.includes(n));
      await stationNames(taken, names);
      if (suggestedFor !== id) return null;
      const note = platformsNote(foldPlatforms(taken, names).stations, open.length);
      if (!near.length) return clear(suggestions, note);
      return clear(suggestions, h("p.hint", "Stops within 60 m you may want in this station:"),
        h("ul.list", near.map((n) => h("li.list-item",
          h("span.key", fmtMetres(n.distance_m)), h("span", n.name),
          h("button.btn.quiet.small", { type: "button", on: { click: (ev) => { members.set(n.stop_id, { ...n }); selector.set([...members.keys()]); membersChanged(`added ${n.name} to the station`); ev.target.closest("li")?.remove(); } } }, "Add"),
          h("span.sub", n.stop_id)))),
        note);
    }).catch(() => {});
  }

  const leave = () => {
    unsaved.done();
    map.endModes();
    if (station) showStop(station.stop_id);
    else if (initialStops[0]) showStop(initialStops[0].stop_id);
    else location.hash = "#/";
  };
  const save = async (ev) => {
    ev.preventDefault();
    const name = nameInput.value.trim();
    const la = Number(latIn.value), lo = Number(lonIn.value);
    const errs = [];
    if (creating && !ID_RE.test(idInput.value.trim())) errs.push(`The station id is not valid. ${ID_RULE}`);
    if (!name) errs.push("Give the station a name.");
    if (members.size < 2) errs.push("A station groups at least two stops. Click its stops on the map.");
    if (latIn.value === "" || !Number.isFinite(la) || !Number.isFinite(lo)) errs.push("Place the station point.");
    if (errs.length) { clear(problems, h("div.notice.error", { role: "alert" }, h("ul", errs.map((e) => h("li", e))))); return; }
    const after = {
      name, lat: round7(la), lon: round7(lo),
      members: [...members.values()].map((m) => ({ stop_id: m.stop_id, platform_code: (m.platform_code || "").trim() || null })),
    };
    if (creating) after.station_id = idInput.value.trim();
    // the description goes only when it is given (a new station) or changed
    const described = description.input.value.trim() || null;
    const wasDescribed = !creating && ((prior && prior.after && "description" in prior.after) || described !== (station.description || null));
    if (creating ? described : wasDescribed) after.description = described;
    try {
      const res = await addChange({
        entity: "station", op: creating ? "create" : "update",
        entity_key: creating ? after.station_id : station.stop_id, after,
        base_row_version: station ? station.row_version : undefined,
      }, { merge: !creating });
      if (!res) return;
      unsaved.done();
      history.clear();
      if (res.problems.some((p) => p.level === "error")) { clear(problems, problemList(res.problems)); return; }
      map.endModes();
      if (station) showStop(station.stop_id);
      else location.hash = `#/stop/${enc(firstId())}`;
    } catch (e) {
      clear(problems, h("p.notice.error", e.message));
    }
  };

  clear(panel(), h("form", { novalidate: true, on: { submit: save, input: () => unsaved.touch() } },
    h("section.section",
      h("button.btn.quiet.small", { type: "button", style: "justify-self:start", on: { click: leave } }, "Back"),
      h("h1", creating ? (members.size ? "Club stops into a station" : "New station") : `Edit station ${station.name}`),
      h("p.hint", "A station groups the stops of one place, such as the two sides of a road or the bays of a bus terminus, so passengers can search for the place once."),
      h("label.field", { for: "station-name" }, h("span", "Station name"), nameInput),
      h("label.field", { for: "station-id" }, h("span", "Station id"), idInput),
      description.el,
    ),
    h("section.section",
      h("h2", "Stops in the station"),
      h("p.hint", "Click stops on the map to add or take them out, or find one by name. A platform label tells passengers which way the buses at that stop go."),
      memberList,
      finder,
      suggestions,
      history.buttons()),
    h("section.section",
      h("h2", "Station point"),
      h("div.field-row",
        h("label.field", { for: "station-lat" }, h("span", "Latitude"), latIn),
        h("label.field", { for: "station-lon" }, h("span", "Longitude"), lonIn)),
      h("div.btn-row", h("button.btn.secondary.small", { type: "button", on: { click: () => { placedByHand = false; centre(); unsaved.touch(); remember("placed the station point in the middle"); } } }, "Place in the middle of its stops")),
      h("p.hint", "Or drag the dark square on the map."),
      problems),
    h("div.sticky-actions", h("div.btn-row",
      h("button.btn", { type: "submit" }, prior ? "Update in draft" : "Add to draft"),
      h("button.btn.secondary", { type: "button", on: { click: leave } }, "Cancel"))),
  ));
  drawMembers();
  clear(finder, finderButton());
  loadSuggestions();
  if (creating && lat == null) centre();
  snap = take();
  syncFields();
  nameInput.focus();
}

export async function dissolveStation(station) {
  if (!(await requireDraft())) return;
  const ok = await confirmDialog("Dissolve this station?",
    `${station.name} groups ${plural(station.children.length, "stop")}. Dissolving it keeps every stop and removes only the grouping, once the draft is committed.`,
    { confirm: "Add to draft", danger: true });
  if (!ok) return;
  try {
    await addChange({ entity: "station", op: "delete", entity_key: station.stop_id, after: null, base_row_version: station.row_version }, { merge: false });
    showStop(station.stop_id);
  } catch (e) {
    toast(e.message, "error");
  }
}
