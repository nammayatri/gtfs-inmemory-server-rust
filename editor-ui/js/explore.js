// Browsing: the search box, the home panel, and the stop and route panels.
import { get, enc, ApiError } from "./api.js";
import { state, can, usesStages } from "./state.js";
import { h, clear, debounce, downloadCsv, fmtCoord, fmtMetres, fmtDate, fmtCount, plural, STOP_TYPE_LABEL, STATUS_LABEL, groupStages, diffRows, toast, stopDetailWords, routeStatusTag, servedTrips, notServed, idKind, decodePolyline, lineDeviation, deviationText } from "./util.js";
import * as map from "./map.js";
import { createdChange } from "./drafts.js";
import { editStop, editRouteRows, editRouteDetails, editStation, deleteStop, dissolveStation, editGeofence, deleteGeofence } from "./editors.js";
import { showDraftStop, showDraftStation } from "./create.js";
import { applyToStop, applyToRoute, pendingNotice, withLive, touchedStops, routesTouched, draftTitle, stationMergeMembers } from "./overlay.js";
import { stationNames, foldedList, platformsNote, stopContext, routeContext } from "./context.js";
import { nameHere, parent as trailParent, startFresh } from "./trail.js";
import { routeListsSection } from "./variants.js";
import { historySection, stopNodes, routeNodes } from "./history.js";
import { routesMapHref, ROUTES_MAP_MAX } from "./routes_map.js";
import { cloneRoute } from "./routes.js";

const panel = () => document.getElementById("panel");

// Routes and stops are each fetched this many at a time; "Load more" at the end
// of a group fetches its next page.
const SEARCH_PAGE = 10;

// ------------------------------------------------------------------ search
export function initSearch() {
  const input = document.getElementById("search-input");
  const box = document.getElementById("search-results");
  let items = [], active = -1, seq = 0;
  let query = "";

  // Per group: its items and next page (the API's cursor is an offset). Active
  // routes first, then the stages they are built from, then stops; inactive
  // routes (docs section 18.17) apart, last, so they never crowd out what
  // passengers see. Every route says which it is.
  const routeItem = (group) => (r) => ({
    group, key: r.short_name || r.route_id, text: r.long_name || "",
    sub: `Route id ${r.route_id}, ${plural(r.stop_count, "stop")}`, href: `#/route/${enc(r.route_id)}`,
    tag: routeStatusTag(r, { both: true }),
  });
  const groups = {
    Routes: { path: "routes", params: "&active=true", more: "Load more routes", item: routeItem("Routes") },
    Stages: {
      path: "stages", more: "Load more stages",
      // two stages of one corridor share a name, so the line says which way it
      // runs and from which stop to which (docs section 19)
      item: (s) => ({
        group: "Stages", key: "Stage", text: s.name,
        sub: [s.stage_id, s.direction ? `direction: ${s.direction}` : null, `${plural(s.stop_count ?? 0, "stop")}`,
          s.first_stop && s.first_stop.name
            ? `${s.first_stop.name}${s.last_stop && s.last_stop.name && s.last_stop.stop_id !== s.first_stop.stop_id ? ` to ${s.last_stop.name}` : ""}`
            : null,
          s.route_count ? `used by ${plural(s.route_count, "route")}` : "used by no route",
        ].filter(Boolean).join(" · "),
        href: `#/stage/${enc(s.stage_key || s.stage_id)}`,
      }),
    },
    Stops: {
      path: "stops", more: "Load more stops",
      item: (s) => ({ group: "Stops", key: s.location_type === 1 ? "Station" : "Stop", text: s.name, sub: `${s.stop_id}, ${s.route_count} route${s.route_count === 1 ? "" : "s"}`, href: `#/stop/${enc(s.stop_id)}` }),
    },
    "Inactive routes": {
      path: "routes", params: "&active=false", more: "Load more inactive routes", item: routeItem("Inactive routes"),
      note: "not listed for passengers; open one by its id",
    },
  };
  const reset = () => { for (const g of Object.values(groups)) Object.assign(g, { items: [], cursor: null, loading: false }); };
  reset();
  const pageUrl = (g, q, cursor) =>
    `feeds/${enc(state.feedId)}/${g.path}?q=${enc(q)}${g.params || ""}&limit=${SEARCH_PAGE}${cursor ? `&cursor=${enc(cursor)}` : ""}`;

  const render = () => {
    items = Object.values(groups).flatMap((g) => g.items);
    let i = 0;
    clear(box, Object.entries(groups).map(([name, g]) => {
      if (!g.items.length) return null;
      const rows = g.items.map((it) => {
        const n = i++;
        return h("div.search-item", {
          role: "option", id: `search-opt-${n}`, "aria-selected": String(n === active),
          on: { mousedown: (ev) => { ev.preventDefault(); choose(it); } },
        }, h("span.key", it.key), h("span", it.text), it.tag || h("span"), h("span.sub", it.sub));
      });
      // mousedown, not click, so the search box keeps focus and the list stays open
      const more = g.cursor
        ? h("button.btn.secondary.small.search-more", {
            type: "button", disabled: g.loading,
            on: { mousedown: (ev) => { ev.preventDefault(); loadMore(g); } },
          }, g.loading ? "Loading…" : g.more)
        : null;
      return [h("div.search-group", { "data-group": name }, name, g.note ? h("span.search-group-note", ` · ${g.note}`) : null), rows, more];
    }));
  };

  const loadMore = async (g) => {
    if (!g.cursor || g.loading) return;
    const mine = seq;
    const scroll = box.scrollTop;
    g.loading = true;
    render();
    try {
      const page = await get(pageUrl(g, query, g.cursor));
      if (mine !== seq) return;
      g.items = [...g.items, ...page.items.map(g.item)];
      g.cursor = page.next_cursor || null;
    } catch (e) {
      if (mine === seq) toast(e.message, "error");
    } finally {
      if (mine === seq) { g.loading = false; render(); box.scrollTop = scroll; }
    }
  };

  const close = () => { box.hidden = true; input.setAttribute("aria-expanded", "false"); active = -1; };
  // a search result starts a new trail, as the top bar does
  const choose = (it) => { close(); input.blur(); startFresh(); location.hash = it.href; };
  const highlight = () => {
    box.querySelectorAll(".search-item").forEach((el, i) => el.setAttribute("aria-selected", String(i === active)));
    const el = box.querySelectorAll(".search-item")[active];
    if (el) el.scrollIntoView({ block: "nearest" });
  };

  const run = debounce(async () => {
    const q = input.value.trim();
    if (q.length < 2 || !state.feedId) return close();
    const mine = ++seq;
    try {
      // one page of every group at once, in the order they are listed. A feed
      // that does not use stages has none to find, so that group is not asked.
      const names = Object.keys(groups).filter((n) => n !== "Stages" || usesStages());
      const pages = await Promise.all(names.map((n) => get(pageUrl(groups[n], q))));
      if (mine !== seq) return;
      query = q;
      reset();
      names.forEach((n, i) => {
        groups[n].items = (pages[i].items || []).map(groups[n].item);
        groups[n].cursor = pages[i].next_cursor || null;
      });
      active = names.some((n) => groups[n].items.length) ? 0 : -1;
      if (active === 0) render();
      else { items = []; clear(box, h("p.search-empty", `Nothing matches "${q}". Try a route number like 45B, a stop name${usesStages() ? ", a stop id, or a stage name" : " or a stop id"}.`)); }
      box.scrollTop = 0;
      box.hidden = false;
      input.setAttribute("aria-expanded", "true");
    } catch (e) {
      if (mine === seq) toast(e.message, "error");
    }
  }, 220);

  input.addEventListener("input", run);
  window.addEventListener("hashchange", close);
  input.addEventListener("focus", () => { if (input.value.trim().length >= 2) run(); });
  input.addEventListener("blur", () => setTimeout(close, 120));
  input.addEventListener("keydown", (ev) => {
    if (box.hidden) return;
    if (ev.key === "ArrowDown") { ev.preventDefault(); active = Math.min(items.length - 1, active + 1); highlight(); }
    else if (ev.key === "ArrowUp") { ev.preventDefault(); active = Math.max(0, active - 1); highlight(); }
    else if (ev.key === "Enter" && items[active]) { ev.preventDefault(); choose(items[active]); }
    else if (ev.key === "Escape") close();
  });
  document.addEventListener("keydown", (ev) => {
    if (ev.key === "/" && document.activeElement === document.body) { ev.preventDefault(); input.focus(); }
  });
}

