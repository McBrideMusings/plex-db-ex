---
outline: deep
---

# Schema

The SQLite schema behind the store. One process writes it; the explorer and `plexdb-read` open it
read-only, and every other program reads it through [the store API](./api)
([ADR-0031](./adr/0031-readers-reach-the-store-only-through-the-http-api)). A migration that
changes what the reader crate reads fails its open until the crate follows it; one that only adds
changes nothing it reads (see [Reader shape](#reader-shape)).

## Versioning

The store carries its version in a `schema_version` table. Migrations are an append-only list
in the `plexdb-schema` crate (`crates/plexdb-schema`), one SQL file per version under
`migrations/`: index 0 takes an empty database to version 1, index 1 takes it to version 2,
and so on. A shipped migration is never edited — another is added. The writer applies that
chain, and `plexdb-reader`'s tests build their stores with it, so both compile against one
definition of every table.

Opening a store whose version is **higher** than the running build understands is refused
outright, because a newer writer may have added rows this build cannot see. A store carrying a
`schema_version` table with no row is reported as damaged rather than treated as empty.

### Reader shape

The store also carries a `reader_shape` table (version 15 on): one row naming the last schema
version that changed what a reader reads. It is 30 today (version 29 added the audio facts accessors; version 30 made them resolve an extra's facts too). `plexdb-reader` opens a store only when
`reader_shape` equals its `SUPPORTED_READER_SHAPE`, whatever `schema_version` says, so a deployed
reader keeps reading a snapshot from a newer writer that has only added tables or columns.

A migration that renames or drops something a reader selects, moves rows between namespaces, or
changes what a row means ends with `UPDATE reader_shape SET version = <its version>;` and sets
`READER_SHAPE` in `plexdb-schema` to match, in the same change that updates `plexdb-reader`.
Every reader built before it then refuses the store instead of misreading it. A migration that
only adds leaves both alone. `plexdb-reader`'s tests do not compile while `READER_SHAPE` and
the reader's constant disagree.

**Versions 1 through 16 are live.** Everything under "Not yet built" is the target for later
slices.

### A migration is copied before it runs, and rolled back if it goes wrong

Every pending migration and the version row go in one transaction, so a process killed partway
leaves the store untouched. That covers a crash. It does not cover a migration that is simply
wrong — bad SQL commits perfectly happily, and this list is forward-only, so there is nothing to
run backwards.

`plexdb migrate` therefore copies the store before applying anything, into
`backups/plexdb.pre-v<target>.db` beside it (`PLEXDB_BACKUP_DIR` moves the directory). After the
migration it checks that the store reports the target version, that `PRAGMA quick_check` says
`ok`, and that `items`, `plays` and `enrichment` did not lose rows. Any of those failing restores
the copy and reports which file it came back from.

Those three tables are guarded because no re-run reproduces them: watch history Tautulli
eventually forgets, and a TMDB sweep paid for against a rate limit. Edges, collections and cursors
are re-fetchable and are not guarded, so a migration that rebuilds one of them passes. A future
migration that genuinely must drop guarded rows has to relax the guard on purpose.

A store that is already current is not copied — `migrate` runs at the top of every sweep and again whenever the container starts, and a copy
per sweep would fill the disk with identical files. Copies are never pruned: a second attempt at
the same version writes `plexdb.pre-v9.2.db` rather than overwriting the one taken before the
first attempt.

## Version 1 — identity and enrichment

Every table keys on `item_id` — the opaque, deterministic string described in
[ADR-0002](./adr/0002-item-id-is-first-hit-wins-over-external-guids), derived first-hit-wins from external
GUIDs: `imdb:tt1375666`, else `tmdb:…`, else `tvdb:…`, else `plex:…`, else `fs:<hash>`.

```sql
CREATE TABLE items (
    item_id        TEXT PRIMARY KEY,
    type           TEXT NOT NULL,
    title          TEXT NOT NULL,
    title_sort     TEXT,
    show_title     TEXT,
    show_item_id   TEXT,
    season         INTEGER,
    episode        INTEGER,
    year           INTEGER,
    duration_ms    INTEGER,
    content_rating TEXT,
    studio         TEXT
);

-- Every other id a title is known by. Primary key is (ns, value, kind), so one
-- id resolves to exactly one item *of that media kind* and a collision within
-- a kind is a write-time error rather than a silent duplicate. `kind` matches
-- items.type: 'movie', 'show' or 'episode'.
CREATE TABLE external_ids (
    item_id   TEXT NOT NULL REFERENCES items(item_id) ON DELETE CASCADE,
    ns        TEXT NOT NULL,
    value     TEXT NOT NULL,
    kind      TEXT NOT NULL,
    last_seen TEXT NOT NULL,
    PRIMARY KEY (ns, value, kind)
);

-- Where Plex keeps a title. Watch history identifies a title only by rating
-- key, so this is the join that makes a play resolvable to an item.
CREATE TABLE plex_items (
    rating_key TEXT PRIMARY KEY,
    item_id    TEXT NOT NULL REFERENCES items(item_id) ON DELETE CASCADE,
    section_id TEXT NOT NULL,
    last_seen  TEXT NOT NULL
);

CREATE TABLE enrichment (
    item_id    TEXT NOT NULL REFERENCES items(item_id) ON DELETE CASCADE,
    namespace  TEXT NOT NULL,
    source     TEXT NOT NULL,
    key        TEXT NOT NULL,
    value      TEXT NOT NULL,
    fetched_at TEXT NOT NULL,
    rank       INTEGER,
    PRIMARY KEY (item_id, namespace, source, key, value)
);

-- Every raw keyword spelling a source has ever written, mapped to the
-- normalized value stored above it.
CREATE TABLE keyword_forms (
    surface TEXT PRIMARY KEY,
    keyword TEXT NOT NULL
);

-- Each keyword exactly as a source sent it for a title (v17). The keyword
-- rows in `enrichment` are derived from these.
CREATE TABLE keyword_surfaces (
    item_id    TEXT NOT NULL REFERENCES items(item_id) ON DELETE CASCADE,
    source     TEXT NOT NULL,
    surface    TEXT NOT NULL,
    rank       INTEGER,
    spoiler    INTEGER NOT NULL CHECK (spoiler IN (0, 1)),
    fetched_at TEXT NOT NULL,
    PRIMARY KEY (item_id, source, surface)
);
```

**`source` joined the primary key in schema v10**
([ADR-0016](./adr/0016-keywords-are-one-source-agnostic-namespace-with-a-source-column)). Before it,
a source's own name was encoded into the namespace string itself (`tmdb_keywords`), which meant a
second keyword source needed a second namespace, and a source's refresh — a blanket `DELETE FROM
enrichment WHERE namespace = ?` — would have deleted another source's rows sharing that namespace.
Every keyword-bearing writer now shares the namespace `keywords` and scopes its own refresh to
`WHERE namespace = 'keywords' AND source = <itself>`, so a keyword two sources both list on an item
survives either one's refresh alone.

**Every keyword is normalized before it lands here** (`plexdb/keywords.py`): lowercase;
`’` becomes `'`; whitespace and every Unicode dash or connector character (categories `Pd` and `Pc`:
`-`, `‑`, `–`, `—`, `_`) split words; each word loses the punctuation at its start and end (any
Unicode `P*` character except `#` and `%`, so `quirky,`, `(soccer)` and `st.` become `quirky`,
`soccer` and `st`, `c#` and `100%` stay, and a lone `&` or `/` drops out), together with any
invisible format character (category `Cf`, such as a zero-width space) at those edges and any
combining mark (category `M*`) sitting on that punctuation or leading the word with no character to
sit on — so `heists` followed by a zero-width space and a comma becomes `heist`, and `café.` with an
acute accent on the full stop becomes `café`. A format character inside a word stays, such as the
zero-width non-joiner in Persian `کتاب‌ها`; words are joined with one
space, and a word ending in "s" becomes its singular — simplemma's English lemma, taken only when it
is shorter than the word — unless it is in `keywords.NEVER_FOLD` (`mars`, `alps`, `wales`, `las`,
`arms`, `states`, …). No other inflection changes: `christmas`, `boxing`, `murderer` and `racing`
stay themselves. Punctuation inside a word stays (`9/11`, `u.s`), and a symbol such as `+` is not
punctuation. A surface left with no word (`&`, `...`) is no keyword: no writer stores a row for it
and `keyword_forms` gets no row for it. `Heists`, `heist`, `bank-heist`/`bank heist` and
Letterboxd's `Dreamlike, quirky` beside a plain `dreamlike quirky` each resolve to one stored
value, so a consumer scoring by keyword-cosine sees one confirmed signal instead of unrelated
near-misses. `keyword_forms` is what lets a reader still show the spelling a source actually used —
every keyword write upserts a row mapping its raw `surface` to the `keyword` value stored in
`enrichment`.

**The raw spellings are the facts; the keyword rows are derived from them.** A writer replaces a
title's `keyword_surfaces` rows for its source, one per distinct spelling (two copies keep the
higher rank, and are a spoiler if either is), and the `enrichment` rows follow: one per stored
value, with the highest rank, the newest `fetched_at`, and key `spoiler_keyword` when any spelling
that folded into it is a spoiler. A change to this rule is a migration that re-derives every
keyword row from `keyword_surfaces` (`keywords.rederive_keywords`) — nothing is fetched. `keyword_pairs`,
`keyword_roles` and `keyword_role_decisions` rows are keyed on the stored value. `plexdb
prune-keyword-verdicts` deletes every such row keyed on a value no `enrichment` row in namespace
`keywords` carries under key `keyword` or `spoiler_keyword`, after the keyword writers and before the judges in each sweep, so a value a
re-fetch moved loses its rows the same night and the new value is judged in the steps that follow.
A pair goes when either of its keywords is gone. A value absent only for a while — a `--rewipe`
whose re-fetch has not finished — loses its rows too, and Jev is asked about it again once it
returns. A person's decision is deleted with its rows and stays in its decisions file
([`merge_decisions.json`](#merge-decisions-json), [`role_decisions.json`](#role-decisions-json)),
which the fold re-applies on every sweep: a role decision comes back once the value is judged
again, a pair decision once `judge-keyword-pairs` proposes and judges that pair again.

`external_ids` is what lets an enrichment fetcher that needs a TMDb id find one without
assuming the primary key is one. It is also where a Trakt slug, a Letterboxd URL, and a
resolved free-text Reddit title land.

**`kind` is in the key because a TMDB or TVDB number is only unique inside one media type.**
Both sources number movies and TV shows in separate lists that start at 1, and Plex reports
each as a bare `tmdb://1678` with no type attached — movie 1678 is *Godzilla* (1954), show
1678 is *The Golden Girls* (1985). Keyed on `(ns, value)` alone, those two unrelated records
claimed one row and the walk fused the two titles into a single identity (issue #23). IMDb
numbers everything in one shared list and Plex's own `plex://` ids are already type-qualified,
so neither collides — but `kind` is in the key for every namespace rather than the two that
happen to need it. A store that fused identities before schema version 5 is repaired with
`plexdb repair-identities`.

**`last_seen` is stamped by every walk that observes the row** — schema v8
([issue #57](https://github.com/McBrideMusings/plex-db-ex/issues/57)), following
`plex_items.last_seen`'s precedent one level up. A row Plex reports again on a later walk gets
`last_seen` moved forward; a row Plex stops reporting keeps whatever value it already had, so its
`last_seen` falls behind the current walk's timestamp. That is the only way this table can tell
"Plex stopped publishing this id" apart from "Plex published it once and we kept it" — the two
were indistinguishable before this column existed. See
[ADR-0008's amendment](./adr/0008-the-walk-never-repoints-an-existing-item-id) for what this means
when the id Plex stops reporting is the one an `item_id` was derived from.

**An `item_id` covering two rating keys means one title Plex lists twice — the walk now refuses
the case where it does not.** Two copies of a film in two sections, and one episode Plex lists
under two season numbers, both land two rating keys on one identity, which is intended. But Plex
also hands a freshly-aired episode still showing as `TBA` the TVDB id of a *different* episode of
the same show, and one shared id was enough for the walk to adopt the other episode's identity,
overwrite its title, and leave it with no row at all: *The Simpsons* S37E16 took S37E14's
`imdb:tt36431487` and S37E14 vanished from the store
([issue #58](https://github.com/McBrideMusings/plex-db-ex/issues/58)). No column changed for this
— the walk now compares titles before adopting an identity another rating key already holds: same
title, it
merges as before; different title, the record takes an id derived from only the external ids
nothing else has claimed — an `fs:` path hash when the shared id was the only one Plex reported
for it. `external_ids` keeps pointing the shared id at whichever title had it first, so a reader
looking up `tvdb 11464298` still gets S37E14. Every occurrence is named in `plexdb walk`'s
summary, and a store already holding a fused row is repaired by the next walk — the episode whose
own GUIDs derive the contested id keeps it, the other one moves off.

### Namespaces in use

| Namespace | Source | Writer | Keys |
|---|---|---|---|
| `keywords` | `tmdb` | `plexdb enrich-tmdb-keywords` | `keyword`, one row per normalized keyword, `value` is the stored keyword text (see `keyword_forms` above for the raw spelling). Nothing else. Only `items.type` `movie` and `show` are enriched — TMDB has no keywords endpoint for an episode. |
| `keywords` | `wikidata` | `plexdb enrich-wikidata` | `keyword`, stored the same way: the English labels of the title's Wikidata narrative location (P840), set in period (P2408), main subject (P921) and genre (P136). Movies and shows with an `imdb` external id only. A P840 keyword also gets a `region` row in `keyword_roles`, a P2408 keyword an `era` row, and the title a matching row in `keyword_role_statements`. |
| `keywords` | `anilist` | `plexdb enrich-anilist` | `keyword`, stored the same way: the title's AniList tags, with AniList's 0–100 rank (the share of voters who agree the tag applies) in `rank`, verbatim. `spoiler_keyword`, the same for a tag AniList flags `isMediaSpoiler` or `isGeneralSpoiler`, so a reader of key `keyword` never sees a spoiler. Anime movies and shows only, found through Fribb's mapping (see [AniList](#anilist-tags-and-roles) below). |
| `keywords` | `letterboxd` | `plexdb enrich-letterboxd` | `keyword`, stored the same way: every theme and mini-theme label in the Themes section of the film's Letterboxd page (up to about seven — the page shows a subset), with `rank` NULL, because Letterboxd ranks nothing. No `keyword_roles` row. Movies with a `tmdb` external id only (see [Letterboxd themes](#letterboxd-themes) below). |
| `awards` | `wikidata` | `plexdb enrich-wikidata` | `award`, one row per English label of the title's award received (P166), stored verbatim — not normalized, and not a keyword. |
| `ratings` | `mdblist` | `plexdb enrich-mdblist-ratings` | One key per site MDBList relays — `imdb`, `tmdb`, `trakt`, `letterboxd`, `tomatoes` (Rotten Tomatoes critics), `popcorn` (Rotten Tomatoes audience), `metacritic`, `metacriticuser`, `rogerebert`, `myanimelist` — whose `value` is the site's own number on the site's own scale, as MDBList's JSON carried it (`7.9` from IMDb, `84` from Metacritic, `4.0` from RogerEbert). `<site>_votes` beside it holds the vote count where one is given. A site with a null value writes no row, its votes included. Nothing is converted to one scale or combined (ADR-0012); MDBList's own 0–100 `score` is not stored. `rank` NULL. Movies and shows with an `imdb` external id only (see [MDBList ratings](#mdblist-ratings) below). |

**A reader rolling up keyword rows into a count or a set reads `enrichment` through
`SELECT DISTINCT item_id, value`, never a bare row count or row list.** Once a second source can list
the same keyword on the same item, `namespace`+`key` alone matches one row per source — a bare
`COUNT(*)` or unfiltered `SELECT value` would count or list that keyword once per agreeing source
instead of once per item. `crates/plexdb/src/latent_users.rs`'s `build_keyword_profile` and every keyword rollup
in `crates/plexdb/src/explore_views.rs` (`build_index`, `titles_tagged`, `tag_network`, `title_map`,
`title_keywords`) dedupe this way.

## enrichment_cursor

How far each writer has got. **Never mixed into `enrichment`**
([ADR-0013](./adr/0013-bookkeeping-never-shares-a-table-with-facts)).

```sql
enrichment_cursor(
    item_id    TEXT NOT NULL REFERENCES items(item_id) ON DELETE CASCADE,
    namespace  TEXT NOT NULL,
    source     TEXT NOT NULL,
    key        TEXT NOT NULL,
    fetched_at TEXT NOT NULL,
    PRIMARY KEY (item_id, namespace, source, key)
)
```

| Namespace | Source | Key | Written by |
|---|---|---|---|
| `keywords` | `tmdb` | `fetched` | `enrich-tmdb-keywords`, one per title |
| `keywords` | `wikidata` | `fetched` | `enrich-wikidata`, one per title it asked about, covering both its `keywords` and its `awards` rows, written even when Wikidata had nothing |
| `keywords` | `anilist` | `fetched` | `enrich-anilist`, one per anime title it asked about, written even when AniList had no tags; a title that is not anime gets none |
| `keywords` | `letterboxd` | `fetched` | `enrich-letterboxd`, one per movie whose film page parsed, written even when it showed no themes, and one per movie Letterboxd does not list; a film page without the film marker gets none |
| `keywords` | `letterboxd` | `attempted` | `enrich-letterboxd`, when a movie's film page had no film marker or its request failed: scheduling only, never freshness. The next run asks never-attempted movies first, then these, oldest attempt first, so a movie that keeps failing never holds the per-run cap. A successful fetch deletes it |
| `ratings` | `mdblist` | `fetched` | `enrich-mdblist-ratings`, one per title in a batch that answered, written even when MDBList left the title out of its answer or had no non-null rating |
| `ratings` | `mdblist` | `attempted` | `enrich-mdblist-ratings`, for every title in a batch whose request failed: scheduling only, never freshness, ordered and cleared the same way as Letterboxd's |
| `tmdb_edges` | `tmdb` | `fetched_recommendations`, `fetched_similar` | `enrich-tmdb-edges`, one per title per edge type |
| `extras` | `near` | `compared`, `split` | `extras-near`: `compared` is one per indexed extra, its `fetched_at` the `frame_index_state.indexed_at` it was compared at; `split` is written by a Split and means never fold this extra again |

**`source` joined this table's primary key in the same schema v10 that added it to `enrichment`**
([ADR-0016](./adr/0016-keywords-are-one-source-agnostic-namespace-with-a-source-column)): a
per-title fetch cursor is state belonging to one writer, and without `source` a second writer of
`keywords` would read and overwrite the first one's cursor row, and a `--rewipe` would delete both
writers' cursors instead of just its own. `enrich-tmdb-keywords` and `enrich-tmdb-edges` both scope
every cursor read, write, and delete to their own `source = 'tmdb'`.

A cursor exists so a title whose result was **empty** is still cacheable. A movie TMDB has no
keywords for leaves no `enrichment` row, and a title whose recommendations all fall outside the
library leaves no `edges` row — without a cursor, both would be re-asked on every sweep forever.

**There is no `value` column, because a cursor has no value.** It used to carry the string `"1"`,
which was filler; `fetched_at` was always the whole point.

**These used to live in `enrichment` with `_`-prefixed keys, and it was a real bug** (issue #41).
A leading underscore meant "bookkeeping, skip me", and exactly one query in the reader crate knew
it. On the author's store the sentinels were **43.6%** of a taste vector's total weight, all of it
the string `"1"` — and because a title's weight is divided across its attributes, each sentinel
also shrank every genuine keyword on that title. The divisor error reaches **41%** on a title
carrying one real keyword, so it does not cancel across a library; it reorders the bottom of every
ranked list.

Moving them to a different *namespace* would not have fixed it: the rollup scans every namespace,
and only the key prefix was hiding them. A different **table** does fix it, permanently and for
every reader — including one querying the published snapshot with plain SQLite, which ADR-0007
makes an expected thing to do. A writer needing bookkeeping puts it here; nothing filters anything.

`enrich-tmdb-keywords` re-fetches a title only once its row is older than `TMDB_KEYWORDS_STALE_DAYS`
(default 45 days). `--rewipe` deletes every `source = 'tmdb'` row under `keywords` before a sweep,
forcing a full re-fetch, without touching another source's keywords or any other namespace.

`enrich-wikidata` asks again about a title only once its cursor is older than `WIKIDATA_STALE_DAYS`
(default 45 days), and replaces that title's `wikidata` rows in both namespaces when it does.
`--rewipe` deletes every `source = 'wikidata'` row in `keywords`, `awards`, `keyword_roles` and
`enrichment_cursor`, and nothing else.

`enrich-anilist` asks again about an anime title only once its cursor is older than
`ANILIST_STALE_DAYS` (default 45 days), and replaces that title's `anilist` rows when it does. A
title that drops out of the mapping keeps its rows, and a mapping with no AniList ids at all fails
the run. `--rewipe` deletes every `source = 'anilist'` row in `keywords`, `keyword_roles` and
`enrichment_cursor`, and nothing else.

`enrich-letterboxd` asks again about a movie only once its cursor is older than
`LETTERBOXD_STALE_DAYS` (default 45 days), and replaces that movie's `letterboxd` rows when it does.
One run fetches at most `LETTERBOXD_MAX_TITLES` movies (default 1,000; `--limit N` overrides):
never-attempted movies first in `item_id` order, then those with an `attempted` cursor, oldest
first. The first pass over the library therefore spreads across several sweeps. `--rewipe`
deletes every `source = 'letterboxd'` row in `keywords` and `enrichment_cursor`, and nothing else.

`enrich-mdblist-ratings` asks again about a title only once its cursor is older than
`MDBLIST_RATINGS_STALE_DAYS` (default 45 days), and replaces that title's `ratings` rows when it
does. One run sends at most `MDBLIST_RATINGS_MAX_REQUESTS` requests (default 100; `--limit N`
overrides), because the daily quota counts requests and `harvest-mdblist` draws on the same one.
Titles are ordered as Letterboxd's are, then cut into batches per media type. `--rewipe` deletes
every `source = 'mdblist'` row in `ratings` and `enrichment_cursor`, and nothing else —
`harvest-mdblist`'s collections are untouched.

### MDBList ratings

`enrich-mdblist-ratings` sends `POST /imdb/movie/` or `/imdb/show/` with up to 200 IMDb ids, and
one request costs one against the daily quota whatever its size (1,000 a day on MDBList's free
tier). MDBList leaves an id it does not know out of the answer, and that title is cached with no
rows. On a pulled copy (2026-10-05) 13,312 of the 14,429 movies and shows had an IMDb id; 68
requests covered all of them in about 30 seconds, writing 94,844 ratings and 87,652 vote counts.
A failed request writes nothing for its batch, and three in a row abort the run. A 429 means the
day's quota is spent: the run stops at once, marks nothing, prints why, and exits non-zero.

```sql
-- Every rating one title has, on each site's own scale
SELECT key, value FROM enrichment
WHERE item_id = ? AND namespace = 'ratings' AND source = 'mdblist';

-- Titles IMDb rates 8 or higher on at least 10,000 votes
SELECT r.item_id, CAST(r.value AS REAL) AS imdb
FROM enrichment r
JOIN enrichment v ON v.item_id = r.item_id AND v.namespace = 'ratings'
                 AND v.source = 'mdblist' AND v.key = 'imdb_votes'
WHERE r.namespace = 'ratings' AND r.source = 'mdblist' AND r.key = 'imdb'
  AND CAST(r.value AS REAL) >= 8 AND CAST(v.value AS INTEGER) >= 10000;
```

### Letterboxd themes

Letterboxd has no public API for individuals, so `enrich-letterboxd` reads the film page.
`letterboxd.com/tmdb/<tmdb id>/` redirects to the film's page (`/tmdb/27205/` → `/film/inception/`);
an id Letterboxd has no film for answers a 200 "TMDB Import Result" page instead, and that movie
is cached as not listed, with no keywords. The film page's `<body>` carries `data-tmdb-id`. A page
where it is missing or names another id, or that carries theme links but none under the `Themes` heading (a renamed heading), is a **parse failure**: no keyword and no `fetched`
cursor is written, only an `attempted` one, so the next run asks again, and a run whose parse failures exceed 10% of the film pages
it loaded exits non-zero after printing the count. The Themes section mixes Letterboxd's broad
themes (`/films/theme/…`) and its narrower mini-themes (`/films/mini-theme/…`); both are stored. A film page with no theme links at all is listed with no themes.
The full list behind "Show All…" sits behind a Cloudflare challenge, so it is not read. Every
request is checked against the `User-agent: *` rules in robots.txt, fetched once per run.

### AniList tags and roles

AniList carries no TMDB, IMDb or TVDB id. `enrich-anilist` reaches it through Fribb's
[`anime-list-full.json`](https://github.com/Fribb/anime-lists), fetched whole on each run: a title
maps to every AniList id its TMDB id names (matched on movie vs. show), else its IMDb id, else — for
a show — its TVDB id. AniList lists each season as its own entry, so a show often maps to several;
their tags merge into the one title. A tag keeps its **highest** rank across those entries, and it
is stored under `spoiler_keyword` if **any** entry flags it as a spoiler, so a spoiler for one
season never reaches key `keyword`.

A tag's AniList category states a role, written to `keyword_roles` with `source = 'anilist'` and
score, model and error NULL. A category matches its own row or, failing that, its nearest
`-`-separated parent — `Theme-Other-Organisations` falls back to `Theme-Other`, then `Theme`:

| AniList category | Role |
|---|---|
| `Theme` and every `Theme-*` | `theme` |
| `Setting-Time` | `era` |
| `Cast-Traits` | `character_trait` |

Every other category — `Cast-Main Cast`, `Setting-Scene`, `Setting-Universe`, `Demographic`,
`Technical`, `Sexual Content` — states no role. A spoiler tag states its role like any other: the
role describes the keyword, not the title.

Foreign keys are enforced (`PRAGMA foreign_keys = ON`) and the live store runs in WAL mode for
the writer's own benefit. Consumers never open that file. `plexdb publish` writes a consistent,
single-file copy with `VACUUM INTO` — no `-wal` or `-shm` sidecars — and every consumer opens
*that* file, read-only, including from a directory with no write permission
([ADR-0007](./adr/0007-readers-get-a-snapshot-not-the-live-store)).

## Version 2 — watch history

One row per Plex watch-history event ([ADR-0004](./adr/0004-the-store-owns-watch-history)),
written by `plexdb ingest-plays`.

```sql
CREATE TABLE plays (
    history_key       TEXT PRIMARY KEY,
    item_id           TEXT NOT NULL REFERENCES items(item_id) ON DELETE CASCADE,
    plex_account_id   INTEGER NOT NULL,
    client_identifier TEXT,
    platform          TEXT,
    viewed_at         INTEGER NOT NULL,
    ip                TEXT,
    percent_complete  INTEGER,
    paused_counter    INTEGER
);

-- The incremental-fetch watermark, one row. See below for why it is not
-- simply MAX(plays.viewed_at).
CREATE TABLE plays_ingest_cursor (
    id              INTEGER PRIMARY KEY CHECK (id = 1),
    since_viewed_at INTEGER NOT NULL
);
```

`history_key` is Plex's own identity for the *viewing* (its `historyKey`, e.g.
`/status/sessions/history/58536`) — not to be confused with `plex_items.rating_key`, which is
the *title's* identity. It is what makes ingest idempotent: re-recording an event already on
file is `ON CONFLICT(history_key) DO NOTHING`, a no-op.

`item_id` resolves through `plex_items`, populated by `plexdb walk`. An event whose rating key
has no row there means the walk and the history have diverged — the ingest counts and reports
it, never drops it silently.

**Staying reachable until a walk catches up is why `plays_ingest_cursor` exists.** The obvious
watermark — the newest `viewed_at` already written to `plays` — breaks that promise: an
unresolved event is never written, so that watermark would advance past it the moment any
*newer* event resolved, and it would never be asked for again even after a later walk added its
rating key. `plays_ingest_cursor` instead tracks the oldest event a run could not resolve. As
long as anything is outstanding, the next run's cutoff stays pinned there, so that event — and
everything at or after it — is asked for again. Only once a run resolves everything does the
cursor advance, to the newest event that run saw. Plex's own `viewedAt>` history filter (used to
narrow the request server-side) is **inclusive** in practice despite its name — the boundary
event comes back on every run — which `ON CONFLICT` absorbs for free.

`plex_account_id` and `client_identifier`+`platform` come from Plex directly, the latter via a
join against `/devices` (cached per ingest — a play references a device far more often than the
device list changes). `ip`, `percent_complete`, and `paused_counter` are filled only by
`plexdb enrich-tautulli-plays` (issue #9, Version 4 below) and are null on a Plex-only
deployment — the normal state, not a degraded one. Measured against a live server: of 268 plays
finished at 90% or more, 261 appear in Plex's own history; of 17 plays abandoned under 40%, only
3 do — so a Plex-only ingest delivers positive signal only.

## Version 3 — affinity edges

Directed, typed, ranked item-to-item relationships
([issue #6](https://github.com/McBrideMusings/plex-db-ex/issues/6)), written by
`plexdb enrich-tmdb-edges`.

```sql
CREATE TABLE edges (
    from_id    TEXT NOT NULL REFERENCES items(item_id) ON DELETE CASCADE,
    to_id      TEXT NOT NULL REFERENCES items(item_id) ON DELETE CASCADE,
    edge_type  TEXT NOT NULL,
    rank       INTEGER NOT NULL,
    fetched_at TEXT NOT NULL,
    PRIMARY KEY (from_id, to_id, edge_type)
);
```

**Edges are snapshots, not facts.** On re-pull, the whole `(from_id, edge_type)` set is deleted
and rewritten inside one transaction — a run interrupted partway through never leaves a
half-replaced set. Additions and removals fall out on their own: a title the source stopped
recommending simply isn't in the new set. `rank` is the source's own ordering, stored verbatim —
never collapsed to a boolean — so a #2 recommendation stays distinguishable from a #20.

**Both `from_id` and `to_id` reference `items`.** `items` is populated only by `plexdb walk`
([ADR-0032](./adr/0032-a-store-extends-one-library-read-through-a-library-source)), so a
recommendation pointing at a title this library has never walked has no `item_id` to land on. Such
a result is dropped and counted, never stored under an invented id
([ADR-0009](./adr/0009-an-edge-only-connects-two-items-this-store-already-knows)).

### Edge types in use

| Edge type | Writer | Signal |
|---|---|---|
| `tmdb_recommendations` | `plexdb enrich-tmdb-edges` | TMDB's `/recommendations` endpoint — behavioural: "people who engaged with this also engaged with that". |
| `tmdb_similar` | `plexdb enrich-tmdb-edges` | TMDB's `/similar` endpoint — content-derived, not behavioural. Kept as a distinct type from `tmdb_recommendations` because the two measure different things. |

**Measured on the author's library** ([issue #42](https://github.com/McBrideMusings/plex-db-ex/issues/42),
first full run, 11 August 2026): 12,961 of 14,079 walked movies and shows carried a TMDB id and were
fetched; 1,118 had none and were skipped. `tmdb_recommendations` wrote 120,941 edges and dropped
138,029 targets as outside the library; `tmdb_similar` wrote 113,855 and dropped 131,730. So roughly
half of what TMDB names is a title this library owns, and a fetched title averages about nine edges
per type.

**The two types are not of equal quality, and a consumer should not treat them as interchangeable.**
Read back from that run:

| From | `tmdb_recommendations`, ranks 1–4 | `tmdb_similar`, ranks 1–3 |
|---|---|---|
| *Alien* (1979) | *Alien: Covenant*, *Aliens*, *Prometheus*, *Alien: Romulus* | — |
| *Inception* (2010) | *The Dark Tower*, *Solo: A Star Wars Story*, *Push* | *Quantum of Solace*, *The Tuxedo*, *Zootopia* |
| *The Matrix* (1999) | *Teen Titans*, *The Matrix Revolutions*, *Terminator Genisys* | *The Tuxedo*, *The One*, *Logan's Run* |

Both are stored exactly as TMDB ordered them
([ADR-0012](./adr/0012-the-store-records-what-a-source-said-never-a-score-it-computed)) — the store
does not rank sources. **But only one of the two orderings means anything**, which matters to any
reader that sorts by `rank`. Scoring every stored edge by the keyword overlap of its two ends, with
a random pair of titles as the control:

| | rank 1 | rank 5 | rank 20 | vs. a random pair |
|---|---|---|---|---|
| `tmdb_recommendations` | 0.1349 | 0.0745 | 0.0453 | 17× |
| `tmdb_similar` | 0.0416 | 0.0407 | 0.0450 | 12× |
| random pair (control) | — | — | — | 0.0037 |

`tmdb_recommendations` decays threefold across its list: rank 1 genuinely is its best answer.
`tmdb_similar` is flat and drifts slightly upward — its twentieth answer is as good as its first, so
sorting by its rank buys nothing. Both beat random by a wide margin, so `tmdb_similar` is not noise;
it is an unordered bucket of roughly-related titles, useful as a candidate pool to filter and not as
a sequence to walk. Tracked as
[issue #52](https://github.com/McBrideMusings/plex-db-ex/issues/52).

**Plex's own collections are not a source, and there is no `local_collection` edge type**
([issue #48](https://github.com/McBrideMusings/plex-db-ex/issues/48)). Co-membership used to be
stored here as every ordered pair, so a collection of N members wrote N×(N−1) rows — measured at
**17,809,980 edges**, taking the published snapshot from 72 MiB to 3.7 GB.

Size was the visible problem; it was not the reason for dropping it. **A collection someone
assembled by hand states a similarity its author already knows about.** Feeding that back as a
recommendation is circular — it returns the curator's own judgement to them as a discovery. Whether
a collection was hand-built in Plex or synced from an outside list by a tool, the store cannot tell
from Plex alone, so it takes none of them. Outside curation is read from the source that publishes
it, where it arrives with a rank, a size and a follower count that Plex does not carry.

`enrich-tmdb-edges` re-fetches a title's edge set only once it is older than
`TMDB_EDGES_STALE_DAYS` (default 45 days, tracked separately from `TMDB_KEYWORDS_STALE_DAYS`).
`--rewipe` deletes every row of one run's edge types before a sweep, forcing a full re-fetch,
without touching any other edge type. The per-title fetch cursor this staleness check reads lives
in `enrichment_cursor` under the `tmdb_edges` namespace, not in `edges` itself — a title whose
result is empty, or entirely outside the library, still needs a `fetched_at` to check next sweep,
and `edges` alone cannot carry one for a title with no rows.

## Version 4 — the Tautulli history adapter

Two columns added to the existing `plays` table ([issue #9](https://github.com/McBrideMusings/plex-db-ex/issues/9)),
written by `plexdb enrich-tautulli-plays` — an optional adapter, same as `ip` and
`percent_complete` above; the store still runs with neither Tautulli column populated.

```sql
ALTER TABLE plays ADD COLUMN seconds_watched INTEGER;
ALTER TABLE plays ADD COLUMN tautulli_id INTEGER;
CREATE UNIQUE INDEX idx_plays_tautulli_id ON plays(tautulli_id) WHERE tautulli_id IS NOT NULL;
```

**`seconds_watched` is Tautulli's `duration` copied verbatim.** `duration` is already net of
paused time — measured over 151 completed history rows, `stopped - started - duration -
paused_counter` lands within 0-2 seconds of zero, rounding only — so computing `duration -
paused_counter` would subtract pause a second time and roughly halve the footage on exactly the
paused-heavy rows this column exists to measure. There is no stored floor and no stored
completion flag: **the floor a play must clear to "count" is the reader's choice, made at query
time** (`WHERE seconds_watched >= 30`, or whatever threshold that reader wants), never baked into
this schema — a stored `counts_as_signal` boolean would freeze today's threshold into every row,
and changing it later would mean rewriting history. Do not re-add one.

**A Tautulli row finds its play by composite match, not a shared key.** Plex's `historyKey` has
no equivalent in Tautulli's `get_history` response, so `enrich-tautulli-plays` matches on
`rating_key` (resolved through `plex_items`, same as `ingest_plays`) + `plex_account_id` +
`client_identifier` as hard keys, then takes the play whose `viewed_at` is nearest the Tautulli
row's `stopped`, within ±900 seconds (measured against the live server: this window matched 145
of 151 matchable rows that had any candidate play at all; ±300s would have matched only 110). The
Tautulli row's own `id` is stored in `tautulli_id`, guarded by the partial unique index above — a
re-run is idempotent, and a play already carrying a different `tautulli_id` is never re-matched.
A Tautulli row with a null `id` is an in-progress session, not history, and is skipped.

**The server owner's account id differs between Plex and Tautulli, and is resolved before the
match, not inside it** ([issue #26](https://github.com/McBrideMusings/plex-db-ex/issues/26)).
`plays.plex_account_id` and Tautulli's `user_id` are the same id space for every account except
one: Plex's history stores whoever owns the server under the local account id `1`, while Tautulli
reports that same person under their plex.tv account id instead — confirmed against the live
server, where every other account already carries the identical numeric id on both sides.
`enrich-tautulli-plays` fetches Plex's `/accounts` and Tautulli's `get_users` every run and joins
them on account name (the one field both systems report identically) to build a
`tautulli_user_id -> plex_account_id` map; a Tautulli row's `user_id` is translated through that
map before it becomes part of the match key above. See ADR-0010.

## Version 5 — an external id is scoped by media type

[Issue #23](https://github.com/McBrideMusings/plex-db-ex/issues/23). `external_ids` gains `kind`
and moves its primary key to `(ns, value, kind)`; see the table definition and the note under it
above for why. Existing rows take their `kind` from `items.type`.

```sql
ALTER TABLE plays ADD COLUMN rating_key TEXT;
CREATE INDEX idx_plays_rating_key ON plays(rating_key);
```

**`plays.rating_key` records what a play was resolved *from*, not just what it resolved *to*.**
`ingest_plays` reads a Plex history event, looks its `ratingKey` up in `plex_items`, and writes
the resulting `item_id`. Until this column existed the rating key was then discarded, so a play
carried a conclusion with no record of the evidence — and when an identity turned out to be
wrong, no play already written could be re-pointed at the corrected one. That is why repairing
issue #23 costs a re-ingest rather than an `UPDATE`. Backfilled at migration time for every
identity mapping to exactly one rating key, and left null wherever an identity maps to several —
the fused ones, and equally the legitimate merges from
[#19](https://github.com/McBrideMusings/plex-db-ex/issues/19), where one title sits in two library
sections. Null is the honest answer in both: the store recorded no evidence to recover.

**`repair-identities` reads it, and that is what makes a correction cheap.** A play carrying a
rating key is snapshotted before the delete and written back afterwards against whichever identity
that key now resolves to — right title, Tautulli columns intact, no history re-read, and no cursor
rewind on its account. Only the plays that *cannot* be placed force a rewind, and only far enough
to reach them. Measured by reconstructing a fusion on the real store: 32 plays across a film and
an episode, all 32 carried across onto the correct title, total play count unchanged, cursor
unchanged, 30 of them keeping their `tautulli_id` and `seconds_watched`.

The historical fusions this schema version exists to fix are the exception, and permanently so:
they all predate the column, so their plays carry no rating key and are still dropped and
re-ingested. The re-point path is for every correction after this one.

`plexdb repair-identities` is the corrective pass. It deletes every identity whose Plex records
span **more than one media kind**, re-walks Plex so each rating key derives its own id again, and
rewinds `plays_ingest_cursor` to the oldest affected play. A plain re-walk cannot do it — both
rating keys are already in `plex_items` pointing at the fused id, so the walk finds that identity
by rating key and ADR-0008 correctly keeps it. `--dry-run` lists what it would split; both modes
read Plex, because only Plex knows what kind a rating key is.

**The tempting shortcut — "delete every identity holding two different values in one namespace" —
is wrong and does damage.** Plex reports every match it holds, so one record can legitimately
carry several ids in a namespace (*The Animatrix* carries nine TMDB ids on a single rating key),
and two records of the same kind can legitimately merge and still disagree (South Park S28E1 sits
in the library twice; the copies share a TVDB id, so version 5 merges them, but Plex matched them
to different IMDb entries). Neither is a fusion, and deleting either re-walks it into byte-identical
rows, so that test never reaches a fixed point — measured on the author's library it churned 25
identities forever, dropping their plays on every run.

## Collection membership

Which crowd lists a title appears on, and where in them — schema v6, written by
`plexdb harvest-mdblist` ([issue #34](https://github.com/McBrideMusings/plex-db-ex/issues/34)).
Schema v21 adds `collection_entry`, every entry of every list, and `collection.provenance`.

```sql
collection(
    collection_id   TEXT PRIMARY KEY,   -- "mdblist:14" — source-namespaced, opaque
    source          TEXT NOT NULL,      -- "plex", "mdblist", "letterboxd", "editorial", "reddit"
    name            TEXT,
    url             TEXT,
    size            INTEGER,            -- entries in the list, NULL where it has no end
    likes           INTEGER,            -- the source's own popularity number, NULL where absent
    observed_at     TEXT NOT NULL,
    provenance      TEXT NOT NULL DEFAULT 'feed',  -- how the list arrived: 'feed', 'added', 'search'
    seed_count      INTEGER             -- seed titles a 'search' list was found from, else NULL
)

collection_entry(                       -- v21: every entry of the list, owned or not (ADR-0027)
    collection_id   TEXT NOT NULL REFERENCES collection(collection_id) ON DELETE CASCADE,
    rank            INTEGER,            -- 1-based position, NULL where the source is unordered
    ns              TEXT NOT NULL,      -- the strongest external id the source gave: "imdb"
    value           TEXT NOT NULL,      --   "tt1375666"
    kind            TEXT NOT NULL,      --   "movie" or "show", scoping the id as in external_ids
    title           TEXT,               -- the source's own title, NULL where it sent none
    year            INTEGER,            -- the source's own release year, NULL where it sent none
    PRIMARY KEY (collection_id, ns, value, kind)
)

collection_membership(
    collection_id   TEXT NOT NULL REFERENCES collection(collection_id) ON DELETE CASCADE,
    item_id         TEXT NOT NULL REFERENCES items(item_id) ON DELETE CASCADE,
    rank            INTEGER,            -- 1-based position, NULL where the source is unordered
    mentions        INTEGER,            -- times named, NULL where not a mention source
    observed_at     TEXT NOT NULL,
    PRIMARY KEY (collection_id, item_id)
)
```

**There is no `weight` column, and there will not be one**
([issue #33](https://github.com/McBrideMusings/plex-db-ex/issues/33)). A single number would have
to mean "third of a hundred" for a ranked list, "on a list eight thousand people follow" for a
popular one, and "named in seven comments" for a subreddit — three different quantities — and once
computed it cannot be inverted back into the facts it came from. That is the same objection this
document already raises against a stored `counts_as_signal` above. The store records what the
source said; the consumer weighs it
([ADR-0012](./adr/0012-the-store-records-what-a-source-said-never-a-score-it-computed)).

**A reviewer refuses a proposed score, confidence, strength, relevance or normalised 0–1 column
whose value cannot be traced back to a single thing a source said.** A value like that is computed
from inputs, and either the inputs are in the store or they are not. If they are, the reader
computes the value at read time, and a stored copy goes stale the moment the formula changes. A
`weight` column would fail this way, because `rank`, `likes` and `mentions` are all stored. If the
inputs are not in the store, storing the output hides that they are missing: the reader sees a
number and cannot tell which facts produced it, or that the store holds none of them. A score the
source publishes passes, because it is one thing the source said. MDBList's `imdb` rating of `7.9`
is IMDb's own number. A judge's answer passes too: ADR-0012 counts a judge such as Jev as a
source, so `keyword_pairs.jev_score` and `keyword_roles.score` are each one thing the judge said,
stored with its model.

**Every column past the keys is nullable on purpose.** A source fills what it genuinely has and
leaves the rest empty rather than inventing a value to fill a slot, so a missing `rank` stays
distinguishable from rank 1 and a missing `likes` from zero likes. A reader that defaults these to
`0` destroys exactly the distinction the shape exists to preserve.

**Two tables, because a list's own facts belong to the list.** `size` and `likes` describe the
collection, not one title's place in it; carrying them per membership would repeat them thousands
of times and let two rows disagree about the same list.

**Sources in use:** `mdblist` (`harvest-mdblist`) and `letterboxd` (`harvest-letterboxd-lists`). Plex's own collections are deliberately not
one — see the edges section above. Each source replaces its own rows wholesale on re-pull.

**Membership is a snapshot, not a fact**, the same as edges. On re-pull the whole
`(collection_id)` membership set is deleted and rewritten inside one transaction, so a title the
list dropped disappears rather than going stale. This is not optional tidiness: MDBList marks many
of its lists `dynamic`, meaning the source regenerates them, and appending to one of those would
accumulate every title that had ever passed through it.

**Membership holds only titles this store already walked.** `item_id` references `items`, which
`plexdb walk` alone populates (ADR-0032), so a list entry naming a title nobody walked has no
membership row and is never stored under an invented id
([ADR-0009](./adr/0009-an-edge-only-connects-two-items-this-store-already-knows)). Measured on the
author's library: 50 lists produced 11,896 memberships and left 15,237 entries outside the library.

**`collection_entry` keeps every entry, owned or not, and carries no `item_id`**
([ADR-0027](./adr/0027-an-unowned-list-entry-is-stored-by-external-id)). A reader resolves an entry
to a title through `external_ids` on `(ns, value, kind)` when it reads, so a title walked after the
harvest joins its lists with nothing rewritten. `(ns, value, kind)` is the first id the source gave in
`identity.PRIORITY` order. An id listed twice on one list is stored once, at its first position.
`size` records the list's full length, so `size` against the stored entry count shows whether the
source returned every entry.

**A list's entries and memberships are replaced together.** `harvest-mdblist` and `harvest-letterboxd-lists` delete both for the
list and write both, with the `collection` row, in one transaction, so the three never describe two
different fetches. A list counts as cached only when `observed_at` is inside the staleness window
*and* it has `collection_entry` rows; a list stored before v21 has none, so the first harvest after
the migration fetches it again.

**`provenance` says how a list arrived**: `feed` for a source's own top lists (everything
`harvest-mdblist` writes from MDBList's feed, and every list stored before v21), `added` for a list a person named
([Version 22](#version-22-a-person-s-decisions-about-crowd-lists)), and `search` for a list found
by `harvest-mdblist-search` from watched titles, with `seed_count` the number of the list's library titles that
have been watched. All three are written.

**Nothing derived is stored** (ADR-0012). `plexdb lists` and `plexdb list` (`plexdb/lists.py`, the
functions the explorer's Lists tab calls) work out the owned count, owned share, watched count (owned
entries with at least one play, a show by a play of any of its episodes) and a list's over-represented keywords from these tables at read
time. An entry is owned when its id resolves through `external_ids`, or failing that when the
harvest wrote a membership at the same rank, because the harvest tries every id an entry carries
and the entry row keeps only the strongest. A keyword is named for a list when at least 3 of its
owned titles carry it and its share of them is at least 3 times its share of the library's titles of
the list's most common type. `plexdb check` prints, per source, the lists, the entries stored and the
owned share, and the lists whose fetch is failing. The list table also carries each list's last
`decision`, its `failure` (`attempts`, `attempted_at`, `reason`, `stopped`) and a `state` of `ok`,
`failed` or `waiting`; a list added or failing before it was ever stored has a row of its own with no
`collection_id`.

**A list entry resolves through the strongest id it carries** — `imdb`, then `tmdb`, then `tvdb`,
the same priority order `derive_item_id` uses, and always scoped by media type. Resolving without
the type would hand a show a movie's identity, since TMDB and TVDB number the two in separate
lists that both start at 1 (see v5 above).

A `collection` row is the staleness cursor for its own list: a fetched list always leaves one
behind even when none of its entries resolved, so this source needs no `enrichment_cursor` row the
way the TMDB sweeps do.

## Version 8 — external_ids records when an id was last observed

[Issue #57](https://github.com/McBrideMusings/plex-db-ex/issues/57). `external_ids` gains
`last_seen`; see the table definition and the note under it near the top of this document.

The column is `NOT NULL`, and SQLite cannot add one of those to a table that already holds rows, so
the migration rebuilds `external_ids` the way v5 did: create the new shape, copy every row across,
drop the old table, rename.

Existing rows are backfilled with the migration's own timestamp, which means "present when this
store was migrated," not "Plex reported this id then." The column starts meaning what it says on
the very next walk: every id Plex still reports gets `last_seen` moved forward, and every id it
stops reporting is left exactly where it was.

Nothing before this schema version could distinguish a GUID Plex had genuinely dropped from one
that just missed a single fetch — a rate limit, a timeout, a partial index. Two walks now answer
that on their own: an id whose `last_seen` predates the current walk was not in the most recent
report.

## Version 9 — Plex DB-EX's stored title map

`title_map` and `title_map_state`, written by `plexdb refresh-map` together with the map's region
labels ([Version 20](#version-20-the-stored-title-map-s-region-labels)). All are derived from
`enrichment`, so a consumer that reads the keyword facts has no reason to read them.

```
title_map        (kind, item_id) PK, x REAL, y REAL
title_map_state  kind PK, fingerprint TEXT, unplaced INTEGER, computed_at TEXT
```

`title_map` holds the default map of Plex DB-EX's Map view: each title of `kind`
(`movie` or `show`) with a position in the unit square. Only distances mean anything. It is the
map with no noise tag excluded, drawn from the `keywords` rows, merges folded, by IDF-weighted keyword
vectors laid out by holomap with cosine distance (`min_dist` 0.1; vectors over 256 columns are
first projected to 256 by a seeded +/-1 random projection, so one store gives one layout). `item_id` carries no
foreign key: a title that has left `items` drops out of Plex DB-EX's join, and the next refresh
redraws the map without it.

`title_map_state` holds one row per kind. `fingerprint` is `<recipe>|<keyword digest>|<merge
digest>`: the drawing recipe, a SHA-256 digest of the kind's keyword rows (`item_id`, source,
value, `fetched_at`, in key order), and a SHA-256 digest of the merge fold, so any row added,
removed, re-stamped or re-valued, a title changing type, or a new merge verdict makes the stored
map stale. A row is its fields in order, each as one byte `0` for NULL, or `1`, the UTF-8 length
as a big-endian `u32` and the UTF-8 bytes; the merge fold's rows are `(keyword, target)` in
keyword order. The rule is specified by `crates/plexdb/src/keyword_views.rs`, and that file is the one copy.
`unplaced` counts titles with keywords that share no tag with another title and so are off the
map. `computed_at` is UTC.

**Refresh rule.** `plexdb refresh-map` recomputes each kind's fingerprint and redraws only a kind
whose stored fingerprint differs, replacing the redrawn kinds' rows in both tables and in
`title_map_label` in one transaction. It runs as its own step of the sweep, after every keyword writer, the film-suffix rule
and both judges, and before `publish`, so the snapshot carries a map of that night's merges. It
is a `plexdb-rs` step. A reader recomputes the fingerprint by the rule above, and Plex DB-EX
compares it and treats a mismatch as no current map, then draws it live,
which takes tens of seconds for the movies, showing the stale stored map dimmed until the live
one lands. A reader in another language reads the stored map as the
last sweep left it and never recomputes the fingerprint.

## Version 10 — keywords become one source-agnostic namespace

`enrichment` and `enrichment_cursor` both gain `source` in their primary key, and
`keyword_forms(surface, keyword)` is added
([ADR-0016](./adr/0016-keywords-are-one-source-agnostic-namespace-with-a-source-column)). The
migration renames `tmdb_keywords` to `keywords` on both tables, backfilling `source='tmdb'`; any
other namespace present backfills `source` to its own name, there being no other writer to name a
truer one; every keyword value is re-normalized and re-stemmed through `plexdb/keywords.py`'s
shared function, merging any two `enrichment` rows a stemmer collision now unifies (the newer
`fetched_at` wins); and `keyword_forms` is filled from every pre-migration raw value.
`enrichment_cursor` rows never collide when `source` is added — one row per (item_id, namespace,
key) already meant one row per writer — so only `enrichment` can shrink. `plexdb check` fails if
any `tmdb_keywords` row survives it.

**The Rust writer runs this step with `plexdb-keywords`**, the one keyword normalizer it has.
It declares the `enrichment` row count it lands at, and `plexdb migrate` accepts a drop in that
table only down to exactly that number. Version 17 does the same. Migrating a copy of the v16 store
and of the v8 store with each chain wrote zero rows differently.

## Version 11 — Plex DB-EX's stored tag network

`tag_network`, `tag_network_edge` and `tag_network_state`, written by `plexdb
refresh-tagnetwork`. All three are derived from `enrichment`, so a consumer that reads the
keyword facts has no reason to read them.

```
tag_network        (kind, value) PK, df INTEGER, x REAL, y REAL
tag_network_edge   (kind, a, b) PK, shared INTEGER
tag_network_state  kind PK, fingerprint TEXT, computed_at TEXT
```

`tag_network` holds the default network of Plex DB-EX's Graph view: each tag of `kind`
(`movie` or `show`) that clears the Graph view's document-frequency floor, with its document
frequency and a position in the unit square. Only distances mean anything. It is the network
with no noise tag excluded, drawn the same way `title_map` is: IDF-weighted vectors — a tag's
vector is which titles carry it, the transpose of `title_map`'s — laid out by holomap with
cosine distance, the way `title_map` is. `tag_network_edge` holds each tag's strongest
co-tags: `a` and `b` (`a < b`, each pair once), and how many titles carry both. Neither table
carries a foreign key: a tag or title that drops out of `enrichment` or `items` drops out of
the next refresh's network without it.

`tag_network_state` holds one row per kind, the same fingerprint shape as `title_map_state`:
the drawing recipe, the keyword digest and the merge digest, built as for `title_map_state`.
`computed_at` is UTC.

**Refresh rule.** `plexdb refresh-tagnetwork` recomputes each kind's fingerprint and redraws
only a kind whose stored fingerprint differs, replacing all three tables' rows for the redrawn
kinds in one transaction. It runs as its own step of the sweep, right after `refresh-map`, so
the snapshot carries a current network. It is a `plexdb-rs` step. The nodes (`value`, `df`) and
the edges are exact counts and do not depend on the layout; only `x` and `y` do. Plex DB-EX
compares the fingerprint and treats a mismatch as no stored network, then draws it live, which takes tens of seconds for the movies — and only for the
default (no tag excluded) view, since an excluded-tag combination is never precomputed.

## Version 12 — a judge's verdicts on keyword pairs

`keyword_pairs`, one row per unordered pair of stored keywords a judge has been asked about or a
person has decided (Version 18).
It is the only place the store holds an interpretation of keyword values, and it holds the
judge's answer, not a conclusion ([ADR-0018](./adr/0018-synonym-keywords-are-a-judges-verdicts-beside-enrichment)).
`enrichment` is never rewritten: every keyword a source wrote is still there under the spelling
it wrote.

```
keyword_pairs  (keyword_a, keyword_b) PK, jev_score REAL, jev_model TEXT, judged_at TEXT,
               decision TEXT, decided_at TEXT, jev_error TEXT
```

`keyword_a` and `keyword_b` are values as `enrichment.value` holds them — normalized — with
`keyword_a < keyword_b`, so a pair is stored once whichever way round it was
asked. `jev_score` is Jev's answer to "do these two mean the same thing", 0 to 1, stored as Jev
gave it, with the model that gave it in `jev_model`; a pair Jev said no to is stored too, so the
writer never asks about it twice. `judged_at` is UTC. A pair Jev refused with a 400 or 422 has
`jev_score` and `jev_model` NULL and `jev_error` holding the refusal; see Version 13. A pair only a
person decided has `judged_at`, `jev_score`, `jev_model` and `jev_error` all NULL; see Version 18.

`decision` is what a person said about the pair: `accepted`, `rejected`, or NULL while nobody
has. `decided_at` is NULL exactly when `decision` is. A decision outranks the score.

**Which pairs count as merged is the reader's call, not a column.** A reader that wants the
same rule as the Plex DB-EX page treats a pair as merged when `decision = 'accepted'`, or when
`decision IS NULL AND jev_score >= 0.9`, and as proposed when `decision IS NULL AND jev_score >=
0.5` and below 0.9. A reader that wants 0.7 writes 0.7 over the same rows. Grouping the merged
pairs into sets of keywords is the reader's too: Jev-confirmed pairs chain (`abusive marriage`
reaches `family feud` in a few hops), so connected components over merged pairs is not safe.

**Refresh rule.** A pair is written once and never re-judged: a writer adds rows for pairs it
has not judged before and leaves every existing row, `decision` included, as it is. `plexdb
prune-keyword-verdicts` deletes a pair, `decision` included, once either keyword is a value no
title carries (the normalization rule under Version 1 says when that happens).

`plexdb judge-keyword-pairs` adds the rows. Every run examines every stored keyword, and each
proposes its 10 nearest neighbours in the whole stored vocabulary
with cosine >= 0.78 between `embeddinggemma-300m` vectors of their shortest readable surface forms
(`keyword_forms.surface`, no task prefix). Jev is asked about the two surface forms, with a
`score` question and a `noul` question ("Do the two tags mean the same thing?") in one request;
`jev_score` is the `noul` answer and `jev_model` is the model id in the response (for example
`jev-1.13.0`). A proposed pair that already has a row is not asked again. Rows are written in
batches of 200 keywords, each batch in one transaction, so a run killed partway leaves every
finished batch behind and the next run asks only about the pairs still without a row. `--limit N`
stops a run after N pairs have been asked about. The step needs
`LLAMA_BROKER_BASE_URL` and `TYPESAFE_API_KEY`; with either unset the sweep reports it skipped.
Nothing records that a keyword was examined, so a keyword that gains a new neighbour proposes the
pair on the next run.

`plexdb film-suffix-verdicts` runs just before the judge and adds rule rows: for each stored value
"X film" whose bare "X" is also stored, a pair with `jev_score` 1.0 and `jev_model`
`rule:film-suffix` (ADR-0018), replacing any score Jev gave it and keeping any `decision`. Bare
values in `keywords.FILM_SUFFIX_KEEP` (`art`, `essay`, `race`, `student`) are never paired, because
their "film" form means something else. A rule row the rule no longer holds for is deleted unless a person has decided it, so the
judge asks about it again.

**What counts as merged, and who applies it.** A pair is merged when `decision = 'accepted'`, or
`decision` is NULL and `jev_score >= 0.9`. Merged pairs chain into groups, and each group folds into
the member the most titles carry (`merge_map` in `crates/plexdb/src/keyword_views.rs`). Plex DB-EX's tag table, a tag's
titles, the title map, its region labels and the tag network all read keywords through that fold
(`keyword_rows` in `crates/plexdb/src/keyword_views.rs`); `enrichment` itself never changes.

The vectors are cached in `keyword-embeddings.bin` beside the store (not in it): one unit vector
per surface text and the model that made it. A sweep embeds only the texts the cache lacks, so a
night with no new keyword makes no embedding request. Deleting the file, or a change of model,
costs one re-embed of the vocabulary.

### `merge_decisions.json`

A person's decision reaches `keyword_pairs.decision` only through this file, because Plex DB-EX
never writes `plexdb.db` (ADR-0007, ADR-0017). It sits beside Plex DB-EX's saved-queries file:
in the directory of `PLEXDB_EXPLORE_SAVED_PATH` when that is set, else beside the published
snapshot when `PLEXDB_SNAPSHOT_PATH` is set, else beside the store. It is a JSON list; every
entry has four text fields:

```json
[
  {"surface_a": "Bank Robbery", "surface_b": "heists", "decision": "accepted",
   "decided_at": "2026-10-01T12:00:00+00:00"}
]
```

`surface_a` and `surface_b` are two different raw spellings (`keyword_forms.surface`), one of each
keyword, never stored values. Every reader resolves an entry with the current `normalize_keyword`:
the pair is the two values its spellings normalize to now, in `keyword_a < keyword_b` order, so
the two spellings may sit in either order. A
migration that changes normalization renames stored values but never a spelling, so a decision
follows its keyword to the new value and nothing rewrites the file. An entry whose two spellings now
normalize to one value names no pair and is unmatched. `decision` is
`accepted`, `rejected` or `cleared`; `cleared` sets `decision` and `decided_at` back to NULL.
`decided_at` is a UTC time, required for `accepted` and `rejected`. `plexdb fold-merge-decisions`
applies the file, as the first sweep step after `migrate`, every run: entries apply in list order,
so the last entry for a pair wins. An `accepted` or `rejected` entry for a pair with no row, whose
two keywords are both stored values, inserts a row holding only the decision (Version 18); `cleared`
deletes such a row. An entry naming a value no title carries is counted as unmatched and ignored.
A missing file means no decisions. A file that is not valid JSON or breaks this shape is refused
whole, and no row changes. The file is not deleted, so it stays the record of the latest
decision per pair: a decision whose row `prune-keyword-verdicts` deleted comes back on the first
fold after the pair is judged again, which happens only if one of its keywords proposes the other
among its nearest neighbours.

Plex DB-EX's Merges tab and tag doctor write this file (`POST /api/merges`, one pair per request,
refused with a 404 for a pair that has no row and names a value no title carries; the request
names stored values, and the server writes each one's shortest spelling that normalizes back to it, trying
the longer spellings only when the shortest does not, and refusing with a 400 when none does) and read it back
over the table (`GET /api/merges`, `GET /api/doctor?item_id=`),
so a decision shows at once and is marked "applies at next sweep" until the fold writes it into the
table. A write keeps one entry per resolved pair, which the fold's last-entry-wins rule makes
equivalent. The Roles tab's [`role_decisions.json`](#role-decisions-json) has the same shape, keyed
by (spelling, role).

## Version 13 — a pair the judge refused

Jev answers HTTP 400 or 422 for some pairs, and asking again gets the same answer. Such a pair is
stored like any other, with `jev_error` set to the refusal (`Jev returned 400 for …`) and
`jev_score` and `jev_model` NULL. `jev_error IS NULL` exactly when `jev_score` and `jev_model`
are present. The row keeps the pair from being asked again, so it no longer holds up the batch
it was proposed in.

A reader that filters on `jev_score >= x` already leaves these rows out, because a comparison with
NULL is never true. A reader that selects `jev_score` must expect NULL. Other Jev failures — 429
answered eight times, a 5xx, a rejected key, no connection — write no row and stop the run, because
they say nothing about the pair. To ask about a refused pair again, delete its row.

Plex DB-EX's Merges tab lists a refused pair only once a person has decided it, with no score.

`plexdb judge-keyword-pairs` reports the count as `unjudgeable`.

## Version 14 — a source's tag rank, and keyword roles

`enrichment.rank` is the rank a source gave that row, stored verbatim — AniList's 0–100 vote share
for a tag, for example. It is NULL wherever the source gives none, which is every row written before
v14 and every TMDB keyword. NULL means "this source does not rank", never rank 0.

`keyword_roles` and `keyword_role_decisions` say what role a stored keyword plays. Like
`keyword_pairs`, they hold verdicts beside `enrichment`, never a conclusion
([ADR-0019](./adr/0019-keyword-roles-are-verdicts-beside-enrichment)).

```
keyword_roles           (keyword, role, source) PK, score REAL, model TEXT, error TEXT,
                        stated_at TEXT
keyword_role_decisions  (keyword, role) PK, decision TEXT, decided_at TEXT
```

`role` is one of a closed set, enforced by a `CHECK` in both tables:

| Role | Means |
|---|---|
| `tone` | how a title feels — `bleak`, `whimsic` |
| `era` | when it is set — `1970s`, `victorian era` |
| `region` | where it is set — `los angel`, `tokyo` |
| `theme` | what it is about — `grief`, `reveng` |
| `character_trait` | what its people are like — `antihero`, `genius` |

`keyword` is a value as `enrichment.value` holds it, normalized. A row in
`keyword_roles` is one of three things:

- **A role a source states** — Wikidata's narrative location is a `region`. `score`, `model` and
  `error` are NULL.
- **A judge's answer** — `score` is the judge's own 0–1 answer, stored as it gave it, with the
  model id in `model`. A row with a `score` always has a `model`.
- **A judge's refusal** — `error` holds the refusal and `score` is NULL, so the keyword is not
  asked again. `error` and `score` are never both set.

`stated_at` is UTC. `keyword_role_decisions` holds what a person said about one keyword in one
role: `accepted` or `rejected`, with `decided_at`. A decision is per (keyword, role), never per
source, and a keyword nobody has ruled on has no row.

**Whether a keyword has a role is the reader's call, not a column.** A decision outranks every
score: `accepted` means it has the role, `rejected` means it does not. With no decision, a reader
picks its own rule — the query under [Reading the store to build collections](#reading-the-store-to-build-collections)
counts a source-stated row, or a judge's score at or above a threshold.

**Refresh rule.** `enrich-wikidata` writes `region` and `era` rows with `source = 'wikidata'`. A row
is per keyword, not per title, so a title's re-fetch only moves its `stated_at`. Every run then
deletes each `wikidata` role row that no `keyword_role_statements` row backs, meaning no stored
title states that keyword in that role any more. It judges every stored title, fetched this run or
not, and runs even when the sweep aborts. A keyword Wikidata stops calling a place or a period on
every title loses its row, even while some title still lists it as a main subject or genre.

`enrich-anilist` writes `theme`, `era` and `character_trait` rows with `source = 'anilist'` from
tag categories ([AniList tags and roles](#anilist-tags-and-roles)). It writes no
`keyword_role_statements` rows and prunes nothing on a run: an `anilist` role row stays until
`enrich-anilist --rewipe` or `plexdb prune-keyword-verdicts` removes it.

Only `plexdb fold-role-decisions` writes `keyword_role_decisions`, from
[`role_decisions.json`](#role-decisions-json). `plexdb prune-keyword-verdicts` deletes every row in
both tables, whatever its source, keyed on a value no title carries.

`plexdb judge-keyword-roles` writes judge rows with `source = 'jev'`. It asks Jev about every
distinct stored keyword that has no `jev` row: one request per keyword, about its shortest readable
surface form (`keyword_forms.surface`), carrying one `noul` question per role ("The tag names a
place a title is set in, such as …"). Each answer becomes one row, five per keyword, with `score`
exactly as Jev gave it and `model` the model id in the response (for example `jev-1.13.0`). A
keyword with a `jev` row is never asked again, so a run with no new keyword sends nothing; another
source's row does not count. A keyword Jev refuses with a 400 or 422 gets five rows with `error`
holding the refusal and `score` and `model` NULL, and is not asked again; delete its rows to ask
again. Other Jev failures write nothing for the batch and stop the run. Rows are written in batches
of 200 keywords, each in one transaction, so a killed run keeps every finished batch. `--limit N`
asks about at most N keywords. The step needs `TYPESAFE_API_KEY`; with it unset the sweep reports it
skipped.

### `role_decisions.json`

A person's decision reaches `keyword_role_decisions` only through this file, for the same reason as
[`merge_decisions.json`](#merge-decisions-json), and it sits in the same directory. It is a JSON
list; every entry has four text fields:

```json
[
  {"surface": "Los Angeles", "role": "region", "decision": "accepted",
   "decided_at": "2026-10-05T12:00:00+00:00"}
]
```

`surface` is a raw spelling of the keyword, resolved with the current `normalize_keyword` exactly as
in `merge_decisions.json`, and `role` one of the five roles. `decision` is `accepted`, `rejected`
or `cleared`; `decided_at` is a UTC time, required for `accepted` and `rejected`. `plexdb
fold-role-decisions` applies the file as the sweep step right after `fold-merge-decisions`, every
run: entries apply in list order, so the last entry for a (keyword, role) wins. `accepted` and
`rejected` set the row's `decision` and `decided_at`; `cleared` deletes the row, so both read NULL.
An entry naming a (keyword, role) with no verdict in `keyword_roles` (a refusal does not count) is
counted and ignored. A missing file means no decisions. A file that is not valid JSON or breaks this
shape is refused whole, and no row changes. The file is not deleted, so a decision whose row
`prune-keyword-verdicts` deleted comes back on the first fold after the keyword is judged again.

Plex DB-EX's Roles tab writes this file (`POST /api/roles`, one (keyword, role) per request,
refused with a 404 when `keyword_roles` has no verdict for it) and reads it back over the table
(`GET /api/roles`), so a decision shows at once — the table outlines the pressed button, the
decisions list marks it "applies at next sweep" — until the
fold writes it. A write keeps one entry per resolved (keyword, role).

## Version 16 — which title states a role

```
keyword_role_statements  (item_id, keyword, role, source) PK, stated_at TEXT
```

One row per role a source states for one title: `enrich-wikidata` writes `(title, 'pari',
'region', 'wikidata')` for a title whose narrative location (P840) is Paris, and `era` for a set in
period (P2408). `keyword` is stored as `enrichment.value` holds it, and `role` is the closed set
`keyword_roles` uses. A source's fetch of a title replaces that title's rows, so the table says
which titles state a role today; `keyword_roles` keeps one row per keyword, and the writer's prune
deletes a role row no statement backs (see the refresh rule under Version 14).

It sits outside `enrichment` on purpose. A reader rolls every `enrichment` row into a title's
taste, so a second row per place there would count the place twice and shrink every other
attribute of the title. No reader reads this table, so `reader_shape` stays 10.

No stored title had a row before v16, so the migration also deletes every `enrichment_cursor` row
with `namespace = 'keywords'` and `source = 'wikidata'`: the next run fetches every title again and
writes them, instead of its prune deleting every Wikidata role. A title's Wikidata keywords stay in
place until that re-fetch replaces them. A run that fails partway leaves the roles of the titles it
did not reach pruned until a later run fetches them.

## Version 17 — keywords are folded plurals derived from raw spellings

`keyword_surfaces` is added (see Version 1), and every keyword value changes from a Snowball stem to
the rule above: `christma` becomes `christmas`, `documentari film` becomes `documentary film`.
`enrichment` held only stems, so the migration recovers each row's spelling from `keyword_forms`.
A stem whose spellings all normalize to one value takes that value's shortest spelling. A stem
whose spellings now normalize apart (`anim` ← animal, animation, anime) cannot say which one each
row came from, so its rows keep the stem as their surface and value, and the source's
`enrichment_cursor` row for that title is deleted: the next sweep fetches the title again and
replaces them with what the source sent. On the 2026-10-09 store that is 8,309 TMDB titles and 407
AniList titles. `keyword_pairs`, `keyword_roles`, `keyword_role_decisions` and
`keyword_role_statements` rows move to the new value where the stem maps to exactly one; the rest
stay until `prune-keyword-verdicts` finds their value gone. Two stems that land on one value on the
same title merge, so `enrichment` may shrink by the count the migration declares. Values are still
looked up by spelling through `keyword_forms`, so `reader_shape` stays 10. `idx_enrichment_ns_key`
widens from `(namespace, key)` to `(namespace, key, value)`, so the titles carrying a keyword are
found, and counted, from the index.

## Version 18 — a pair only a person decided

A person can merge two stored keywords no judge was asked about, from Plex DB-EX's tag doctor
([ADR-0020](./adr/0020-a-person-may-decide-a-pair-no-judge-saw)). `plexdb fold-merge-decisions`
writes such a pair as a `keyword_pairs` row with `decision` and `decided_at` set and `judged_at`,
`jev_score`, `jev_model` and `jev_error` all NULL. The table is rebuilt to allow it, every row and
its decision carried over. Its checks now say:

- `jev_score` and `jev_model` are both set or both NULL, and never set beside `jev_error`;
- `judged_at` is NULL exactly when neither a score nor a refusal is;
- a row has a judge's verdict, a person's decision, or both.

`judged_at IS NULL` is how a reader tells a person-only row apart. Such a row counts as merged by
the same rule as any other (`decision = 'accepted'`), so `merge_map` folds it with no change. The
judge never asks about a pair that has a row, so a person's merge is never sent to Jev. Clearing a
person-only decision deletes the row rather than leaving one with nothing in it. No reader reads
`keyword_pairs` through `plexdb-reader`, so `reader_shape` stays 10.

## Version 19 — a person's display name for a keyword

```
keyword_names  keyword TEXT PK, name TEXT NOT NULL, decided_at TEXT NOT NULL
```

At most one display name per stored keyword, set by a person in Plex DB-EX
([ADR-0021](./adr/0021-a-keyword-display-name-is-a-persons-label-beside-enrichment)). `keyword` is
a value as `enrichment.value` holds it; `name` is free text with its whitespace runs collapsed, 1
to 200 characters, and can be wording no source sent; `decided_at` is UTC.

**A name is for showing, never for computing.** A reader that shows a keyword to a person shows
its name when it has one, and its readable spelling (the shortest `keyword_forms.surface`, ties by
name) otherwise. Nothing that computes reads this table: the judges embed and ask about readable
spellings, and similarity, the map's vectors and the merge fold all use `enrichment` values. A
merge group whose kept keyword has no name shows the newest name any of its members has, so a name
stays on screen when title counts make another member the kept one. A view of two keywords side by
side, such as a proposed merge pair, labels each with its own name or spelling instead, since both
can sit in one group.

**Refresh rule.** Only `plexdb fold-name-decisions` writes the table, from
[`name_decisions.json`](#name-decisions-json). `prune-keyword-verdicts` deletes a name once its
keyword is a value no title carries as a keyword or a spoiler keyword; the file keeps it, and the
fold restores it when the value returns. The migration only adds, so `reader_shape` stays 10, and
`plexdb-reader` reads a name with `display_name(keyword)` — the stored name only, since a merge
group's label depends on the reader's own merge threshold. A reader built with that accessor
expects a v19 store; deploy the writer first.

### `name_decisions.json`

A name reaches `keyword_names` only through this file, for the same reason as
[`merge_decisions.json`](#merge-decisions-json), and it sits in the same directory. It is a JSON
list:

```json
[
  {"surface": "heists", "decision": "named", "name": "Heist",
   "decided_at": "2026-10-12T12:00:00+00:00"},
  {"surface": "Bank Robbery", "decision": "cleared", "decided_at": "2026-10-12T12:05:00+00:00"}
]
```

`surface` is a raw spelling of the keyword, resolved with the current `normalize_keyword` exactly
as in `merge_decisions.json`. `decision` is `named`, which needs `name`, or `cleared`;
`decided_at` is a UTC time, required for `named`. `plexdb fold-name-decisions` applies the file as
the sweep step right after `fold-role-decisions`, every run: entries apply in list order, so the
last entry for a keyword wins. `named` writes the row and `cleared` deletes it. An entry naming a
keyword no title carries is counted and ignored. A missing file means no names. A file that is not
valid JSON or breaks this shape is refused whole, and no row changes.

Plex DB-EX's Doctor tab ("Rename…" on a group) and Merges tab ("Rename…" beside each side of a pair, which then reloads the pair) write this file through one editor (`POST /api/names` with `{keyword,
name}`; a blank or null name clears it; a keyword no title carries is a 404) and lays it over the
table on every page that labels a keyword, so a name shows at once, marked "applies at next sweep"
on the Doctor tab, until the fold writes it. A write keeps one entry per resolved keyword.

## Version 20 — the stored title map's region labels

```
title_map_label  (kind, node) PK, x REAL, y REAL, width REAL, height REAL, titles INTEGER, value TEXT
```

The region labels of the default map in [`title_map`](#version-9-plex-db-ex-s-stored-title-map),
one row per labelled region of a k-d split of that map's titles. `node` is the region's heap number
(the children of `i` are `2i+1` and `2i+2`, so depth is `floor(log2(node + 1))`); `x` and `y` are
the median position of its titles and `width` and `height` the span of the middle 80% of them, in
map units; `titles` counts them. `value` is the keyword that names the region, as `enrichment.value`
holds it after the merge fold: the region's highest count-times-IDF tag that names none of its
ancestors. Like `title_map`, it is derived from `enrichment` and no consumer has a reason to read it.

**A label holds a keyword, never display text.** Plex DB-EX shows each label's display name or
readable spelling ([Version 19](#version-19-a-person-s-display-name-for-a-keyword)) as it serves
the map, so a rename shows on the next request without redrawing anything.

**Refresh rule.** `plexdb refresh-map` labels each map it redraws and replaces that kind's
`title_map_label` rows in the same transaction as its `title_map` rows, so a stored map, current or
stale, always carries the labels drawn with it. The drawing recipe in `title_map_state.fingerprint`
names the labelling too, so every map stored before this version reads as stale until the next
`refresh-map` redraws it with labels; until then Plex DB-EX shows it dimmed with no labels and draws
the fresh one live. The migration only adds, so `reader_shape` stays 10.

## Version 22 — a person's decisions about crowd lists

```
list_decision  url TEXT PK, decision TEXT NOT NULL, decided_at TEXT NOT NULL, added INTEGER NOT NULL
list_attempt   list_key TEXT PK, attempts INTEGER NOT NULL, attempted_at TEXT NOT NULL, reason TEXT NOT NULL
```

Which lists the store holds is no longer decided only by MDBList's top-lists feed. A person can add
a list by URL, keep one out, force a refetch, retry a failed fetch, or remove an added list, from
Plex DB-EX's Lists tab or `plexdb list-decide <url> <added|excluded|refetch|retry|removed>`.

`list_decision` holds the last decision per list. `url` is the canonical MDBList list URL
(`https://mdblist.com/lists/<user>/<list>`, lowercase, no trailing slash); `decision` is one of the
five above; `added` is 1 while a person's `added` decision stands. The file keeps one entry per
list, so a later `refetch` replaces the `added` entry; `added` keeps the fact that the list is a
person's until an `excluded` or `removed` decision ends it.

`list_attempt` is a failing list's fetch bookkeeping, keyed by the list's `url`, or by its
`collection_id` where the source gave no URL: how many fetches in a row failed, when the last one
did, and the reason. A fetch that succeeds deletes the row. It is bookkeeping, never a fact
([ADR-0013](./adr/0013-bookkeeping-never-shares-a-table-with-facts)), and it is not an
`enrichment_cursor` row because that table is keyed by `items`, and a list is not an item
([ADR-0032](./adr/0032-a-store-extends-one-library-read-through-a-library-source),
[ADR-0028](./adr/0028-list-decisions-and-fetch-attempts-are-keyed-by-list-url)).

**Refresh rule.** Only the Rust writer's `fold-list-decisions` step (`plexdb-rs`) writes `list_decision`, from
[`list_decisions.json`](#list-decisions-json), as the sweep step after `fold-name-decisions`. Only
`harvest-mdblist` (MDBList URLs) and `harvest-letterboxd-lists` (Letterboxd URLs) act on it and write
`list_attempt`, each ignoring the other's lists:

- `excluded` — every stored list with that URL is wiped (entries, memberships, row) whatever its
  provenance, and the list is never fetched again, whether it comes from the feed or was added.
- `added` — the URL is fetched even when the feed does not carry it, with provenance `added`. A list
  that is also in the feed is fetched once, as `added`.
- `refetch` — ignores the staleness window for one fetch: it is pending while the list's
  `observed_at` is before the decision's `decided_at`, and the fetch moves `observed_at` past it.
- `retry` — clears the failure count of a list whose last attempt is before the decision's
  `decided_at`, then fetches it.
- `removed` — drops a stored list a person added and forgets its failures. On a feed list it does
  nothing: the feed names it again at the next harvest, and `excluded` is the decision that keeps it
  out.

A fetch that fails because MDBList answered something other than the list (a 404 for a URL that
names no list, a 5xx, a body that is not JSON) adds one to the list's `attempts` and the harvest goes
on to the next list. After 3 failed fetches in a row the harvest leaves the list alone until a
`retry` decision. A failure that says nothing about one list (the daily quota spent, a refused key,
no answer at all) ends the run instead and is recorded against no list. `plexdb check` and the list
table report a list in a failed state, with the reason.

### Lists found by search

`harvest-mdblist-search` (sweep step 62, best-effort, needs `MDBLIST_API_KEY`) searches outward from
what the household watched. Each watched movie, and each show with a watched episode, is a seed,
searched by title through MDBList's `/lists/search` (one request, matching list *names* only: no
endpoint answers which lists contain a title). Every list a search returns is a candidate. A candidate
is fetched like any MDBList list and kept as `provenance = 'search'` only when it holds at least
`MDBLIST_SEARCH_MIN_TITLES` (default 5) library titles; `seed_count` is how many of those are watched.
A fetched candidate holding fewer is written nowhere and is not fetched again until it is stale.

A run asks at most `MDBLIST_SEARCH_MAX_SEEDS` seeds (default 25, most-watched first) and fetches at most
`MDBLIST_SEARCH_MAX_LISTS` candidates (default 10, those surfaced by the most seeds first), so a first
pass spreads over several sweeps. A seed is asked again only after `MDBLIST_SEARCH_STALE_DAYS` (default
45). Seed cursors, the lists each seed surfaced (`key = hit:<url>`) and rejected candidates
(`key = rejected:<url>`) are `enrichment_cursor` rows under namespace `list_search`, source `mdblist`
(bookkeeping, ADR-0013). Decisions steer it as they do `harvest-mdblist`: an excluded list is never
fetched, a refetch ignores staleness once, three failed fetches stop a list until a retry. A list
the feed or a person already placed keeps its provenance.

A name match is a lead, not evidence: short titles ("FROM", "24", "House") surface lists named for
something else, and the library-title threshold is the only filter. Exclude the noise from the Lists tab.
The migration is not involved: `provenance` and `seed_count` exist since v21.

### Letterboxd lists

`harvest-letterboxd-lists` (sweep step 61, keyless, best-effort) fetches only the Letterboxd lists a
person added, and the Letterboxd lists already stored; Letterboxd has no list feed. A list is
`collection_id = letterboxd:<user>/<list>`, `source = 'letterboxd'`, `url` its canonical URL, `likes`
`NULL`, `size` the count the list's description states. It reads `/<user>/list/<list>/` and each
`/page/N/` (100 entries a page), then every entry's film page, whose `<body>` carries the TMDB id and
`data-tmdb-type`: `movie` stays `movie`, `tv` becomes `show`, and the entry is stored as
`('tmdb', <id>, <kind>)`. A film Letterboxd has not matched to TMDB is stored as
`('letterboxd', <slug>, 'movie')` and never resolves to a library title. A film shared between
lists is read once per run. The staleness window is `LETTERBOXD_LISTS_STALE_DAYS` (default 45).

A fetch that fails writes nothing and adds one to the list's `attempts`: a Cloudflare challenge
(403), a page without the `list-page` body class and `title-1` heading, a film page that does not
load, fewer entries read than the description states, or a list over 2,000 entries. The stored list,
if any, stays as it was.

The migration only adds, so `reader_shape` stays 10.

### `list_decisions.json`

A decision reaches `list_decision` only through this file, for the same reason as
[`merge_decisions.json`](#merge-decisions-json), and it sits in the same directory. It is a JSON
list:

```json
[
  {"url": "https://mdblist.com/lists/pierce/horror-picks", "decision": "added",
   "decided_at": "2026-10-15T12:00:00+00:00"},
  {"url": "https://mdblist.com/lists/lina/top-watched", "decision": "excluded",
   "decided_at": "2026-10-15T12:05:00+00:00"}
]
```

`url` is any spelling of an MDBList list URL (`https://mdblist.com/lists/<user>/<list>`) or a Letterboxd
list URL (`https://letterboxd.com/<user>/list/<list>/`); the store keys on its canonical form,
`https://letterboxd.com/<user>/list/<list>` for Letterboxd. `decision` is
`added`, `excluded`, `refetch`, `retry` or `removed`; `decided_at` is a UTC time. Entries apply in
list order, so the last entry for a list wins, and a write keeps one entry per list. A file with a
URL that is neither is refused whole.

Plex DB-EX writes the file with `POST /api/list-decisions` (`{url, decision}`; `added` and `excluded`
take any MDBList or Letterboxd list URL, the other three need a list the store, its decisions or its failures
already name, else 404) and lays it over the list table, so a decision shows at once with a dashed
outline and a badge (`Waiting for sweep`, `Excluded · next sweep removes it`) until the sweep acts.

## Version 23 — the files and tracks Plex lists for each title

```
media_part    part_id INTEGER PK, item_id TEXT NOT NULL → items, rating_key TEXT NOT NULL, file TEXT NOT NULL,
              size INTEGER, container TEXT, video_codec TEXT, audio_codec TEXT, height INTEGER,
              bitrate INTEGER, duration_ms INTEGER, plex_updated_at INTEGER, fetched_at TEXT NOT NULL
media_stream  part_id INTEGER → media_part, idx INTEGER, kind TEXT NOT NULL, codec TEXT, lang TEXT,
              forced INTEGER NOT NULL, title TEXT, PK (part_id, idx)
```

One `media_part` row per file Plex lists for a movie or an episode, keyed by Plex's own part id. A
show has none. `item_id` is the title; `rating_key` is the Plex record the part was read from, so a
title Plex lists twice (two rating keys, one `item_id`) keeps both records' parts apart.
`container`, `video_codec`, `audio_codec`, `height`, `bitrate` and `duration_ms` are Plex's own
values for the file's media, and `file` is the path as Plex reports it. `plex_updated_at` is the
record's Plex `updatedAt` (epoch seconds) when it was read; `fetched_at` is UTC.

`media_stream` holds the tracks of one part. `kind` is `video`, `audio` or `subtitle`; `idx` is
Plex's own stream index within the part; `lang` is Plex's `languageCode` (three letters, e.g. `eng`),
NULL for an untagged track; `forced` is 1 for a forced subtitle track; `title` is Plex's display
title for the track. Deleting a part deletes its streams.

**Refresh rule.** Only `plexdb media-walk` writes both tables, as the sweep step after `walk`. It
reads the section listings `walk` reads, which already carry each title's `updatedAt`, and requests
`/library/metadata/<ratingKey>` (the only response with the tracks) for a record only when its
`updatedAt` differs from the one stored with its parts, or when it has no parts stored. A second
run over an unchanged library makes no metadata request. A fetch replaces the whole set of parts and
streams stored for that rating key, so a part Plex stopped listing is dropped and a track is never
appended twice. A record whose listing now names no file loses its parts without a request. Each
record commits on its own, so an interrupted run keeps what it fetched. Neither table is read by
`plexdb-reader`; `READER_SHAPE` stays.

Plex DB-EX's Query tab draws "Tracks per language" as a bar panel on the seeded Library health
dashboard (see `explore-panels.json` below).

## Version 24 — the verdict of checking each file

```
media_check   part_id INTEGER → media_part, kind TEXT NOT NULL ('header' | 'decode'),
              checked_at TEXT NOT NULL, ok INTEGER NOT NULL (0 | 1), error TEXT,
              PK (part_id, kind)
```

One row per part and kind of check; a re-check replaces the row. `ok` is 1 when the file passed and
`error` is then NULL; `ok` is 0 with `error` naming every rule the file broke. `checked_at` is UTC.
Deleting a part deletes its checks.

`header` is written by `plexdb check-files`, the sweep step after `media-walk`. It runs ffprobe over
the file (read from `PLEXDB_MEDIA_DIR`, the way the frame harvester reads it; ffprobe is named by
`PLEXDB_FFPROBE`, default `ffprobe`) and fails the file when any of these breaks:

- it does not parse: ffprobe exits non-zero or prints no report. `error` reads
  `does not parse: ` and ffprobe's last stderr line, without the path.
- it is empty on disk: `file is empty`.
- it has no video stream, or no audio stream.
- its duration is more than 2% from `media_part.duration_ms`, or ffprobe reports none while Plex
  does. A part with no Plex duration skips this rule, and so does one of several parts under the
  same `rating_key`, because Plex then gives the whole title's duration.

`decode` is written by the second half of `plexdb check-files`: ffmpeg decodes every frame of the
file (`-v error -f null`) and the file fails when ffmpeg prints anything, `error` then holding its
output (at most five lines, the path shown as `<file>`; `moov atom not found` for a file cut short). A run
decodes at most `PLEXDB_DECODE_BATCH` parts (default 50, 0 turns the pass off): parts with no
`decode` row first, then the one whose row is oldest. A re-decode replaces the row, so the library
cycles through the batch. A decode that runs past its six-hour limit writes `ok` 0 with `error`
`ffmpeg timed out`, so the part moves to the back of the order and gets a full decode again on a
later night. That row means a slow mount, not a damaged file: the seeded damaged-files panel
leaves it out, and `check-files` counts it as `decode_timed_out`, not `decode_failed`. A part the run could not decode
(not on the mount, ffmpeg missing) gets no row.

**Refresh rule.** `check-files` probes only a part with no `header` row. `media-walk` replaces a
changed record's parts whole, so a part that is new, or that Plex re-read because its size or
`updatedAt` changed, has no row and is probed; an unchanged part is not. A part the run could not
judge (its file is not on the media mount, or ffprobe is missing or ran past its time limit) gets no
row, so the next run tries it again. Neither `plexdb-reader` nor `READER_SHAPE` reads the table.

Plex DB-EX's seeded Library health dashboard draws "Damaged or rule-breaking files" as a line panel:
every check in `media_check` and `extra_check` with `ok = 0` except a timed-out decode, with the title, the file (an extra's path) and the error, newest first. "Decode progress"
is a gauge panel over one row: `parts_decoded`, `parts_total` and `oldest_decode` (the oldest
`checked_at` of a `decode` row).

### `explore-panels.json` and `panel-history.json`

Neither file is in `plexdb.db` ([ADR-0029](./adr/0029-a-dashboard-panel-is-a-persons-saved-query-and-its-nightly-value-lives-beside-the-store.md)).
Both sit in the directory Plex DB-EX's other files use (`PLEXDB_EXPLORE_SAVED_PATH`'s directory,
else beside the snapshot, else beside the store).

`explore-panels.json` is `{"dashboards": [{"id", "name", "panels": [Panel]}]}`. A Panel has text
`id`, `title`, `sql` and `chart`; `value`, either `rows` or `column:<name>`; `width` 1 to 4; and
`height`, `short` or `tall`. `chart` is `line`, `stat`, `gauge`, `bar`, `pie`, `table` or `heatmap`. It may also carry `total`, `label`, `number`, `unit`, `x` and `y`, which the
dashboard reads and the sweep ignores. A file that is not valid JSON or breaks this shape is
refused whole; so is an unknown `chart`, a `gauge` panel without `total`, a `bar` or `pie` panel
without `label` and `number`, and a `heatmap` panel without `x`, `y` and `number`. A missing file is created with the Library health dashboard, the first time the
explorer's `/api/dashboards` or the sweep's `record-panels` reads it: five panels, in this order.

| Panel | `chart` | `value` | Other settings | `width` |
|---|---|---|---|---|
| Damaged or rule-breaking files | `line` | `rows` | `unit` `files` | 2 |
| English original, no English subtitle | `line` | `rows` | `unit` `titles` | 2 |
| Decode progress | `gauge` | `column:parts_decoded` | `total` `parts_total`, `unit` `parts decoded in full` | 1 |
| Tracks per language | `bar` | `rows` | `label` `lang`, `number` `tracks`, `unit` `audio and subtitle tracks` | 1 |
| Extras with more than one file | `table` | `rows` | `unit` `extras`; columns `item_id`, `title`, `library`, `files` | 2 |

A file that exists is never seeded again, even with a dashboard that holds no panels or a
`dashboards` list that is empty.

`GET /api/dashboards` returns `{"dashboards": [{"id", "name", "panels": [...]}]}`. Each panel
carries its stored fields plus `live`, `{columns, rows, truncated}` from running its SQL through the Query
tab's guarded `run_query` now or `{error}` when that fails, and `series`, the panel's entries in
`panel-history.json` under `series_key`, oldest night first. A dashboard's `panels` list is in
stored order.

`PUT /api/dashboards` takes `{"id"?, "name"}` and creates a dashboard (no `id`: a new uuid, no
panels, appended) or renames the one with that `id`; the name is trimmed text of 1 to 80
characters. `DELETE /api/dashboards/<id>` removes the dashboard and, from `panel-history.json`,
every series of each of its panels, answering `{"deleted", "panels", "series_dropped"}`; the last
remaining dashboard answers 400 and nothing changes. An unknown `id` answers 404.

`PUT /api/panels` takes `{"dashboard_id", "panel"}` and creates the panel (no `id`: a new uuid,
appended to the dashboard) or replaces the one with that `id` in place. It runs the panel's SQL once
through `run_query` first; a query that fails, or a `column:<name>` value the result lacks, answers
400 with the message and writes nothing. `chart` is one of `line`, `stat`, `gauge`, `bar`, `pie`,
`table`, `heatmap`; `pie` needs `label` and `number`, `heatmap` needs `x`, `y` and `number`. An
unknown dashboard or panel `id` answers 404. `POST /api/panels/move` takes `{"dashboard_id",
"panel_id", "to"}` and puts the panel at index `to` of its dashboard. `DELETE /api/panels/<id>`
removes the panel and every series in `panel-history.json` whose key starts with `<id>:`. Each write
replaces `explore-panels.json` by rename and refuses a file over 1 MiB.

`panel-history.json` is `{"series": {"<panel id>:<hash12>": [{"day", "value"} | {"day", "error"}]}}`,
oldest day first, one entry per UTC `day` (`YYYY-MM-DD`). `<hash12>` is the first 12 hex digits of
`sha256(sql + NUL + value)`, so editing a panel's SQL or `value` starts a new series.

`plexdb record-panels` (sweep step 23, best effort, right after `check-files`) runs every panel
through the same guards as the Query tab's `run_query` (read-only, an authorizer that allows reads only, 5 s, 500 rows). A `rows` panel records
`SELECT COUNT(*) FROM (<sql>)`; a `column:<name>` panel records that column of the first row. A
query that fails, a first row with no such column, no rows at all, and a cell that is not a number
(`column <name> is not a number`) each record `{day, error}`, and the other panels still run. A
second run on the same UTC day replaces that day's entry, except that a failed rerun never replaces a
recorded `value`. The step logs one line per panel: the
dashboard and panel id, the series key, the value or error, and the elapsed milliseconds.

## Version 25 — extras libraries

Every table is additive; `reader_shape` stays at 10.

```
extra_library  name TEXT PK, root TEXT NOT NULL, type TEXT NOT NULL, template TEXT, declared_at TEXT NOT NULL
extra_field    library TEXT → extra_library, name TEXT, kind TEXT NOT NULL ('text' | 'int' | 'year' | 'list'),
               required INTEGER NOT NULL (0 | 1), PK (library, name)
extra_item     item_id TEXT PK → items, library TEXT NOT NULL → extra_library, organized INTEGER NOT NULL (0 | 1),
               source_url TEXT, first_seen TEXT NOT NULL, organized_at TEXT
extra_file     path TEXT PK, item_id TEXT NOT NULL → extra_item, primary_file INTEGER NOT NULL (0 | 1),
               size INTEGER, mtime INTEGER, sha256 TEXT, height INTEGER, duration_ms INTEGER,
               first_seen TEXT NOT NULL, last_seen TEXT NOT NULL, missing_since TEXT
extra_merge    merged_item_id TEXT PK, kept_item_id TEXT NOT NULL → extra_item, score REAL NOT NULL,
               merged_at TEXT NOT NULL
extra_moved    move_id INTEGER PK, from_path TEXT NOT NULL, to_path TEXT NOT NULL, item_id TEXT NOT NULL,
               moved_at TEXT NOT NULL
extra_check    path TEXT → extra_file ON UPDATE CASCADE, kind TEXT NOT NULL ('header' | 'decode'), checked_at TEXT NOT NULL,
               ok INTEGER NOT NULL (0 | 1), error TEXT, PK (path, kind)
```

An extras library is a folder Plex does not index, declared by a person in `extras.json`
([ADR-0030](./adr/0030-an-extras-library-is-a-declared-folder-the-writer-walks-and-a-person-organizes)).
`extra_library` and `extra_field` hold the declaration as last folded: `root` is an absolute path
under `PLEX_SOURCE_ROOTS`, `type` is the declaration's own text stored as given, and `template`
names the library's fields in braces (`{artist}/{title}`) to lay out organized files under the
root — NULL puts them directly under it. No code names a library or a field; the Extras form, the
organize move, the scraper filter and the HTTP routes all read these two tables.

`extra_item` is one row per extra, each with an `items` row of the same `item_id`. Its
`items.type` is `extra`; its `items.title` is the file stem at the first walk, replaced by the
`title` field's value when the library declares one and it is set. `organized` is
0 for an extra in the queue, which no consumer route returns, and 1 for an organized extra,
wherever it sits and however it is named. `organized_at` is the UTC time a Save set it, NULL for an
extra the first walk of an empty library marked organized. `source_url` is optional on every extra
and is what scrapers match on.

An extra has an `fs:` id and no `plex_items`, `plays` or `enrichment` rows. A reader that means the titles Plex lists therefore filters `items.type` to `movie`, `show` or `episode`, or joins `plex_items`, `plays` or `enrichment`; `plexdb check`'s `fs: identities` count and `repair-fs-identities` leave out every `extra_item` row.

`extra_file` is one row per file. An item has exactly one `primary_file = 1` row, plus one per
exact copy or near duplicate folded into it. `sha256` is of the whole file; `height` describes
its video, NULL until known. `duration_ms` is the length `check-files`' `header` probe read
(ffprobe's `format.duration`), written pass or fail, and NULL until that probe has run or when it
reported none; `extras-walk` clears it with the checks when the file's bytes change.
`missing_since` is the UTC time a walk first
did not find the file, cleared when it returns. `extra_merge` records each near duplicate folded
into another item with the Frame-index similarity that folded it (`extras-near`, below): the folded item's files move to the kept item as non-primary files and its `items` and `extra_item` rows are deleted. A Split gives the file its own item back under the same `fs:` id and deletes the row. `extra_moved` is one row per rename an organize made;
`plexdb extras undo <move_id>` reverses one. `extra_check` holds `check-files`' verdicts with
`media_check`'s meaning, keyed by path. `check-files` judges every `extra_file` with a video
extension (mkv, mp4, m4v, mov, avi, wmv, flv, webm, mpg, mpeg, ts, m2ts, mts, vob, ogv, 3gp, divx) whose
`missing_since` is NULL the way it judges a part: the path is read as it stands (an extras root sits
under `PLEX_SOURCE_ROOTS` on this process's own mount, so nothing maps it), a file with no `header`
row is probed, and `decode` runs over `PLEXDB_DECODE_BATCH` extras, counted apart from the parts'
batch. An extra is never held to the 2% duration rule; its probe records the length instead. A
moved file keeps its checks
(`ON UPDATE CASCADE`); `extras-walk` deletes a path's checks when it re-reads the file because its
size or mtime changed, so the new bytes are judged by the next night's `check-files` (it runs before
`extras-walk` in a sweep). Extras are checked even where `PLEXDB_MEDIA_DIR` is unset. A file the run could not judge gets no row.

**Extras in the Frame index.** `harvest-frames` indexes an extra from its primary `extra_file` row,
read at `PLEXDB_MEDIA_DIR` plus that path, with `frame_index_state.part_id` NULL. It takes an extra
still in the queue (`organized = 0`) and never indexed before anything queued, and an organized extra
never indexed after the Plex titles that were never indexed. An extra whose primary file is missing is skipped. Plex DB-EX's frame and clip routes name an extra's part
`0` and cut from `extra_file`.

**`extras-near`** runs in every `extras-tick`, after the walk. It compares the vectors of each extra
whose `frame_index_state.indexed_at` differs from the one recorded in `enrichment_cursor`
(`namespace` `extras`, `source` `near`, `key` `compared`, `fetched_at` = that `indexed_at`) with
every other indexed extra of its library. Two items are scored only when their last-frame times
differ by at most 2 s or 5 %, whichever is larger, and their mean vectors have a cosine of at least
0.9. The score is the lower of the two directions of: the mean, over one item's frames, of the best
cosine against the other's frames. A score of `PLEXDB_EXTRAS_NEAR` (default 0.97) or more folds
the later item (organized before unorganized, then earlier `first_seen`, then `item_id` decide
which is kept) into the other as above, and removes the folded item's rows from `frames.db`
(skipped while a harvester runs, finished at the next tick). A Split deletes the `extra_merge` row and writes an `enrichment_cursor` row
with `key` `split`, which stops any later pass from folding that item again; the harvester then
indexes it again.

An extra's field values live in `enrichment` under namespace `extra`, keyed by field name, with
`source` naming who said it: `path` for a filename parser, the scraper's name, or `person`. A
proposal never overwrites a `person` value. Hand tags are `keywords` rows with source `person`.

**Identity.** A new file's `item_id` is `fs:<fnv1a>` of its canonical path where the walk first
saw it. A new path whose SHA-256 matches a known file takes that file's id, so a move keeps the id
and a copy joins the item.

### The extras tick

```
fold-extras → extras-walk → fold-extra-decisions → extras-organize → scrapers
```

`plexdb schedule` runs these five as the store's only writer (`plexdb-rs extras-tick`, which
takes the writer lock exclusive without waiting and exits 75 while a sweep holds it) every `PLEXDB_EXTRAS_EVERY` minutes
(default 10) and within a minute of `extra_decisions.json` changing; the nightly sweep runs them
too, best-effort, after `walk` and before `prune-frames`.

- `fold-extras` reads `extras.json` and writes `extra_library` and `extra_field`. It refuses the
  whole file, keeping the stored declaration, when a name repeats, a kind is unknown, a template
  names an undeclared field, or a root is not a directory under `PLEX_SOURCE_ROOTS`.
- `extras-walk` lists files under each root by content, not extension: every regular file, but not
  a symlink or a name that starts with a dot. A file whose size and mtime match its row gets
  `last_seen` stamped; otherwise the walk hashes the whole file. The first walk of a library with
  no extras sets `organized = 1` on everything it finds, so a library whose first walk found an
  empty folder is still on its first walk when files appear; later files start at 0. A library
  whose root is not a directory is skipped whole, so an unmounted share marks nothing missing.
  An item's `primary_file` is its best file: one on disk before a missing one, then the greatest
  height, then the largest size, then the lowest path.
  Filename parsers fill `source_url` and proposals, scrapers with `auto = true` run, and a file no
  longer found gets `missing_since`.
- `fold-extra-decisions` applies `extra_decisions.json`, a JSON list of entries with a `decision`, a
  `decided_at` (ISO 8601) and the text fields the decision names; a newer entry on the same subject
  replaces the older, and a fold applies the whole file each time without changing a row twice.
  The whole file is checked first; an entry the declaration refuses is reported and the rest apply.
  - `set` (`item_id`, `field`, `value`) writes a `person` row in `enrichment` namespace `extra`
    (`fetched_at` is the decision's `decided_at`, `rank` the position in a list). The field must be
    declared in `extra_field`, or be `source_url`, which sets `extra_item.source_url`. `int` takes a
    whole number, `year` four digits, `list` values separated by `;`. An empty value clears the
    person's rows for the field. Setting `title` also replaces `items.title`.
  - `tag` (`item_id`, `tag`) adds the tag to the item's `keyword_surfaces` rows with source `person`
    and rederives its `keywords` rows through the same writer the keyword sources use.
  - `delete` (`path`) removes the file from the share and its `extra_file` row; it is refused for an
    item's `primary_file = 1` row, so an item always keeps one file.
  - `split` (`merged_item_id`) gives the merged item its own `items` and `extra_item` rows back,
    moves the file whose path hashes to that id (`fs:<fnv1a>` of the canonical path) out of the kept
    item, and deletes the `extra_merge` row. It is refused when no file of the kept item hashes to
    the id.
  - `organize` (`item_id`) is left for `extras-organize`.
  - `fetch` (`item_id`) is left for the tick's scraper step.
- `extras-organize` acts on each `organize` decision whose item has no `organized_at` or one older
  than the decision's `decided_at`: it refuses while a required field is empty, or a field the
  template names has no value (a person's value wins, a list joins with `, `); the target is
  root/template(fields) plus the original extension, with `/` and control characters in a value
  replaced by `-`, and a library with no template keeps the file name under the root. Only the
  primary file moves. A target holding the same SHA-256 deletes the duplicate and the item takes the
  file that was there; any other file at the target leaves the extra unorganized and reports
  "target taken"; otherwise it renames the file, writes `extra_moved`, updates `extra_file.path`,
  keeps the id and sets `organized = 1` and `organized_at`. Emptied folders stay.
  `plexdb extras organize --dry-run [<item_id>...]` prints the moves for the pending decisions (or
  the named items) and changes nothing. `plexdb extras undo <move_id>` moves the file back, puts the
  extra back in the queue with `organized_at` set to the undo time (so the decision that made the
  move is not applied again) and deletes the `extra_moved` row.

`plexdb extras set <item_id> <field> <value>`, `plexdb extras tag <item_id> <tag>` and
`plexdb extras organize <item_id>...` check the request against the store read-only and append one
entry to `extra_decisions.json` (beside the other decisions files); `organize` refuses an item the
plan refuses. The next tick applies them.

`plexdb extras status` prints, per library: files (not missing), items, in queue, organized,
missing files, and items with more than one file; the frames indexed and checks failed columns
arrive with the steps that write them. `extras.json` is a JSON list with one object per library:
`name`, `root`, `type`, `fields` (each `name`, `kind`, optional `required`), an optional
`template` and optional `parsers`. A library that is no longer declared while it holds extras
refuses the whole file.

## Version 26 — filename parsers

```
extra_library  parsers TEXT   -- the library's parsers as JSON text, NULL for none
```

Additive; `reader_shape` stays at 10. `parsers` holds what `fold-extras` validated, as
`[{"match": <regex>, "set": {<field>: <template>}}]`.

**`source_url`.** Every extra has an optional `extra_item.source_url`: where the file came from.
Nothing assumes one exists or that it is a particular site. It is NULL until a parser, a scraper
or a person sets it.

**Parsers.** A library's `parsers` list holds rules. A rule's `match` is a regex (Rust `regex`
syntax) with named groups, run on the file stem (the name without its last extension). Its `set`
maps a field name, or `source_url`, to a template whose `{group}` names fill from the match:

```json
"parsers": [
  {"match": "^(?P<id>[A-Za-z0-9_-]{11})(\\.f\\d+)?$",
   "set": {"source_url": "https://www.youtube.com/watch?v={id}"}}
]
```

That rule is the Music Videos entry's default. No code names YouTube; it is configuration.

`fold-extras` refuses the whole file, keeping the stored declaration, when `parsers` is not a
list, a rule has no text `match` or no non-empty `set`, a `match` does not compile, a `set` key is
neither a field the library declares nor `source_url`, or a template names a `{group}` its
`match` lacks.

`extras-walk` runs the rules once, when it makes a new item, on that file's stem. Every matching
rule proposes its values; for a key two rules both set, the one listed first wins; a template
naming a group that did not take part in the match proposes nothing. `source_url` is written only
while it is NULL. A field value goes to `enrichment` as namespace `extra`, source `path`, and only
when the item has no value for that field yet; a `title` also replaces the `items.title` the walk
made from the stem. A value a person set is never replaced, and a rescan, a move or a changed file
makes no new item, so it proposes nothing. Parsers and scrapers do not know each other:
`source_url` is the only link between them.

## Version 27 — scraper results

```
extra_scrape   item_id TEXT → extra_item ON DELETE CASCADE, scraper TEXT NOT NULL, url TEXT NOT NULL,
               ran_at TEXT NOT NULL, ok INTEGER NOT NULL (0 | 1), attempts INTEGER NOT NULL, error TEXT,
               answered TEXT, PK (item_id, scraper)
```

Additive; `reader_shape` stays at 10. One row is the last run of one scraper on one extra.

**Scrapers.** A scraper is a subfolder of `scrapers/` beside `extras.json` (the same directory
`PLEXDB_EXPLORE_SAVED_PATH` names), holding an executable and a `scraper.toml`: `match` (a list of
regexes, any one matching `source_url`), `run` (a file in that folder), optional `auto` (default
`false`), `timeout` (seconds per attempt, default 30) and `retries` (extra attempts after a
failure, default 2). A folder named `person`, `path` or `keywords` (sources a scraper must not write as), or whose `scraper.toml` cannot be read, or whose regex does not
compile, is listed with why and never runs. The executable is started with the URL as `argv[1]`,
an empty environment but `PATH`, and the scraper's folder as its directory, and prints one flat
JSON object. A scraper only reads metadata: nothing downloads media.

The store keeps the keys of that object that the item's library declares in `extra_field`, plus
`tags`; any other key is dropped and named in the tick's output. A key the object leaves out
changes nothing. A value is checked as `plexdb extras set` checks it (`int`, `year`, a `list`
split on `;` or given as a JSON list); a value that fails the check fails the run. Kept values go
to `enrichment` namespace `extra` with `source` the scraper's name, replacing only that scraper's
rows for the keys it printed, so a `person` value and a `path` value stay and two scrapers that
disagree each keep their own. `tags` become `keywords` rows with the scraper's name as source.
`items.title` is never changed by a scraper.

The first time the tick finds no `scrapers/` folder it
copies in the shipped `youtube` scraper, a stdlib-only Python script that asks YouTube's oEmbed
endpoint for the video's title and channel, drops "(Official Video)"-style tags from the title,
and prints `title`, `artist` (the text before " - ") and `featured` (after "ft."/"feat."). A person
may edit or delete it; it is not copied again while the folder exists. Its `auto` is `true`.

**When scrapers run.** The last step of `extras-tick`, with no writer lock held while they run:
- `auto = true` scrapers run once on each queued item (`organized = 0`) whose `source_url` matches
  and has no `extra_scrape` row for the scraper on that URL (a failed run counts; only a fetch
  repeats it);
- every matching scraper, `auto` or not, runs for an item a `fetch` decision names (`plexdb extras
  fetch <item_id>`, which the Extras tab's "Fetch metadata" appends to `extra_decisions.json`)
  unless its `extra_scrape.answered` already holds that decision's `decided_at`, which a run
  answering a fetch records.

A tick makes at most 50 runs; the rest are owed next tick. The shipped scraper needs `python3` on
`PATH`, which the image has; elsewhere a missing interpreter shows as the run's error. The results
are stored under the writer lock afterwards; a tick that cannot get the lock drops
them and the runs are owed again at the next tick. A failure writes `ok = 0` with `error` and the
`attempts` made, and leaves earlier proposals as they were. `GET /api/extras/scrapers` and
`plexdb extras scrapers` list each scraper with its regexes, `auto`, whether it is executable, its
run counts and its last result; `POST /api/extras/fields` carries each item's `scrapes`.

## Version 28 — audio facts

```
audio_facts          file_hash TEXT PRIMARY KEY, facts TEXT NOT NULL, analyzed_at TEXT NOT NULL
audio_part           part_id INTEGER PRIMARY KEY, item_id TEXT NOT NULL, file_hash TEXT NOT NULL
                     (index on item_id)
audio_harvest_state  part_id INTEGER PRIMARY KEY, item_id TEXT NOT NULL, size INTEGER, file_hash TEXT,
                     outcome TEXT NOT NULL (done | failed | unreachable | excluded), error TEXT,
                     attempts INTEGER NOT NULL, next_try_at TEXT, updated_at TEXT NOT NULL
```

Additive at version 28; version 29 then bumped `reader_shape` to 29 because the reader reads these tables. Written by `plexdb harvest-audio`, the only writer of all three. Extras have their own pair of tables at [version 30](#version-30-audio-facts-for-extras).

- **`audio_facts`** is what the analyzer (`tools/audio-analyze.py`, installed as
  `plexdb-audio-analyze`) printed for one file's content: its JSON object, verbatim, keyed by the
  file hash (SHA-256 of the part's size, modification time and first MiB, the hash the Frame
  harvester uses). Plex parts and extras share it. The keys are `bpm`, `beat_grid`, `downbeat_phase`, `landing_bar`,
  `landing_bar_s`, `key`, `scale`, `camelot`, `key_strength`, `beat_confidence`, `bar_energy` and
  `rms_mean`; a value the file cannot give is `null`. A hash is analyzed once, however many parts
  or paths carry that content.
- **`plexdb import-audio-facts <catalog.db> [--dry-run]`** seeds `audio_facts` from etv-station's
  `entry_audio` table, so `harvest-audio` finds facts for a file's hash and records its part done
  without decoding it. It opens the catalog read-only, maps each row's `source_path` with
  `PLEXDB_MEDIA_DIR` and `PLEX_SOURCE_ROOTS`, hashes the file as above at the size `harvest-audio` will use (the store's `media_part.size` or `extra_file.size` for that path, NULL as 0, once per distinct size; the file's own length only when the store has no row for the path, counted as "no store row"), stops with a non-zero exit and writes nothing when `PLEXDB_MEDIA_DIR` is unreadable, and inserts the facts text as
  the station wrote it (checked to be a JSON object) with the row's `analyzed_at`; a hash that already
  has facts is left alone, and of two rows with one hash the first by `entry_id` wins. All hashing
  finishes before the first write, and writes go in transactions of 500 rows. It prints one line with
  the counts (rows read, imported, already present, duplicate hash, unmapped path, unreadable file,
  facts not a JSON object); `--dry-run` prints the same with "would import" and writes nothing. It
  exits 0 when it ran, even with unreadable files, and non-zero for a missing setting, a bad command
  line or a catalog with no `entry_audio` table. It is a command, not a sweep step.
- **`audio_part`** says which analyzed content a Plex media part has, written when the part's
  outcome is `done`. It has no foreign key to `media_part`: media-walk deletes and re-inserts a
  record's parts, and a cascade would wipe these rows. A reader joins on `part_id` or `item_id`:
  `plexdb-reader`'s `Reader::audio_facts_for(item_id)` returns an item's parsed facts object or `None`,
  and `audio_facts_for_many(ids)` a map of only the items that have facts. Both go through
  `media_part` joined to `audio_part` joined to `audio_facts`, so a part Plex no longer lists is never read, and the
  highest `part_id` wins when several parts are analyzed. A stored row that is not valid JSON is a
  `ReaderError::AudioFacts` naming the item.
- **`audio_harvest_state`** is the harvester's bookkeeping, one row per media part it has looked
  at, and never a fact about a title (ADR-0013). `size` is the part's `media_part.size` when the
  row was written.

**Outcomes.** `done`: facts stored. `failed`: the analyzer exited non-zero or printed something
that is not a JSON object; `error` holds its stderr tail, and the part is not tried again while
`media_part.size` is unchanged. `unreachable`: the file could not be read; retried when
`next_try_at` passes, an hour after the first attempt and doubling to 24 hours. `excluded`: the
part's `duration_ms` is `NULL` or over 30 minutes (the analyzer decodes the whole track into
memory); decided without opening the file and re-evaluated only when the size changes.

**Config.** Off unless `PLEXDB_AUDIO_LIBRARIES` names libraries: comma-separated, in the order
to work them, each a Plex section **title** (`Movies`) or an `extra_library.name` (`Music
Videos`); a repeated name keeps its first position, and a name that is both resolves to the
section. With it unset `plexdb harvest-audio` exits 78 and analyzes nothing. The store keeps no
section titles, so each run makes one Plex `/library/sections` call to turn titles into
`plex_items.section_id`; a failed call fails the run (Plex is the one required dependency). A name
that matches neither a section title nor an extras library is reported and skipped, the rest
still run: in the run's report line (`unknown library X: not a Plex section title or an extras
library; skipped`) and in `plexdb audio status`. A Plex section must be a movie or show library:
media-walk lists parts for those only, so a music or photo section has no `media_part` rows and
the run report and `audio status` flag it (`parts: 0`, "no media_part rows — only movie and show
sections are walked").
`PLEXDB_AUDIO_ANALYZER` is the analyzer program (default `plexdb-audio-analyze` on `PATH`), run as
`<analyzer> <file>`: one JSON object on stdout and exit 0. `PLEXDB_MEDIA_DIR` and
`PLEX_SOURCE_ROOTS` map Plex's path to a local one, as for `harvest-frames`. `PLEXDB_AUDIO_TIMEOUT`
is the seconds one analysis may run (default 900); past it the analyzer and anything it started are
killed and the part is `failed` with "analyzer timed out after Ns". `PLEXDB_AUDIO_EVERY`
is the minutes between runs `plexdb schedule` starts (default 60, `0` off).

**A run.** The run works library by library in list order. Inside a library, files never tried come
before due retries; Plex parts go by `part_id`, extras by `extra_item.first_seen, item_id`. A file
with a terminal state (`done`, `failed`, `excluded`) and an unchanged size is skipped without being
hashed, so a steady-state run reads one query. A file whose hash already has `audio_facts` gets its
content row and `done` with no analysis. If the media root
itself fails `stat`, the run stops with `blocked: media root <path> unreadable: <error>` (exit 1)
and the file in hand is not marked `unreachable`. A path under no `PLEX_SOURCE_ROOTS` root (or one leaving the media dir) is a
configuration error and stops the run the same way, with `blocked: <path> is under none of
PLEX_SOURCE_ROOTS …` and nothing recorded for it. A file leaving `done` (failed, excluded,
unreachable) loses its `audio_part` or `audio_extra` row, so no row points at a file's old facts. The analyzer runs one file at a time under
`SCHED_IDLE`, the idle I/O class and nice 19 on Linux (nice 19 elsewhere), with
`OMP_NUM_THREADS`, `OPENBLAS_NUM_THREADS`, `MKL_NUM_THREADS` and `NUMBA_NUM_THREADS` set to 1.
Analysis holds no store lock: each result is written in its own short transaction. A run lock
`audio-harvest.lock` beside the store makes a second run exit 75 ("another audio harvest is
running").

**`plexdb audio status`** prints JSON: `enabled`, `status` (`on`, or `off: PLEXDB_AUDIO_LIBRARIES is
not set`), `running`, `libraries`, `unknown` and, when Plex could not answer, `plex_error`.
`libraries` has one entry per resolved library in list order: `library` (the name), `kind`
(`section`, with its `section_id`, or `extras`), `parts` (every file of the library),
`done`, `pending`, `failed`, `unreachable` and `excluded`, and a `note` when `parts` is 0.
`pending` is a file with no terminal state or a due retry; `unreachable` counts files still
waiting for their retry. `unknown` lists the listed names that matched nothing. Example:

```json
{
  "enabled": true,
  "status": "on",
  "running": false,
  "libraries": [
    {"library": "Music Videos", "kind": "extras", "parts": 412, "done": 380, "pending": 20, "failed": 2, "unreachable": 0, "excluded": 10},
    {"library": "Movies", "kind": "section", "section_id": "1", "parts": 2100, "done": 0, "pending": 2100, "failed": 0, "unreachable": 0, "excluded": 0}
  ],
  "unknown": ["Concerts"]
}
```

## Version 30 — audio facts for extras

```
audio_extra        path TEXT PRIMARY KEY REFERENCES extra_file(path) ON UPDATE CASCADE ON DELETE CASCADE,
                   item_id TEXT NOT NULL, file_hash TEXT NOT NULL      (index on item_id)
audio_extra_state  path TEXT PRIMARY KEY REFERENCES extra_file(path) ON UPDATE CASCADE ON DELETE CASCADE,
                   item_id TEXT NOT NULL, size INTEGER, file_hash TEXT,
                   outcome TEXT NOT NULL (done | failed | unreachable | excluded), error TEXT,
                   attempts INTEGER NOT NULL, next_try_at TEXT, updated_at TEXT NOT NULL
```

`reader_shape` is 30. An extra has no Plex media part, so `plexdb harvest-audio` keeps its facts
here: `audio_extra` is `audio_part` for an extra file, and `audio_extra_state` is
`audio_harvest_state` for one; both point into the shared `audio_facts` by `file_hash`. Both are
keyed by `extra_file.path` with `ON UPDATE CASCADE ON DELETE CASCADE`, the way `extra_check` is:
extras-organize and extras-walk rename a moved file's row in place, so its facts follow the move
with no re-analysis, and deleting the file's row deletes them. (Plex parts are keyed by `part_id`
without a foreign key because media-walk deletes and re-inserts a record's parts.) `item_id` is a
copy for convenience, with no foreign key; a reader resolves the item through `extra_file`.

The candidate is an item's primary `extra_file` row with `missing_since IS NULL`, size from
`extra_file.size`, read under `PLEXDB_MEDIA_DIR` through the same path mapping as the Frame
harvester. An extra `check-files` has not probed yet has no `extra_file.duration_ms`, so it is
probed with `ffprobe` (`PLEXDB_FFPROBE`) once its file is reachable: a duration over 30 minutes,
or none, is `excluded`; a probe error is `failed`. This probe never writes `duration_ms`;
`check-files` does. A recorded duration is used as it
is, as for a Plex part.

`plexdb-reader`'s `audio_facts_for(item_id)` and `audio_facts_for_many(ids)` also resolve an extra:
its primary `extra_file` row (not missing) joined to `audio_extra` joined to `audio_facts`.

## Version 31 — an extra's length from its header probe

No table or column, and `reader_shape` stays 30. `check-files` now writes the duration its
`header` probe reads into `extra_file.duration_ms`. The migration deletes the `header` verdict of
every `extra_file` row whose `duration_ms` is NULL, so the next `check-files` probes each such file
once and records both. An extra's `changed_at` in `/api/extras/items` includes its primary file's
`header` probe time, so a reader holding a cursor sees the new length.

## The original language of a title

`enrich-tmdb-language` writes one `enrichment` row per movie and show carrying a `tmdb` external id:
`namespace = 'tmdb'`, `source = 'tmdb'`, `key = 'original_language'`, `value` TMDB's ISO 639-1 code
exactly as sent (`en`, `ja`), `rank` NULL. No schema change. An episode has no row of its own; its
language is its show's, reached through `items.show_item_id`. A title TMDB names no language for
(unknown id, or a details body without one) gets a cursor and no row.

**Refresh rule.** Only this command writes the rows. A title is fetched once and again only when its
`enrichment_cursor` row (namespace `tmdb`, source `tmdb`, key `fetched`) is older than
`TMDB_LANGUAGE_STALE_DAYS` (default 45 days); a title inside that window is not asked of TMDB at all.
A fetch replaces the title's `original_language` rows and moves its cursor in one transaction.
`--rewipe` deletes those rows and cursors and nothing else under `tmdb`. It runs as sweep step 51,
beside `enrich-tmdb-keywords`, and needs `TMDB_API_KEY`.

The rollup reads every namespace, so a watched title's language counts as one more attribute in a
taste vector, as its ratings and collections already do.

Plex DB-EX's Query tab carries the recipe "English original, no English subtitle" in the "Library
health" group: movies and episodes whose original language is `en` (an episode's from its show), that
have at least one stored file, and no `media_stream` subtitle track with `lang = 'eng'`.

## frames.db — the Frame index

A second SQLite file, `frames.db`, in the directory `PLEXDB_FRAMES_DIR` names (`/frames` in the
container) ([ADR-0024](./adr/0024-the-frame-index-is-a-second-file-readers-attach-in-place)). The
same `plexdb` package is its only writer. It is a public interface like `plexdb.db`: a reader opens
it read-only where it lies and `ATTACH`es it to the Snapshot.

- **Its own version.** `frames.db` carries its own `schema_version` row and its own append-only
  migration chain (`plexdb/frames.py`), applied by the same `schema.apply`. Versions 1 and 2 are below.
  `plexdb frames migrate` applies it, as does every frames command and the container's start.
  `plexdb migrate` does not: it is a required sweep step, and the optional Frame index must not
  be able to stop a sweep.
- **Rollback-journal mode, not WAL.** No `-wal` or `-shm` sidecar, so a reader with a read-only
  mount can open it. A writer commits once per title.
- **Never snapshotted or backed up.** It is derived from the media files and runs to tens of
  gigabytes at full library; a lost file is rebuilt by the frame harvester. No migration copy is
  taken.
- **No transaction touches both files.** Whatever a frames write needs from `plexdb.db` is read
  first, over a separate read-only connection.
- **No foreign keys.** `item_id` is the store's `items.item_id`, but SQLite cannot enforce a key
  across files. `plexdb prune-frames` (sweep step 27, best-effort, skipped when
  `PLEXDB_FRAMES_DIR` is unset) deletes every row whose `item_id` is no longer in `items`, one
  transaction per title, and prints the count per table.
- **Loading sqlite-vec.** `frame_vec` is a [sqlite-vec](https://github.com/asg017/sqlite-vec)
  `vec0` virtual table (version 0.1.9). Reading it needs the extension loaded; the ordinary tables,
  `PRAGMA quick_check` and the version row do not.

A title is **indexed** when its `frame_index_state` row has `error IS NULL`, and **failed** when
it has one with an error. `frame_vec`'s width is fixed when the table is created, so a model of
another width is a migration.

### Version 1 — tables

```sql
CREATE TABLE frame_index_state (
    item_id       TEXT PRIMARY KEY,
    part_id       INTEGER,     -- the Plex media part read; NULL for an extra (no Plex part)
    model         TEXT,        -- the encoder model that produced frame_vec
    model_version TEXT,
    dims          INTEGER,     -- vector width
    quant         TEXT,        -- how a vector is stored, e.g. int8
    duration_ms   INTEGER,     -- the last video frame's offset, as the harvester decoded it
    bytes         INTEGER,     -- the part's size, as Plex reports it
    file_hash     TEXT,        -- size + mtime + first MiB; a change re-indexes the title
    shots         INTEGER,
    vectors       INTEGER,
    indexed_at    TEXT NOT NULL,  -- ISO-8601, when the last attempt finished
    error         TEXT         -- the last attempt's failure; NULL once it indexed cleanly
);

CREATE VIRTUAL TABLE frame_vec USING vec0(
    item_id TEXT PARTITION KEY,
    t_ms    INTEGER,           -- the sampled frame's offset into the title
    shot_ix INTEGER,           -- which Shot it belongs to, counted from 0
    vec     int8[768]          -- CLIP ViT-L/14 (ADR-0025)
);

CREATE TABLE cuts (
    item_id TEXT NOT NULL,
    t_ms    INTEGER NOT NULL,
    score   REAL,              -- scdet's scene-change score; NULL for a chapter mark
    source  TEXT NOT NULL CHECK (source IN ('scdet', 'chapter')),
    PRIMARY KEY (item_id, source, t_ms)
);

CREATE TABLE frame_queue (
    item_id   TEXT PRIMARY KEY,
    queued_at TEXT NOT NULL,   -- ISO-8601; the harvester takes the oldest first
    queued_by TEXT NOT NULL    -- who asked; `plexdb frames queue` writes `cli` unless --by says otherwise
);
```

### Version 2 — the title in hand

```sql
CREATE TABLE frame_harvest (
    id       INTEGER PRIMARY KEY CHECK (id = 1),  -- at most one row
    item_id  TEXT NOT NULL,                       -- the title the harvester is indexing now
    since    TEXT NOT NULL                        -- ISO-8601, when it started that title
);
```

`plexdb frames status` reads it, so a second process can say which title is being indexed.

### Version 3 — each Shot's boundaries

```sql
CREATE TABLE shots (
    item_id TEXT NOT NULL,
    shot_ix INTEGER NOT NULL,  -- the number `frame_vec.shot_ix` carries, from 0
    in_ms   INTEGER NOT NULL,
    out_ms  INTEGER NOT NULL,
    PRIMARY KEY (item_id, shot_ix)
) WITHOUT ROWID;
```

The harvester writes a title's rows in the same transaction as its vectors, and it is the only
writer of the boundaries, by one rule (`harvest_frames::shots` in `crates/plexdb/src/harvest_frames.rs`): a Cut closer than 500 ms
to the boundary before it makes no Shot. Readers read `in_ms` and `out_ms`; none re-derives them.
The migration numbered the titles already indexed by that same rule, from `cuts` and
`frame_index_state.duration_ms`.

### Version 4 — a failed title's reason

```sql
ALTER TABLE frame_index_state ADD COLUMN reason TEXT;
```

`reason` is the short phrase for a failed title, such as `file not under PLEX_SOURCE_ROOTS` or
`ffmpeg scene scan exited -9`, and holds no path and no ffmpeg output. `error` keeps the full
message. Every `MediaError` carries one, and the harvester writes both when it records a failure.
A title that failed before version 4 has `reason` NULL; a successful index clears both columns.

### `plexdb frames status`

Prints one JSON object on stdout and exits 0. It creates `frames.db` at the current version if
the directory holds none, so on a fresh directory every count is zero.

```json
{
  "frames_db": "/frames/frames.db",
  "schema_version": 2,
  "bytes": 77824,
  "sections": [
    {"section_id": "1", "indexed": 0, "total": 11754},
    {"section_id": "2", "indexed": 0, "total": 75951}
  ],
  "queued": 0,
  "frame_hours": "01:00-07:00",
  "inside_hours": false,
  "indexing": {"item_id": "imdb:tt0113277", "since": "2026-10-15T02:11:40-04:00"},
  "encoder_reachable": true,
  "ffmpeg_found": true,
  "decoder": "cpu",
  "failed_total": 1,
  "failed": [
    {"item_id": "imdb:tt0113277", "error": "/media/Heat.mkv: ffmpeg frame cut exited 1: …", "reason": "ffmpeg frame cut exited 1", "at": "2026-10-15T02:14:09-04:00"}
  ]
}
```

| Key | Meaning |
|---|---|
| `frames_db` | Absolute path of the file read. |
| `schema_version` | `frames.db`'s own version. |
| `bytes` | The file's size on disk. |
| `sections` | One entry per Plex section, ordered by section id as a number: `total` is the movies and episodes `plex_items` places there, `indexed` how many of those are indexed. A show has no file and is not counted. |
| `priority` | One entry per library named in `PLEXDB_FRAME_LIBRARIES` that resolved, in list order: `library` (the name), `indexed` and `total` (the titles of that library: a Plex section's movies and episodes, or an extras library's items with a primary file that is not missing). Empty when the key is unset. Making it takes one Plex sections call. |
| `priority_unknown` | The names in `PLEXDB_FRAME_LIBRARIES` that are neither a Plex section title nor an extras library. |
| `priority_error` | Why Plex's sections were unavailable (every Plex name is then in `priority_unknown`); `null` otherwise. |
| `queued` | Rows in `frame_queue`. |
| `frame_hours` | `PLEXDB_FRAME_HOURS` as set — `HH:MM-HH:MM` in the process's TZ, an end earlier than the start running past midnight — or `null` when unset. |
| `inside_hours` | Whether the current time is inside that window; `false` when it is unset. |
| `indexing` | The title the harvester is indexing now — `item_id` and `since` — or `null` when none is. Reported only while a harvester holds `harvest.lock`; a row left by a killed harvester reads as `null`, and the next harvester start deletes it. |
| `encoder_reachable` | Whether `GET {PLEXDB_FRAME_ENCODER_URL}/v1/models` answered 2xx within 10 s; `null` when `PLEXDB_FRAME_ENCODER_URL` is unset. Listing models loads none, so this never waits out a cold start. |
| `ffmpeg_found` | Whether `PLEXDB_FFMPEG` and `PLEXDB_FFPROBE` (default `ffmpeg`, `ffprobe`) are both found. The harvester needs them; the container image ships both. |
| `decoder` | `PLEXDB_FRAME_DECODE`: `cpu` (the default) or `cuda`. After the harvester asked for CUDA and fell back, `cpu (cuda requested: <ffmpeg's last line>)`; the note lives in `decoder.json` beside `frames.db` until the next harvester run starts. |
| `failed_total` | How many titles' last attempt failed. |
| `failed` | Those titles, newest first, each with its `item_id`, `error` (the full message, which can name file paths and carry ffmpeg's stderr), `reason` (the short path-free phrase, `null` for a title that failed before version 4) and `at`. The command lists all of them with both; the explorer's Frame index panel keeps the newest 20, returns `reason` only (`failed (see harvester log)` where it is `null`), and shows `failed_total` for the rest. |

`plexdb frames queue <item_id>` adds a `frame_queue` row and exits non-zero for an item_id not in
`items`; a title already queued keeps its place.

### The harvester (`plexdb harvest-frames`)

`plexdb harvest-frames` fills `frames.db` while the clock is inside `PLEXDB_FRAME_HOURS`; `plexdb
schedule` starts it when the window opens, and it is a step of no Sweep. `--ignore-hours` runs it
now and `--limit N` stops after N titles. It writes `frames.db` alone.

- **Order.** Queued titles, oldest `queued_at` first; then titles whose stored `part_id` is not the
  part Plex lists now (the file was swapped, so frame requests for the old part answer 404),
  least recently indexed first; then titles with no `frame_index_state` row: first those of the
  libraries `PLEXDB_FRAME_LIBRARIES` names, in list order, then the rest, each group movies before
  episodes, newest Plex `addedAt` first; then titles whose `file_hash` differs from
  the stored one, least recently indexed first. A failed title waits for a new `file_hash`, a new
  part or a new queue row. A title with several Plex copies uses the newest copy's first part.
- **Reading.** Plex names each part's file; `ffmpeg` and `ffprobe` read that file, read-only,
  under `PLEXDB_MEDIA_DIR`, after stripping whichever `PLEX_SOURCE_ROOTS` entry the path sits
  under. A path under no root, or one that would resolve outside `PLEXDB_MEDIA_DIR`, fails the
  title. Nothing streams from Plex: Plex makes each `/library/parts/<id>/file` read a playback
  session and ends the account's previous one, so two readers of different titles would cut each
  other off. `file_hash` is the sha256 of the part's size, the file's modification time as an
  HTTP date, and its first MiB. `bytes` is the part's size.
- **Cuts.** `scdet` (threshold 10) writes `cuts` rows with `source = 'scdet'` and its score;
  `ffprobe` chapter marks write `source = 'chapter'` with a NULL score.
- **The end.** A title ends at its last video frame, found by the same decode as the Cuts, and
  `duration_ms` stores that offset. Plex's duration is not used: a container can carry seconds of
  audio past the last video frame, and a frame asked for there does not exist.
- **Shots and frames.** Boundaries are the Cuts, dropping any within 500 ms of the one before. A
  Shot of 2 s or less gets one frame at its midpoint; a longer Shot gets one every 2 s, the first
  1 s in. Frames are 224 px tall, JPEG. `shot_ix` counts Shots from 0 and `shots` is their number.
  A time with no decodable frame is skipped; a title with none fails.
- **Vectors.** The encoder's unit vectors are stored with sqlite-vec's `vec_quantize_int8(…, 'unit')`;
  `frame_index_state.quant` is `int8`. Frames go to the encoder 32 per request.
  `harvest-frames --keep-float` also writes the encoder's float32 vectors to `frames-float.db`
  beside `frames.db`, for `plexdb frames quant-agreement` to rank int8 against fp16. That file
  is a measurement: no reader opens it, nothing migrates it, and deleting it loses nothing.
- **One transaction per title** replaces the title's `frame_vec`, `cuts` and `frame_index_state`
  rows and deletes its `frame_queue` row.
- **Failures.** An unreadable part or an ffmpeg error records `error` and `reason` in `frame_index_state`,
  keeps the title's earlier rows, drops its queue row, and the run moves on. An encoder that is
  refused, times out, answers 5xx or answers 429 stops the run with the title untouched; the next
  window resumes. Three titles in a row refused with another 4xx also stop it.
- **Stalls.** A decode that runs past six hours fails the title. The scan for changed titles
  reads 1 MiB per indexed title and stops when the window closes.
- **Memory.** The scene scan is one filter chain: `scdet` with `s=0` marks the Cuts and passes
  every frame on to `framecrc`, so ffmpeg holds about 820 MB however long the title is. Frame
  extraction opens up to 24 seeks into the file in one ffmpeg, each with one decoder thread: a 4K
  10-bit batch peaks at about 4.2 GB, a 1080p batch at about 1.6 GB.
- **One harvester at a time.** A harvest takes an open-file-description lock (`F_OFD_SETLK`) on `harvest.lock` in `PLEXDB_FRAMES_DIR`
  and writes its pid there. A second `plexdb harvest-frames` exits 1 with `another harvester is
  running (pid N, indexing <item_id>)`; `plexdb schedule`'s harvester logs the same refusal and
  retries in 15 minutes. The operating system drops the lock when its holder exits, so a crash
  leaves nothing to clear. `plexdb frames status` asks the operating system whether the lock is
  held (`F_OFD_GETLK`) and takes none, so it never makes a starting harvester see a holder.
- **The log line**, one per title, to stdout: `frames: <ISO time> item_id=… part=… bytes=…
  decode_s=… scan_s=… extract_s=… encode_s=… shots=… vectors=… reason=queued|new|changed` and
  `error='…'` on a failure. `decode_s` runs from the scan's start to the extraction's end, so it also holds the shot arithmetic between them. Before the title's line, two
  lines mark the stages as they begin: `frames: <ISO time> item_id=… stage=scan start` and
  `… stage=extract start`. Every log line is flushed when written, so a harvest whose stdout goes
  to a file shows its progress live.
- **CUDA decodes the scene scan only.** `PLEXDB_FRAME_DECODE=cuda` puts `-hwaccel cuda` on the scan
  and nowhere else; extraction always decodes on the CPU. A 120 s probe on an RTX 3090: the scan of
  a 4K HEVC 10-bit film took 25.0 s on CUDA against 69.0 s on the CPU, with identical cut times
  and frame pts. Extraction of 24 frames took 20.3 s on CUDA against 23.3 s on the CPU, and ffmpeg
  printed `Failed setup for format cuda` because 24 parallel 4K decoders exceed NVDEC's session
  limits, so some silently fell back to software. The same 120 s probe over 24 films, 3 in each
  of 8 groups (1080p H.264 at 23.976, 25 and 29.97 fps; 720p H.264; 1080p HEVC 8-bit and 10-bit;
  4K HEVC 10-bit; 1080p AV1 10-bit), gave identical cuts and frame pts on CUDA and the CPU for all
  24, with the CUDA scan 1.2× to 3.2× faster. A 24-input extraction with `-hwaccel cuda` hung on
  all three AV1 films after 13 frames, which is one more reason extraction stays on the CPU.
- **A damaged source is a failure, never an index.** The scan runs at `-loglevel warning` and
  `frame_media::classify_decode_stderr` (`crates/plexdb/src/frame_media.rs`) sorts its stderr line by line. A line from a video decoder
  (`[hevc @`, `[h264 @`, `[av1 @` and the like) carrying "invalid", "error", "outside the valid
  range", "undecodable" or "concealing" is a decode error; every other warning is counted and
  ignored. One or more decode errors fail the title with the `reason` `source file damaged (N
  decode errors)`, whichever decoder ran, and `error` keeps the first 5 error lines. The
  CUDA-to-CPU fallback runs only on a non-zero exit, so a damaged file is never retried on the other
  decoder. A title with no decode errors is indexed as before, and its log line carries
  `decode_warnings=<count>`. The reason: CUDA decoding a damaged HEVC file held 30 distinct frames
  across 3,000, so the scan found no cuts and exited 0, and two CPU decodes of one file gave 475
  and 486 cuts.

### Measured on 20 films

Twenty films indexed on Tower — fast-cut action, long takes, animation and old film stock, 35.9
hours of video — measured what the whole library costs before its backlog starts.

| Measure | Result |
|---|---|
| Shots per hour of video | 447 on average; 7 (*Russian Ark*) to 1,116 (*Mad Max: Fury Road*) |
| Vectors per hour | 1,853 |
| `frames.db` per hour | 1.78 MB (int8) |
| Whole library, 62,281 hours | 110.9 GB of int8 vectors, 115 million vectors; fp16 would be 238.6 GB |
| int8 against fp16 | Over 20 phrases, the int8 and fp16 top 10 share 9.05 Shots on average (8 at worst), the top 50 share 45.2 (41–49), and the first Shot is the same for 19 of 20; the largest similarity difference is 0.024 |
| Pace | 5.6× to 9.9× real time on 1080p, decoding on the CPU |
| What sets the pace | Decoding: 12,080 s of decode against 476 s of encode over eight titles |
| Whole library at that pace | About 6,300 to 11,100 hours of decoding |
| Tautulli | Logs no harvester read: none of the 20 films appears in its history over the runs |

The library, by Plex's stream metadata: 62,281 hours, of which 34,727 are 1080p H.264, 20,442
are 1080p HEVC and about 226 are 4K.

**Whole films on the GPU** (RTX 3090, 2026-10-19). `decode_s` is the scan plus the extraction, in
seconds:

| Film | CPU | CUDA scan, CPU extraction |
|---|---|---|
| *1917*, 4K HEVC 10-bit | 5,463.7 | 3,759.9 (896.8 + 2,863.1) |
| *Spider-Man: Into the Spider-Verse*, H.264 | 805.0 (340.7 + 464.3) | 837.5 (294.5 + 543.0) |
| *Russian Ark*, H.264 | 1,067.9 (420.7 + 647.2) | 880.1 (276.7 + 603.4) |

Cuts, Shots, frame times and int8 vectors came out identical on the CPU and on CUDA for all three.
CUDA cuts 31% off the 4K film. On 1080p H.264 it ranges from 4% slower to 18% faster, because
extraction, which stays on the CPU, takes most of the time. The 4K titles are about 226 hours of
the library, so at *1917*'s rates CUDA saves about 54 hours of decoding across the whole library.

A fourth film, *3:10 to Yuma*, had a damaged file. The CPU decoder concealed the errors and gave
475 and 486 cuts on two runs of the same file; CUDA held 1 frame in 100, found no cuts and exited
0. That is why a damaged source fails the title (the bullet above).

`quant` stays `int8`. The backlog (`PLEXDB_FRAME_HOURS`) is unset on the host.

### The encoder request (ADR-0025)

Every frame and phrase is embedded by `POST {PLEXDB_FRAME_ENCODER_URL}/v1/embeddings` with
`PLEXDB_FRAME_MODEL` as `model` (`crates/plexdb/src/frame_encoder.rs`). The client waits up to 300 s for an
answer, so a server holding the request through a cold start is waited out. A refused connection,
a timeout or a 5xx is `EncoderUnavailable`, naming the URL and the status. Each vector is scaled
to unit length before it is used.

OpenAI's API defines text input only. This image shape is the one a real Infinity 0.0.77 server
serving `openai/clip-vit-large-patch14` accepted on 2026-10-16:

```json
{
  "model": "openai/clip-vit-large-patch14",
  "input": ["data:image/jpeg;base64,/9j/4AAQSkZJRg…"],
  "modality": "image",
  "encoding_format": "float"
}
```

A phrase is the same request with `"modality": "text"` and the phrase itself in `input`. The
answer is OpenAI's: `data[]` of `{index, embedding}`, 768 floats each.

- **`modality` is required.** Without it, Infinity answers 200 with a 768-wide vector of the data
  URI read as *text* (cosine 0.206 with the real image vector), so a missing field passes every
  width check.
- **Each image is a `data:image/jpeg;base64,` URI.** Bare base64 is a 422.
- **Infinity needs `--url-prefix /v1`.** Infinity 0.0.77 serves `/embeddings` with no prefix, so
  without the flag `/v1/embeddings` is a 404 `{"detail":"Not Found"}`; `/health` stays unprefixed
  either way.

`plexdb frames probe-encoder` embeds the phrase `a red square`, then a bundled 224 px red square,
then the phrase again, and prints:

```json
{
  "encoder_url": "http://127.0.0.1:7997",
  "model": "openai/clip-vit-large-patch14",
  "served_by": "openai/clip-vit-large-patch14",
  "image": {"dims": 768, "first_byte_ms": 1041, "latency_ms": 1041},
  "text": {"dims": 768, "first_byte_ms": 45, "latency_ms": 45, "phrase": "a red square"},
  "cold_start_wait_ms": 11,
  "frame_dims": 768
}
```

`model` is what the request named, and `served_by` is what the answer named. A server holding
one model can ignore the name: Infinity answered a request for `no-such-model` from
`openai/clip-vit-large-patch14`. `text` is the second, warm phrase call. `cold_start_wait_ms` is
the first phrase call's time to first byte minus the second's, floored at 0: the first call pays
any model load, and the two ask for the same work, so the image's own encode time stays out of
it. The
probe exits non-zero when the encoder is unavailable, when the two widths differ, when they are
not `frame_dims`, or when the answer names a model other than the one requested. It
writes one `encoder:` line per request on stderr. Against that server the red square scored
cosine 0.277 with `a red square` and 0.151 with `a dog in a park`. Both files are untouched.

`plexdb check` also reads `frames.db` read-only when `PLEXDB_FRAMES_DIR` is set: it runs
`quick_check` and compares the version with this build's. A damaged file, or one at another
version, makes the check exit non-zero. A missing file is reported and does not.
`check --wait` polls the version rows only and runs `frames.db`'s `quick_check` once, on the
report it prints.

## Searching the Frame index

`Reader::open(snapshot, frames, phrases)` in `plexdb-reader` opens the Snapshot read-only and, when
given a path, `ATTACH`es `frames.db` as the schema `frames`, also read-only. Both files' versions
are checked at open: the Snapshot's `reader_shape`, and `frames.db`'s `schema_version`, which must
be exactly 3, the version this build's search was written against. A missing, foreign or other-version `frames.db` fails the open; no file is created.
`phrases` is a `PhraseCache { path, encoder_url, request_model }`. The Reader sends `request_model` (`PLEXDB_FRAME_MODEL`) as the embeddings request's `model`; an answer naming a model other than the one `frame_index_state` recorded fails the search with `EncoderFailed`, and an answer naming none is accepted, as `probe-encoder` does. `capabilities().search` is true when both
`frames` and `phrases` were given.

```text
search_shots(Search { pool, phrase, negatives, weight, temperature }) -> ShotSearch
draw(&ShotSearch, n, seed) -> Vec<ShotHit>
cuts(item_id) -> Vec<u64>        chapters(item_id) -> Vec<u64>
```

**Shots.** A title's Shots are numbered from 0 in `frame_vec.shot_ix`, and `shots` holds each
one's `in_ms` and `out_ms` (the harvester's rule is described under Version 3 of `frames.db`). Shot
`k` spans the `shots` row `(item_id, k)`. A `shot_ix` with no `shots` row fails the search with
`InconsistentIndex`, as does a frame whose width is not `frame_index_state.dims`. `cuts()` returns
the stored times and `chapters()` the ones whose `source` is `chapter`.

**Similarity.** The Phrase's vector is unit length. A stored frame is an int8 vector of whatever
uniform scale the harvester chose, so a frame's similarity is `dot(phrase, frame) / |frame|`, the
cosine for any scale. A Shot's `phrase_sim` is its best frame's; its `negative_sims` hold its best
frame against each negative, in the order given.

**Score.** `score = phrase_sim - weight * max(negative_sims)`; with no negatives it is `phrase_sim`.
`weight` defaults to 0.5, Midjourney's `--no`. Shots are ordered by `score` descending, ties by
`(item_id, in_ms)`, so identical inputs give identical output.

**A score ranks; it does not judge.** Over 20 phrases judged by eye on 21 indexed films, every
`phrase_sim` in the top 12 fell between 0.23 and 0.32, and a Shot that did not match the phrase
scored level with ones that did (*zombies outside a farmhouse at night*: a *Children of Men* Shot
at 0.285 between *Night of the Living Dead* Shots at 0.287 and 0.284). No cutoff on `score`
separates a match from a miss; a reader takes the top `n` or draws.

**Probabilities and draw.** With a temperature `T > 0`, each returned Shot carries
`p = exp(score / T) / sum`, summing to 1 over the Shots returned. `draw` takes `n` Shots without
replacement, weighted by `p`, from a SplitMix64 generator seeded by `seed`: the same results, `n`
and seed give the same picks, in pick order. Without a temperature `draw` returns the top `n`.

**Counts.** `pool` is the number of distinct item_ids searched. `indexed` is how many of them have a
`frame_index_state` row that recorded a `model`; a title whose every attempt failed has none and is searched as if absent, while one that failed a re-index keeps its earlier rows and is still searched. `model` is the one model those rows record; a pool whose rows record two
models fails with `MixedModels`, and a pool with none returns no Shots, `model` empty, and calls
no encoder.

**The Phrase cache** (ADR-0026) is a SQLite file at the caller's path, the only file the reader
writes:

```sql
CREATE TABLE phrase_cache (
    phrase        TEXT NOT NULL,   -- lowercased, trimmed, whitespace collapsed
    model         TEXT NOT NULL,   -- frame_index_state.model
    model_version TEXT NOT NULL,   -- frame_index_state.model_version
    vec           BLOB NOT NULL,   -- float32, little-endian, unit length
    created_at    TEXT NOT NULL,   -- UTC, ISO-8601
    last_used_at  TEXT NOT NULL,
    PRIMARY KEY (phrase, model, model_version)
) WITHOUT ROWID;
```

Before each search, rows unused for 90 days are deleted. A phrase or negative missing from the cache
goes in one `POST {encoder_url}/v1/embeddings` (the request in "The encoder request" above, with
`modality: "text"` and the model the index records), and its answer is stored. A hit sets
`last_used_at`. A vector under another model, model version or width is never used. A refused or
unreachable encoder, or a 5xx, is `EncoderUnavailable`; any other non-200 or an unusable body is
`EncoderFailed`. The reader's HTTP client has no TLS, so an `https://` encoder URL is
`EncoderUnavailable`.

**`plexdb-read`** is the crate's command line: it takes one store API path
([The store API](./api)) and prints that route's JSON reply on stdout, a message on stderr and a
non-zero exit on error (2 for a usage error). It reads `--snapshot`, `--frames`, `--phrase-cache`
and `--encoder-url`, or `PLEXDB_SNAPSHOT_PATH`, `PLEXDB_FRAMES_DIR`, `PLEXDB_PHRASE_CACHE` and
`PLEXDB_FRAME_ENCODER_URL`. A search is the one POST, its body given with `--body` or
`--body-file` (`-` is standard input), and prints a `ShotSearch`:

```text
plexdb-read /searches --body '{"pool": ["imdb:tt0113277", "imdb:tt0110912"], "phrase": "rain at night"}'
```

`plexdb-read --help` prints the usage and exits 0.

```json
{"shots": [{"item_id": "imdb:tt0113277", "in_ms": 0, "out_ms": 3000, "frames": [[0, 0.29]],
            "phrase_sim": 0.29, "negative_sims": [0.12], "score": 0.23, "p": 0.62}],
 "indexed": 1, "pool": 2, "model": "openai/clip-vit-large-patch14"}
```

`p` is absent without a temperature. With `--draw`, `shots` holds the drawn Shots.

**`plexdb search <phrase>`** runs the reader crate's search (`Reader::search_drawn`, the one
implementation `plexdb-read /searches` also calls) with the files from the environment: the
Snapshot (`PLEXDB_SNAPSHOT_PATH`, else `PLEXDB_PATH`), `frames.db`, the Phrase cache
(`PLEXDB_PHRASE_CACHE`, else `phrases.db` in `PLEXDB_FRAMES_DIR`) and `PLEXDB_FRAME_ENCODER_URL`.
It takes `--pool` or `--pool-file` (item_ids; `-` is standard input), `--not` (both repeat, one value per flag), `--weight`,
`--temperature`, `--draw` and `--seed`, and prints the JSON above. It runs inside `plexdb-rs`, so
it needs no `plexdb-read` binary.

## Reading the store to build collections

Each query below was run against a migrated copy of the real store. Parameters are written as
literals; swap in your own. Keyword values are the stored, normalized ones — look a spelling up in
`keyword_forms` first (`SELECT keyword FROM keyword_forms WHERE surface = 'Los Angeles'`).

**Titles carrying every keyword in a set.** The `HAVING` count is the set's size.

```sql
SELECT i.item_id, i.title, i.year
FROM items i
JOIN enrichment e ON e.item_id = i.item_id
WHERE e.namespace = 'keywords' AND e.key = 'keyword'
  AND e.value IN ('heist', 'bank robberi')
GROUP BY i.item_id
HAVING count(DISTINCT e.value) = 2
ORDER BY i.title;
```

**Keywords that co-occur with one keyword**, counted in titles, not rows, so a keyword two sources
both list counts once. `tag_network_edge` holds a precomputed subset: only each tag's strongest
co-tags.

```sql
SELECT b.value AS co_keyword, count(DISTINCT a.item_id) AS shared
FROM enrichment a
JOIN enrichment b ON b.item_id = a.item_id
                 AND b.namespace = 'keywords' AND b.key = 'keyword'
                 AND b.value <> a.value
WHERE a.namespace = 'keywords' AND a.key = 'keyword' AND a.value = 'heist'
GROUP BY b.value
ORDER BY shared DESC, co_keyword;
```

**An `item_id`'s Plex rating keys.** One title can sit in two sections, so expect more than one
row.

```sql
SELECT rating_key, section_id
FROM plex_items
WHERE item_id = 'imdb:tt0113277';
```

**Keywords in one role at a threshold, with decisions applied.** A source-stated row or a judge's
score at or above 0.8 counts unless a person rejected it; a person's `accepted` counts whatever the
score. Keep `r.error IS NULL`: a refusal has `score` NULL too, and without the filter it reads as a
source-stated role.

```sql
SELECT r.keyword
FROM keyword_roles r
LEFT JOIN keyword_role_decisions d ON d.keyword = r.keyword AND d.role = r.role
WHERE r.role = 'region'
  AND r.error IS NULL
  AND d.decision IS NULL
  AND (r.score IS NULL OR r.score >= 0.8)
UNION
SELECT keyword FROM keyword_role_decisions WHERE role = 'region' AND decision = 'accepted'
ORDER BY keyword;
```

**A title's ratings**, one row per upstream site, as the source reported them. Returns nothing until
a ratings writer has filled the `ratings` namespace.

```sql
SELECT key, value, source
FROM enrichment
WHERE item_id = 'imdb:tt0113277' AND namespace = 'ratings'
ORDER BY key;
```

## Not yet built

Further sources land as new `source` values rather than as schema changes:
[Letterboxd](https://github.com/McBrideMusings/plex-db-ex/issues/35),
[editorial articles and RSS](https://github.com/McBrideMusings/plex-db-ex/issues/37), and
[subreddit mentions](https://github.com/McBrideMusings/plex-db-ex/issues/38) — the last being the
only one that fills `mentions`.

Trakt was to have been one of them
([#36](https://github.com/McBrideMusings/plex-db-ex/issues/36)) and is dropped: Trakt gated API
application creation behind VIP in August 2026, and MDBList already covers crowd lists. Nothing in
the schema recorded that plan, which is the point of `source` being a plain column — a source
arriving or being abandoned costs no migration either way.

Two rules that are easy to break by accident:

- **Namespaces are hard partitions.** A writer may wipe and rewrite only its own rows. Values
  are opaque — the store indexes and serves, it never interprets.
- **Enrich once**, keyed by external id, with `fetched_at`. Never re-fetch a row that exists
  and is inside its threshold. Roughly 30–60 days for external sources; local edges recompute
  free on every sweep and never expire.

## Layer 2

No schema. A per-user weighted attribute vector is recomputed per generation pass and never
stored, because watch history changes constantly and invalidation is more work than
recomputation. Revisit only if profiling says otherwise.

## Line index (`lines.db`)

A second file in `PLEXDB_FRAMES_DIR`, rebuilt from the library's subtitles by `harvest-lines`; it is
never snapshotted or backed up.

| Table | Holds |
|---|---|
| `subtitle` | one row per subtitle file and title: `path`, `item_id`, `video` (as Plex names it), `mtime`, `size` |
| `block` | 30 seconds of one subtitle: `cues` (`start_ms<TAB>line` per line) and `next`, the first cue after it |
| `words` | the FTS5 index over each block's folded text, `rowid` = `block.id` |
