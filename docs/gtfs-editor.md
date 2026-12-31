# GTFS metadata editor

Ops edit a feed in the internal DB — stops, route stop orders, route names and
polylines, stations (stops clubbed under a parent), and since section 16 its
trips, stop times and service calendars. A second person approves; commit applies
the change and every GIMS pod reloads that feed within seconds. Who may work on
which feed is section 15.

```
ops ─VPN─▶ <editor sign-in host>   (Pomerium, your SSO domain)
             ├── /       → GIMS /internal/gtfs-editor/ui/     static dashboard
             └── /api/   → GIMS /internal/gtfs-editor/        JSON API below
                              │ commit = one transaction: apply changes,
                              │ gtfs_feed.version += 1, audit row
                              ▼
                 internal DB: gtfs_feed / gtfs_stop / gtfs_route / gtfs_route_stop
                              │
      GIMS pods poll gtfs_feed.version (5 s) ─┘ └─ nandi nightly build exports the
      and rebuild only the feed that moved         mapping, releases only if version moved
```

Schema: `db/gtfs_editor/0001..0025*.sql` (`0001..0008` applied to master
`mtc_internal_master`; `0006` lets a change's `op` be `merge`, `0007` holds
coordinate reviews, `0008` makes `gtfs_feed.data_source` live and backfills
`chennai_bus` to `'db'` — see section 3's "Feed data source". **Not yet on
master, applied to the local database only:** `0009` lets a change's `entity` be
`feed_config`, `0010` adds `gtfs_change_set.self_approved` and relaxes the
maker-checker CHECK for a set so marked (section 2), `0011` adds the indexes
behind the cleanup context reads (section 9), `0012` adds the nullable
`gtfs_stop.description` (section 11), `0013` adds the webhook and pod cache
state tables (section 12), `0016` adds `gtfs_webhook_settings`, the webhook
policy row that supersedes the dhall config (section 12.5), `0017` adds
`gtfs_route_stop.stop_headsign` and `gtfs_feed.headsign_source`, and gives
`stage_no` / `stage_name` defaults so a feed with no fare stages can have a route
at all ("The headsign" below), `0018` adds per-feed access grants and system
accounts (section 15), `0019` adds patterns, timing profiles, trips, frequencies
and service calendars (section 16), `0020` the MTC sync's system account (section
16.8), `0021` lets a map line come from GPS (section 17), `0022` is the release
button's (section 12.6), `0023` holds every other file and field of the GTFS
reference (section 18), `0024` is where a background import's report waits

(section 18.15), `0025` lets a map line from GPS run as a background job
(section 17.10), `0026` marks a route inactive (section 18.17), `0031` records
what a migration from master brought (section 23). All are safe to
run twice. **`0012`, `0017` and `0023`

(section 18.15), and `0025` adds stages, temporary routes and stops out of use
in one file (sections 19, 20 and 21). All are safe to run twice. **`0012`, `0017` and `0023`

go on a database before the build that reads them:** both the editor and the GIMS loader select those columns, so a DB feed
fails to load (and serves its preprocessed data) on a database without them.
`0024` too, or the dashboard's imports fail; GIMS itself serves without it.
`0025` too, or every map line from GPS fails with a 500. `0026` too, or the
dashboard's route screens fail with `schema_behind`; GIMS serves without it,
every route active. `0031` too, or reading a migration in fails; nothing else
needs it.)

## 1. Data source per feed (GIMS loader)

Which feeds are DB-backed is a **live** setting, `gtfs_feed.data_source`
(`'db'` or `'preprocessed'`), not a fixed list decided at boot — see section
3's "Feed data source" for how it is read and changed. `gtfs_db_feeds` below
is now only a boot-time fallback, for a feed that has no `gtfs_feed` row yet:

```dhall
gtfs_db_feeds = ["chennai_bus"]      -- fallback only; a gtfs_feed row, once it
                                      -- exists, always overrides this list
gtfs_version_poll_seconds = 5        -- also how often the live data_source is polled
```

A DB feed is built from the tables **overlaid on the preprocessed data**, which
still supplies what the editor does not own: each route's trips (ids, directions)
and the example trip's start time, and the `trip_stoptimes/` shards behind
`/trip/{id}`.

For a DB feed, the loader produces exactly what `gtfs_preprocessor.py` would have
produced from a GTFS built out of these tables:

- **stops** — `gtfs_stop` rows that a served route row references, not deleted:
  `id = "{gtfs}:{stop_id}"`, `code`, `name`, `lat`, `lon`,
  `stationId = "{gtfs}:{parent_station}"`, `infoJson` (with `clusterId`),
  `locationType`, `platformCode`, and `description` — **only on a stop that has
  one** (section 11), so a stop without is served exactly as the preprocessed
  load serves it. Station rows (`location_type = 1`) are emitted too.
- **patterns** — one per route that has trips. Stops are the route's *served*
  rows (`stop_type` not in ROUTE CORRECTION / JUMP STOP / HIDDEN STOP) in
  `sequence` order, `stopSequence = i + 1`. Times are the preprocessed example
  trip's own, where the DB calls at the same stops in the same order; where it
  does not, they follow the generator: `arrival = start + 135·i`,
  `departure = arrival + 15` (last stop: `departure = arrival`), `start` being
  the example trip's first arrival ("The timetable" below). `headsign` = the
  row's `stop_headsign`, or what the feed's `headsign_source` falls back to
  ("The headsign" below). `trips` = the preprocessed pattern's trips.
- **routes** — routes with a pattern: `shortName`, `longName`, `mode` (from
  `route_type`), `agencyName` (`gtfs_feed.agency_name`), `color`,
  `encodedPolyline`, `tripCount`, `stopCount`, `startPoint`/`endPoint` from the
  pattern.

**Parity is the acceptance test**: loaded from the seeded tables, every public
static API for a feed must return what the preprocessed load returns.
`scripts/parity_gtfs_db.py` takes `--gtfs-id` once per feed and compares them all
in one run.

### The headsign

A stop headsign has two sources, in this order:

| | |
|---|---|
| `gtfs_route_stop.stop_headsign` | the row's own, GTFS `stop_headsign`. Wins whenever it is set; blank counts as unset. |
| `gtfs_feed.headsign_source` | what a row with none falls back to: `'fare_stage'` synthesises MTC's — the stage number, or `{'fareStageNumber': 'N', 'isStageStop': true}` on a NEW STOP — and `'none'` serves no headsign at all. |

Until `0017` the fare-stage synthesis was the only source, which is MTC bus
semantics: `chennai_bus` is the one feed that has fare stages, and every other
feed serves `headsign: null` today. Seeding one of them into these tables as they
stood would have turned that null into a stage number derived from columns the
feed has no meaning for — a "fare stage 1" on a metro platform, in the rider app,
with nothing upstream that could have produced it.

So `'none'` is the **default** for a feed row, and the `0017` backfill sets
`'fare_stage'` on every feed that existed when it ran. A feed seeded afterwards
therefore keeps serving exactly what it serves today, and `chennai_bus` — whose
rows all have a null `stop_headsign` — still gets the synthesis on every row.
`tests/gtfs_headsign_flow.rs` asserts that against its real rows: every headsign
the loader builds equals the one the pre-`0017` code built from the same row.

`stage_no` and `stage_name` stay NOT NULL and keep their meaning for a fare-stage
feed (an INTERMEDIATE STOP carries the stage it is in — section 6's fare
invariant). A JUMP STOP with no stage of its own stores the stage it is in.
A feed seeded from a zip gets its stages from its headsigns (18.4). For a feed
with `headsign_source = 'none'` they are internal and default to `0` / `''`: nothing public reads either column, and a seeder does not
have to invent fare stages to insert a route.

### The timetable

The editor does not own trip times, so a DB feed carries them over from the
preprocessed example trip — **per route, all of them or none**:

- the DB calls at the same stops in the same order as the example trip: every
  stop keeps its real arrival and departure, so a metro that runs to a timetable
  goes on serving it;
- it does not (the editor has since inserted, moved or dropped a stop): the whole
  route falls back to the generator's spacing. There are no times for a shape
  that never ran, and keeping the ones that still match would put an inserted
  stop *ahead* of the stop before it — a mixed schedule is worse than a synthetic
  one.

This is a no-op for `chennai_bus` by construction: its GTFS is built by
`generate_trips_from_db.py`, whose times are `start + 135·i` with 15 s of dwell,
so the preprocessed data agrees with the formula on all 71,269 of its pattern
stops and both branches produce the same bytes. For any other feed the formula
was never right — it would replace a real timetable with a stop every 135
seconds, which is what `tests/gtfs_headsign_flow.rs` and the `schedule` unit
tests pin down.

One thing a DB feed still cannot carry over shows up in `/example-trip` for a
route with **several** preprocessed patterns: `gtfs_route_stop` holds one stop
order per route, so the feed keeps the longest pattern (the one the route-stop
mapping was already built from) and the example trip becomes that pattern's, not
the first one's. A feed whose routes are 1:1 with patterns is unaffected.

### Seeding a feed that is not chennai_bus

`chennai_bus` was seeded from nandi's own sources. Every other feed arrives
preprocessed in the data image, so the only description of it that exists is what
GIMS is serving: `scripts/chennai-bus/editor/seed_gtfs_feeds.py` in nandi reads
`/cached-data`, `/routes/{gtfs_id}` and each route's `/example-trip` and writes
the SQL. Read it from the **same** GIMS the rows are going into — master and prod
do not serve the same feed list.

What a feed's rows have to be, all of it forced by how GIMS keys its reads:

- **one stop row per stop *code***, carrying the `stop_id` GIMS serves for that
  code today. Codes are what every public read is keyed by; ids are external
  (`SWA|0101`, a hex digest) and minting new ones breaks every caller holding
  one.
- **name and position from the route-stop mapping**, not from the stops map.
  Preprocessed metro data spells a station, its platforms and its entrance gates
  with one code and the stops map keeps whichever was read last, so a code can
  sit there under a gate's name while every route that calls at it says the
  station's. `/stops`, every route-stop read and a route's start and end points
  are built from the mapping, so that is the spelling that has to be stored.
- **a parent row for every `stationId`**, as a station when a served stop already
  answers to that code (the metro case, where GIMS goes on serving the platform)
  and otherwise as a plain unreferenced stop, which anchors `parent_station`
  without adding a station to `/stops` that the feed never served.
- **`stop_headsign` per row** where the feed serves one, and `stop_type`
  NEW STOP everywhere: the other types are MTC fare and shaping rows.

Measured against a local GIMS pair, every route and every stop compared
(`scripts/parity_gtfs_db.py --all-routes --every 1`), this reproduces `kochi_metro`,
`mumbai_metro`, `mumbai_suburban` and `delhi_bus_nammayatri_application_mock`
byte for byte. Three differences survive it, and they are properties of the
tables, not of the seeder:

- **stops no route calls at disappear.** The loader emits stations and stops a
  served row references, so a stop in the preprocessed data that no pattern
  visits is not in a DB feed at all: it stops answering `/stop/{g}/{code}`, and
  it stops being an alternate of the stop it shares a name with
  (`/alternateStops`: 32 of 2,620 stops for `bhubaneshwar_bus`, 24 of 330 for
  `sambalpur_bus`, 222 of 446 for `kolkata_bus`, where half the stops are
  unserved).
- **one agency per feed.** `gtfs_feed.agency_name` covers the whole feed, so a
  feed whose routes name two agencies (`kolkata_bus`: "KolkataBus" and "Moving
  Tech") cannot serve both.
- **platform-level reads on a feed with stations.** `/station-children` answers
  with the platform *ids* under a station, and `/example-trip` names the platform
  its trip called at; one row per code keeps one of those ids, so both change on
  `bangalore_metro`, `chennai_metro`, `delhi_metro`, `chennai_suburban` and
  `kolkata_metro`. `kolkata_metro` cannot be seeded at all as it stands: its
  stops are their own `stationId`, which the schema forbids
  (`parent_station IS DISTINCT FROM stop_id`).

Parity first, flip second: seeding a feed changes nothing until an admin's
`feed_config` change moves its `data_source` to `'db'` (section 3), and a feed
flipped with missing rows serves a broken feed to riders.

Reload: every `gtfs_version_poll_seconds`, `SELECT gtfs_id, version FROM
gtfs_feed WHERE gtfs_id = ANY($db_feeds)`. A feed whose version differs from the
one it was built at is rebuilt and swapped in (`ArcSwap`); others are untouched.
The version is read **before** the feed's rows, so an edit committed mid-load is
picked up on the next tick. A failed reload keeps the old data and retries. A DB
feed that cannot load at boot serves its preprocessed data until a poll succeeds.
A snapshot boot rebuilds DB feeds on top of the snapshot, so a snapshot baked
without the DB never masks committed edits.

### Merged-away stop ids keep answering

A DB feed emits live stops only, so committing a `stop/merge` used to make the
merged-away id 404 everywhere at once - while OTP was still running a GTFS in
which that id is live and handing it to the rider app. That is exactly what
happened on 2026-09-18: `stop/merge 2a25e7a0ed -> bd9b3af7c9` (Adyar Depot) made
`GET /stop/chennai_bus/2a25e7a0ed` and its route-stop mapping answer 404 `Stop
not found`, and `routeServiceability` in the rider app failed with 500
`UNABLE_TO_CALL_NANDI_GET_ROUTE_STOP_MAPPING_BY_STOP_CODE_API`. Anything holding
an id from before a merge - an OTP leg, a saved stop, a deep link, a GTFS-RT
join - hit the same wall.

So the loader also reads the rows a merge leaves behind. Alongside the live
stops it selects the **deleted** `gtfs_stop` rows whose
`provenance->>'merged_into'` is set, and builds an alias map, old code -> the
code of the stop that survived:

- **Chains are followed to the end.** A merged into B, B later into C, gives
  `A -> C` and `B -> C`. However many merges ago an id was retired, it lands on
  what survives today, never on an intermediate stop that is itself gone.
- **Both spellings are keys**: a retired stop's `stop_id` and its `stop_code`,
  because a caller holds whichever the feed served it. The value is always the
  survivor's public code - what the feed serves it under.
- **No alias is built** for a cycle (A into B, B back into A), for a chain whose
  end is deleted with no `merged_into` of its own (nothing survives to answer),
  or for a key that is live under either spelling (a live stop always wins, so a
  reused id is never shadowed). Those ids 404 exactly as they did before.

**The rule**: every public read that turns a stop code into a stop resolves it
through the alias map first - `get_stop`, the route-stop mappings by stop (plain,
`direction`, `allowClusters`), the `getAllStopsByIds` /
`getAllRouteStopMappingsByStopCodes` bulk reads, `station-children`,
`alternateStops`, and both cluster reads (`destinations`, `routes/{from}/{to}`).
`/stop-code/{g}/{provider}` resolves its *answer*, so a static provider mapping
naming a since-merged stop still hands back a live code. The response is the
**survivor's**, `stopCode` included: that is how a caller learns the new id.
Nothing is added to the body.

A single-stop read that was redirected also carries the header
`X-Stop-Alias: <old>=<new>`, so the redirect is observable without diffing the
body, and the redirect is logged at info at most once an hour per `(old, new)`
pair - enough to see which retired ids are still in callers' hands.

**Caveat**: the alias exists only while the deleted row keeps its `merged_into`
provenance. Hard-delete that row, or strip its provenance, and the old id goes
back to 404 - the alias map is derived from those rows on every load, nothing
else remembers the merge.

The map is rebuilt with the feed on **every** reload, so a merge committed in the
editor starts answering within one `gtfs_version_poll_seconds` tick, on the same
poll that brings the merge itself in. A preprocessed feed has no alias map at all
(it has no merges to know about), so reverting a feed out of DB mode returns it
to answering for live codes only, and parity is unaffected:
`scripts/parity_gtfs_db.py` samples codes out of `/stops/{g}`, which are all
live, and a live code is never an alias key.

Cost, measured on the local `chennai_bus` (7,855 served stops): the extra
deleted-row query is **0.6-3.2 ms** against a feed load of ~480-540 ms, and it
finds **0 merged-away stops** in the current seed, so the alias map is empty.
Forced to a worst case - a copy of those stops with 800 rows merged away in one
800-long chain - the query is 1.3-1.7 ms, all 800 aliases resolve to the one
survivor, and the load time does not move.

### A live stop answers its code

A feed with `stops_scope = 'served'` lists only the stops a served row
references. The others are still live, and callers still hold them. When
chennai_bus turned stages on (v202, 2026-11-05), its stage lists called at other
records than its routes' own lists did (VELACHERY B.T, not VELACHERY), so 683
stops OTP's feed still used were suddenly in no served row, and
`GET /stop/chennai_bus/{code}` answered 404 for every leg that named one: 5,168 of
the 5,301 chennai_bus stop 404s in the ten hours the pod logs kept.

So the loader keeps the live stops it does not list as the feed's **unlisted
stops**, by code, and a read of a stop by
its code - `get_stop` and the `getAllStopsByIds` bulk read - falls back to them
after the listed stops, once the alias map has had its say. Nothing else does:
the stop lists, search, nearby and the routing reads see the listed stops alone,
so an unlisted stop is offered nowhere. A stop's route-stop mappings answer with
what stands in for it instead (next section). It is the stop's counterpart of an
inactive route, which answers by its id and is in no list.

The set is rebuilt with the feed on every reload, like the alias map; a feed
reverted to preprocessed data has none; and a listed stop always wins over an
unlisted one sharing its code.

A **station** is listed while any of its platforms is (or a served row names
the station itself), and is unlisted with them otherwise. It used to be listed
regardless, and at v209, 89 of chennai_bus's 2,118 stations had every platform
left out of the stage lists (`stn_CHNS03094`, Chennai Airport Metro, among
them). Each was still in `/stops/{g}`, which is the rider app's station list
(`getStationsByGtfsId`), with nothing under it, and picking one found no route.
Unlisted, it is offered nowhere, `/stop/{g}/{code}` still answers for it, and its
route-stop mappings answer with its platforms' stand-ins (next section). A feed
imported whole (`stops_scope = 'all'`) lists every stop and station, as before.

### An unlisted stop answers a route lookup with its replacement

Answering `/stop/{g}/{code}` was not enough. The rider app asks
`/route-stop-mapping/{g}/stop/{code}` which routes call at a stop - for a saved
journey's legs (`getAllLegsInfo`, through `fetchPossibleRoutes`), for
`routeServiceability` and for `track/stop/{code}/routes` - and for an unlisted
stop that still answered 404, which the app turns into a 500
`UNABLE_TO_CALL_NANDI_GET_ROUTE_STOP_MAPPING_BY_STOP_CODE_API`. On 2026-11-11,
six days after the switch, that was ~34,000 failed requests on chennai_bus in
the first eleven hours of the day, from 727 codes: the stops the stages left
out, and the stations all of whose platforms they left out (`stn_CHNS03094`,
Chennai Airport Metro). OTP stopped handing those out once it was rebuilt; saved
journeys, recent stops and cached station lists did not.

The route that used to call at the old stop now calls at another record for the
same place, and the routes' own lists (`gtfs_route_stop`) still say which route
called where. So, for a feed served from its stages (`use_stages`, `stops_scope =
'served'`), the loader builds a **replacement map**:

- For each own-list row (a served stop type, pattern 1 unless the feed's trips
  are in the tables) naming an unlisted stop on a live route, the route's
  **served** stop nearest the old one stands in for it on that route - within
  **300 m** (`REPLACEMENT_RADIUS_M`). Further away the route no longer calls
  anywhere near it, and nothing stands in.
- A stop's stand-ins are ordered by how many of its routes chose each, then by
  distance, then by code, so every pod answers the same.
- A **station** none of whose platforms is listed gets its platforms' stand-ins.
  A station with any listed platform already answers through it.

The route-stop mappings by stop - plain, `direction`, `allowClusters` (through
its single-stop fallback) and the `getAllRouteStopMappingsByStopCodes` bulk read -
use the map **only for a code with no mapping of its own**, after the alias map:
a stop any route calls at always answers for itself, and a code merged into a
stop the stages left out lands on that stop's stand-ins. The answer is the stand-
ins' own mapping rows - their `stopCode`, `routeCode` and `sequenceNum` - which is
what each caller reads: the route codes, the sequence to order a leg's ends
by, and the stop a bus's ETA is keyed by. The single-stop read carries
`X-Stop-Replaced: <code>=<stand-in>;<stand-in>`, and each replacement is logged
at info at most once an hour per stop. `/stop/{g}/{code}` is unchanged: it still
answers with the stop itself.

On prod chennai_bus at v209: 1,666 unlisted stops, 738 of them named by a live
route's own list; 650 get stand-ins (590 within 150 m; per stop and route the
nearest is a median 67 m away), on 636 distinct served stops. Of the 141 codes
behind 85% of the 2026-11-11 404s, those that get stand-ins carry ~86% of that
volume. The rest have no served stop within 300 m on any of their old routes
(THIRUPORUR B.T, IIT Madras), are junk (`stn_acdb5d530a`, "Dead Kilometer"), or
are in no feed at all, and keep answering 404.

The map is rebuilt with the feed on every reload, so a stage edit moves the
stand-ins on the same poll; a feed reverted to preprocessed data, or one not
served from its stages, has none.

### A station code answers everywhere a stop code does

A feed's stops are grouped into **stations**: a station row has
`location_type = 1` and the places a bus actually calls at are its **platforms**,
each its own stop with `parent_station` set. Callers hold either kind of code -
an OTP leg, a saved stop, a deep link and a map pin are all just a stop code -
and cannot be expected to know which kind they have.

GIMS used to answer some endpoints for a station and quietly nothing for others.
`/route-stop-mapping/{g}/stop/{station}` already fanned out to the platforms, so
the rider app got the routes; `/cluster/{g}/destinations/{station}` walked from
the station itself, which no trip calls at, and returned `[]`. The screen showed
routes with no ETAs and no vehicles, and nothing said why - the code was not
wrong, it was the wrong *kind* of code for that endpoint.

So the loader also builds a **station map** beside the alias map: station code ->
its platforms' codes, sorted. Only a code that is itself a `location_type = 1`
row is a key, and a platform that shares its station's code is not listed under
it.

**The rule, per endpoint.** This is what every stop-keyed endpoint does with each
kind of code, on a DB feed that has stations. "unchanged" means byte-identical to
before this section existed.

| endpoint | platform or plain code | station code, before | station code, now | unknown code |
| --- | --- | --- | --- | --- |
| `GET /stop/{g}/{c}` | the stop | the **station row** | unchanged - the station row | 404 |
| `POST /getAllStopsByIds` | the stops | the station row | unchanged - the station row | omitted |
| `GET /route-stop-mapping/{g}/stop/{c}` | its own rows | the platforms' rows, in `HashSet` order | the same rows, in sorted platform order, `X-Stop-Expanded` | 404 |
| `GET …/stop/{c}?direction=` | as above | as above | as above | 404 |
| `GET …/stop/{c}?allowClusters=true` | one row per route over the stop's cluster | **fell through to the plain fan-out**: no cluster widening, no per-route dedup | one row per route over the union of the platforms' clusters, `X-Stop-Expanded` | 404 |
| `POST /getAllRouteStopMappingsByStopCodes` | its rows | the platforms' rows | the same, sorted; a station and its own platform in one request still de-duplicate | omitted |
| `GET /cluster/{g}/destinations/{c}` | destinations downstream of its cluster | **`[]`** | the union over the platforms' clusters, deduplicated per destination cluster, `X-Stop-Expanded` | `[]` |
| `GET /cluster/{g}/routes/{from}/{to}` | direct routes between the two clusters | **`[]`** | either end widens from its platforms' clusters, `X-Stop-Expanded` | `[]` |
| `GET /station-children/{g}/{c}` | `[]` | its platforms, in `HashSet` order | its platforms, **sorted** | `[]` |
| `GET /alternateStops/{g}/{c}` | stops with the same normalised name | same-name stops | unchanged - deliberately | `[]` |
| `GET /stop-code/{g}/{provider}` | the mapped code | n/a | unchanged | 404 |

Each row a station answers with keeps **its own platform's `stopCode`** - the
code a bus calls at, which is what an ETA or a GTFS-RT vehicle join is keyed on.
No response gains a field and no field is renamed. Where a station was expanded
the response carries `X-Stop-Expanded: <station>=<n platforms>`, in the style of
`X-Stop-Alias`, and the expansion is logged at info at most once an hour per
station.

**Left alone, on purpose:**

- `/stop` and `getAllStopsByIds` **must** keep returning the station row.
  Substituting a platform would silently change what a saved stop or a deep link
  means, and a caller asking for a station is asking about the place.
- `/alternateStops` groups by normalised stop *name*, not by geometry or
  parentage. A station and its platforms share a name, so a station code already
  lists the platforms and a platform already lists its station; nothing about
  stations makes that answer better or worse, and widening it would change what a
  plain code returns too.
- A **station with no live platforms** is not expanded. Its route-stop mapping
  still 404s rather than becoming an empty `200`: "nothing is under this station"
  is not "this station has no service", and turning the first into the second is
  the failure this section exists to remove.
- `/stop-code/{g}/{provider}` maps a provider's own code to a GIMS one. Provider
  mappings name the stops a provider knows, never a station GIMS invented.

**Composing with the merge aliases.** A code is resolved through the alias map
first and the station map second, and only that order works: an alias always
names a *live* stop, and only a live stop can be a station. So a retired station
code expands to the **survivor's** platforms, and a platform merged away under a
station answers as the platform that survived it - not as the whole station,
which would widen the answer behind the caller's back. A station whose platform
was merged away lists only what is live, on the same poll that brings the merge
in. (The editor refuses `stop/merge` on a station - `stop_is_station`, "only
stops are merged". A retired *station* code comes from `station/merge`, section
5's "Merging duplicate stations", which writes the same `merged_into` provenance;
the alias map is built from those rows whatever wrote them.)

**A preprocessed feed has no station map at all.** Its stops carry `stationId`
(metro platforms point at their station) but no row is `location_type = 1`, so
nothing is a key and no read on it can expand. Reverting a feed out of DB mode
drops its entry, exactly as it drops the alias map. The one visible change on a
preprocessed feed is that `/station-children` is now **sorted**: it was answered
straight out of a `HashSet`, and Rust seeds its hasher per process, so two pods -
or the same pod after a restart - already returned the same codes in a different
order. Verified by running `origin/main` twice against the same data: the two
processes disagreed on the order for every station asked for.

Cost, measured on a local copy of `chennai_bus` with the station layer applied
(10,113 served stops, of which 2,258 are station rows standing over 5,433
platforms), against the same binary without the map: the per-feed rebuild the
version poll runs is **10,716 ms median without the map and 10,784 ms with it**
(4 reloads each, 10,407-11,338 against 10,455-11,384) - the ranges overlap and
the difference is inside the noise of a rebuild that size. The map itself adds
**264 KB** to the served data (`children_bytes` 355,173 -> 625,435, of ~42 MB
accounted). Boot is likewise unmoved: the same feed's DB load measured
1,669-2,019 ms either way over three boots each. `chennai_bus` as it stands has
no station rows, so its map is empty and none of its numbers move at all. The map
is built once per feed load and rebuilt on the version poll, like the alias map;
a request costs one hash lookup.

`/version/{gtfs_id}` for a DB feed is sha256 of the routes hash plus
`gtfs_feed.version`, so an edit to stops or stop order - invisible to the routes
hash - still moves it. It therefore differs from the preprocessed value for the
same data.

Acceptance: `scripts/parity_gtfs_db.py` compares two GIMS instances, one with the
feed in `gtfs_db_feeds` and one without.

## 2. Access

- **Pomerium** fronts the dashboard and API, and passes `X-Pomerium-Jwt-Assertion`.
  GIMS verifies it on every editor request: ES256 signature against the JWKS at
  your Pomerium's `/.well-known/pomerium/jwks.json` (`gtfs_editor_pomerium_jwks_url`
  in config; cached, refreshed on unknown `kid`), `aud` = the dashboard host
  (`gtfs_editor_audience`), `exp`/`nbf`. The
  email comes from the token — never from a header the client can set. The editor
  API therefore rejects requests that did not come through Pomerium, including any
  that reach GIMS via the public `/gtfs-inmemory/` virtual service. Every other
  GIMS API stays open.
- **Pomerium route**: `from: <editor sign-in host>` → the GIMS service, same
  paths (no prefix rewrite), `pass_identity_headers: true`.
  On that host, `GET /` redirects to `/internal/gtfs-editor/ui/`; GIMS recognises
  the host from `X-Forwarded-Host` (or `Host` with `preserve_host_header: true`),
  so `/` on any other host is untouched.
- **Users** must exist in `gtfs_editor_user` with `status = active`. Emails in
  config `gtfs_editor_bootstrap_admins` are created as admins on first sight.
- **2FA (TOTP, RFC 6238, SHA-1, 6 digits, 30 s, ±1 step).** The secret is
  encrypted with AES-256-GCM using `gtfs_editor_totp_key` (from the secrets dhall)
  and stored in `totp_secret_enc`. A code whose step is ≤ `totp_last_step` is
  rejected (no replay). 5 failed codes in 10 minutes (since the last successful
  sign-in) lock sign-in for 10 minutes; failures are counted in the audit log, so
  the limit holds across pods (index `0004_audit_lockout_index.sql`).
- **Session**: after a valid code, a random 32-byte token in cookie
  `gtfs_editor_session` (HttpOnly, Secure, SameSite=Strict, Path=/, 12 h); only its
  sha256 is stored. A request needs a valid Pomerium JWT **and** a session whose
  user has the JWT's email.
- **Mutations** also require header `X-Requested-With: gtfs-editor`.
- **Roles are ordered** `viewer < editor < approver < admin`; each includes the
  ones below (an approver can also edit). `viewer` reads · `editor` drafts and
  submits · `approver` approves, rejects and commits — **never a set they
  submitted, neither approve nor commit** · `admin` everything plus users, the
  feed's data source (a `feed_config` change, section 3), and the override below.
  **Since section 15 an admin is the only global role:** `viewer` / `editor` /
  `approver` are held per feed, through a grant an admin gives.
- **Admin self-approval (the one exception to maker-checker).** An admin may
  approve a set they submitted by saying so: `POST /change-sets/{id}/approve`
  with `{self_approve: true}`. Without the flag the admin gets the same 403
  `own_change_set` as anyone, so it never happens by accident;
  `details.can_self_approve` tells the dashboard whether the override is open to
  the caller. The set is marked `self_approved`, the same admin may then commit
  it (the override covers approve **and** commit), and the audit log records it
  as `change_set_self_approved` — never as `change_set_approved` — with the
  later `change_set_committed` carrying `self_approved: true`. The dashboard
  shows a "self-approved" badge on the draft and its list row, and the history
  row stands out. Nobody but an admin has it, and there is no such override for
  reject.
- Logs never contain the JWT, cookie, TOTP code or secret (the request-header
  logger redacts `x-pomerium-jwt-assertion`, `cookie`, `set-cookie`, `token`,
  `authorization`).
- **Local development**: `scripts/dev_pomerium_proxy.mjs` stands in for Pomerium
  (signs a JWT for a chosen email, writes its JWKS for a `file://` URL). It is a
  dev tool and must never be deployed. `editor-ui/dev/ui_e2e.mjs` drives the real
  dashboard through it against a local GIMS.

## 3. API — `/internal/gtfs-editor`

JSON everywhere. Errors: `{"error": {"code": "...", "message": "...", "details": {...}}}`
with HTTP 400 validation · 401 no/invalid identity or session · 403 role or
account · 404 · 409 conflict or wrong status · 429 locked · 503 `try_again`
(a transaction lost a lock-order race with another change to the feed three
times running; nothing was applied — send the same request again; see "Commit"
below). Every list is
`{items, next_cursor}`; paged lists take `limit` (default 50, max 500) and
`cursor`, and `next_cursor` is null on the last page.

### Sign-in errors the dashboard acts on

| status | code | meaning |
|---|---|---|
| 401 | `no_sso_identity` | no valid Pomerium assertion; `details.reason` is `jwt_missing`, `jwt_expired`, `jwt_wrong_audience`, `jwt_bad_signature`, … |
| 403 | `not_registered` | the SSO email has no editor account |
| 403 | `account_disabled` | the account is turned off |
| 401 | `totp_enrollment_required` | set up the authenticator first |
| 401 | `session_required` | enter a code (no session, or it ended) |
| 401 | `invalid_code` | wrong code; `details.attempts_left` before the lock |
| 401 | `code_reused` | that code's step was already used; `details.attempts_left` |
| 429 | `locked` | too many wrong codes; `details.retry_after_seconds` |
| 503 | `try_again` | any editor write or draft replay: the transaction hit a deadlock or serialization failure on every one of its 3 retries; nothing was applied — repeat the request (section 3, "Commit") |

### Auth

| method | path | body → response |
|---|---|---|
| GET | `/auth/me` | → `{user_id, email, display_name, role, status, totp_enabled, session: bool, sign_in_locked_seconds, environment}` (needs only the Pomerium JWT); `environment` is `master` or `prod`, the side of a migration this editor is (section 23) |
| GET | `/map-tiles` | anyone signed in → `{default: "osm" \| "google", google: {key, script_url, language, region} \| null, google_error}` — the dashboard's base map (section 30): the Maps JavaScript API's key and loader when Google is configured. GIMS calls nothing |
| POST | `/auth/totp/enroll` | → `{otpauth_uri, secret_base32}` — only while `totp_enabled = false` |
| POST | `/auth/totp/confirm` | `{code}` → `{totp_enabled: true, expires_at}` and starts a session |
| POST | `/auth/session` | `{code}` → sets cookie, `{expires_at}` |
| DELETE | `/auth/session` | → 204 |

### Live data (reads)

| method | path | notes |
|---|---|---|
| GET | `/feeds` | `{items: [{gtfs_id, display_name, version, data_source, released_version, released_at, updated_at}], next_cursor: null}` |
| GET | `/feeds/{g}/stops?q=&bbox=minLat,minLon,maxLat,maxLon&station=&limit=&cursor=` | `q` trigram on name, exact on id/code. `station=true` lists stations only; `station=<id>` lists that station's platforms. Item: the stop row (`stop_id, stop_code, name, lat, lon, location_type, parent_station, platform_code, description, cluster_id, regional_name, hindi_name, info_json, position_source, provenance, deleted, row_version, updated_at, updated_by`) + `route_count` + `platform_count` (a station's live platforms; 0 for a stop — section 11) |
| GET | `/feeds/{g}/stops/{stop_id}` | the stop row + `route_count` + `platform_count` + `routes: [{route_id, short_name, long_name, sequence, stop_type, stage_no}]` + `children` (a station's platforms, each with `route_count`) + `nearby` (≤ 60 m, nearest first, each with `distance_m` and `route_count`) + `parent` (the station row, or null) |
| GET | `/feeds/{g}/routes?q=&active=&limit=&cursor=&change_set=` | route row without the polyline + `has_polyline`, `stop_count` (served rows of stop order 1), `pattern_count` (its stop orders), `trip_count` (the editor's trip tables), `served` (what GIMS serves passengers, section 35). With `change_set`, the routes as that draft makes them (section 34) |
| GET | `/feeds/{g}/routes:export?route_ids=&action=&change_set=` | viewer+ → a zip of the CSV files the bulk import reads (`routes.csv`, `route_stops.csv` or `route_stages.csv`, `timing_profiles.csv`, `services.csv`, `route_trips.csv`, `README.txt`) for routes `route_ids` (a comma list; none: every live route), every row saying `action` `add` (the default) or `update`. `POST` the same path with `{route_ids?: [...], action?}` for more ids than an address holds. Section 34 |
| GET | `/feeds/{g}/routes/{route_id}` | route row (`route_id, short_name, long_name, route_type, agency_id, color, text_color, encoded_polyline, polyline_source, service_type, provenance, deleted, row_version, …`) + `stop_count` + `rows_hash` + `served` (section 35) + `rows: [{sequence, stop_id, stop_name, lat, lon, stop_deleted, parent_station, stop_type, stage_no, stage_name, marker_id, marker_name, marker_lat, marker_lon, stop_name_override, provider_id}]`. `stop_name` is the route's own spelling when it has one (`stop_name_override`), else the stop's name |
| POST | `/feeds/{g}/routes/{route_id}/polyline:osrm?change_set=` | `{route_id, encoded_polyline, polyline_source: "osrm", waypoints, distance_m, saved: false}` — a proposal through the served stops and markers (of the draft, with `change_set`); not saved, add it as a `route` change. Asked of OSRM in chunks of at most 25 waypoints; a failure is 502 `osrm_failed` saying why and where (section 17.5) |
| POST | `/feeds/{g}/routes/{route_id}/polyline:gps?change_set=` | `{route_id, encoded_polyline, polyline_source: "gps", saved: false, evidence}` — the path this route's buses drove over the last 7 days, snapped to roads (section 17); not saved, add it as a `route` change |
| POST | `/feeds/{g}/polyline:road` | body `{points: [{lat, lon}, ...]}`, 2 to 25 points in order → `{encoded_polyline, points, distance_m}` — a road route through exactly those points, for a stretch of a line edited by hand (section 28); nothing read from the feed, nothing saved. Editor role. One OSRM request; a failure is 502 `osrm_failed` naming the point ("point 2 you placed"), no OSRM 503 `osrm_unavailable` |
| POST | `/feeds/{g}/polyline:snap` | body `{encoded_polyline}` (at most 20,000 points and 300 km) → `{encoded_polyline, quality: "osrm" \| "partial" \| "none", matched_share, kept_as_drawn, error}` — the line fitted to the roads it follows by OSRM's map matching (section 31); what OSRM cannot match, or would move onto another road more than 40 m away, stays as drawn. Nothing read or saved. Editor role; 400 `invalid_polyline`, 503 `osrm_unavailable` |
| GET | `/feeds/{g}/routes/{route_id}/gps-trips?date=` | `{route_id, route_number, date, stops, trips: [{device, start, end, stops_matched, first_stop_id, last_stop_id, encoded_polyline}], runs: [{device, start, end, trips, stops_passed: [{n, stop_id}], encoded_polyline}], evidence}` — the trips the buses made along the route on one day, from their GPS, and every run of theirs, trip or not (section 17.8); viewer |
| GET | `/feeds/{g}/stops/{stop_id}/context`, `/feeds/{g}/routes/{route_id}/context` | what is known about a stop or a route for cleanup: detours, coordinate reviews, same-named stops, its audit rows, the open drafts touching it — section 9 |
| GET | `/feeds/{g}/audit?change_set=&limit=&cursor=` | newest first: `{audit_id, at, actor, actor_email, action, gtfs_id, change_set_id, detail}` |

Audit actions: `seed`, `release`, `user_bootstrapped`, `user_created`,
`user_updated`, `user_totp_reset`, `totp_enroll_started`, `totp_confirmed`,
`totp_failed`, `session_created`, `change_set_created`, `change_added`,
`change_updated`, `change_removed`, `change_set_submitted`, `change_set_approved`,
`change_set_self_approved` (an admin approved a set they submitted, section 2:
`{submitted_by, submitted_by_email, comment}`), `change_set_rejected`,
`change_set_reopened`, `change_set_discarded`, `route_cloned` (section 34: `{from, to,
change_ids, copied, left_out}`), `change_set_committed` (detail
`{feed_version, changes, applied, self_approved}`), `node_rolled_back` (section
26: `{change_id, node, to_change_id, to_change_set_id, to_feed_version, side,
fields, not_restored}`), and from
sections 5 and 6: `bulk_imported` (`{kind, rows, changes, first_change_id,
last_change_id}`), `stop_merged` (one per merge at commit: `{change_id, from, into,
routes, rows, keep_name, keep_position}`), `station_merged` (one per station merge
at commit: `{change_id, from, into, platforms_moved, keep_name, keep_position}`),
`station_proposal_approved`,
`station_proposal_rejected`, `station_proposal_reopened`,
`station_proposal_returned` (`detail.reason` is `change_removed` or
`change_set_discarded`) and `station_proposal_committed`. Approving an area
writes one `station_proposal_approved` per station (`detail.bulk = true`). nandi's
scripts write `seed`, `release` and `station_proposals_built` (`{batch, proposals,
platforms, diameter_m, base_version}`). Coordinate reviews (section 8) write
`position_review_moved`, `position_review_split`, `position_review_merged`
(section 8.2), `position_review_confirmed`, `position_review_reopened`,
`position_review_returned` and `position_review_committed`, nandi's loader
`position_reviews_loaded`, and nandi's `editor/autofix_same_name.py`
`position_reviews_autofix_planned` (`{tool, reviews, fits_m, off_route_m, merge,
move, choose, none}`) when it stores its candidates on the reviews (section 8.2).
Committing a `feed_config` change ("Feed data source"
below) writes `feed_data_source_changed`, detail `{gtfs_id, from, to, change_id,
change_set_id}`. Saving the webhook policy (section 12.5) writes
`webhook_settings_updated`, detail `{from: {enabled, allowed_hosts, source}, to:
{enabled, allowed_hosts}}`, with no `gtfs_id`: the policy is the deployment's,
not a feed's. The dashboard's history has words for every one of these
(`ACTION_LABEL` in `editor-ui/js/admin.js`; `dev/ui_e2e.mjs` checks each action in
the database has a label).

### Feed data source

Whether GIMS serves a feed from these tables or from its preprocessed data —
section 1's `gtfs_feed.data_source`. **Nothing writes it directly.** It is
changed like everything else in this document: a `feed_config` / `update` change
in a draft (the change table below), submitted, approved by someone else and
committed. Every GIMS pod picks the committed value up on its next
`gtfs_version_poll_seconds` poll (default 5 s) — no restart.

| method | path | body → response |
|---|---|---|
| GET | `/feeds/{g}/config` | viewer+ → `{gtfs_id, data_source: "db"\|"preprocessed", version, pending: [{change_set_id, change_set_title, status, change_id, data_source}]}` — `data_source` is the raw `gtfs_feed.data_source` value, the vocabulary of `/feeds`; `pending` lists the `feed_config` changes of the feed's open change sets (`draft`, `submitted`, `approved`), latest-edited set first. 404 `feed_not_found` if `g` has no `gtfs_feed` row at all |

`POST /feeds/{g}/config`, which used to switch the data source at once, is
**removed** (404 `endpoint_not_found`, as for any unknown path). The dashboard's
Feed settings page adds the change through `POST /change-sets/{id}/changes`.

Settled while implementing:

- The change: `{entity: "feed_config", op: "update", entity_key: <gtfs_id>,
  after: {data_source}}`. **Admin only** to add or edit (403 `role_required`
  otherwise, whoever's draft it is); anyone who may edit the draft may remove it.
  Submitting, approving and committing a set that carries one follow the normal
  rules — editor+ submits, approver+ approves and commits, never the submitter
  (unless section 2's admin override is used). The admin's say is in drafting it.
- Refused when added or edited, 400 `invalid_change`: a value other than `db` /
  `preprocessed`, or any other field in `after` (`details.code =
  "invalid_data_source"`); an `entity_key` that is not the change set's feed
  (`details.code = "feed_mismatch"`); any `op` but `update`.
- `before` is the read shape `{gtfs_id, data_source, version}` at the time the
  change was added. **`base_row_version` does not carry the base** (it stays
  `null`): the only version a feed has moves with every commit, so a change based
  on it would conflict with every unrelated commit. The base is
  `before.data_source`: if the live value at submit or commit differs, that is 409
  `change_set_conflicts` with the usual conflict entry (`entity: "feed_config"`,
  `entity_key` the feed, `reason: "changed"`, `expected` / `actual` the two
  values, "The data source of feed … was changed by another commit …") — also when
  the live value already is what the change wants.
- A change to the value the feed already has is the validation **warning**
  `data_source_unchanged`; it does not block submit, and at commit it switches and
  audits nothing. Earlier changes of the same draft count as applied, so of two
  switches to `db` in one draft the second is the warning.
- Commit applies it inside the commit transaction (`UPDATE gtfs_feed SET
  data_source`); the commit's own `version = version + 1` is the only bump.
  `feed_data_source_changed` is written at commit (actor: whoever commits), one
  row per change that switched something; drafting it writes the usual
  `change_added`.
- A draft's route preview and every other draft read ignore the change; `GET
  /change-sets/{id}` shows it with its `before` / `after` like any other.
- A change set needs a `gtfs_feed` row to exist (`POST /feeds/{g}/change-sets` is
  404 `feed_not_found` without one), so the old "first switch creates the row" is
  gone: a feed's row is created by nandi's seed, never by the dashboard.

### Drafts

| method | path | body / rule |
|---|---|---|
| GET | `/feeds/{g}/change-sets?status=` | `status` may be a comma list (`draft,submitted,approved`) |
| POST | `/feeds/{g}/change-sets` | `{title, description?}` → 201 draft, `base_version` = current feed version |
| GET | `/change-sets/{id}` | the set (`change_set_id, gtfs_id, title, description, status, created_by(_email), submitted_by(_email), reviewed_by(_email), committed_by(_email), *_at, review_comment, self_approved, base_version, committed_version, change_count` — the list items carry the same fields) + `changes` + `validation: [{change_id, level: error\|warning, code, message}]` + `conflicts: [{change_id, entity, entity_key, reason, expected, actual, message}]` + `can_submit` + `stop_names` (`{stop_id: name}` for every stop a `route_stops` change references) |
| POST | `/change-sets/{id}/changes` | append one change (below); draft only; editor+ → 201 the set, plus `change_id` |
| PUT | `/change-sets/{id}/changes/{change_id}` | `{after, base_row_version?}` replaces a change's `after` → the set |
| DELETE | `/change-sets/{id}/changes/{change_id}` | → the set |
| GET | `/change-sets/{id}/preview/routes/{route_id}` | the route detail (same shape as above) with the draft applied, plus `validation` and `conflicts` |
| POST | `/change-sets/{id}/submit` | draft → submitted; 400 `validation_failed` with errors, 409 `change_set_conflicts` |
| POST | `/change-sets/{id}/reopen` | submitted/rejected/approved → draft; its creator, its submitter, or an admin. Clears `self_approved` |
| POST | `/change-sets/{id}/approve` | `{comment?, self_approve?: bool}` submitted → approved; approver+, 403 `own_change_set` for the submitter (`details.can_self_approve`) — **unless** the submitter is an admin and sends `self_approve: true` (section 2), which approves it, marks it `self_approved` and audits `change_set_self_approved` |
| POST | `/change-sets/{id}/reject` | `{comment}` (required) submitted → rejected; approver+, 403 `own_change_set` for the submitter, no override |
| POST | `/change-sets/{id}/commit` | approved → committed; approver+, 403 `own_change_set` for the submitter — unless the set is `self_approved` and they are (still) an admin; see below |
| POST | `/change-sets/{id}/discard` | not committed/discarded → discarded; its creator or an admin |
| POST | `/feeds/{g}/change-sets/submit` | `{change_set_ids: [..]}` — several drafts of feed `g` submitted in one call and one transaction; editor+ on the feed. Each follows `/submit`'s rules. → `{submitted: [id], failed: [{change_set_id, stage: "submit", approved: false, error: {code, message, details}}]}`: a draft that cannot be submitted is rolled back to its own savepoint and reported, and the rest are submitted. At most 100 ids, duplicates dropped; none is 400 `no_change_sets`; a set of another feed fails as `change_set_not_found` |
| POST | `/feeds/{g}/change-sets/approve` | `{change_set_ids: [..], comment?, self_approve?: bool}` — several submitted sets of feed `g` approved in one call and one transaction; approver+ on the feed. Each follows `/approve`'s rules (`self_approve` covers only the sets the caller submitted). → `{approved: [id], failed: [{change_set_id, stage: "approve", approved: false, error: {code, message, details}}]}`: a set that cannot be approved is reported and the rest are. At most 100 ids, duplicates dropped; none is 400 `no_change_sets`; a set of another feed fails as `change_set_not_found` |
| POST | `/feeds/{g}/routes/{route_id}:clone?change_set=` | `{route_id, short_name?, long_name?}` → 201 `{route_id, from_route_id, change_ids, copied, left_out, change_set}`: a new route made from this one as the draft has it, added to the draft as the changes that build it; editor+. Section 34 |
| POST | `/feeds/{g}/change-sets/commit` | `{change_set_ids: [..], approve?: bool, self_approve?: bool}` — several sets committed in **one transaction as one feed version**: pods reload once and every webhook (`feed_committed`, `feed_in_sync`: the Jenkins build) fires once, however many sets go live. Applied in the order given, each on top of the ones before, with `/commit`'s checks; with `approve` submitted sets are approved first in the same transaction. → `{committed: [id], failed: [{change_set_id, stage: "approve"\|"commit", approved, error}], feed_version}`: a failed set is rolled back alone and the rest go live; one approved but then not committed (`approved: true`) stays approved. `feed_version` is null, and the version does not move, when nothing committed. A serialization failure retries the whole batch |

Editing a set that is not a draft is 409 `change_set_not_draft`.

Settled while implementing (self-approval):

- `self_approve: true` on **someone else's** set is an ordinary approval: the flag
  is ignored, the set is not marked, the audit row is `change_set_approved`.
- A non-admin sending `self_approve: true` on their own set is 403
  `own_change_set` with `details.can_self_approve: false`; an admin without the
  flag (or with `false`) the same with `true`. Reject and commit refusals carry
  `can_self_approve: false`: the override is asked for on approve only.
- The body of approve is optional, and a body that does not parse counts as none —
  so a malformed `self_approve` (`"yes"`) is never the override: 403.
- Commit of an own set that someone **else** approved stays 403 for its submitter,
  admin or not: the override is the explicit approval, not the role. An admin
  demoted after self-approving can no longer commit it.
- `self_approved` is cleared by reopen and by submit, and stays on the set once
  committed. The table enforces it (`0010`): the submitter may be the reviewer
  only on a `self_approved` set, and only such a set may be so marked.

A change is `{entity, op, entity_key, after, base_row_version?}`. Its `before` is
a snapshot in read shape: the stop or route row; for a station, the row plus
`member_stop_ids`; for `route_stops`, the route detail's `rows` list. A merge's
`before` is both sides and what moves - `{from, into, affected}` for a stop,
`{from, into, moving_platforms}` for a station (section 5).

| entity / op | `after` | validation |
|---|---|---|
| `stop` / `update` | any of `name, lat, lon, platform_code, description, cluster_id, regional_name, hindi_name` | lat/lon together and in range; a move > 500 m is a **warning**; `platform_code` ≤ 120 and `description` ≤ 500 characters (section 11) |
| `stop` / `create` | `{stop_id, name, lat, lon, stop_code?, platform_code?, description?, cluster_id?, regional_name?, hindi_name?}` | `entity_key` = `stop_id`; id unused; ids are 1–64 of `A–Z a–z 0–9 _ - .` (no `:` — GIMS splits ids on it) |
| `stop` / `delete` | `null` | error if any route row still uses it |
| `route` / `update` | any of `short_name, long_name, color, text_color, encoded_polyline, polyline_source` | colour `#RRGGBB`; polyline decodes to ≥ 2 points; `polyline_source` is `osrm`, `gps`, `manual` or `imported` |
| `route_stops` / `replace` | `{rows: [...], base_rows_hash}` — the whole ordered list | see below |
| `station` / `create` | `{station_id, name, lat, lon, description?, member_stop_ids: [...]}` | `entity_key` = `station_id`; at least two members (`too_few_members`, refused when added: 400 `invalid_change`); members exist, are location_type 0, have no other parent |
| `station` / `update` | `{name?, lat?, lon?, description?, member_stop_ids?}` | same; members, when sent, are at least two (to ungroup a station, delete it); a station has no `platform_code` of its own |
| `station` / `delete` | `null` | clears members' `parent_station` |
| `feed_config` / `update` | `{data_source: "db"\|"preprocessed"}` | **admin only**; `entity_key` = the change set's feed; see "Feed data source" above |

A `route_stops` row is `{stop_id, stop_type, stage_no, stage_name, marker_id?,
marker_name?, marker_lat?, marker_lon?, stop_name_override?, provider_id?}` —
nothing else (unknown fields are refused). Send `stop_name_override` and
`provider_id` back as the route detail gave them; a row without `provider_id`
takes the route's usual one. The per-row `provenance` of the cleanup is kept for
every row that is the same stop (or marker) at the same position. Rules: stop ids
exist and are not stations; the first served row is a NEW STOP; every
INTERMEDIATE STOP carries the `stage_no` and `stage_name` of the stage it is in;
stage numbers never decrease; no stop twice in a row; ROUTE CORRECTION rows have a
marker position and no stop id. A stage opens at a NEW STOP and at a JUMP STOP
with a stage of its own. A JUMP STOP is a fare stage the bus passes without
stopping, and its stage number is optional. With a number above the open stage,
it opens that stage, and the INTERMEDIATE STOPs after it carry it (as MTC's
route 10 does after MOOTAKARAN CHAVADI). With no stage of its own, it carries
the open stage's number and name, the way an INTERMEDIATE STOP does. One with
the open stage's number but another name is `fare_stage_mismatch`. The
dashboard's stage field on a jump stop may be left empty, and then fills in the
stage it is in. **Only problems the edit introduces block it**: a
problem the live route already had is reported as a warning ("already present
before this edit"), matched by code and stop, counted.

A stop list that breaks only a fare or order rule (`fare_stage_mismatch`,
`first_stop_not_stage`, `intermediate_before_stage`, `stage_decreases`,
`stage_name_missing`, `stop_repeated`, `too_few_stops`, `route_empty`) still
applies in the draft: the preview and every later change in the set see the rows
as drafted, so the dashboard reopens what the person drafted, and the errors
block submit and commit. A stop that does not exist, is deleted or is a station,
or a row the table refuses, does not apply; the preview then shows the route
without that change.

**Commit** — one transaction: the feed's advisory lock (below), then `SELECT …
FROM gtfs_feed WHERE gtfs_id = $g FOR UPDATE`; for each change in `position`
order check the target's current `row_version` (stop, route), `rows_hash`
(route_stops) or `data_source` (feed_config) against the change's base — any
mismatch aborts with 409 `change_set_conflicts` and `details.conflicts`; apply;
re-run validation on the result; `version = version + 1`; set
`committed_version`; audit. Nothing is applied if anything fails.

**Every replay of a feed's drafts is serialised on one advisory transaction
lock** — `SELECT pg_advisory_xact_lock(hashtext('gtfs_editor:' || $g))`, taken
first thing by every transaction that replays or writes a draft of feed `g`: the
commit, submit's validation, `GET /change-sets/{id}` and the route preview
(both replay the draft with real UPDATEs that are rolled back), add / PUT /
DELETE change, bulk import (dry run included), a coordinate review's move, split
and merge and its what-if merge. A commit and a concurrent add therefore queue,
one after the other, instead of taking the same live rows in different orders
and deadlocking. Reads that do not replay (stops, routes, lists, audit, context)
never take it.

Settled while implementing (the feed lock, 2026-09-18):

- Why: while a script was adding ~560 `route_stops/replace` changes to one
  draft — each add's response replays the whole draft — a person committed
  another draft of 13 stop moves and merges on the same feed. Postgres killed
  two of the commit's statements with `deadlock detected` (SQLSTATE 40P01), and
  the commit answered 400 `validation_failed` with the per-change finding
  `{"code": "database_rejected", "message": "deadlock detected"}` — a transient
  lock-order collision reported as if the changes were wrong. Retrying later
  worked.
- The lock is `src/editor/feed_lock.rs`'s `lock_feed` (by feed) and
  `lock_feed_of_set` (by change set: reads the set's feed without a lock, then
  locks the feed — so a transaction never holds a row while it waits for the
  feed). It is taken before the first row lock of the transaction; the commit's
  order is feed lock, feed row, set row. Held only to the end of the
  transaction; nothing to release, nothing to leak.
- A deadlock (40P01) or serialization failure (40001) anywhere in one of these
  transactions is **never a finding**: `evaluate` propagates it out of the
  change's savepoint instead of writing `database_rejected`, and every
  `sqlx::Error` with either code becomes 503 `try_again`. The transaction is
  retried whole up to 3 times, after 50 / 150 / 400 ms, before that 503 reaches
  the caller. Each retried unit is exactly one transaction (a commit is one
  transaction; an add's response is a second, retried on its own), so a retry
  never applies anything twice. `database_rejected` stays what it was for a
  genuine refusal (a constraint, a bad value).
- Cost, measured locally: the lock statement itself 0.3 ms and the set's feed
  lookup 0.4 ms (psql `\timing`); a 5,000-row `stop_updates` dry run 274–283 ms
  before and 290–304 ms after (run to run noise on the same machine is of that
  order); one add to a draft of 16 stop-list changes 50 ms before, 48–51 ms
  after. Under a concurrent commit an add averaged 93 ms before (1.09 s worst,
  the deadlock timeout) and 67 ms after (113 ms worst); the commit itself 439 ms
  before (1.08 s worst) and 46 ms after. `tests/editor_feed_lock_flow.rs` runs
  30 commits against 300 concurrent adds and removals and found 12 deadlock
  findings before the lock, none after.
- The dashboard treats 503 `try_again` like any other error: it shows the
  message ("another change to this feed was being applied at the same time;
  please try again").

### Admin

| method | path | |
|---|---|---|
| GET | `/users` | `{items: [{user_id, email, display_name, role, status, totp_enabled, created_at, last_login_at}], next_cursor: null}` |
| POST | `/users` | `{email, display_name?, role}` → 201 |
| PATCH | `/users/{user_id}` | `{role?, status?}` — an admin cannot demote or disable themselves |
| POST | `/users/{user_id}/reset-totp` | 204; clears the secret and ends the user's sessions; they re-enrol |

## 4. Dashboard (`/internal/gtfs-editor/ui/`)

Static files served by GIMS from `gtfs_editor_ui_dir` (`COPY editor-ui` in the
Dockerfile), no build step, vendored libraries (no CDN). The API base is
relative (`../`), so it works wherever the UI directory is mounted. For the ops
team: search a stop or route, see it on a map, edit, collect edits into a draft,
submit, and — as a different person — review the diff and commit.

Delivery: "Where GIMS may send" — the webhook policy of section 12.5, with the
on/off switch, the allow-list and a line saying whether it is coming from the
database or from this deployment's configuration. An admin changes it there;
everyone else sees the same block, read-only. Feed settings (admin): each feed's
data source, the drafts already carrying a switch of it (from `GET /feeds/{g}/config`'s `pending`, linked), and "Add to
draft: switch to …", which adds a `feed_config` change to the current draft —
for the feed chosen in the top bar, since a draft belongs to one feed — after a
confirm that says it takes effect only once the draft is submitted, approved by
someone else and committed. Drafts: an admin looking at a draft they submitted
gets "Approve it myself (admin override)" beside the disabled Approve, behind the
confirm "You submitted this draft. Approving it yourself skips the second
reviewer. Continue?"; a self-approved draft carries a "self-approved" badge in its
header and list row, and its history row is highlighted with an "admin override"
badge.

**One stop as a file (2026-09-22).** A stop's panel has **Download CSV** (for
everyone, viewers included): the stop's own details - id, code, names, position,
platform label, description, station, cluster, position source, row version -
repeated on one row per route that calls there, with that route's id, names,
`sequence`, `stop_type` and `stage_no`. A station's file carries one row per
platform instead (`platform_stop_id`, name, label, position, routes). It is the
live row as the server has it, not the draft's pending version, and it is built
in the browser from the stop read the panel already has, so there is no endpoint
for it.

**Several drafts at once (2026-09-22).** The drafts list ticks drafts on the
"Drafts", "Waiting for review" and "Approved" tabs (the column shows for an approver, with
a disabled tick and the reason on any draft that is not theirs to act on - the
maker-checker rule of section 2). An **admin may tick their own** submitted
drafts: each is marked "your draft", the bar counts them ("2 your own"), the
buttons name the override ("Approve and commit 3 (2 as admin override)") and turn
danger-red, and the confirm says which drafts skip the second reviewer and which
are reviewed normally. A mixed selection is sent draft by draft - `self_approve:
true` only on the person's own - so each lands exactly as its own page would, and
those come back marked self-approved. On the "Drafts" tab an editor ticks drafts
and sends them for review together ("Submit for review N"); one with no changes
cannot be ticked ("it has no changes yet"), and one the server refuses
(`validation_failed`) is reported like any other failure while the rest go. On the "Approved" tab the submitter may
tick only what they self-approved as an admin (`own_change_set` otherwise); a
draft of theirs that someone else approved stays for that someone else to commit. A bar counts what is ticked and offers **Approve**,
**Approve and commit** (submitted) or **Commit and go live** (approved). It is
the same `POST /change-sets/{id}/approve` and `/commit` per draft, run in the
order listed: each commit stays one transaction on its own, and the feed version
moves after each, so a later draft can still be overtaken. A run therefore never
stops at the first failure - it reports every draft: which went live, and which
did not and why (a conflict, or problems to fix), saying "approved, but not
committed" for one whose commit failed after its approval, since it is then
waiting under Approved.

Tests: `editor-ui/dev/mock_server.py` + `dev/ui_smoke.mjs` (UI against an
in-memory mock of this contract), and `dev/ui_e2e.mjs` (the real UI, the real
GIMS, the dev Pomerium proxy, a local Postgres). The e2e signs in through the
gate, then drafts, approves and commits one flow per screen - the map (labels,
clicking stops over a route), stations to review, New stop and New route, the
stop list editor (Change stop, stage names, a fare error blocking submit), a
merge, a CSV import - and checks each commit in the database (psql) or the
public APIs. It needs a freshly seeded local database and changes it; put it
back afterwards. `--only map,stations,...` runs a subset.

## 5. Creating things, and bulk import (2026-09-17)

### New change types

| entity / op | `after` | validation |
|---|---|---|
| `stop` / `create` | `{stop_id?, name, lat, lon, stop_code?, platform_code?, description?, regional_name?, hindi_name?, cloned_from?}` | as above; **`stop_id` may be omitted**: the server mints `ed_` + 10 lower-case hex (unused) and returns it in the change (`entity_key` and `after.stop_id`). `cloned_from`: the stop a duplicate was made from (section 36) |
| `route` / `create` | `{route_id, short_name, long_name?, route_type?, color?, agency_id?}` | `entity_key` = `route_id`; id unused (409-style row error `route_exists`); same id charset as stops; `route_type` defaults to 3, `agency_id` to the feed's usual one; `short_name` required |
| `route` / `delete` | `null` | soft delete (`deleted = true`); refused while another pending change in the set edits the route |
| `station` / `create`, `update` | may carry `members: [{stop_id, platform_code?}]` instead of `member_stop_ids` | as before; `platform_code` ≤ 120 chars; a station change that came from a proposal carries `proposal_id` |
| `stop` / `merge` | `{into_stop_id, into_row_version, keep_name?: "into"\|"from", keep_position?: "into"\|"from", position_review_id?}` | see *Merging duplicate stops* below; `position_review_id` is stored and ignored, as on `stop/update` (section 8.2) |
| `station` / `merge` | `{into_station_id, into_row_version, keep_name?: "into"\|"from", keep_position?: "into"\|"from"}` | see *Merging duplicate stations* below; `entity_key` = the station that goes away. Both ids are live stations (`not_a_station`, `station_not_found`, `station_deleted`), different (`merge_same_station`), and the one that stays has no parent (`into_station_has_parent`). No route row moves |

Settled while implementing:

- A create may leave out `entity_key`; it is taken from `after`'s id field (and
  the other way round). `entity_key` sent as `""` or `null` counts as left out -
  the dashboard's New stop sends `""` when no id is typed. A stop create with
  neither (or a blank / null `after.stop_id`) gets a minted id. An id is "unused"
  when no row of the feed has it (deleted rows included) and no open draft of the
  feed creates it.
- A station groups at least two stops. `station` / `create` and `update` with
  fewer members is 400 `invalid_change`, `details.code = "too_few_members"`, and the
  message says so ("station/create: a station groups at least two stops, and
  stn_x would have only one"); approving a proposal down to one stop is the
  `too_few_members` problem below. The dashboard checks the same before sending.
- `route` / `create`: the defaults are written into the stored change when it is
  added, so a reviewer sees `route_type` and `agency_id`. The feed's usual agency
  is the `agency_id` most of its routes carry. A colour is stored upper-case.
- `route` / `delete`: adding it while the set has a `route` or `route_stops`
  change for that route (a `route` / `create` included) is 409
  `route_has_pending_changes` with `details.change_ids`; an edit added after the
  delete makes the delete a validation error with the same code. A deleted
  route's rows stay; they no longer count as using a stop, so `stop` / `delete`
  of a stop only deleted routes call at is allowed.
- `members[].platform_code`: absent leaves the stop's label as it is; `null` (or
  blank) clears it. `member_stop_ids` and `members` are not sent together. The
  `before` of a station update or delete lists `members: [{stop_id,
  platform_code}]` beside `member_stop_ids`.

A new route's stop list is a `route_stops` / `replace` change on that route **in
the same draft**, positioned after the `route` / `create` (its `base_rows_hash` is
the hash of an empty list). Stops and routes created earlier in the same draft
count as existing for every later change's validation, preview and commit.

The hash of an empty list is
`4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945` (sha256 of
`[]`); it is also the `rows_hash` the draft preview of a new route returns. A
change to a stop or route created earlier in the same draft has no live row: its
`before` is the create's `after` (`[]` for a new route's stop list), it has no
`base_row_version`, and commit checks no version for it.

GIMS serves a route in its public APIs only once it has trips, and trips come
from the nightly GTFS build (MTC schedule). A route created here is in the
database at commit and in `/routes` after the next build gives it a schedule;
the dashboard says so on the create form and on the committed route.

### Merging duplicate stops

`stop` / `merge` merges a duplicate stop into another and moves every route row
to the kept id. The dashboard asks the user which id stays; the server does not
guess.

- `entity_key` = the stop that goes away (the "from" stop);
  `base_row_version` = its `row_version`; `after.into_stop_id` = the stop that
  stays, `after.into_row_version` = its `row_version` (filled from the live row
  when left out). `keep_name` and `keep_position` default to `"into"`.
- `before` (read shape) = `{from: <stop row>, into: <stop row>, affected:
  [{route_id, short_name, sequences: [...]}]}` (the live routes calling the from
  stop).
- **Errors**: both stops exist, are not deleted, have `location_type` 0 (never a
  station: `stop_is_station`), and they are different ids (`merge_same_stop`);
  `merge_would_repeat_stop` when after the switch some live route would call the
  same stop on two consecutive served rows (row order by `sequence`; ROUTE
  CORRECTION, JUMP STOP and HIDDEN STOP rows are not served and do not separate
  two calls). The message names the route and both sequences - the MANALI RD.JN
  case, where route 56D has fare stage 1 on one id and stage 2 on the other, back
  to back. `stop_merged_away` on any later change in the same draft that uses the
  from stop (a stop update, delete or merge, a station's members, a
  `route_stops` row).
- **Warnings**: `merge_same_route_twice` (a route calls both stops, not back to
  back), `merge_far_apart` (more than 150 m apart; the message says the
  distance), `merge_names_differ`, `merge_prm_stop` (either id starts with
  `prm_`; until 2026-12-09 that was an error, section 36).
- **Apply** (preview replay and commit, the same code path):
  1. `UPDATE gtfs_route_stop SET stop_id = into WHERE gtfs_id = g AND stop_id =
     from`. Each row keeps its `stop_name_override`; a moved row without one gets
     the from stop's name when `keep_name` is `"into"` and the names differ, so the
     route keeps its own spelling. Provenance is kept, plus `{"merged_from": from}`.
  2. `keep_name` / `keep_position` `"from"` copy the from stop's name / lat+lon
     onto the kept stop.
  3. Station: when the from stop has a `parent_station` and the kept stop has
     none, the kept stop takes it and the from stop's `platform_code` (keeping its
     own label when the from stop has none).
  4. The from stop: `deleted = true`, `parent_station = NULL`, provenance
     `{"merged_into": into}`.
- **Commit** checks both `row_version`s; a mismatch is 409
  `change_set_conflicts` in the usual conflict shape (the kept stop's conflict has
  its id as `entity_key`). Commit audits `stop_merged` with the affected route
  and row counts. Route previews in the draft show the switched ids.
- The merged-away id does **not** stop answering: step 4's `merged_into`
  provenance is what the GIMS loader turns into a stop alias, so every public
  read for the old id answers with the stop that survived - section 1,
  "Merged-away stop ids keep answering".

### Merging duplicate stations (2026-09-19)

`station` / `merge` merges one station into another: every platform of the
station that goes away becomes a platform of the one that stays, keeping its own
`platform_code`, and the station that goes is soft-deleted. It is a **separate
change type**, not a loosening of `stop` / `merge`, which still refuses a station
on either side (`stop_is_station`, "only stops are merged") exactly as it always
has. Nothing about merging two stops changes.

**Route rows are never touched.** `gtfs_route_stop` only ever names platforms
(section 1), a platform's id does not change here, and so no route, no fare stage
and no stop list moves. That is why this op has no `merge_would_repeat_stop`, no
`merge_same_route_twice` and no `affected` routes: there is nothing to repeat.

- `entity_key` = the station that goes away (the "from" station);
  `base_row_version` = its `row_version`; `after` is
  `{into_station_id, into_row_version, keep_name?: "into"|"from",
  keep_position?: "into"|"from"}`. `into_row_version` is filled from the live row
  when left out, as on `stop` / `merge`; `keep_name` and `keep_position` default
  to `"into"`. No other key is accepted (a station merge carries no
  `position_review_id`: a coordinate review is about one stop's point).
- `before` (read shape) = `{from: <station row>, into: <station row>,
  moving_platforms: [{stop_id, name, platform_code, route_count}]}` - the live
  platforms that would change parent, in id order, each with the number of live
  routes through it. A platform an earlier merge already retired is not live and
  is not listed.
- **Errors**: both ids exist (`station_not_found`), are not deleted
  (`station_deleted`) and are `location_type = 1` (`not_a_station`, whose message
  and key name **which** id is the stop); they are different ids
  (`merge_same_station`, a shape check when the change is added); and the station
  that stays has no `parent_station` of its own (`into_station_has_parent`) -
  otherwise the platforms would land on a station that is itself a platform.
  `station_merged_away` on any later change in the same draft that uses the from
  station (a station update, delete or merge).
- **Warnings**: `station_merge_far_apart` (the two station points more than
  **500 m** apart; the message says the distance), `station_merge_names_differ`,
  `station_merge_no_platforms` (the from station has no live platforms, so the
  merge is really just a delete) and `station_merge_pending_proposal` (a
  `gtfs_station_proposal` still `pending` names either station as its
  `station_id` or lists it among its members; the message names the proposals).
  As everywhere, a warning never blocks submit or commit.
- **Apply** (preview replay and commit, the same code path):
  1. `UPDATE gtfs_stop SET parent_station = into WHERE parent_station = from AND
     NOT deleted`. Each platform keeps its own `platform_code`: the label says
     which way the buses there go, which the merge does not change.
  2. `keep_name` / `keep_position` `"from"` copy the from station's name /
     lat+lon onto the kept station.
  3. The from station: `deleted = true`, `parent_station = NULL`, provenance
     `{"merged_into": into}`.
- **Commit** checks both `row_version`s; a mismatch is 409 `change_set_conflicts`
  in the usual conflict shape, `entity` `station` (the kept station's conflict has
  its own id as `entity_key` and says "kept by the merge of &lt;from&gt;"). Commit
  audits `station_merged` with `{from, into, platforms_moved, keep_name,
  keep_position}`.
- **It composes with section 1, in one order: alias first, expansion second.**
  Step 3 writes the *same* `merged_into` provenance key a stop merge writes, so
  the loader's alias map picks the retired station code up unchanged, and what it
  resolves to is a live station, which the station map then expands. So
  `GET /stop/{g}/<old station>` answers with the surviving **station row**, and
  `GET /route-stop-mapping/{g}/stop/<old station>` answers with the **survivor's**
  platforms (`X-Stop-Alias` and `X-Stop-Expanded` both set). A platform merged
  away *before* its station was merged still resolves to the platform that
  survived it, not to the whole station. `tests/editor_station_merge_flow.rs`
  asserts all three against a real feed load.

Settled while implementing:

- **Why 500 m for `station_merge_far_apart`, and not the 150 m a stop merge
  uses.** The stop threshold is about two kerbs, which are the same piece of
  pavement or they are not. A station point is the centroid of its platforms, and
  `build_stations` (section 6) already groups same-named stops within a 500 m
  diameter, so two stations that are really one place have their points inside
  that same 500 m; a wider gap is a grouping the builder deliberately did not
  make. Measured on the local `chennai_bus` seed's 2,258 station proposals
  (`spread_m` median 32 m, p90 254 m, p99 475 m): of the 95 pairs of proposals
  that share a name, **0 are within 250 m** of each other point to point, **10
  are within 500 m**, and the median gap is 1,018 m (max 52 km - the same name in
  two parts of the city). So 500 m stays quiet for exactly the ten plausible
  merges and warns on the other 85. 150 m or 250 m would have warned on all 95,
  which is a warning nobody reads.
- The change type is `station` / `merge` with its own `after` field
  (`into_station_id`, not `into_stop_id`) so that nothing which dispatches on
  `into_stop_id` - the draft view, the pending overlay, the coordinate reviews -
  silently treats a station merge as a stop merge.
- A station a draft merges away is gone for that draft's later changes, exactly
  as a merged stop is: the finding is `station_merged_away`, the station version
  of `stop_merged_away`, and it names the station that survived.
- A **deleted** platform whose `parent_station` was the from station keeps
  pointing at it: the from station's row stays (soft delete), so the reference is
  still valid, and only live platforms move. A station's `before` and
  `station-children` both list live platforms only, so nothing downstream sees it.
- The dashboard's station page offers "Merge into another station…" beside "Edit
  station" and "Dissolve station"; a plain stop is offered "Merge with a
  duplicate…" as before, and neither is offered the other. The nearby list on a
  station offers "Merge…" against a nearby **station**, as the one on a stop does
  against a nearby stop. `editor-ui/js/station_merge.js` is the screen; the stop
  picker takes `kind: "station"` to search and click stations only.

### Bulk import — preview, then add to a draft

`POST /change-sets/{id}/bulk` (editor+, draft only), body
`{kind, rows, dry_run}` with at most 5,000 rows:

Every row carries `action` (2026-09-22): `add`, `update` or `delete`, in any
case. It is **required** — a blank or missing `action` is `invalid_row`, never a
default, so an upload always says what it does to each row. What each kind
accepts, and what the row becomes:

| `kind` | `action` | row | becomes |
|---|---|---|---|
| `stops` | `add` | `{action, stop_id?, name, lat, lon, platform_code?}` | one `stop/create` per row |
| `stops` | `update` | `{action, stop_id, name?, lat?, lon?, platform_code?}` | one `stop/update` per row, with exactly the cells given (`lat` and `lon` together) |
| `stops` | `delete` | `{action, stop_id}` | one `stop/delete` per row; any other cell filled is `invalid_row` |
| `routes` | `add` | `{action, route_id, short_name, long_name?, color?, text_color?, route_tag?, active?, polyline_source?, encoded_polyline?}` | one `route/create` per row; a row giving a fare tag, a map line or `active` 0 is also one `route/update` right after it (section 34) |
| `routes` | `update` | `{action, route_id, short_name?, long_name?, color?, text_color?, route_tag?, active?, polyline_source?, encoded_polyline?}` | one `route/update` per row, with exactly the cells given |
| `routes` | `delete` | `{action, route_id}` | one `route/delete` per row; any other cell filled is `invalid_row` |
| `route_stops` | `add` \| `update` | `{action, route_id, sequence, stop_id, stop_type, stage_no, stage_name}` | one `route_stops/replace` per route (rows sorted by `sequence`). A JUMP STOP may leave `stage_no` and `stage_name` empty: it then takes the stage open before it in the sorted rows. One given that stage's number with no name takes its name |
| `stop_updates` | `update` | `{action, stop_id, platform_code?, description?, name?}` | one `stop/update` per row (a station: `station/update`), with exactly the cells given — section 11 |

- **`stops`**: `add` refuses an id that is live or already created in this draft
  (`stop_exists`, whose message points at `update`); `update` and `delete` refuse
  an id that is not there (`stop_not_found`, pointing at `add`), a deleted one
  (`stop_deleted`), a station (`stop_is_station`), one merged away earlier in the
  draft (`stop_merged_away`), and, for `delete`, one this draft creates
  (`stop_not_live` — remove that change instead). An `update` giving no cell to
  change is `nothing_to_update`.
- **`routes`**: the same shape — `route_exists`, `route_not_found`,
  `route_deleted`, `route_not_live`, `nothing_to_update`.
- **`route_stops`**: a route's whole list is one action, so every row of a
  `route_id` says the same (`mixed_action`). `add` is for a route with no stop
  list yet (`route_stops_exist` if it has one), `update` replaces the list it has
  (`route_stops_missing` if it has none). `delete` is refused for this kind:
  upload the list with `update`, leaving out the stops it should not have.
- **`stop_updates`** takes `update` alone; `add` and `delete` are refused,
  pointing at the `stops` file (it carries the position a new stop needs).
- A blank cell still means "not given": it leaves that field as it is on an
  `update`, rather than clearing it.
- A `stops` upload's `update` and `delete` rows store the stop's live row as the
  change's `before` (a dry run does not read it), as a single change does, so the
  review shows what they replace and how far a stop moves. A `create` has none,
  and neither has a stop made in the same draft. A draft uploaded before this
  has no `before` on those rows; upload the file again.

Response (both modes): `{dry_run, summary: {rows, ok, warnings, errors, changes},
rows: [{row, status: ok|warning|error, messages: [{code, message}], change:
{entity, op, entity_key}}], changes_preview: [...]}` — `row` is the 1-based
position in `rows`. Every row is validated exactly as the single change would be
(ids unused / existing, name and position, fare rules per route), plus duplicates
within the upload. `route_stops` may reference stops and routes created by an
earlier import into the same draft or by rows of this draft.

`dry_run: true` changes nothing. `dry_run: false` is refused (400
`bulk_has_errors`) if any row has an error; otherwise all changes are appended in
ONE transaction and the response carries the updated set. The draft is then
reviewed, submitted, approved and committed like any other.

Settled while implementing:

- Cells may be JSON numbers or text (a CSV cell is text): `lat`, `lon`,
  `sequence`, `stage_no` accept `"13.05"`; a blank or `null` optional cell counts
  as not given (a blank `stop_id` gets a minted id). A column that is not one of
  the kind's is `invalid_row`, as is a cell of the wrong type or a missing
  required one. 400 `invalid_kind`, `rows_required` (no rows) and `too_many_rows`
  (`details.max_rows`) refuse the whole request.
- `messages[]` also carry `level` (`error` / `warning`). `summary.changes` counts
  the changes the upload becomes (a row that cannot be read becomes none;
  `change` is `null` for it). In a dry run a stop without an id has `entity_key:
  null`; the real run mints the ids and adds `change_id` to each row's `change`,
  and the response carries the set as `change_set`. The 400 `bulk_has_errors`
  carries the same response in `details`.
- Duplicates (`duplicate_in_upload`, on every row involved): the same `stop_id`;
  the same stop name (any case) at the same position (6 decimals); the same
  `route_id` in `routes`; the same `(route_id, sequence)` in `route_stops`.
- `route_stops`: fare findings name rows by their `sequence`; a finding about
  the whole route (`route_not_found`, `route_deleted`, `too_few_stops`) is on
  every row of that route. A row calling at a stop the route already calls at
  keeps the route's own spelling (`stop_name_override`). Warnings:
  `markers_dropped` (the route has ROUTE CORRECTION rows, which a list of stops
  replaces) and `route_already_in_draft` (the draft already replaces that stop
  list). `base_rows_hash` is the live route's.
- Validation reads the draft's changes as applying cleanly (a draft whose
  changes do not apply shows it in its own validation and cannot be submitted).
  The real run audits one `bulk_imported`.

## 6. Station proposals — reviewed, then drafted, then released

`gtfs_station_proposal` (`db/gtfs_editor/0005_station_proposals.sql`) holds
stations suggested by nandi's `scripts/chennai-bus/editor/build_stations.py`
(same-named stops within 500 m; platforms labelled "Towards <next stop>").
Nothing is live until a person approves it into a draft and the draft is
committed through the normal maker-checker flow.

| method | path | body / rule |
|---|---|---|
| GET | `/feeds/{g}/station-proposals?status=&bbox=&q=&limit=&cursor=` | `status` comma list (default `pending`); `bbox` minLat,minLon,maxLat,maxLon on the station point; `q` trigram on name, exact on station/member stop id. Item: `{proposal_id, station_id, name, lat, lon, spread_m, members: [{stop_id, name, lat, lon, platform_code, route_count}], status, change_set_id, change_set_title, reviewed_by_email, reviewed_at, review_note, batch}` |
| GET | `/station-proposals/{id}` | the item, with each member's CURRENT stop row (name, position, parent_station) and `problems: [{code, message}]` (e.g. a member now has a parent, was deleted, moved > 100 m) |
| GET | `/feeds/{g}/station-proposals/summary` | `{pending, approved, rejected, committed}` counts |
| POST | `/station-proposals/{id}/approve` | editor+. `{change_set_id, name?, lat?, lon?, members?: [{stop_id, platform_code}]}` — the reviewer may rename, move the station point, drop members or relabel platforms (never add a stop that is not a member). Appends one `station/create` change (`after.proposal_id` set) to the draft; proposal → `approved` with `change_set_id`/`change_id`. → the proposal detail (below). 400 with `details.problems` if the station would be invalid now |
| POST | `/feeds/{g}/station-proposals/approve` | editor+. `{change_set_id, proposal_ids: [...]}` — approve several unchanged, one transaction; `{results: [{proposal_id, ok, change_id?, problems?}]}`; proposals with problems are skipped, not fatal |
| POST | `/station-proposals/{id}/reject` | editor+. `{note}` (required) → `rejected` |
| POST | `/station-proposals/{id}/reopen` | editor+. rejected → pending |

Lifecycle, kept by the server: deleting the change from its draft, or discarding
the draft, puts the proposal back to `pending` (change fields cleared); committing
the draft marks it `committed`. Every transition writes `gtfs_audit_log`.

Settled while implementing:

- Items also carry `change_id`, `gtfs_id`, `created_at`, `updated_at`. `status`
  values are checked (400 `invalid_status`); `superseded` may be listed too. The
  summary counts only the four statuses above.
- Detail: each member gets `current` - `{name, lat, lon, parent_station,
  platform_code, location_type, deleted, row_version, route_count, moved_m}`, or
  `null` when the stop no longer exists. `problems[]` are `{level, code, stop_id?,
  message}`. Errors (the station would be invalid): `member_missing`,
  `member_deleted`, `member_is_station`, `member_has_parent` (another station; its
  own committed station is fine), `station_exists` (the id is taken; not reported
  once committed), `no_members`, `too_few_members` (the reviewer dropped all but
  one stop; not reported once committed), `stop_merged_away`. Warning:
  `member_moved` (> 100 m from where the build saw it).
- Approve checks against the live data plus the draft's changes (taken as
  applying), so a member another station in the same draft takes is a problem.
  Only errors refuse it (400 `proposal_has_problems`, `details.problems`); a
  moved member does not. `members[].platform_code` absent keeps the proposal's
  label, `null` clears the stop's label. Other refusals: 404
  `proposal_not_found` / `change_set_not_found`, 400 `feed_mismatch`, 409
  `change_set_not_draft`, 409 `proposal_not_pending`, 400
  `member_not_in_proposal` (`details.stop_id`), `invalid_members`,
  `invalid_platform_code`, `name_required`, `invalid_position`. The response is
  the proposal detail, now `approved` with `change_set_id` and `change_id`.
- Bulk approve skips a proposal with any problem, warnings included, and one
  that is not pending or not in the feed (`problems: [{code: proposal_not_pending
  | proposal_not_found}]`); two proposals of the request that share a stop or a
  station id cannot both be approved. At most 5,000 ids; the response adds
  `approved`, `skipped` and `change_set_id`.
- Reject is from `pending` only (409 `proposal_not_pending`; an approved one is
  taken out of its draft first); an empty note is 400 `note_required`. Reopen is
  from `rejected` only (409 `proposal_not_rejected`), clears the review fields,
  and is 409 `proposal_superseded` when another open proposal already suggests
  that station id. Both return the proposal detail.
- List, detail and summary are viewer+.

## 7. Dashboard requirements added 2026-09-17 (user feedback on master)

1. **Stations to review** page: proposal list (pending by default, search, counts
   by status, filter "in the map area"), map of the selected proposal — station
   point, every member kerb with its "Towards …" label, the routes through each
   kerb — editable name, point (drag), platform labels, drop a member; actions
   Approve into the current draft, Reject with a note, Approve all proposals in
   the map area (bulk endpoint); a proposal already in a draft links to it.
2. **Map**: in the focused area show every stop, each with its name label when
   zoomed in (labels at zoom ≥ 17, markers from zoom 15; station platforms of one
   station share one label). Clicking any stop marker switches the side panel to
   that stop, from any view, including while a route or another stop is open.
   Also fix: the search results dropdown must sit above the map controls; the map
   must `invalidateSize()` whenever the side panel changes width.
3. **Route stop list editor**: every row gets "Change stop" (search by name/id or
   pick on the map); "Add stop" is a labelled button between rows and at the end,
   not only a "+" icon; nothing about which stop a row is can be free text. A NEW
   STOP's stage name is chosen from the stop's own name or the route's existing
   stage names ("Other name…" only as an explicit choice); stage numbers can be
   renumbered in order with one action.
4. **Create**: a "New" menu — New stop (place by clicking the map, name, optional
   platform label; id minted by the server unless typed), New route (id, number,
   names, colour, then build its stop list with the stop pickers), New station
   (existing flow).
5. **Bulk import** page: choose Stops / Routes / Route stop lists, upload a CSV
   (downloadable template per kind; UTF-8, header row), parse in the browser,
   preview with `dry_run: true` — a table of rows with ok / warning / error and
   messages, a map of the stops, counts — fix the file and re-preview, then "Add N
   changes to draft". The draft then goes through the normal review.

## 8. Coordinate reviews — suspected wrong positions (2026-09-17)

`gtfs_position_review` (`db/gtfs_editor/0007_position_reviews.sql`) holds stops
whose coordinate is suspected wrong: nandi's
`scripts/chennai-bus/src/assets/review/coordinate_suspects.csv` (judged by agents
as carrying another stop's coordinate, or found off their own routes), loaded by
`scripts/chennai-bus/editor/load_position_reviews.py`. A reviewer checks each one
and either **moves** the stop — a `stop/update` change `{lat, lon, position_review_id}`
into a draft — or **splits** some of its routes onto a new stop (section 8.1), or
**merges** it into a stop of the same name that stands where its routes pass
(section 8.2; a merge is a review's only action), or **confirms** the position is
right, which closes it with no change. A stop can need
more than one of these: a busy stop can carry routes from several original places,
so a review may collect several moves and splits — never more than one move — in
one draft before it is released through the normal submit / approve (someone else)
/ commit.

| method | path | body / rule |
|---|---|---|
| GET | `/feeds/{g}/position-reviews?status=&bbox=&q=&auto_fix=&limit=&cursor=` | `auto_fix` = `merge`\|`move`\|`choose`\|`none` filters on `evidence.auto_fix.action` (section 8.2). `status` comma list (default `pending`); `bbox` on the loaded position; `q` trigram on name, exact on stop id. Item: `{review_id, stop_id, original_stop_id, stop_name, reason, lat, lon, raw_lat, raw_lon, suggested_lat, suggested_lon, suggested_source, evidence, status, change_set_id, change_set_title, reviewed_by_email, reviewed_at, review_note, batch}` |
| GET | `/feeds/{g}/position-reviews/summary` | `{pending, approved, committed, confirmed, auto_fix: {merge, move, choose, none}}` — `auto_fix` counts the **pending** reviews by `evidence.auto_fix.action` |
| GET | `/position-reviews/{id}` | the item plus, computed now from the tables: `stop` (current row), `routes: [{route_id, short_name, sequence, prev: {stop_id, name, lat, lon} \| null, next: {...} \| null}]` (every route that calls at the stop, previous and next SERVED stop), `detour_m` (median over routes of d(prev,stop)+d(stop,next)−d(prev,next)), and `problems: [{code, message}]` (`stop_deleted`, `stop_merged_away`, `moved_since_load` when the stop is > 25 m from the loaded position) |
| POST | `/position-reviews/{id}/move` | editor+. `{change_set_id, lat, lon, note?}` → appends `stop/update` `{lat, lon, position_review_id}` (base_row_version = the stop's current) to the draft; review → `approved` (or stays `approved`, gaining this action, if it already has splits in the same draft). The response is the review detail, with `detour_m_after` for the new point |
| POST | `/position-reviews/{id}/merge` | editor+. `{change_set_id, into_stop_id, keep_name?, note?}` → appends one `stop/merge` of the reviewed stop into a same-named stop; section 8.2 |
| POST | `/position-reviews/{id}/confirm` | editor+. `{note?}` pending → `confirmed` |
| POST | `/position-reviews/{id}/reopen` | editor+. confirmed → pending |

`stop/update` accepts an optional `position_review_id`. Lifecycle, as for station
proposals, but a review's draft can hold several of its changes at once (section
8.1): removing one leaves the rest and the review `approved`; removing the last one,
or discarding the draft, returns the review to `pending`; committing marks it
`committed`. Every action is audited (`position_review_moved`,
`position_review_split`, `position_review_merged`, `position_review_confirmed`,
`position_review_reopened`,
`position_review_committed`, `position_review_returned`).

Dashboard — "Coordinates to review" page: the list (pending first, counts, search,
"in the map area"); for the selected stop a map with the current point, the raw
MTC point, the suggestion (labelled with its source) and every route's previous →
stop → next legs with their detour; the stops sharing its point; the reason and
Chalo hint. Actions: drag the pin or click the map (or "Use suggestion" / "Use raw
point") to set a new position, see the detour it would give, "Add move to draft";
"Position is correct" (note optional); "Next".

Settled while implementing:

- Items also carry `change_id`, `gtfs_id`, `created_at`, `updated_at`. `status`
  values are checked (400 `invalid_status`); `superseded` may be listed too. The
  summary counts only the four statuses above. `q` is exact on `stop_id` or
  `original_stop_id`. The list orders an exact id match first, then name
  similarity, then status (pending, approved, committed, confirmed, superseded),
  then `review_id`. List, detail and summary are viewer+.
- Detail: `stop` is the stop row in read shape, or `null`. `routes` has one entry
  per call of a live (not deleted) route at the stop, in `route_id, sequence`
  order: a route calling twice is listed twice, and a JUMP STOP call counts. Each
  entry also carries `stop_type` and its own `detour_m` (`null` at either end of
  the route). `prev`/`next` skip ROUTE CORRECTION, JUMP STOP and HIDDEN STOP rows;
  their `name` is the stop's own. `detour_m` is the median over the calls that have
  both neighbours (`null` when none has), in metres to one decimal; a neighbour
  that is the reviewed stop itself moves with it. The route context is one query
  of key lookups: 16-20 ms at a stop on 319 routes.
- `problems[]` are `{level, code, message}`. Errors (the stop cannot be changed
  now): `stop_missing`, `stop_deleted`, `stop_merged_away` (the stop is deleted and
  its provenance names `merged_into`; on a move, also a merge in the draft), and
  `stop_is_station`. Warning: `moved_since_load` (not reported once committed: the
  review's own move is expected to move it).
- The detail also carries `draft_actions: [{kind: "move" | "split", change_id,
  lat, lon, new_stop_id?, route_ids?, detour_m_after}]`, one entry per action the
  review has in its current draft, in change order (empty without a draft): a
  split's `detour_m_after` is the median over its own `route_ids`, computed at its
  point; a move's is the median over the routes the review's splits in the same
  draft leave at the stop. `new_position`, `new_stop_id`, `split_route_ids` and
  `detour_m_after` are the same fields for the **latest** action (`new_position`
  `{lat, lon}`; `new_stop_id`/`split_route_ids` are `null` for a move; all four are
  `null` without a draft). `?lat=&lon=` (below) overrides `detour_m_after` only,
  not `draft_actions`.
- Before drafting anything, `GET /position-reviews/{id}?lat=&lon=` (optionally
  `&route_ids=a,b`) answers `detour_m_after` for that point, over those routes'
  calls or every call, and changes nothing - the detour a dragged pin would give.
  `lat` without `lon`, `route_ids` without a point, or a point out of range is 400
  `invalid_position`.
- `/move` and `/split` both admit a review that is `pending`, or `approved` with
  its existing changes in the body's own `change_set_id` (`may_add_action`); an
  `approved` review with its changes in a **different** draft is 409
  `review_in_other_draft` with `details.change_set_id`. A second `/move` on a
  review that already has a `stop/update` in this draft is 409 `draft_conflict`
  naming that change - edit it instead of adding another.
- Move refusals: 400 `invalid_position` (out of range, or `0,0`), 400 `invalid_json`
  (a field that is not in the body above), 404 `review_not_found` /
  `change_set_not_found`, 400 `feed_mismatch`, 409 `change_set_not_draft`, 409
  `review_not_pending` / `review_in_other_draft` (`details.status`,
  `details.change_set_id`), 409 `draft_conflict` (`details.change_ids`; a repeat
  move), 400 `review_has_problems` (`details.problems`; the live data plus the
  draft, taken as applying; only errors refuse), 400 `position_unchanged` (within
  0.5 m of where the stop is: confirm instead). A move keeps the review's earlier
  note unless this call brings its own. The change's `before` is the stop row.
- Confirm is from `pending` only (409 `review_not_pending`); the body may be left
  out, and a blank note is none. Reopen is from `confirmed` only (409
  `review_not_confirmed`), clears the review fields, and is 409 `review_superseded`
  when another open review already covers the stop. Move, confirm and reopen
  return the review detail.
- A draft edit (`PUT /change-sets/{id}/changes/{change_id}`) of a change made for a
  review keeps its `position_review_id`: left out or `null`, it is put back;
  another id is 400 `invalid_change` with `details.code = "position_review_mismatch"`.
  A `stop/update` with `position_review_id` must move the stop (`lat` and `lon`),
  so a review's move cannot be edited into a rename. The id added to a change
  through `POST /change-sets/{id}/changes` is stored and ignored: only `/move` and
  `/split` tie a review to a draft.
- A review's `change_id` is its earliest remaining action's change (a move, or a
  split's `stop/create`); removing that change moves `change_id` on to whatever is
  now earliest, without touching the review's status. Back to pending -
  `change_set_id`, `change_id`, `reviewed_by`, `reviewed_at` and `review_note` are
  cleared; committed keeps the change's ids.
- Audit details: `position_review_moved` `{review_id, stop_id, change_id, from,
  to, moved_m, detour_m, detour_m_after, note}` (`detour_m`/`detour_m_after` over
  the routes the review's splits in that draft leave at the stop, not every call);
  `position_review_confirmed` `{review_id, stop_id, position, note}`;
  `position_review_reopened` `{review_id, stop_id, note}` (the note it had);
  `position_review_returned` `{review_id, stop_id, reason, removed_change_ids?}`
  (`reason` is `change_removed` or `change_set_discarded`; one entry per review
  actually emptied, not per change removed); `position_review_committed`
  `{review_id, stop_id, change_id, feed_version}` (one per review with changes in
  the committed draft, whatever their `change_id`).

### 8.1 Splitting routes off a stop

**Why.** The real data showed 54+ of the ~396 queued stops carry routes from more
than one original stop. The cleanup merged same-named stops on one (wrong) point
and moved routes onto the kerb stop they pass. Example: `29db2391b0` THIRUPORUR
THANDALAM serves 525/549/553K/553W/554B/565 of its own, plus 515/515A that came
from a Thiruporur-area stop and 592/593CT from a Thandalam near Athupakkam. Moving
that stop is wrong for most of its routes, so a reviewer must be able to split some
routes off onto a new stop.

**Evidence** (the loader writes this; the API returns `evidence` as stored):

- `evidence.route_groups: [{origin_stop_id, origin_name, suspect: bool, reason?,
  raw_lat?, raw_lon?, route_ids: [..], route_numbers: [..]}]`: which routes on the
  stop, at load time, came from which stop id in the published mapping.
- `evidence.mixed_origins: bool`: true when there is more than one group.
- Groups are a load-time snapshot. The detail's live `routes` stays authoritative.

**Endpoint.** `POST /position-reviews/{id}/split`, editor+.
Body: `{change_set_id, route_ids: [text], lat, lon, name?, note?}`.
It appends to the draft, in order:

1. `stop/create` `{name (default: the reviewed stop's current name), lat, lon,
   position_review_id}`. The id is left out so the server mints the `ed_` id as for
   any create.
2. For each route in `route_ids` order, one `route_stops` / `replace`: that route's
   current rows with EVERY row whose stop_id is the reviewed stop pointed at the new
   stop id. All other row fields stay unchanged, `base_rows_hash` is the current
   hash, and `after.position_review_id` is set.

Review → `approved` (or stays `approved`, gaining this action, if it already has a
move or other splits in the same draft), with `change_set_id` set and `change_id`
its earliest action's change (the stop/create, unless an earlier move or split is
already there). Response: the review detail, plus `new_stop_id` and
`detour_m_after` (median over the split routes, computed at the new point with
their prev/next served stops).

**Rules.**

- 400 `invalid_split` with `details.problems: [{code, message, route_id?}]` for:
  - `route_ids` empty or containing duplicates;
  - `route_not_at_stop`: the route doesn't currently call at the stop, or is
    deleted;
  - `would_empty_stop`: `route_ids` covers every non-deleted route that calls at
    the stop, so the reviewer should use /move;
  - lat/lon invalid by the same rules as stop create.
- 409 `draft_conflict` with `details.change_ids` when the draft already has a
  `route_stops` change for one of those routes, or a change to the reviewed stop
  that was **not** made for this review (its own earlier move, or a station change
  listing it as a member, do not conflict). `would_empty_stop` treats a route this
  same review already split off in this draft as gone too, so two splits that
  together take every route are refused on the second one, not silently allowed.
- The review must be `pending`, or `approved` with its changes already in this same
  draft (409 `review_in_other_draft` with `details.change_set_id` otherwise). The
  draft must be open and editable by the caller, same as /move.
- Returning to pending: removing a split's `stop/create` from the draft also
  removes that split's `route_stops` changes (the ones whose rows call its new
  stop id - a review's other split, or its move, is untouched). If the draft then
  holds no more of the review's changes, it goes back to `pending`; otherwise it
  stays `approved`, known by its earliest remaining action. Discarding the draft
  always returns every review it left `approved` to `pending`. Removing just one
  of a split's route changes (not its create) leaves the others, and the review
  stays approved with that split short one route.
- Committing marks the review `committed`, as for move.
- Audit `position_review_split`, detail `{new_stop_id, route_ids, change_set_id}`,
  one entry per split action (never merged across actions).
- The new stop inherits nothing else: no station, platform_code or codes.
- `route_stops/replace` accepts and ignores (stores) an optional
  `position_review_id` in `after`, the same way `stop/update` and `stop/create` do.

Settled while implementing:

- Codes in `invalid_split`: `route_ids_required`, `route_listed_twice` (once per
  route, with `route_id`), `invalid_position`, `route_not_at_stop` (with
  `route_id`), `would_empty_stop`. Route ids are trimmed. Checks run in this
  order, each stopping the request: the request's own problems; the draft and
  review as for move (404, 400 `feed_mismatch`, 409 `change_set_not_draft`, 409
  `review_not_pending`); 409 `draft_conflict`; 400 `review_has_problems` (the stop
  is missing, deleted, merged away or a station); then the route problems, listed
  together.
- "A change to the reviewed stop" is a `stop` change keyed on it (update, delete,
  or merging it away) or a `stop/merge` into it. A station change listing it as a
  member does not conflict: the new stop joins no station.
- A route calls at the stop on any row naming it, a JUMP STOP included; a deleted
  route never does. A blank `name` is the default. The new stop's `stop_code` is its
  minted id, as for any create; nothing is copied from the reviewed stop.
- Each `route_stops` change's `before` is the route's rows in read shape; its rows
  keep `stop_name_override` and `provider_id`. A problem a split row already had
  under the reviewed stop (a fare stage defect, the stop called twice in a row) is
  a warning "already present before this edit", as for any stop list, although
  the row now names the new stop: rows that differ from the live rows only in their
  stop are matched to their old selves. Anything else is graded as usual.
- Removing a split's `stop/create` removes only **that split's** stop lists - the
  draft's `route_stops` changes carrying the review's id whose rows call the
  removed stop's id - each cascade-audited as `change_removed` `{change_id,
  review_id, new_stop_id, reason: "split_removed"}`. A review's other split, or its
  move, is a separate `stop/create` or `stop/update` and is untouched. Discarding
  the draft returns every review it left `approved` to `pending` and leaves the
  discarded draft's changes as they were (a discarded draft never applies, and
  proposals' changes stay in theirs too).
- The detail of a split review (`draft_actions`, section 8's detail bullet): each
  split entry has `new_stop_id`; `route_ids`, that split's stop lists in draft
  order; `lat`/`lon`, the new stop's point; `detour_m_after` over those routes at
  that point (once committed, from their calls at the new stop, which is why a
  committed split's routes are no longer in the live `routes` - those are the
  reviewed stop's).
- Audit `position_review_split` detail also has `review_id`, `stop_id`,
  `change_id` (the split's own `stop/create`), `route_change_ids`, `name`, `lat`,
  `lon`, `detour_m_after` and `note`.

**Several actions on one review.** A stop can need more than one action - two
splits and a move, or two splits alone: `29db2391b0` THIRUPORUR THANDALAM needs a
Thiruporur split and a north-Thandalam split; KOLATHUR `bb3042f4cf` needs a 583D
split, a 500V split, and possibly a move for a kerb issue. Settled while
implementing this:

1. `/move` and `/split` accept a review that is `pending`, or `approved` with its
   `change_set_id` equal to the body's, in an editable draft (`may_add_action` in
   `src/editor/position_reviews.rs`). Approved in a **different** draft is 409
   `review_in_other_draft` with `details.change_set_id`.
2. The `draft_conflict` checks ignore changes carrying this review's own
   `position_review_id`, so a move plus later splits of the same stop coexist in
   one draft. A second `/move` on a review that already has a `stop/update` in
   this draft is 409 `draft_conflict`; edit that change in the draft instead of
   adding another. Splitting a route that already has a `route_stops` change in
   the draft is 409 `draft_conflict` too, which covers splitting the same route
   twice (including by a different review, and including re-splitting a route
   this same review already split off, though `would_empty_stop` would usually
   refuse that request first).
3. `would_empty_stop` counts the routes this review has already split off in this
   draft (`split_off`) as gone, on top of `route_ids`: two splits that between
   them would take every route are refused on the second call, naming
   `would_empty_stop` rather than letting the stop empty silently. A `route_ids`
   entry that repeats an already-split-off route is `route_not_at_stop` -
   dead code in practice, since `draft_conflict` (rule 2) refuses it first, but
   documented as the rule if that check is ever bypassed.
4. The review's `change_id` is the earliest remaining action's change (a move
   sorts by its `stop/update`'s position, a split by its `stop/create`'s;
   `first_change` falls back to the earliest change of any kind if no action
   remains but a stray stop list somehow does, which should not happen in
   practice). Removing one split's `stop/create` removes only that split's route
   changes - the ones whose rows call that new stop id - via `change_removed`. The
   review returns to `pending` only when the draft is left holding none of its
   changes (`first_change` is `None`); otherwise it stays `approved` and its
   `change_id` moves to the new earliest action if that changed. Discarding the
   draft returns it to pending as now, regardless of how many actions it had.
5. Detail keeps the singular fields `new_position`, `new_stop_id`,
   `split_route_ids` and `detour_m_after` as "the latest action" (last in change
   order), and adds `draft_actions: [{kind: "move" | "split", change_id, lat, lon,
   new_stop_id?, route_ids?, detour_m_after}]` for the review's current draft, in
   change order. Each split's `detour_m_after` is over its own `route_ids`; a
   move's is over the routes the review's splits in the same draft leave at the
   stop (so a move added after a split answers against what the stop still
   serves, not what it served before the split).
6. Audit: one entry per action, exactly as a single-action review already wrote
   (`position_review_moved` per move, `position_review_split` per split) - never
   merged into one entry for a review with several actions in one draft.

### 8.2 Merging a reviewed stop into a same-named stop

**Why.** Many suspects are duplicates: another stop of the same name already
stands where the suspect's routes pass. nandi's advisory tool looks, for each
pending review, for other stops of the same name and tests whether pointing the
suspect's calls at the candidate removes the detour. It stores what it found in
the review's `evidence`, and drafts the clear cases through this API; nothing is
live until the draft goes through submit / approve (someone else) / commit.

**Evidence** (the tool writes it; the API returns `evidence` as stored and does
nothing else with it, beyond the list filter and summary counts of section 8):

- `evidence.same_name_candidates: [{stop_id, name, lat, lon, distance_m,
  name_similarity, route_count, detour_m_after, shares_route: bool, verdict:
  "fits"|"no_fit"}]`
- `evidence.auto_fix: {action: "merge"|"move"|"choose"|"none", into_stop_id?,
  lat?, lon?, detour_m, detour_m_after?, reason, tool, threshold_m}`
- As nandi's `editor/autofix_same_name.py` writes them (2026-09-17): a candidate
  also has `same_words` (the two names are the same words once case, initials and
  abbreviations are read away - only such a candidate is ever picked; one name
  inside the other is listed only) and `runs_opposite` (its buses head the other
  way: the facing kerb, never a fit); on a review with `mixed_origins` each
  candidate names the route group it fits, `fits_route_ids` and
  `fits_origin_stop_id`, and the action is `choose` - those routes need a split,
  not a move of the whole stop. `auto_fix` also has `off_route_m`: a review whose
  stop is closer to its routes than that is `none`, whatever namesakes it has.
  `move` means "same place, but the id must survive" (a station platform, or the
  survivor of an earlier merge): `lat`/`lon` are the candidate's point.

**Endpoint.** `POST /position-reviews/{id}/merge`, editor+. Body
`{change_set_id, into_stop_id, keep_name?: "into"|"from", note?}`. It appends ONE
`stop/merge` to the draft: `entity_key` the reviewed stop, `base_row_version` its
current version, `after` = `{into_stop_id, into_row_version (live), keep_name
(default "into"), keep_position: "into", position_review_id}`. Review →
`approved` with `change_set_id` / `change_id`. Response: the review detail, plus
`warnings: [{level, code, message}]`.

**Rules.**

- The change is added by the code path `POST /change-sets/{id}/changes` uses
  (`service::add_change_to`), and judged by the merge's own validation
  (`service::findings_for` runs the draft plus this merge through `evaluate`, in a
  savepoint that is rolled back, before anything is stored). An **error** there —
  `merge_would_repeat_stop`, `merge_same_stop`,
  `stop_is_station`, `stop_not_found`, `stop_deleted`, `stop_merged_away` —
  refuses the call: 400 `review_has_problems`, `details.problems: [{level, code,
  message}]` (the warnings are listed there too). **Warnings** —
  `merge_far_apart`, `merge_names_differ`, `merge_same_route_twice`,
  `merge_prm_stop` — do not, and come back as `warnings`.
- Status goes the way `/move` and `/split` go, by the same code
  (`may_add_action`, 409 `review_in_other_draft`, 409 `review_not_pending`,
  pending again when the change is removed or the draft discarded, `committed` on
  commit).
- 409 `draft_conflict` (`details.change_ids`) when the draft already has **any
  change of this review** — a merge takes the stop away, so it is a review's only
  action — or a change to the reviewed stop (a `stop` change keyed on it, or a
  `stop/merge` into it), or a `stop` update, delete or merge **of the stop it
  would merge into**. A later `/move`, `/split` or second `/merge` on a review
  that has a merge in the draft is 409 `draft_conflict` naming that merge.
- Audit `position_review_merged`, detail `{review_id, stop_id, into_stop_id,
  change_id, change_set_id, detour_m, detour_m_after, moved_m, note}`:
  `detour_m_after` is the reviewed stop's calls measured where the into stop is,
  `moved_m` the distance between the two stops.
- A draft edit (PUT) of the change keeps its `position_review_id`, by the rule a
  move's edit follows (400 `invalid_change`, `position_review_mismatch`).

**Detail.** `draft_actions` gains `{kind: "merge", change_id, into_stop_id, lat,
lon, detour_m_after}` (`lat`/`lon` the into stop's). The latest-action fields:
`new_position` the into stop's point, `new_stop_id` and `split_route_ids` `null`,
and the new `merge_into_stop_id` (`null` unless the latest action is a merge).

**The dry question.** `GET /position-reviews/{id}?stop_id=<candidate>` answers
`detour_m_after` as if the reviewed stop's calls were at that stop's position,
and `merge_problems: [{level, code, message}]` — what the `stop/merge` validation
would say, from the real validator, changing nothing. `merge_problems` is `null`
without `?stop_id=`.

Settled while implementing:

- **One more merge into the same stop is no conflict.** The brief's "any change
  to either stop" would have refused merging a second duplicate into the stop a
  first was just merged into, in one draft — the tool's main case (S and S2 both
  into C). So for the into stop only a change that moves, deletes or merges
  **it** away conflicts; its creation in the same draft, or another merge into
  it, does not. Two merges into one stop commit cleanly: conflicts are checked
  against the live rows before anything applies.
- Because it goes through the add path, the merge also writes the ordinary
  `change_added` (`/move` and `/split` insert their changes directly and do not).
  `before` is the merge's usual `{from, into, affected}`.
- Request refusals: 400 `invalid_merge` (blank `into_stop_id`, a `keep_name` that
  is not `into` / `from`), 400 `invalid_json` (an unknown field), 404
  `review_not_found` / `change_set_not_found`, 400 `feed_mismatch`, 409
  `change_set_not_draft`. Checks run in this order: the request; the draft and
  review as for move; 409 `draft_conflict`; 400 `review_has_problems` for the
  reviewed stop itself (missing, deleted, merged away, a station — the live data
  plus the draft); 400 `review_has_problems` from the merge's validation.
- `into_stop_id` is trimmed. The into stop's point is where the draft puts it
  (created in it), else where it is live. The note rule is move's.
- `?stop_id=` is sent without `lat`, `lon` or `route_ids` (400 `invalid_query`
  otherwise) and may carry `&change_set=<id>`: the question is then asked on top
  of that draft's changes (404 `change_set_not_found`, 400 `feed_mismatch`). A
  candidate that does not exist answers `merge_problems: [stop_not_found]` and
  `detour_m_after: null`, not a 404. The reviewed stop itself answers
  `merge_same_stop`.
- A committed merge's `draft_actions[].detour_m_after` is measured over the into
  stop's calls of the routes the merge moved (`before.affected`), since the
  merged stop has none left; its review's `problems` then say `stop_merged_away`
  and its `routes` are empty.
- `?auto_fix=` with any other value is 400 `invalid_auto_fix`; blank is no
  filter. A review without `evidence.auto_fix` matches no value, `none` included
  (`none` is the tool saying so), and is in no `auto_fix` count.
- Cost: the merge's validation applies the whole draft once per call (as `GET
  /change-sets/{id}` does), so a draft of N merges costs O(N) per added merge.
  The dry question on chennai_bus, without a draft: 6–8 ms.

## 9. Cleanup context — what is known about a stop or a route (2026-09-17)

Two reads for the dashboard's cleanup panels, viewer+, changing nothing.

| method | path | response |
|---|---|---|
| GET | `/feeds/{g}/stops/{stop_id}/context` | `{stop_id, detour_m, routes_measured, position_reviews: {pending, approved, committed, confirmed, items: [{review_id, status, reason}]}, same_name: [{stop_id, name, lat, lon, distance_m, route_count, parent_station, platform_code, description, similarity}], audit: [{audit_id, at, actor_email, action, change_set_id, detail}], open_drafts: [{change_set_id, title, status, change_id, entity, op}]}`. 404 `stop_not_found` |
| GET | `/feeds/{g}/routes/{route_id}/context` | `{route_id, stops_with_reviews: [{stop_id, sequence, review_id, status}], worst_detours: [{stop_id, name, sequence, detour_m}], audit: [...], open_drafts: [...]}` (same `audit` / `open_drafts` shapes). 404 `route_not_found` |

- `detour_m` is section 8's: the median over the stop's calls that have a served
  stop either side, by the same code (`position_reviews::calls`,
  `median_detour`); `null` when no call has. `routes_measured` is how many calls
  that median is over.
- `same_name`: other live stops (`location_type` 0, not deleted) within 5 km
  whose name has pg_trgm similarity ≥ 0.6 to this stop's, **or** is equal
  ignoring case and everything that is not a letter or digit; nearest first
  (`stop_id` breaks ties), at most 20. `similarity` is to two decimals — it can be
  under 0.6 for a name that matched by the second rule (`A N N A NAGAR`).
- `worst_detours`: the route's served calls whose own detour (between the served
  stops either side) is over 300 m, worst first, at most 5.

Settled while implementing:

- `position_reviews` counts and lists the stop's reviews in those four statuses,
  newest first; a `superseded` review was never looked at and is left out of
  both. `stops_with_reviews` has one entry per (row, review) in those statuses,
  in `sequence`, `review_id` order.
- `audit` is the latest 10 of, for a stop: every row naming it in
  `detail.stop_id` (all the `position_review_*` actions), `change_added` rows
  whose `detail.entity_key` is the stop (entity `stop` or `station`),
  `stop_merged` rows with it on either side, and the `change_set_committed` row
  of every change set holding a `stop` / `station` change keyed on it. For a
  route: `change_added` rows keyed on it (entity `route` or `route_stops`), and —
  of the change sets holding such a change — `change_set_committed` and the
  `position_review_split` rows whose `route_ids` name it. `change_updated` and
  `change_removed` rows carry only a change id and are not found.
- `open_drafts` is one entry per change, in the feed's `draft` / `submitted` /
  `approved` sets, latest-edited set first. For a stop: a `stop` or `station`
  change keyed on it, a `stop/merge` **into** it, or a `station` create / update
  listing it as a member. A `route_stops` change whose rows call at it is not
  listed (that would read every open stop list). For a route: a `route` or
  `route_stops` change keyed on it.
- A deleted stop still answers (its reviews and history are the point): no
  calls, so `detour_m: null` and `routes_measured: 0`.
- Indexes (`0011_context_indexes.sql`): the audit log by `detail->>'stop_id'`, by
  `detail->>'entity_key'`, and `stop_merged` by either side; the review queue by
  `(gtfs_id, stop_id)`. Same-named stops come from `gtfs_stop_latlon_idx` (a box a
  little over 5 km each way, then the true distance).
- Timing on the local chennai_bus data (debug build, warm): the stop context
  4–8 ms — 8 ms at the busiest stop (234 measured calls), 4–5 ms at the names the
  most stops share (10–12 same-named within 5 km); the route context 1.6–3 ms on
  the longest routes. `tests/editor_review_merge_flow.rs` prints them.

<!-- ===== section 10 begins: dashboard round 4 (UX). Self-contained; sections 2, 3 and 8 are edited elsewhere. ===== -->
## 10. Dashboard requirements added 2026-09-17, round 4 (reviewer UX)

Dashboard only (`editor-ui/`), apart from the read endpoints and the merge action
in 10.5, which the API provides. Every item has checks in `dev/ui_smoke.mjs`
(`round4Flows`; `node dev/ui_smoke.mjs --round4` runs only these) against
`dev/mock_server.py` (its block "round 4 (UX)").

1. **What the map shows.** A "Show" control under the zoom buttons ticks
   Stations, Routes and Stops on or off, each on its own. The choice is a
   per-browser preference (`localStorage`, key `mapLayers` of the editor's
   preferences; the page works when storage throws, it then simply starts with
   everything shown). A hidden kind stays hidden as the map moves, zooms and loads
   new stops, its name labels and count badges included. What the panel is about
   is never lost: the open stop (or station) is still drawn when its kind is off,
   every stop is drawn while one has to be clicked (picking a stop, choosing a
   station's stops), and an open route that is hidden is named as hidden; the
   control says which of these applies.
2. **A station once, not each of its platforms.** Where a panel lists stops near
   or on a stop's point — "Other stops within 60 m" on the stop page, "Stops that
   shared its point" on a coordinate review, the same-named stops of 10.5, the
   suggestions in the station editor — a stop that is already a platform of a
   station is not also a bare entry: the station is listed once, linked, with "N of
   these are already platforms of <station>", and its platforms fold under it (one
   click away, with their own Merge… buttons). Station names come from the rows'
   `parent_station` (`parent` on a stop detail); a name not at hand is read from
   the stop endpoint once per panel. In the station editor such stops are not
   offered at all, since a stop has one parent.
3. **Undo and redo of what is not in a draft.** Ctrl/Cmd+Z undoes, Ctrl/Cmd+
   Shift+Z and Ctrl/Cmd+Y redo: a pin placed or dragged (stop editor, New stop,
   coordinate review, station point), ticked routes on a review, a select, every
   row operation of the stop list editor (add, change stop, move, remove, type,
   stage, renumber, fix), a station's stops and labels, the choices of a merge,
   a suggested or discarded map line, and a text field as a whole once it is left.
   It never touches data: a change already in a draft is removed on the draft
   page. While the caret is in a text field the shortcut is left to the browser,
   so typing undoes natively. One in-memory stack per panel (`js/undo.js`;
   `state.js` had nothing to reuse): the router drops it on every navigation, and
   a panel clears it when its state is saved into a draft. A short hint says what
   happened ("Undid: moved the pin"), and Undo / Redo buttons sit wherever a pin
   or a stop list is edited.
4. **The trail.** A drill-down (route → stop → another route → …) leaves a trail
   under the top bar, "Map › 45B › Luz › 12C", with one "‹ Back" control
   (`js/trail.js`, beside the hash router). It is not the browser history: each
   place is in it once; opening a place already in it pops back to it; clicking a
   crumb pops to it; a link in the top bar, the brand or a search result starts a
   new trail; a top-level page (Map, Coordinates, Stations, Drafts, …) is the root
   of one. At most 8 places (the oldest after the root go). `sessionStorage` only,
   so it survives a reload and ends with the tab. A panel keeps its own "Back to
   search" only when the trail has nowhere to go back to.
5. **Cleanup context, the tool's verdict, candidates and merge.**
   - `GET /feeds/{g}/stops/{stop_id}/context` → `{stop_id, detour_m,
     routes_measured, position_reviews: {pending, approved, committed, confirmed,
     items: [{review_id, status, reason}]}, same_name: [{stop_id, name, lat, lon,
     distance_m, route_count, parent_station, similarity}], audit: [{audit_id, at,
     actor_email, action, change_set_id, detail}], open_drafts: [{change_set_id,
     title, status, change_id, entity, op}]}`; `GET /feeds/{g}/routes/{route_id}/
     context` → `{route_id, stops_with_reviews: [{stop_id, sequence, review_id,
     status}], worst_detours: [{stop_id, name, sequence, detour_m}], audit,
     open_drafts}`. The stop and route panels show them as "Cleanup context": the
     detour with what it means in plain words, the coordinate reviews naming the
     stop (linked into the Coordinates page), same-named stops nearby (listed with
     distance and route count, drawn faintly on the map, stations once as in 2),
     open drafts touching it, and recent history in the History page's words
     (`ACTION_LABEL`). The route's stop list marks rows whose stop has a pending
     review, and its context lists the longest detours. **A server without these
     endpoints answers 404: the section is then not shown, with no error.**
   - A review's `evidence` may carry `same_name_candidates: [{stop_id, name, lat,
     lon, distance_m, name_similarity, route_count, detour_m_after, shares_route,
     verdict: "fits" | "no_fit"}]` and `auto_fix: {action: "merge" | "move" |
     "choose" | "none", into_stop_id?, lat?, lon?, detour_m, detour_m_after?, reason,
     tool, threshold_m}`. The review panel shows the verdict as a banner ("The tool
     suggests merging into X — detour 2.4 km → 40 m", with the reason), and the
     candidates as a numbered list and numbered map markers (teal where the routes
     fit), each with "Use this position" (sets the pin: a move) and "Merge into
     this stop…".
   - `POST /position-reviews/{id}/merge` `{change_set_id, into_stop_id, keep_name?,
     note?}` → the review detail plus `warnings`; 400 `review_has_problems`
     (`details.problems`), 409 `draft_conflict`. `draft_actions` may then hold
     `{kind: "merge", change_id, into_stop_id, lat, lon, detour_m_after}`, drawn
     and listed like a move or a split; a merged review offers no move or split.
   - The list filters by `?auto_fix=merge|move|choose|none` with chips that carry
     the summary's `auto_fix: {merge, move, choose, none}` counts; without those
     counts (an older server) there are no chips.
6. **Stops sharing a point.** Stops with exactly the same coordinate (about a
   thousand points in Chennai, up to 61 stops on one) are one marker with a count
   badge; clicking it lists them by name, id and route count so any can be chosen,
   in every mode that clicks a stop (opening, picking, a station's stops). A stop
   alone opens directly, as does a click that only wants the place (a review's
   pin). The chooser counts what is shown (10.1), and differently named stops on
   one point share a label at zoom ≥ 17 ("NAME +2").
7. **Pending in the draft, on the page it changes.** A change added to the active
   draft is not live, but its pages show the entity as the draft leaves it,
   labelled "Pending in draft “<title>”, not live", with the live value beside it
   ("live: …", struck through): a stop's drafted name, position and labels (the
   map marks the drafted place and ghosts the live one, and the area stops are
   drawn where the draft puts them); a stop that will be merged into X, and X
   saying which stop is merged into it; a stop to be deleted; a stop or a station
   that exists only in the draft (both can be opened); a station's drafted name,
   point and members, and a member that joins or leaves; a route's drafted number,
   name, colour and map line, and its drafted stop list (from `GET
   /change-sets/{id}/preview/routes/{route_id}`, rows marked added / moved /
   changed, removed stops named, the live line dashed underneath) with "Show what
   is live now". It is a read-side overlay in one module, `js/overlay.js`, which
   the coordinate review panel uses too (its `draft_actions` have the same shape
   as the overlay's actions). The cache is the active draft the dashboard already
   holds: every mutation it makes replaces that object, as does choosing another
   draft, and the overlay rebuilds on that.
<!-- ===== section 10 ends ===== -->

## 11. Stop details, bulk updates and station links (2026-09-17)

Asked for on master: "Add default platform name for solo stops also - the next
stop, like 'Towards <this>' - and a stop description for stops and stations too.
Add a polyline to represent stations and corresponding stops." The defaults
(about 10,000 stop updates) are computed by nandi and arrive **as a draft**, like
every other write: through the bulk kind below, then submit, approve (someone
else) and commit.

### 11.1 `description` on stops and stations

`gtfs_stop.description` (`0012_stop_description.sql`, nullable text): where the
stop is, in words — GTFS `stop_desc`.

- **Read shape**: `description` is part of the stop row, so it is in every place
  the row is: `/stops`, `/stops/{id}` and its `children`, `nearby` and `parent`,
  a change's `before`, a coordinate review's `stop`, a merge's `from` / `into`.
  The cleanup context's `same_name` items carry `platform_code` and
  `description` too.
- **Writes**: `stop/update`, `stop/create`, `station/create` and
  `station/update` take `description`. Left out = as it is; `null` or blank =
  cleared; at most 500 characters once trimmed, else the validation error
  `description_too_long` (400 `invalid_change`, `details.code`, when the change
  is added; the same finding in a bulk row). It applies and conflicts exactly as
  `platform_code` does: the change is based on the stop's `row_version`.
  `stop/merge` leaves the kept stop's description as it is.
- **Public API**: a DB-backed feed's stop JSON gains **`description`** (no
  preprocessed field existed for `stop_desc`, so this is the name), emitted only
  when the stop has one. Parity with the preprocessed load is therefore unchanged
  for every stop without a description; a feed served from preprocessed data
  never has the field.
- **A platform label needs no station.** `platform_code` on a stop with no
  `parent_station` applies, is in the read shape, and is served as the public
  `platformCode` (`stationId` stays `null`). Nothing in the editor assumed
  otherwise; `tests/editor_stop_details_flow.rs` proves it end to end.

Settled while implementing:

- `platform_code` and `description` are stored **trimmed**, and a blank one is
  stored as `NULL` — on `stop/update` and `stop/create` too, where a blank
  `platform_code` used to be stored as `""` (a station's `members[]` already
  cleared on blank).
- `stop/update` and `stop/create` now refuse a `platform_code` longer than 120
  characters with `invalid_platform_code`, the rule a station's
  `members[].platform_code` and the proposals always had; before, only those two
  paths checked it.
- A station never has a `platform_code` of its own: `station/*` with one is 400
  `invalid_change`, `details.code = "invalid_payload"`, as any unknown field is.
- The loader also treats a blank description in the table as none (a row written
  around the editor), so the public field is never `""`.
- Lengths count characters (not bytes) after trimming.

### 11.2 Bulk kind `stop_updates`

`POST /change-sets/{id}/bulk` with `kind: "stop_updates"` (section 5: same cap of
5,000 rows, same response, same `dry_run` semantics, one transaction, one
`bulk_imported` audit row). A row is

```json
{"action": "update", "stop_id": "29db2391b0", "platform_code": "Towards THIRUPORUR", "description": "…", "name": "…"}
```

`action` is required and is `update` for every row of this kind (section 5):
`add` and `delete` are refused, pointing at the `stops` file, which carries the
position a new stop needs. `stop_id` is required; `platform_code`, `description`
and `name` are each optional, and at least one must be given. Each row becomes one `stop/update`
whose `after` holds **exactly the cells given**, `base_row_version` the stop's
current `row_version`, and `before` the stop row in read shape — the change
`POST /change-sets/{id}/changes` would have stored. A blank or `null` cell is
"not given": **clearing a field through an upload is out of scope** (clear it
with a single `stop/update` carrying `null`).

Row findings (`messages[].code`), errors unless said:

| code | when |
|---|---|
| `invalid_row` | not an object; a column that is not one of the four; a cell that is not text (a number is taken as its text); `stop_id` missing or blank |
| `nothing_to_update` | none of `platform_code`, `description`, `name` is given |
| `duplicate_in_upload` | the same `stop_id` on more than one row (on every row involved) |
| `stop_not_found` | no such stop, live or created earlier in the draft |
| `stop_deleted` | the stop is deleted (a stop merged away by a commit is deleted), or deleted earlier in the draft |
| `stop_merged_away` | an earlier change in the draft merges the stop into another |
| `platform_code_on_station` | `stop_id` is a station and the row gives `platform_code` |
| `invalid_platform_code`, `description_too_long`, `invalid_payload` | the single change's shape check: 120 / 500 characters |
| `unchanged` (**warning**) | every given value already equals the stop's, **taking the draft as applying**. The row becomes **no change**: `change` is `null`, and `summary.unchanged` counts it |
| `stop_already_in_draft` (**warning**) | the draft already has an update of that stop (and the row differs from what it leaves): the row is still a change, applied after it |

A station id is accepted for `description` and `name`; the row becomes a
`station/update` (its `before` lists `member_stop_ids` / `members` as a single
station change's does).

Settled while implementing:

- **Re-running an upload is idempotent.** Once its changes are in the draft,
  the same rows are all `unchanged`; a real run with no change to add writes
  nothing — no change, no `updated_at`, no audit row — and still answers 200 with
  `summary.changes: 0` and the set as `change_set`.
- `summary.unchanged` is in a `stop_updates` response only; the other kinds'
  summaries are as they were. (Every kind's response also names its `kind`, as
  it always has.)
- Every row that names a known stop also carries `stop: {name, lat, lon,
  platform_code, description, parent_station}` — the stop as it is now, the
  draft applied — so the preview can show what changes, and where, without a
  read per row. Rows of the other kinds have no `stop`.
- Values are compared trimmed; a name is compared as it is spelt (case matters).
- What "the draft as applying" covers (`DraftView::texts_after`): earlier
  `stop/update`, `station/update`, `stop/create` and `station/create` of the
  stop; a station change's `members[].platform_code`; a merge into the stop that
  hands over its name (`keep_name: "from"`) or, with its station, its label.
- A stop created earlier in the draft can be updated: no `base_row_version`, and
  `before` is the create's `after` (section 5's rule).
- The editor API takes a JSON body of at most 8 MiB (as for every kind): 5,000
  rows fit unless their descriptions average well over a kilobyte; split such a
  file.
- Two updates of one stop in one draft do not conflict with each other: commit
  checks every change's base against the live rows before anything applies.
- **Cost.** The upload is validated once, not per row against the draft: one
  query for the stops it names, one read of the draft's changes, one in-memory
  replay of them (O(draft + upload)), and one `INSERT … SELECT FROM UNNEST`.
  On the local chennai_bus copy (debug build, `tests/editor_stop_details_flow.rs`
  prints them): dry run of 5,000 rows 0.28–0.30 s; the same 5,000 onto a draft
  already holding 5,000 changes 0.27 s (2,000 new rows: 0.14 s) — no dearer than
  onto an empty draft; the real run of 5,000 rows 2.0 s, nearly all of it the set
  detail it returns (which applies the whole draft once, as `GET
  /change-sets/{id}` does), and 2,000 more onto those 5,000 2.3 s; submit of the
  7,000-change draft 3.7 s, its commit 1.6 s. nandi's 10,000 defaults are two
  uploads into one draft.

### 11.3 Station links on the map, and `platform_count`

The map ties every station in view to each of its platforms with a thin line,
so it is plain which stops belong to which station.

- Drawn from zoom 15 when **Stations** and the new **Station links** tick of the
  Show control are on (`mapLayers.links` of the editor's preferences, remembered
  like the others), to the platforms that are drawn — so not while Stops is off,
  and the control says so. The lines are in the pane under the markers and take
  no clicks.
- The open station's lines — or the open platform's station's — stand out; the
  rest are faint. On **Coordinates to review** the reviewed stop's station stands
  out, on **Stations to review** the suggestion's own station once it exists;
  both pages draw the lines for every station in view, since they are part of
  the map's stop layer.
- They follow the active draft through `js/overlay.js`: a stop or station the
  draft moves is tied where the draft puts it; a stop a drafted station change
  takes in is tied to that station (also one the draft creates), one it takes out
  is not. Each of those is drawn in the draft's amber, dashed, and the stop's
  tooltip says it joins or leaves the station "in draft …, not live".
- Data: the stops the map already loads for its area (`parent_station`). The stop
  rows of a list and of a detail carry **`platform_count`**, so the map knows
  whether it has all of a station's platforms; only when it has not does it read
  `GET /feeds/{g}/stops?station=<id>` — or `GET /feeds/{g}/stops/{id}` when the
  station itself is outside the area — once per station, feed and page session,
  at most four at a time, never again on a pan. A stop or station page the person
  opens fills the same cache from what it read. A server without
  `platform_count` is asked once per station in view.

Settled while implementing:

- `platform_count` counts live (not deleted) platforms; it is on every row of
  `/stops` and on `/stops/{id}` (where it equals `children.length`), and is not
  part of a change's `before`.
- A failed read is remembered for 30 s and then tried again; nothing is cached
  for it.

### 11.4 Dashboard

1. **Stop page, stop editor, New stop; station page, station editor, New
   station**: a "Description" textarea (500 at most, with a counter). The
   platform label is offered to every stop, in a station or not, with the
   placeholder "Towards <next stop>" and the help "What passengers see as the
   platform or direction at this stop…". Both go through the ordinary draft
   change and show as pending in the draft (`js/overlay.js`, "Changes the platform
   label, description"), the live value beside them. Putting a drafted value back
   to what is live is sent too, so the draft's change follows the form.
2. The platform label and the description are in the stop panel's header, in the
   hover titles of the lists of stops (a station's stops, "Other stops within 60
   m", same-named stops nearby), in the marker's tooltip on the map, and in the
   draft's diff.
3. **Import**: a fourth kind, "Stop details (platform label, description)" —
   template `stop_updates-template.csv` (`stop_id, platform_code, description,
   name`), parsed in the browser, previewed with `dry_run: true` in the same
   table (plus a "Stop now" column from each row's `stop`) and on a map of the
   stops the file names, "N unchanged, not added" among the counts, then "Add N
   changes to draft". A file whose every row is unchanged says "Nothing to add".

Tests: `tests/editor_stop_details_flow.rs` (registered in
`scripts/editor_flow_test.sh`); `dev/ui_smoke.mjs` `round5Flows` (`node
dev/ui_smoke.mjs --round5` runs only these) against `dev/mock_server.py`
(`seed_round5`, `bulk_stop_updates`).

## 12. Webhooks, and knowing when an edit is live everywhere (2026-09-18)

GIMS calls a URL when something happens to a feed. It is general plumbing — a
webhook row picks one `event`, and the dispatcher delivers it exactly once with
retries — but it exists for one problem in particular.

**The problem.** The frontline layer is static files on S3 behind CloudFront,
rebuilt and invalidated by a Jenkins job. That job has to run *after* an edit is
live on every pod, not when it was committed. A commit bumps `gtfs_feed.version`
and each pod notices within its poll interval, so for a few seconds the fleet is
mixed. Fire on commit and a pod still holding the previous version can answer the
request that the freshly invalidated CloudFront passes through — and CloudFront
caches that stale answer again, for as long as its TTL says.

**The answer.** Each pod reports the version it has loaded, and the webhook fires
once every live pod is at the committed version. No sidecar: a sidecar would have
to infer a pod's cache state from outside, and the process that owns the cache
can simply say.

```
commit ──▶ gtfs_feed.version = N
             │
   each pod polls (5 s), rebuilds the feed, then writes its own row:
             ▼
   gtfs_pod_feed_state   pod-a → N     pod-b → N-1     pod-c → N
             │                            ▲ not there yet: nothing fires
             │  …one poll later, pod-b reaches N and the fleet settles
             ▼
   every pod tries to INSERT the delivery; the unique index lets one through
             ▼
   that pod POSTs the webhook ──▶ Jenkins ──▶ rebuild S3 + invalidate CloudFront
```

### 12.1 Events

| `event` | fires when | typical use |
| --- | --- | --- |
| `feed_in_sync` | every live pod is serving the committed version, and has been for `settle_seconds` | rebuild a downstream cache |
| `feed_committed` | a draft was committed, at once, without waiting for the pods | notify a chat channel |
| `feed_reload_failed` | a pod could not load a version and is serving older data | alert |
| `release_requested` | never on its own: only when an approver presses **Release to Nandi** | start the Jenkins job that builds and releases Nandi |

A webhook only ever fires for a version that appeared **after** it was
configured, so adding one to a quiet feed does not immediately trigger a
rebuild.

### 12.2 Exactly once, without a leader

Every pod runs the same dispatcher and they all notice the same moment. They all
try to insert the delivery row; the partial unique index on `(webhook_id,
feed_version) WHERE kind = 'event'` lets exactly one through, and only that pod
sends the request. There is no leader to elect and nothing to fail over. A
delivery claimed by a pod that dies mid-request is reclaimed by another pod after
`CLAIM_STALE_SECONDS`, so a kill costs a retry, not a delivery.

Skipped versions are normal. If two commits land faster than the pods reload,
the fleet settles on the newer one and only that version gets a delivery — one
invalidation per settled state, not one per commit.

### 12.3 What holds a delivery back, and what gives up

- **A laggard pod** — any live pod below the committed version. The delivery
  waits. `GET /feeds/{g}/cache-state` names it.
- **A silent pod** — no heartbeat for `stale_after_seconds` (default 60). It is
  treated as gone, not as a laggard: otherwise one dead pod would suppress every
  future delivery in silence.
- **A pod on preprocessed data** — counted as neither. It is healthy, but this
  feed's version means nothing to it.
- **No live pod at all** — never fires. Firing would tell the frontline to
  rebuild from data nothing is actually serving.

After `give_up_after_seconds` (default 1800) an undelivered version is recorded
as an **abandoned** delivery, with the laggards named. It is deliberately not
fired anyway: rebuilding a downstream cache from a fleet we know is inconsistent
is the failure this whole mechanism exists to prevent. The abandonment is
visible in the dashboard and the log; press **Test** once the fleet is healthy.

### 12.4 Credentials

`url` and every value in `headers` may contain placeholders:

- `${NAME}` / `${env:NAME}` — an environment variable **of the pod**, which is
  where the credential lives: in the Kubernetes secret the pod already mounts.
- `${event:field}` — `gtfs_id`, `feed_version`, `event`, `delivery_id`,
  `webhook`, `pod_count`, `fired_at`.

So a Jenkins hook is stored as

```
https://<jenkins host>/job/frontline-rebuild/buildWithParameters?token=${JENKINS_TOKEN}&FEED=${event:gtfs_id}
```

The token is never written to the database, never returned by the API, and never
reaches the audit log. An **unresolved** placeholder fails the delivery rather
than sending the literal text, and is caught when the URL is saved, not at the
first delivery. An error message has the URL and its query string removed before
it is stored.

The request body is the built-in JSON payload (`event`, `gtfs_id`,
`feed_version`, `delivery_id`, `webhook`, `pod_count`, `fired_at`) unless `body`
is set, in which case that object is sent with `${...}` resolved in every string
leaf. `GET` sends no body.

### 12.5 Where a webhook may point

A URL's host must match the **allow-list** — checked when it is saved and again
when the request is about to go out, because the list can be tightened after a
webhook was configured. An entry written `.example.com` matches that domain and
its subdomains.

The allow-list, and the on/off switch beside it, are the *webhook policy*, and
they live in **two places with one rule between them**: the
`gtfs_webhook_settings` row wins, and the dhall config is only the seed used
while no row has been saved. That is exactly how `gtfs_feed.data_source`
supersedes the static `gtfs_db_feeds` list (section 1), deliberately — this
system answers "which of these two wins" once, not twice.

```dhall
gtfs_webhooks_enabled = True,                                -- the seed
gtfs_webhook_allowed_hosts = [".internal.svc.movingtech.net"],
gtfs_pod_id = None Text,   -- defaults to $POD_NAME, then the hostname
```

An admin edits the policy on the Delivery page (`#/delivery`), which writes the
row; it is read by every pod **on each version poll**, so turning webhooks on, or
adding the host that a delivery has been failing on, takes effect within a poll
interval with no restart and no configmap edit. `check_host` reads the same live
list at the moment of the request, so a host removed from it stops being called
by webhooks that were configured while it was there.

Empty allow-list means no webhook can fire, whether the switch is on or off: the
feature fails closed, and turning it on before deciding where it may point is a
legal half-step that sends nothing. With the switch off pods do not even report
their cache state, so a deployment that has neither the row nor
`gtfs_webhooks_enabled = True` is completely unaffected by all of this.

A host is a plain host name (`jenkins.example.com`), or one with a leading dot
for a domain and its subdomains (`.example.com`). No scheme, port, path, space or
wildcard — none of those could ever match, so they are refused as the typos they
are (400 `invalid_host`) rather than quietly stripped. Entries are lowercased,
trimmed and de-duplicated, and the list holds at most 64.

**Why this is not a draft change.** Everything about a *feed* goes through a
draft a second person approves. A webhook is not feed data, and a draft would not
address the actual risk, which is GIMS being pointed at a host it should not
call. That is answered by the allow-list, by the policy being an **admin's** to
change, and by every change being audited (`webhook_created`, `webhook_updated`,
`webhook_deleted`, `webhook_tested`, `webhook_settings_updated`, the last
carrying the whole policy before and after).

**What this gives up.** Before the row existed, the deployment was a hard ceiling:
an admin chose the URL, and could not widen the list it had to sit inside. That
ceiling is gone. A compromised or careless admin account can now add a host and
point GIMS at it without anyone editing the configmap, and the audit row is what
you have afterwards rather than a second pair of eyes beforehand. It was traded
knowingly: the list is one ops discover they need an entry in *while a delivery is
failing*, and an engineer editing a shared configmap and restarting every pod was
both slower and, in practice, less reviewed than it looked. The credential is not
part of the trade — a URL's secret stays a `${PLACEHOLDER}` resolved from the
pod's environment (12.4), so a host added here cannot be handed a token the pods
do not already hold for it.

`gtfs_pod_id` must differ per pod. Two pods sharing one id overwrite each other's
heartbeat, the fleet looks smaller than it is, and a webhook fires early.

### 12.6 API

| | |
| --- | --- |
| `GET /feeds/{g}/cache-state` | viewer+. The feed's version, each pod's loaded version, `in_sync`, and `waiting_for` |
| `GET /webhook-settings` | viewer+ → `{policy, config: {enabled, allowed_hosts}, max_allowed_hosts}`. `config` is the deployment's seed, shown so the page can say what saving takes over from |
| `PUT /webhook-settings` | **admin**. `{enabled?, allowed_hosts?}` → the same shape. Only the fields sent are changed; the rest keep what is in force. Audited `webhook_settings_updated` |
| `GET /feeds/{g}/webhooks` | viewer+. The rows, plus `policy` and `events` |
| `POST /feeds/{g}/webhooks` | **admin**. `{name, event?, url, method?, headers?, body?, enabled?, …}` → 201 |
| `PATCH /webhooks/{id}` | **admin**. Only the fields sent are changed |
| `DELETE /webhooks/{id}` | **admin** |
| `POST /webhooks/{id}/test` | **admin**. Queues a `kind = 'test'` delivery, sent like a real one, which does not consume the version's delivery |
| `GET /feeds/{g}/webhook-deliveries?limit=` | viewer+. History with status, attempts, response code and error |

`policy` everywhere is the one in force: `{enabled, allowed_hosts, active,
source: "database"|"config", updated_at, updated_by}`. `source` says which of
the two it came from — the row, or the deployment seed that is still standing in
for one — and `active` is `enabled && allowed_hosts` non-empty, which is the
condition anything fires under.

Errors: `host_not_allowed`, `invalid_url` (a placeholder that cannot be
resolved), `invalid_host` (an allow-list entry that is not a host name),
`invalid_event`, `invalid_method`, `invalid_headers`, `out_of_range`,
`duplicate_name`, `webhooks_inactive`, `webhook_not_found`.

Retries: 30 s, 1 m, 2 m, 4 m, 8 m, then every 15 m, up to `max_attempts`
(default 5). The receiver here is a build system, so retrying for a long while
beats dropping the request: a missed delivery means CloudFront serves yesterday's
data until someone notices.

### 12.7 Schema and tests

`db/gtfs_editor/0013_webhooks.sql` — `gtfs_pod_feed_state`, `gtfs_webhook`,
`gtfs_webhook_delivery`. Safe to run twice. **Apply it before rolling out an
image with `gtfs_webhooks_enabled = True`**; without it the pods log one line and
carry on serving, and no webhook can fire.

`db/gtfs_editor/0016_webhook_settings.sql` — `gtfs_webhook_settings`, the policy
row of 12.5. One row, ever: `singleton boolean PRIMARY KEY CHECK (singleton)`,
because the policy is the deployment's and a second row would raise the question
of which one is in force. Safe to run twice. Without it every pod falls back to
the dhall values — the state before this existed — and logs that once.

Tests: `tests/editor_webhook_flow.rs` and
`tests/editor_webhook_settings_flow.rs` (both registered in
`scripts/editor_flow_test.sh`) run the whole path against a real Postgres and a
real HTTP receiver — two pods dispatching at the same instant to prove the
delivery goes out exactly once, and a saved policy turning the feature on, taking
the deployment's own host away and stopping a call at send time. The fleet
arithmetic, the precedence rule, the host validation, the placeholders and the
backoff are unit tested in `src/services/webhook.rs`.

## 15. Feed access — who may work on which feed (2026-09-21)

Until now a user's role applied to every feed. With other cities' feeds moving
into these tables, a Kolkata operator must not draft, approve or even browse
Chennai's drafts, and the other way round.

**The rule.** An **admin** is global: every feed at every role, plus users,
grants, webhook settings and the self-approval override (section 2), all as
before. Everyone else works on a feed only through a **grant** on that feed, and
the grant carries the role they hold there — `viewer < editor < approver`,
ordered as before. No grant: the feed does not exist for them. **Only admins
grant and revoke**; there is no per-feed admin.

### 15.1 Schema — `0018_feed_access.sql`

```sql
CREATE TABLE gtfs_editor_feed_access (
    user_id     uuid        NOT NULL REFERENCES gtfs_editor_user (user_id) ON DELETE CASCADE,
    gtfs_id     text COLLATE "C" NOT NULL REFERENCES gtfs_feed (gtfs_id),
    role        text        NOT NULL CHECK (role IN ('viewer', 'editor', 'approver')),
    granted_by  uuid        REFERENCES gtfs_editor_user (user_id),
    granted_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, gtfs_id)
);
CREATE INDEX gtfs_editor_feed_access_feed_idx ON gtfs_editor_feed_access (gtfs_id);

ALTER TABLE gtfs_editor_user ADD COLUMN kind text NOT NULL DEFAULT 'person'
    CHECK (kind IN ('person', 'system'));
```

- **Backfill** (same migration, `ON CONFLICT DO NOTHING`): every non-admin user
  gets a grant on `chennai_bus`, when that feed row exists, at the role they hold
  today. It is the only feed anyone has edited, so nobody loses anything and
  nobody gains a feed.
- **`gtfs_editor_user.role` keeps its column and values.** From 0018 only
  `admin` means anything. `viewer` / `editor` / `approver` on a non-admin stay as
  they were, so an older image rolled back onto this database still works; this
  image ignores them. The dashboard calls such a user a "member".
- **`kind = 'system'`** marks an account no person signs in with — the MTC sync
  of section 16.8. It has no TOTP secret, is never a bootstrap admin, and every
  sign-in path refuses it (403 `account_disabled`) even if an SSO identity with
  its email turned up. It shows in drafts and the audit log under its display
  name. Only migrations create one; admins grant it feeds like anyone else.

### 15.2 Checks

`Ctx::feed_role(g)` is the caller's role on feed `g`: `Admin` for an admin, else
the grant's role, else none. Grants are loaded with the user on every request (one
join), so a grant or a revocation takes effect on the caller's next request;
sessions are not ended.

- A path with `{gtfs_id}` checks that feed. A path keyed by an object resolves
  the object's feed first: `/change-sets/{id}` and everything under it,
  `/station-proposals/{id}`, `/position-reviews/{id}`, `/webhooks/{id}`.
- No grant: 403 `no_feed_access`, `details: {gtfs_id}` — for reads and writes
  alike, and for an id that belongs to a feed the caller cannot see (404 stays for
  what does not exist in a feed they can see). Grant too low: 403
  `role_required`, as today.
- **The role each endpoint needs does not change**; only where it is looked up
  does. Admin-only stays admin-only: `feed_config` changes, users, grants, webhook
  settings, and a feed's webhooks (they call out of the cluster).
- `GET /feeds` lists the feeds the caller may see, each with `my_role`; an admin
  sees every feed.
- Maker-checker stays per set: an approver on a feed approves other people's sets
  there, never their own. The admin self-approval override is unchanged.
- A revoked user's open drafts stay. Others with access to the feed can see,
  edit, submit or discard them; the revoked user cannot open them.

### 15.3 API

| method | path | body → response |
|---|---|---|
| GET | `/auth/me` | adds `is_admin` and `feeds: [{gtfs_id, role}]` (an admin: every feed, `role: "admin"`) |
| GET | `/users` | each item adds `kind` and `feeds: [{gtfs_id, role, granted_by_email, granted_at}]` |
| POST | `/users` | `{email, display_name?, admin?: bool, feeds?: [{gtfs_id, role}]}` → 201. The old `{role}` body still works: `role: "admin"` means `admin: true`; any other value creates a member with no grants |
| PATCH | `/users/{user_id}` | `{admin?: bool, status?}`; the old `{role}` still works the same way. An admin still cannot demote or disable themselves. A demoted admin has no grants until given some |
| PUT | `/users/{user_id}/feeds/{gtfs_id}` | admin; `{role}` → the user. Creates or changes the grant. 400 `invalid_role`, 400 `admin_has_all_feeds` for an admin, 404 `feed_not_found` |
| DELETE | `/users/{user_id}/feeds/{gtfs_id}` | admin → 204; 404 when there was no grant |

Audit (rows carry the feed, so the feed's own history shows who was let in):
`feed_access_granted`, `feed_access_changed`, `feed_access_revoked` with
`{user_id, email, gtfs_id, role_before, role_after}`, and `user_admin_changed`
for promoting or demoting an admin.

### 15.4 Dashboard

- The feed switcher lists only `/auth/me`'s feeds, and preselects the only one.
  A signed-in user with none sees "You have no feeds yet — ask an admin", not an
  empty dashboard.
- Admin → Users: one row per user, one column per feed, each cell a role picker
  (none / viewer / editor / approver), and an Admin switch per user. System
  accounts are labelled as such.
- Every role badge and every disabled button reads the role on the current feed.

### 15.5 Tests

`tests/editor_feed_access_flow.rs` (registered in `scripts/editor_flow_test.sh`):
two feeds; users at every level on one and none on the other. Every endpoint group
answers 403 `no_feed_access` across feeds and `role_required` within one;
object-keyed paths resolve their feed (feed B's change set opened by id from a
feed-A-only session); a revocation bites on the next request with the same
session; the backfill gives `chennai_bus` grants equal to the old roles; a system
account cannot sign in.

Settled while implementing (feed access, 2026-09-21):

- **The backfill runs once**: only when `0018` creates the table, as `0017`'s
  headsign backfill does. A second run cannot hand `chennai_bus` back to someone
  an admin has revoked since. The test runs the migration file itself twice in a
  scratch schema.
- **A change set named in a body or a query is resolved too**, not only the
  object of the path: the station-proposal approvals (one and bulk), a review's
  move / split / merge, the review's what-if merge (`?change_set=`) and
  `polyline:osrm?change_set=`. The caller needs the endpoint's role on that set's
  feed as well, so an id from a feed they cannot see answers 403
  `no_feed_access` for that feed, never a `feed_mismatch` that names it.
- The body is still parsed before any check (a malformed one is 400 whatever the
  caller's access), as it was before for roles.
- `/auth/me`'s `feeds` items also carry `display_name`, which the switcher shows.
  `my_role` and `/auth/me`'s `role` for an admin are `admin`.
- `/users` items also carry `is_admin`. `POST /users`, `PATCH /users/{id}` and
  `PUT /users/{id}/feeds/{g}` all answer with one such item.
- `POST /users`: `admin` and `role` may both be sent only if they agree (else
  400 `invalid_role`). A member's `role` column is the old body's role when one
  was named, else `viewer` - what an older image rolled back would read. `feeds`
  refused: a role outside viewer / editor / approver is 400 `invalid_role`, a
  feed listed twice 400 `duplicate_feed`, an unknown feed 404 `feed_not_found`
  (`details.gtfs_id`), any feed for an admin 400 `admin_has_all_feeds`. Nothing
  is created when any of it is refused. `user_created` adds `admin` to its detail.
- `PATCH /users/{id}`: an empty body is 400 `nothing_to_change`; making a system
  account an admin is 400 `system_account`. **An admin holds no grants**:
  promoting a member deletes theirs, each audited `feed_access_revoked`
  (`role_after: null`) on its feed, so a later demotion leaves none, as 15.3
  says. A demoted admin's column becomes `viewer` unless the old body named
  another role. `user_admin_changed` has no `gtfs_id` and detail `{user_id,
  email, admin_before, admin_after}`; `user_updated` (`{user_id, email, role,
  status}`) is still written for a status change, and for an old-body role on a
  member that changes nothing about access.
- `PUT` with the role the grant already has changes nothing and audits nothing;
  a changed role also moves `granted_by` / `granted_at` to the admin making it.
  `DELETE` for an unknown user is 404 `user_not_found`, with no grant 404
  `grant_not_found`. Every change of one user's access (grant, revoke, promote)
  locks that user's row first, so two admins' edits of the same person queue.
- **Discard and reopen keep their author-or-admin rule** (section 3), so of the
  "others" in 15.2 who may finish a revoked member's draft, editors and approvers
  on the feed see, edit and submit it, and only an admin discards it.
- `GET /webhook-settings` stays readable by anyone signed in, a member with no
  feeds included: the policy is the deployment's, not a feed's.
- A grant has no `ON DELETE` on its feed: a script that deletes a feed row (the
  flow tests, on their own feeds) deletes its grants first.
- In code, `auth::require(req, st, min)` is gone - a handler written against it
  no longer compiles, rather than skipping the feed. A handler asks for
  `signed_in`, `require_feed(g, min)`, `require_object(object, min)` (a change
  set, proposal, review or webhook; its feed looked up first) or
  `require_admin`; `Ctx::feed_role`, `require_feed_role` and `is_admin` do the
  rest.
- Dashboard: a role badge beside the feed switcher, and the account menu, read
  the role on the chosen feed; a draft opened by its address reads the role on
  the draft's own feed. A 403 `no_feed_access` while the page is open re-reads
  `/auth/me`, and when the chosen feed is gone the dashboard moves to the first
  one still held (or the no-feeds screen) and says so. The Add person form gives
  a role on the chosen feed, or Admin; the grid does the rest. System accounts
  show "Never signs in", and their Admin switch is off.

## 16. Trips, stop times and service calendars (2026-09-21)

The rest of a feed moves into these tables: its trips, their stop times, the days
they run and headway-based service. The tables then hold the whole timetable,
not just the metadata around it, and it is edited through drafts like everything
else. Measured before designing it:

- **chennai_bus** — only the 52,606 trip start times are real data. Every stop
  time after the first is `start + 135·i` (15 s dwell, 120 s to the next stop) on
  all 1,315,546 hops, one stop order per route. MTC's own schedule rows carry a
  `running_time` for 74% of the regular trips (median 18 km/h; about 15% longer
  than the formula), which nandi has never read.
- **Other feeds are not shaped like that.** BMRC runs up to 18 stop orders on one
  route, Delhi Metro and Kolkata Metro 6, Chennai Metro and Kochi 4. BMRC's
  busiest stop order has 459 trips taking 80–106 minutes on 17 different
  timings; Delhi Metro has 663 timings over 55 stop orders. Kolkata bus and the
  Mumbai metros are headway-based (`frequencies.txt`); BMRC, Chennai Metro and
  Chennai suburban use `calendar_dates.txt`.

So the model is general and chennai_bus is its simplest case: one pattern per
route, no stored timing, one service.

### 16.1 The model

- A route has one or more **patterns** — stop orders. Pattern 1 is the stop list
  every route already has in `gtfs_route_stop`; metro and suburban routes add
  more (short turns, express runs). The **public pattern id is computed**, the
  way `gtfs_preprocessor.py` computes it —
  `{g}:{route}:{md5(served stop ids joined by "|")[:8]}` — so it is never stored
  and a DB feed serves the same ids the preprocessed one did. Editing a pattern's
  stops changes its public id, exactly as a rebuild would.
- A **timing profile** belongs to one pattern: an arrival and a departure offset
  for each of its served stops, in seconds from the trip's reference time. It is
  stored once and shared by every trip that runs to it. chennai_bus needs none
  (its 3,888 timings are all the default below); Delhi Metro's 21,825 trips need
  663; every other feed together about 3,250.
- The **default timing** of a pattern is not stored: stop `i` arrives at
  `i·(run + dwell)` and departs `dwell` later, the last stop departing when it
  arrives, with the feed's `default_run_s` (120) and `default_dwell_s` (15). It
  is the generator's formula to the second. A trip with no profile runs to it.
- A **trip** is a pattern, a profile (or the default), a service, a direction and
  a reference time, plus optional frequency windows. **Its stop times are its
  reference time plus the profile's offsets.** Nothing per stop per trip is
  stored.
- A **service** is days of the week, a date range, and dates added or removed.

### 16.2 Schema — `0019_trips.sql`

```sql
-- Several stop orders per route. Every existing row is pattern 1.
ALTER TABLE gtfs_route_stop ADD COLUMN pattern_key smallint NOT NULL DEFAULT 1
    CHECK (pattern_key > 0);
ALTER TABLE gtfs_route_stop ADD COLUMN pickup_type   smallint CHECK (pickup_type   BETWEEN 0 AND 3);
ALTER TABLE gtfs_route_stop ADD COLUMN drop_off_type smallint CHECK (drop_off_type BETWEEN 0 AND 3);
ALTER TABLE gtfs_route_stop ADD COLUMN timepoint     smallint CHECK (timepoint IN (0, 1));
-- primary key becomes (gtfs_id, route_id, pattern_key, sequence)

CREATE TABLE gtfs_pattern (
    gtfs_id       text COLLATE "C" NOT NULL,
    route_id      text COLLATE "C" NOT NULL,
    pattern_key   smallint    NOT NULL CHECK (pattern_key > 0),
    name          text,                       -- ops' label: "short turn to Majestic"
    direction_id  smallint    CHECK (direction_id IN (0, 1)),
    row_version   integer     NOT NULL DEFAULT 1,
    updated_at    timestamptz NOT NULL DEFAULT now(),
    updated_by    text,
    PRIMARY KEY (gtfs_id, route_id, pattern_key),
    FOREIGN KEY (gtfs_id, route_id) REFERENCES gtfs_route (gtfs_id, route_id) ON DELETE CASCADE
);
-- backfilled: pattern 1 for every route

CREATE TABLE gtfs_timing_profile (
    gtfs_id       text COLLATE "C" NOT NULL,
    route_id      text COLLATE "C" NOT NULL,
    pattern_key   smallint    NOT NULL,
    profile_key   integer     NOT NULL CHECK (profile_key > 0),
    arrival_s     integer[]   NOT NULL,       -- one per served stop, in sequence order
    departure_s   integer[]   NOT NULL,
    label         text,                       -- "peak", "MTC 70 min"
    source        text        NOT NULL CHECK (source IN
                  ('import', 'mtc_running_time', 'manual', 'interpolated')),
    row_version   integer     NOT NULL DEFAULT 1,
    updated_at    timestamptz NOT NULL DEFAULT now(),
    updated_by    text,
    PRIMARY KEY (gtfs_id, route_id, pattern_key, profile_key),
    FOREIGN KEY (gtfs_id, route_id, pattern_key)
        REFERENCES gtfs_pattern (gtfs_id, route_id, pattern_key) ON DELETE CASCADE,
    CHECK (cardinality(arrival_s) = cardinality(departure_s) AND cardinality(arrival_s) >= 2)
);

CREATE TABLE gtfs_service (
    gtfs_id     text COLLATE "C" NOT NULL REFERENCES gtfs_feed (gtfs_id),
    service_id  text COLLATE "C" NOT NULL,
    monday boolean NOT NULL, tuesday boolean NOT NULL, wednesday boolean NOT NULL,
    thursday boolean NOT NULL, friday boolean NOT NULL, saturday boolean NOT NULL,
    sunday boolean NOT NULL,
    start_date  date,                         -- both NULL: a calendar_dates-only service
    end_date    date,
    label       text,
    row_version integer     NOT NULL DEFAULT 1,
    updated_at  timestamptz NOT NULL DEFAULT now(),
    updated_by  text,
    PRIMARY KEY (gtfs_id, service_id),
    CHECK ((start_date IS NULL) = (end_date IS NULL)),
    CHECK (end_date >= start_date)
);

CREATE TABLE gtfs_service_date (
    gtfs_id        text COLLATE "C" NOT NULL,
    service_id     text COLLATE "C" NOT NULL,
    service_date   date     NOT NULL,
    exception_type smallint NOT NULL CHECK (exception_type IN (1, 2)),
    PRIMARY KEY (gtfs_id, service_id, service_date),
    FOREIGN KEY (gtfs_id, service_id) REFERENCES gtfs_service (gtfs_id, service_id) ON DELETE CASCADE
);

CREATE TABLE gtfs_trip (
    gtfs_id       text COLLATE "C" NOT NULL,
    trip_id       text COLLATE "C" NOT NULL,
    route_id      text COLLATE "C" NOT NULL,
    pattern_key   smallint    NOT NULL,
    profile_key   integer,                    -- NULL: the pattern's default timing
    service_id    text COLLATE "C" NOT NULL,
    direction_id  smallint    CHECK (direction_id IN (0, 1)),
    ref_s         integer     NOT NULL CHECK (ref_s BETWEEN 0 AND 172799),
    headsign      text,
    short_name    text,
    block_id      text,
    shape_id      text,                       -- GTFS shape_id as the feed has it; no shapes table yet
    wheelchair_accessible smallint,
    bikes_allowed smallint,
    sort_key      integer     NOT NULL,       -- source order; a route's example trip is its first
    source        text        NOT NULL CHECK (source IN ('import', 'mtc', 'editor')),
    source_ref    jsonb,                      -- MTC: {schedule_trip_detail_id, schedule_number, service_type_code}
    updated_at    timestamptz NOT NULL DEFAULT now(),
    updated_by    text,
    PRIMARY KEY (gtfs_id, trip_id),
    FOREIGN KEY (gtfs_id, route_id, pattern_key)
        REFERENCES gtfs_pattern (gtfs_id, route_id, pattern_key),
    FOREIGN KEY (gtfs_id, route_id, pattern_key, profile_key)
        REFERENCES gtfs_timing_profile (gtfs_id, route_id, pattern_key, profile_key),
    FOREIGN KEY (gtfs_id, service_id) REFERENCES gtfs_service (gtfs_id, service_id)
);
CREATE INDEX gtfs_trip_route_idx ON gtfs_trip (gtfs_id, route_id, pattern_key, sort_key);

CREATE TABLE gtfs_frequency (
    gtfs_id      text COLLATE "C" NOT NULL,
    trip_id      text COLLATE "C" NOT NULL,
    start_s      integer  NOT NULL,
    end_s        integer  NOT NULL CHECK (end_s > start_s),
    headway_s    integer  NOT NULL CHECK (headway_s > 0),
    exact_times  smallint NOT NULL DEFAULT 0 CHECK (exact_times IN (0, 1)),
    PRIMARY KEY (gtfs_id, trip_id, start_s),
    FOREIGN KEY (gtfs_id, trip_id) REFERENCES gtfs_trip (gtfs_id, trip_id) ON DELETE CASCADE
);

ALTER TABLE gtfs_feed ADD COLUMN trips_source       text    NOT NULL DEFAULT 'preprocessed'
    CHECK (trips_source IN ('preprocessed', 'db'));
ALTER TABLE gtfs_feed ADD COLUMN default_run_s      integer NOT NULL DEFAULT 120;
ALTER TABLE gtfs_feed ADD COLUMN default_dwell_s    integer NOT NULL DEFAULT 15;
ALTER TABLE gtfs_feed ADD COLUMN schedule_sync      text    NOT NULL DEFAULT 'none'
    CHECK (schedule_sync IN ('none', 'mtc'));
ALTER TABLE gtfs_feed ADD COLUMN sync_running_times boolean NOT NULL DEFAULT false;
ALTER TABLE gtfs_feed ADD CONSTRAINT gtfs_feed_trips_need_db
    CHECK (trips_source = 'preprocessed' OR data_source = 'db');

ALTER TABLE gtfs_route ADD COLUMN schedule_source text NOT NULL DEFAULT 'sync'
    CHECK (schedule_source IN ('sync', 'editor'));

CREATE TABLE gtfs_sync_run (
    run_id        uuid        PRIMARY KEY DEFAULT gen_random_uuid(),
    gtfs_id       text COLLATE "C" NOT NULL REFERENCES gtfs_feed (gtfs_id),
    run_key       text        NOT NULL,       -- "2026-09-22" for the daily run; "manual:<uuid>"
    started_at    timestamptz NOT NULL DEFAULT now(),
    finished_at   timestamptz,
    status        text        NOT NULL CHECK (status IN ('running', 'no_change', 'drafted', 'failed')),
    change_set_id uuid        REFERENCES gtfs_change_set (change_set_id),
    summary       jsonb,
    UNIQUE (gtfs_id, run_key)
);
```

The migration also widens `gtfs_change.entity` to add `pattern`,
`timing_profile`, `route_trips` and `service`. Safe to run twice. (The sync's
system account comes with the sync, in `0020_mtc_sync.sql` — section 16.8.)

**Every query that means "a route's stop list" gains `pattern_key`.** Code that
takes no pattern means pattern 1, so everything written before this section keeps
its meaning.

Settled while implementing:

- **Pattern 1 exists for every route, whoever inserts the route.** The backfill
  makes it for the routes there are, and a trigger (`gtfs_route_pattern_one`,
  `AFTER INSERT ON gtfs_route`) for every route after - the editor's
  `route/create`, and nandi's seeders, which write `gtfs_route` rows directly and
  would otherwise leave a route whose trips have nothing to reference.
- **A stop row belongs to its pattern**: `gtfs_route_stop (gtfs_id, route_id,
  pattern_key)` references `gtfs_pattern` with `ON DELETE CASCADE`, so deleting
  a stop order takes its rows (and, through `gtfs_timing_profile`'s own foreign
  key, its profiles) with it. The primary key is rebuilt only when it does not
  have `pattern_key` yet, so a second run does not rebuild the index.
- `gtfs_trip.shape_id` (text, nullable) is carried in and out as the feed has it
  (`mumbai_suburban` sets it on all 134 trips); there is no shapes table yet.
- `gtfs_touch_row` bumps `row_version` on `gtfs_pattern`, `gtfs_timing_profile`
  and `gtfs_service` too: those rows are the base of a `pattern`,
  `timing_profile/delete` and `service` change, as a stop's is of a stop change.
- **0019 goes on a database before the build that reads it**, like 0012 and
  0017: the loader selects `pattern_key` and `trips_source`, so a DB feed fails
  to load (and serves its preprocessed data) on a database without them.
- What "means pattern 1" and what looks at every stop order, query by query:
  - **pattern 1** - the editor's row loaders unless given a pattern
    (`load_route_rows`, `load_routes_rows`, `load_routes_read_rows`, and so
    `rows_hash`, the route detail's `rows` and `stop_count`, a draft's route
    preview, a bulk `route_stops` upload's base), the route list's
    `stop_count`, the route context (reviews along the route, detours), a
    coordinate review's calls and neighbouring stops, the `polyline:osrm`
    waypoints, and the GIMS loader of a feed whose trips are preprocessed.
  - **every stop order** - whether a stop is in use (`stop/delete` refuses a
    stop only a short turn calls at), a `stop/merge` (it switches the stop on
    every stop order, and checks for a stop called twice in a row per stop
    order), and the counts of routes calling a stop, which count routes, not
    rows. A stop's `routes` list and a merge's `affected` list every call; an
    entry about another stop order than the route's stop list says which
    (`pattern_key`, `pattern_keys`), so a feed with only pattern 1 reads exactly
    as it did.
- A route row's GTFS fields - `stop_headsign`, `pickup_type`,
  `drop_off_type`, `timepoint` - are read and written only where a row has
  them: a stop list without any serialises, and hashes, exactly as it did, so
  the `base_rows_hash` every open draft carries stays valid.

### 16.3 Building a trip's stop times

For trip `t` on pattern `p`, the served rows of `p` (not ROUTE CORRECTION, JUMP
STOP or HIDDEN STOP) in sequence order, stop `i`:

```
arrival_i   = t.ref_s + offsets.arrival[i]
departure_i = t.ref_s + offsets.departure[i]
offsets     = t's profile, or the pattern's default timing (16.1)
```

- The **start time** a person sees is `arrival_0`. A profile imported from a
  feed starts at 0; after an edit that removes a pattern's first stop it may not
  (16.4, "Stop lists and stored timings"), which is why the column is `ref_s`
  and not a start time: removing a first stop must not rewrite every trip.
- Times past 24:00 are allowed and written as GTFS writes them (`26:07:15`).
- `stop_headsign` comes from the row's own `stop_headsign`, or the feed's
  `headsign_source` fallback (section 1); `pickup_type`, `drop_off_type` and
  `timepoint` from the row.
- A trip with frequency windows is exported with its `frequencies.txt` rows; its
  stop times are its reference run, as GTFS defines.
- A stop's `stop_sequence` is its position among the pattern's served stops,
  1 to n - what GIMS already serves as `i + 1`. Feeds whose GTFS numbers stops
  otherwise (gaps, from 0) are renumbered by the importer only when asked to,
  and it says so.

### 16.4 Change types

| entity / op | `after` | validation |
|---|---|---|
| `route_stops` / `replace` | as section 3, plus optional `pattern_key` (default 1) and optional per-row `stop_headsign`, `pickup_type`, `drop_off_type`, `timepoint` | as section 3, per pattern; the fare-stage rules only on a feed with fare stages (below). Replacing pattern `k > 1` that does not exist creates it |
| `pattern` / `update` | `{pattern_key, name?, direction_id?}` | pattern exists |
| `pattern` / `delete` | `{pattern_key}` | error `pattern_in_use` while any trip runs it; pattern 1 cannot be deleted while the route exists |
| `timing_profile` / `replace` | `{pattern_key, profile_key?, arrival_s: [...], departure_s: [...], label?, base_hash}` | one offset per served stop of the pattern (`profile_length_mismatch`); `arrival ≤ departure ≤ next arrival` (`timing_goes_backwards`); a hop faster than 100 km/h or slower than 2 km/h in straight line is a **warning** (`timing_implausible`). No `profile_key` creates one |
| `timing_profile` / `delete` | `{pattern_key, profile_key}` | error `profile_in_use` while any trip runs to it |
| `route_trips` / `replace` | `{trips: [...], base_trips_hash}` — the route's whole trip list | below |
| `service` / `create` | `{service_id, days: {monday..sunday}, start_date?, end_date?, label?, dates?: [{date, exception_type}]}` | ids as for stops; dates ISO `YYYY-MM-DD`; `end_date ≥ start_date`; no day and no added date is the **warning** `service_never_runs` |
| `service` / `update` | the same fields, all optional; `dates`, when sent, replaces the list | same |
| `service` / `delete` | `null` | error `service_in_use` while any trip uses it |
| `route` / `update` | adds `schedule_source: "sync" \| "editor"` | — |
| `feed_config` / `update` | adds `trips_source`, `default_run_s`, `default_dwell_s`, `schedule_sync`, `sync_running_times` | admin only, as section 3; `trips_source: "db"` needs `data_source: "db"` (`trips_need_db`) |

A `route_trips` trip is `{trip_id?, pattern_key, profile_key?, service_id,
direction_id?, start_time, headsign?, short_name?, block_id?, shape_id?,
wheelchair_accessible?, bikes_allowed?, frequencies?: [{start_time, end_time,
headway_s, exact_times?}], source_ref?}`. `start_time` is `H:MM:SS` or `HH:MM`
and becomes `ref_s` so that the first stop arrives at it. A trip without
`trip_id` gets `{route_id}-ed-{8 hex}`; one sent back keeps its id, `sort_key`
and `source`. A `trip_id` is 1-128 characters with no `:` and no control
characters (`/` is allowed: bhubaneswar and sambalpur have 5,125 such ids, and
GIMS percent-decodes it on `/trip/{id}`). Rules: `trip_id` is unique in the
feed, not only the route (`trip_id_taken`); the pattern and profile exist and
match (`pattern_not_found`, `profile_not_found`); the service exists
(`service_not_found`); `start_time` is between 00:00:00 and 47:59:59
(`invalid_time`); frequency windows lie within 00:00:00-48:00:00 and do not
overlap (`frequency_overlap`); two trips of one route on the same
pattern, service and direction at the same start are a **warning**
(`duplicate_departure`). Conflicts use `base_trips_hash` like `route_stops` uses
`base_rows_hash`. As everywhere, only problems the edit introduces block it.

**Stop lists and stored timings.** When a `route_stops` change alters a pattern
that has stored profiles, every one of its profiles is carried over in the same
change, so a trip never runs to offsets that no longer line up:

- stops kept (matched in order by stop id) keep their offsets;
- an inserted stop gets an arrival interpolated between its kept neighbours by
  straight-line distance, and the pattern's median dwell; one inserted before the
  first or after the last kept stop is placed at the speed of the nearest hop;
- a removed stop's offsets go; removing the first stop leaves the rest where they
  were, so every trip keeps its clock times (16.3).

The change's validation then carries the warning `timing_interpolated` with the
number of profiles and stops that were estimated, and its preview shows the new
times. Trips on the default timing need nothing: the formula follows the list,
which is exactly what chennai_bus does today when a stop is added. A stage
change that alters routes carries their profiles over the same way, and says so
the same way.

A profile that does not time the stops the pattern served was made for another
list. chennai_bus's profiles were imported against each route's own rows
(`gtfs_route_stop`), and once the feed was served from its stages (migration
0027) most of them timed no list a route served: on master 2,957 of its 3,681
routes, and every stage edit touching one was refused with
`profile_length_mismatch`. Such a profile is now carried over from the route's
own rows when it times them - the stops they share keep their imported times -
and otherwise spread over the new stops: the first stop and the running time to
the last are kept, and the stops between are placed by distance with the
profile's median dwell. Either way the change carries the warning
`timing_rebuilt` and the profile's `source` becomes `interpolated`.
`profile_length_mismatch` is left only for a profile of a single stop.

**Fare rules only for fare-stage feeds.** The stop-list rules about MTC's fare
stages - `fare_stage_mismatch`, `first_stop_not_stage`,
`intermediate_before_stage`, `stage_decreases`, `stage_name_missing` - apply
only when the feed's `headsign_source` is `fare_stage`. A feed with no fare
stages sends `stage_no` 0 and `stage_name` "" and is not blocked by them. That a
stop exists, is live and is not a station, `stop_repeated` and `too_few_stops`
apply everywhere.

Settled while implementing:

- `entity_key` is the route for `pattern`, `timing_profile` and `route_trips`
  (the stop order and profile are in `after`), and the service id for
  `service`; a `service/create` may leave either out, like a stop's create.
- **Shape and rule.** What a change's own fields get wrong is refused when it is
  added (400 `invalid_change`, `details.code`): a malformed trip or frequency
  window, a start time that is not a time (`invalid_time`), a trip id with `:`,
  offsets that are not whole seconds within ±47:59:59, an arrival list and a
  departure list of different lengths or shorter than two
  (`profile_length_mismatch`), offsets that go backwards
  (`timing_goes_backwards`), a service's dates out of order or given one without
  the other (`invalid_dates`). What depends on the tables is a finding of the
  draft, checked when the draft replays: the pattern, profile and service exist
  once earlier changes of the draft apply, the number of offsets against the
  pattern's served stops, `trip_id_taken` against every other route's trips at
  that point in the draft, a start the profile would put before 00:00:00 once
  its first offset is taken off (`invalid_time`).
- **Ids and keys a change leaves out are written into it when it is added**, so
  a reviewer - and every later change of the draft - sees them: a trip's id
  (also on a PUT, and by a bulk upload's real run), a new profile's
  `profile_key` - the next after the pattern's live profiles and the ones
  earlier changes of the draft name - with `base_hash` the hash of nothing
  (`4f53...b945`, section 5's constant, also the hash of an empty trip list).
- A trip `source` is `import`, `mtc` or `editor`: a new trip takes the change's
  (default `editor`; a bulk upload's are `import`), and one already on the route
  keeps its own. The trips read also carries `sort_key`, `ref_s` and `source`;
  a trip sent back with them is accepted and they are ignored. A new trip is
  sorted after the route's last, in list order; `source_ref` sent replaces the
  stored one, left out keeps it.
- `base_trips_hash` is sha256 of the route's trips (every stored field, their
  frequency windows included) in `sort_key` order; a profile's `hash` sha256 of
  its offsets and label. `pattern/update`, `pattern/delete`,
  `timing_profile/delete`, `service/update` and `service/delete` conflict on
  `base_row_version`, the row's `row_version` when the change was added (none
  for a row an earlier change of the draft creates).
- `timing_profile/replace` may carry `source` (`import`, `mtc_running_time`,
  `manual`; default `manual` - `interpolated` is written only by a carry-over)
  and replaces the whole profile: a `label` left out is cleared.
  `timing_implausible` is one warning per profile naming its hops; a hop of no
  time over no distance says nothing and is left alone.
- `pattern/delete` of pattern 1 is the error `pattern_one`. Deleting another
  stop order takes its rows and profiles with it.
- A service's `days`: on a create, a day left out is false; on an update, only
  the days sent change. `start_date` and `end_date` are sent together, and both
  `null` makes a calendar_dates-only service. A service that never runs is
  allowed - chennai_bus's `chennai_bus_service_2`, all days 0, carries the 8
  GraphQL-only stub trips of routes 543001, 546001, 598001 and 918001 - with the
  warning `service_never_runs`.
- `feed_config`: a setting the feed already has is a warning -
  `data_source_unchanged` as before, `feed_config_unchanged` for the others -
  and the conflict check compares each setting the change sets with its
  `before`. Each setting other than `data_source` that a commit switches is
  audited `feed_config_changed`, `{gtfs_id, setting, from, to, change_id,
  change_set_id}` (the dashboard's history needs a label for it in
  `ACTION_LABEL`; until then it reads "Feed config changed").
- **The carry-over.** Kept stops are the longest common subsequence of the old
  and new stop ids, so a stop a loop calls at twice is matched twice. Stops
  inserted between two kept ones share the time from the first's departure to
  the second's arrival by straight-line distance, each waiting the median dwell
  of the profile (the last stop's zero left out) when that fits, and none when
  it does not. Before the first or after the last kept stop the speed is the
  nearest kept hop's, else the profile's overall speed. The new last stop
  departs when it arrives. A profile any of whose stops were estimated becomes
  `interpolated`; stops only removed are carried over without a warning,
  nothing having been estimated. A stop list left with fewer than two served
  stops leaves the profiles as they are: it is an error of its own and cannot be
  committed.
- `route_stops/replace` writes a row's `stop_headsign` and boarding fields and
  rewrites only the stop order it replaces. It used to drop the headsign of
  every row it rewrote, which on a feed seeded with headsigns (section 1) erased
  them.
- **Reads** the new changes need: the route detail (`GET
  /feeds/{g}/routes/{route_id}` and a draft's route preview) adds
  `pattern_key`, `patterns: [{pattern_key, pattern_id, name, direction_id,
  row_version, stop_count, rows_hash, trip_count}]`, `profiles:
  [{pattern_key, profile_key, label, source, arrival_s, departure_s,
  row_version, hash}]`, `trip_count` and `trips_hash`; `GET
  /feeds/{g}/routes/{route_id}/patterns/{k}` is the same detail with stop order
  `k`'s rows; `GET /feeds/{g}/routes/{route_id}/trips` is `{route_id,
  trips_hash, trip_count, items}` in change shape; `GET /feeds/{g}/services`
  lists the services with their dates and trip counts; and a draft's previews
  `.../preview/routes/{route_id}/patterns/{k}` and `.../trips` show them with
  the draft applied.
- The dashboard edits pattern 1 and sends a row's GTFS fields back as it read
  them; a change it finds to update in place is the one for the same stop
  order.

### 16.5 Bulk kinds

`POST /change-sets/{id}/bulk` (section 5) gains:

| `kind` | row | becomes |
|---|---|---|
| `route_trips` | `{route_id, trip_id?, pattern_key, profile_key?, service_id, direction_id?, start_time, …}` — one trip | one `route_trips/replace` per route, its rows in upload order |
| `timing_profiles` | `{route_id, pattern_key, profile_key, stop_sequence, arrival_offset, departure_offset}` — one stop of one profile; `stop_sequence` is the stop's position among the pattern's served stops, 1 to n | one `timing_profile/replace` per profile |
| `services` | `{service_id, monday..sunday, start_date?, end_date?, date?, exception_type?}` — one row per date, each repeating its service's days | one `service/create` or `update` per service |
| `route_stops` | adds optional `pattern_key`, `stop_headsign`, `pickup_type`, `drop_off_type`, `timepoint` | one `route_stops/replace` per (route, pattern) |

Same 5,000-row limit, dry run and one-transaction rules as section 5.
`timing_profiles` and `route_trips` may reference patterns, profiles and
services created earlier in the same draft. Section 19 adds `stop_merges`.

**Big drafts.** An import is thousands of changes, and `GET /change-sets/{id}`
answers every change with its `before` snapshot; at 10,000 changes that already
outlived Pomerium's 60 s. So the set endpoint takes `limit` / `cursor` for its
`changes` (default 200) and returns `change_count` and the validation summary
without them; the dashboard pages through. Importers keep each draft to about
5,000 trips.

Settled while implementing:

- `route_trips` columns: `route_id, trip_id, pattern_key, profile_key,
  service_id, direction_id, start_time, headsign, short_name, block_id,
  shape_id, wheelchair_accessible, bikes_allowed, frequencies, source_ref`;
  `frequencies` and `source_ref` are JSON, or JSON written as text (a CSV cell).
  Trips an upload brings are `import`s. A trip id is taken when another route
  holds it once the draft applies - live, unless the draft's trip list for that
  route drops it, or in that trip list - and a route this upload replaces holds
  nothing but what the upload gives it. A route whose trips the draft already
  replaces is the warning `route_already_in_draft`.
- `timing_profiles` columns add an optional `label` (the same on every row of
  a profile). Offsets are whole seconds. A profile's rows must run
  `stop_sequence` 1 to n over the pattern's served stops as the pattern stands
  once the draft applies, else every row of it is `profile_length_mismatch`;
  two rows for one stop are `duplicate_in_upload`. `base_hash` is the live
  profile's, and a profile the draft already writes is the warning
  `profile_already_in_draft`. `timing_interpolated` is not predicted by a dry
  run: it shows in the draft's own validation once a stop list change is added.
- `services` columns add an optional `label`. Day cells are `1` / `0` /
  `true` / `false`, blank being `0`. Rows of one service that disagree about
  its days, dates range or label are all `invalid_row`. The upload describes a
  service whole: an update sends all seven days, the range (both `null` when no
  row gives one) and the dates, which replace the list.
- `route_stops` groups by `(route_id, pattern_key)`; `base_rows_hash` is that
  stop order's live hash (the hash of nothing for one the route does not have),
  and the stage rules apply as a single change's do - only on a fare-stage feed.
- **Paging.** `GET /change-sets/{id}?limit=&cursor=`: `limit` defaults to 200,
  at most 500; the cursor is opaque. Every page carries the set's fields,
  `change_count`, its slice of `changes`, `stop_names` for that slice and
  `next_cursor` (null on the last page). Only the first page - no `cursor` -
  replays the draft: `validation`, `validation_summary: {errors, warnings}`,
  `conflicts` and `can_submit` are there and nowhere else, so paging through a
  draft replays it once. Every other response that carries a set - adding,
  editing or removing a change, submit, approve, a bulk import's real run -
  carries its first page. The replay no longer loads the changes' `before`
  snapshots, which only the conflict check of a `feed_config` change reads.
- The dashboard completes a paged set in one place, its API wrapper
  (`js/api.js`), so every screen still works on the whole list; the mock pages
  the same way, and `dev/ui_smoke.mjs` checks both on its draft of 1,200
  changes.

### 16.6 GIMS loader

A feed's `trips_source` decides where its trips come from, independently of its
metadata's `data_source`:

- **`preprocessed`** (every feed at first): unchanged — section 1, trips from
  the preprocessed patterns, only the longest pattern per route.
- **`db`**: patterns, trips and times come from these tables. Every pattern with
  at least one trip is served, with its computed public id (16.1); its `trips` are
  its trips in `sort_key` order, and its example trip is the first. `tripCount`
  is the route's trip count. `/trip/{id}` for a DB feed is computed from the
  trip (16.3) — no shard, no OTP call. `/example-trip` is the first trip.

**Parity is the acceptance test, as in section 1**: loaded with
`trips_source = 'db'` from tables imported out of a feed's current GTFS, every
public static API — routes, patterns, stops, `/example-trip`, `/trip/{id}` for
every trip — returns what the preprocessed load returns.
`scripts/parity_gtfs_db.py --trips` checks it per feed.

Settled while implementing:

- A pattern of a DB-trips feed is built exactly as the preprocessor builds it:
  its stops are the stop order's served rows with `stopSequence` 1 to n (16.3),
  its times its first trip's (reference time plus that trip's profile, or the
  feed's default timing), `desc` "Pattern for route {route}", and a route's
  patterns come in the order of their first trip by `sort_key` - which is the
  order the preprocessor meets them in `trips.txt`, and what decides a tie for
  the route's longest stop order (its start and end, its route-stop mapping).
  A route's `stopCount` counts the distinct stop codes of its patterns, and
  `tripCount` all its trips. A stop order no trip runs is not a pattern, and a
  route with no trip is not served; the feed's stops are still every stop a
  stop order of a live route calls at, plus each station with a platform among
  them, as for a feed whose trips are preprocessed.
- `/trip/{id}?gtfs_id=` of a DB-trips feed is computed from an index built with
  the feed (each trip's stop order, timing and reference time) - never read
  from a shard or OTP, and not cached, so an edit is answered on the poll that
  loads it. Its stops are numbered 1 to n and named as the feed's stops are.
  Its `source` is `"db"` (a preprocessed answer says `"preprocessed"`, and
  `"cache"` from the second call on); `source` and `lastUpdated` describe the
  answer, not the trip, and parity leaves them out. A trip id with a `/` in it
  is sent percent-encoded (`22B%2F1-1-OR_trip_1`) and found.
- A feed whose trips come from the tables needs no preprocessed data at all:
  the boot load, a snapshot boot and a first load by the poll all load it
  without one, and the boot builds its example trips (they were built only for
  preprocessed feeds).
- A trip on a profile that does not exist, or a profile with another number of
  offsets than its stop order has served stops, fails the feed's load - which
  keeps serving what it had - rather than being re-timed quietly. The editor
  never writes either.
- `trips_source = 'preprocessed'` loads exactly what it did: pattern 1, the
  preprocessed trips and shards.
- The parity tooling runs locally only: `scripts/parity_trips_fixture.py`
  builds a feed's GTFS from the tables (`gtfs`, so the preprocessed data and the
  tables describe the same feed) and fills the trip tables of a local test
  database from preprocessed data (`sql`, standing in for 16.7's importer);
  `cargo run --example parity_gims -- serve` is a GIMS with the public static
  APIs and none of the service binary's live-vehicle pollers (a parity run must
  not call a vendor's API); and `-- patterns` compares a feed's preprocessed
  patterns with the loader's, pattern by pattern, since no public API serves a
  pattern whole.
- Parity as built (local, 2026-09-21): chennai_bus - a GTFS built from its
  tables with the shipped schedule's 52,606 trips, preprocessed by nandi's
  preprocessor, against the same trips in the tables - and kochi_metro - the
  shipped feed, whose 450 trips run on 186 timing profiles over 8 stop orders,
  6 of them other than pattern 1. `parity_gims patterns`: 4,328 of 4,328 and 8
  of 8 patterns identical, none missing, extra or in another order.
  `parity_gtfs_db.py --trips`: every route (4,328 and 2) identical on
  `/route`, `/route-stop-mapping` and `/example-trip`, the feed-wide lists and
  `/cached-data` identical, and `/trip` identical for 502 and 450 trips. The
  run left out `encodedPolyline`: 10 chennai_bus routes carry a polyline in the
  tables that the generated GTFS has no shape for, and they differ in that key
  only - route metadata (section 1's parity), not trips.

### 16.7 nandi — GTFS out and GTFS in

Both are nandi scripts under `scripts/chennai-bus/editor/`. Neither writes the
feed tables; the importer adds changes to a draft through this API, like every
other tool.

- **`export_trips_from_db.py --feed g`** writes `trips.txt`, `stop_times.txt`,
  `calendar.txt`, `calendar_dates.txt` and `frequencies.txt` from the tables,
  sorted for a byte-stable output. In `GTFS_MAPPING_SOURCE=db` mode the Chennai
  build uses them instead of querying MTC: `generate_trips_from_db.py` keeps
  writing stops and routes, and stops writing trips, stop times and the calendar.
- **`import_gtfs_trips.py --zip Z --feed g`** reads a feed's GTFS and turns it
  into bulk uploads: services, then extra patterns, then timing profiles, then
  trips, grouped into drafts of at most ~5,000 trips. Patterns are the distinct
  stop orders of a route's trips (the preprocessor's rule); profiles are the
  distinct offset lists of a pattern's trips, and a pattern whose trips all match
  the default timing stores none. Before uploading it exports what it would have
  written and compares it with the zip — `trips`, `stop_times`, `calendar`,
  `calendar_dates` and `frequencies`, keyed by `(trip_id, stop_sequence)` — and
  refuses to upload if they differ, listing every field it cannot represent (for
  example `pickup_type` differing between trips of one stop order).
- **Realtime** (`chennai-bus-trip-updates.py`): resolves each waybill to the
  stored trip by route, service type, direction and start time instead of
  rebuilding a trip id from the waybill, takes stop times from the export, and
  writes GTFS-RT `time` as a POSIX timestamp (today it is seconds since midnight).

### 16.8 The MTC sync (chennai_bus)

A feed with `schedule_sync = 'mtc'` gets a draft each day proposing what changed
in MTC's schedules. It runs inside GIMS, which already reads MTC's operational
database (`database_url`) and holds the editor code, so it needs no new
credential and nobody's session.

- **When**: daily at `gtfs_mtc_sync_time` (dhall, default `"04:00"` IST), on
  exactly one pod — the pod that inserts `gtfs_sync_run (gtfs_id, run_key =
  today)` first runs it; the others see the row and skip. An admin can run it at
  once: `POST /feeds/{g}/sync` → 202 `{run_id}`; `GET /feeds/{g}/sync-runs` lists
  runs with their summaries.
- **What it reads**: the rows nandi's schedule SQL reads — waybills of the last
  45 days joined to `bus_schedule_trip_detail`, and every schedule row for an
  active route with no waybill in that window — in a read-only transaction with a
  statement timeout. Dead trips (`trip_type = 'dead-trip'`) are left out, as
  GIMS's own schedule queries already do; the deployed feed carries 62.
- **Matching**: a trip is the slot (route, service type, direction, start time).
  MTC's `schedule_trip_detail_id` for a slot changes from day to day without the
  timetable changing — one day in March, 619 of 737 "new" trip ids were exactly
  that — so the slot is the identity and the stored `trip_id` never changes. A new
  slot gets `{route}-{service type}-{UP|DOWN}-{smallest detail id in the slot}`,
  the id format the feed has always used. Several MTC schedules in one slot stay
  one trip, as today. MTC start times written with a dot (`5.10`) are read as
  05:10; the generator turned them into 00:00.
- **Scope**: routes with `schedule_source = 'sync'` only. A route MTC schedules
  that the feed does not have is listed in the run's summary, never created.
- **Running times**: with `sync_running_times` on, a trip whose MTC running time
  is positive and plausible (5–60 km/h over the pattern's straight-line length)
  runs to a profile "MTC N min" — the stops spread by straight-line distance so
  the last one arrives N minutes after the first, 15 s dwell — shared by every
  trip on that pattern with the same N. Otherwise the default timing. Off by
  default, so turning it on is its own reviewed change.
- **The account**: `0020_mtc_sync.sql` creates `mtc-sync` (`kind = 'system'`,
  section 15; it needs `0018`) with an `editor` grant on `chennai_bus`.
- **The draft**: one per run, titled "MTC schedule sync YYYY-MM-DD", created and
  submitted by `mtc-sync`: one `route_trips/replace` per route whose trips
  differ, plus the profiles they need. No difference, no draft (`no_change`). A
  previous sync draft still not approved is discarded when a new one is made
  (audited `change_set_superseded`); the new one carries everything. An approver
  approves and commits it like any other; the system account can never approve.
  Expected size: 29 routes changed in one day of March, 250 over 25 days.

### 16.9 Dashboard

- **Route page → Trips**: the route's trips by pattern and direction as a
  departure board (start time, service, profile); add, remove and shift
  departures; "every N minutes from … to …" adds a run of them; frequency windows
  edited in place.
- **Route page → Stops**: a pattern picker when the route has more than one; the
  timing of the selected profile beside each stop (arrival and hop minutes), with
  the total trip time; editing hop times makes or changes a profile.
- **Calendar** page: services with their days, dates and trip counts.
- **Drafts**: sync drafts carry a "MTC sync" badge; the list filters on it.
- **Feed settings**: the new `feed_config` fields, with the sync runs.

### 16.10 Rollout (chennai_bus first)

1. `0018` and `0019` on master; the image that reads them.
2. Import chennai_bus's services and trips from the shipped zip
   (`import_gtfs_trips.py`, about 11 drafts); approve and commit.
   `trips_source` still `preprocessed`.
3. Parity: `parity_gtfs_db.py --trips` for chennai_bus, and
   `export_trips_from_db.py` against the shipped zip, keyed. The only expected
   difference is `calendar.txt`'s start date, which the generator sets to the
   build date and the tables hold fixed.
4. A `feed_config` draft sets `trips_source = 'db'`; nandi's nightly build
   switches to the export.
5. A `feed_config` draft sets `schedule_sync = 'mtc'`. The first sync draft is
   the dead trips and the `5.10` times — reviewed on their own, not mixed into
   the migration.
6. Later: `sync_running_times`.
7. Other feeds, one at a time: import, round trip, parity, switch.

### 16.11 Not in this section

`pathways.txt`, `transfers.txt`, `levels.txt`, per-pattern `shapes.txt`, fare
tables, translations and attributions - every other file of the reference - are
section 18, which also loads every shipped feed into the tables and publishes a
feed's GTFS from them.
`station_eta` (live ETA between stop pairs, and PR #205's time bands on it) is a
separate thing — the live prediction, not the published timetable — and stays
where it is.

### 12.6 Release to Nandi (2026-09-23)

GIMS follows a commit by itself (pods poll `gtfs_feed.version`). Nandi does not:
its data is baked into images, so an edit is on Nandi only after an export, a
GTFS build, an image build and an autopilot release. The Delivery page's
**Nandi** section shows `version` against `released_version` and has a
**Release to Nandi** button (Approver, Admin).

`POST /feeds/{g}/release` queues one `kind = 'release'` delivery per enabled
`release_requested` webhook, for the committed version, and audits
`release_requested`. Refused, in this order: `webhooks_inactive` (400),
`no_release_webhook`, `nothing_to_release` (`released_version >= version`),
`release_in_progress` (409) - a release delivery from the last 3 hours (the
release job's timeout; the Nandi build itself runs well past half an hour) that
is pending or delivered and whose version is not yet released. A failed
delivery never blocks; a stuck build stops blocking after 3 hours. The check
and the insert run under the feed lock, so two clicks queue one release.
A release webhook has no **Test**: its URL is a real prod release, and Test
would skip every check above (`release_webhook_untestable`).
`GET /feeds/{g}/cache-state` carries the same verdict as `release`
(`released_version`, `released_at`, `last_request`, `can_release`, `reason`).

**Master or prod.** Master and prod share this database, so the press records
its target on the delivery (`gtfs_webhook_delivery.target`): `master` when the
deployment's dhall sets `is_master = True`, else `prod`. The URL passes it on as
`${event:target}`, so whichever pod sends the request, Jenkins releases the
Nandi the button was pressed for. `released_version` is prod's: a master
release never records one, so on master `nothing_to_release` does not apply and
only a request not yet delivered counts as in progress.

The webhook starts nandi's own pipeline (`ny-internal/nandi/main`) with
`releaseFromEditor` on, through that pipeline's Generic Webhook Trigger (nandi's
`docs/RELEASE.md`):

    POST https://<jenkins>/generic-webhook-trigger/invoke
    header  token: ${env:NANDI_WEBHOOK_TOKEN}
    body    {"cause": "GTFS editor ${event:gtfs_id} v${event:feed_version}",
             "releaseFromEditor": true, "nandiTarget": "${event:target}"}

The trigger reads the parameters from the JSON body only. It ignores a query
string, so `invoke?releaseFromEditor=true` starts a build with
`releaseFromEditor` off (nandi/main #708). Leave `deployNormalNandiToProd` and
`deployNormalNandiToMaster` out of the body: the job refuses them with
`releaseFromEditor`.

**For prod** (2026-12-31) that pipeline does not build: it starts the nightly
GTFS release and ends. The nightly job releases what is committed and not yet
released - the feed's planner, then GIMS's data - and records it in
`released_version`, so a press is that release, without the wait. Before this a
press only pushed images, for a planner this feed's riders no longer used, and
left the rest to a person.

**For master** it builds. Its first stage runs `release_from_db.sh` with
`MARK_RELEASED=false`, then commits and pushes the zip and fails unless
`origin/main` holds it, so every image is built from the new zip; the build ends
by naming the image for someone to release. The nightly job starts the same
pipeline with the releases on, and once they are `COMPLETED` it runs
`export_mapping_from_db.py --mark-released`: `released_version` therefore never
moves for a build or a rollout that failed. Jenkins needs the secret-file
credential `nandi-chennai-bus-env` (the generator's `.env`) and push access for
the ny-jenkins key. A pipeline registers its trigger when it runs, so until main
has built a Jenkinsfile with the trigger the webhook answers that no job
matched.

## 17. A map line from GPS (2026-09-21)

A route's map line is `gtfs_route.encoded_polyline` (Google polyline, precision
5) and `polyline_source`. Only 10 of chennai_bus's 5,567 routes have one, and the
one way to get one - a road route through the stops (`polyline:osrm`) - failed
on master with "OSRM could not route through these stops" and no reason. The
buses know the way even where the stops or the router's map do not, so the
editor can now also propose the path this route's buses actually drove.

```
POST /feeds/{g}/routes/{route_id}/polyline:gps?change_set=
```

Editor role, like `polyline:osrm`. With `change_set` it asks about the route as
that draft has it (its route number and its stops); without, the live route.
Nothing is written: the dashboard puts the line into the draft as a `route`
change with `polyline_source: "gps"`, exactly as it does the OSRM suggestion,
and it goes live when someone else approves and commits the draft.

```json
{
  "route_id": "115",
  "encoded_polyline": "…",
  "polyline_source": "gps",
  "saved": false,
  "evidence": {
    "from": "2026-09-16", "to": "2026-09-22", "days": 7, "days_read": 7,
    "days_unread": 0, "stopped": "enough", "read_seconds": 6.5,
    "route_number": "12G", "stops": 46,
    "bus_days": 12, "bus_days_read": 12, "pings": 71075, "points_read": 30625,
    "truncated": false, "queries": 6,
    "buses": 7, "runs_seen": 94, "runs_used": 55,
    "stop_coverage": 0.978,
    "matched": "osrm", "matched_share": 0.992, "osrm_detours_skipped": 3,
    "osrm_off_path_skipped": 0,
    "points": 1747, "length_m": 38050, "cached": false,
    "consolidation": {"cells": 3120, "cells_kept": 2410, "samples_off_corridor": 212,
                      "degraded": false, "runs_same_direction": 31, "runs_opposite_direction": 0}
  }
}
```

| field | meaning |
| --- | --- |
| `from`, `to` | the service days (Indian time) read: today back to the oldest day read |
| `days`, `days_read`, `days_unread` | how far back it looks (the configured lookback), how many of those days it read, and how many the time ran out for |
| `stopped` | `enough` - every day read, and `enough_bus_days` among them; `lookback` - every day read, fewer bus-days than that; `budget` - the time for reading ran out before every day, or every track, was read (17.4) |
| `read_seconds` | wall time spent reading ClickHouse |
| `route_number` | the route's `short_name`, which is how the pings name the route |
| `bus_days`, `bus_days_read`, `pings`, `points_read` | bus-days found, those whose tracks were read, the raw pings behind them, the averaged points they became |
| `buses` | distinct vehicles among the runs used |
| `runs_seen`, `runs_used` | bus runs found (split at feed gaps and terminal dwells), and those that passed this route's stops in order |
| `stop_coverage` | share of the route's served stops within 30 m of the line |
| `matched` | `osrm` - snapped to roads all through; `partial` - some stretches kept the GPS geometry; `none` - OSRM matched nothing or is not configured: the GPS path as recorded |
| `matched_share` | share of the line's length OSRM matched |
| `osrm_detours_skipped` | stretches OSRM matched with a loop the buses did not drive, where the GPS path was kept (17.3) |
| `osrm_off_path_skipped` | stretches OSRM matched onto another road than the buses', more than 40 m from the GPS path, where the GPS path was kept (17.3) |
| `osrm_error` | the first thing OSRM said, when something went wrong |
| `cached` | this answer came from the cache (17.4) |

Errors: `503 gps_unavailable` (GPS not configured, or not for this feed), `422
gps_no_route_number` (the route has no `short_name` to find its buses by), `422
gps_not_enough_stops` (fewer than two served stops with a position), `422
gps_not_enough_runs` (fewer than 3 runs passed the stops in order; `details` holds
the evidence counts above plus `min_runs` - with `stopped: "budget"` the reading
was cut short at its time limit before every day was read), `504
gps_timeout` (the backstop: the whole suggestion ran past its limit, 25 s by
default - only when ClickHouse does not stop a query at its
`max_execution_time`, or another suggestion held the pod's turn too long), `502
gps_query_failed` (ClickHouse answered with an error, or could not be reached).

### 17.1 Which runs count

A route NUMBER covers both directions and several variants, each its own
route_id, and the operator-entered label is sometimes wrong. An earlier attempt
that filtered by the number and averaged everything drew paths missing nearly all
their stops. So a run counts only if it passes **at least 70% of this route's
served stops, each within 60 m, in increasing sequence order**, with no more than
30 minutes between two stops it matched. That one rule rejects the other
direction (it meets the stops backwards), the other variants (they miss the stops
of the stretch they do not share) and a mislabelled bus (it misses most of them).
Close stops may be met up to 30 m out of order. A kept run is cut from its first
matched stop to its last.

Before that, a bus-day's points are cleaned: impossible jumps (over 110 km/h from
the last kept point) are dropped, and so are **spikes** - one or two points that
go more than 80 m off the line between their neighbours and come straight back.
An averaged 20-second point carrying one wild fix is exactly that, and no speed
limit catches it. The day is then split into runs at gaps in the feed longer than
10 minutes, and where the bus stood within 100 m for 5 minutes - a terminus -
cutting at the spot it stood, not at the edge of the radius. Runs under 10 points
or 1 km of extent are dropped.

### 17.2 Consolidation

The ideas are nandi's `scripts/chennai-bus/src/cleanup/s0_gps_ingest.py`, ported:

1. Every kept run is filled in every 15 m between its points (not across a gap
   of more than 600 m, which would be a guess). A point the bus reported weighs
   five times one filled in: between two pings 100 m apart a chord cuts every
   corner, and the ping is where the bus was.
2. A reference run is elected: the one through the most-travelled 30 m grid
   cells (log-weighted, distinct cells, so a bus stuck in traffic does not win).
3. Every sample of every run is placed along the reference **monotonically** -
   near where its previous sample was, or a little further on past a detour the
   reference took - starting near the run's first matched stop. That is what
   keeps a route that ends where it began from folding onto itself.
4. Within each grid cell, each separate pass (the same road driven out and back
   is two passes) becomes one weighted mean point. Passes that fewer than a
   quarter of the median number of runs went through (at least two, with four
   runs or more) are dropped: a detour one bus took is an order of magnitude
   thinner than the road they all drove. Fewer than 10 left and every pass is
   kept (`degraded: true`).
5. Passes at the same arc length (the two carriageways of one road) are merged,
   the line is ordered along the reference, oriented first stop to last, and
   simplified (Douglas-Peucker, 5 m).

On a synthetic fleet - ten runs of a 7 km corridor with right angles, a long
curve and a dog-leg, 8 m of noise and 2% wild fixes, plus runs the other way, a
variant that leaves half way and buses of another route under this label - the
line lands a median 2.0 m and a 90th percentile 5.2 m from the true road, covers
99% of it within 15 m and is within 0.5% of its length
(`editor::gps_line::tests::consolidated_line_lands_on_the_true_corridor`).

### 17.3 Snapping with OSRM

The consolidated path is resampled every 50 m and sent to OSRM
`/match/v1/driving` in chunks of at most 100 points overlapping by 8, with
`radiuses` 25 m, `overview=full&geometries=polyline&tidy=true&gaps=ignore`.
Neighbouring chunks meet in the middle of their overlap, and the chunks are
stitched point by point: between two points OSRM put in the same matching, the
matched road; a point it tidied away is bridged along the matching.

Where OSRM cannot match - a chunk that fails, or two points in different
matchings - that stretch keeps the GPS geometry. OSRM down or not configured, the
line is the GPS path as it is (`matched: none`).

OSRM also **invents detours**: a point put on the other carriageway, then a loop
through the next U-turn to reach it. On real 21G data a 1.9 km stretch came back
as an 8 km matching with confidence 0. A matched stretch longer than 1.5 times
the GPS stretch it stands for plus 60 m is therefore refused and the GPS
geometry kept (`osrm_detours_skipped`).

The length test cannot see a **side street**: a piece OSRM puts on a road
parallel to the buses', 50-75 m off and barely longer. 102KCT (route 22,
2026-W45) came back with a box down Subbu Street and a zigzag up a lane beside
Shastri Nagar 1st Main Road, with straight diagonals back across the blocks where
the next piece was refused - 342 m of its line more than 25 m from every one of
its 15 runs, which all drove the main road. Replaying its runs through the same
OSRM, every single run came back with 130-950 m of such pieces. So a matched
stretch with any point more than 40 m from the GPS stretch it stands for is
refused too, and so is a matching's first point that far from its GPS point
(`osrm_off_path_skipped`): OSRM moves a point at most 25 m (`radiuses`), and the
buses' own road, either carriageway, stays well inside 40 m. Replayed, route 22's
runs keep 0-210 m beyond 25 m, none beyond 36 m, at a matched share of 0.92
where it was 0.94.

`matched` is `osrm` when every chunk answered and at least 99% of the length was
matched.

### 17.4 Cost, safety and the cache

The pings are in ClickHouse, `atlas_kafka.amnex_direct_data`: a production
cluster that other teams share, read with a user that can write. GIMS reads it
only through `services::clickhouse_reader`, which enforces read-only three times,
as nandi's `ch_client.py` does:

- `readonly=2` is sent as a setting on every request, so the server refuses any
  write whatever the statement says (2, not 1, so that `max_execution_time` can
  still be set);
- a statement must open with `SELECT` or `WITH` and carry a `LIMIT`; a write
  keyword, `SETTINGS`, `FORMAT`, `INTO OUTFILE`, a `SYSTEM` command and the table
  functions that reach outside the cluster (`url()`, `s3()`, `remote()`, …, which
  readonly=2 still allows) are refused before anything is sent;
- a statement holding a `;` anywhere is refused.

It is unhurried: at most three queries at once per pod (one at a time until
2026-09-29), 350 ms between two starting, `max_execution_time` 30 s,
`max_threads=2` each, low `priority`; one suggestion (or day's trips, 17.8) at a
time per pod (a second waits for the first, and then finds its answer in the
cache when it was for the same route). Answers come back as `TabSeparated` (JSON
formats stall on this cluster), and the password goes as HTTP basic auth: it is
in no URL, log line, error message or `Debug` output, and a ClickHouse error
naming the user is scrubbed.

The table's sort key is the timestamp alone, so a route filter prunes nothing:
**every query is bounded by time first** - one day at most - and by `timestamp
<= now()` (device clocks emit far-future timestamps), then by the route label, a
box around the route's stops (+1 km), and a `LIMIT`. Raw pings are never pulled:

1. **Bus-days** - one query per day, every day of the `days` (7) read, three at
   a time, **today first**: which `deviceId`s carried the route number with at
   least 120 pings in the box that day, the busiest 4, with the first and last
   ping that carried it. Step 1 gets at most 12 s. `enough_bus_days` (12) are
   then taken across the days read - the busiest bus of each day, newest day
   first, then each day's second busiest, and so on - so the line draws on the
   whole week, not only its first days. A past day's answer cannot change: it
   is kept in the pod (4,096 route-days, the oldest dropped first) and never
   asked for again, by a suggestion or a day's trips.
2. **Tracks** - for each day chosen, three days at a time, that day's buses' pings, only
   from 45 minutes before the first ping that carried the number to 45 minutes
   after the last: in the box, labelled with this route number or with none (a
   quarter carry no label), averaged in ClickHouse to one point per 20 s, and
   packed one device-hour per row as `t,lat,lon|…`. An answer holds at most one
   row per device and hour, so the query's `LIMIT` is exactly devices × hours;
   where that would pass `page_rows` (100 - some network paths to the cluster
   stall above ~300 rows) the day is asked for in stretches of whole hours
   instead. **No stretch is read twice**: there is no `LIMIT … OFFSET` paging,
   which re-runs the whole scan for every page. Reading stops at 150,000 points
   (`truncated`).

**The route label** is matched as the column holds it: `routeNumber IN (…)`, a
list of spellings made from the route's `short_name` - every upper/lower case
combination of its letters (as typed, upper and lower when it has more than
six), each with and without one leading and one trailing space (`12G` → 8
spellings; ` 51AXCT` and `57Fct` are real ones). Tracks add `isNull(routeNumber)
OR routeNumber IN ('', …)` for the unlabelled pings. Rarer spellings (two spaces,
a stray dot) are missed: they were 0.16% of labelled pings in a day.

**The time budget.** The Google load balancer in front of the editor gives up
on a request after 30 s and answers 502 (Pomerium, behind it, the same), so the
whole suggestion answers within `timeout` (25 s, at most 27): reading stops 5 s
before it, leaving OSRM and the build their time; step 1 gets the first 12 s.
Each query is sent with `max_execution_time` = the time left (never more than
30 s), and a query is not started with less than 2 s left. When ClickHouse
stops a query at its limit (`TIMEOUT_EXCEEDED`, HTTP 408), or the time runs out
between queries, reading stops: the line is built from what was read, or the
answer is 422 `gps_not_enough_runs` with the counts - in both cases with
`stopped: "budget"`, and neither is cached, so the next click reads again. Past
days whose bus-days were read are kept, but a day whose query was stopped is
not, and every read starts again from today. So against a cluster slower than
the budget, asking again reads the same days and stops again. That is why the
dashboard asks in the background (17.10). 504 `gps_timeout` is left only as the
backstop.

**Why a week, three at a time (2026-09-29).** On master a suggestion read one
day: step 1 went a day at a time, one query at a time, and gave up going back
after 15 s, so a cold cluster answered today and nothing more. The whole
suggestion also counted on the 60 s once thought the proxy's, while the load
balancer's 30 s cut it off first (a dashboard import showed it: 30.2 s, then the
balancer's own 502 page). So the lookback is a week, every day of it read three
queries at a time, and the answer comes inside 25 s.

**Why.** On master the first version failed for route 2288 (12G) with `502
gps_query_failed`: "ClickHouse answered HTTP 408: Code: 159 TIMEOUT_EXCEEDED:
elapsed 30020 ms, maximum: 30000 ms". Its step 1 was one query over the whole 14
days. Measured on the real cluster with this reader's settings (readonly=2,
`max_threads=2`, `priority=10`), that query took 40.4 s with days 8-14 cold,
then 17.3, 10.9 and 4.9 s as the disk warmed: cold I/O over two weeks on two
threads. `lowerUTF8(trimBoth(ifNull(toString(routeNumber), '')))` made it worse
by converting every row of a LowCardinality(Nullable(String)) column: one
bus-day track query took 3.6 s with it and 2.2 s with an `IN` list. The fix
does not raise `max_threads` or the 30 s ceiling - it reads less.

Measured on real data from a laptop after the fix, 14-day lookback, the
defaults of the time (one query at a time, stopping once there was enough):

| route | days read | stopped | bus-days | queries | read | runs used | stop coverage |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 2288 12G, War Memorial → K.K. Nagar | 3 | enough | 12 | 6 (0.5-1.4 s each) | 6.5-6.9 s | 55 by 7 buses | 0.978, snapped by OSRM |
| 543001 P570S, Koyambedu → Siruseri | 4 | enough | 15 | 8 (0.8-1.3 s) | 8.7 s | 39 by 6 buses | 0.938 |
| 2143 118ET, one bus a day | 11 | budget | 11 | 22 (0.5-1.9 s) | 26.5 s | 63 by 1 bus | 1.0 |
| 5147 S318SP (intercity), no bus labelled | 14 | lookback | 0 | 14 (0.3-0.7 s) | 8.2 s | - (422) | - |

The cache is in memory, per pod, keyed by (feed, route, a hash of the route
number and its stops' ids and positions, the day). It keeps the GPS half - the
consolidated path and its counts, or "not enough runs" - and, once OSRM has
snapped it all through, the whole answer. A line OSRM failed to snap is not kept
as the answer: the next click tries OSRM again, from the cached GPS half, without
asking ClickHouse. Editing the route's stops or number changes the key. 256
entries, the oldest dropped first.

### 17.5 When the road route through the stops fails

`polyline:osrm` now asks OSRM `/route` in chunks of at most 25 waypoints that
overlap by one (the shared waypoint's point appears once in the line), within 25
s for the whole route and 12 s per request. The success answer is unchanged. A
failure is still `502 osrm_failed`, and now says why:

```json
{"error": {"code": "osrm_failed",
  "message": "OSRM could not route through these stops: there is no road near KOYAMBEDU (stop ab12cd, row 7)",
  "details": {"reason": "no_segment", "osrm_code": "NoSegment",
              "message": "Could not find a matching segment for coordinate 6",
              "leg": null, "from_stop_id": null, "to_stop_id": null,
              "from_sequence": null, "to_sequence": null, "from_name": null, "to_name": null,
              "waypoint": 6, "stop_id": "ab12cd", "sequence": 7, "stop_name": "KOYAMBEDU"}}}
```

| `reason` | when | where |
| --- | --- | --- |
| `no_segment` | OSRM found no road near a waypoint | `waypoint` (0-based, in the whole route), `stop_id`, `sequence`, `stop_name` |
| `no_route` | no road route between two waypoints; the failing chunk is asked leg by leg to find which | `leg` (from waypoint `leg` to `leg + 1`), `from_stop_id`, `to_stop_id`, `from_sequence`, `to_sequence`, `from_name`, `to_name` |
| `timeout` | OSRM did not answer in time | |
| `unreachable` | OSRM could not be reached | |
| `http_error` | any other answer (`osrm_code` is OSRM's `code`, or the HTTP status) | |

A waypoint is a served stop or a shaping marker (`ROUTE CORRECTION`, whose id is
its `marker_id`); jump and hidden stops are not on the bus's path. A route with
fewer than two positioned waypoints is `no_route` with that message. Run against
a local OSRM built from nandi's `chennai.osm.pbf`, 5,489 of chennai_bus's 5,567
routes get a line through their stops and 78 fail, all of them routes with fewer
than two positioned stops.

### 17.6 Config

An optional block in the GIMS dhall, and the password in the secrets dhall:

```dhall
gtfs_gps = Some
  { url = "https://clickhouse.internal:8443"   -- the HTTP interface, not 9000/9440
  , user = "gims_reader"
  , table = Some "atlas_kafka.amnex_direct_data"
  , days = None Natural                -- 7: how far back it looks
  , enough_bus_days = None Natural      -- 12: the bus-days a line is built from
  , feeds = Some [ "chennai_bus" ]
  , max_bus_days = None Natural         -- 30
  , page_rows = None Natural            -- 100
  , timeout_seconds = None Natural      -- 25, at most 27: the load balancer allows 30
  },
gtfs_gps_clickhouse_password = secrets.clickhouse_password,
```

Only `url` and `user` are required. Absent (the default, as in the dev dhall),
the endpoint is `503 gps_unavailable` and nothing else changes; so is a feed not
in `feeds`. An invalid block (a table name that is not `db.table`, `days` outside
1-60, a non-http URL) is logged at boot and leaves the feature off.
`timeout_seconds` is held to 10-27 s; the step-1 share (12 s, at most half) and
the time kept back for OSRM (5 s, at most a quarter) shrink with a shorter
timeout. The reader's three queries at once is `DEFAULT_MAX_CONCURRENT`, not
configured.

### 17.7 Schema, dashboard and tests

`db/gtfs_editor/0021_polyline_source_gps.sql` widens the `gtfs_route.polyline_source`
CHECK to `osrm, gps, manual, upload, imported` (`upload` is another branch's; the
union lets the two run in either order). Safe to run twice. **Apply it before an
image with this endpoint serves drafts**: without it, committing a draft that
holds a `gps` line fails on the CHECK.

The dashboard's route editor offers **Route through stops** and **Suggest from
GPS (last 7 days)** side by side (the days as `/auth/me` gives the feed's `gps`). A GPS line shows its evidence under it - "31
runs by 12 buses, 8–21 Sep, 94% of stops on the line, snapped by OSRM" - with a
warning when under 80% of the stops are on it; either failure shows the server's
reason and what to do about it. The line goes into the draft with `polyline_source:
"gps"`, never with the evidence.

Tests: `src/services/clickhouse_reader.rs` (the guard, readonly=2 and basic auth on
the wire, TSV, no password in `Debug`), `src/services/osrm.rs` (chunk plan,
stitching, the detour guard, the encoder against Google's example),
`src/editor/gps_line.rs` (run selection by direction and variant, cutting, gap
and dwell splits, the synthetic fleet, a loop route, the queries passing the
guard, the label spellings, and - against a fake cluster with a latency per
query - every day of the week read and the bus-days drawn from all of it, three
queries out at once and never more, a past day asked for once, reading back to
the lookback on a quiet route, the budget stopping the read on time, a day's
tracks never read twice, and a day's trips); `src/services/clickhouse_reader.rs`
also checks three slow queries overlap and their starts are spaced; `tests/editor_gps_line_flow.rs`, registered in
`scripts/editor_flow_test.sh`, against a fake ClickHouse and a fake OSRM on
localhost (every statement checked for readonly=2, a SELECT, a LIMIT and no
OFFSET, a time bound, a `max_execution_time` within the budget; one day per
bus-day query; partial, none, the cache, 422, 503, a server stopping a query at
its limit (422 `stopped: budget`, on time, not cached) and one that does not
(504), commit of a `gps` line, and each OSRM reason); `dev/ui_smoke.mjs --map-line` against the mock's `/__dev/map-line`
switch. `examples/gps_line_check.rs` runs the real pipeline read-only against the
real cluster for a few routes and writes GeoJSON to look at.

### 17.8 A day's trips from GPS (2026-09-29)

```
GET /feeds/{g}/routes/{route_id}/gps-trips?date=YYYY-MM-DD
```

Viewer role; reads only. For one Indian service day - today when `date` is left
out, at most 29 days back (`TRIPS_LOOKBACK_DAYS` 30, today included), never a
day to come (`400 invalid_date`) - steps 1 to 3 for that day alone: the busiest
20 buses carrying the route number in the box (at least 120 pings), their tracks
around the hours they carried it, and every run that passed the route's **live**
stops in order by the 17.1 rule. Those runs are the day's trips:

```json
{
  "route_id": "2288", "route_number": "12G", "date": "2026-09-28", "stops": 46,
  "trips": [
    {"device": "861…", "start": 1790563800, "end": 1790568900, "stops_matched": 44,
     "first_stop_id": "…", "last_stop_id": "…", "encoded_polyline": "…"}
  ],
  "evidence": {"buses": 9, "buses_read": 9, "runs_seen": 31, "runs_used": 22,
               "stop_share": 0.7, "pings": 90210, "stopped": "complete",
               "queries": 3, "read_seconds": 4.1, "cached": false}
}
```

`start` and `end` are when the run passed its first and its last matched stop
(unix seconds), `stops_matched` of the route's `stops`; the line runs from its
first matched stop to its last, as the bus drove it (not snapped). Trips come in
the order they started. A run the other way, a variant, or a bus under this
number on another road is not a trip of this route - it may well be one of
another. `stopped: "budget"` when the time ran out before every bus's track was
read: some trips may be missing, and asking again reads them. A past day's answer
is kept in the pod's cache, as a past day's bus-days are (17.4): it cannot change.
Errors as the line's: 503 `gps_unavailable`, 422 `gps_no_route_number` or
`gps_not_enough_stops`, 504 `gps_timeout`, 502 `gps_query_failed`; a day no bus
passed is 200 with no trips.

`/auth/me` says which feeds have GPS: each feed carries `gps: {days,
trips_days}` (the line's lookback and the trips' days), or `null`.

The dashboard's route page has **Trips from GPS** for a live route with a number
on such a feed: a day (today, back 29 days), **Show trips**, then the trips in a
table - from, to, bus, stops matched - and each on the map in its own colour.
Choosing one draws it thick and on top and fades the rest; **Hide trips** clears
them, as does leaving the page.

**Where the buses went (2026-12-07).** A day of "N buses ran route id X near
these stops, but none passed them in order" said nothing about what the buses
did. The answer now also carries `runs`: every run of every bus read (`bus_runs`
- the same cleaning, splitting and despiking as step 3, through
`prepared_runs`), trip or not:

```
runs: [{device, start, end, trips, stops_passed: [{n, stop_id}], encoded_polyline}]
```

`stops_passed` is every served stop the run came within `stop_radius_m` of, in
the order the bus passed them (a stop passed twice is listed twice), `n` its
place along the route from 1; `trips` how many trips step 3 took from the run,
0 when it did not pass enough of the stops in order; the line is simplified to
`RUN_SIMPLIFY_M` (8 m), a few kilobytes a run. **Show where the buses went (N
runs)** under the trips swaps the map and the table to the runs - from, to,
bus, what it was (*A trip*, *The other way* when it passed the stops mostly
last to first, *Too few stops in order*, *Near no stop*) and the stops it
passed by number, their names on hover and under the table for the run picked
- each drawn from a hollow dot where it started to a filled one where it ended.
A day with no trips but some runs opens on the runs. 24S in Bhubaneswar
(`HOQNiFlM`) was the case: its two buses' runs on 2026-12-07 were runs, not
trips, and this shows which way they went and which stops they skipped.

Tests: `src/editor/gps_line.rs` (`a_days_trips_are_the_runs_that_passed_the_stops_in_order`:
the synthetic fleet's nine forward runs of a day, in order, and none of its runs
back, variant or parallel road; a past day's trips kept; a day no bus ran;
`every_run_is_shown_with_the_stops_it_passed_in_its_own_order`: the trips are
the runs' trips, the four runs back passed the stops last to first and gave
none); `tests/editor_gps_line_flow.rs` (yesterday's four trips of `R_FWD` over
HTTP, a day to come, one past the lookback and not a date refused, the feed's
`gps` in `/auth/me`); `dev/ui_smoke.mjs --gps-trips` against the mock (the day
defaults to today and goes no later, three trips listed, one picked out; the
four runs, three of them trips and one the other way, a run picked out with its
stops by name; back to the trips, hidden again).

### 17.10 A map line from GPS in the background (2026-10-05) - `0025_gps_line_jobs.sql`

On 2026-10-05, route 2289 (12G) failed every time on master. Step 1's three
day-queries were each stopped by ClickHouse at 10 s, when it estimated they would
run past their `max_execution_time` of about 11 s. Nothing was read, the other
four days were never asked about, and the answer was 422 `gps_not_enough_runs`
with `days_read: 0, stopped: "budget"`. The same queries measured 0.5-1.4 s in
17.4. Asking again could not help: a stopped day is not kept, and each read
starts again from today.

So the suggestion is no longer held to a request's 30 s.
`POST .../polyline:gps?background=true` answers `202 {job_id}` at once and reads
with `gps_line::background_budget()`:

- 20 minutes in all (`BACKGROUND_TIMEOUT`), less than the 30 minutes after which
  a job counts as lost;
- half of that for step 1;
- 60 s held back for OSRM and the build.

Each query is given what is left, up to `MAX_QUERY_TIME` (5 minutes). The
reader's ceiling is now that, and a request's own budget still keeps its
queries within 25 s.

The job is a row of `gtfs_import_job` (18.15), of a new kind, `gps_line`, which
`0025` adds to the CHECK. Apply it before the image. The job runs on the worker
that took the request, where the GPS reader's HTTP connections live, and not on
a thread of its own as an import does. It still takes the pod's one-at-a-time
turn (17.4), so a second suggestion, or a day's trips (17.8), on that pod waits
for it. Its answer, or its error with `details`, is written to the row, and the
answer is cached as a request's is (17.4).

`GET /feeds/{g}/gps-jobs/{job_id}` (an editor of the feed) is the row:

- `running`;
- `done` with `report`, the line exactly as `polyline:gps` answers it;
- `failed` with `error {status, code, message, details}`;
- `lost`.

Any other kind of job, or another feed's, is 404 `job_not_found`. Each finished
job is logged under `[GTFS EDITOR GPS]`, with how long it took, `days_read`,
`stopped` and `read_seconds`, so a slow cluster shows in the logs.

The dashboard always asks in the background. It polls every 2 s and shows how
long it has been reading. "Stop waiting" stops polling: the job carries on, and
its answer is cached for the next click. Without `background` the endpoint
answers in the request, as before.

Tests: `tests/editor_gps_line_flow.rs`. A ClickHouse slower than the request's
budget fails in the request (`stopped: "budget"`) but gives a line in the
background, with every day read. A job that finds no line fails with its counts,
and an unknown job is 404. `editor-ui/dev/ui_smoke.mjs --map-line` runs every
map-line flow through the job against the mock, which answers a job after 2.5 s.

## 18. The whole GTFS reference, and every feed in the tables (2026-09-24)

Until now the editor held part of a feed: stops, stations, routes and their stop
orders, map lines, and since section 16 trips and calendars. Everything else a
feed ships - agency, feed_info, levels, pathways, transfers, shapes, fares v1 and
v2, areas, networks, translations, attributions, the Flex files - and many
columns of the files it did hold stayed in the zips nandi builds. This section
puts every file and field of the GTFS Schedule reference in the tables, editable
through drafts like everything else; loads every shipped feed from its zip; and
writes a feed's GTFS back out of the tables, byte-stable, for nandi to publish.

Decided with the owner before building:

- **First load.** A feed with no rows gets one audited `seed` transaction from its
  zip (18.4). Everything after that goes through drafts. A feed that already has
  rows - chennai_bus, edited through drafts since it was seeded from the MTC
  mapping - gets the rest of its zip through drafts (18.8), never a seed.
- **GTFS-Flex.** `locations.geojson`, `location_groups.txt`,
  `location_group_stops.txt` and `booking_rules.txt` are stored, edited and
  exported. A `stop_times` row that calls at a zone rather than a stop is an
  import finding and is not stored.
- **Dashboard.** All of it: the files, the section 16.9 trips and calendar
  screens, the review diffs, and import / export / the feed report (18.10).
- **Publishing.** nandi's release builds the zip with this exporter once a feed's
  trips are in the tables, on a nandi branch not pushed yet (18.11).

### 18.1 The reference as data (`src/gtfs/spec.rs`)

`FILES` lists the 32 files of the reference - the 30 `.txt` files, Fares v1 and
v2 included, and `locations.geojson` - with every field's type (id, text, URL,
email, phone, language, timezone, colour, currency code and amount, date, time,
integer and float ranges, latitude, longitude, enum, JSON), whether it is
required, optional or conditionally required (with the condition in words), and
which `file.field` it may name. Two fields are ours, not the reference's, and
say so (`extension`): `stops.info_json` (chennai_bus's and kolkata_bus's cluster
ids) and `feed_info.feed_id` (the gtfs_id nandi's preprocessor reads).

Each file is stored one of two ways. **Bespoke**: the editor's own tables -
`stops`, `routes`, `trips`, `stop_times` (as stop orders and timings),
`frequencies`, `calendar`, `calendar_dates`. **Record**: a table `gtfs_<entity>`
per file, with its key: the file's own id (`pathway_id`), a minted `row_id` for a
file with none (`transfers.txt`, keyed naturally on its reference fields), or
the feed itself (`feed_info.txt`). `GET /internal/gtfs-editor/gtfs-spec` serves
the whole registry; the dashboard builds its forms from it.

Values are canonical everywhere the editor keeps or compares them: dates ISO
`YYYY-MM-DD`, times seconds after midnight (a trip past midnight is `25:10:00`,
`48 * 3600` excluded), colours `#RRGGBB`, amounts as written. `from_text`,
`from_api`, `to_api` and `to_text` convert.

### 18.2 A zip, the model, the zip again (`src/gtfs/{read,model,write,compare}.rs`)

- **`read`** reads a zip as its files: a folder inside the zip (sambalpur,
  kolkata_metro), a byte order mark, CRLF, ragged rows, and macOS `._*` and
  `.DS_Store` litter are all taken as the preprocessor takes them. A file the
  reference does not have (sambalpur's `feed.txt`) is a warning, and left out.
- **`model`** is the feed as the tables hold it. A **pattern** is a route's stop
  order together with what each stop time says besides the time -
  `stop_sequence`, `stop_headsign`, pickup and drop-off, `timepoint`, continuous
  stopping, `shape_dist_traveled`, booking rules; trips of one stop order that
  differ in any of those are separate patterns, which GIMS serves as one (18.7).
  A route's first pattern is its longest stop order, the first on a tie, as the
  preprocessor picks it. A **timing profile** is a pattern's offsets from a trip's
  first arrival; a feed's default timing needs none. `stop_sequence` is kept
  only when it is not 1 to n. One past an `i32` (BMTC's start at 2553597249)
  cannot be kept: that trip's stops are numbered 1 to n, in the feed's order, with
  the warning `stop_sequence_too_large`, and `compare` takes the two numberings
  for the same. GIMS reads a preprocessed feed's the same way.
- **`write`** writes every file back, byte-stable: same model, same bytes.
- **`compare`** compares two feeds keyed and canonicalised per file (a blank
  `location_type` is 0, `5:30:00` is `05:30:00`); a key given twice is told apart
  by file order.

What the shipped feeds do that the reference forbids is **kept, with a warning**,
never dropped silently: kolkata_metro's 55 stops that are their own
`parent_station`, a trip whose times go backwards (kolkata_metro, 53 in
chennai_suburban), two stops of one trip with one `stop_sequence`
(chennai_metro's 2,775 trips), a trip that calls at one stop (chennai_bus's
150); tabs in bhubaneswar's names are text like any other. A value that cannot
be read in an optional field leaves the cell out (chennai_metro's `-1:59:35`); a
bad row of a record file leaves the row out (chennai_metro's pathway with
`is_bidirectional` "1x"); either is a warning naming file, line and field, and
the round trip expects it missing. A stop time with no time is an error (`untimed_stop_time`): the editor
keeps a time at every stop.

`gtfs_feed roundtrip --zip Z` reads, models, writes and compares one zip. **All 16
shipped zips round-trip with 0 differences.** `gtfs_feed compare --a Z --b Z`
compares any two.

### 18.3 Schema - `0023_gtfs_full_spec.sql`

- `gtfs_stop` gains `tts_stop_name`, `zone_id`, `stop_url`, `stop_timezone`,
  `wheelchair_boarding`, `level_id`, `stop_access` and `sort_key` (the stop's line
  in stops.txt: GIMS keeps the last of several stops that share a code, so the
  order is data). `location_type` widens to 0-4; the CHECKs that allowed a parent
  only on a stop and forbade a stop its own parent go, their rules becoming
  findings (18.6) so kolkata_metro's self-parents load.
- `gtfs_route` gains `route_desc`, `route_url`, `route_sort_order`,
  `continuous_pickup`, `continuous_drop_off`, `network_id`, `sort_key`;
  `gtfs_route_stop` gains `stop_sequence` (NULL is 1 to n), `continuous_*`,
  `shape_dist_traveled` and the booking rule ids; `gtfs_trip` gains
  `cars_allowed`; `gtfs_frequency.exact_times` may be NULL; a timing profile
  needs one stop, not two (chennai_bus's one-stop trips).
- `gtfs_feed.stops_scope`: `served` (the default; the loader serves the stops a
  route calls at, as it always has) or `all` (every stop and station, which is
  what the preprocessor emits for a feed built from its zip; a seed sets it).
- 25 record tables, one per record file, generated from the spec: their fields
  as columns, `row_id` for a file with no id of its own, a unique index on the
  natural key (with `coalesce` for its nullable parts), `sort_key`,
  `row_version`, `created_at`, `updated_at`, `updated_by`.
- `gtfs_touch_row` bumps `row_version` on any table that has one (it used to
  name its tables, so a new table would have silently lost optimistic locking);
  `gtfs_change.entity` widens to the record entities.
- One `gtfs_agency` row per existing feed, from `agency_name` and its routes'
  usual `agency_id`. No URL or timezone is made up: the feed report says they
  are missing (18.9), and a draft import fills them (18.8).

No hard foreign keys point at stops, routes, trips or agencies - those are
soft-deleted or replaced whole. References are checked as findings instead, a
deleted row counting as missing. Safe to run twice; **apply it before the image
that reads it**.

### 18.4 The seed: a feed with no rows (`src/editor/feed_io.rs`)

`import_zip` builds the model, then in one transaction takes the feed lock,
refuses a feed with any row (soft-deleted ones included, `feed_not_empty`) or an
open draft (`feed_has_open_drafts`), inserts every file in batches, reads the feed
back through the exporter and compares it with the zip, and commits only if
nothing differs. It sets `stops_scope = 'all'`, the feed's default timing, bumps
the version and audits `seed` with the zip's sha256, the counts and the
findings. A missing `gtfs_feed` row is made, named after the feed's agency
(`display_name`; the publisher is often a city body that publishes several
feeds - CUMTA publishes Chennai's bus and metro).

**Fare stages come from the headsigns (2026-10-05).** nandi writes a fare-stage
feed's stages into `stop_headsign`. A stage stop's headsign is
`{'fareStageNumber': 'N', 'isStageStop': true}`, and every other stop's is its
stage number (chennai.bus and kolkata.bus). A seed used to store every route stop
as a NEW STOP of stage 0 with no name. The stage stayed only inside the
headsign, so the editor showed no stages and had no fare rules to hold. Now, when
at least one headsign is that dictionary and every stop time's headsign gives a
stage, the seed (`fare_stages_of`):

- sets `headsign_source = 'fare_stage'`;
- makes each row a NEW STOP or an INTERMEDIATE STOP with its `stage_no`;
- names each stage after its stage stop, because GTFS has no stage names. A
  stage whose stage stop the zip leaves out (a jump stop is never in a zip) is
  named after its first stop;
- leaves `stop_headsign` empty wherever the stage gives back exactly the same
  text, so the served headsign follows the stage when it is edited. A headsign
  spelt any other way stays the row's own, and the zip still round-trips.

Any other feed is seeded as before, with `headsign_source = 'none'`. Read this
way, both shipped zips round-trip clean: kolkata.bus has 83 stage stops and no
fare finding. chennai.bus has 47,371 stage stops, plus 376 `fare_stage_mismatch`
findings, all of them stops after a jump stop the zip does not carry. The report
gives `stage_stops`.

`gtfs_feed import --db URL --zip Z [--gtfs-id G] [--seed]` (a dry run without
`--seed`), or `POST /feeds/{g}/import?seed=true` with the zip as the body (admin,
64 MB), or `POST /feeds` for a feed the editor does not have yet (18.14). The
report carries the feed report of the zip (18.9).

### 18.5 Every record file through drafts (`src/editor/records.rs`)

A change's `entity` is the file's singular name (`agency`, `level`, `pathway`,
`transfer`, `fare_product`, `booking_rule`, ...) with `create`, `update` and
`delete`; `feed_info` is the feed's one row, keyed by the gtfs_id; a `shape`
sends its `points` whole. `after` holds GTFS field names and values; on an
update an absent field is unchanged and `null` clears it. A create of a file
with no id gets `row_id` `r_` + 10 hex when it is added. Every dispatch site of
the change engine (shape check, keys, snapshot, conflicts, stops a change
references, apply, preview, bulk) handles records first, and a test holds every
entity the engine can see against those sites.

Findings when the draft replays: `reference_not_found` (a field naming a row that
does not exist once the draft applies), `record_in_use` (deleting a row others
name, from the spec's reverse references), `duplicate_record` (a row saying what
another says), the row rules of the file (`rules.rs`: a pathway's ends and
bidirectional stairs, a transfer's type and the ids it needs, a timeframe's
times, a fare transfer rule's limits, a booking rule's notice, a translation's
target, an attribution's role, ...). As
everywhere, what the live data already breaks is a warning, not a block.

Reads: `GET /feeds/{g}/files` (every file and its row count), `GET
/feeds/{g}/files/{file}?q&limit&cursor` (a file's rows in file order, `q`
matching any value), `GET /feeds/{g}/files/{file}/{key}` (one row and what
names it, `used_by`), `GET /change-sets/{id}/preview/files/{file}` (with the
draft applied). Bulk kind `records` with `file` takes rows by their GTFS names,
under the section 5 rules.

### 18.6 Stops, routes, stop orders and trips carry every field

- `stop/create` and `stop/update` take `tts_stop_name`, `zone_id`, `stop_url`,
  `stop_timezone`, `wheelchair_boarding`, `level_id`, `stop_access`, and
  `location_type` / `parent_station` under the reference's rules: an entrance
  or node stands in a station, a boarding area on a platform
  (`parent_wrong_type`), nothing is its own parent (`parent_is_itself`). A stop a
  route calls at stays a stop (`stop_in_use`); a platform's station is still set
  by a station change and a station still made by `station/create`
  (`use_station_change`).
- Only a stop (type 0) is a route stop, a station member or a merge side
  (`not_a_stop`). `station/delete` refuses a station with entrances or nodes
  (`station_has_entrances`); `station/update` detaches only its platforms.
- `route/create` and `route/update` take `route_desc`, `route_url`,
  `route_sort_order`, `continuous_*`, `network_id`, and an editable `agency_id`
  (a finding when the feed has no such agency) and `route_type` (the basic types
  and the extended 100-1702).
- `route_stops` rows take `stop_sequence` (all or none of a stop order's served
  rows, never decreasing), `continuous_*`, `shape_dist_traveled` and booking rule
  ids; `route_trips` trips take `cars_allowed`, and in a feed that keeps its
  shapes a trip's `shape_id` must be one (chennai_bus, whose shapes are drawn
  elsewhere, is not checked).
- Deleting what a record names is refused: a stop (`stop_in_use`), a route
  (`route_in_use`), a service (`service_in_use`), a trip dropped from its route
  (`trip_in_use`).
- A stop merge and a station merge move the pathways, transfers, areas, location
  group members and join rules naming the one that goes to the one kept (and a
  stop merge its boarding areas), dropping a row that would then say what
  another says.
- Bulk `stops`, `routes`, `route_stops` and `route_trips` take the same columns.
- The stop and route details, and the snapshot a change carries, have the fields
  as `gtfs`, for the dashboard's forms and diffs.

### 18.7 The GIMS loader (`src/services/gtfs_db_source.rs`)

- A route is named by its own agency (`agency_id` looked up in `gtfs_agency`, as
  the preprocessor looks it up), falling back to `gtfs_feed.agency_name`. Of the
  shipped feeds only amsterdam has several.
- `stops_scope = 'all'` serves every stop and station, not only those a route
  calls at; never an entrance, node or boarding area. Stops are served in
  `sort_key` order.
- Split patterns - one stop order with different per-stop fields - are one
  public pattern: the trips of both, in trip order, with the first trip's stops
  and headsigns. A stored `stop_sequence` is served in the pattern and in
  `/trip`.
- chennai_bus is untouched: `stops_scope = 'served'`, its fare-stage headsigns,
  and its trips from the preprocessed build until its `trips_source` flips.

**Parity.** For the 14 feeds with a shipped zip and preprocessed output (amsterdam
aside, for disk), GIMS serving the preprocessed build and GIMS serving the seeded
tables (`data_source = trips_source = 'db'`) were compared endpoint by endpoint
(`scripts/parity_gtfs_db.py --trips --all-routes`) and pattern by pattern
(`examples/parity_gims.rs patterns`: 1,813 of 1,813 identical). Every difference
is one the tables mean to make: the DB side serves what the preprocessed build
leaves out - a route's colour (`color`), a stop's description (`description`,
from `stop_desc`) and its platform label (`platform`, `platformCode`, from
`platform_code`).

### 18.8 A zip into a feed that has rows, through drafts (`src/editor/draft_import.rs`)

The zip is read into the model a seed builds, with the feed's own default
timing, and set beside the feed as its tables hold it. What differs becomes
change sets, in two steps, because the second needs the first live:

1. **Records and calendars**: every record file the zip has, as it has it (a
   field it leaves out is cleared), its services, the splits its trips need (a
   stop order the feed has, with other per-stop fields; a split's headsign is
   never one the fare stage already gives), and the timing profiles. One set.
2. **Trips**: once that set is committed, a `route_trips/replace` for every route
   whose trips differ, at most 5,000 trips a set, a route never split.

Stops and the feed's own stop orders are compared and reported
(`differences`), never written; routes too, unless asked for (section 32). A trip on the default timing carries only its
start time, so a route whose one stop order in the zip the feed has otherwise
gets its trips on the feed's first stop order (`moved`: a zip made before the
stop order was edited says when the route runs, not where); any other route
whose stop order the feed does not have keeps its trips, and is reported
(`routes_left`), as is a route with trips the zip does not mention. A trip on
the default timing keeps the explicit profile a seed gave that timing, so
importing a seeded feed's own zip finds nothing to do. The changes are planned
as uploads of the same rows are (`bulk::plan_into_set`) and each set is replayed
as a review would; any error writes nothing.

`gtfs_feed draft-import --db URL --zip Z --as EMAIL [--files F,F] [--routes] [--write]`, or
`POST /feeds/{g}/import?mode=drafts[&files=][&routes=true][&dry_run=false]` (admin; a dry run
unless asked). Audited `gtfs_draft_import`.

**chennai_bus, locally** (seeded from nandi's mapping, as master was, then the
shipped zip): step 1 was 4 changes - the agency's URL, timezone and language,
feed_info, the two services; step 2 was 11 sets of 52,606 trips. Committed, the
feed exported again gives the zip's `agency`, `feed_info`, `calendar` and
`trips` exactly, and the `stop_times` of the 3,811 routes whose stop order the
editor has as the zip does; the 517 others differ only where the editor's stop
order does. Run again, the import finds nothing to do.

### 18.9 The feed report (`src/gtfs/validate.rs`)

What a whole feed breaks of the reference, on the model a zip or the tables
give, so one report reads a zip before it is imported and a feed as it stands:
required files and fields; the row rules; every reference the spec names; a
parent of the right type and a stop that is its own parent (a warning); pathways
that end at a station; times and `shape_dist_traveled` that go backwards;
services that never run, a feed none of whose services runs today or later, and
feed_info's end date; several agencies sharing one timezone and named by every
route; and, as warnings, what nothing uses - an agency, a route with no trips, a
service, a shape, a level, a stop no stop order calls at. Counted by kind, with
samples.

`GET /feeds/{g}/validation` (viewer), `gtfs_feed validate (--zip Z | --db URL
--gtfs-id G)`, and the seed's and the draft import's reports. On the shipped
zips: kolkata_metro's 127 platforms whose parent is not a station (its 55
self-parented stations) and one backward trip, chennai_suburban's 53 backward
trips, and warnings for unused stops, routes, shapes and services and for
feed_info dates past - chennai_metro (2025-07-17), kochi_metro, mumbai_suburban.

### 18.10 Dashboard

- **Files** (`#/files`): every file with its row count and whether the feed must
  have it; a file's rows, paged and searched, live or with the draft applied;
  one row as a form built from the spec (typed inputs, enums as choices,
  references offered from the rows they may name) with what names it; add,
  change and delete into the draft; a CSV of rows through the importer.
- **Trips and timing** (`#/trips/{route}`, from the route panel): each stop
  order's trips as a departure board by direction and service; add, remove and
  shift departures, a run "every N minutes from ... until ...", headway windows;
  beside the stops, the stop order's timing, whose minutes between stops make a
  new timing or change one.
- **Calendar** (`#/calendar`): services with their days, range, dates and trip
  counts; add, change and delete.
- **Feed** (`#/feed`): where the feed is served from, the GTFS zip the tables
  give, the feed report, and for an admin a zip imported as a seed or as drafts,
  previewed first.
- The stop and route editors gain "More GTFS fields"; drafts show records, trip
  lists (added, removed, changed), timings, services and stop orders as what
  they change; Feed settings switch where trips come from; the importer takes
  trips, timings, services and any record file.

`dev/ui_e2e.mjs --only feed,files,gtfs_fields,trips,calendar` with
`E2E_FEED=chennai_metro` runs one real flow per screen against a real GIMS and
the local database, each drafted, approved and committed and checked in the
database. `dev/mock_server.py` and `dev/ui_smoke.mjs` do not cover these screens
yet: the smoke needs the master-copy sample, which the local database this was
built on could not give.

### 18.11 nandi: publishing from the tables

On the nandi branch `feat/gtfs-exporter-release` (from `feat/editor-release-job`,
local, not pushed), `scripts/chennai-bus/editor/release_from_db.sh` keeps its gate
(the mapping, stop metadata and alias sidecar exported; nothing built when the
feed version has not moved; `--mark-released` after) and builds with
`editor/build_from_exporter.py` once the feed's `trips_source` is `db`, with the
generator until then; `GTFS_RELEASE_BUILDER=exporter|generator` forces one. The
builder runs `gtfs_feed export` (`GTFS_FEED_BIN`; the password reaches it through
`PGPASSWORD`, never the command line), moves a service's or feed_info's start
that is before today, and has not ended, to today - the rolling window the
generator has always published - and packages and commits the files with the
generator's own `package_and_commit_gtfs`. **The Jenkins image needs the
`gtfs_feed` binary** (copied from the GIMS image) before chennai_bus's trips flip.

### 18.12 Runbook: master, then prod

1. `0023` on the database (after `0018`..`0022`), then the image. It does not
   need `0022` (the release button's webhook columns), only to run after it
   when both are applied, so the numbers stay in order.
2. Each feed with no rows, one at a time: `gtfs_feed import --db URL --zip
   nandi/assets/<feed>.gtfs.zip` (a dry run: the round trip must be empty and the
   findings the expected ones), then again with `--seed`.
3. chennai_bus: `gtfs_feed draft-import --db URL --zip ... --as <person>` - read
   `differences` and `stop_orders` - then `--write`; approve and commit that set;
   run it again with `--write` for the trip sets; approve and commit each. `gtfs_feed
   export` then `gtfs_feed compare` against the shipped zip: differences only on
   the routes the report called `moved`.
4. Parity for each feed as 18.7, with its `data_source` and `trips_source`
   pointed at the tables on a GIMS of its own.
5. A `feed_config` draft per feed switches `data_source` to `db`, then another
   `trips_source`, each approved and committed by a second person - never both at
   once, and never for chennai_bus before its trip sets are committed and the
   Jenkins image carries `gtfs_feed`.

Going back is the same draft the other way.

### 18.13 Known deviations, and what is not here

- lat and lon stay NOT NULL for location types 3 and 4, which the reference lets
  omit them: no shipped feed does, and every reader takes them as numbers.
- A stop time with no time is refused at import (`untimed_stop_time`), and a
  stop time calling at a Flex zone is a finding and not stored.
- `stop_code` is not editable; a stop's code stays what it was seeded or created
  with.
- A draft import never writes stops or the feed's own stop orders, nor routes
  unless asked (section 32), and never makes or deletes a route.
- The MTC sync (16.8) is still to build.

Settled while implementing:

- Minted keys (`row_id`) are the column name for a file with no id of its own:
  `translations.txt` has a field called `record_id`, so the column could not be.
- JSON crosses sqlx as text (the `json` feature is off), and `serde_json`'s
  `float_roundtrip` keeps a coordinate from moving one ulp on the way through.
- A `location_type` left blank compares as 0, the reference's default and the
  column's.
- The seed and the draft import both set the feed's default timing before
  building the model, so a trip on it stores no profile, or reuses the explicit
  one a seed made.

Tests: `src/gtfs/*` unit tests (the spec, reading, the model's patterns and
warnings, byte-stable writing, the compare, the row rules, the feed report);
`tests/gtfs_io_roundtrip.rs` (the fixture in `tests/support/gtfs_fixture.rs` -
a row in every file of the reference and the awkward cases the shipped feeds
have - round-trips; `#[ignore]`d, every `$NANDI_ASSETS/*.gtfs.zip`);
`tests/editor_feed_io_flow.rs` (seed, refusals, audit, export);
`tests/gtfs_db_full_spec_flow.rs` (the loader on a seeded feed);
`tests/editor_records_flow.rs` (records through drafts, findings, conflicts,
bulk, reads); `tests/editor_full_spec_flow.rs` (18.6, the details, the feed
report); `tests/editor_draft_import_flow.rs` (both steps, splits, moved and left
routes, a second run that does nothing, the endpoint) - all registered in
`scripts/editor_flow_test.sh`.

### 18.14 A new feed from its zip (2026-09-28)

The Feed page's import (18.10) works on the feed chosen in the top bar, so it
could not make a feed the editor does not have yet: a zip of another feed is a
`feed_id_mismatch`, and the chosen feed has rows anyway (`feed_not_empty`).
`POST /feeds` (admin, the zip as the body, 64 MB) is the seed of 18.4 for the
feed the zip's feed_info.txt names, or `?gtfs_id=` for a zip that names none;
`?seed=true` writes, anything else is a dry run. It makes the `gtfs_feed` row
(`data_source` and `trips_source` `preprocessed`, so nothing served changes),
or loads a feed whose row exists but holds nothing; a feed with rows is refused
as the seed refuses it. The report says `new_feed`: whether a feed of that id
existed before.

A feed id is 1 to 64 letters, digits, `_` or `-`, starting with a letter or a
digit (`invalid_gtfs_id`, checked by every seed): what GIMS, nandi and a URL
path carry as it is.

Dashboard: **New feed from a GTFS zip** (`#/new-feed`) - from the New menu (admin
only), Feed settings, and the page an admin sees while the editor has no feeds,
since it needs no feed chosen. Check without writing, then **Make feed {id}**;
the switcher then offers the feed and opens it on its Feed page.

Tests: `tests/editor_feed_io_flow.rs` (a dry run writes nothing, the seed makes
the feed and lists it named after its agency, a second one is refused, a zip
that names no feed, a bad id, a viewer); `editor-ui/dev/ui_e2e.mjs --only newfeed`
(nandi's mumbai_MMRCL zip renamed per run, through the page to the new feed's
Feed page).

### 18.15 Imports in the background (2026-09-28) - `0024_import_jobs.sql`

The load balancer in front of the editor and Pomerium each give up on a request
after 30 s, and answer 502. A chennai_bus drafts check takes longer than that
(27 s locally on a debug build, more against master's database), and a big
seed is close, so the dashboard's imports run in the background.

Both imports (`POST /feeds/{g}/import`, `POST /feeds`) take `background=true`:
the answer is `202 {job_id, status: "running"}` at once (7 ms for chennai_bus's
11.6 MB zip, locally). The import runs on a thread of its own, with its own
runtime and a pool of two connections of its own, so its CPU-heavy steps never
hold up a web worker; its outcome goes to `gtfs_import_job`, one row a job:

| column | |
|---|---|
| `job_id`, `gtfs_id`, `kind` (`seed`, `drafts`), `dry_run` | what was asked |
| `status` | `running`, `done` or `failed` |
| `report` | the import's report, as the request would have answered it |
| `error` | `{status, code, message}`: the error the import answered |
| `created_by`, `pod`, `created_at`, `finished_at` | who, where, when |

`GET /import-jobs/{job_id}` is the row - read by an admin, or by whoever started
the job while they still edit its feed (an editor reading in a draft from master,
section 23); to anyone else it is the same 404 `job_not_found` as no job: `report`
once done, `error` once failed, and `lost` - with `job_lost` - for a job still
running 30 minutes on, whose pod went away. It is a table and not the pod's
memory because prod runs four pods: the poll lands on any of them. The dashboard
polls every 1.5 s and says how long it has been running. Without
`background=true` the imports answer in the request, as before; the CLI and
the tests use that.

Settled while implementing: a pool's connections belong to the runtime that
opened them, so the job's thread opens its own from the editor pool's options
rather than borrowing its connections.

Tests: `tests/editor_feed_io_flow.rs` (a seed job done with its report, a job
that fails with the seed's `feed_not_empty`, a drafts job, a viewer, a job that
does not exist); `editor-ui/dev/ui_e2e.mjs --only feed,newfeed`, both through
jobs; the chennai_bus drafts check through the page as a 27 s job.

### 18.16 Reloading a feed fresh, confirmed twice (2026-10-05)

A seed loads only an empty feed (18.4), and a draft import never writes stops,
routes or stop orders (18.8). Starting a feed over from a new zip used to mean
emptying its tables by hand. `POST /feeds/{g}/reload` does it in one
transaction. With the feed's lock held, it deletes every row of the feed's GTFS
tables (`feed_io::feed_data_tables`):

- stops, routes and stop orders, with their patterns and timings;
- services, trips and frequencies;
- every record file;
- the feed's stages (section 19): the links from routes to stages, the stages'
  stops, the stages, the stage reviews and the route stage issues.

**Stages.** A stage is a list of the feed's stops, so it cannot outlive them,
and a zip carries stop lists, not stages. So a reload of a feed served from its
stages (`use_stages`) deletes them and turns `use_stages` off: the feed is then
served from the zip's stop lists, which is also what the round trip reads back.
Building it from stages again means mapping them again from the new stops. The
report says so (`stages_turned_off`), and the dashboard shows it at the check
and again at the second confirmation. Found when a reload of chennai_bus on
master failed with "database error": `gtfs_stage_stop` pointed at the stops it
was deleting. Any other table that still points at the rows a reload deletes now
fails the reload with 409 `feed_data_in_use`, naming the table and its key
(`details.referenced_from`, `details.constraint`), instead of "database error".

It then seeds the zip in their place (18.4, fare stages included), reads it back,
compares it with the zip, and commits only when nothing differs. The feed row and
its settings are kept, as are drafts already committed, releases, the audit log,
coordinate reviews, station proposals, webhooks and feed access. The version is
bumped, so GIMS loads the new rows. A feed with open drafts is refused
(`feed_has_open_drafts`): those drafts were made against the rows the reload
replaces. Discard or commit them first.

It is an admin's, and it is confirmed twice with the authenticator. Each request
carries a code in the `X-Editor-Code` header, checked as a sign-in checks one:
lockout, replay guard, and a wrong code counted toward the lockout. A wrong or
used code answers 401 `invalid_code` / `code_reused`, and the dashboard does not
treat that as a lost session.

1. **The check:** no `confirm`. The whole reload runs and is rolled back. The
   report is the seed's, plus `replaced`: what each table held, which the reload
   deletes. When the zip would load, the report also carries `confirm_token` and
   `confirm_expires_at`. The token is sealed with the editor's key and is good
   for 10 minutes. It binds the admin, the feed, the zip's sha256, the feed's
   version and the code's time step.
2. **The reload:** `?confirm=<token>`, the same zip, and a newer code. The first
   code is used up, so the authenticator must show the next one. These are
   refused before any code is looked at:
   - another admin or feed (`invalid_confirm_token`);
   - an expired check (`confirm_expired`);
   - another zip (`zip_changed`);
   - a feed committed to since the check (`feed_changed`, checked again inside
     the transaction).

   A reload that loads is audited `reload`, with the zip's sha256, counts,
   findings, `replaced` and the new version.

Both steps take `background=true` and run as import jobs (18.15). The job kind
is `seed`, so `0024`'s CHECK needs no change. The check of a big feed holds the
feed's lock while it runs: chennai_bus takes tens of seconds, during which
commits to it wait.

On the dashboard it is the third way on the feed page's import box, "Reload the
feed fresh". "Check without writing" asks for the first code (confirmation 1 of
2), then shows what the reload deletes and the seed report. "Reload {feed}…" asks
for the feed id typed out and a new code (confirmation 2 of 2). A used or wrong
code there can be tried again without checking again. Once reloaded, the feed is
opened afresh.

`tests/editor_feed_io_flow.rs` (`an_admin_reloads_a_feed_confirming_twice`)
covers the refusals and the reload, through HTTP.

### 18.17 Inactive routes (2026-10-06) - `0026_route_active.sql`

A route can be marked inactive. It is kept whole: stops, stop orders, trips and
map line. GIMS still answers a lookup of it by its id, but leaves it out of
every list. A route that runs only for live buses and waybills, or that is
suspended for a while, stays reachable by apps that already hold its id, and
nobody finds it by browsing.

**The column.** `gtfs_route.active boolean NOT NULL DEFAULT true`. It changes
through a draft like any other route field: `route/update` with `{"active":
false}` (or `true`), anything but a boolean is refused. It is reviewed,
committed by someone else and audited, and the commit bumps the feed's version,
so GIMS picks it up on its next poll. The route detail and the routes list carry
`active`. `GET /feeds/{g}/routes?active=false` lists only the inactive routes
(`true` only the active ones). The stop detail's routes carry it too.

**GIMS.** Only for a feed GIMS serves from these tables (`data_source = 'db'`):
for a preprocessed feed the routes come from the nightly build, which has no
such flag. The dashboard disables the switch there. GIMS reads the column with
`to_jsonb`, so a database without `0026` serves every route as active instead
of failing to load the feed. An inactive route stays in `routes_by_gtfs` and in
its route data's `mappings` and `by_route`, and is left out of `by_stop`. Every
stop-based list starts from `by_stop`, so leaving it out there covers them all.

| Leaves it out (lists) | Still answers (lookups by id) |
|---|---|
| `GET /routes/{g}`, `GET /routes/{g}/fuzzy/{q}` | `GET /route/{g}/{id}`, with `"isActive": false` |
| `GET /route-stop-mapping/{g}/stop/{code}` (and across a cluster), `POST /getAllRouteStopMappingsByStopCodes` | `POST /getRoutesByIds/{g}`, `POST /getAllRoutesByIds` |
| `GET /cluster/{g}/routes/{from}/{to}`, `GET /cluster/{g}/destinations/{code}` | `GET /route-stop-mapping/{g}/route/{code}` (and `/draw`), `POST /getAllRouteStopMappingsByRouteCodes` |
| `GET /stops/{g}` and its fuzzy search, for a stop no active route serves | `GET /stop/{g}/{code}`, that stop too |
| `GET /example-trip-map`, `GET /cached-data` | `GET /example-trip/{g}/{route}`, `GET /trip/{id}`, the schedules |

`isActive` is sent only when it is false, so an active route's JSON is what it
always was, and the field defaults to true for Nandi's data and older
snapshots. A stop only inactive routes serve still answers `/stop` with its
mapping on one of them. Making a route inactive or active again changes the
feed's data hash, so `/version/{g}` moves. Stations are listed as before,
whatever routes their platforms have.

**The zips.** The full download, `GET /feeds/{g}/gtfs.zip` and `gtfs_feed
export --full`, keeps every route. An inactive one is marked `route_active = 0`,
an extension column of `routes.txt` (`spec.rs`) that an active route leaves
empty. The column appears only when some route is inactive. A seed or reload of
such a zip writes the routes inactive again, so reloading a feed from its own
download gives it back as it was. The published zip, `GET
/feeds/{g}/gtfs.zip?as=published` and `gtfs_feed export` without `--full` (what
nandi's `build_from_exporter.py` runs), leaves out, through `feed_io::published`:

- the inactive routes, with their stop orders, timings and trips;
- every record that names one of them or one of their trips, found through the
  spec's references: fare rules, attributions, route networks and transfers;
- the shapes only their trips drew.

Their stops stay. The published download says how many routes it left out in
`X-Inactive-Routes-Left-Out`. **nandi's generator path does not go through
this.** Until chennai_bus's trips are in the tables, `release_from_db.sh`
builds from `export_mapping.sql`, which selects routes `NOT r.deleted` only. It
needs `AND r.active` too, or the published GTFS keeps inactive routes.

**A reload from another zip.** A zip that does not mark a route makes it active.
The reload report's `reactivated` lists the routes that were inactive and that
the zip makes active again, and the dashboard says so before the second
confirmation.

**A missing migration.** An editor query that names a column or table the
database does not have (SQLSTATE `42703` / `42P01`) answers 500
`schema_behind`, "the editor database is missing a migration this version
needs", instead of `database error`. Inside a draft it is not blamed on the
change. The `0025` outage on master, a background map line failing on a CHECK
constraint, was the case that called for this (it was a constraint, so it still
reads `database error`).

**Dashboard.** The route editor has an "Active: listed for passengers" switch,
which is part of undo and redo. A draft that changes it says so on the route's
page, and the review page shows the change as a `Status` row. Inactive routes
are kept apart from the rest wherever routes are listed, and tagged:

- **Search** asks for routes twice, `active=true` and `active=false`. Active
  routes come first, then stops, then an "Inactive routes" group of its own,
  so inactive ones never crowd out what passengers see. Every route result is
  tagged **Active** or **Inactive**.
- **A stop's page** lists its active routes, then "Inactive routes stopping
  here", tagged. A button by the heading scrolls to them.
- **A route's page** carries the Inactive tag beside its number, and says what
  inactive means.
- **A station suggestion** gives inactive variants of a route number a dashed
  chip of their own, after the others.
- **A merge preview** lists the routes that switch stop with the inactive ones
  last, tagged.
- **The home panel** lists the feed's inactive routes.

A coordinate review's routes are not tagged: its route legs do not carry
`active`. The feed page offers the download "as published" beside the full one.

Tests: `tests/gtfs_route_inactive_flow.rs` covers every list and lookup above
through GIMS, and the route listed again after a reload.
`tests/editor_route_inactive_flow.rs` covers the draft, the list filter, both
zips and the reloads. Unit tests cover `feed_io::published`,
`GTFSRouteData::listed`, `isActive` and `schema_behind`.
`dev/ui_smoke.mjs --route-active` runs the dashboard flow against the mock.

### 18.18 A route's fare tag - `0031_route_tag.sql`

nammayatri's FRFS fare lookup already prices a route by a tag it reads off
`routeTag` in GIMS's response (`Domain.Types.Route.routeTag`, nammayatri
PR #17065): a route with a tag is priced against that tag's row in
`frfs_gtfs_stage_fare`, and a route with none (`routeTag` absent/null) gets the
city's catch-all row. Until now that tag only ever came from
`route_internal.route_tag`, a column of the legacy bus-schedule tables
(`enrich_routes_from_route_internal`, `gtfs_service.rs`) - fine for a route the
old operator tooling created, but a route built straight in the editor's
tables (a metro feeder route, say) has no `route_internal` row to carry one.

**The column.** `gtfs_route.route_tag text`, nullable, no default. It changes
through a draft like any other route field: `route/update` with
`{"route_tag": "METRO_FEEDER"}`, or `{"route_tag": null}` (or `""`, which
normalises to null the same way) to clear it. Anything but a string or null is
refused. It is reviewed, committed by someone else and audited like any other
route field; the commit bumps the feed's version so GIMS picks it up on its
next poll. The route detail and the routes list carry `route_tag`.

**GIMS.** Read with `to_jsonb`, the same defensive trick `active` uses, so a
database without `0031` serves every route untagged instead of failing to
load the feed. `NandiRoutesRes.route_tag` is sent as `routeTag`, omitted
(never `null`) when absent, so an untagged route's JSON is exactly what it
was before this column existed.

`gtfs_route` is primary; `route_internal` is the fallback.
`enrich_routes_from_route_internal` still runs after the tables are read, but
only fills in a route's tag from its `route_internal` row when the route does
not already have one from `gtfs_route` - it never overwrites a tag the
editor set. This is deliberately the opposite of the first cut: `route_internal`
is the table being retired, so a route "migrates" the moment someone tags it
once in the editor, with no `route_internal` row to touch or delete. A route
the editor has never tagged still gets `route_internal`'s tag exactly as
before this column existed - nothing regresses for a route nobody has
touched yet. The one sharp edge: `gtfs_route.route_tag = NULL` cannot
distinguish "never tagged, defer to route_internal" from "deliberately
cleared, no tag" - a route still known to `route_internal` reverts to its
legacy tag either way, until that row is gone too.

A DB feed's route doesn't reach `routes_by_gtfs` straight from
`gtfs_db_source.rs`, though - both the full rebuild and the single-feed poll
reload (`rebuild_db_feed`) pass every route through `build_routes_by_gtfs`,
which re-derives the public `NandiRoutesRes` from scratch for every build path
(preprocessed and DB alike). First shipped, that function dropped `route_tag`
on the floor there - hardcoded to `None` for every route, DB-backed included,
because it was written for the preprocessed path, which never has one.
`gtfs_db_source.rs` could compute the right value and it would still never
reach a response. Fixed by carrying `route.route_tag` through instead of
discarding it (a no-op for preprocessed input, which is `None` already).

Tests: `tests/editor_route_tag_flow.rs` covers the draft (set, clear, reject a
non-string), the commit and audit row, and the tag surfacing through
`GET /routes/{g}` and `GET /route/{g}/{id}` once GIMS reloads the feed.


## 19. Stages: routes built from shared fare stages (2026-09-24)

A route is an ordered list of **fare stages**, and a stage is an ordered list of
stops. Most stages are shared: on `chennai_bus` the 58,818 per-route stage runs
are 10,897 distinct stop sequences, and half the runs belong to a stage six or
more routes use. So a stage is stored once, routes point at it, and **one
reviewed edit to a stage changes every route that uses it**.

```
gtfs_route --< gtfs_route_stage >-- gtfs_stage --< gtfs_stage_stop >-- gtfs_stop
```

Schema: `db/gtfs_editor/0025_stages_diversions_unserviceable.sql` (safe to run twice; apply it before a
build that has this section). It adds three tables and lets a change's `entity`
be `stage` or `route_stages`:

- `gtfs_stage` - `stage_id` (minted `stg_` + 10 hex), `name` (the stage name
  every row of the stage carries on a route), `direction` (`up`, `down`, or
  none: two stages of one corridor share a name and hold the opposite stops, so
  this is what tells them apart in a search), `description` (a note to tell
  same-named stages apart further: one stage *name* is not one stage -
  "M.G.R.CENTRAL" is on 587 routes with 42 different stop lists), `provenance`,
  `deleted`, `row_version` (bumped by the touch trigger; what a draft is checked
  against).
- `gtfs_stage_stop` - a stage's rows in `position` order: `stop_id`,
  `stop_type`, the marker fields of a `ROUTE CORRECTION`, `stop_name_override`.
  The same CHECKs as `gtfs_route_stop`.
- `gtfs_route_stage` - a route's stages in `position` order, each with the
  route's `stage_no` for it. It is almost always the position, but a fare chart
  may skip or repeat a number, so it is the route's to say.

**`gtfs_route_stop` is unchanged and stays what everything reads** - the GIMS
loader, nandi's build, merges, reviews, the public APIs. For a route built from
stages its rows are *derived*: every change to its stages rewrites them in the
same transaction, as

```
for each gtfs_route_stage of the route, by position:
  for each gtfs_stage_stop of its stage, by position:
    one gtfs_route_stop row, with the link's stage_no and the stage's name
  - except the last of two or more stages, whose rows stop at its stage stop
```

with the route's `provider_id` and the per-row provenance kept exactly as a
`route_stops` replace keeps them. Nothing a reader sees changes shape, and a feed
whose routes are not built from stages serves exactly what it served before.

**A route ends at the stage stop of its last stage** (2026-11-04). Of a route's
last stage it takes only the rows up to and including the stage's stage stop -
its NEW STOP, or a JUMP STOP that opens it; markers before that stop are kept, so
the way in is still drawn. A stage is shared by every route running it, and the
stops it lists after its stage stop belong to the routes that carry on through
it: on master v102, 294 of the 3,716 routes built from stages called at 1-8
stops past their last stage stop (625 stop calls, from 26 stages; 5 more ended
on route corrections) (route 545 ended at ADYAR DEPOT and
then called at THIRUVANMIYUR JAYANTHI THEATRE and L.B ROAD, the stops of routes
going on). A route of one stage keeps it whole, and so does a last stage with no
stage stop. `validation::last_stage_len` is the rule, and every flattening
applies it:

- what is served on a feed that uses stages: the views
  `gtfs_route_stop_effective` and `gtfs_route_stop_from_stages` (under
  `gtfs_route_stop_effective_all`), redefined by
  `db/gtfs_editor/0036_route_ends_at_stage_stop.sql`. Measured on master v102's
  routes: both views give every route exactly the rule's rows (98,851 -> 98,211
  rows, on 299 routes), and a read by stop, by route and of the whole feed
  took 0.67, 0.70 and 216 ms against 0.37, 0.65 and 142 ms before;
- `flatten_stages` (what a `route_stages` replace checks and writes) and
  `stages::flatten_route` / `flatten_routes` (what a stage edit checks, and what
  "in sync" is measured against);
- the dashboard (`js/util.js` `lastStageLength`): the preview of a route's
  stages, a note under a route's last stage naming the stops it does not call
  at, and the stop-list editor (section 19's uploads, below).

Apply 0036 with the build that has the rule: until both are in, `in_sync` reads
false on the routes the rule shortens.

### Two kinds of route

- A route **built from stages** (it has `gtfs_route_stage` rows) is edited only
  as its list of stages. Its stops change only inside a stage. `route_stops/replace`
  on it is the error `route_has_stages`.
- A route **not built from stages yet** (every route until the backfill, a later
  phase) keeps the stop-by-stop editor and `route_stops/replace` as before. Giving
  it stages (`route_stages/replace`) replaces its rows with its stages' stops;
  the dashboard asks before it does.

### Changes

| entity / op | `after` | what it does |
|---|---|---|
| `stage` / `create` | `{stage_id?, name, description?, rows: [...]}` | a new stage; the id is minted when left out (`entity_key` may be `""`) |
| `stage` / `update` | any of `{name, description, rows}` | changes the stage, then rewrites the rows of **every live route that uses it** |
| `stage` / `delete` | `null` | soft delete; `stage_in_use` while any list of a live route names it - its normal list or a temporary route, running or not |
| `stage` / `merge` | `{into_stage_id}` | the stage named by `entity_key` goes away and every list using it is pointed at `into_stage_id`, rewriting the routes that run them. Same direction only (`merge_across_directions`), never into itself (`merge_same_stage`), and `stage_repeated` when a list already runs both - which of its two places to drop is that route's call |
| `stage` / `split` | `{stage_id, name, direction?, description?, rows, from_stage_id, routes: [route_id]}` | a new stage, and the named routes taken off `from_stage_id` onto it in the same transaction; every other route stays |
| `route_stages` / `replace` | `{stages: [{stage_id, stage_no?}], base_stages_hash}` | sets the route's stages and rewrites its rows; a missing `stage_no` is the one before plus 1 (1 first) |

A stage is its id **and** its direction, so an edit, a delete or a merge names it
as `entity_key` `<stage_id>|<direction>` (`143|down`, `143|` for one that runs
either way); a bare id is taken as the only stage with that id. A create or a
split names the stage it makes by its id alone and carries the direction in
`after`. A later change in the **same draft** may edit, merge or delete that
stage by `<stage_id>|<direction>`: the draft's own create or split stands in for
the live row, and only a create of that direction counts - making `143|down`
does not excuse an edit of the live `143|up` from its version check.

A stage row is `{stop_id, stop_type, marker_id?, marker_name?, marker_lat?,
marker_lon?, stop_name_override?}` - nothing else. A marker without an id gets
`rc_<stage>_<position>`. `description` is at most 500 characters.

Settled while implementing:

- **What a stage checks on its own:** at least one row (`stage_empty`), row shapes
  the table refuses (`unknown_stop_type`, `marker_has_stop`, `marker_position`,
  `marker_name_override`, `stop_missing`), at most one NEW STOP
  (`stage_two_heads`: a second one starts another stage), and stops that exist,
  are live and are not stations (`unknown_stop`, `stop_deleted`,
  `stop_is_station`). Any of these stops the change applying.
- **Fare rules are a route's**, so a stage change is checked on every route it
  reaches, on the rewritten rows, with the section 3 rules and the same grading:
  a problem the route already had is a warning, a new one an error whose message
  starts `route 21G (2614): …`. As for `route_stops`, a fare or order error still
  applies in the draft (the preview shows it) and blocks submit and commit.
- **`stage_changes_routes`** (warning) on every `stage/update` that reaches a
  route: "changing stage ALPHA (stg_…) changes the stop list of 2 routes: 21G
  (2614) and 23C (118)". The reviewer sees each route the edit changes; the
  change's `before` is the stage detail, including `routes`.
- **`route_out_of_sync`**: before rewriting a route, a `stage/update` checked that
  the route's rows were still what its stages make (ignoring `provider_id`), so
  an edit never silently undid rows written some other way - a reseed, a hand
  edit in SQL. Since migration 0027 a route served from its stages is *read*
  from them, so it cannot differ from them, and the check went (2026-10-27)
  from `stage/update`, `stage/merge` and `stage/split`, where it read and
  rebuilt every route the change reached. A `route_stages/replace` still warns
  with the code when a route's rows and stages differ.
- **What a stage change costs.** A stage change rewrites every route that runs
  the stage, and since chennai_bus's stages were unified (2026-10-26) the busy
  ones carry a hundred routes and more. The routes are read, rebuilt from their
  stages, graded and their timings carried over in a handful of queries for all
  of them, however many there are: one query each for what they served, their
  temporary routes, their new stops, their timing profiles and their served
  stops, and one statement writing every profile. Each route on its own took
  about ten queries, so a draft of 15 stage edits reaching 1,303 routes ran
  some 13,000 statements on every replay - about 30 s, past what the load
  balancer in front of the editor waits, while holding the feed's lock - and
  every submit, approve, commit and page of every chennai_bus draft queued
  behind it (502s on master, 2026-10-27). `tests/editor_stage_edit_cost_flow.rs`
  edits one stage shared by 120 routes through a whole draft: one replay is
  some 30 statements, where it was 1,105.
- **Conflicts at commit:** `stage/update` and `stage/delete` against the stage's
  `row_version`; `route_stages/replace` against `base_stages_hash`, the sha256 of
  the route's `[{stage_id, stage_no}]` list - a route without stages hashes like
  `[]`, `4f53cda1…b945`, the same as an empty stop list. A stage edit leaves the
  routes' stage lists alone, so a draft based on one still applies after it.
- **Stop merge** (section 5) moves the stage rows too: every `gtfs_stage_stop`
  row of the stop that goes points at the kept stop, keeping its own spelling
  exactly as the route rows do, and each stage touched moves to a new
  `row_version` (a draft based on the old one conflicts).
- **Stop delete** is also refused while a live stage holds the stop
  (`stop_in_stage`), even one no route uses yet: a stage in the list is one a
  route may be given.
- `route/delete` is refused while the draft also has a `route_stages` change for
  the route (`route_has_pending_changes`), as for `route_stops`.
- A stage or route created earlier in the same draft counts as existing, as for
  stops and routes (section 5).

### API

| method | path | |
|---|---|---|
| GET | `/feeds/{g}/stages?q=&stop_id=&route_id=&unused=&limit=&cursor=` | live stages by name (trigram) or exact id, by a stop they call at, or by a route using them; `unused=true` only those no live route uses. Item: `stage_id, name, description, provenance, deleted, row_version, created_at, updated_at, updated_by, stop_count` (boardable rows) `, route_count, first_stop {stop_id, name}, last_stop` |
| GET | `/feeds/{g}/stages/{stage_id}` | the stage + `rows` (read shape: `position, stop_id, stop_name, lat, lon, stop_deleted, parent_station, stop_type, marker_*, stop_name_override`) + `routes: [{route_id, short_name, long_name, position, stage_no}]` + `route_count` + `stop_count` |
| GET | `/feeds/{g}/routes/{route_id}/stages` | `{route_id, has_stages, in_sync, stages_hash, stages: [{position, stage_id, stage_no, name, description, deleted, row_version, route_count, stop_count, rows}]}` |
| GET | `/feeds/{g}/stages/{stage_id}/similar` | stages going the same way that may be the same place, at most 12, in this order: the same name ignoring case, spaces and dots starting within 2 km (`why: same_name`); a name alike by pg_trgm word similarity (0.5 or more) starting within 2 km (`like_name`); any starting within 250 m (`nearby`); and last the same name further off (`same_name`, as likely another place of the name). Item: `stage_id, stage_key, direction, name, review, stop_count, route_count, first_stop, why, likeness, distance_m` (between first stops, or null) `, far` (more than 1 km apart) `, shared_routes: [{route_id, short_name}]` (routes running both, which a merge either way refuses). Also `other_way`: the other direction's stages of this place (the same id, or the same name within 2 km), never mergeable; and `in_other_drafts`: stages like it being made in other open drafts, `{stage_key, name, distance_m, change_set_id, change_set_title, change_set_status, author_email}` |
| GET | `/feeds/{g}/stage-twins` | every live `nm_` stage with exactly one MTC-keyed stage of the same name and direction: `{stage_key, name, route_count, twin: {stage_key, name}, distance_m, far, shared_routes}`; `several` counts the ones with more than one |
| GET | `/feeds/{g}/open-reviews?stages=k1,k2` | the pending stage reviews of those stages and the pending routes to review of every route running one: `{stage_reviews: [...], route_issues: [...]}` |
| GET | `/change-sets/{id}/preview/stages/{stage_id}` | the stage with the draft applied, plus the draft's `validation` and `conflicts` |
| GET | `/change-sets/{id}/preview/stages/{stage_id}/similar` | the same with the draft applied, for a stage the draft makes; `in_other_drafts` leaves this draft out |
| GET | `/change-sets/{id}/preview/stages/{stage_id}/merge?into=` | what merging the stage into `into` would do, with the draft applied and nothing written: `stage, into, distance_m, far, routes: [{route_id, short_name, normal, temporary}], shared_routes, stops_lost, stops_gained, stops_kept, problems` (what the draft would say; an `error` means it would be refused) `, reviews` (as `open-reviews`) |
| GET | `/change-sets/{id}/preview/routes/{route_id}/stages` | the route's stages with the draft applied, the same way |

### Dashboard

- **Stages** in the top bar: the stage list, searchable, with "Only stages no
  route uses"; **New stage** in the New menu.
- A **route page** has a Stages section: its stages in order, each linked, with
  how many routes share it. A route built from stages loses the stop-by-stop
  editor; **Change stages** opens its stage list (add by name or through a stop,
  reorder, remove, fare stage numbers, "Number stages 1, 2, 3…"). A route not
  built from stages offers **Build from stages**, which says it will replace the
  route's rows and asks before saving.
- A **stage page**: its stops and the routes using it; **Edit stage** (name,
  description, stops and their types, with "Used by N routes" and a confirm
  before changing more than one), **Duplicate stage** (for a route that needs
  different stops: edit the copy, then swap it in with Change stages), and
  **Delete stage** when nothing uses it.
- The **draft review** shows a stage change as its stops before and after and
  the routes it changes, and a route's stage list before and after.

### Not yet

- **Backfill**: turning today's routes' rows into stages (and deciding what to do
  with names that differ only in case, "SAIDAPET" / "saidapet"). Until then every
  existing route is edited stop by stop, and becomes a stage route only when
  someone builds it from stages.
- **GTFS download** from these tables, with trips and times from the MTC
  schedule cloned into the internal DB (see the plan document).
- Bulk import kinds `stages` and `route_stages`; a coordinate-review split on a
  route built from stages (it is refused with `route_has_stages` today: split by
  duplicating the stage instead).

Tests: `src/editor/validation.rs` (stage rows, stage numbers, flattening,
payloads), `src/editor/stages.rs` (row comparison, the stage-list hash, route
names), and `tests/editor_stages_flow.rs`, registered in
`scripts/editor_flow_test.sh`: two routes built from shared stages and committed;
the reads; a route built from stages refusing `route_stops` while one without
still takes it; one stage edit rewriting both routes; a fare error from a stage
edit blocking submit; two drafts editing one stage, the second conflicting;
`stage_in_use`, `stop_in_use`, `stop_in_stage`; a stop merge moving the stage rows
and bumping the stage; and a route edited outside its stages refusing a stage
edit until its stages are set again.

### 19.00 Whether a feed uses stages at all (`gtfs_feed.use_stages`)

Stages are a property of the feed and they are opt-in (migration 0027):

| `use_stages` | what a route is | what is offered |
|---|---|---|
| `false` (every feed by default) | its rows in `gtfs_route_stop` | the stop-list editor, and nothing about stages: no Stages, Diversions or Routes to review in the menu, no Stages section on a route, no stages in search. A `route_variant` change is refused `stages_off`. A `stage` or `route_stages` change goes in and changes nothing the feed serves: no route's stop list or timings are rewritten, and no route is checked against its stages (`route_out_of_sync`) - this is how a migration builds prod's stages before the switch (section 23) |
| `true` | what its stages say, and nothing else | everything in this section. A route with no stages has **no stops** until it is given some: its rows in `gtfs_route_stop`, if it has any, are not read. A `route_stops` change is refused (`route_has_stages` for a route with stages, `route_needs_stages` for one without) |

On a feed that uses stages there is **no copy**. A route built from stages used
to be kept twice — in its stages, and in `gtfs_route_stop`, rewritten on every
stage edit so the two never differed — and every stage write refused
`route_out_of_sync` when they did. Now the route's stops are *read* from its
stages, so they cannot differ, and `gtfs_route_stop` is neither read nor
written for the feed's routes at all (the one thing still looked up there is the
route's provider id, which a stage cannot hold). For chennai_bus that table is MTC's own data, read by the stage
mapper and never overwritten.

Every reader goes through one of two views with `gtfs_route_stop`'s columns:

- **`gtfs_route_stop_effective`** — for a read that names a stop or a route.
  A row's `sequence` is counted, so a filter on `stop_id` reaches an index.
- **`gtfs_route_stop_effective_all`** — for a read of the whole feed (the
  loader, the export). Rows are numbered in one pass.

They hold the same rows. The split is speed only: numbering the rows costs
127 ms to answer "which routes call at this stop" on chennai_bus, against 6 ms
counted; counting costs 1.4 s to read the whole feed, against 250 ms numbered.

A read of the whole feed goes through `_all` only for a feed that uses stages
(`stages::route_stops_source`). Any other feed's whole-feed read is
`gtfs_route_stop` itself, which holds the same rows for it. Stages are
chennai_bus's, and no other feed should pay for them: the view makes a feed
without stages run the stage branch and an anti-join on every row, and hides
the table's `(gtfs_id, route_id)` index. The same reads leave a deleted route
out in code, against the routes they have just read, not by joining
`gtfs_route`. An import reads its rows back in the transaction that wrote them,
where the planner's statistics count none of them. It takes the feed for one
route of one row, and a nested loop of the two then reads the whole feed once
per route. A dry-run reload of an 89k-row feed sat in that read-back for over
half an hour; the same zip now takes 18 s.

The setting is changed in **Feed settings** and goes through a draft like any
other `feed_config` change, because it changes what passengers are served. Off
again, every route is its own stop list once more; the stages are kept, not
deleted. Turning it on is refused while a live, active route has no stages - it
would serve no stops from that commit (`routes_without_stages`, naming them; an
inactive one is a warning) - and the change says how many routes take their stops
from their stages (`stages_take_over`). Stage lists set earlier in the same draft
count.

**Editing a route's stop list on a feed that uses stages.** The stop-list editor
and the *Route stop lists* upload both still work, and both write *stages*: the
list is cut into fare stages on `stage_no` and set against the route's stages,
and each one whose stops differ is changed. A stage is shared, so which is meant
is never assumed —

- the editor asks: *only this route* (a `stage/split`, which gives the route a
  stage of its own and leaves every other route alone) or *every route using it*
  (a `stage/update`);
- an upload always means only the route it names, so a shared stage is split
  and one the route runs alone is updated. An upload never changes a route it
  does not name.

Adding or removing a whole fare stage is not something a stop list can say and is
refused `route_stage_count`: that is which stages the route runs, and is what
*Change stages* is for.

The last of a route's two or more stages is set against what the route calls at
of it - the rows up to its stage stop (section 19, *A route ends at the stage
stop of its last stage*) - so a list that leaves it alone changes nothing there,
and one going on past that stop is refused `route_ends_past_stage_stop` (the
dashboard says the same): those stops would never be called at. When the stage
itself is updated (the route runs it alone, or *every route using it*), the rows
it lists past the route's end are kept for the routes going on.

**Uploads on a feed that uses stages.** The import page offers two files there
that a stop-list feed never sees, and does not offer *Route stop lists* (the
bulk kind `route_stops` is still accepted, and translated as above, because a
GTFS zip imported into a draft arrives that way):

| kind | one group of rows is | columns | becomes |
|---|---|---|---|
| `route_stages` | a route: the fare stages it runs through, in `position` order | `action` (add, update), `route_id`, `position`, `stage_id`, `direction`?, `stage_no`? | one `route_stages/replace` per route |
| `stages` | a stage: its stops, in `position` order | `action` (add, update, delete), `stage_id`?, `direction`?, `name`?, `position`, `stop_id`, `stop_type`? | one `stage/create`, `stage/update` or `stage/delete` per stage |

A route's file names **stages and no stops**; the route's stops are whatever
those stages hold. It never makes a stage: a `stage_id` that does not exist
(live, or made earlier in the same draft) is an error on that row
(`stage_not_found`), as is a stage on the route twice (`stage_repeated`).
`direction` is needed only when the id runs both ways
(`stage_direction_needed`). A list the route already runs is
`route_stages_unchanged` and adds nothing.

A stages file is where a stage is made or changed. `add` with a blank
`stage_id` gets a short minted id (`stg_` + 10 hex), grouped by name and
direction; with an id given, the id must be unused in either direction
(`stage_exists`). `update` replaces the stage's stops (and its name, when one is
given) for **every route that runs through it**, and says how many
(`stage_changes_routes`); a file cannot carry map points, so an update of a
stage that has them warns that they go (`stage_map_points_dropped`). A blank
`stop_type` is NEW STOP for the first stop and INTERMEDIATE STOP for the rest.
`delete` is refused while a route uses the stage (`stage_in_use`).

On a feed with `use_stages` off both kinds are refused `stages_off`.

### 19.0 Where a route's stops come from

Every reader takes a route's stops from **`gtfs_route_stop`**: the GTFS export
(`feed_io::load_model`), the in-memory loader (`gtfs_db_source`), nandi's build,
merges, reviews and the public APIs. None of them reads the stage tables, and
`stage_no`/`stage_name` are never exported to GTFS.

That table is not a second source of truth. It is the stages, flattened:

```sql
CREATE VIEW gtfs_route_stop_from_stages AS ...   -- db/gtfs_editor/0025
-- the route's stages in order, each stage's stops in order, for the list the
-- route is wearing (its normal one, or the temporary route it is running)
```

The two are kept identical: a stage edit rewrites the route's rows, and refuses
a route where they have come apart (`route_out_of_sync`); the backfill rewrites
every route it changes in the same transaction. On chennai_bus the view and the
table are **88,422 rows with 0 differing either way**, and
`tests/editor_stage_review_flow.rs` asserts it.

**Why the readers do not simply read the stages.** `stop_times.txt` carries ten
per-stop fields - `pickup_type`, `drop_off_type`, `timepoint`,
`continuous_pickup`, `continuous_drop_off`, `shape_dist_traveled`,
`stop_headsign`, `stop_sequence` and the two booking rules - and a stage has
nowhere to put any of them; a route not built from stages has no stage rows at
all; and `gtfs_route_stop` also carries `pattern_key` for feeds whose trips are
in the tables, which stages do not model. Deriving the mapping at read time
would drop all of that. Moving those fields onto `gtfs_stage_stop` is what it
would take to make the stages the only source, and nothing needs it yet: on
chennai_bus all ten are empty.

### 19.1 Stages to review: the routes do not agree about a name (2026-09-29)

> **2026-10-26: the *Stages to review* page is gone from the dashboard.** The
> menu item and its count, the page, and the "to review" chip and notice on a
> stage were removed. Stage stop lists are now planned outside the editor
> (nandi's `scripts/chennai-bus/editor/stages_unify.py`: one stop list per MTC
> fare stage and next stage, shared by every route going that way) and arrive as
> ordinary `stage` and `route_stages` drafts. The `gtfs_stage_review` table, the
> `review` flag on a stage and the API below stay - for scripts, and as the
> record of the decisions taken - so the screen descriptions in this section are
> history. *Stages like this one* stays on a stage's page, and *Routes to review*
> stays, closing only route issues alongside one another.

The backfill (`scripts/backfill_stages.py`, docs/stage-backfill.md) makes **one
stage per fare-stage name and direction**. Its stops are the list **the most
routes give it**, because `gtfs_route_stop` was filled route by route and the
routes do not always agree - one lists 10 stops for a stage, the next 9, a third
only the fare boundary.

That is a guess, and it is treated as one. Every name the routes disagree about
is raised in `gtfs_stage_review` carrying **every list they give**, and a person
settles it: they build the stage's real stop list in the dashboard, which goes
into a draft like any other edit. **Committing that draft is what updates the
stop mapping**, for every route using the stage.

| `reason` | what the routes do | what settles it |
|---|---|---|
| `head_differs` | begin it at stops with *different names* | the name covers more than one place: build the right list, or name them apart |
| `head_duplicate_stops` | begin it at different stop records that all carry *one* name | merge the stops (section 8.2); the stage comes right on its own |
| `stretch_differs` | agree where it begins, differ on the stops after | decide which stops it really has |

A name the routes spell two ways but agree the stops of is **not** raised: the
backfill writes one spelling everywhere, so nothing is left to decide.

**`impact`**: how many stop calls the guess gets wrong here - for every route
that does not have the chosen list, the stops it gains plus the stops it loses.
It is what makes the queue finishable, because the damage is very unevenly
spread: on chennai_bus 776 of 2,037 rows change 20 calls or more and hold 91% of
the whole difference. The list is ordered by it, the summary's `worth_a_look`
counts it, and `?min_impact=N` filters by it. The dashboard opens on those and
keeps the rest a click away.

Two places record it, kept in step:

- **`gtfs_stage.review`** — the reason, or NULL when nobody need look. It rides
  on the stage, so the chip shows wherever the stage does, and
  `GET /feeds/{g}/stages?review=any|none|<reason>` filters by it.
- **`gtfs_stage_review`** — the queue, one row per **stage name and direction**.
  Its `evidence` holds `candidates`: each list the routes give, with the stops,
  their names, which routes give it, and which one the backfill chose. That is
  what the dashboard puts in front of the reviewer.

Closing a row clears the flag on the stage in the same transaction; reopening
puts it back. Neither is an edit of the stage: `gtfs_stage` has its own touch
trigger (migration 0029) that keeps `row_version` when only `review` changes, so
the order the screen asks for - fix the stage in a draft, then *Mark fixed*
naming that draft - does not leave the draft conflicting with itself. And a
stage whose version has moved is a conflict only when the stage itself has: its
name, description, whether it is deleted, or its stops (with their types and
markers) differ from the snapshot the change was made against. So drafts made
before 0029 was applied, whose stages Mark fixed or Reopen had bumped, submit
without being made again; a stage somebody really changed under a draft still
stops it. A review
whose stages have all gone (merged or deleted) is still closed the same way, and
a commit closes most of those itself (below).

```
GET  /feeds/{g}/stage-reviews?status=&side=&reason=&q=&min_impact=&lost=   the queue
GET  /feeds/{g}/stage-reviews/summary              how much is left, and of what
GET  /stage-reviews/{id}                           it, and the stage in full
POST /stage-reviews/{id}/close                     {decision, note?, change_set?}
POST /stage-reviews/{id}/reopen
```

`decision` is `fixed` (the change is in a draft, which `change_set` may name) or
`confirmed` (nothing should change - a note is required, so the next person knows
how it was decided). Statuses: `pending`, `fixed`, `confirmed`, `superseded`; a
later backfill supersedes the rows nobody has closed and leaves the closed ones,
which are the record of a decision. Both actions take the editor role and are
audited (`stage_review_closed`, `stage_review_reopened`).

**Dashboard.** *Stages to review* in the nav, with a count; the list filters by
status and reason. Opening one gives the reviewer the stage's stops as a list
they build:

- the stops in order, each with move up, move down and remove;
- **every list the routes give**, commonest first, with which routes give it and
  a *Use this list* button that takes it whole;
- **Add a stop** — the same stop search the rest of the editor uses, for a stop
  no route recorded;
- the stage's name, editable beside it.

*Save these stops to a draft* puts one `stage/update` in the open draft. When the
open draft already changes the stage - edits it, splits routes off it, or merges
others into it - the screen shows the stage with the draft applied, says so, marks
the lists already split off and the stages already merged, and fills in *Draft*;
a second save changes the same `stage/update`. Nothing
reaches passengers until somebody else approves that draft and it is committed,
as with every other change - there is deliberately no way to change the feed from
this screen. Then *Mark fixed* (naming the draft) or *Leave it alone* (with a
note). For `head_duplicate_stops` the screen links straight to the stop merge
with the duplicate head stops preselected, since renaming would be the wrong fix.

Routes are named by number as well as id wherever the review lists them (the
evidence holds only ids, so the detail carries `route_names`). *Draft* is a
dropdown of the feed's drafts - open, waiting for approval, and live - with the
open one marked, and "Another draft, by its id…" for an older one.

**A stage that is wrong, and the stages like it** (2026-10-08). Below the lists,
*Stages like this one* offers the stages going the same way that may be the same
place (`GET .../similar`): the same name, a name written another way, one
starting close by, and the stages the open draft makes. For each, two ways out:

- **Merge it into this one** — it is the same place; its routes call at this
  stage's stops and it goes away.
- **Use it instead of this one** — this stage is wrong altogether. Every route
  using it, temporary routes included, runs the other, and this one is deleted
  when the draft is committed. To make the right stage first, use *Create a new
  stage* on a list or New stage, then use it instead. The page then says the
  stage is replaced and by what, stops offering edits, and fills in the note and
  the draft for *Mark fixed*. *Undo the replacement* takes it back out; a new
  stage made by mistake has *Take it out* and *Open or edit it*.
- **Only on some routes…** — wrong for a few routes and right for the rest: each
  of its routes opens its stage list with the one swapped for the other, unsaved,
  to check and add.

Both are a `stage/merge`, and neither goes in without asking the server first
(`.../preview/stages/{id}/merge?into=`). The dialog says which routes change,
**which stops they stop calling at and start calling at** - these are fare
stages, so that is where fares change - and how far apart the two start. More
than 1 km apart is called out and the button reads *anyway*: one name is often
several places (a BUS STAND, a CHURCH in every area), and the same-name stage
across the city is offered last for that reason. What the draft would refuse is
shown instead of a button: a route running both stages (`stage_repeated`) comes
with a button opening each such route's stages, so it can come off one first.

A stage the draft already replaces is followed to where that ends: replacing A
with B when the draft replaces B with C replaces A with C, and the pages say "by
way of B". Going the other way and in somebody else's draft are only mentioned:
a merge across directions is refused (the two hold opposite kerbs - a stage
holding the other way's stops is put right by editing its stops), and a stage in
another open draft is not live until that draft is committed.

Closing a review whose draft merges stages away offers the other open reviews it
settles, with a box each (`GET /feeds/{g}/open-reviews`): the review of a stage
merged away is ticked, the review of the stage that takes the routes and the
routes to review of the routes that ran it are not - only somebody who has
looked at a route's whole list can say it is right. *Mark fixed* closes the
ticked ones with the same draft and note. The queue marks a stage the open draft
already changes *in your draft*.

**A fix whose draft never went live.** A review marked fixed names a draft, and
the draft can still be discarded or rejected - then the review says fixed for a
fix that is not coming. The detail says so, in red, with *Put it back in the
queue*; `?lost=true` lists exactly those (fixed, naming a discarded or rejected
draft), the summary counts them per side as `fixed_lost`, the queue's Fixed tab
has them as a filter, and the To review tab says how many there are. The same
holds for routes to review (section 19.2).

**Only what still wants a decision.** The queue is worked by searching it as
much as by paging it, so a stage somebody has already dealt with must not turn
up again:

- `side=settle` is every reason but `agreed`, `side=verify` only `agreed` - the
  split the summary counts in. *To settle* with *Anything* used to send no reason
  at all, and listed the stages that mapped cleanly beside the ones to settle.
- **A stage merged away or deleted takes its review with it.** Committing a
  draft that merges a stage into another, or deletes it, closes that stage's
  open review in the same transaction: fixed, naming the draft and whoever made
  it, with the note *Closed on its own: draft “T” merged stage X into Y.* and a
  `stage_review_closed` audit row carrying `automatic: true`. A review naming
  its stage by the folded name closes only once the last stage of that name and
  direction is gone. Before this a merge cleared the stage's flag but left the
  review pending, so a search for the name found stages that no longer existed.
  Migration 0030 closes the reviews left open that way by drafts committed
  before, once, the same way (its audit rows have `actor_email` `migration
  0030`).
- **What happened since, said rather than guessed.** Each row has
  `closed_ways`, the other directions of its stage already closed with nothing
  open (*down fixed already*), and `changed`, the last committed draft that
  changed the stage - edited it, merged a stage into it or split one off it -
  after its open reviews were raised (*changed since*). The review says the
  same for its own direction, with *Mark fixed with “T”*. A draft that changed
  a stage is not taken to have fixed it - it may have changed something else -
  so those stay in the queue for a person. Closing a review also offers the
  stage's other direction, unticked.
- `q` matches the name, a name like it, or the stage id exactly; the names it
  actually contains come before the ones it only resembles.

**Running the mapper again.** `scripts/map_mtc_stages.py --reset` rebuilds the
stages of every route it maps, which would put every committed fix above back to
the mapper's guess while the reviews still say fixed. It refuses once a draft
holding `stage`, `route_stages` or `route_variant` changes has been committed
since its last run (`stages_mapped` in the audit log), lists those drafts and how
many reviews were closed since, and runs only with `--discard-edits`.

Tests: `tests/editor_stage_review_flow.rs`, registered in
`scripts/editor_flow_test.sh`; and `scripts/backfill_stages.py --self-test`
covers which list is chosen and why a name is raised.

**Splitting a list off** (`stage/split`). The other way out of a disagreement:
these routes are not wrong, they are a different stage. The reviewer picks one of
the lists and gives it a stage of its own — a name, a direction (the one they are
looking at, by default) and that list's stops — and the routes that gave it come
off the stage they were on, which keeps every other route.

It is **one change and one request**, however many routes move. The server mints
the stage id (`stg_` + 10 hex), creates the stage, repoints exactly the routes
named, and rewrites each of their stop lists from their new stages, all in the
apply of that one row. An earlier version of this did a `stage/create` followed by
a `route_stages/replace` per route — 95 requests for a stage 47 routes run, and a
half-finished split was a real outcome. A route named in the payload that does not
run the stage is `route_not_on_stage`; at most 500 routes in one split. (A route
whose stop list was changed outside its stages was `route_out_of_sync`, as for a
merge, until that check went: a route served from its stages cannot differ from
them - section 19, "What a stage change costs".)

### 19.2 Routes to review: our route is not MTC's route (2026-09-29)

A stage is named by MTC's `bus_stop_id` for its head, which the backfill gets by
lining our fare stages up against the replica's **by position**, and only when
the two lists are the same length. On chennai_bus 76 routes are not: MTC lists
route 1324 as beginning ROYAPURAM B.T → PARRYS CORNER where our feed begins it at
BROADWAY alone, 20 fare stages against 19. Rather than guess - a guess slides the
shorter list against the longer one and hands every stage after the divergence
the wrong id, silently and for good - the backfill pairs nothing for that route.
Its stages then fall back to being named after themselves, which is where a stage
id like `nm_SAIDAPET` comes from, and why the same real fare stage can exist
twice: `159` for the 343 routes that paired, `nm_SAIDAPET` for the four that did
not. 1,243 of chennai_bus's 58,768 stage links are name-keyed this way.

Nothing is missing from a table. Both sides are complete and they differ, nearly
always because MTC has changed the route since our feed was built. Only somebody
who knows the route can say which side is right, so the 76 are marked in
`gtfs_route_stage_issue` with both lists, and worked through at **Routes to
review** exactly as section 19.1's queue is.

The screen puts the two lists beside each other and lines them up with a longest
common subsequence, so what shows as a difference is a fare stage one side has
and the other does not. Names that differ only in spelling - THYAGARAYA NAGAR
against THYAGARAYA NAGAR B.T, GURUNANAK against GURU NANAK - are matched loosely
and marked rather than shown as a difference, because they pair correctly and
cost nothing; 1,594 routes differ that way and none of them is a problem. Below
the lists, the stages this route left name-keyed, each saying whether a stage of
the same name already exists with MTC's id - those are the duplicates.

Two ways out, and which one depends on who is behind. If MTC has changed the
route and we have not, change the route's stages to match (section 18, in a
draft) and **Mark it fixed**. If our feed is right and MTC's table is the one out
of date, **Leave it alone** with a note saying so. Nothing on the screen edits
anything itself.

**The duplicates.** A name-keyed stage with exactly one MTC-keyed stage of the
same name and direction (case, spaces and dots aside) has *Use MTC's stage N
instead*: the stage/merge of section 19.1, through the same dialog saying which
stops change and how far apart the two start. More than 1 km apart, the stage
says so before anyone clicks; a route running both has no button, and says why.
With several MTC stages of the name, *Choose which MTC stage it is* opens the
stage page. Because these are the same few hundred names over and over, the
queue also has **Replace the duplicates with MTC's stage…**
(`GET /feeds/{g}/stage-twins`): every such stage in a list to untick - one far
from its twin starts unticked, one a route runs with its twin cannot be ticked -
and each ticked one goes into the draft as a merge. They are added without
replaying the draft after each, the draft is read once, and any it refuses come
straight back out and are listed. A route in the queue whose name-based stages
the open draft replaces says how many of them; closing it offers the reviews of
those stages too.

`order_differs` exists in the table's vocabulary and nothing raises it: a route
whose lists are the same length pairs by position and the names differing down
it is, on the evidence, spelling.

## 20. Temporary routes: a route runs somewhere else for a while (2026-09-27)

Roadworks close a street and buses run another way for a few weeks. That is the
same route with a different list of stages, so a route may hold several stage
lists and **wear one at a time**. Two columns are the whole feature:

```
gtfs_route_stage.variant_id  ──▶ which list a link belongs to; NULL is normal
gtfs_route.active_variant_id ──▶ which list the route is wearing now; NULL is normal
```

Schema: `db/gtfs_editor/0025_stages_diversions_unserviceable.sql` (safe to run twice). It gives
`gtfs_route_stage` its `variant_id`, with a CHECK that an id reads like a stop
id, adds `gtfs_route.active_variant_id`, and lets a change's `entity` be
`route_variant` and its `op` be `activate`.

**There is no table of temporary routes.** A temporary route *is* its links: it
exists exactly while some `gtfs_route_stage` row carries its id, it is called by
that id (`mandaveli_1`), and it is deleted by deleting those rows. Nothing else
about it is stored - no name, no reason, no `row_version` - because there is
nowhere for it to live, which is the point: one list of links, one place to look.

Decided with the owner before building:

- **A person types the id.** `mandaveli_1`, `anna_salai_closure`: the id rule of
  a stop, unique within the route. It is what the dashboard shows and what the
  audit records, so no name field is needed beside it.
- **The normal route is `NULL`.** Every route that exists already reads as
  normal, so nothing is backfilled and "which one is the main route" is never a
  column that can disagree with itself.
- **Any number per route, and deletable**, with two refusals: the list the route
  is wearing cannot be deleted (`variant_active` - put it back on its normal
  route first), and the normal list cannot be deleted at all
  (`variant_is_main`).
- **No end date.** A diversion ends when someone puts the route back, and the
  Diversions page is the list to check; an `expected_until` field would only be
  a date nobody updates.

A primary key cannot hold `NULL`, so the key over a list and a position is a
unique index over an expression instead, and the column stays genuinely `NULL`:

```sql
CREATE UNIQUE INDEX gtfs_route_stage_key
    ON gtfs_route_stage (gtfs_id, route_id, COALESCE(variant_id, ''), position);
```

**`gtfs_route_stop` is unchanged and stays what everything reads.** Its rows are
derived from whichever list the route is wearing:

```
for each gtfs_route_stage of the route
  WHERE variant_id IS NOT DISTINCT FROM active_variant_id, by position:
    the stage's stops, with the link's stage_no and the stage's name
```

So a diverted route is a route with different `gtfs_route_stop` rows, and
**nandi needs no change**: its export reads those rows, and the nightly GTFS
carries the diversion because the rows already do. Going back to normal rewrites
them from the `NULL` list, byte for byte what they were.

### A route edited stop by stop

Most routes are not built from stages yet (section 19). Such a route has no
normal list to go back to, so its **first** temporary route gives it one: its
`gtfs_route_stop` rows become stages under the `NULL` list, cut where a
`NEW STOP` starts a fare stage, and the change reports
`route_built_from_stages`. What the route serves does not change - the derived
rows come out the same - it only becomes a route that can be put back.

### Changes

Four changes, all with `entity_key` = the route id, all through a draft like
every other edit:

| change | payload | what it does |
|---|---|---|
| `route_variant/create` | `{variant_id, stages}` | writes that list's links; converts a stop-by-stop route first |
| `route_variant/update` | `{variant_id, stages}` | replaces that list's links; rewrites the route's rows if it is the list being worn |
| `route_variant/activate` | `{variant_id \| null, base_stages_hash}` | wears that list (or the normal one) and rewrites the route's rows |
| `route_variant/delete` | `{variant_id}` | deletes that list's links; the stages themselves stay, since other routes use them |

`activate` with no variant (or `null`) is how a diversion ends, so there is one
code path for going and coming back. Activating the list already worn is a
`variant_unchanged` warning, not an error. Going back with no normal list is
`route_has_no_normal_list`; naming a list that does not exist is
`variant_not_found`.

Fare and stop-order problems in the rows a list would make are graded against
what the route serves now, as a stage edit is: a problem the route already had
stays a warning, so a diversion is not blocked by a fault it inherited.

**Conflicts.** `base_stages_hash` is the hash of the list the change is based
on, checked again at submit and commit, so two people cannot edit one list past
each other. A list **this draft itself wrote** - the temporary route it just
added, or the normal list that adding it converted - is the draft's own work and
is not compared against live; without that rule, adding a temporary route and
running it in one draft always reported a conflict against rows that were not
there yet, and the draft could never be submitted.

### API

- `GET /feeds/{gtfs_id}/routes/{route_id}/variants` - the route's lists: its
  `normal_stages` and hash, every temporary route with its stages, stage count
  and hash, which one is `active`, and `diverted`.
- `GET /feeds/{gtfs_id}/diversions` - every route wearing a temporary route
  right now, with the id and since when. A road reopens long before anyone
  remembers to put the route back, so this is the list to check.
- `GET /change-sets/{id}/preview/routes/{route_id}/variants` - the same, with
  the draft applied, so the dashboard shows what the draft will do.

### Dashboard

One **Stages** section on the route page, not two: a `Showing` dropdown picks
which list to look at - the normal route, or a temporary route - and the stages
below follow it. Beside the dropdown, **+** adds a temporary route. The buttons
are the ones that apply to the list being shown: *Run this one*, *Edit*,
*Delete*, *Back to normal route* (offered both on the running temporary route
and on the normal route), and *Change stages* / *Build from stages* for the
normal list. A temporary route's stages are chosen on the route's own stages
screen, so there is one picker to learn. **Diversions** in the top bar is the
watchlist, and the review screen labels a `route_variant` change *Temporary
route*.

### Not yet

- A diversion writes the route's **first pattern's** rows (section 16); a route
  whose timetable has several patterns diverts only that one.
- Nothing expires on its own, and nothing schedules a diversion for a future
  date: someone runs it and someone puts it back.
- `tests/editor_variants_flow.rs` covers, against a real database: a stop-by-stop
  route becoming stages on its first diversion; running one and the derived rows
  following it; the read endpoints and the watchlist; the two delete refusals;
  going back to normal restoring every row byte for byte, provider id included;
  deleting the list afterwards; and adding a temporary route and running it in
  one draft, which must submit without a conflict.

## 21. Unserviceable stops: a stop nobody can board at for a while (2026-09-27)

Roadworks or a barricade close a stop for a few weeks. The stop is not gone, and
must not be: it comes back with its place and its times on every route, so its
`stops.txt` row stays. What changes is that **no trip calls there**, which is
also exactly what a router needs in order to route around it. One column carries
it:

```
gtfs_stop.unserviceable ──▶ the stops.txt row stays; no trip calls there
```

Schema: `db/gtfs_editor/0025_stages_diversions_unserviceable.sql` (safe to run twice). One
boolean on `gtfs_stop` and a partial index, nothing else. No reason text and no dates: a date
nobody updates is worse than a list somebody checks, so **Stops out of use** in
the dashboard is the safeguard. `deleted` remains the other thing - that stop is
gone from the feed altogether.

### Why it is a flag read at emission, and not a stop type

A trip's stop times are not stored: they are a pattern, a timing profile's
offsets and a reference time (section 16), and `offsets.arrival[i]` is indexed
**positionally** over the pattern's served stops. So a stop out of use is *not*
taken out of the pattern, the way a JUMP STOP never enters it:

- taken out, the offsets array would be one shorter than the pattern, every
  later stop's time would shift, and the flag would need `carry_over` - a stop
  out of use for a fortnight would silently retime the rest of the route;
- left in and skipped where times are emitted, every other stop keeps the time
  it had **to the second**, and clearing the flag brings the stop's own times
  back exactly as they were, because nothing was stored or recomputed.

That is the whole design. It also composes with section 20: a stop out of use is
skipped by every route that calls there, while one route running elsewhere is a
temporary route.

### What is emitted

Both places that turn a pattern into times read the flag:

| Where | What it does |
| --- | --- |
| `src/gtfs/write.rs` (the exporter, and so nandi's release) | writes no `stop_times` row for the stop. `stop_sequence` is left alone: GTFS needs it only to increase, so the gap is legal and every other row is byte-identical |
| `src/services/gtfs_db_source.rs` (the GIMS loader) | leaves the stop out of a trip's stops, so the live `/trip` and journey data skip it |

A **trip left with fewer than two calls** is not a trip a feed may carry, so it
is not published at all - neither its `trips.txt` row nor its frequencies - and
it comes back with the stop. A fare stage whose first stop is out of use is still
that stage: the skipped row's `stop_headsign` passes to the next stop emitted,
so the stage keeps its label.

**To GIMS it is an inactive stop (2026-12-18).** No route-stop mapping carries
it and neither does the stops list, the way an inactive route is in no list
(section 18.17); a lookup of the stop itself still answers, with
`unserviceable: true`, so a saved stop or an old booking can say what happened
to it. From 2026-11-23 until then the mappings and the list carried it with the
flag set. The rider app's stops are that list: its backend builds the public
transport data from `GET /stops/{g}`, and passes no flag on there.

| Leaves it out | Still has it, with `unserviceable: true` |
|---|---|
| `GET /stops/{g}` and its fuzzy search | `GET /stop/{g}/{code}`, `POST /getAllStopsByIds`, the stops of `GET /cached-data` |
| `GET /route-stop-mapping/{g}/route/{code}` (and `/draw`), `POST /getAllRouteStopMappingsByRouteCodes` | |
| `GET /route-stop-mapping/{g}/stop/{code}`: 404 for the stop itself, and its platform missing from a station's or a cluster's answer; `POST /getAllRouteStopMappingsByStopCodes` | |
| `GET /cluster/{g}/routes/{from}/{to}`, `GET /cluster/{g}/destinations/{code}`: nobody boards or alights there | |
| The mappings of `GET /cached-data`, and what GIMS itself reads from the mappings: a vehicle's stop ETAs and `stops_count` | |

`GET /station-children/{g}/{code}` and `GET /alternateStops/{g}/{code}` are as
they were, with no flag. The rider backend matches a station's bookings, passes
and ETAs through its children, so a platform has to stay among them while it is
out of use.

**A station goes with the last of its platforms.** Once every platform listed
under it is out of use it is too: it would be in the stop list with nothing to
board beneath it, as in section 1 for a station none of whose platforms is
served. With one platform in use it stays, whatever its own flag says. The
loader decides this (`out_of_use_ids` in `gtfs_db_source.rs`) and puts the answer
on `GTFSStop.unserviceable`.

`GTFSRouteData::route_calls` and `stop_calls` are the one place that leaves a
stop out of the mappings: `mappings`, `by_route` and `by_stop` keep it, and every
mapping answer, and the stops in `/stops`, are read through the two. The other
stops keep the `sequenceNum` they had, so the gap shows where it was. A fare stage it begins is begun by the stage's next stop
in use (`isStageStop`), as in the export. A route's `startPoint`, `endPoint` and
`stopCount` do not move: the closure is temporary and the route is the same one.

### The change, and what it says

`stop/update` with `unserviceable: true` or `false` - the stop editor's **Out of
use for now**, in a draft, approved and committed like any other edit, audited
the same way. Adding it to a draft reports what it will do:

- `stop_unserviceable`: how many routes stop calling there;
- `stage_boundary_moves`: it begins a fare stage on *n* stop orders, so the
  stage's next stop will carry the stage;
- `pattern_too_short` (warning): a stop order would be left with fewer than two
  boardable stops, so its trips are not published while the stop is out of use;
- `route_too_short` (**error**): a route would have no stop order left to
  publish at all. That is a mistake rather than a closure, so the draft cannot
  be submitted; take the stop out of those routes instead.

`GET /feeds/{gtfs_id}/unserviceable-stops` is the watchlist behind the **Stops
out of use** page, and a stop read carries `unserviceable`.

### Not yet

- Nothing expires on its own, and nothing schedules a closure ahead of time:
  someone sets the flag and someone clears it.
- A closure is per stop, for every route that calls there. One route going
  elsewhere is section 20.
- `tests/editor_unserviceable_flow.rs` covers, against a real database: the
  findings; the export keeping the `stops.txt` row and dropping only that stop's
  calls; every other stop of every trip keeping its exact time and sequence; the
  one-call trip not being published; the fare stage keeping its label; the
  watchlist; and clearing the flag giving a `stop_times.txt` byte-identical to
  the one before it was set. The last case is a route whose every stop order
  would be too short, which must refuse to submit.
- `tests/gtfs_route_inactive_flow.rs` covers the table above through GIMS, the
  fare stage passing to the next stop, the mappings and the stop list back as
  they were when the stop is in use again, and a station leaving the list with
  the last of its platforms.

## 22. Scripted writes without a replay per change (2026-09-30)

Every single-change write - `POST /change-sets/{id}/changes`, `PUT` and
`DELETE /change-sets/{id}/changes/{change_id}` - answers with the set's first
page (16.5, "Paging"), and that page replays the whole draft: every change is
applied again, under the feed's advisory lock, and rolled back. The dashboard
wants that, to show findings after each edit. A script adding changes one at a
time does not, and pays for every change already in the draft on every call:
adding change *n* replays *n*, so a draft of *n* changes costs about n²/2
applies. On prod's chennai_bus, carrying 6,673 retired stop ids to their
survivors as create + merge pairs (section 1, "Merged-away stop ids keep
answering"), a draft of 200 pairs (400 changes) took about 27 minutes, some 4 s
a change and nearly all of it replay. Running scripts in parallel does not help:
every replay and commit of a feed queues on the same lock, and people editing
the feed wait behind them.

**`replay=false`.** Each of the three writes takes `?replay=false` and then
answers with the ids alone - `201 {change_set_id, change_id}` for an add,
`200 {change_set_id, change_id}` for an edit, `200 {change_set_id,
removed_change_id}` for a removal. The change is stored exactly as without the
flag: the same shape checks, `before` snapshot, base versions and audit, all of
which run per change and none of which replays. Nothing is left unchecked: the
draft is replayed when anyone reads its first page, and at submit, approve and
commit. Without the flag the answer is what it always was.

**Bulk kind `stop_merges`.** `POST /change-sets/{id}/bulk` with
`kind: "stop_merges"` takes rows of

| column | |
|---|---|
| `from_stop_id` | the stop that goes (required) |
| `into_stop_id` | the stop that stays (required) |
| `name`, `lat`, `lon` | only when the feed has no row for `from_stop_id`: it is created there first |
| `keep_name`, `keep_position` | as the merge change takes them: `"into"` or `"from"` |

and becomes one `stop/merge` per row, preceded by a `stop/create` of the stop
that goes when the feed has no row for it - an id retired before the editor was
seeded, which riders and caches still hold, gets a row only so that it can be
merged and answer as its survivor. There is no `action` column: the kind is the
action. Each row is checked against one read of the stops the upload names and
the draft as it stands:

| finding | when |
|---|---|
| `stop_not_found` (error) | `from_stop_id` has no row and the row does not give name, lat and lon; or `into_stop_id` does not exist |
| `stop_is_station` (error) | either side is a station |
| `stop_deleted`, `stop_merged_away` (error) | the stop kept is deleted or merged away (live or by the draft), or the stop that goes is already merged into another stop |
| `into_merged_in_upload` (error) | the stop kept is merged away by another row of the same upload |
| `merge_same_stop` (error) | as a single merge change (a `prm_` stop merges, section 36; its `merge_prm_stop` warning is the draft's, not the row's) |
| `duplicate_in_upload` (error) | two rows for one `from_stop_id` |
| `unchanged` (warning, no change) | the stop that goes is already merged into this stop, live or by the draft |
| `cells_not_used` (warning) | the stop that goes exists, and the row gives name, lat or lon anyway |

The dry run and one-transaction rules of section 5 hold, as does the 5,000-row
limit (up to 10,000 changes). A real run stores its changes through the
single-change path, one after another inside the upload's transaction, so each
is exactly what `POST /change-sets/{id}/changes` would have stored - one
`change_added` audit per change, plus the upload's `bulk_imported` - and the
upload replays the draft once, for its answer. Every bulk kind takes
`"replay": false` in the body to answer without the set's page.

A merge upload run again finds every row `unchanged` and writes nothing, in the
same draft or after it is committed.

Settled while implementing:

- Stored through `add_change_to` rather than planned in memory as the other kinds
  are, because a merge's `before` holds both stops' rows and every route calling
  at the stop that goes, and `after` gains the kept stop's `into_row_version`:
  one path writing both keeps a single change and an uploaded one identical,
  which the flow test compares field by field.
- `plan_into_set` (the imports' way in) refuses this kind: it has no caller's
  context to store changes the single-change way.

Tests: `tests/editor_fast_writes_flow.rs` (the three writes with and without the
flag storing the same changes; every finding above; a dry run and an erroring
real run writing nothing; bulk changes identical to single adds; a commit after
which the loader's alias map answers each retired id with its survivor and the
route calls at the stop kept; the same upload again adding nothing); bulk unit
tests for the kind's columns.

## 23. Moving master's work to prod (2026-10-27)

Master and prod each have their own editor database (section 18.12), and
nothing done on one reaches the other. Ops prepare and check work on master; a
**migration** carries it to prod as a file. Master writes the file, prod reads
it in, and what it brings becomes **ordinary prod drafts**, which a
second person approves and commits on prod like any other. No connection or
credential joins the two environments: the file is the only thing that moves,
and prod's tables are written only by its own committed drafts.

Two kinds of file:

- **One draft** (`change_set`): a committed master draft, change by change.
- **The whole feed** (`full`): every row of master's feed - stops, stations
  and their geofences, routes and their stop lists, stages, the routes' stage
  lists and temporary routes, calendars, trips and every other GTFS file - set
  beside prod's. Only the feed's settings stay each environment's own.

Which side an editor is comes from the dhall `is_master` (section 12.6), and
`GET /auth/me` says it as `environment`: `master` or `prod`. Master writes
files and refuses to read one in (`import_on_master`); prod reads only a file
written on master (`not_from_master`), and only into the feed it names
(`feed_mismatch`).

**Who reads a file in (2026-11-05).** Writing a file on master stays an
admin's. On prod, **one draft's file is read in by any editor of the feed**:
what it brings is a prod draft of theirs, which they submit and a second person
approves and commits, exactly as a draft they made by hand - so it gives an
editor no power they did not have, and taking master's side of a conflict
(`take`) is theirs too. **The whole feed's file stays an admin's**: it plans
every step of the feed and the first one fixes `since_version` for every later
one (the migration job of section 38 reads the later ones in too). An editor who
sends one is refused before anything is planned: 403
`role_required`, `details: {kind: "full", needs: "admin"}`. A viewer reads in
nothing. Before this an editor could download nothing to read in and was
refused reading in a draft an admin had downloaded for them; the dashboard's
"Bring from master" section was an admin's alone.

### The file

A zip (`<feed>-draft-<id>-v<version>.migration.zip`,
`<feed>-full-v<version>.migration.zip`) holding `manifest.json` and its files,
each listed in the manifest with its sha256; a file whose content does not match
is refused (`file_damaged`), as is anything that is not one (`invalid_migration`).
The manifest says `format` (`gtfs-editor-migration/1`), `kind`, `gtfs_id`, and
`source`: `env`, the feed's `version` and `use_stages` on master, when and by
whom it was written. A draft's file adds `change_set` (its id, title, committed
version and author) and `changes.json`: each change as master stored it -
`position`, `entity`, `op`, `entity_key`, `before`, `after`. The whole feed's
adds `scopes` and the files of each scope:

| scope | files |
|---|---|
| `stops` | `stops.json` (every row, deleted ones too, with `merged_into` where a merge retired it, and `is_depot`), `geofences.json` (each stop's `{stop_id, lat, lon, shape, radius_m, polygon}`) |
| `routes` | `routes.json` (with `route_tag`), and on a feed not served from its stages `route_stops.json`: every stop order of every route - its own stop list (pattern 1) and the others its trips run - as `{route_id, pattern_key, name, direction_id, rows}`, `rows` as a `route_stops/replace` takes them. A feed served from its stages has its routes' stops in its stages |
| `stages` | `stages.json` (with their rows), `route_stages.json` (each route's normal list), `variants.json` (each route's temporary routes and the one it wears: `{route_id, active_variant_id, variants: [{variant_id, stages}]}`) |
| `timetables` | `gtfs.zip` (the feed's own download): its calendars and trips |
| `records` | `gtfs.zip`: every other file of it the editor keeps as records - agency, fares, shapes, transfers, pathways, levels, areas, networks, translations, feed_info, ... |

A file carries **every scope unless asked for fewer** (`scopes=`), and the
dashboard downloads the parts ticked - all of them unless some are left out
(below, "Dashboard"). The whole feed is read in one
repeatable-read snapshot, so its files agree with each other. A file written
before a part was carried (`geofences.json`, `route_stops.json`,
`variants.json`, `records`; before 2026-11-27), or asked for fewer scopes, is
read in as it is: what it lacks is unknown, not empty, so nothing of prod's is
changed for it, and the report says so in a note (`not_in_file`, with
`missing`) - download the feed again on master to bring it.

### One draft

Each change is set beside prod as it stands, with the changes before it in the
draft counting as there (a stop the draft makes can be edited by a later
change):

- **In** when prod still has what master had when the change was made: the hash
  a stop list, stage list, route's trips or timing profile change carries
  (`base_rows_hash`, `base_stages_hash`, `base_trips_hash`, `base_hash`) equals
  prod's; or, for any other change, prod's row has in every field the change
  sets what master's `before` had there (taken the way `before` is - the same
  snapshot - and compared on those fields only, a stage's rows without what is
  read from their stops). A row version is each database's own, so it is never
  compared; the change takes prod's when it is added.
- **Done**, and left out, when prod already has what the change makes.
- A **conflict** otherwise: left out, and listed with what prod has and what
  master had. The admin may take master's side of any (`take=change:<position>`,
  or `take=all`); taken, a hashed change is based on prod's hash instead, so it
  commits over prod's.

A create of a stop, station, route or stage prod already has is done when prod's
row has what it sets, and a conflict otherwise; a delete of something prod has
taken out is done. A merge is in when both rows are live on prod, done when prod
already merged them. What only master's database means is taken out of a change:
a coordinate review's or station proposal's id, the version of the stop a merge
keeps. Feed settings never move (`notes`): each environment keeps its own.

The draft is titled `From master: <title>`, and its description names the master
draft. A master draft read in once is refused again (`already_imported`, 409,
with the earlier import) while the prod draft it made is not discarded.

### The whole feed

What differs between master and prod becomes changes, in **steps**, each
needing the one before it committed on prod:

| step | what | drafts |
|---|---|---|
| `stops_routes` | stops created, changed (`is_depot` too), merged (a merge chain on master lands on the stop that survives it) or deleted; stations made or changed, their platforms with them; geofences made, changed or taken out; routes created, changed (`route_tag` too) or deleted | one |
| `route_stops` | each stop order master has otherwise than prod, replaced whole on prod's own rows hash (`route_stops/replace`, with `pattern_key` for a route's other stop orders), then its `name` and `direction_id` (`pattern/update`). Only where neither side serves the feed from its stages | one per 250 |
| `stages` | stages created or changed | one per 1,000 |
| `route_stages` | each route's list of stages; then the stages master took out | one per 250 routes (every read of a draft's page replays it) |
| `switch` | `use_stages` turned on, when master serves the feed from its stages and prod does not | one |
| `variants` | each temporary route master has, made or given master's stages; the list each route wears (`route_variant/activate`); the temporary routes master no longer has | one per 250 |
| `timetables` | calendars and trips, and every other GTFS file, through section 18.8's draft import of master's `gtfs.zip` (its two steps) | as 18.8 |

The last step reads `gtfs.zip` as master's **whole feed**: a file it does not
have is one with no rows (the GTFS writer leaves an empty file out), so prod's
rows of it are taken out and its services lose their dates, where a draft
import of a partial zip leaves such a file alone. Before 2026-11-27 the step
asked the draft import for `calendar_dates.txt` by name, and a master feed with
no calendar exceptions - whose zip has none - was refused (`file_not_in_zip`);
a feed with no trips at all (stop lists alone) read as missing its required
files and drafted nothing, while the report said prod had everything. Both now
go in. A record row prod made, changed or took out itself is kept and listed as
a conflict (`record:<entity>:<key>`, the draft import's `exclude_records`).
A route's trips that master has none of stay as prod has them, as in 18.8.

Each read-in drafts the first step with anything to do and stops: commit its
drafts, then read the **same file** in again for the next. A step whose every
change prod refuses drafts nothing, and the next one is tried. The report lists
every step with what it would change now (`steps[].planned`), and a read-in
while migration drafts of the feed are still open is refused
(`migration_open`), because it plans against what is committed.

What prod has that master does not stays: a stop, route or stage only prod has,
a stage list or stop order only prod has (`notes`). Nothing prod took out is
brought back (`deleted_on_prod`). A geofence, a temporary route and a GTFS
record row have no deleted row to tell one master took out from one only prod
has, so one master has none of is taken out on prod - unless prod made or
changed it itself after `since_version`, which keeps it as prod's own edit. A stop's code is set when it is made, so a code that
differs is reported (`stop_code_differs`) and left. A station master has with
fewer than two platforms stays on master.

**Prod's own edits are kept.** A full migration cannot set prod's row beside a
`before` - master never saw prod's edits - so it reads prod's history instead:
a stop, route, stage list, stage or route's timetable that a committed prod
draft of prod's own changed after `since_version`, and after the last migration
that set it, is a conflict: left as prod has it and listed (`changed_on_prod`,
with the version). The admin may take master's side of any (`take=<kind>:<key>`:
`stop:C`, `route:21G`, `route_list:2614` (its stage list, or its own stop list;
`route_list:2614#2` its second stop order), `stage:143|down`, `timetable:2614`,
`geofence:C`, `variant:2614@<variant_id>` (`variant:2614@active` for the list
it wears), `record:fare_attribute:F1`).
A migration's own drafts are told apart by `gtfs_migration_import`. The first
full migration of a feed must say `since_version`: the prod version up to which
master already has what prod changed (for chennai_bus's stage work, the prod
version its plan read). Later ones default to the one it named.

**The switch.** Stage changes go into a feed whose stages are off (section
19.00), where they change nothing it serves: its routes go on serving their own
stop lists, and their timings stay. So `stages` and `route_stages` build prod's
stages in drafts reviewed one by one, and `switch` - one `feed_config` change -
makes them what prod serves, in one commit; the same change the other way
undoes it. The switch is refused while a live, active route has no stages
(`routes_without_stages`, naming them), and says how many routes take their
stops from their stages from that commit (`stages_take_over`). A route left out
as prod's own blocks it until its list is taken from master or given on prod.
The timetable waits for the switch: master's trips run on stop orders prod
serves only once both serve the same stages. A route whose timetable prod
changed itself is kept out of it (draft import's `exclude_routes`); prod's own
MTC sync keeps most timetables, so expect many.

### Changes prod refuses

Every change goes in through the single-change path (section 22) and the draft
is replayed. A change the replay finds an error or a conflict in - a stop still
in use, a fare rule a stage list would break, a stage that is not there - is
taken out and listed (`dropped`, with what was found), and the draft is replayed
again without it, until it replays clean: the draft keeps the rest. An error
that is no change's stops the read-in (`problems`), and nothing is written.

**Stages, by id and direction** (2026-11-05). A stage create is keyed by its id
alone (`entity_key` = `stage_id`); its direction is in the payload. The commit
check that a created row is not already live looks a stage up by id **and**
direction, so the two directions of one stage may go in through different drafts
in either order. Looked up by id alone, the direction committed second was
refused as "created by another commit": the master v156 read-in split stages 935
and 1942 across "Stages 1/2/3 of 10" and left `935|down` and `1942|up` behind.
**A stage is compared as it is stored**: master's name and description trimmed,
an empty description none. Compared raw, 17 master stage names with a trailing
space (`'UMAYAL PARANCHERI '`) were planned as the same 17 updates on every
read-in, each commit changing nothing, and the migration never reached
`route_stages`.

### API

| method | path | |
|---|---|---|
| GET | `/change-sets/{id}/migration` | a committed draft as a migration file (409 `not_committed` otherwise). Admin |
| GET | `/feeds/{g}/migration?scopes=` | the whole feed as a migration file; `scopes` of `stops,routes,stages,timetables,records`, all if left out (`invalid_scope`). Admin |
| POST | `/feeds/{g}/migrations?dry_run=&since_version=&take=&background=` | read a migration file in: the body, up to 64 MB. A dry run unless `dry_run=false`; `take` is conflict ids, comma separated, or `all`; `background=true` answers 202 with a job (section 18.15, kind `migration`). One draft's file: editor of the feed; the whole feed's: admin. Never on master |
| GET | `/feeds/{g}/migrations` | what was read in, newest first, with each read-in's drafts and their status. Editor of the feed |

The report: `kind`, `dry_run`, `source`, `change_set` (one draft) or `step`,
`steps` and `since_version` (the whole feed), `change_sets` (`change_set_id`
null on a dry run), `counts` (`added`, `done`, `conflicts`, `taken`, `dropped`,
`not_migrated`), `conflicts`, `dropped`, `notes`, `problems`, `timetable` (the
draft import's report), `next`, and `import_id` once something is drafted. Each
read-in that drafts something is recorded in `gtfs_migration_import`
(`db/gtfs_editor/0031_migration_imports.sql`: the manifest, the file's sha256,
`since_version`, the drafts, the report) and audited `migration_imported`;
writing a file is audited `migration_exported`.

### Dashboard

On master, the Feed page's **Move to prod** (admin): a box per part of the file
(stops, routes, stages, timetables, records), every one ticked, and **Download
for prod**; with every box ticked it asks for no `scopes`, which is the whole
feed, and with none ticked there is nothing to download. A committed draft's
page has **Download for prod** too.

The boxes were taken out on 2026-11-27, when a file downloaded without
timetables moved no stop list of a feed without stages (shillong_shared_cab
v19); `routes` has carried the stop lists since. They came back on 2026-11-30:
`timetables` and `records` are written from the whole timetable, loaded and
zipped in memory inside the request, and chennai_bus's whole feed (v427)
answered 503 on master while its stops, routes and stages downloaded in 7 s
(6 MB). chennai_bus takes its trips from the preprocessed feed (`trips_source`),
so leaving `timetables` out moves no trip it serves; with `records` left out too,
prod keeps its own agency, fares, shapes and the rest. Writing the whole feed in
the background, as imports are read in (18.15), is not done yet.
On prod, the Feed page's **Bring from master** (admin): the file, "Prod's own
edits count from version" for the first whole-feed migration, **Check** (a dry
run in the background), the report - each step, the drafts it would make, prod's
own edits with a **Take** box each, what prod refused, notes - and **Make the
drafts**, with the boxes ticked; then the history of read-ins with their drafts.

### Runbook: chennai_bus onto stages on prod

1. `0025`..`0031` on prod's database, then the image (the stage tables must be
   there; the feed stays `use_stages = false`).
2. On master: every stage draft committed, the ladder and MTC checks done. The
   Feed page's **Download for prod** (the whole feed).
3. On prod: **Bring from master**, with `since_version` the prod version the
   stage plan read. Read the report - prod's own edits, what prod refuses - and
   **Make the drafts**; a second person commits them. Again for `stages`, again
   for `route_stages`; take master's side of prod's own stage lists only where
   that is right, or give those routes stages on prod.
4. Again: the `switch` draft. Its warnings say how many routes change; commit it
   at a quiet hour. Turning it back off is the same change the other way.
5. Again: the temporary routes, then the timetable and the other GTFS files
   (the draft import's two steps).
6. From then on, a master draft moves to prod by its own **Download for prod**.

A feed **without stages** (shillong_shared_cab): the same file and the same
read-ins, `stops_routes`, then `route_stops` (the routes' stop lists), then the
timetable and GTFS files; the stage steps have nothing to do.

Tests: `tests/editor_migration_flow.rs`, registered in
`scripts/editor_flow_test.sh` (it needs a second local database with the editor
schema as prod, `EDITOR_TEST_PROD_DATABASE_URL`): master builds its routes from
stages while prod serves its own stop lists and edits a stop and a route itself;
the whole feed moves a step at a time, each a prod draft a second person
commits, the stages changing nothing prod serves until the switch, prod's own
edits kept and listed until one is taken, the switch refused while an active
route has no stages; then a single draft that goes in, the same one refused
again, and one that conflicts with prod's own edit until its master side is
taken. `tests/editor_migration_whole_feed_flow.rs`: a feed without stages and
without trips, whose calendar has no exceptions; master changes a stop list,
adds a second stop order, makes a route with its stops, tags a route, makes a
depot with a geofence, renames the agency and adds a fare, while prod changes a
stop list and adds a geofence and a fare of its own; the file carries every
part by default, and reading it in step by step leaves prod with all of
master's and its own. Unit tests in `src/editor/migration.rs` (the file read
back and a damaged one refused, merge chains, field and hash comparisons,
prod's history, the plans of stops, stop lists, geofences, stages and temporary
routes, what a file lacks). The dashboard: `node dev/ui_smoke.mjs --migration` against the mock,
which plays master or prod (`--environment`, or `/__dev/environment`).

## 24. Stop, terminal and depot geofencing (2026-10-17)

Delhi DTC's BMS tender (RFP section 4.8) asks for stoppage, terminal and depot
geofencing, plus route fencing, as business rules the vendor formalizes.
Detection - a vehicle entering, dwelling at and leaving a geofence - runs in
gps-processor against its own proven hysteresis state machine
(`observe_terminus_turnaround()`); this section is only the editor-owned data
those checks read. Route fencing is unrelated to a point geofence (it is the
route's polyline plus a deviation buffer, already working in gps-processor as
`distance_to_polyline` against `route_fit_gate_m`) and is not part of this
section.

Three concepts, two of them stored and one derived:

```
gtfs_stop.is_depot ──▶ this stop is a depot; independent of whether its
                        geofence has been surveyed yet
gtfs_geofence       ──▶ the stop's surveyed boundary, if any: a circle by
                        default, or a custom-drawn shape
"terminal"          ──▶ not stored: a stop is the terminal of a route
                        whenever it is first or last in that route's stop
                        sequence (section 16's patterns), read fresh each time
```

A terminal gets no column and no table. Storing it would duplicate what the
route's own stop order already says and could drift from it the moment a
pattern changes; a reader asking "is this stop route 42's terminal" asks the
pattern, the same way everything else about a route's ends already does.

A depot is a property of the stop, not of its geofence: a stop can be marked a
depot before anyone has surveyed its boundary, and a geofence can exist for an
ordinary stop that is not a depot at all (most are). The two facts are
independent, so they live on different rows.

Schema: `db/gtfs_editor/0033_stop_is_depot.sql`, `0034_geofence.sql` and
`0035_geofence_polygon.sql` (all safe to run twice). `is_depot` is one boolean
on `gtfs_stop`, additive like `unserviceable` (section 21). `gtfs_geofence` is
a new table, one row per stop - `PRIMARY KEY (gtfs_id, stop_id)`, like
`gtfs_service` is keyed by `service_id` rather than a surrogate id, because a
stop has at most one surveyed boundary at a time. The row simply does not exist
until the field survey happens.

`shape` says which of two the row carries - `"circle"` (the default; what most
stops need) or `"polygon"` (a depot fence or a footprint a disc does not fit,
traced on the map). Exactly one of `radius_m` or the `polygon_*` pair is set,
enforced in Postgres by `gtfs_geofence_shape_check` rather than left to the
application:

| column | |
|---|---|
| `stop_id` | the stop surveyed, FK to `gtfs_stop` |
| `lat`, `lon` | a circle's centre; a polygon's reference point (its vertices' centroid, for map centring only - not used for containment) |
| `shape` | `"circle"` or `"polygon"` |
| `radius_m` | the circle's radius, metres, `> 0`; `NULL` for a polygon |
| `polygon_lat`, `polygon_lon` | parallel arrays of the shape's vertices, `>= 3` points, same convention as `gtfs_shape.shape_pt_lat/lon` (section on GTFS shapes); both `NULL` for a circle |
| `row_version`, `created_at`, `created_by`, `updated_at`, `updated_by` | as every other editor row |

### Changes

| entity / op | `after` | validation |
|---|---|---|
| `stop` / `update` | adds `is_depot` | boolean |
| `geofence` / `create` | `{stop_id, lat, lon, shape?, radius_m, polygon}` | `shape` defaults to `"circle"`, which then needs `radius_m`; `"polygon"` needs `polygon` (`>= 3` points) instead, never both; `entity_key` must equal `stop_id`; the stop must exist and not be deleted; error `geofence_exists` if the stop already has one |
| `geofence` / `update` | any of `{lat, lon, shape, radius_m, polygon}`; `lat` and `lon` given together | a field not given keeps its live value *for the row's current shape*; `radius_m` or `polygon` given for the other shape is refused; switching `shape` needs the new shape's defining field in the same change, and clears the old shape's field; error `geofence_not_found` if the stop has none |
| `geofence` / `delete` | `null` | error `geofence_not_found` if the stop has none |

A geofence conflict reads "The geofence of stop `{key}`", the same `conflict_on`
machinery every other entity uses (section 3, "Commit").

`GET /feeds/{gtfs_id}/geofences` lists every stop's geofence (`stop_id,
stop_name, lat, lon, shape, radius_m, polygon, row_version, created_at,
created_by, updated_at, updated_by` - `polygon` as `[{lat, lon}, ...]`, matching
how a shape's own points already read; `null` when the shape is a circle), the
same `{items, next_cursor}` shape as `/feeds/{gtfs_id}/services`. A stop read is
not yet widened to carry its own geofence inline - this is the one the
dashboard's **Depots & geofences** page would use first.

The editor UI (`editGeofence` in `editor-ui/js/editors.js`) draws the shape on
the map rather than asking for numbers blind: a circle gets a draggable centre
pin and a resize handle; a polygon gets draggable vertex markers, a click on
the map to add one, a double-click to remove one (`>= 3` enforced client-side
too). Switching shape mid-edit converts the current one into a starting point
for the other (a circle into an octagon, a polygon into its centroid and mean
vertex distance) rather than discarding it. Viewing a stop (`showStop` in
`explore.js`) draws its existing geofence read-only, via `map.showGeofence`.

### Not yet

- **Nothing reads this from GIMS yet.** gps-processor's stop sync
  (`spawn_stop_refresh_task`, a periodic fingerprinted pull of GIMS's
  `/stops/{gtfs_id}` and `/routes/{gtfs_id}`, not a Redis hot-swap) would need
  `is_depot` and the geofence added to that response and to its `StopDetails`,
  and `observe_terminus_turnaround()` generalized from one hardcoded terminus
  per route to an arbitrary `device_id:geofence_id` lookup. Both are
  gps-processor work, not GIMS's.
- **Route fencing's threshold is not DTC-editable.** `route_fit_gate_m` is a
  fixed startup value in gps-processor (`config.route_fit_gate_meters`), not
  synced from here or any other DTC-editable config, and today it only drives
  an observation-only shadow signal, not an enforced alert. RFP 4.7 and 4.8 both
  ask for DTC-editable thresholds ("to be defined by User"); this is a real gap,
  not a wiring detail, and is unaddressed by this section.
- The depot in/out-shed event-recording pipeline (comparing an arrival against
  a waybill's scheduled time, early/late relaxation) is not built. This section
  is the geofence data it would read, nothing more.
- No dedicated flow test yet (compare `tests/editor_unserviceable_flow.rs`):
  worth adding once the dashboard page using this exists, to cover the create /
  update / delete findings above against a real database the way every other
  section's tests do.

## 25. Weekly map lines from GPS (2026-10-07)

Once a week GIMS rebuilds every route's map line from its buses' pings and
puts the routes whose line changed, or had none, into drafts of up to 100
routes. A person checks and submits each, someone else approves and commits it;
nothing goes live on its own. Code: `src/editor/gps_polyline_sync.rs`, the read in
`src/editor/gps_line/batch.rs`.

```dhall
gtfs_gps_polyline_sync = Some
  { author_email = "gps-polyline-sync@…"   -- required: the account the drafts are made as
  , feeds = Some [ "chennai_bus" ]         -- default chennai_bus
  , draft_size = None Natural              -- routes per draft, default 100
  , bus_days_per_route = None Natural     -- bus-days read per route, default 16
  , groups = None Natural                  -- routes read and built in this many groups, default 8
  , osrm_parallel = None Natural           -- routes built and snapped at once, default 4
  , run_budget_minutes = None Natural      -- the whole run, default 360
  , route_ids = None (List Text)           -- only these route ids (testing); default every route
  , min_runs = None Natural, max_missed_stops = None Natural
  , clickhouse_min_gap_ms = None Natural   -- the run's reader: ms between query starts, default 100
  , clickhouse_max_concurrent = None Natural -- its queries at once, default 3
  , page_rows = None Natural               -- bus-hours per answer, default 1000
  }
```

It needs `gtfs_gps`. `author_email` is an ordinary editor account an admin
creates once (Users page); no grant is needed, and nobody signs in with it. It
only authors the draft: a person opens it, checks the lines and submits it, and
someone else approves it (section 3, maker-checker).

**When and where.** A Kubernetes CronJob runs it as a process of its own: once
a week it starts a pod from the GIMS image running `./gtfs-routes-service
--gps-polyline-sync` (`src/main.rs`, like `--build-snapshot`). That process reads the same dhall
config, sets up only the editor's state (`EditorState::init`: the database pool,
the ClickHouse reader, OSRM) - no HTTP server, no GTFS feed loaded - runs every
feed in `feeds` once (`run_job`) and exits: 0 when each feed drafted, found
nothing, was already done this week or was running elsewhere; 1 (the Job shows
as failed) when the sync is not configured or a feed's run failed. So the
reading and building use only that pod's memory and CPU; the GIMS pods serving
traffic take no part. A run started with a measured 20 MB before any reading
(2026-10-06); size the pod from a full run's peak (`/usr/bin/time -l`, "maximum
resident set size").

It is this week's scheduled run: its drafts are titled `GPS polylines 2026-W41`
(or `… (k/n)`, below), and a second run the same week finds them and stops
(`AlreadyDone`) - unless every one of them was discarded: discarding the week's
drafts and running again is how a week is redone (2026-W45 was, after the
side-street fix in 17.3). One run at a time:
`pg_try_advisory_lock(hashtext('gps-polyline-sync:{gtfs_id}'))` (another is
`Busy`). An admin can run it at once from the editor's API, `POST
/internal/gtfs-editor/feeds/{g}/gps-polyline-sync` (SSO, admin) → 202; that run
goes on in the GIMS pod that took the call, its titles carry `(manual …)`, and
it is not limited to one a week. GIMS pods never start it on their own: the
schedule is the CronJob's.

```yaml
apiVersion: batch/v1
kind: CronJob
metadata:
  name: gims-gps-polyline-sync
spec:
  schedule: "30 21 * * 6"            # Sun 03:00 IST (Sat 21:30 UTC)
  concurrencyPolicy: Forbid          # never two at once
  successfulJobsHistoryLimit: 3
  failedJobsHistoryLimit: 5
  jobTemplate:
    spec:
      backoffLimit: 1                # one retry; a retry the same week stops at AlreadyDone
      activeDeadlineSeconds: 25200   # 7 h: run_budget_minutes (360) and slack
      ttlSecondsAfterFinished: 86400 # the finished Job and pod are removed a day later
      template:
        spec:
          restartPolicy: Never
          containers:
            - name: gps-polyline-sync
              image: <the GIMS image:tag the deployment runs>
              command: ["./gtfs-routes-service"]   # WORKDIR is /app
              args: ["--gps-polyline-sync"]
              env:                     # as the GIMS deployment: DHALL_CONFIG and its secrets
                - name: DHALL_CONFIG
                  value: <the deployment's mounted dhall path>
              # volumeMounts / envFrom: the same config and secrets as the deployment
              # no readiness or liveness probes: the job serves no HTTP
              resources:
                requests: { cpu: 500m, memory: 1Gi }
                limits:   { cpu: "2",  memory: 2Gi }
```

The image needs no change: the mode is in the same `gtfs-routes-service`
binary. Its last line is `CMD ["./gtfs-routes-service"]`, not an `ENTRYPOINT`,
so a container's `args` replace the whole command: `args:
["--gps-polyline-sync"]` alone would try to run a program of that name and the
pod would not start - hence `command` above. `DHALL_CONFIG` must be the
deployment's mounted config: the image's default (`build_snapshot.dhall`) has no
editor or GPS settings, and the job exits 1 ("the GTFS editor is not enabled").
The image's `HEALTHCHECK` is Docker's and Kubernetes ignores it. If the
deployment runs the binary through a wrapper (a pipe into
`/usr/sbin/log-processor`), the job's `command` is that wrapper with
`--gps-polyline-sync` added to the binary in it. To run it at once:
`kubectl create job --from=cronjob/gims-gps-polyline-sync gps-sync-manual-$(date +%s)`
- the same separate pod, this week's title.

It needs what the run reads and writes, as the deployment does: the MTC
internal database (`internal_database_url`), ClickHouse (`gtfs_gps`,
`gtfs_gps_clickhouse_password`), OSRM (`osrm_url`), and the editor settings
`EditorState::init` checks (`gtfs_editor_enabled`, its JWKS url, audience and
TOTP key, though nobody signs in).

**Which routes.** Every route, every week (only those whose id is in
`route_ids` when set), except hand-drawn lines (`polyline_source` `manual`
or `upload`) and routes in this account's submitted or approved sets until
those are reviewed; routes in its earlier drafts are checked again.

**Reading** (`gps_line::batch`), once for the whole feed rather than per
route. Per-route reading (section 17) scans every day once per route: about
14 queries a route, ~77,000 a week for ~5,500 routes. Here:

Pings are taken by the GTFS **`route_id`** each trip was assigned (the
`route_id` column, filled from the trip assignment, as the control center shows
trips), not by the route number on the pings (`routeNumber`, which gps-processor
looks up from its own route tables). That number covers every variant at once
and can be another route's: on 2026-10-04 the Tambaram trips of 104A (route
1987) carried `104ACT`, and a
per-number read built 1987's line from Avadi ⇄ Kilambakkam trips (route 1983)
that share 19 of its 24 stops. That day 74% of pings (78% of buses) carried a
`route_id`; the rest are outside an assigned trip (depot runs, waiting).

1. *Index*: one query per day for the whole fleet (`index_sql`): every
   (route id, bus) with its pings and first and last ping of that route,
   packed one row per bucket of route ids (32 rows). Seven queries for a week.
2. *Choose*: per route id, its busiest bus-days, newest day first and spread
   over the week, at least 120 pings each, `bus_days_per_route` in all.
3. *Groups*: route ids hashed into `groups` groups. Per group, the chosen
   buses' pings over the hours they ran a route (45 min each side), in answers
   of at most `page_rows` bus-hours (the sync's own, below), averaged to 20 s, each point with
   the route id it carried (`group_tracks_sql`). A bus-day keeps the points
   carrying its route id or none, in its span (`attribute`). The points are
   held in memory only while the group is built.
4. *Stops*: the group's stop lists in one query
   (`service::load_patterns_read_rows`, first stop order, both primary keys),
   the route page's rows through `served_stops`; no per-route `route_detail`
   (which also reads the timetable).
5. *Build*: per route of the group, section 17's steps 3 and 4
   (`build_line`, off the async thread) on its route id's tracks, then OSRM
   (`finish`), `osrm_parallel` routes at a time; then the rules below.

The table is `ORDER BY timestamp`, partitioned by week, with no index on
`deviceId` (`SHOW CREATE TABLE`, 2026-10-03): a query skips data only by time,
so each window reads its whole hour whichever buses it names. Scans are hours
x (buses that hour / `page_rows`); groups only bound memory.

The CronJob reads through a ClickHouse reader of its own (`run_job`,
`SyncSettings::read_settings`), not the editor's: its own gap between query
starts (`clickhouse_min_gap_ms`, 100), queries at once
(`clickhouse_max_concurrent`, 3) and `page_rows` (1000; the editor keeps
`gtfs_gps.page_rows`, 100, and 350 ms). Every answer is gzipped
(`enable_http_compression=1`; the same rows, fewer bytes). Why, from
`system.query_log` (2026-10-05, W41, `page_rows` 100 and 350 ms): 5,816 track
queries, each ~92 ms on the server (p95 320 ms), reading one whole hour (~1 M
rows, 23 MB) to return ~85 bus-hours (~800 KB) with ~9 MB of memory. The
server worked ~9 min; the read took ~35 min, because the reader starts one
query per 350 ms whatever the concurrency (5,816 x 0.35 s = 34 min). And each
hour was scanned ~37 times (5.9 B rows, ~134 GB). With 1000 bus-hours an
answer a group's buses of a day (~600) fit one query per hour: each hour is
scanned once per group, ~1,000 queries a run instead of ~5,800. A manual run
(the API) uses the editor's reader.

A query that fails is asked twice. A day of the index still unread stops the
run with an error; a window still unread marks `stopped: "budget"` on only the
routes whose buses it held, and those routes are skipped. On 2026-10-01 a
full day was 22.5 M pings from 4,587 buses, and scanning it took 0.4 s.

**Per route**, on what was read:

- *Evidence*: at least 3 runs (`min_runs`), however many buses made them,
  matched `osrm`/`partial` over at least 0.90 of the length, not truncated,
  not stopped by the budget. Otherwise skipped (`low_evidence: …`).
  `gps_line`'s own floor is also 3 runs (else `not_enough_runs`).
- *Change*: both lines cut to the stretch between where the first and last
  served stops fall on them (a depot or terminus approach is not the route;
  the whole line for a loop), resampled every 10 m; each point's distance to
  the other line, both ways. Changed when the longest stretch more than 50 m
  away is at least 300 m, or the 95th percentile distance is at least 50 m, or
  the length differs by 5% or more. Both rules ask only whether a point is
  more than 50 m away, so a distance is measured exactly up to there (a grid
  of 50 m cells: each point against the other line's segments in the cells
  around it, O(n + m)) and anything farther counts as off; the logged
  distances read `inf` past ~100 m.
- *Stops*: a changed line is proposed when it misses (more than 30 m away) at
  most 5 served stops (`max_missed_stops`), or no more than the live line
  misses; failing both, `misses_stops: N of M (live K)`. A stop no line
  reaches (a wrong position) does not block a route. No live line, or a road
  route through the stops (`osrm`, which misses none whichever way the buses
  go): proposed whatever its stops.

**The drafts.** A week's proposals go into drafts of at most `draft_size` (100)
routes: changed lines first, then routes without a line, never both in one
draft, each kind in route id order (`batches`). One draft keeps the plain title;
more are `GPS polylines 2026-W41 (1/22)`, `(2/22)`, …. Each gets a
`route/update` of `{encoded_polyline, polyline_source: "gps"}` per route and is
left as a draft; its description is one line (the days read, which draft of how
many, how many routes and of which kind, and the week's total). A route
proposed again is taken out of this account's earlier drafts (one left empty is
discarded); everything else in earlier drafts stays. No proposals, no draft.
Every route's decision and distances are logged.

**Checking it.** On the draft page each route's inset map, and on the route
page opened from the draft (its link carries `?draft=<change set id>`, shown
read-only when it is not the viewer's open draft), the live line is dashed grey
and the new one solid, with a line saying how far apart they run: the length of
each more than 50 m from the other, the longest such stretch, the 95th
percentile distance and the length difference (`lineDeviation` in
`editor-ui/js/util.js`, the same resampling as above; whole lines, not cut at
the end stops).

Tests: `editor::gps_polyline_sync::tests` (the comparison, the decision, the
drafts' batches and titles, the config) and `editor::gps_line::batch::tests` (the statements pass
the read-only guard, route ids with stray spaces merge, the choice of bus-days, groups, points
attributed to a bus-day, and a week of a fake fleet read and built).

## 26. A node's versions, and rolling it back (2026-11-05)

Every committed draft already keeps what it changed: each `gtfs_change` holds
`before` - the node as it was when the change was made, in read shape - and
`after`, and its set the feed version it went live in (`committed_version`).
Commit refuses a change whose base row version or rows hash moved, so a
committed `before` is exactly the node just before that version, and `before`
with `after` laid over it the node just after. A node's history is therefore
read, not recorded anew: no table, no trigger, no migration.

**A node** is one thing a draft edits: a stop, a station, a route (its name,
colours, map line and other routes.txt fields), one of a route's stop orders
(`route_stops`, `pattern_key` 1 unless asked), a stage (`<id>|<direction>`; a
bare id is resolved when one stage carries it), a route's stage list
(`route_stages`), or a row of a record file (`agency`, `fare_attribute`,
`pathway`, ... - section 18.5).

**Its versions** are the committed changes that touched it, newest first, each
with its draft, feed version, committer and the node it left (`state`):

- **Its own** (`direct: true`): an update, replace or create of that node.
  These are versions to restore: `state` is `before` with `after` over it (a
  create's `after`; a replace's rows or stages).
- **In passing** (`direct: false`): a stop or station merged into it, a station
  taking or letting go of it as a platform, a stop merge moving a route's rows
  (`before.affected`), a stage split or merge, a diversion switched, a route's
  stages replaced (for its stop list). Listed, so the history has no hole, but
  no version to restore: the change records what moved, not the whole node
  (`why_not` says what it was).
- A delete, a merge of the node itself away, a split: listed, not restorable.

`original` is the node before its first recorded edit (that edit's `before`),
restorable like a version. `is_live` marks the version (or original) the live
node matches. **`unrecorded_change_after`**: the node a version left differs
from the next version's `before` (or, after the last, from the live node) with
nothing listed between them - something this history does not see changed it:
a seed, a script, a migration from master, or a stop merge editing the rows of
a stage that calls at the stop. Said, never hidden: a history that skipped it
would show a version as live that is not.

**A rollback never writes the feed.** It adds **one ordinary change** to a draft
through the same path as `POST /change-sets/{id}/changes` (`add_change_to`):
the node's `update` (stop, station, route, stage, record) or `replace` (stop
list, stage list), whose `after` carries the version's values of **only the
fields that differ** from the live node. So it is shape-checked, based on the
live row version or hash, validated - the fare rules on a stop list included,
and as everywhere only problems it introduces block it - audited, and goes live
only when someone else approves and commits the draft. A rollback overtaken by
another commit of the node conflicts at submit or commit like any other change.

- A position is restored whole (`lat` and `lon` together).
- A field the old snapshot does not carry (one added to the schema after it)
  is left as it is, never cleared.
- A field the change type cannot set is **listed in `not_restored`**, not
  dropped silently: a stop's `parent_station` (restore the station instead), a
  stop's `location_type`, a stage's `direction` (part of its key).
- A null the change type refuses (`name`, `schedule_source`, `route_type`,
  `active`, `unserviceable`) is not sent.
- A stop list is compared on the replace fields its old rows carry (`stop_id`,
  `stop_type`, `stage_no`, `stage_name`, the marker's, `stop_name_override`,
  `provider_id`), and sent with `base_rows_hash` of the live list. A stage list
  is compared stage by stage with its numbered fare stages, and sent with
  `base_stages_hash`; a `before` from a time a stage list did not record
  directions sends bare ids, which resolve when one stage carries the id.
- On a feed served from its stages a route's stop list is what its stages make;
  restore its stages or the stages' own versions there.

Refused: a version that is not the node's (404 `version_not_found`), one with no
node to restore (409 `not_restorable`, saying why), a node deleted or merged
away (409 `node_gone` - restoring a deleted stop is a change type the editor
does not have yet), a draft that already changes the node (409 `node_in_draft`
with its `change_id`: a second change would be based on the first), and a
rollback to what the node already has (409 `nothing_to_roll_back`). A refused
rollback that would have made a new draft leaves none behind: it is one
transaction, under the feed lock (section 3).

| method | path | |
|---|---|---|
| GET | `/feeds/{g}/history/{entity}/{key}?pattern_key=` | `{node, label, exists, live, versions: [{change_id, change_set_id, title, feed_version, committed_at, committed_by, entity, entity_key, op, direct, before, after, state, restorable, why_not, is_live, unrecorded_change_after}], total, truncated, original}`; the newest 200. 400 `not_a_node` for an entity that is none. Viewer of the feed |
| POST | `/feeds/{g}/history/{entity}/{key}/rollback` | `{change_id, side?: "after" \| "before", change_set_id?, title?, pattern_key?}`: `after` (the default) is the node as that version left it, `before` as it was just before it - undoing that one version. Into the draft named, which must be a draft of the feed, or a new one titled "Roll back <node> to v<N>" (or `title`). 201 `{change_set_id, created_set, change_id, node, to_feed_version, side, fields, not_restored}`. Editor of the feed |

Audit: `node_rolled_back` on the draft, beside the change's own
`change_added`: `{change_id, node, to_change_id, to_change_set_id,
to_feed_version, side, fields, not_restored}`.

**Dashboard.** A "Versions" section, folded, at the foot of the stop and station
panel, the route panel (a picker: name, colour and map line; stop list; and
stages on a feed served from them) and the stage panel. Each version names its
draft (linked), when, who committed it and what it changed ("Changed name,
position", "Replaced the list: 14 stops → 8 stops"), marks the live one, and
says when something it does not show changed the node afterwards. "Restore this
version" (and "Restore this" on the original) asks where the change goes - the
draft being edited or a new one - then opens that draft. Nothing is restored on
a node that is gone, or to the version that is live. A server without the
endpoint answers 404 and the section stays empty. `dev/mock_server.py` lists a
stop's, station's, route's and stop list's own changes and rolls them back the
same way.

Tests: `editor::history::tests` (laying `after` over `before`, only what
differs, a position whole, a field the old snapshot lacks left alone, a stop's
station reported, stop lists compared on the old rows' fields, stage lists by
numbered stages, a station's members) and `tests/editor_history_flow.rs` (a
stop's two versions and its original; a viewer refused; a rollback to the first
version as a new draft of the name alone, live only after someone else commits
it, then the newest version; the node once per draft; nothing to roll back
leaving no draft; to before the first edit, name and position; a stop list cut
short and put back with the live base, through the fare check; a rollback
overtaken by another commit conflicting at submit; a write round the drafts
reported; every node kind's read). `tests/editor_migration_flow.rs` covers an
editor reading in one draft's file (in the background too, polled by them and
not by a viewer), refused the whole feed's, and taking master's side.

## 27. A stop the route's line passes by: "the bus may not stop here" (2026-11-23)

A line drawn from GPS (sections 17 and 25) follows where the buses went. Where
they take a flyover or a bypass past a stop on the service road, the line passes
the stop by, and a rider waiting there may be passed by too. GIMS says so on the
route's mapping of that stop:

```
RouteStopMapping.offRouteLine = true   -- the route's line passes more than 100 m from the stop
```

### Measured by the version poll, stored, read by every pod (2026-11-24)

The flag is derived from committed rows, so it is measured once per feed version
and stored; the pods that serve read it. There is no separate job or timer: a
flag can only change when a feed's version does, and every pod already polls
for that. Code: `src/services/off_route_line.rs`,
`GTFSService::sync_off_route_line`; schema
`db/gtfs_editor/0037_off_route_line.sql` (safe to run twice).

```
every GIMS pod, every version poll (gtfs_version_poll_seconds), after it has
loaded the DB feed versions that moved:
  runs(): one read of gtfs_off_route_line_run - each feed's measured version and revision
  per DB feed the pod serves on a version no run covers
    claim(): pg_try_advisory_xact_lock('off-route-line:{g}'), and the run read again
             under it; taken -> Busy, covered by now -> UpToDate: measure nothing
    measure() over the lines and stops this pod serves, off the async threads
    Claim::store(), in the same transaction:
      gtfs_off_route_line      (gtfs_id, route_id, stop_code, distance_m)
      gtfs_off_route_line_run  (gtfs_id, feed_version, threshold_m, revision, ...)
                               revision moves only when the set of flagged stops does
  per DB feed whose stored revision is not the one the pod serves (stored by this
  pod just now, or by another one)
    read the flags and patch them in place: the feed's mappings and /version hash
every pod, on a DB feed's reload (boot, snapshot boot, the version poll)
  reads the stored flags with the feed
```

- **One measurement a version, on one pod.** A feed is measured only when the
  version a pod serves is newer than the one its flags were measured on, or
  they were measured at another threshold. Every pod reaches a new version
  within a poll of the others, so the lock is taken *before* measuring: one pod
  spends the CPU, the others find the lock taken, measure nothing, and pick up
  what it stored on a later poll. A pod still serving an older version never
  measures over a newer one's flags. Nothing changed, nothing is measured: the
  poll's cost is the one small read above.
- **No version bump.** Storing the flags does not move `gtfs_feed.version`, so
  it reloads no feed and fires no webhook or release: the flags are derived, not
  an edit, and never go through a draft. The tables have no `row_version` and
  no touch trigger, so measuring cannot conflict with a draft either.
- **A commit's flags follow it within a poll or two.** The reload a commit
  causes serves the flags stored before it; the first pod to reload measures
  the new version in that same poll and serves the result, and the others serve
  it on their next poll (`gtfs_version_poll_seconds`, default 5). A stop moved
  onto a line keeps its flag until then, and one moved off it gets the flag then.
  The poll that measures is longer by the measurement (below), on one pod, once
  a version.
- **`/version` moves with the flags.** A DB feed's hash takes the revision it
  serves (`db_feed_data_hash`), so a client that caches by it reads the routes
  again when a flag changes. A feed never measured hashes as it did before this
  existed.
- **DB feeds only.** A preprocessed feed's lines are not the editor's and are
  never measured; it carries no flag.
- **Failures.** A pod that cannot read or write the tables (0037 not applied)
  serves the feed unflagged, logs it once, and tries again on the next poll. A
  measurement that fails rolls its claim back, and the next poll tries again.

`gtfs_off_route_line` is also the list to review: which routes pass which stops
by, and how far (`distance_m`), with `gtfs_off_route_line_run` saying which
version, when, by which pod and in how long.

### What is flagged

`measure` takes each route's `encoded_polyline` and flags the route's stops more
than `OFF_ROUTE_LINE_M` (100 m, `src/models.rs`) from every segment of it.

- **Per route.** The same stop can be on one route's line and off another's, so
  the flag is on the route's mapping (`/route-stop-mapping/{g}/route/{code}`,
  `/route-stop-mapping/{g}/stop/{code}`) and never on a stop-wide answer
  (`/stops/{g}`, `/stop/{g}/{code}`).
- **No line, no flag.** A route without a line, or with a line of one point,
  flags nothing: nothing says the bus goes elsewhere.
- **Bus routes only.** A rail route (`mode` not `BUS`) flags nothing: its line
  is drawn by hand, and a station's point can be a building well off the track.
- **Any bus line.** A hand-drawn or uploaded line is measured the same way; a
  line routed through the stops by OSRM passes within metres of each by
  construction, so it flags none.
- **Why 100 m.** On chennai_bus GPS lines (routes 2143, 2288, 543001,
  2026-11) every stop the buses serve is 0-35 m from the line (kerb, road width,
  snapping to the road's centre); the one stop the line never reached was 848 m
  off. 100 m sits well clear of both. Changing it measures every feed again on
  the next poll after the deploy (`threshold_m`).
- **What it does not catch.** It asks only whether the line comes within 100 m:
  a stop across a divided road, on a parallel street less than 100 m away, or
  passed only on the other leg of a loop is not flagged.

**How it measures.** The line is flattened to metres once (`Planar` around its
first point). A stop's distance to a segment is to the nearest point on it.
Each stop is looked for along the line from the segment the last stop was found
near, so a route whose stops run the line's way costs about one pass of its
line. A stop that is off costs a full pass, which also gives its distance; a
line drawn against its stops' order costs a pass per stop. Measured with
synthetic chennai-sized feeds (5,500 routes, 2,000-point lines, 50 stops a route,
optimised build, one thread): ~0.1 s typically, ~0.25 s with 5,000-point lines,
~1.15 s when every line runs against its stops - paid once per feed version, on
one pod, off the threads that serve.

It is only a hint: it does not stop a trip calling at the stop (that is
section 21's `unserviceable`), and the stop can still be chosen. nammayatri's
rider-app passes it on as `FRFSStationAPI.offRouteLine`, and the app shows
"Bus may not stop here" beside the stop.

Tests: `services::off_route_line::tests` (a stop off the line and how far, a kerb
stop on it, stops out of order along the line, a rail route, a route without a
line, a stop called at twice, applying flags per route and clearing them, and
which runs cover a version); `services::gtfs_service::tests` (the stops list
dropping `offRouteLine`, and the hash moving with the revision only once there
is one); `tests/gtfs_off_route_line_flow.rs`, against
a real database with two pods on the feed: nothing flagged before a poll has
measured it; a poll that finds the lock taken measures and stores nothing; the
pod that measures serves the flags in that poll, and only the bus route flags
the stop, the stop-wide answer does not, and `/version` moves; the other pod
picks them up on its poll without measuring, with the same hash; the next poll
stores nothing; a stop moved onto the line keeps its flag through the commit's
reload and loses it on the poll that measures the new version; a pod still on
the old version does not measure over it; `gtfs_feed.version` moves only with
the commit.


## 28. Editing a route's map line by hand (2026-11-26)

Until now the only way to change a route's map line was to replace all of it:
a road route through the stops (`polyline:osrm`) or the path the buses drove
(`polyline:gps`, sections 17 and 25). Neither can fix one stretch. A GPS line
that takes a flyover past a stop on the service road (the "bus may not stop
here" of section 27), a router that cuts through a lane the buses never use, a
loop at a terminal drawn the wrong way round: each is a few hundred metres of a
line that is otherwise right. The dashboard now edits the line itself.

```
Route > Edit name, colour and map line > Map line > Edit the line on the map

  the line (proposed in this editor, else saved, else straight through the stops)
  drawn in teal with a handle on each point
    drag a point                       moves it
    drag the faint point mid-segment   bends the line there (adds a point)
    double-click / right-click a point removes it (two must remain)
  Redraw a stretch
    click the line where it starts (A), where it ends (B), either order
    click the map where it should go instead, in order: any number of points
      Follow the roads   POST /feeds/{g}/polyline:road  [A, points..., B]
                         and the answer replaces A..B
      Straight lines     A, the points, B replace A..B
  every step is one undo (Ctrl/Cmd+Z), like the rest of the panel
  Add to draft -> a route change {encoded_polyline, polyline_source: "manual"}
```

- **Saved as `manual`.** The line goes into the draft as any other line does,
  with `polyline_source: "manual"`, and is reviewed and committed the same way.
  The weekly line from GPS (section 25) skips hand-drawn lines, so an edit is
  not undone the next Monday. The panel says so. To hand the route back to the
  weekly sync, suggest a line from GPS and commit that.
- **Handles only where they can be used.** A line from GPS has thousands of
  points. Handles are drawn for the points on the map, and only while there
  are 400 or fewer of them (`LINE_HANDLES_MAX`); past that the panel says to
  zoom in. Mid-segment handles are drawn only where the two points are at
  least 28 px apart on screen. No handles while a stretch is being picked: a
  click is for the stretch then.
- **A stretch is picked on the line.** A click is snapped to the nearest place
  on the line, and only if that is within 30 px on screen; anything else is
  refused with "That is not on the line". A stop's dot counts as the place it
  is. The stretch replaced runs from A to B along the line, whichever was
  clicked first; on a route that passes a place twice, the nearer pass is
  taken. A and B themselves stay on the line, joined to whatever replaces the
  stretch, so the line has no gap where the router snapped them to a road.
- **`polyline:road` is not a route's road route.** It routes through exactly
  the points it is given: no stops, no feed read, nothing saved, at most 25
  points (one OSRM `/route` request, 12 s). It names a failure the way the
  person placed the points: "there is no road near point 2 you placed", "no
  road from the start of the stretch to point 1 you placed".
- **Which stops the line passes by.** Under the line's status the panel lists
  the route's boarded stops (not jump or hidden stops, not shaping markers)
  that the line passes more than 100 m from, the same rule and distance GIMS
  flags "the bus may not stop here" by (section 27), and rings them in red on
  the map. It follows every edit, a suggestion and the saved line alike, and
  uses the route's stops as the draft has them (`preview/routes`). "Show" on
  one zooms to it and the line beside it.
- **Starting from nothing.** A route with no line, saved or proposed, starts
  from a straight line through its boarded stops and shaping markers in order,
  the waypoints `polyline:osrm` would use, with stops that share a point
  drawn once. That first line is itself the first edit, so undoing it leaves
  nothing proposed.
- **No new schema.** `manual` was already an accepted `polyline_source`
  (section 3's validation table, 0021's CHECK).

Code: `editor-ui/js/line.js` (encoding, snapping a click to the line,
replacing a stretch, the stops passed by; no DOM), `map.editLine` and
`map.showOffLine` in `editor-ui/js/map.js`, the Map line section of
`editRouteDetails` in `editor-ui/js/editors.js`, `handlers::polyline_road`.

Tests: `editor-ui/dev/line_test.mjs` (`node --test dev/line_test.mjs`: the
encoding against Google's example, the nearest place on a line, a stretch
replaced in either order with the rest of the line kept, a line through the
stops, the stops more than 100 m away and a detour that takes the flag away);
`tests/editor_gps_line_flow.rs` (`polyline:road` through three points in one
OSRM request, a point with no road near it named as placed, a leg with no
road, and what is not a stretch refused before OSRM is asked);
`node dev/ui_smoke.mjs --map-line-edit` against `dev/mock_server.py` (a route
with no line drawn through its stops; a point dragged off a stop, listed and
ringed, undone and redone; a bend added and removed; a stretch picked end
first, a click off the line refused, the road router's reason, then routed
along the mock's roads through a point; a straight line from A to B; Show;
into the draft as `manual`, exactly the line edited). The mock routes a
stretch as an L along each leg, and `/__dev/map-line` with `{"road":
"no_segment"}` makes it fail.

## 29. Several routes on the map at once (2026-11-26)

The map showed one route at a time: the route page's line, or a draft's
proposal over it. Checking a corridor - where two routes share a road, which of
a number's variants runs where, whether a new line follows the same road as its
neighbours - meant opening the routes one after another. The dashboard now has
a page for several at once.

```
#/routes-map?ids=1102,1104,45B        (Menu > Routes on the map)

  Add a route        search by number or name (keyboard: arrows, Enter)
  each route         its map line in its own colour, its number in a chip where
                     it starts; no map line -> dashed through its stops
  the list           show / hide, Zoom, Remove, open the route; pointing at one
                     draws it thicker on top and fades the rest
  Show their stops   each route's stops in its colour (click one to open it)
  Fit all, Remove all
```

- **The address is the view.** The ids are in the address, in order, so a view
  can be bookmarked or shared, and the trail's Back returns to it as it was
  last. Adding or removing a route rewrites the address in place (no new
  history entry); the router and the trail follow it (`hash:replaced`).
- **At most 20 routes,** one `GET` each. An address naming more shows the first
  20 and says so; the search waits until one is removed. Ten colours, then the
  same ten again told apart by their dashes: a line long-dashed, no line
  dash-dotted, so no two routes look the same.
- **As the draft has them.** A route the person's draft touches or creates is
  drawn from the draft's preview, and the list says "as in your draft", the
  way the route page does. The others are live.
- **An unknown id is said, not dropped:** "No route NOPE in this feed.", with a
  Remove button, so a stale bookmark shows what it asked for.
- **From where routes are.** The home panel, a route page ("Show with other
  routes") and a stop's "Routes stopping here" ("Show these routes on the map":
  its active routes, each once) open the page with those routes.
- **Read only.** Nothing here writes; the Routes switch of the Show box hides
  the lines as it hides the route page's.

Code: `editor-ui/js/routes_map.js`, `map.showRoutes` and `map.fitRoutes`.
Tests: `node dev/ui_smoke.mjs --routes-map` against `dev/mock_server.py` (two
routes added by search, one with a drafted line drawn solid and one with none
dashed; picked out by pointing; their stops; one hidden; the Routes switch; the
address and the trail after a remove; an address with an unknown id; from a
stop's routes and a route page; twenty, every one looking different).

## 30. The base map: OpenStreetMap or Google Maps (2026-11-26, Maps JavaScript API 2026-11-27)

The dashboard's map was OpenStreetMap's tiles alone (`editor-ui/js/config.js`).
Google's map shows lanes, flyovers and named service roads that OpenStreetMap
lacks in places, which matters when checking a stop's kerb or a line drawn by
hand. A deployment with a Google Maps Platform key now offers both.

```
dhall (secrets for the key):
  gtfs_editor_map_tiles = Some
    { default = Some "google"                     -- or "osm" (the default)
    , google_api_key = Some secrets.google_maps_js_key
    , google_language = None Text                 -- optional, default the browser's
    , google_region = Some "IN"                   -- optional, default IN
    }

Google Cloud console, that key:
  APIs: Maps JavaScript API (enabled on the project, and in the key's API restrictions)
  Application restriction: HTTP referrers  https://{gtfs_editor_audience}/*
  Billing on

dashboard: Show box > Map: ( ) OpenStreetMap  ( ) Google Maps
  first: what this browser chose, else the server's default
```

- **Google's own map, under Leaflet's.** The dashboard loads the Maps
  JavaScript API (`https://maps.googleapis.com/maps/api/js`, with the key,
  `v=weekly`, `loading=async`, the language and region) the first time Google
  is shown - not before - and makes one `google.maps.Map` in a box under the
  Leaflet map, with Google's controls, gestures, keyboard and clickable places
  off. Leaflet keeps every overlay and every click, and Google's camera follows
  it (`moveCamera` on every move, and to a zoom's end as the zoom starts).
  Switching to OpenStreetMap hides that map and switching back shows the same
  one: one map load a page. Google's map has its own stacking context, so
  nothing of Google's rises over the overlays; Leaflet's bottom controls are
  lifted clear of Google's logo and copyright line. Zoom goes to 21 on Google,
  19 on OpenStreetMap (switching back zooms out to it).
- **Google draws its own logo and copyright**, as the Maps JavaScript API
  always does. The dashboard adds nothing of Google's.
- **GIMS calls nothing.** `GET /map-tiles` (anyone signed in) gives the default,
  and with a key `{key, script_url, language, region}`. GIMS needs no route to
  Google and no egress allowlist entry; browsers need `maps.googleapis.com` and
  Google's map hosts (`maps.gstatic.com`, `*.googleapis.com`).
- **The key reaches the browser,** as every Maps JavaScript API key does. Only
  signed-in editor users are given it (Pomerium and the editor's TOTP), and it
  must be restricted as above. It is never in GIMS's logs, its Debug output or
  a serialized config.
- **Fallbacks.** No key: OpenStreetMap, and no choice is shown. Google refusing
  the key (`gm_authFailure`: the Maps JavaScript API not enabled for it, the
  host not allowed, billing off) or its script not loading: OpenStreetMap, and
  the Show box says "Google Maps is not available now: ...". A browser that
  chose Google keeps the choice and gets Google back on a later load.
- **Insets stay OpenStreetMap.** The small read-only maps beside a draft's
  changes would each be a Google map load.

**Why the Maps JavaScript API and not the Map Tiles API (2026-11-27).** The
first version (2026-11-26) used the Map Tiles API: GIMS made a session and
read Google's copyright per view, and the browser fetched Google's tiles into
Leaflet. On master it failed with "Google refused the map session (HTTP 403):
Permission denied on the service" - the key was not enabled for the Map Tiles
API - and a key restricted to the editor's host could never have worked from
GIMS, whose calls carry no Referer. Beyond that, for an editor the Map Tiles
API is the dearer one: it bills every tile, and editing is panning and
zooming (20-60 tiles a move), against one Dynamic Maps load a page; and it
has a daily cap of 15,000 tile requests a project. At list prices (USD per
1,000; India billing): Dynamic Maps 70,000 loads free a month, then $2.10;
2D Map Tiles 700,000 tiles free, then $0.18 (globally 10,000 / $7.00 and
100,000 / $0.60). Ten editors' month, about 440 page loads and on the order
of 1.8 million tiles, is free with the Maps JavaScript API and about $190
(India) or $900 (global) with the Map Tiles API, past its daily cap. The
price of the change: the dashboard, which otherwise loads nothing from a CDN,
loads Google's script when Google is chosen. Google's terms about using its
services together with a non-Google map (OpenStreetMap is offered beside it)
are for whoever holds the Google account to confirm.

Code: `src/editor/map_tiles.rs` (the config and what `/map-tiles` says),
`handlers::map_tiles`, the base map section of `editor-ui/js/map.js`. Tests:
`editor::map_tiles::tests` (what the config allows and refuses, what
`/map-tiles` says, the dhall record and one from the Map Tiles days, the key
in no Debug line or serialized config) and `node dev/ui_smoke.mjs --map-tiles`
against `dev/mock_server.py`, whose Google is a stub script
(`/__dev/google-maps-stub.js`, recording what it is asked): no key,
OpenStreetMap and no choice; a key, no Google script until Google is chosen,
then the script asked with the key, region and callback, Google's controls
off, its map in step with Leaflet's through a pan and to zoom 21 and no
further, Leaflet clear over it and its bottom controls lifted, back to
OpenStreetMap at 19 and to Google again with the same map and no second
load, the choice kept across a reload; Google refusing the key, OpenStreetMap
and why; the server's default for a browser that has not chosen.
`/__dev/map-tiles` sets what the mock answers (`google`: ok, off, auth_fail).

## 31. The map line toolkit (2026-11-27)

Section 28 let a line be edited point by point and a stretch be redrawn. The
editor now has a toolkit for drawing and tidying a whole line, in the same
"Edit the line on the map" mode, grouped in the panel:

```
Draw            Draw on from the end      each click adds a stretch from the line's end
                Draw back from the start  ... before its start
                Start again from the first stop
                                          the first click replaces the line
                ( ) Follow the roads  ( ) Straight lines
                                          each stretch by road (polyline:road) or straight
                Redraw a stretch          (section 28)
Tidy            Snap to the roads         POST /feeds/{g}/polyline:snap
                Trim to the first and last stop
                Reverse
                Simplify within [5] m     Douglas-Peucker, in the browser
From elsewhere  Copy another route's line (reversed: the opposite direction's)
                Import a file             GeoJSON, GPX, KML, an encoded polyline, lat,lon lines
                Export                    GeoJSON, GPX, KML
Stops the line passes by (the list under the line)
                Route through it          the stretch 150 m either side of where the line
                                          passes the stop, by road through the stop
```

- **One undo a change,** like every edit of section 28: a stretch drawn, a
  snap, a trim, an import. The panel says what each did ("Cut 1.2 km that ran
  past the first and last stops", "Snapped 94% of the line to the roads",
  "1,240 points down to 212") and the line's length and points. The line goes
  into the draft as `polyline_source: "manual"`.
- **Drawing.** While drawing, a dashed guide runs from where the next stretch
  starts to the pointer, the point handles are hidden and a double-click does
  not zoom. Clicks made while a stretch is being routed wait their turn. When
  the router cannot find a stretch, the clicks after it are dropped and the
  panel says so ("click nearer a road, or draw this stretch with straight
  lines"); drawing goes on from where the line ends. An undo moves the
  start of the next stretch back with the line. Redraw a stretch, Done
  editing, or Cancel on the map stop drawing.
- **Snap to the roads** sends the line to `polyline:snap`, which map-matches it
  with OSRM (`osrm::match_path`, points every 25 m, 35 m to a road) as a line
  from GPS is (section 17). What OSRM cannot match, or matches onto another
  road more than 40 m from the drawn one, stays as drawn and is counted. It is
  for a line traced roughly along the roads; a straight cut across blocks is
  for Redraw a stretch by road. Nothing changes when OSRM matches nothing.
- **Route through it** fixes a stop the line passes by (section 27) in one
  click: from 150 m before to 150 m after where the line passes nearest, the
  line is replaced by a road route through the stop.
- **Trim** cuts the line where it passes its first and last boarded stops:
  the run out of the depot and back that a GPS line can carry.
- **Simplify** keeps every point the line needs to stay within the metres
  given (1 to 50) of where it was; the ends stay. It makes a GPS line of
  thousands of points one that can be edited by hand.
- **Copy another route's line** reads that route's live line; "Reversed"
  (ticked by default) is for the opposite direction of the same road.
- **Files.** Import reads, in the browser, GeoJSON (a LineString, a
  MultiLineString's parts in order, bare or in a Feature or FeatureCollection:
  the longest line), GPX (a track's points, else a route's), KML (the longest
  LineString), an encoded polyline, or "lat,lon" lines: at most 50,000 points
  and 20 MB, every point a latitude and longitude, or it says what is wrong
  and the line stays. Export writes the line as GeoJSON (with the route id),
  GPX or KML, for editing in another tool and importing back.

Code: the toolkit section of `editRouteDetails` in `editor-ui/js/editors.js`;
drawing in `map.editLine` (`startDraw`, `setDrawFrom`, `endDraw`);
`placeAt`, `distanceAlong`, `viaStopStretch`, `trimToStops`, `simplify`,
`parseLineFile`, `toGeoJSON`, `toGPX`, `toKML` in `editor-ui/js/line.js`;
`handlers::polyline_snap`.

Tests: `editor-ui/dev/line_toolkit_test.mjs` (`node --test`: a place along
the line and back, the stretch through a stop and the flag gone after it, the
trim past the depot runs, simplify of a straight run, a bend and a wobble,
GeoJSON, GPX and KML in and out, an encoded polyline and lat,lon lines, and
what is not a line); `tests/editor_gps_line_flow.rs` (`polyline:snap` onto
the fake OSRM's road 2 m north, the line as drawn when OSRM's matching is
down, what is not a line refused); `node dev/ui_smoke.mjs --line-toolkit`
against `dev/mock_server.py` (drawing on from the end by road and straight,
undo and redo; back from the start; trim; reverse; a GeoJSON, a GPX and a KML
file and one that is no line; simplify; snap, and the router failing; route
through a stop; copy route 45B's line reversed; export read back; into the
draft as manual). The mock snaps 2 m north, and `/__dev/map-line` with
`{"snap": "none"}` makes it match nothing.

## 32. Map lines in and out of GTFS zips, and routes updated by an import (2026-11-27)

A route's map line (`gtfs_route.encoded_polyline`, what GIMS serves and the
editor draws) and a zip's `shapes.txt` (kept as records, section 18.5) were
never connected: a line drawn in the editor was not in the zip a feed gives,
so it was lost on the way to nandi and to any other tool, and a zip's shapes
never gave a route its line. A draft import compared `routes.txt` and never
wrote it, so a zip with new route names or colours could not update them.

**A route's main shape** is the shape most of its trips run (the first of them
on a tie); for a route with no trips, a shape named with its id that no trip
runs. Code: `src/editor/route_lines.rs`.

**In: a seed** (an empty feed, a new feed, a reload) gives each route its main
shape as its line, with `polyline_source = 'imported'`. Its report counts
them (`map_lines`). The shapes stay records, as before.

**Out: the zip a feed gives** - the Feed page's download (full and published),
the feed report, `gtfs_feed export` (what nandi publishes, 18.11) and
`gtfs_feed validate` - carries each route's line as its main shape, after the
published zip has left its inactive routes out:

```
the route's line                      the zip
------------------------------------  ---------------------------------------------
same as its main shape                unchanged
drawn in the editor (osrm, gps,       the main shape, when only this route's trips
manual, or no source)                   run it, takes the line's points (its
                                        shape_dist_traveled goes);
                                      a main shape the trips name that the feed
                                        does not keep (chennai_bus) is made from it;
                                      a main shape other routes run too stays
                                        theirs, and this route's trips that ran it
                                        run a new shape;
                                      no shape run at all: a new shape, which its
                                        trips run (a route with no trips: a shape
                                        with its id, as a seed reads it back)
imported, its main shape kept         unchanged: the shapes are what it came from,
                                        or have been edited since, as records
imported, its main shape not kept     written as a drawn line is
```

A new shape takes the route's id, or `{route_id}_line2`, ... when that is
taken. A route's other shapes (a short working's) stay as they are. The
download says how many routes' lines it wrote (`X-Map-Lines-As-Shapes`), and
`gtfs_feed export` prints it. Exporting again gives the same bytes, and a seed
of that zip gives the same lines back. The draft import's comparison, the
seed's own check and a migration's bundle read the tables as they are, without
this.

**Routes updated by a draft import, when asked.** `routes=true` (the Feed
page's "Also update the routes", `gtfs_feed draft-import --routes`) or
`files=routes.txt` adds `routes.txt` to what the import writes; it is not in
the default files, so an import of calendars or fares never undoes the
routes' editing. Then each route the feed has that the zip changes gets one
`route` update in the first change set (after the records, so it may name an
agency they make):

- the `routes.txt` fields that differ (`route_short_name`, `route_long_name`,
  `route_color`, `route_text_color`, `route_type`, `agency_id`, `route_desc`,
  `route_url`, `route_sort_order`, `continuous_*`, `network_id`); a field the
  zip leaves out is cleared, but never `route_type`;
- `active`, when the zip marks inactive routes (a full download's
  `route_active`);
- its map line, when the zip has a main shape for it that is not the feed's
  line: `polyline_source` `imported` when the import brings `shapes.txt` and
  the timetable too (the line comes with its shape and the trips that run
  it), else `manual` (a line given by hand, which the export then writes and
  the weekly GPS sync leaves alone).

A route the feed does not have is not made, and one the zip leaves out is not
deleted. The report's `routes` gives `updated`, `lines`, `not_in_feed` and
samples, and the Feed page shows them. Nothing changes until the set is
reviewed and committed.

Tests: `editor::route_lines::tests` (the main shape; a seed's lines, by trips
and by name; an imported line and its shape left alone, also when the shape
was edited since; one whose shape the feed lacks written; a drawn line
redrawing the shape only its route runs, a shape other routes run kept, a
named shape the feed lacks made, a route with no shape given one, and read
back in); `tests/gtfs_route_lines_flow.rs` against a local Postgres (a seed's
lines and its zip back unchanged; lines drawn by hand and from GPS in the
download, a shared shape kept, the header, the same bytes twice, that zip
seeded as another feed giving the same lines; a draft import touching no route
unless asked, `routes=true` with the default files and `routes.txt` alone, the
exact route updates drafted, a route the feed lacks not made, committed
through review, and the downloaded zip then carrying the new line). The Feed
page's checkbox and report are not covered by the mock's smoke test, which
does not have the Feed page (18.10).

## 33. A stop and a route new in one draft (2026-11-27)

The server has always let one draft create a stop, create a route and give the
route that stop: a draft is replayed change by change, so a stop an earlier
change creates exists for a later one (`tests/editor_create_flow.rs`). The
dashboard did not let it happen:

- **A route new in the draft had no "Edit stop list".** The route page left the
  button out for a created route, so its stops could be set once, right after
  New route, and never again in that draft. It now opens the stop list editor
  on the route as the draft has it. On a feed built from stages the button is
  still left out until the route has stages: its stops come from them.
- **New route always went on to choosing stages**, even on a feed that does not
  use them, where a route is its stop list. On such a feed it goes on to the
  stop list ("Add route, then add its stops"), as it did before stages.
- **The stop list editor started from the live list** unless the draft had a
  stop list change for the route. On a feed built from stages an edit is a
  stage change, so a stop added earlier in the draft - one new in it, too - was
  missing when the list was opened again. It now starts from the draft's
  preview whenever a draft is open.
- **Saving through stages read the live stages** (`GET
  /feeds/{g}/routes/{id}/stages`), and skipped a route new in the draft, which
  then sent a plain stop list change the server refuses for a route with stages
  (`route_has_stages`). It now reads them with the draft applied (`GET
  /change-sets/{id}/preview/routes/{id}/stages`) for every route, so a stage the
  draft made or changed is the one edited.
- **The map line editor drew a suggested line with the live stops.** "Route
  through stops" (and from GPS) has always been asked about the route as the
  draft has it (`?change_set=`), so the line went through the draft's stops;
  but the stops drawn with it were the route's live ones, so a stop the draft
  added showed only as a draft stop and one it removed was still drawn. And the
  draft's stop list was read in the background, so the stops check, and a line
  drawn through the stops by hand, could use the live list meanwhile. The
  editor now reads the draft's list before it opens, and draws every suggested
  line with it.

Tests: `tests/editor_stages_flow.rs` (three stops, a route and a stage of them
all new in one draft, the stage then edited to take another new stop, the
draft's preview of the route and its stages, committed, and the route's stops
live); `node dev/ui_smoke.mjs --draft-new-things` against `dev/mock_server.py`
with stages off (`/__dev/use-stages`): a new stop and a new route in one draft,
the new stop in the new route, its stop list opened again from its page and
changed, the new stop added to a route the feed has and in its list when it is
opened again, and a line through the stops drawn with the draft's stops, the
new one among them (with the live stops instead, the check fails: none of the
13 stops drawn is it). The full smoke run turns stages off for its New route steps the
same way. The mock does not serve route stages, so saving through stages is not
covered there.

## 34. The routes page: every route, a clone, and routes as files (2026-11-27)

Asked for: "an option to clone a route to create a new route, and an option to
export and import routes; also a page to list all the routes". The three share a
page and a module (`src/editor/route_copy.rs`, `editor-ui/js/routes.js`).

### 34.1 The routes page

`#/routes` (Menu > Routes) lists every route of the feed in one table: its
number (a link to `#/route/{id}`) and id, its name, Active or Inactive, its
agency, its served stops, its stop orders, its trips, its fare tag and where its
map line came from (by road, from GPS, by hand, imported, or none). A text box
finds a route by number, name, id, agency or fare tag; a select keeps the active
or the inactive ones; a column heading sorts by it (again: the other way), route
numbers in number order (`21G` before `102`); the table shows 100 rows a page.
All of that happens in the browser on the whole list, which the page reads from
`GET /feeds/{g}/routes` 500 at a time until `next_cursor` is null (chennai_bus:
eight requests).

With a draft open the page asks with `change_set`, so it lists the routes as
the draft makes them - a route the draft adds is there, marked "new in draft",
one it deletes is not, an edited one shows the draft's values and is marked
"changed in draft" - and says so above the table. A viewer has no draft and
sees the feed as it is.

Ticking routes (one by one, a page at a time, or "Select all N that match")
brings up a bar: **Export N routes**, **Show them on the map** (section 29, up
to 20) and **Clear the selection**. **Export all** exports every route.
**Import routes** (editors) opens the import page on the Routes file. **Clone**
on a row (editors) clones that route, as does **Clone as a new route** on a
route's own page.

`GET /feeds/{g}/routes` items gain `pattern_count` (the route's stop orders,
section 16) and `trip_count`. With `change_set` the draft is applied, the page
read and the transaction rolled back, exactly as a route preview is; the caller
needs viewer on the set's feed, and a set of another feed is 400
`feed_mismatch`. Each page replays the draft, so the page's eight requests
replay it eight times.

### 34.2 Cloning a route

`POST /feeds/{g}/routes/{route_id}:clone?change_set=<draft>`, body `{route_id,
short_name?, long_name?}`: a new route `route_id` made from route
`{route_id}` of the path **as the draft has it** - read with the draft applied,
so a route the draft edits is cloned with its edits, and a route only the draft
has can be cloned too. Editor role on the feed and the draft. `short_name` left
out or blank is the route's own; `long_name` left out is the route's own, and
`null` or blank is none. Everything is added to the draft in one transaction,
each change through the same path as `POST /change-sets/{id}/changes` (shape
checks, defaults, `before`, `change_added`), then one `route_cloned` audit row
`{from, to, change_ids, copied, left_out}`. Answers 201:

```json
{"route_id": "570X", "from_route_id": "570", "change_ids": [101, 102, 103, 104, 105],
 "copied": {"patterns": 1, "stop_lists": 1, "stages": 0, "profiles": 1, "trips": 42, "map_line": true},
 "left_out": {"patterns": [], "profiles": 0, "trips": 0},
 "change_set": {"change_set_id": "...", "changes": [...], "validation": [...], ...}}
```

`change_set` is the draft's first page, as an added change answers. The changes,
in an order that applies:

1. `route/create`: `route_type`, `agency_id`, `color`, `text_color` and every
   other `routes.txt` field the route has (`route_desc`, `route_url`,
   `route_sort_order`, `continuous_pickup`, `continuous_drop_off`,
   `network_id`), with the new id and names.
2. `route/update`, only with what applies: the map line (`encoded_polyline`,
   and `polyline_source` - its own, `imported` when it has none), the fare tag
   (`route_tag`), `active: false` for an inactive route, and `schedule_source:
   "editor"` when it has trips - they are made here, and no schedule sync knows
   the new route. None of these, no change.
3. Its stops. On a feed built from stages, one `route_stages/replace` with the
   route's stages (`stage_id`, `direction`, `stage_no`). On any other feed, one
   `route_stops/replace` per stop order with rows, pattern 1 first, each the
   whole list as stored - shaping points (ROUTE CORRECTION rows), the route's
   own spelling of a stop and its provider id included.
4. `pattern/update` for each stop order that has a name or a direction.
5. `timing_profile/replace` for each timing, under its own `pattern_key` and
   `profile_key`, so the trips find it; its label, and its `source` unless that
   is `interpolated` (only a carry-over writes that; the copy is `manual`).
6. One `route_trips/replace` with every trip: the same stop order, timing,
   service, direction, start time, headsign, short name, shape, accessibility
   and frequency windows. Each gets a new id (`{route}-ed-{8 hex}`) when the
   change is added; its `block_id` and `source_ref` are left out, so the copy
   shares no vehicle block with the route it came from and claims no origin.

Every list is based on nothing - `base_rows_hash`, `base_stages_hash`,
`base_hash` and `base_trips_hash` are all section 5's hash of `[]` - because the
route is new: a later commit elsewhere cannot conflict with it.

Not copied: its temporary routes (section 20) and which one it runs; the records
that name it (fare rules, transfers, attributions, route networks); on a feed
built from stages, a stop order other than 1 (the feed serves pattern 1 alone,
from the stages), with its timings and trips - counted in `left_out`, the
patterns by key; and on a feed of stop lists, the route's list of stages (a
feed preparing to switch, section 23, keeps building those itself).

| status | code | when |
|---|---|---|
| 400 | `change_set_required` | no `change_set` |
| 400 | `invalid_change` (`details.code`) | the new id is not 1-64 of `A-Z a-z 0-9 _ - .`, or the new route has no number |
| 400 | `feed_mismatch` | the draft is of another feed |
| 403 | `role_required` | a viewer |
| 404 | `route_not_found` | no such route, as the draft has the feed |
| 409 | `route_deleted` | the route is deleted |
| 409 | `route_exists` (`details.route_id`) | the new id is a route of the feed (deleted ones included), or a route an open draft of the feed creates; the message names the draft |
| 409 | `change_set_not_draft` | the set is not a draft |

The dashboard asks for the new id (checked in the browser against the id rule),
the number and the name, both filled with the route's own; the new route's page
opens, new in the draft, and a toast says what came with it.

### 34.3 Exporting routes

`GET /feeds/{g}/routes:export?route_ids=&action=&change_set=`, viewer+:
`route_ids` a comma list (none: every live route, by number), `action` `add`
(the default) or `update`, `change_set` a draft to read the routes as. `POST` to
the same path takes `{route_ids?: [...], action?}` in the body, for more ids
than an address holds; the dashboard always posts. Answers `application/zip`,
`Content-Disposition: attachment; filename="{g}-routes.zip"` (one route:
`{g}-route-{id}.zip`) and `X-Routes-Exported: <n>`.

The zip holds a CSV file per kind of upload the import page takes (section 5),
each with exactly that kind's columns (`bulk::Kind::columns`), a UTF-8 byte
order mark first (Tamil names), and every row's `action` the one asked for. A
kind with nothing in it is left out:

| file | upload kind | one row per |
|---|---|---|
| `routes.csv` | Routes | route, with the new columns of 34.4 |
| `route_stops.csv` | Route stop lists | stop of a stop order, `pattern_key` filled for orders after 1 (a feed of stop lists) |
| `route_stages.csv` | Route stages | stage a route runs through, by `position` (a feed built from stages) |
| `timing_profiles.csv` | Timings | stop of a timing, offsets in seconds |
| `services.csv` | Services (calendar) | service the trips run on, or one per date it adds or takes away |
| `route_trips.csv` | Trips | trip, `frequencies` and `source_ref` as JSON |
| `README.txt` | - | what the files are, how many rows each has, and the order to import them in |

A file of more than 5,000 rows (the upload's limit) is split into parts,
`route_trips-1.csv`, `route_trips-2.csv`, ..., each route, timing or service
whole in one part, since a group is uploaded whole. A ROUTE CORRECTION row is
not a stop and a stop list upload takes stops only, so the stop lists leave
shaping points out - the map line in `routes.csv` carries the shape - and the
README says how many.

| status | code | when |
|---|---|---|
| 400 | `invalid_query` | `action` is neither `add` nor `update` |
| 400 | `feed_mismatch` | the draft is of another feed |
| 404 | `route_not_found` (`details.route_ids`) | a route asked for is not live (as the draft has the feed); or the feed has none |

### 34.4 Importing routes

Import is the import page (section 5), one file at a time, in the README's
order: routes, then stop lists or stages, then timings, services (only into a
feed without them) and trips, each checked against the draft before it is
added. Rows saying `update` replace the routes where they are; rows saying `add`
make them in another feed, or in the same one once `route_id` is changed in
every file and the `trip_id` column emptied. What the round trip needed:

- **Bulk `routes` reads what a route carries besides `routes.txt`**:
  `text_color`, `route_tag`, `active` (`1`/`0`/`true`/`false`),
  `polyline_source` and `encoded_polyline`, the last four the export's. On
  `update` they go into the row's `route/update`. On `add`, `text_color` goes
  into the `route/create` and the rest - a fare tag, a map line, `active` 0 (1 is
  a new route's default and says nothing) - into a `route/update` right after
  it; the row's `change` is the create, and `summary.changes` counts both. A
  line without a source is `imported`. A blank cell is not given, as
  everywhere, so a fare tag is cleared on the route's page, not by a file.
- **Routes is offered on a feed built from stages too.** The import page used
  to offer it on feeds of stop lists only; a routes file names no stops, and
  without it an export of chennai_bus could not be read back.
- **A stop of a feed with no fare stages.** Such a feed numbers every stop 0
  and names no stage; the page refused the empty `stage_name` in the browser
  before the server saw it. It now sends it as `""` when `stage_no` is 0 (and
  for a jump stop, as before), and the server's fare rules decide.

What does not round-trip: shaping points (above), a route's own spelling of a
stop and its provider id (an `update` keeps the spelling of a stop the route
already calls at), stop order names, a timing's source (an upload's are
`import`), the stages themselves (the feed imported into needs stages with
these ids) and temporary routes.

### 34.5 Tests

`tests/editor_routes_tools_flow.rs` (in `scripts/editor_flow_test.sh`): the
list's counts and `change_set`; a clone - every change, the new route's rows
(its shaping point too), stop orders, timings and trips against the route's,
new trip ids and no block, the line, tag, status and `routes.txt` fields, a
route the draft renames and one only the draft has, the ids in use (live, in
this draft, in another draft), a viewer, 404, 400s, the commit and its audit
rows; a clone on a feed built from stages; an export - files, columns, actions,
the left-out shaping point - read back with `update` into the same feed and
with `add` under new ids (routes made whole, an inactive one inactive), with a
draft, of every route, and its errors. `dev/ui_smoke.mjs --routes-page` runs
the page against the mock: 5,567 routes paged, find, sort, tick, export, clone
from a row and from the route's page, an id in use, and the draft's view.

## 35. Whether passengers get a route (2026-12-07)

Reported: route 221K (6737) said "This route is not in the published GTFS feed
yet, so passengers do not see it" and "Trips: 0 live on 1 stop order", while the
published chennai_bus feed (nandi 8f380a1, 2026-12-04) gave it 4 trips, and the
data image prod GIMS runs (97f538) carries them. Both lines read the editor's
own tables, and neither says what passengers get:

- The notice tested `provenance.in_shipped_feed`, which nandi's
  `seed_gtfs_editor.py` wrote once, when chennai_bus was seeded, and nothing
  ever updates. Every route made in the editor since (221K and 21K among them)
  carried the notice whatever the feed did.
- The trip count is the route's rows in `gtfs_trip`. While a feed's
  `trips_source` is `preprocessed` (chennai_bus's is) GIMS serves the nightly
  build's trips (section 16.6), and those tables hold the 2026-10-06 import and
  the edits made since: a route added after it has none there however many the
  build gives it.

### What the API says

`GET /feeds/{g}/routes/{route_id}` and every item of `GET /feeds/{g}/routes`
carry `served`, read from the data GIMS has loaded through the lookup the public
`/route/{g}/{r}` uses (`src/editor/served.rs`):

| `served` | meaning |
|---|---|
| `{"in_feed": true, "trip_count": n, "active": true}` | GIMS serves the route with `n` trips (a route the schedule does not run yet counts its one stub trip, which keeps it listed) |
| `{"in_feed": true, "trip_count": n, "active": false}` | inactive: answered by its id, in no list (section 18.17) |
| `{"in_feed": false, "trip_count": 0, "active": false}` | GIMS does not serve it: the published feed gives it no trips, so `GtfsDbSource::load_feed` drops it |
| `null` | this API has no GIMS data to ask (an editor run on its own, the integration tests) |

It is what the pod answering holds, so after a commit it follows GIMS's next
poll, and after a release the pod's data image. With `change_set` the list's
items still say what is served now: a route only the draft has is not served.

### What the dashboard shows

- The route's page shows the notice only when `served.in_feed` is false for an
  active route; an inactive one has its own notice, and `null` shows none.
- Its **Trips** line says what passengers get - "4 served to passengers", or
  "None served to passengers" - and, when the editor's trip tables hold another
  number, that number beneath ("The editor's trip tables hold 0, on 1 stop
  order."). With `served` null it reads as before.
- The routes page's **Trips** column is the served count, the tables' in its
  tooltip (the tables' alone when `served` is null).
- **Trips and timing**, on a feed whose `trips_source` is `preprocessed`, calls
  its trips the editor's tables, not live, and says passengers get the nightly
  build's - with the build's count for the route - until the feed's trips are
  served from the tables.

The mock (`dev/mock_server.py`) has no GIMS; it stands in for GIMS's data with
the sample's `in_shipped_feed`: such a committed route is served with 10 trips,
and any other is not.

### Tests

`src/editor/served.rs` (unit): a served, an unserved and an inactive route, and
`null` without GIMS data. `tests/editor_routes_tools_flow.rs`: the list's items
and the route's page carry `served: null` in an app without GIMS data.
`dev/ui_smoke.mjs --served`: a served route's page (its count, the tables' count
beneath, no notice), an unserved one's (the notice, none served), and both in
the routes page's Trips column.

## 36. prm_ stops merge, and a stop is duplicated (2026-12-09)

Asked for: "allow gtfs editor to merge prm_ bus stops also and add option to
duplicate/clone a existing stop".

### 36.1 A prm_ stop merges like any other

`stop` / `merge` refused a change with a `prm_` id on either side
(`merge_prm_stop`, an error), as a shape check, so a single change, a bulk
`stop_merges` row and a coordinate review's merge (section 8.2) were all
refused before the draft saw them. The rule came from nandi's cleanup pipeline,
where `prm_` stops - the hand-curated stops of the premium services, P91 and
P570S, 62 ids on 4 routes - are frozen: no automated stage may move, rename or
merge them. It never needed to bind a person. Ops edit the editor database by
hand and a second person approves every draft, and nothing downstream reads a
`prm_` id as a promise: nandi's freeze (`s11_publish_master.py`) checks the
pipeline's own input file, never the editor; GIMS follows a merged-away `prm_`
id to its survivor like any other (section 1); and the stations, stop details
and namesake tools in nandi skip `prm_` ids when they propose, which does not
stop a person.

The case that asked for it is in the data: `prm_60eae26809` and `60eae26809`,
both Kilambakkam Bus Terminus, 0.55 m apart - P91 calls at one, every other
route at the other.

So the shape check no longer looks at `prm_`, and `merge_prm_stop` is now a
**warning** of the merge itself (`service::stop_merge`, beside
`merge_names_differ`): "`prm_60eae26809` is a premium (prm_) stop, curated by
hand; check the merge is meant". As everywhere a warning does not block submit
or commit; it is there so the person approving sees a premium stop is in the
draft. Merged either way: a `prm_` id merged away answers as its survivor, and
a stop merged into a `prm_` id puts its routes on that id.

A bulk `stop_merges` row with a `prm_` id is now an ordinary row (`ok`); the
warning shows on the draft once the row's change is in it, as
`merge_names_differ` does. A coordinate review's dry question
(`GET /position-reviews/{id}?stop_id=`) lists it among the `merge_problems`, as a
warning.

### 36.2 Duplicating a stop

A stop's page has **Duplicate stop…** (editors, a stop - never a station - that
the draft does not delete or merge away), and a stop new in the draft has
**Duplicate…** on its panel. Both open `#/new/stop?from=<stop id>`: the New stop
form, started as a copy of that stop **as the draft has it** - the draft's
rename, move or label edit applied, and for a stop only the draft creates, that
create's fields.

It is the usual case of a stop that exists on one side of the road and is
missing on the other: same name, the other kerb. So the copy starts with the
stop's name, platform label, description and position, and carries, unseen,
its regional and Hindi names and the rest of its `stops.txt` row
(`tts_stop_name`, `zone_id`, `stop_url`, `stop_timezone`,
`wheelchair_boarding`, `level_id`, `stop_access`); the form lists which of
those it has. Not copied, and the form says so:

| not copied | why |
|---|---|
| its id | the copy is a new stop: a typed id or a minted `ed_` one |
| its stop code | a stop answers to its code (section 1); the copy's defaults to its own id |
| its routes | add the copy to a route's stop list |
| its station | `parent_station` is set by a station change only (`use_station_change`); the panel after saving links the station, whose editor can pick the copy on the map |
| its geofence | a geofence is drawn around one point (section 24) |
| `cluster_id`, `unserviceable`, `is_depot` | the pipeline's cluster of the stop; and a new stop is in use and not a depot until someone says so |

The form starts the pin on top of the stop and says so ("The copy is on top
of ..."), ringing the stop on the map, so the person drags it to the other kerb;
once moved, it says how far the copy is from the stop. Saved still on top of it,
it asks first: two stops at one point are what a merge removes. The platform
label carries a note - a label like "Towards ..." says which way buses go, and
the other kerb's buses go the other way.

The change is a plain `stop` / `create` with one more key, `cloned_from` (the
stop's id), so it is validated, previewed, approved and committed like any new
stop. `cloned_from` is a stop id (`invalid_id` otherwise) and never the stop's
own (`invalid_payload`); the server does not require it to name a live stop - a
stop deleted since is still where the copy came from. Commit writes it into
the new stop's provenance, `{"cloned_from": "<id>"}`; the draft's change shows
it, and the panels of the new stop say "Copied from" with a link. There is no
separate clone endpoint, unlike a route (section 34.2): a route's clone is many
changes in one transaction, a stop's is one change the form already makes.

### 36.3 Tests

`src/editor/validation.rs` (unit): a `prm_` merge's shape is fine either way;
`cloned_from` accepted, null, its own id, not a string, not an id.
`tests/editor_create_flow.rs`: a duplicate added with `cloned_from` and its
carried fields, the two refusals, and after the commit the new stop's own stop
code, its regional name and wheelchair boarding, and `provenance.cloned_from`
(none on a stop made from nothing). `tests/editor_review_merge_flow.rs`: a
reviewed stop merged into a `prm_` stop answers one warning, `merge_prm_stop`.
`tests/editor_fast_writes_flow.rs`: a bulk merge row with a `prm_` id is `ok`
and its create and merge are among the upload's changes.
`dev/ui_smoke.mjs --stop-clone` against `dev/mock_server.py`: Duplicate stop on
a stop's page, the form started as the stop (name, position, no id, the note of
what is and is not copied), the question when saved on top of the stop, the
distance once moved, the change in the draft (new id, `cloned_from`, no stop
code), Duplicate on a stop new in the draft, a stop that is not there; and
`prm_60eae26809` merged into `60eae26809` with `merge_prm_stop` a warning and the
draft still submittable.

## 37. Drafts from a plan file (2026-12-29)

A job outside GIMS can work out route changes and leave them to a person as
drafts. It writes a plan, and the server's own binary puts it into drafts:

```sh
GTFS_DRAFT_AUTHOR_EMAIL=gps-polyline-sync@… \
  ./gtfs-routes-service --draft-from-plan /work/plan.json /work/drafts.json
```

It is a process of its own, like the GPS sync (section 25): it reads the
deployment's dhall config, starts only the editor's state and exits. There is no
new endpoint or token, so nothing on the network can write a draft this way.
`GTFS_DRAFT_AUTHOR_EMAIL` is an ordinary editor account an admin creates once
(a viewer without grants is enough); nobody signs in with it. The MTC route check
uses the map-line sync's account (section 25). That sync takes a route it proposes
again out of the account's earlier drafts, but only the change that holds a map
line, so the check's changes stay. A route in a submitted check draft gets no new
map line until that draft is reviewed. The drafts are left unsubmitted: a person
checks and submits each, and someone else approves it. Code:
`src/editor/plan_draft.rs`.

The first job is the daily MTC route check. It compares chennai_bus with MTC's own
route list and runs this as the second of its pod's three steps, between the
comparison and the report.

**The plan.**

```json
{"gtfs_id": "chennai_bus", "feed_version": 242, "drafts": [
  {"title": "MTC check 2026-12-29: …", "description": "…", "routes": [
    {"route_id": "6715", "changes": [
      {"entity": "route", "op": "create", "entity_key": "6715", "after": {"route_id": "6715", "short_name": "113CT", "long_name": "…", "route_type": 3}},
      {"entity": "route_stages", "op": "replace", "entity_key": "6715", "after": {"stages": [{"stage_id": "stg_…", "direction": "up"}]}}]}]}]}
```

- Only `route/create` (id, number, name, type), `route/update` (`short_name`,
  `active`) and `route_stages/replace` are taken. One change of any other kind,
  or for another route than the one it is listed under, refuses the whole plan
  before anything is written.
- `base_stages_hash` is filled in from the live list, so a later commit to the
  route's stages is a conflict as usual.
- `feed_version` must be the live version. If the feed moved since the plan was
  worked out, no further draft is made.

**A route goes in whole or not at all.** The draft is replayed, and a route with
an error or a conflict is taken out with all its changes and listed as refused,
so what is left can be submitted as it is. A draft with no route left is
discarded.

**Road lines.** A route the plan creates, makes active or gives new stages also
gets a map line until the weekly sync (section 25) has seen its buses: a road
route through its stops as the draft has them (OSRM, as `polyline:osrm`), added
as a `route/update` of its own with `polyline_source: "osrm"`. Only where it is
needed: the route has no line, or its line does not come within 100 m of a stop
the draft adds. A line drawn by hand (`manual`, `upload`) stays. The plan itself
cannot carry a line. A line is an extra: when OSRM has no road, or does not
answer, the route is drafted without one and listed in `no_line`. After three
routes in a row without an answer, or 5 minutes in all, OSRM is not asked again
in that run.

**The answer**, `drafts.json`: `{"drafts": [{title, change_set_id, url, routes,
refused: [{route_id, why}], lines, no_line: [{route_id, why}]}]}`, with `error`
when the run stopped. It is written on failure too, and the process then exits 1.

Which routes to propose again is the job's business, not this mode's: it makes
the drafts it is given.

Tests: `editor::plan_draft::tests` (what a plan may change, the file's shape) and
`tests/editor_plan_draft_flow.rs` (drafts made, a refused route left out whole,
an empty draft discarded, nothing live changed, the map-line sync leaving these
drafts alone, a moved feed, a missing account; with a fake OSRM, which routes get
a road line, a stop with no road, and OSRM down).

## 38. Master to prod by a job (2026-12-31)

Section 23 moves master's work to prod as a file that a person downloads, reads
in, commits, and reads in again for every step. Two modes of the server's binary
let a scheduled job do the carrying. What a person still does is the part that
decides: approve and commit each draft.

```sh
# on master: the whole feed's file, unless the feed is still at version 538
GTFS_DRAFT_AUTHOR_EMAIL=… ./gtfs-routes-service --export-migration \
  chennai_bus stops,routes,stages /work/master.zip /work/export.json 538
# on prod: the first step with something to do becomes submitted drafts
GTFS_DRAFT_AUTHOR_EMAIL=… ./gtfs-routes-service --import-migration \
  chennai_bus /work/master.zip /work/import.json
```

Each is a process of its own, like `--draft-from-plan` (section 37): it reads the
deployment's dhall config, starts only the editor's state and exits. The job
stores the file somewhere both sides reach. It is still the only thing that
moves: neither side holds a connection or a credential of the other's.

**What the account may do.** `GTFS_DRAFT_AUTHOR_EMAIL` is an ordinary editor
account; a viewer without grants is enough. Over the API the whole feed's file
stays an admin's to write and to read in. These modes let the account do those
two things and submit what it read in, and no endpoint leads to them. It cannot
approve or commit (nobody reviews what they submitted), never takes master's side
of a conflict, and cannot change the feed's settings, so turning stages on stays
an admin's. A feed's first migration does too: it fixes from which version on
prod's own edits are kept, and without one the job gets `since_version_required`.

**One run on prod** ends in one `outcome`:

| | |
|---|---|
| `waiting` | a migration draft is open, whoever read it in: nothing is compared |
| `drafted` | the first step with something to do is drafted and submitted |
| `up_to_date` | compared, and nothing to draft; `left_out` says what does not move |
| `turned_down` | the last drafts were discarded or rejected, and neither side has changed since |
| `unchanged` | the last comparison found nothing, and neither side has changed since |

So one person commits a draft, and the next run drafts the next step from
whatever master's newest file is by then. Every comparison is audited
`migration_checked` with both versions, its outcome and what it left out. That row
is how the next run knows there is nothing new, without comparing again under the
feed's lock.

**A draft turned down** is made again once master or prod has changed, from what
they are then. To keep prod's value for good, edit it on prod: that is prod's own
edit, which a migration keeps and lists. To drop the change, undo it on master.

A file older than one already read in is refused (`older_file`): it would propose
master's old values.

**The answers.** `export.json`: `{gtfs_id, version, written}`; `written` is false,
and there is no file, when the feed is at the version given. `import.json`:
`{gtfs_id, outcome, master_version, prod_version, drafts: [{change_set_id, title,
url, status, changes, created_at, not_submitted}], next_steps: [{title, changes}],
left_out: [{id, what, why, new}], left_out_total}`. `left_out` is prod's own edits
kept and the changes prod refused; `new` ones were not in the comparison before.
A draft that cannot be submitted stays a draft, with `not_submitted` saying why.
Both have `error` when the run stopped; it is written on failure too, and the
process then exits 1.

Code: `src/editor/migration_job.rs`. Test: `tests/editor_migration_job_flow.rs`
(two databases, as section 23's): each outcome, a person committing step after
step, the account refused approval and commit, prod's own edit kept and told as
new once, nothing before an admin's first migration, and the files it must refuse.