// ------------------------------------------------------------------ home
export async function showHome() {
  map.endModes();
  map.clearRoute();
  map.clearFocus();
  const p = clear(panel(),
    h("section.section",
      h("h1", usesStages() ? "Find a stop, route or stage" : "Find a stop or route"),
      h("p", `Search above by stop name, stop id${usesStages() ? ", route number or stage name" : " or route number"}, or zoom the map in to see stops and click one.`),
      can("editor")
        ? h("p.hint", "To change something, open it and choose Edit. To add a stop, route or station, use New at the top. Edits collect in a draft; nothing changes for passengers until another person approves and commits it.")
        : h("p.hint", "You can look at everything. Ask an admin for the editor role to make changes."),
    ));
  // several routes' lines at once (docs section 29)
  p.appendChild(h("section.section",
    h("h2", "Routes on the map"),
    h("p", "See several routes' map lines together, each in its own colour: where they overlap, which one runs where."),
    h("div.btn-row", h("a.btn.secondary", { href: "#/routes-map" }, "Choose routes to show"))));
  const coordinates = h("section.section", { hidden: true });
  p.appendChild(coordinates);
  get(`feeds/${enc(state.feedId)}/position-reviews/summary`).then((c) => {
    if (!c.pending) return;
    coordinates.hidden = false;
    clear(coordinates, h("h2", "Coordinates to review"),
      h("p", `${plural(c.pending, "stop")} may be in the wrong place and ${c.pending === 1 ? "is" : "are"} waiting for someone to check ${c.pending === 1 ? "it" : "them"}.`),
      h("div.btn-row", h("a.btn.secondary", { href: "#/coordinates" }, "Review coordinates")));
  }).catch(() => {});
  const review = h("section.section", { hidden: true });
  p.appendChild(review);
  get(`feeds/${enc(state.feedId)}/station-proposals/summary`).then((c) => {
    if (!c.pending) return;
    review.hidden = false;
    clear(review, h("h2", "Stations to review"),
      h("p", `${plural(c.pending, "suggested station")} ${c.pending === 1 ? "is" : "are"} waiting for someone to check ${c.pending === 1 ? "it" : "them"}.`),
      h("div.btn-row", h("a.btn.secondary", { href: "#/stations" }, "Review stations")));
  }).catch(() => {});
  // routes GIMS lists for nobody (docs section 18.17): found here, not by browsing
  const inactive = h("section.section", { hidden: true });
  p.appendChild(inactive);
  get(`feeds/${enc(state.feedId)}/routes?active=false&limit=20`).then((page) => {
    if (!page.items.length) return;
    inactive.hidden = false;
    clear(inactive, h("h2", "Inactive routes"),
      h("p", "Left out of every list GIMS gives and of the published GTFS zip; asked for by id, they still answer."),
      h("ul.list.inactive-routes", page.items.map((r) => h("li.list-item",
        h("span.key", r.short_name || r.route_id),
        h("a", { href: `#/route/${enc(r.route_id)}` }, r.long_name || `Route ${r.route_id}`),
        routeStatusTag(r),
        h("span.sub", `Route id ${r.route_id}, ${plural(r.stop_count, "stop")}`)))),
      page.next_cursor ? h("p.hint", "More are inactive than shown here; search for a route to open it.") : null);
  }).catch(() => {});
  const work = h("section.section", h("h2", "Drafts in progress"), h("p.empty", "Loading…"));
  p.appendChild(work);
  try {
    const page = await get(`feeds/${enc(state.feedId)}/change-sets?status=draft,submitted,approved&limit=8`);
    clear(work, h("div.section-head", h("h2", "Drafts in progress"), h("a.crumb", { href: "#/drafts" }, "All drafts")),
      page.items.length
        ? h("ul.list", page.items.map((cs) => h("li.list-item",
            h("span", { class: `chip ${cs.status}` }, STATUS_LABEL[cs.status]),
            h("a", { href: `#/drafts/${enc(cs.change_set_id)}` }, cs.title),
            h("span.hint", String(cs.change_count)),
            h("span.sub", `${cs.created_by_email}, updated ${fmtDate(cs.updated_at)}`))))
        : h("p.empty", "No drafts are open."));
  } catch (e) {
    clear(work, h("p.notice.error", e.message));
  }
}

