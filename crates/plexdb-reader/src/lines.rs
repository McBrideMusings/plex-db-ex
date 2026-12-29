//! Spoken lines: `lines.db`, a second file in the Frame index's directory, rebuilt from the
//! sidecar subtitles beside the library's video files. The writer (`plexdb harvest-lines`)
//! fills it through [`replace`]; `GET /lines` reads it through [`search`].

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::ReaderError;

/// Subtitle text is matched a block at a time, so a phrase split across two cues is found.
const BLOCK_MS: i64 = 30_000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS subtitle(
    id INTEGER PRIMARY KEY, path TEXT NOT NULL, item_id TEXT NOT NULL,
    video TEXT NOT NULL, mtime INTEGER NOT NULL, size INTEGER NOT NULL,
    UNIQUE(path, item_id));
CREATE TABLE IF NOT EXISTS block(
    id INTEGER PRIMARY KEY, subtitle INTEGER NOT NULL, cues TEXT NOT NULL, next TEXT);
CREATE INDEX IF NOT EXISTS block_subtitle ON block(subtitle);
CREATE VIRTUAL TABLE IF NOT EXISTS words USING fts5(text, content='', contentless_delete=1);
";

/// One subtitle file the index holds, or is to hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subtitle {
    pub path: String,
    pub item_id: String,
    /// The video it belongs to, as Plex names it.
    pub video: String,
    pub mtime: i64,
    pub size: i64,
}

/// A line found, and where it is said.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Line {
    pub item_id: String,
    /// The video, as Plex names it.
    pub file: String,
    pub start_ms: i64,
    pub text: String,
}

/// Lower case, without accents or apostrophes, words separated by one space.
#[must_use]
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for c in text.nfkd().flat_map(char::to_lowercase) {
        if matches!(c, '\'' | '’') || is_combining_mark(c) {
            continue;
        }
        if c.is_alphanumeric() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    out
}

/// `HH:MM:SS,mmm` in milliseconds.
fn time(text: &str) -> Option<i64> {
    let mut parts = text.trim().splitn(3, ':');
    let hours: i64 = parts.next()?.parse().ok()?;
    let minutes: i64 = parts.next()?.parse().ok()?;
    let rest = parts.next()?.replace(',', ".");
    let seconds: f64 = rest.split_whitespace().next()?.parse().ok()?;
    Some(hours * 3_600_000 + minutes * 60_000 + (seconds * 1000.0).round() as i64)
}

