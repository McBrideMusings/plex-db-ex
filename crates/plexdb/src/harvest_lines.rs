//! `plexdb harvest-lines`: read the English sidecar subtitle beside each title's video into
//! `lines.db`, in the Frame index's directory. Only a new or changed subtitle is read; a
//! title or subtitle that is gone leaves the index. It writes `lines.db` alone.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use plexdb_reader::lines::{self, Subtitle};
use plexdb_store::{Config, StoreError, open_readonly};

use crate::frame_media::local_path;
use crate::frames::FrameConfig;
use crate::steps::{Failure, failure};

pub const NAME: &str = "harvest-lines";
/// A subtitle past this is not text anyone says.
const MAX_BYTES: u64 = 4 << 20;

/// How good a subtitle named `rest` after its video's stem is; `None` for another language.
fn rank(rest: &str) -> Option<u8> {
    let rest = rest.to_lowercase();
    let tags: Vec<&str> = rest.strip_suffix("srt")?.split('.').filter(|t| !t.is_empty()).collect();
    let forced = tags.contains(&"forced");
    let language: Vec<&&str> = tags
        .iter()
        .filter(|t| !["forced", "sdh", "hi", "cc"].contains(*t))
        .collect();
    // `en-US` and `en_GB` are English.
    let english = tags.iter().any(|t| {
        let base = t.split(['-', '_']).next().unwrap_or(t);
        ["en", "eng", "english"].contains(&base)
    });
    if !english && !language.is_empty() {
        return None;
    }
    // `hi` alone is most often an English track for the hard of hearing, and sometimes
    // Hindi, which `hindi` tells apart by its script.
    Some(if !english && tags.contains(&"hi") {
        3
    } else if forced {
        2
    } else if english {
        0
    } else {
        1
    })
}

/// The best subtitle among `names`, a folder's files, for the video whose stem is `stem`.
fn pick<'a>(names: &'a [String], stem: &str) -> Option<&'a String> {
    names
        .iter()
        .filter_map(|name| {
            let rest = name.strip_prefix(stem)?.strip_prefix('.')?;
            let rest_is_srt = rest.to_lowercase().ends_with("srt");
            rest_is_srt.then(|| rank(rest)).flatten().map(|r| (r, name))
        })
        .min()
        .map(|(_, name)| name)
}

/// The text of a subtitle: by its byte order mark, else UTF-8, else Windows-1252, which
/// older files are.
fn decode(data: &[u8]) -> String {
    if let Some((encoding, _)) = encoding_rs::Encoding::for_bom(data) {
        return encoding.decode(data).0.into_owned();
    }
    match std::str::from_utf8(data) {
        Ok(text) => text.to_string(),
        Err(_) => encoding_rs::WINDOWS_1252.decode(data).0.into_owned(),
    }
}

/// Whether `text` is written in Devanagari.
fn hindi(text: &str) -> bool {
    text.chars().any(|c| ('\u{900}'..='\u{97f}').contains(&c))
}

/// What one pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub read: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub unreadable: usize,
}

/// Bring `lines.db` at `path` in step with `parts`, `(item_id, Plex's file)`.
pub fn harvest(
    path: &Path,
    parts: &[(String, String)],
    media_dir: &Path,
    source_roots: &[String],
) -> Result<Tally, Failure> {
    let reader = |err: plexdb_reader::ReaderError| Failure::Failed(err.to_string());
    let conn = lines::open_writer(path).map_err(reader)?;
    let held: BTreeMap<(String, String), Subtitle> = lines::held(&conn).map_err(reader)?;
    let mut tally = Tally::default();
    let mut folders: HashMap<std::path::PathBuf, Option<Vec<String>>> = HashMap::new();
    let mut kept: HashSet<(String, String)> = HashSet::new();
    // What cannot be looked at keeps what it had: a wrong root or an unmounted share must
    // not empty the index.
    let keep = |kept: &mut HashSet<(String, String)>, file: &str| {
        kept.extend(
            held.iter()
                .filter(|(_, s)| s.video == file)
                .map(|(key, _)| key.clone()),
        );
    };
    let mut mapped = 0usize;
    for (item_id, file) in parts {
        let Ok(video) = local_path(media_dir, file, source_roots) else {
            tally.unreadable += 1;
            keep(&mut kept, file);
            continue;
        };
        let (Some(folder), Some(stem)) = (video.parent(), video.file_stem().and_then(|s| s.to_str()))
        else {
            continue;
        };
        let names = folders.entry(folder.to_path_buf()).or_insert_with(|| {
            let entries = fs::read_dir(folder).ok()?;
            Some(
                entries
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect(),
            )
        });
        let Some(names) = names else {
            // A folder that cannot be listed (an unmounted share) keeps what it had.
            tally.unreadable += 1;
            keep(&mut kept, file);
            continue;
        };
        mapped += 1;
        let Some(name) = pick(names, stem) else {
            continue;
        };
        let found = folder.join(name);
        let Ok(meta) = fs::metadata(&found) else {
            tally.unreadable += 1;
            keep(&mut kept, file);
            continue;
        };
        let key = found.to_string_lossy().into_owned();
        let subtitle = Subtitle {
            path: key.clone(),
            item_id: item_id.clone(),
            video: file.clone(),
            mtime: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as i64),
            size: meta.len() as i64,
        };
        let key = (key, item_id.clone());
        kept.insert(key.clone());
        if held.get(&key) == Some(&subtitle) {
            tally.unchanged += 1;
            continue;
        }
        if meta.len() > MAX_BYTES {
            tally.unreadable += 1;
            continue;
        }
        match fs::read(&found) {
            Ok(data) => {
                let text = decode(&data);
                // Held with no lines, so it is not read again every night.
                let text = if hindi(&text) { "" } else { &text };
                lines::replace(&conn, &subtitle, text).map_err(reader)?;
                tally.read += 1;
            }
            Err(_) => tally.unreadable += 1,
        }
    }
    if mapped == 0 {
        return Err(Failure::Failed(
            "no title's folder could be read; check PLEXDB_MEDIA_DIR and PLEX_SOURCE_ROOTS".into(),
        ));
    }
    for gone in held.keys().filter(|key| !kept.contains(*key)) {
        lines::remove(&conn, &gone.0, &gone.1).map_err(reader)?;
        tally.removed += 1;
    }
    Ok(tally)
}

