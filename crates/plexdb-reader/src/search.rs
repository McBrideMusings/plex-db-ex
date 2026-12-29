//! Shot search over the Frame index (ADR-0024, ADR-0026).
//!
//! A **Shot** is the stretch of a title between two adjacent boundaries. The
//! index numbers a title's Shots from 0 in `frame_vec.shot_ix` and stores each
//! Shot's `in_ms` and `out_ms` in `shots`. The harvester owns the rule that draws
//! the boundaries; this reader only reads what it stored.
//!
//! A frame's similarity to a phrase is `dot(phrase, frame) / |frame|`. The
//! phrase is a unit vector; the stored frame is an int8 vector of whatever
//! uniform scale the harvester chose, and dividing by its own length makes the
//! result the cosine whatever that scale was.

use std::collections::{BTreeSet, HashMap};

use rusqlite::params_from_iter;
use serde::Serialize;

use crate::Reader;
use crate::error::ReaderError;
use crate::phrase::IndexModel;

/// Midjourney's `--no` weight: what a negative subtracts when the caller gives none.
const DEFAULT_WEIGHT: f32 = 0.5;

/// Select `columns` (of `v`) for one title's Frame vectors, `?1` the item id; `schema` is
/// `""` or the attached name with its dot.
// By rowid: `frame_vec WHERE item_id = ?` scans the whole vec0 table, holding the read lock
// past the harvester's busy timeout. CROSS JOIN fixes the join order.
pub fn title_vectors(columns: &str, schema: &str) -> String {
    format!(
        "SELECT {columns} FROM {schema}frame_vec_rowids r \
         CROSS JOIN {schema}frame_vec_chunks k ON k.chunk_id = r.chunk_id \
         CROSS JOIN {schema}frame_vec v ON v.rowid = r.rowid WHERE k.partition00 = ?1"
    )
}

/// One search: a Phrase over a pool of titles, with optional negatives.
#[derive(Debug, Clone, Copy)]
pub struct Search<'a> {
    /// The `item_id`s to search. Titles the Frame index has not indexed
    /// contribute no Shots and are counted in [`ShotSearch::pool`] only.
    pub pool: &'a [&'a str],
    pub phrase: &'a str,
    /// Phrases a Shot is penalised for resembling. Empty means none.
    pub negatives: &'a [&'a str],
    /// How much of the strongest negative a Shot loses; `None` means 0.5.
    pub weight: Option<f32>,
    /// `None` gives no probabilities.
    pub temperature: Option<f32>,
}

/// What a search found, best Shot first.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShotSearch {
    pub shots: Vec<ShotHit>,
    /// How many pool titles have a `frame_index_state` row that recorded a model.
    pub indexed: usize,
    /// How many distinct titles the pool names.
    pub pool: usize,
    /// The model the pool's index was built with; empty when no pool title is indexed.
    pub model: String,
}

/// One Shot and how it scored.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShotHit {
    pub item_id: String,
    pub in_ms: u64,
    pub out_ms: u64,
    /// Each sampled frame's offset and similarity to the Phrase.
    pub frames: Vec<(u64, f32)>,
    /// The Shot's best frame against the Phrase.
    pub phrase_sim: f32,
    /// The Shot's best frame against each negative, in the order given.
    pub negative_sims: Vec<f32>,
    /// `phrase_sim - weight * max(negative_sims)`; `phrase_sim` with no negatives.
    pub score: f32,
    /// `exp(score / T) / sum` over the returned Shots, when a temperature was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p: Option<f32>,
}

/// What a Reader can do with the files it was opened on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    /// True when `frames.db` is attached and a Phrase cache was given.
    pub search: bool,
}

struct IndexRow {
    item_id: String,
    model: String,
    model_version: String,
    dims: usize,
}