// A stop's routes, the inactive ones (docs section 18.17) apart: passengers
// see only the first list.
function stopRoutesSection(routes) {
  const row = (r) => h("li.list-item", { "data-route-active": String(r.active !== false) },
    h("span.key", r.short_name || r.route_id),
    h("a", { href: `#/route/${enc(r.route_id)}` }, r.long_name || `Route ${r.route_id}`),
    h("span.item-end", routeStatusTag(r), h("span.hint", `stop ${r.sequence}`)),
    h("span.sub", `${STOP_TYPE_LABEL[r.stop_type] || r.stop_type} in stage ${r.stage_no}, route id ${r.route_id}`));
  const live = routes.filter((r) => r.active !== false);
  const inactive = routes.filter((r) => r.active === false);
  // a button, not a #fragment link: the hash is the page
  const jump = inactive.length && live.length
    ? h("button.btn.quiet.small", { type: "button", id: "jump-inactive-routes",
        on: { click: () => document.getElementById("inactive-routes-here")?.scrollIntoView({ behavior: "smooth", block: "start" }) } },
        `${plural(inactive.length, "inactive route")} below`)
    : null;
  // each route once: one calling twice is listed twice
  const liveIds = [...new Set(live.map((r) => r.route_id))];
  return h("section.section.stop-routes",
    h("div.section-head", h("h2", `Routes stopping here (${live.length})`), jump),
    liveIds.length > 1 ? h("div.btn-row", h("a.btn.secondary.small#stop-routes-map", { href: routesMapHref(liveIds.slice(0, ROUTES_MAP_MAX)) },
      liveIds.length > ROUTES_MAP_MAX ? `Show the first ${ROUTES_MAP_MAX} on the map` : "Show these routes on the map")) : null,
    live.length ? h("ul.list", live.map(row))
      : h("p.empty", inactive.length ? "No active route uses this stop: passengers see no route here." : "No route uses this stop."),
    inactive.length ? [
      h("h3", { id: "inactive-routes-here" }, `Inactive routes stopping here (${inactive.length})`),
      h("p.hint", "Not listed for passengers: GIMS leaves them out of the routes at this stop."),
      h("ul.list.inactive-routes", inactive.map(row)),
    ] : null);
}

// ------------------------------------------------------------------ stop as a file
// Everything the panel shows about one stop, as a spreadsheet: the stop's own
// details, repeated on one row per route that calls there (a station: one row
// per platform). Live values, as the server has them - a draft's pending edits
// are not in it.
const STOP_FIELDS = ["stop_id", "stop_code", "name", "regional_name", "hindi_name", "lat", "lon",
  "platform_code", "description", "location_type", "parent_station", "cluster_id", "position_source",
  "route_count", "row_version", "updated_at", "updated_by"];

export function stopCsv(live) {
  const isStation = live.location_type === 1;
  const own = STOP_FIELDS.map((k) => (live[k] === null || live[k] === undefined ? "" : String(live[k])));
  const head = [...STOP_FIELDS];
  const rows = [];
  if (isStation) {
    head.push("platform_stop_id", "platform_name", "platform_label", "platform_lat", "platform_lon", "platform_routes");
    for (const c of live.children || []) {
      rows.push([...own, c.stop_id, c.name ?? "", c.platform_code ?? "", c.lat ?? "", c.lon ?? "", c.route_count ?? ""].map(String));
    }
  } else {
    head.push("route_id", "route_short_name", "route_long_name", "sequence", "stop_type", "stage_no");
    for (const r of live.routes || []) {
      rows.push([...own, r.route_id, r.short_name ?? "", r.long_name ?? "", r.sequence, r.stop_type, r.stage_no].map(String));
    }
  }
  // a stop no route calls at, or a station with no platforms, is still a row
  if (!rows.length) rows.push([...own, ...head.slice(own.length).map(() => "")]);
  return [head, ...rows];
}

// ------------------------------------------------------------------ stop
// The way back, for a panel opened from nowhere: once the trail has somewhere to
// go back to, its Back control is the one to use.
const backLink = () => (trailParent() ? null : h("a.crumb", { href: "#/" }, "Back to search"));