pub fn run(args: &[String]) -> Result<(), Failure> {
    if let Some(extra) = args.first() {
        return Err(Failure::Usage(format!("{NAME} takes no arguments, got {extra}")));
    }
    let frames = FrameConfig::from_env().map_err(failure)?;
    let (Some(dir), Some(media_dir)) = (frames.frames_dir, frames.media_dir) else {
        return Err(Failure::Config(
            "harvest-lines needs PLEXDB_FRAMES_DIR and PLEXDB_MEDIA_DIR".into(),
        ));
    };
    if frames.source_roots.is_empty() {
        return Err(Failure::Config(
            "PLEX_SOURCE_ROOTS is not set, so Plex's file paths cannot be mapped".into(),
        ));
    }
    let config = Config::from_env().map_err(failure)?;
    let sql = |err: rusqlite::Error| failure(StoreError::Store(err.to_string()));
    let parts: Vec<(String, String)> = {
        let conn = open_readonly(&config.store_path).map_err(failure)?;
        let mut stmt = conn
            .prepare("SELECT item_id, file FROM media_part ORDER BY item_id, part_id")
            .map_err(sql)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(sql)?;
        rows.collect::<Result<_, _>>().map_err(sql)?
    };
    // A store with no parts is a failed walk, not an emptied library.
    if parts.is_empty() {
        return Err(Failure::Failed(
            "the store lists no media parts; run walk and media-walk first".into(),
        ));
    }
    let tally = harvest(&dir.join("lines.db"), &parts, &media_dir, &frames.source_roots)?;
    println!(
        "{NAME}: {} read, {} unchanged, {} removed, {} unreadable",
        tally.read, tally.unchanged, tally.removed, tally.unreadable
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_english_subtitle_beside_a_video_is_picked() {
        let names: Vec<String> = [
            "Film.fr.srt",
            "Film.en.forced.srt",
            "Film.en.sdh.srt",
            "Film.srt",
            "Film 2.en.srt",
            "Film.mkv",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(pick(&names, "Film").map(String::as_str), Some("Film.en.sdh.srt"));
        assert_eq!(rank("hi.srt"), Some(3));
        assert_eq!(rank("fr.hi.srt"), None);
        assert_eq!(rank("en-US.srt"), Some(0));
        assert_eq!(decode(b"don\x92t"), "don’t");
        assert_eq!(decode(b"\xff\xfeh\0i\0"), "hi");
        assert!(hindi("नमस्ते") && !hindi("Hello"));
        assert_eq!(rank("en.hi.srt"), Some(0));
    }

    #[test]
    fn only_a_new_or_changed_subtitle_is_read_and_a_gone_one_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let movies = dir.path().join("media");
        fs::create_dir_all(&movies).unwrap();
        fs::write(movies.join("A.mkv"), "").unwrap();
        fs::write(movies.join("A.en.srt"), "1\n00:00:01,000 --> 00:00:02,000\nHello\n").unwrap();
        let index = dir.path().join("lines.db");
        let parts = vec![("imdb:tt1".to_string(), "/plex/A.mkv".to_string())];
        let roots = vec!["/plex".to_string()];

        let first = harvest(&index, &parts, &movies, &roots).unwrap();
        assert_eq!((first.read, first.unchanged), (1, 0));
        let again = harvest(&index, &parts, &movies, &roots).unwrap();
        assert_eq!((again.read, again.unchanged), (0, 1));
        // Two titles of one file each keep their lines, and a wrong root removes nothing.
        let two = vec![parts[0].clone(), ("imdb:tt2".into(), "/plex/A.mkv".into())];
        assert_eq!(harvest(&index, &two, &movies, &roots).unwrap().read, 1);
        assert_eq!(harvest(&index, &two, &movies, &roots).unwrap().unchanged, 2);
        assert!(harvest(&index, &two, &movies, &["/other".to_string()]).is_err());
        assert_eq!(harvest(&index, &two, &movies, &roots).unwrap().unchanged, 2);
        assert_eq!(harvest(&index, &parts, &movies, &roots).unwrap().removed, 1);
        fs::remove_file(movies.join("A.en.srt")).unwrap();
        assert_eq!(harvest(&index, &parts, &movies, &roots).unwrap().removed, 1);
    }
}