impl Reader {
    /// Rank every Shot of the pool's indexed titles against the Phrase.
    ///
    /// Shots come back ordered by score, ties by `(item_id, in_ms)`, so the same
    /// inputs give the same output. The Phrase and each negative are embedded
    /// once and kept in the Phrase cache.
    pub fn search_shots(&self, q: &Search<'_>) -> Result<ShotSearch, ReaderError> {
        if !self.frames {
            return Err(ReaderError::FramesNotAttached);
        }
        let cache = self.phrases.as_ref().ok_or(ReaderError::NoPhraseCache)?;
        let weight = q.weight.unwrap_or(DEFAULT_WEIGHT);
        if !weight.is_finite() {
            return Err(ReaderError::InvalidSearch(
                "weight must be a finite number".into(),
            ));
        }
        if let Some(t) = q.temperature
            && !(t.is_finite() && t > 0.0)
        {
            return Err(ReaderError::InvalidSearch(
                "temperature must be a number above 0".into(),
            ));
        }
        let phrase = crate::normalize_surface(q.phrase);
        if phrase.is_empty() {
            return Err(ReaderError::InvalidSearch("the phrase is empty".into()));
        }
        let mut wanted = vec![phrase];
        for negative in q.negatives {
            let negative = crate::normalize_surface(negative);
            if negative.is_empty() {
                return Err(ReaderError::InvalidSearch("a negative is empty".into()));
            }
            wanted.push(negative);
        }

        let pool: BTreeSet<&str> = q.pool.iter().copied().collect();
        let rows = self.index_rows(&pool)?;
        let models: BTreeSet<(&str, &str, usize)> = rows
            .iter()
            .map(|r| (r.model.as_str(), r.model_version.as_str(), r.dims))
            .collect();
        let mut hits = Vec::new();
        let model = match models.len() {
            0 => String::new(),
            1 => {
                let (model, model_version, dims) = *models.iter().next().expect("one model");
                let vectors = cache.vectors(
                    &wanted,
                    &IndexModel {
                        model,
                        model_version,
                        dims,
                    },
                )?;
                let mut frames = self.score_frames(&rows, &vectors)?;
                for row in &rows {
                    let title = frames.remove(row.item_id.as_str()).unwrap_or_default();
                    hits.extend(self.shots_of(row, title, vectors.len())?);
                }
                model.to_string()
            }
            _ => {
                let names: Vec<String> = models
                    .iter()
                    .map(|(m, v, _)| format!("{m} {v}").trim().to_string())
                    .collect();
                return Err(ReaderError::MixedModels(names.join(", ")));
            }
        };

        for hit in &mut hits {
            let worst = hit.negative_sims.iter().copied().reduce(f32::max);
            hit.score = match worst {
                Some(worst) => hit.phrase_sim - weight * worst,
                None => hit.phrase_sim,
            };
        }
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.item_id.cmp(&b.item_id))
                .then_with(|| a.in_ms.cmp(&b.in_ms))
        });
        if let Some(t) = q.temperature {
            let top = hits.first().map_or(0.0, |h| h.score);
            let weights: Vec<f64> = hits
                .iter()
                .map(|h| f64::from((h.score - top) / t).exp())
                .collect();
            let total: f64 = weights.iter().sum();
            for (hit, w) in hits.iter_mut().zip(weights) {
                hit.p = Some((w / total) as f32);
            }
        }
        Ok(ShotSearch {
            shots: hits,
            indexed: rows.len(),
            pool: pool.len(),
            model,
        })
    }

    /// Pick `n` Shots from a search's results.
    ///
    /// With a temperature the search carried probabilities: `n` Shots are drawn
    /// without replacement, each weighted by `p`, from a generator seeded by
    /// `seed`, so the same results, `n` and seed give the same picks in the same
    /// order. Without one, the top `n` come back.
    #[must_use]
    pub fn draw(&self, results: &ShotSearch, n: usize, seed: u64) -> Vec<ShotHit> {
        draw(&results.shots, n, seed)
    }

    /// [`Reader::search_shots`], then [`Reader::draw`] when `draw` names a count: what
    /// `plexdb-read search` and `plexdb search` both print.
    pub fn search_drawn(
        &self,
        q: &Search<'_>,
        draw: Option<usize>,
        seed: u64,
    ) -> Result<ShotSearch, ReaderError> {
        let mut found = self.search_shots(q)?;
        if let Some(n) = draw {
            found.shots = self.draw(&found, n, seed);
        }
        Ok(found)
    }

    /// Every Cut of a title, ascending: scene changes and chapter marks together.
    pub fn cuts(&self, item_id: &str) -> Result<Vec<u64>, ReaderError> {
        self.cut_times(item_id, false)
    }

    /// The title's chapter marks, ascending.
    pub fn chapters(&self, item_id: &str) -> Result<Vec<u64>, ReaderError> {
        self.cut_times(item_id, true)
    }

    /// What this Reader can do with the files it was opened on.
    #[must_use]
    pub fn capabilities(&self) -> Capabilities {
        Capabilities {
            search: self.frames && self.phrases.is_some(),
        }
    }

    fn cut_times(&self, item_id: &str, chapters_only: bool) -> Result<Vec<u64>, ReaderError> {
        if !self.frames {
            return Err(ReaderError::FramesNotAttached);
        }
        let filter = if chapters_only {
            "AND source = 'chapter'"
        } else {
            ""
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT DISTINCT t_ms FROM frames.cuts \
             WHERE item_id = ?1 AND t_ms > 0 {filter} ORDER BY t_ms"
        ))?;
        let rows = stmt
            .query_map((item_id,), |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|t| u64::try_from(t).ok())
            .collect())
    }

    /// The pool's `frame_index_state` rows that recorded a model, in `item_id` order: a
    /// title whose every attempt failed holds no model and no vectors, so it is not indexed.
    /// A title that failed a re-index keeps its earlier rows and is still searched.
    fn index_rows(&self, pool: &BTreeSet<&str>) -> Result<Vec<IndexRow>, ReaderError> {
        let ids: Vec<&str> = pool.iter().copied().collect();
        let max_vars = self
            .conn
            .limit(rusqlite::limits::Limit::SQLITE_LIMIT_VARIABLE_NUMBER)?;
        let chunk_size = usize::try_from(max_vars).unwrap_or(1).max(1);
        let mut rows = Vec::new();
        for chunk in ids.chunks(chunk_size) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let mut stmt = self.conn.prepare(&format!(
                "SELECT item_id, model, model_version, dims \
                 FROM frames.frame_index_state \
                 WHERE item_id IN ({placeholders}) AND model IS NOT NULL ORDER BY item_id"
            ))?;
            let found = stmt
                .query_map(params_from_iter(chunk.iter()), |row| {
                    Ok(IndexRow {
                        item_id: row.get(0)?,
                        model: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        model_version: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        dims: usize::try_from(row.get::<_, Option<i64>>(3)?.unwrap_or(0))
                            .unwrap_or(0),
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.extend(found);
        }
        Ok(rows)
    }

    /// The `(in_ms, out_ms)` of each Shot of a title, indexed by `shot_ix`.
    fn shot_bounds(&self, item_id: &str) -> Result<Vec<(u64, u64)>, ReaderError> {
        let mut stmt = self.conn.prepare(
            "SELECT in_ms, out_ms FROM frames.shots WHERE item_id = ?1 ORDER BY shot_ix",
        )?;
        let rows = stmt
            .query_map((item_id,), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(a, b)| match (u64::try_from(a), u64::try_from(b)) {
                (Ok(a), Ok(b)) if a <= b => Ok((a, b)),
                _ => Err(ReaderError::InconsistentIndex {
                    item_id: item_id.to_string(),
                    detail: format!("a Shot spanning {a}..{b} ms"),
                }),
            })
            .collect()
    }

    /// Every stored frame of the `rows` titles scored against each of `vectors`, by title.
    ///
    /// Read from `vec0`'s own chunk tables. Asked a title at a time, or a row at a time through the
    /// virtual table, a search of a whole library reads the index once per title.
    fn score_frames(
        &self,
        rows: &[IndexRow],
        vectors: &[Vec<f32>],
    ) -> Result<HashMap<String, Vec<Scored>>, ReaderError> {
        let dims: HashMap<&str, usize> =
            rows.iter().map(|r| (r.item_id.as_str(), r.dims)).collect();
        let wanted = serde_json::to_string(&dims.keys().collect::<Vec<_>>())
            .expect("a list of strings is JSON");
        let held_in: Vec<i64> = self
            .conn
            .prepare(
                "SELECT chunk_id FROM frames.frame_vec_chunks \
                 WHERE partition00 IN (SELECT value FROM json_each(?1))",
            )?
            .query_map((wanted,), |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let mut stmt = self.conn.prepare(CHUNK_READ)?;
        let mut out: HashMap<String, Vec<Scored>> = HashMap::new();
        // The harvester writes only while no read is open, so no statement holds the whole scan.
        for batch in held_in.chunks(CHUNKS_PER_READ) {
            let batch = serde_json::to_string(batch).expect("a list of numbers is JSON");
            let mut chunks = stmt.query((batch,))?;
            while let Some(chunk) = chunks.next()? {
                let item_id: String = chunk.get(0)?;
                let size = usize::try_from(chunk.get::<_, i64>(1)?).unwrap_or(0);
                let validity = chunk.get_ref(2)?.as_blob().map_err(rusqlite::Error::from)?;
                let held = chunk.get_ref(3)?.as_blob().map_err(rusqlite::Error::from)?;
                let times = chunk.get_ref(4)?.as_blob().map_err(rusqlite::Error::from)?;
                let shots = chunk.get_ref(5)?.as_blob().map_err(rusqlite::Error::from)?;
                let expected = dims.get(item_id.as_str()).copied().unwrap_or(0);
                let wide = held.len().checked_div(size).unwrap_or(0);
                if wide != expected || wide == 0 || times.len() < size * 8 || shots.len() < size * 8
                {
                    return Err(ReaderError::InconsistentIndex {
                        item_id,
                        detail: format!("a {wide}-wide vector, index records {expected}"),
                    });
                }
                let number = |data: &[u8], at: usize| {
                    i64::from_le_bytes(data[at * 8..at * 8 + 8].try_into().expect("eight bytes"))
                };
                let title = out.entry(item_id).or_default();
                for (slot, vec) in held.chunks_exact(wide).enumerate() {
                    if validity
                        .get(slot / 8)
                        .is_none_or(|b| b & (1 << (slot % 8)) == 0)
                    {
                        continue;
                    }
                    title.push(Scored {
                        shot_ix: number(shots, slot),
                        t_ms: u64::try_from(number(times, slot)).unwrap_or(0),
                        sims: similarities(vec, vectors),
                    });
                }
            }
        }
        Ok(out)
    }

    /// The Shots of one title from its scored frames: each Shot's best frame against the Phrase and
    /// each negative. `asked` is the Phrase and the negatives together.
    fn shots_of(
        &self,
        row: &IndexRow,
        mut frames: Vec<Scored>,
        asked: usize,
    ) -> Result<Vec<ShotHit>, ReaderError> {
        frames.sort_by_key(|f| (f.shot_ix, f.t_ms));
        let bounds = self.shot_bounds(&row.item_id)?;

        let mut hits: Vec<ShotHit> = Vec::new();
        let mut current: Option<i64> = None;
        for frame in &frames {
            if current != Some(frame.shot_ix) {
                let ix = usize::try_from(frame.shot_ix)
                    .ok()
                    .filter(|ix| *ix < bounds.len())
                    .ok_or_else(|| ReaderError::InconsistentIndex {
                        item_id: row.item_id.clone(),
                        detail: format!("shot_ix {} but {} shot(s)", frame.shot_ix, bounds.len()),
                    })?;
                hits.push(ShotHit {
                    item_id: row.item_id.clone(),
                    in_ms: bounds[ix].0,
                    out_ms: bounds[ix].1,
                    frames: Vec::new(),
                    phrase_sim: f32::NEG_INFINITY,
                    negative_sims: vec![f32::NEG_INFINITY; asked - 1],
                    score: 0.0,
                    p: None,
                });
                current = Some(frame.shot_ix);
            }
            let hit = hits.last_mut().expect("a shot was just pushed");
            hit.frames.push((frame.t_ms, frame.sims[0]));
            hit.phrase_sim = hit.phrase_sim.max(frame.sims[0]);
            for (slot, sim) in hit.negative_sims.iter_mut().zip(&frame.sims[1..]) {
                *slot = slot.max(*sim);
            }
        }
        Ok(hits)
    }
}

/// `vec0` declares its data tables' `rowid` with no type, so they are looked up through their own
/// index only when the chunk id loses its INTEGER affinity (`+`). Without it each is scanned whole.
const CHUNK_READ: &str = "SELECT k.partition00, k.size, k.validity, v.vectors, t.data, s.data \
     FROM frames.frame_vec_chunks k \
     CROSS JOIN frames.frame_vec_vector_chunks00 v ON v.rowid = +k.chunk_id \
     CROSS JOIN frames.frame_vec_metadatachunks00 t ON t.rowid = +k.chunk_id \
     CROSS JOIN frames.frame_vec_metadatachunks01 s ON s.rowid = +k.chunk_id \
     WHERE k.chunk_id IN (SELECT value FROM json_each(?1))";

/// A `vec0` chunk holds 1,024 frames.
const CHUNKS_PER_READ: usize = 32;

/// One stored frame and its similarity to the Phrase and each negative.
struct Scored {
    shot_ix: i64,
    t_ms: u64,
    sims: Vec<f32>,
}

/// An int8 frame's similarity to each unit vector of `queries`.
fn similarities(vec: &[u8], queries: &[Vec<f32>]) -> Vec<f32> {
    let norm = vec
        .iter()
        .map(|&x| i32::from(x as i8) * i32::from(x as i8))
        .sum::<i32>();
    let norm = (norm as f32).sqrt();
    queries
        .iter()
        .map(|q| {
            if norm == 0.0 || q.len() != vec.len() {
                return 0.0;
            }
            dot(q, vec) / norm
        })
        .collect()
}

/// Summed in separate lanes: the compiler cannot vectorise one running float total, and a
/// library search does this 1.3 billion times.
fn dot(q: &[f32], vec: &[u8]) -> f32 {
    const LANES: usize = 16;
    let mut sums = [0.0f32; LANES];
    let (heads, bytes) = (q.chunks_exact(LANES), vec.chunks_exact(LANES));
    let tail: f32 = heads
        .remainder()
        .iter()
        .zip(bytes.remainder())
        .map(|(a, &b)| a * f32::from(b as i8))
        .sum();
    for (a, b) in heads.zip(bytes) {
        for i in 0..LANES {
            sums[i] += a[i] * f32::from(b[i] as i8);
        }
    }
    sums.iter().sum::<f32>() + tail
}

fn draw(shots: &[ShotHit], n: usize, seed: u64) -> Vec<ShotHit> {
    let n = n.min(shots.len());
    if shots.iter().any(|s| s.p.is_none()) {
        return shots[..n].to_vec();
    }
    let mut weights: Vec<f64> = shots
        .iter()
        .map(|s| f64::from(s.p.unwrap_or(0.0)))
        .collect();
    let mut taken = vec![false; shots.len()];
    let mut rng = SplitMix64(seed);
    let mut picked = Vec::with_capacity(n);
    for _ in 0..n {
        let total: f64 = weights.iter().sum();
        let ix = if total > 0.0 {
            let target = rng.unit() * total;
            let mut acc = 0.0;
            let mut chosen = 0;
            for (i, w) in weights.iter().enumerate() {
                if *w > 0.0 {
                    acc += w;
                    chosen = i;
                    if acc > target {
                        break;
                    }
                }
            }
            chosen
        } else {
            // Every remaining probability underflowed to 0: take them in rank order.
            taken
                .iter()
                .position(|t| !t)
                .expect("fewer picks than shots")
        };
        weights[ix] = 0.0;
        taken[ix] = true;
        picked.push(shots[ix].clone());
    }
    picked
}

/// Steele, Lea & Flood's SplitMix64: a tiny generator whose stream is fixed by
/// its seed, so a draw is reproducible without a dependency.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[cfg(test)]
mod chunk_read_tests {
    use super::CHUNK_READ;

    #[test]
    fn a_chunk_is_looked_up_and_never_found_by_scanning() {
        let conn = rusqlite::Connection::open_in_memory().expect("memory");
        // The shadow tables as sqlite-vec 0.1.9 declares them.
        conn.execute_batch(
            "ATTACH ':memory:' AS frames;
             CREATE TABLE frames.frame_vec_chunks (chunk_id INTEGER PRIMARY KEY AUTOINCREMENT,
                 size INTEGER NOT NULL, sequence_id integer, partition00, validity BLOB NOT NULL,
                 rowids BLOB NOT NULL);
             CREATE TABLE frames.frame_vec_vector_chunks00 (rowid PRIMARY KEY, vectors BLOB NOT NULL);
             CREATE TABLE frames.frame_vec_metadatachunks00 (rowid PRIMARY KEY, data BLOB NOT NULL);
             CREATE TABLE frames.frame_vec_metadatachunks01 (rowid PRIMARY KEY, data BLOB NOT NULL);",
        )
        .expect("tables");
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {CHUNK_READ}"))
            .expect("plan")
            .query_map(["[1]"], |row| row.get(3))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("text");
        for table in ["k", "v", "t", "s"] {
            assert!(
                plan.iter()
                    .any(|line| line.starts_with(&format!("SEARCH {table} "))),
                "{plan:?}"
            );
        }
    }
}