export async function showStop(stopId) {
  map.endModes();
  map.clearRoute();
  clear(panel(), h("section.section", h("p.empty", "Loading stop…")));
  let live;
  try {
    live = await get(`feeds/${enc(state.feedId)}/stops/${enc(stopId)}`);
  } catch (e) {
    // not live yet, but the draft creates it: show what it will be
    const missing = e instanceof ApiError && e.status === 404;
    const created = missing ? createdChange("stop", stopId) : null;
    if (created) return showDraftStop(created);
    const station = missing ? createdChange("station", stopId) : null;
    if (station) return showDraftStation(station);
    return clear(panel(), h("section.section", h("a.crumb", { href: "#/" }, "Back to search"), h("p.notice.error", e.message)));
  }
  // `s` is the stop as the active draft leaves it; `live` is what passengers have
  const o = applyToStop(live);
  const s = o.row;
  nameHere(s.name);
  map.focusStop(s);
  if (o.moved) map.showDrafted([{ lat: s.lat, lon: s.lon, label: `Pending in draft “${draftTitle()}”` }], { live });
  const isStation = s.location_type === 1;
  const what = isStation ? "station" : "stop";
  const editor = can("editor") && !live.deleted;
  // No per-stop geofence read yet (docs section 24) — filter the feed's list
  // client-side. Fails soft: a geofence lookup failure shouldn't block the
  // rest of the stop page from showing.
  const geofence = isStation ? null : await get(`feeds/${enc(state.feedId)}/geofences`)
    .then((r) => (r.items || []).find((g) => g.stop_id === s.stop_id) || null)
    .catch(() => null);
  map.showGeofence(geofence);
  const names = new Map();        // station names, looked up once for this panel
  const shown = (k, fmt = (v) => v) => (o.changed.has(k) ? withLive(fmt(s[k]) || "none", fmt(live[k]) || "none") : fmt(s[k]));

  const download = h("button.btn.secondary", {
    type: "button", title: `Download this ${what} and everything it is part of, as it is live now`,
    on: { click: () => {
      downloadCsv(`${what}-${live.stop_id}.csv`, stopCsv(live));
      toast(`Downloaded ${what}-${live.stop_id}.csv`);
    } },
  }, "Download CSV");
  const actions = editor ? h("div.btn-row",
    isStation
      ? [h("button.btn", { type: "button", on: { click: () => editStation(live) } }, "Edit station"),
         h("a.btn.secondary", { href: `#/station-merge/${enc(live.stop_id)}` }, "Merge into another station…"),
         h("button.btn.danger", { type: "button", on: { click: () => dissolveStation(live) } }, "Dissolve station")]
      : [h("button.btn", { type: "button", on: { click: () => editStop(live) } }, "Edit stop"),
         h("a.btn.secondary", { href: `#/merge/${enc(live.stop_id)}` }, "Merge with a duplicate…"),
         // a new stop made from this one: the other kerb, say (docs section 36)
         o.gone ? null : h("a.btn.secondary#duplicate-stop", { href: `#/new/stop?from=${enc(live.stop_id)}`, title: "Make a new stop with this stop's name, label, description and position, then place it" }, "Duplicate stop…"),
         live.parent_station ? null : h("button.btn.secondary", { type: "button", on: { click: () => editStation(null, [live]) } }, "Club into a station"),
         h("button.btn.secondary", { type: "button", on: { click: () => editGeofence(live, geofence) } }, geofence ? "Edit geofence" : "Add geofence"),
         geofence ? h("button.btn.danger", { type: "button", on: { click: () => deleteGeofence(live, geofence) } }, "Delete geofence") : null,
         live.route_count === 0 ? h("button.btn.danger", { type: "button", on: { click: () => deleteStop(live) } }, "Delete stop") : null],
    download,
  ) : h("div.btn-row", download);

  // a station's stops as the draft leaves them: who joins, who leaves
  const draftedMembers = isStation ? (o.actions.filter((a) => a.kind === "members").pop() || {}).members : null;
  const ownMembers = !isStation ? [] : !draftedMembers ? s.children : [
    ...draftedMembers.map((m) => {
      const c = s.children.find((x) => x.stop_id === m.stop_id);
      return c ? { ...c, platform_code: m.labelled ? m.platform_code : c.platform_code } : { stop_id: m.stop_id, name: m.stop_id, platform_code: m.platform_code, joins: true };
    }),
    ...s.children.filter((c) => !draftedMembers.some((m) => m.stop_id === c.stop_id)).map((c) => ({ ...c, leaves: true }))];
  // and as the draft's station merges leave them: platforms merged in from other
  // stations join, and a station merged away sends its own to the one that stays
  const merged = isStation ? stationMergeMembers(live.stop_id) : { joining: [], into: null };
  const members = [
    ...ownMembers.map((c) => (merged.into && !c.leaves ? { ...c, movesTo: merged.into } : c)),
    ...merged.joining.filter((p) => !ownMembers.some((c) => c.stop_id === p.stop_id)).map((p) => ({ ...p, joins: true }))];
  const nearbyBox = h("div", h("p.empty", "Loading…"));
  const stationLine = () => {
    if (o.changed.has("parent_station")) {
      return h("p.notice.draft", s.parent_station ? ["Joins station ", h("a", { href: `#/stop/${enc(s.parent_station)}` }, s.parent_station), " in the draft"] : "Leaves its station in the draft",
        live.parent ? [" ", h("span.live-value", h("span.live-tag", "live: "), "part of ", h("a", { href: `#/stop/${enc(live.parent.stop_id)}` }, live.parent.name))] : " (live: in no station).");
    }
    return live.parent ? h("p.notice", "Part of station ", h("a", { href: `#/stop/${enc(live.parent.stop_id)}` }, live.parent.name), ".") : null;
  };

  clear(panel(),
    h("section.section",
      backLink(),
      h("div.title-block",
        h("h1", s.name, o.changed.has("name") ? h("span.live-value", h("span.live-tag", "live: "), h("s", live.name)) : null,
          // an id the editor made up says so, rather than passing for MTC's
          idKind(s.stop_id)),
        h("p.ids", `${isStation ? "Station" : "Stop"} ${s.stop_id}${s.stop_code && s.stop_code !== s.stop_id ? `, code ${s.stop_code}` : ""}`),
        // what passengers read beside the name: the platform label and the description
        s.platform_code || o.changed.has("platform_code") ? h("p.platform-line", h("span.label-tag", "Platform label: "), shown("platform_code")) : null,
        s.description || o.changed.has("description") ? h("p.stop-description", shown("description")) : null),
      pendingNotice(o.actions, {
        current: live,
        intro: o.gone
          ? `Your draft “${draftTitle()}” ${o.gone.kind === "merge" ? `merges this stop into ${o.gone.into_stop_id}` : o.gone.kind === "station_merge" ? `merges this station into ${o.gone.into_stop_id}` : o.gone.kind === "dissolve" ? "dissolves this station" : `deletes this ${what}`}. It is still live until the draft is committed.`
          : `Your draft changes this ${what}. It is shown as it will be once the draft is committed, with what is live now marked “live”.`,
      }),
      live.deleted ? h("p.notice", "This stop has been removed from the feed.") : null,
      // out of use: no bus calls there and the app does not show it (docs
      // section 21)
      s.unserviceable || o.changed.has("unserviceable")
        ? h("p.notice.warning", { role: "status" },
            h("strong", s.unserviceable ? "Out of use" : "Back in use"),
            s.unserviceable
              ? " — no bus calls there and the app does not show it, in search or on its routes, until it is back in use. Journeys are routed around it."
              : " — buses call there again from the next build, with the times they had before.",
            o.changed.has("unserviceable") ? h("span.live-value", h("span.live-tag", "live: "), live.unserviceable ? "out of use" : "in use") : null)
        : null,
      // depot flag: independent of whether a geofence is surveyed yet (docs section 24)
      !isStation && (s.is_depot || o.changed.has("is_depot"))
        ? h("p.notice", { role: "status" },
            h("strong", s.is_depot ? "Depot" : "Not a depot"),
            o.changed.has("is_depot") ? h("span.live-value", h("span.live-tag", "live: "), live.is_depot ? "depot" : "not a depot") : null)
        : null,
      stationLine(),
      h("dl.facts",
        h("dt", "Position"), h("dd", o.moved
          ? [withLive(`${fmtCoord(s.lat)}, ${fmtCoord(s.lon)}`, `${fmtCoord(live.lat)}, ${fmtCoord(live.lon)}`), h("span.hint", ` moved ${map.apart(live, s)}`)]
          : `${fmtCoord(s.lat)}, ${fmtCoord(s.lon)}`),
        s.position_source ? [h("dt", "Position from"), h("dd", s.position_source)] : null,
        geofence ? [h("dt", "Geofence"), h("dd", geofence.shape === "polygon"
          ? `Custom shape, ${geofence.polygon.length} points`
          : `${fmtCoord(geofence.lat)}, ${fmtCoord(geofence.lon)}, ${geofence.radius_m} m radius`)] : null,
        s.cluster_id || o.changed.has("cluster_id") ? [h("dt", "Cluster"), h("dd", shown("cluster_id"))] : null,
        s.regional_name || o.changed.has("regional_name") ? [h("dt", "Tamil name"), h("dd", shown("regional_name"))] : null,
      ),
      actions,
    ),
    isStation ? h("section.section",
      h("h2", `Stops in this station (${members.length})`),
      members.length ? h("ul.list", members.map((c) => h("li.list-item", { title: stopDetailWords(c) || null },
        h("span.key", c.platform_code || ""),
        c.leaves ? h("s", h("a", { href: `#/stop/${enc(c.stop_id)}` }, c.name)) : h("a", { href: `#/stop/${enc(c.stop_id)}` }, c.name),
        h("span.hint", c.joins ? h("span.chip.draft", c.from_station ? `joins from ${c.from_station} in the draft` : "joins in the draft")
          : c.movesTo ? h("span.chip.draft", `moves to ${c.movesTo} in the draft`)
          : c.leaves ? h("span.chip.draft", "leaves in the draft") : `${c.route_count} route${c.route_count === 1 ? "" : "s"}`),
        h("span.sub", c.stop_id)))) : h("p.empty", "This station has no stops.")) : null,
    !isStation ? stopRoutesSection(s.routes) : null,
    h("section.section.nearby-stops",
      h("h2", "Other stops within 60 m"),
      h("p.hint", "Two stops close together are often the two sides of the road: club them into a station. Merge them only if they are the same kerb entered twice."),
      nearbyBox),
    stopContext(live, names),
    historySection(stopNodes(live)),
  );

  // a stop that is already a platform of a station is not listed beside it again
  const here = location.hash;
  await stationNames(live.nearby, names, [live.parent]);
  if (location.hash !== here || !document.body.contains(nearbyBox)) return;
  const [list, stations] = foldedList(live.nearby, names, (n) => h("li.list-item", { title: stopDetailWords(n) || null },
    h("span.key", fmtMetres(n.distance_m)),
    h("a", { href: `#/stop/${enc(n.stop_id)}` }, n.name),
    h("span.item-end",
      h("span.hint", n.location_type === 1 ? "station" : plural(n.route_count, "route")),
      editor && !isStation && n.location_type === 0
        ? h("a.btn.quiet.small", { href: `#/merge/${enc(live.stop_id)}?with=${enc(n.stop_id)}`, "aria-label": `Merge ${live.name} with ${n.name} (${n.stop_id})` }, "Merge…")
        : editor && isStation && n.location_type === 1
          ? h("a.btn.quiet.small", { href: `#/station-merge/${enc(live.stop_id)}?with=${enc(n.stop_id)}`, "aria-label": `Merge ${live.name} into ${n.name} (${n.stop_id})` }, "Merge…")
          : null),
    h("span.sub", `${n.stop_id}${n.platform_code ? `, ${n.platform_code}` : ""}`)));
  clear(nearbyBox, live.nearby.length ? [platformsNote(stations, live.nearby.length), list] : h("p.empty", "None."));
}