/// A cue's words without `<i>` and `{\an8}` tags, on one line.
fn untagged(text: &str) -> String {
    let mut out = String::new();
    let mut inside = 0u32;
    for c in text.chars() {
        match c {
            '<' | '{' => inside += 1,
            '>' | '}' => inside = inside.saturating_sub(1),
            _ if inside == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The `(start_ms, line)` cues of an SRT file's text.
#[must_use]
pub fn cues(body: &str) -> Vec<(i64, String)> {
    let mut out = vec![];
    let mut lines = body.trim_start_matches('\u{feff}').lines();
    while let Some(line) = lines.next() {
        let Some((from, _)) = line.split_once("-->") else {
            continue;
        };
        let Some(start) = time(from) else { continue };
        let mut said = String::new();
        for line in lines.by_ref() {
            if line.trim().is_empty() {
                break;
            }
            said.push_str(line);
            said.push(' ');
        }
        let said = untagged(&said);
        if !said.is_empty() {
            out.push((start, said));
        }
    }
    out
}

/// Open `lines.db` for writing, creating it first.
pub fn open_writer(path: &Path) -> Result<Connection, ReaderError> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

/// Every subtitle the index holds, by path and title.
pub fn held(conn: &Connection) -> Result<BTreeMap<(String, String), Subtitle>, ReaderError> {
    let mut stmt = conn.prepare("SELECT path, item_id, video, mtime, size FROM subtitle")?;
    let rows = stmt.query_map([], |r| {
        let found = Subtitle {
            path: r.get(0)?,
            item_id: r.get(1)?,
            video: r.get(2)?,
            mtime: r.get(3)?,
            size: r.get(4)?,
        };
        Ok(((found.path.clone(), found.item_id.clone()), found))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Drop the lines `path` holds for `item_id`.
pub fn remove(conn: &Connection, path: &str, item_id: &str) -> Result<(), ReaderError> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM subtitle WHERE path = ?1 AND item_id = ?2",
            [path, item_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else { return Ok(()) };
    conn.execute(
        "DELETE FROM words WHERE rowid IN (SELECT id FROM block WHERE subtitle = ?1)",
        [id],
    )?;
    conn.execute("DELETE FROM block WHERE subtitle = ?1", [id])?;
    conn.execute("DELETE FROM subtitle WHERE id = ?1", [id])?;
    Ok(())
}

/// Write `subtitle`'s lines in place of whatever its path held, in one transaction.
pub fn replace(conn: &Connection, subtitle: &Subtitle, body: &str) -> Result<(), ReaderError> {
    let tx = conn.unchecked_transaction()?;
    remove(&tx, &subtitle.path, &subtitle.item_id)?;
    tx.execute(
        "INSERT INTO subtitle(path, item_id, video, mtime, size) VALUES (?1,?2,?3,?4,?5)",
        params![
            subtitle.path,
            subtitle.item_id,
            subtitle.video,
            subtitle.mtime,
            subtitle.size
        ],
    )?;
    let id = tx.last_insert_rowid();
    let mut blocks: BTreeMap<i64, Vec<(i64, String)>> = BTreeMap::new();
    for (at, line) in cues(body) {
        blocks.entry(at / BLOCK_MS).or_default().push((at, line));
    }
    let mut blocks = blocks.values().peekable();
    while let Some(said) = blocks.next() {
        let stored: Vec<String> = said.iter().map(|(at, line)| format!("{at}\t{line}")).collect();
        // The first cue after the block, for a phrase that runs across the two.
        let next = blocks.peek().and_then(|b| b.first());
        tx.execute(
            "INSERT INTO block(subtitle, cues, next) VALUES (?1,?2,?3)",
            params![
                id,
                stored.join("\n"),
                next.map(|(at, line)| format!("{at}\t{line}"))
            ],
        )?;
        let words: Vec<&str> = said
            .iter()
            .chain(next)
            .map(|(_, line)| line.as_str())
            .collect();
        tx.execute(
            "INSERT INTO words(rowid, text) VALUES (?1,?2)",
            params![tx.last_insert_rowid(), fold(&words.join(" "))],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// The `(start_ms, line)` cues as a block stores them.
fn stored_cues(stored: &str) -> Vec<(i64, &str)> {
    stored
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter_map(|(at, text)| Some((at.parse().ok()?, text)))
        .collect()
}

/// The cues where `words` are said in order, as whole words. A phrase may run on into
/// later cues, and into `next`, the first cue of the following block.
fn spoken(said: &[(i64, &str)], next: Option<(i64, &str)>, words: &[&str]) -> Vec<usize> {
    let mut tokens: Vec<(String, usize)> = vec![];
    for (cue, (_, line)) in said.iter().copied().chain(next).enumerate() {
        tokens.extend(fold(line).split(' ').map(|w| (w.to_string(), cue)));
    }
    let mut found: Vec<usize> = tokens
        .windows(words.len())
        .filter(|run| run.iter().zip(words).all(|((t, _), w)| t == w))
        .map(|run| run[0].1)
        .filter(|&cue| cue < said.len())
        .collect();
    found.dedup();
    found
}

/// The cue holding the most of `words`.
fn closest(said: &[(i64, &str)], words: &[&str]) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for (cue, (_, line)) in said.iter().enumerate() {
        let line = fold(line);
        let held = words.iter().filter(|w| line.split(' ').any(|t| t == **w)).count();
        if held > 0 && best.is_none_or(|(most, _)| held > most) {
            best = Some((held, cue));
        }
    }
    best.map(|(_, cue)| cue)
}

/// Up to `limit` lines holding the words of `query`: where they are said in order first,
/// then blocks that have them all. `item` narrows to one title.
pub fn search(
    path: &Path,
    query: &str,
    item: Option<&str>,
    limit: usize,
) -> Result<Vec<Line>, ReaderError> {
    let folded = fold(query);
    let words: Vec<&str> = folded.split_whitespace().collect();
    if words.is_empty() {
        return Ok(vec![]);
    }
    // Writable, though only read: a write that was killed leaves a journal SQLite must roll back first.
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    // The index matches the phrase itself, so a quote of common words is not lost among
    // the many blocks that merely hold them.
    let phrase = format!("\"{folded}\"");
    let all = words
        .iter()
        .map(|w| format!("\"{w}\""))
        .collect::<Vec<_>>()
        .join(" AND ");
    let mut stmt = conn.prepare(
        "SELECT s.item_id, s.video, b.cues, b.next FROM words \
         JOIN block b ON b.id = words.rowid JOIN subtitle s ON s.id = b.subtitle \
         WHERE words MATCH ?1 AND (?2 IS NULL OR s.item_id = ?2)",
    )?;
    let mut found: Vec<Line> = vec![];
    let mut seen = HashSet::new();
    for (matching, in_order) in [(phrase, true), (all, false)] {
        let mut rows = stmt.query(params![matching, item])?;
        while found.len() < limit {
            let Some(row) = rows.next()? else { break };
            let (item_id, file, stored): (String, String, String) =
                (row.get(0)?, row.get(1)?, row.get(2)?);
            let next: Option<String> = row.get(3)?;
            let said = stored_cues(&stored);
            let next = next.as_deref().and_then(|n| stored_cues(n).first().copied());
            let exact = spoken(&said, next, &words);
            let cues = if in_order {
                exact
            } else if exact.is_empty() {
                closest(&said, &words).into_iter().collect()
            } else {
                vec![]
            };
            for cue in cues {
                let (start_ms, text) = said[cue];
                // Two copies of a title carry the same subtitles.
                if found.len() < limit
                    && seen.insert((item_id.clone(), start_ms / 1000, text.to_string()))
                {
                    found.push(Line {
                        item_id: item_id.clone(),
                        file: file.clone(),
                        start_ms,
                        text: text.to_string(),
                    });
                }
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRT: &str = "\u{feff}1\r\n00:00:01,500 --> 00:00:03,000\r\n<i>It’s Turbo Time!</i>\r\n\r\n2\r\n00:01:40,000 --> 00:01:42,000\r\nPut the cookie\r\ndown.\r\n";

    fn subtitle(path: &str, item: &str) -> Subtitle {
        Subtitle {
            path: path.into(),
            item_id: item.into(),
            video: format!("/movies/{item}.mkv"),
            mtime: 1,
            size: 2,
        }
    }

    #[test]
    fn a_quote_is_found_after_a_write_was_killed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lines.db");
        let conn = open_writer(&path).unwrap();
        replace(&conn, &subtitle("/a.srt", "tt1"), SRT).unwrap();
        // A one-page cache pushes the open write into the file, as a long harvest does.
        conn.execute_batch("PRAGMA cache_size=1; BEGIN").unwrap();
        for n in 0..500 {
            let sql = "INSERT INTO subtitle(path, item_id, video, mtime, size) VALUES (?1,'x',?2,1,1)";
            conn.execute(sql, [format!("/{n}"), "v".repeat(500)]).unwrap();
        }
        // What a killed process leaves behind: the half-written file and its journal.
        let killed = dir.path().join("killed.db");
        std::fs::copy(&path, &killed).unwrap();
        std::fs::copy(dir.path().join("lines.db-journal"), dir.path().join("killed.db-journal")).unwrap();

        assert_eq!(search(&killed, "turbo time", None, 5).unwrap().len(), 1);
    }

    #[test]
    fn a_quote_is_found_by_its_words_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lines.db");
        let conn = open_writer(&path).unwrap();
        for n in 0..700 {
            let body = "00:00:01,000 --> 00:00:02,000\nbe or not, to be to\n";
            replace(&conn, &subtitle(&format!("/{n}.srt"), &format!("tt{n}")), body).unwrap();
        }
        let body = "00:00:01,000 --> 00:00:02,000\nLet's start now.\n\n\
                    00:00:09,000 --> 00:00:10,000\nI love art.\n\n\
                    00:00:29,000 --> 00:00:30,000\nTo be or\n\n\
                    00:00:30,500 --> 00:00:31,000\nnot to be, Škoda.\n";
        replace(&conn, &subtitle("/z.srt", "ttz"), body).unwrap();

        let first = &search(&path, "to be or not to be", None, 5).unwrap()[0];
        assert_eq!((first.item_id.as_str(), first.start_ms), ("ttz", 29_000));
        let art = search(&path, "art", None, 5).unwrap();
        assert_eq!((art.len(), art[0].start_ms), (1, 9_000));
        assert_eq!(search(&path, "skoda", None, 5).unwrap().len(), 1);
        assert!(search(&path, "สวัสดี", None, 5).unwrap().is_empty());
    }

    #[test]
    fn a_quote_leads_to_its_title_and_millisecond() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lines.db");
        let conn = open_writer(&path).unwrap();
        replace(&conn, &subtitle("/a.srt", "imdb:tt1"), SRT).unwrap();

        let found = search(&path, "its turbo time", None, 10).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].start_ms, found[0].text.as_str()), (1500, "It’s Turbo Time!"));
        assert_eq!(search(&path, "cookie down", None, 10).unwrap()[0].start_ms, 100_000);
        assert!(search(&path, "cookie down", Some("imdb:tt2"), 10).unwrap().is_empty());

        // Written again, then removed: neither leaves the old lines behind.
        replace(&conn, &subtitle("/a.srt", "imdb:tt1"), "").unwrap();
        assert!(search(&path, "turbo", None, 10).unwrap().is_empty());
        remove(&conn, "/a.srt", "imdb:tt1").unwrap();
        assert!(held(&conn).unwrap().is_empty());
    }
}
