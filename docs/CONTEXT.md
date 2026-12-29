# plex-db-ex

A queryable metadata and affinity store layered over one media library — Plex, or another
library read through a Source adapter — written by one process and read by several. The
library stays authoritative for its contents and playback.

## Language

### Domain

**Store**:
The SQLite database file this repo defines, owns, and writes.
_Avoid_: the graph, the cache, the DB

**Layer 1**:
User-agnostic scraped facts about titles — enrichment tags, affinity edges, weighted
collection membership, embeddings. Cached hard, expensive to acquire.

**Layer 2**:
A single user's weighted attribute vector, rolled up from Layer 1 through that user's
watch history. Recomputed per pass, never stored. Carries no ranking policy — no recency
half-life, no tunable damping constant (ADR-0011).
_Avoid_: profile, model, recommendations

**Season unit**:
The amount of watching that counts as 1 in a taste vector — one full season of a show, or
one film. `r = plays / median season length`; below `r = 0.5` a title contributes nothing.
Chosen because every other unit measures something that is not taste: per-episode measures
time occupied, per-title equates a nine-minute special with a seven-season run (ADR-0011).
_Avoid_: play count, watch count, completion

**item_id**:
A title's identity everywhere in the Store — an opaque string derived from the external GUIDs
Plex reports, first-hit-wins `imdb:` → `tmdb:` → `tvdb:` → `plex:`, else `fs:<hash>`.
_Avoid_: tmdb_id, rating key, GUID