// ------------------------------------------------------------------ route
const ROUTE_FIELDS = ["short_name", "long_name", "color", "text_color", "encoded_polyline", "polyline_source"];

// `preview`: true shows the route with the draft applied, false what is live;
// left out, the draft is applied whenever it touches the route. `draftId`: a
// change set other than the open draft (a link from its page), shown read-only.
export async function showRoute(routeId, { preview, draftId } = {}) {
  map.endModes();
  map.clearRoute("gpsTrips");
  clear(panel(), h("section.section", h("p.empty", "Loading route…")));
  const viewed = draftId && !(state.draft && state.draft.change_set_id === draftId) ? draftId : null;
  const created = viewed ? null : createdChange("route", routeId);
  let live = null;
  try {
    if (!created) live = await get(`feeds/${enc(state.feedId)}/routes/${enc(routeId)}`);
  } catch (e) {
    if (!viewed) return clear(panel(), h("section.section", h("a.crumb", { href: "#/" }, "Back to search"), h("p.notice.error", e.message)));
  }
  let viewedSet = null;
  if (viewed) {
    try { viewedSet = await get(`change-sets/${enc(viewed)}`); } catch { viewedSet = null; }
  }
  // the draft touches a route through its details, its stop list, a merge that
  // switches its rows to another stop, or a stop of it that moves or is renamed
  const movedStops = live && !viewed ? touchedStops(live.rows.filter((x) => x.stop_id)) : new Map();
  const touched = viewed ? !!viewedSet : !!state.draft && (!!created || routesTouched(routeId) || movedStops.size > 0);
  const usePreview = touched && (created || preview !== false);
  const draftTitle = viewed ? (viewedSet && viewedSet.title) || "the draft" : state.draft ? state.draft.title : "";
  const draftHref = `#/drafts/${enc(viewed || (state.draft && state.draft.change_set_id) || "")}`;
  let r = live;
  if (usePreview) {
    try {
      r = await get(`change-sets/${enc(viewed || state.draft.change_set_id)}/preview/routes/${enc(routeId)}`);
    } catch (e) {
      if (!live) return clear(panel(), h("section.section", h("a.crumb", { href: "#/" }, "Back to search"), h("p.notice.error", e.message)));
      toast(e.message, "error");
    }
  }
  // neither live nor in a draft that could be read: a route made in a draft gone since
  if (!r) return clear(panel(), h("section.section", h("a.crumb", { href: "#/" }, "Back to search"), h("p.notice.error", "This route could not be loaded: it is not live, and its draft could not be read.")));
  const drafted = usePreview && r !== live;
  // the draft gives the route new stages, or changes a stage it uses
  const stagesChanged = !!state.draft && state.draft.changes.some((c) => (c.entity === "route_stages" && c.entity_key === routeId)
    || (c.entity === "stage" && ((c.before && c.before.routes) || []).some((x) => x.route_id === routeId))
    || (c.entity === "stage" && c.op === "split" && ((c.after && c.after.routes) || []).includes(routeId)));
  const o = live && !viewed ? applyToRoute(live)
    : live && r !== live ? { changed: new Set(ROUTE_FIELDS.filter((k) => (live[k] || "") !== (r[k] || ""))), actions: [], stops: [], gone: null }
      : { changed: new Set(), actions: [], stops: [], gone: null };
  nameHere(r.short_name || `Route ${r.route_id}`);
  map.clearFocus();
  map.showRoute(r);
  // under the drafted line, where the route runs live
  if (drafted && live && (o.changed.has("encoded_polyline") || o.stops.length || movedStops.size)) {
    map.showRoute(live, { layer: "proposal", fit: false, dashed: true, color: "#536569", weight: 3, markers: false });
  }
  let deviation = null;
  if (drafted && live && o.changed.has("encoded_polyline") && live.encoded_polyline && r.encoded_polyline) {
    try { deviation = lineDeviation(decodePolyline(live.encoded_polyline), decodePolyline(r.encoded_polyline)); } catch { deviation = null; }
  }

  const served = r.rows.filter((x) => x.stop_type !== "ROUTE CORRECTION");
  // GIMS serves a route only once the published feed gives it trips: asked of
  // GIMS's loaded data (section 35), not a flag the seed wrote once
  const notInFeed = notServed(live);
  // what the draft does to the rows, against the live list
  const diff = drafted && live ? diffRows(live.rows, r.rows) : [];
  const rowKind = new Map(diff.filter((d) => d.after && d.kind !== "same").map((d) => [d.toIndex, d.kind]));
  const removed = diff.filter((d) => d.kind === "removed");
  let reviews = new Map();
  const field = (k) => (drafted && o.changed.has(k) ? withLive(r[k] || "none", live[k] || "none") : r[k] || "");
  const ladderBox = h("div");
  const drawLadder = () => clear(ladderBox, r.rows.length ? ladder(r.rows, {
    rowInfo: (row, index) => {
      const kind = rowKind.get(index);
      const review = row.stop_id ? reviews.get(row.stop_id) : null;
      const moved = drafted && row.stop_id && movedStops.get(row.stop_id);
      return {
        cls: kind === "added" ? "pending-added" : kind ? "pending-changed" : "",
        chips: [
          kind ? h("span.chip.draft.row-chip", { added: "added in draft", moved: "moved in draft", changed: "changed in draft" }[kind]) : null,
          moved && moved.moved ? h("span.chip.draft.row-chip", "stop moved in draft") : null,
          review && review.status === "pending" ? h("a.chip.under-review.row-chip", { href: `#/coordinates/${enc(review.review_id)}`, on: { click: (ev) => ev.stopPropagation() } }, "position under review") : null,
        ],
      };
    },
  }) : h("p.empty", "No stops yet."));

  clear(panel(),
    h("section.section",
      backLink(),
      h("div.title-block",
        h("h1", r.short_name || `Route ${r.route_id}`, drafted && o.changed.has("short_name") ? h("span.live-value", h("span.live-tag", "live: "), h("s", live.short_name || "none")) : null,
          r.active === false ? [" ", routeStatusTag(r)] : null),
        h("p", field("long_name")),
        h("p.ids", `Route id ${r.route_id}, ${plural(r.stop_count, "stop")}, ${plural(r.rows.length ? groupStages(served).length : 0, "fare stage")}`)),
      created ? h("div.notice.draft",
        h("p", h("strong", `New route in your draft "${state.draft.title}".`)),
        h("p", "It is saved when the draft is approved by someone else and committed. Passengers see it only after the nightly GTFS build gives it trips from the MTC schedule.")) : null,
      touched && !created ? h("div.notice.draft.pending",
        h("p", h("strong", drafted ? `Pending in draft “${draftTitle}”, not live.` : `${viewed ? "Draft" : "Your draft"} “${draftTitle}” changes this route.`), " ",
          h("a", { href: draftHref }, "Open the draft")),
        viewed ? h("p", "This is not your open draft: shown read-only. To edit it, choose “Edit in this draft” on its page.") : null,
        h("p", drafted ? "You are looking at this route with the draft applied. It is not live: rows the draft adds, moves or changes are marked, and what is live is marked “live”." : "This is what is live now, without your draft."),
        drafted ? h("ul", [
          o.gone ? h("li", "The draft deletes this route.") : null,
          o.changed.size ? h("li", `Changes its ${[...o.changed].filter((k) => k !== "polyline_source").map((k) => ({ short_name: "route number", long_name: "name", color: "colour", text_color: "text colour", encoded_polyline: "map line", active: "status (active or inactive)", route_tag: "fare tag" }[k] || k)).join(", ")}.`) : null,
          o.stops.length ? h("li", `Replaces its stop list: ${plural(diff.filter((d) => d.kind === "added").length, "stop")} added, ${removed.length} removed, ${diff.filter((d) => d.kind === "moved" || d.kind === "changed").length} moved or changed.`) : null,
          stagesChanged ? h("li", `Changes its stages: ${plural(diff.filter((d) => d.kind === "added").length, "stop")} added, ${removed.length} removed, ${diff.filter((d) => d.kind === "moved" || d.kind === "changed").length} moved or changed.`) : null,
          !o.stops.length && !stagesChanged && diff.some((d) => d.kind !== "same") ? h("li", "A merge in the draft switches some of its rows to the stop that stays.") : null,
          movedStops.size ? h("li", `${plural(movedStops.size, "stop")} on it ${movedStops.size === 1 ? "is" : "are"} moved, renamed or removed in the draft.`) : null].filter(Boolean)) : null,
        h("div.btn-row",
          drafted
            ? h("button.btn.secondary.small", { type: "button", on: { click: () => showRoute(routeId, { preview: false, draftId }) } }, "Show what is live now")
            : h("button.btn.secondary.small", { type: "button", on: { click: () => showRoute(routeId, { preview: true, draftId }) } }, viewed ? "Show it with the draft" : "Show it with my draft"))) : null,
      !created && notInFeed ? h("p.notice", "This route is not in the published GTFS feed yet, so passengers do not see it. It appears in the live apps once the nightly GTFS build gives it trips from the MTC schedule.") : null,
      !created ? inactiveNotice(r, drafted && o.changed.has("active") ? live : null) : null,
      h("dl.facts",
        h("dt", "Map line"), h("dd", r.encoded_polyline
          ? [drafted && o.changed.has("encoded_polyline") ? h("span.drafted-value", `New in the draft (${r.polyline_source || "source unknown"})`) : `Saved (${r.polyline_source || "source unknown"})`,
             drafted && o.changed.has("encoded_polyline") ? h("span.live-value", " ", h("span.live-tag", "live: "), live.encoded_polyline ? `saved (${live.polyline_source || "source unknown"}), dashed grey on the map` : "none") : null,
             deviation ? h("div.hint", deviationText(deviation)) : null]
          : "None yet. The map joins the stops with straight dashed lines."),
        r.color ? [h("dt", "Colour"), h("dd", h("span", { style: `display:inline-block;width:14px;height:14px;border-radius:3px;vertical-align:-2px;margin-right:6px;background:${r.color}` }), field("color"))] : null,
        r.route_tag || (drafted && o.changed.has("route_tag")) ? [h("dt", "Fare tag"), h("dd", field("route_tag") || "none")] : null,
        live ? [h("dt", "Trips"), h("dd", tripsFact(live))] : null,
      ),
      // a new route with all of this one, as the draft has it (section 34)
      can("editor") && !viewed && !o.gone ? h("div.btn-row", h("button.btn.secondary.small#clone-route", { type: "button", on: { click: () => cloneRoute(r) } }, "Clone as a new route")) : null,
      live ? h("div.btn-row", h("a.btn.secondary.small", { href: `#/trips/${enc(routeId)}` }, "Trips and timing"),
        h("a.btn.secondary.small#route-with-others", { href: routesMapHref([routeId]) }, "Show with other routes")) : null,
      // the editors start from the live route and lay the draft's change over it themselves
      can("editor") && (live || created) ? h("div.btn-row",
        // on a feed built from stages a route with no stages has no stop list
        // to edit: it gets its stops by being given stages, below. A route new
        // in the draft is edited as the draft has it.
        usesStages() && !((created ? r : live).rows || []).length ? null
          : h("button.btn.secondary#edit-stop-list", { type: "button", on: { click: () => editRouteRows(created ? r : live, { created: !!created }) } }, "Edit stop list"),
        h("button.btn.secondary", { type: "button", on: { click: () => editRouteDetails(created ? r : live, { created: !!created }) } }, "Edit name, colour and map line")) : null,
    ),
    live ? gpsTripsSection(live) : null,
    // a feed that does not use stages shows nothing about them: the route is
    // its stop list and that is the whole of it
    usesStages() ? routeListsSection(created ? r : live, { created: !!created }) : null,
    h("section.section", h("h2", "Stops by fare stage"), ladderBox,
      removed.length ? h("p.pending-removed.notice.draft", `Taken off the route in the draft: ${removed.map((d) => d.before.stop_name || d.before.marker_name || d.before.stop_id).join(", ")}.`) : null),
    live ? routeContext(live, { onReviews: (m) => { reviews = m; drawLadder(); } }) : null,
    live ? historySection(routeNodes(live, { stages: usesStages() })) : null,
  );
  drawLadder();
}

// What an inactive route is (docs section 18.17), and what the draft does to
// that when it changes it (`live`: the route as it is live).
function inactiveNotice(r, live) {
  const inactive = r.active === false;
  if (live) {
    return h("div.notice.draft", { "data-route-active": String(!inactive) },
      h("p", h("strong", inactive ? "The draft makes this route inactive." : "The draft makes this route active again.")),
      h("p", inactive
        ? "Once it is committed, GIMS leaves the route out of every list: the route list, route search, the routes at a stop and the published GTFS zip. Asked for by its id, it still answers."
        : "Once it is committed, the route is back in the route list, search, the routes at its stops and the published GTFS zip."));
  }
  if (!inactive) return null;
  return h("div.notice", { "data-route-active": "false" },
    h("p", h("strong", "Inactive. "), "GIMS leaves this route out of every list: the route list, route search, the routes at a stop or between two stops, and the published GTFS zip. Asked for by its id, it still answers, with its stops and trips."),
    h("p", "To list it again, choose Edit name, colour and map line and tick Active."));
}

// The route's trips (docs section 35): first what passengers get - what GIMS
// serves, which for a feed whose trips come from the nightly GTFS build are the
// build's - then the editor's own trip tables when they hold another number.
// Without `served` (an API that cannot ask GIMS) it says what it always did.
function tripsFact(live) {
  const tables = live.trip_count || 0;
  const orders = plural((live.patterns || []).length || 1, "stop order");
  const n = servedTrips(live);
  if (n === null) return `${fmtCount(tables)} live on ${orders}`;
  const passengers = n ? `${fmtCount(n)} served to passengers` : "None served to passengers";
  if (n === tables) return n ? `${passengers}, on ${orders}` : passengers;
  return [h("span", { "data-served-trips": String(n) }, passengers),
    h("div.hint", { "data-table-trips": String(tables) }, `The editor's trip tables hold ${fmtCount(tables)}, on ${orders}.`)];
}