**External id**:
One `(source, number)` pair Plex reports for a title — an IMDb, TMDB, TVDB or Plex id.
Only IMDb numbers movies and shows in a single shared list; **TMDB and TVDB number each
media type separately**, so `tmdb 1678` is a movie *and* an unrelated show, and an external
id identifies a title only together with its media type.
_Avoid_: GUID (Plex's word for the whole set), external key

**Enrichment**:
A namespaced key-value fact about one title, opaque to the Store.

**Namespace**:
A kind of enrichment fact (`keywords`, …), shared by every source that supplies it.
A writer owns one source within a namespace and may wipe and rewrite only that
source's rows.

**Keyword pair**:
Two stored keywords a judge has scored — Jev, Typesafe's model, or the deterministic film-suffix
rule — or a person has ruled on, with the score and the decision each has. Whether a pair counts as merged is a reader's threshold, never a stored
flag.
_Avoid_: synonym row, merge

**Keyword role**:
What a stored keyword names — a tone, era, region, theme or character trait — as a source stated it or a judge scored it, plus a person's decision once they have ruled. Whether a keyword has a role is a reader's threshold, never a stored flag.
_Avoid_: keyword category, tag type

**Display name**:
A person's own text for a stored keyword, shown wherever a reader names that keyword to a person, in place of its readable spelling. Never compared, embedded, judged or counted. A merge group whose kept keyword has none shows its newest member's.
_Avoid_: label, alias, rename

**Edge**:
A directed item-to-item relationship carrying a source rank. A snapshot of what a
source said at one moment, not a fact.
_Avoid_: link, relation, similarity

**Crowd list**:
A list of titles someone outside the household published on a list site, as the store last
fetched it — every entry, owned or not.
_Avoid_: collection (Plex's word for its own), playlist

**List entry**:
One title a Crowd list names, at its position, whether or not the library owns it.
_Avoid_: list item, row

**List membership**:
A List entry the store resolved to a title in the library.
_Avoid_: weighted membership

**Play**:
One recorded watch event — a title, a Plex account, a client, a timestamp, and however much
completion data the configured history source could supply.

**History source**:
An adapter supplying Plays. The Library source is required and always present; Tautulli is
optional and adds IP, completion percentage, and paused time to a Plex library's plays.

**Fingerprint**:
The tuple used to split a shared Plex account into latent users — client machine ID,
then IP, then platform/product, with device display name excluded as a clustering key.
IP does double duty: it fills in only when a play has no client machine ID (the fallback
chain above), and — issue #27 — it also *joins* two different client machine IDs into one
cluster when both recur at the same IP within one account and that IP is not seen under any
other Plex account; see `crates/plexdb/src/latent_users.rs` for the exact recurrence and cross-account
thresholds.

**Shared account**:
A Plex account genuinely used by more than one person, so its plays are worth splitting
by Fingerprint. Configuration the server owner states (`PLEXDB_SHARED_ACCOUNT_IDS`), never
inferred from device or IP counts — a personal account can show more devices than a shared
one. Every account not listed is one named person; `plexdb latent-users` reports it as a
single user with no device or cluster numbers at all.

**Unattributed**:
The one bucket per shared account that `plexdb latent-users` folds every cluster under
`LATENT_USER_FLOOR` (20) plays into, instead of listing each as its own latent user or
dropping its plays — issue #28. Not a latent user: no keyword profile, no pairwise overlap.
The report names both the play count and the device count it covers.

**Projection**:
The one-way, booleanized, prefix-namespaced write-back of enrichment into Plex labels,
for the benefit of tools that only speak Plex. Never a round trip.
_Avoid_: sync, export, write-back

**Cut**:
A point in a title's video where one shot ends and the next begins — detected by scene-change
analysis, or a chapter start Plex reports.
_Avoid_: shot, transition

**Shot**:
The stretch of a title's video between two adjacent Cuts. The unit a search returns.
_Avoid_: clip, scene, cut

**Phrase**:
Text a Reader searches the Frame index with, compared by the keyword spelling rule.
_Avoid_: query, prompt

**Extras library**:
A folder on the media share that Plex does not index, declared in `extras.json` with its own fields and layout template, whose files the Writer walks into the Store as items.
_Avoid_: inbox, extras folder, Plex extras (Plex's word for the trailers and featurettes attached to one title)

**Queue**:
The extras whose `organized` is false — found by a walk, shown in the Extras tab, never returned to a Consumer. Not the Frame harvester's `frame_queue`.
_Avoid_: inbox, pending, unsorted

### Architecture

**Writer**:
The single process permitted to write the Store.

**Library source**:
The one library a Store extends, read through the seam the Writer walks — Plex, built in and the
default, or a Source adapter. The Store's only required dependency (ADR-0032).
_Avoid_: backend, provider, Plex (for the general case)

**Source adapter**:
A Rhai script, loaded at runtime from a folder outside every checkout, that reads a non-Plex
library and emits items, plays, signal types and signals through the host functions the Writer
registers, and nothing else.
_Avoid_: plugin, connector, scraper

**Signal type**:
A kind of explicit quality mark a Library source declares each walk: a label, what it is about
(item, performer, studio or tag), whether it is an event, a scalar or a flag, its range and step,
and how to draw it. Changing a type's scale makes a new type.
_Avoid_: rating kind, metric

**Signal**:
One explicit quality mark a person gave — a star rating, a like, a favorite — recorded as a
Signal type, a subject, an account, a value and a time. Kept apart from Plays; the Store never
interprets its value (ADR-0012).
_Avoid_: score, rating (for the general case), preference

**Snapshot**:
A consistent single-file copy of the Store, published by the Writer and opened read-only by
every Reader. Readers never touch the live Store.
_Avoid_: replica, backup, export

**Reader**:
A process in this repo that opens the Snapshot and the Frame index read-only — the explorer and
`plexdb-read`, through the reader crate. A Reader writes no file of the Store's; its Phrase cache
belongs to its caller. A Consumer is never a Reader: it calls the store API (ADR-0031).

**Consumer**:
A project that uses the Store — today `etv-station` and `curator` — through Plex DB-EX's HTTP routes (the store API in `docs/api.md`, and `/api/extras/*`), never by opening a Store file.

**Sweep**:
One scheduled run of the Writer: every Step in order, ending in a published Snapshot. Runs
as `plexdb sweep`; the container's entrypoint invokes it and nothing else.
_Avoid_: job, pipeline, cron run

**Step**:
One command taking part in a Sweep. Declared `REQUIRED` — its failure ends the Sweep — or
`BEST_EFFORT` — its failure is reported and the Sweep continues. A command that declares
neither is not in the Sweep at all.

**Gated Source**:
An external source whose units carry a `fetched_at` and are re-fetched only once stale. The
unit is not always a title: TMDB keywords and edges gate per title, MDBList collections per list.
The cap can count a different unit than the gate: MDBList ratings gate per title and cap per
request, because the daily quota counts requests.
`enrich-tautulli-plays` reads an external thing and is *not* this — it
gates on staleness.
_Avoid_: cache, provider

**Frame index**:
Every title's Cuts and the vectors of its sampled frames — one per Shot, and one every 2 s
inside longer ones — held in `frames.db` and rebuilt from the library's video files, which Plex names.
_Avoid_: embeddings, frame cache

**Line index**:
The spoken lines of each title's English sidecar subtitle, held in `lines.db` beside the Frame
index and rebuilt from the library's files by `harvest-lines`.
_Avoid_: transcript store, subtitle database

**Frame harvester**:
The long-running `plexdb harvest-frames` run that fills the Frame index during configured
hours, a person's queued titles first.
_Avoid_: walker, indexer, scanner

**Audio harvester**:
The `plexdb harvest-audio` run that analyzes the audio of the files in the libraries
`PLEXDB_AUDIO_LIBRARIES` names, once per file hash, into `audio_facts`.
_Avoid_: audio scanner, tempo indexer

**Phrase cache**:
A Reader's own file of Phrase vectors, filled on first use and pruned after 90 days unused.
_Avoid_: query cache

**Dashboard**:
A named grid of Panels in the Query tab's Dashboard view, stored in `explore-panels.json`.

**Panel**:
A saved query with a chart and a recorded value; the Sweep records that value each night.

## Relationships

- A **Consumer** is never a **Reader** or a **Writer**: it calls the store API (ADR-0031).
- **Layer 2** is derived from **Layer 1** plus watch history; it is never persisted.
- The store API's routes and JSON shapes are the interface between the Store and every
  **Consumer**; the tables behind them may change without a Consumer noticing (ADR-0031).

## Decisions so far

- [ADR-0001](./adr/0001-one-writer-many-readers-sqlite-file-is-the-interface.md) — one
  writer, many readers; the SQLite file is the interface.
- [ADR-0002](./adr/0002-item-id-is-first-hit-wins-over-external-guids.md) — `item_id` is
  first-hit-wins over external GUIDs with a path hash as the floor, and `external_ids`
  alongside it.
- [ADR-0003](./adr/0003-rust-reader-crate-behind-a-plugin-capability-grant.md) — a typed
  Rust reader crate, reached by Rhai plugins through a capability grant.
- [ADR-0004](./adr/0004-the-store-owns-watch-history.md) — the Store owns watch history;
  Plex is the required source, Tautulli an optional adapter.
- [ADR-0005](./adr/0005-the-store-walks-plex-itself-and-augments-never-replaces.md) — the
  Store walks Plex itself and augments Plex rather than replacing it; superseded by ADR-0032.
- [ADR-0006](./adr/0006-the-identity-fixture-is-the-published-spec-of-the-rule.md) — the
  identity fixture is the published specification of the derivation rule.
- [ADR-0007](./adr/0007-readers-get-a-snapshot-not-the-live-store.md) — Readers get a
  Snapshot, not the live Store.
- [ADR-0008](./adr/0008-the-walk-never-repoints-an-existing-item-id.md) — the walk never
  repoints an existing `item_id` when a title's GUID set changes; it keeps the identity and
  records the new GUID alongside it.
- [ADR-0031](./adr/0031-readers-reach-the-store-only-through-the-http-api.md) — Consumers
  reach the Store only through the explorer's HTTP API; its routes are the public interface.
- [ADR-0032](./adr/0032-a-store-extends-one-library-read-through-a-library-source.md) — a
  Store extends one library, read through its Library source: Plex built in, any other through
  a Source adapter.