// An Indian service day as YYYY-MM-DD, `daysAgo` days before today.
const serviceDay = (daysAgo = 0) => new Date(Date.now() - daysAgo * 86400000).toLocaleDateString("en-CA", { timeZone: "Asia/Kolkata" });
const clock = (t) => new Date(t * 1000).toLocaleTimeString("en-GB", { timeZone: "Asia/Kolkata", hour: "2-digit", minute: "2-digit" });

// What a bus run was, from the stops it passed in its own order: a trip, the
// route driven the other way, or too few of its stops in order.
export function runVerdict(run) {
  if (run.trips) return { cls: "run-trip", text: run.trips > 1 ? `${run.trips} trips` : "A trip" };
  const n = (run.stops_passed || []).map((s) => s.n);
  if (n.length < 2) return { cls: "run-off", text: n.length ? "Near one stop" : "Near no stop" };
  let up = 0, down = 0;
  for (let k = 1; k < n.length; k++) {
    if (n[k] > n[k - 1]) up++;
    else if (n[k] < n[k - 1]) down++;
  }
  if (down > up) return { cls: "run-other-way", text: "The other way" };
  return { cls: "run-off", text: "Too few stops in order" };
}

// The trips the buses made along this route on a chosen day, from their GPS
// (docs section 17.8): every run that passed its live stops in order, drawn on
// the map each in its own colour and listed with its times. "Show where the
// buses went" draws every run instead, trips or not, with the stops each
// passed in the order it passed them - why a bus's run was not a trip.
// Reading only.
function gpsTripsSection(route) {
  const gps = (state.feeds.find((f) => f.gtfs_id === state.feedId) || {}).gps;
  if (!gps) return null;
  const date = h("input", { type: "date", id: "gps-trips-date", value: serviceDay(), min: serviceDay(gps.trips_days - 1), max: serviceDay() });
  const out = h("div", { "aria-live": "polite" });
  const names = new Map(route.rows.filter((r) => r.stop_id).map((r) => [r.stop_id, r.stop_name || r.stop_id]));
  let trips = [];
  let runs = [];
  let showingRuns = false;
  let selected = null;
  let answer = null;
  let asking = false;
  const drawn = () => (showingRuns ? runs : trips);
  const draw = (fit = false) => map.showGpsTrips(drawn(), { selected, fit, ends: showingRuns });
  const pick = (i) => {
    selected = selected === i ? null : i;
    draw();
    render();
  };
  const toggleRuns = () => {
    showingRuns = !showingRuns;
    selected = null;
    draw(drawn().length > 0);
    render();
  };
  const hide = () => {
    trips = []; runs = []; showingRuns = false; selected = null; answer = null;
    map.clearRoute("gpsTrips");
    clear(out);
  };
  const runsButton = () => (runs.length
    ? h("button.btn.secondary.small", { type: "button", id: "gps-runs-toggle", on: { click: toggleRuns } },
      showingRuns ? "Show only the trips" : `Show where the buses went (${plural(runs.length, "run")})`)
    : null);
  const hideButton = () => h("button.btn.quiet.small", { type: "button", on: { click: hide } }, "Hide trips");
  const passedNames = (r) => (r.stops_passed || []).map((s) => `${s.n} ${names.get(s.stop_id) || s.stop_id}`).join(" → ");
  const passedNumbers = (r) => (r.stops_passed || []).map((s) => s.n).join(" → ");
  const picked = () => (selected != null && runs[selected]
    ? h("p.hint", { "data-run-stops": String(selected) }, h("strong", `${clock(runs[selected].start)}–${clock(runs[selected].end)}, ${runs[selected].device}: `),
      passedNames(runs[selected]) || "near none of this route's stops")
    : null);
  const renderRuns = (partial) => clear(out,
    h("p", { "data-gps-runs": String(runs.length) }, h("strong", `${plural(runs.length, "run")} on ${answer.date}`),
      ` by ${plural(new Set(runs.map((r) => r.device)).size, "bus", "buses")} on route id ${answer.route_id}, trips or not. `,
      "Each is drawn from a hollow dot where it started to a filled one where it ended; the stops are the ones it came within 60 m of, in the order it passed them, numbered along this route."),
    partial,
    h("div.table-wrap", h("table.gps-trips-table.gps-runs-table",
      h("thead", h("tr", h("th", ""), h("th", "From"), h("th", "To"), h("th", "Bus"), h("th", "What it was"), h("th", "Stops passed, in order"))),
      h("tbody", runs.map((r, i) => {
        const v = runVerdict(r);
        return h("tr", {
          class: selected === i ? "selected" : "", tabindex: "0", dataset: { run: String(i) },
          title: passedNames(r), on: { click: () => pick(i), keydown: (ev2) => { if (ev2.key === "Enter") pick(i); } },
        },
          h("td", h("span.trip-swatch", { style: `background:${map.TRIP_COLORS[i % map.TRIP_COLORS.length]}` })),
          h("td", clock(r.start)), h("td", clock(r.end)),
          h("td", h("code", r.device)),
          h("td", h(`span.chip.${v.cls}`, v.text)),
          h("td.passed", passedNumbers(r) || "none"));
      })))),
    picked(),
    h("div.btn-row", runsButton(), hideButton()));
  const render = () => {
    const ev = answer.evidence || {};
    const partial = ev.stopped === "budget"
      ? h("p.notice.warning", "Reading stopped to answer in time, so some buses may be missing. Show the trips again to read the rest.") : null;
    if (showingRuns) return renderRuns(partial);
    if (!trips.length) {
      return clear(out, h("p.empty", { "data-gps-trips": "0" }, ev.buses
        ? `${plural(ev.buses, "bus", "buses")} ran route id ${answer.route_id} near these stops on ${answer.date}, but none passed them in order.`
        : `No bus on route id ${answer.route_id} was seen near these stops on ${answer.date}.`), partial,
        runs.length ? h("div.btn-row", runsButton()) : null);
    }
    clear(out,
      h("p", { "data-gps-trips": String(trips.length) }, h("strong", `${plural(trips.length, "trip")} on ${answer.date}`),
        ` by ${plural(new Set(trips.map((t) => t.device)).size, "bus", "buses")}. Choose one to pick it out on the map.`),
      partial,
      h("div.table-wrap", h("table.gps-trips-table",
        h("thead", h("tr", h("th", ""), h("th", "From"), h("th", "To"), h("th", "Bus"), h("th.num", "Stops"))),
        h("tbody", trips.map((t, i) => h("tr", {
          class: selected === i ? "selected" : "", tabindex: "0", dataset: { trip: String(i) },
          title: `${names.get(t.first_stop_id) || t.first_stop_id} to ${names.get(t.last_stop_id) || t.last_stop_id}`,
          on: { click: () => pick(i), keydown: (ev2) => { if (ev2.key === "Enter") pick(i); } },
        },
          h("td", h("span.trip-swatch", { style: `background:${map.TRIP_COLORS[i % map.TRIP_COLORS.length]}` })),
          h("td", clock(t.start)), h("td", clock(t.end)),
          h("td", h("code", t.device)),
          h("td.num", `${t.stops_matched}/${answer.stops}`)))))),
      h("div.btn-row", runsButton(), hideButton()));
  };
  const show = async () => {
    if (asking) return;
    asking = true;
    button.disabled = true;
    clear(out, h("p.hint", `Reading where the buses on route id ${route.route_id} drove on ${date.value}… this can take up to 25 seconds.`));
    try {
      answer = await get(`feeds/${enc(state.feedId)}/routes/${enc(route.route_id)}/gps-trips?date=${enc(date.value)}`);
      trips = answer.trips || [];
      runs = answer.runs || [];
      // nothing to show as trips: show where the buses went at once
      showingRuns = !trips.length && runs.length > 0;
      selected = null;
      draw(drawn().length > 0);
      render();
    } catch (e) {
      trips = []; runs = []; showingRuns = false;
      map.clearRoute("gpsTrips");
      clear(out, h("p.notice.error", e.message));
    } finally {
      asking = false;
      button.disabled = false;
    }
  };
  const button = h("button.btn.secondary.small", { type: "button", id: "gps-trips-show", on: { click: show } }, "Show trips");
  return h("section.section.gps-trips",
    h("h2", "Trips from GPS"),
    h("p.hint", `Where the buses on trips assigned to route id ${route.route_id} drove on a day: each run that passed this route's stops in order, or with Show where the buses went, every run, trips or not. The last ${gps.trips_days} days can be read.`),
    h("div.field-row",
      h("label.field", { for: "gps-trips-date" }, h("span", "Day"), date),
      h("div.btn-row", button)),
    out);
}

// The read-only stage ladder. `rowInfo(row, index)` may give a row a class and
// chips (pending in a draft, position under review).
export function ladder(rows, { onRow, rowInfo } = {}) {
  const stages = groupStages(rows);
  return h("div.ladder", stages.map((st) => h("div.stage",
    h("div.stage-no", { "aria-label": `Stage ${st.stage_no}` }, h("small", "stage"), String(st.stage_no)),
    h("div.stage-body",
      h("p.stage-name", st.stage_name || ""),
      h("ol.stops", st.rows.map(({ row, index }) => {
        const kind = { "NEW STOP": "new", "JUMP STOP": "jump", "ROUTE CORRECTION": "marker" }[row.stop_type] || "";
        const isMarker = row.stop_type === "ROUTE CORRECTION";
        const info = (rowInfo && rowInfo(row, index)) || {};
        const li = h("li.row", { class: `${kind} ${isMarker ? "" : "clickable"} ${info.cls || ""}`, tabindex: isMarker ? null : "0" },
          h("span.node", { "aria-hidden": "true" }),
          h("span.what",
            h("span.name", isMarker ? `Map shaping point: ${row.marker_name || row.marker_id}` : row.stop_name || row.stop_id, info.chips || null),
            h("span.meta", isMarker ? "Bends the map line, not a stop" : `${STOP_TYPE_LABEL[row.stop_type]}, ${row.stop_id}${row.parent_station ? `, station ${row.parent_station}` : ""}`)),
          h("span.seq", String(index + 1)));
        if (!isMarker) {
          const open = () => (onRow ? onRow(row) : (location.hash = `#/stop/${enc(row.stop_id)}`));
          li.addEventListener("click", open);
          li.addEventListener("keydown", (ev) => { if (ev.key === "Enter") open(); });
        }
        return li;
      })),
    ))));
}
