//! The queue the account's devices share: the one that plays keeps it on the server, whole once
//! and then as edits, and the others show it from there.

use std::collections::HashSet;

use anyhow::{Context as _, Result};
use music::connect::{Collection, QueuedTrack, Snapshot};
use serde::{Deserialize, Serialize};

/// The longest queue the server keeps.
pub(super) const LIMIT: usize = 10_000;
/// How many songs before the current one a longer queue keeps.
const PAST: usize = 1_000;
/// An edit that puts more songs in than this, and than half of the queue, is sent as a whole queue.
const EDIT_LIMIT: usize = 200;

/// What put a song into the queue. The collection's own songs carry none, and neither do those of
/// a tag this app does not know.
const NEXT: &str = "next";
const SMART: &str = "smart";
const ENDLESS: &str = "endless";

/// One place in the shared queue, with the song's place before shuffling.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Entry {
    pub key: String,
    pub id: String,
    pub order: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tag: String,
}

/// The collection a queue was started from.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Source {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
}

/// The one device the others show and steer. `number` grows whenever another one takes over.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Active {
    pub device_id: String,
    pub number: i64,
    pub queue_version: i64,
}

/// Takes `remove` entries out at `at` and puts `insert` there.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Splice {
    pub at: usize,
    pub remove: usize,
    pub insert: Vec<Entry>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Edit {
    pub number: i64,
    pub base: i64,
    pub version: i64,
    pub splices: Vec<Splice>,
}

/// A whole queue as the main device sends it.
#[derive(Serialize)]
pub(super) struct Upload<'a> {
    pub version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'a Source>,
    pub entries: &'a [Entry],
}

/// The main device's queue. `number` is the one that device had when it sent it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub(super) struct Shared {
    pub number: i64,
    pub version: i64,
    pub source: Option<Source>,
    #[serde(rename = "entry")]
    pub entries: Vec<Entry>,
}

impl Shared {
    /// Reads the answer of `connectQueue`.
    pub fn read(answer: &mut serde_json::Value) -> Result<Self> {
        serde_json::from_value(answer["connectQueue"].take()).context("cannot read the queue")
    }

    /// Carries out `edit`, saying whether it was made on this very queue.
    pub fn apply(&mut self, edit: Edit) -> bool {
        if edit.number != self.number || edit.base != self.version {
            return false;
        }
        for splice in edit.splices {
            let end = splice.at.saturating_add(splice.remove);
            if end > self.entries.len() {
                return false;
            }
            self.entries.splice(splice.at..end, splice.insert);
        }
        self.version = edit.version;
        true
    }

    /// The place of the occurrence `key`, or of the copy of the song `id` nearest to `index` when
    /// the queue and the device's report do not fit together for a moment.
    pub fn place(&self, key: &str, id: &str, index: usize) -> Option<usize> {
        self.position(key).or_else(|| {
            let songs = self.entries.iter().enumerate();
            songs
                .filter(|(_, entry)| entry.id == id)
                .map(|(at, _)| at)
                .min_by_key(|at| at.abs_diff(index))
        })
    }

    pub fn position(&self, key: &str) -> Option<usize> {
        self.entries.iter().position(|entry| entry.key == key)
    }

    pub fn context(&self) -> Option<Collection> {
        context_of(self.source.as_ref(), &self.entries)
    }
}

/// What turns `old` into `new`, or `None` when it is simpler to send all of it.
pub(super) fn splices(old: &[Entry], new: &[Entry]) -> Option<Vec<Splice>> {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let before = &old[head..old.len() - tail];
    let after = &new[head..new.len() - tail];
    if before.is_empty() && after.is_empty() {
        return Some(Vec::new());
    }
    if let Some(moved) = moved(before, after, head) {
        return Some(moved);
    }
    if after.len() > EDIT_LIMIT && after.len() > new.len() / 2 {
        return None;
    }
    Some(vec![Splice {
        at: head,
        remove: before.len(),
        insert: after.to_vec(),
    }])
}

/// The two splices of one song that moved from one end of a stretch to the other, which would
/// otherwise bring along every song it passed.
fn moved(before: &[Entry], after: &[Entry], head: usize) -> Option<Vec<Splice>> {
    if before.len() != after.len() || before.len() < 3 {
        return None;
    }
    let end = head + before.len() - 1;
    let (first, last) = (before.first()?, before.last()?);
    let (from, to, song) =
        if first.key == after.last()?.key && before[1..] == after[..after.len() - 1] {
            (head, end, after.last()?)
        } else if last.key == after.first()?.key && before[..before.len() - 1] == after[1..] {
            (end, head, after.first()?)
        } else {
            return None;
        };
    Some(vec![
        Splice {
            at: from,
            remove: 1,
            insert: Vec::new(),
        },
        Splice {
            at: to,
            remove: 0,
            insert: vec![song.clone()],
        },
    ])
}

/// The queue of `now` as the server keeps it, with the place of the current song. `None` while
/// nothing plays.
pub(super) fn entries_of(now: &Snapshot) -> Option<(Vec<Entry>, usize)> {
    let track = now.track.as_ref()?;
    // a song that shuffle lined up again is in the history too, and is only kept ahead
    let mut seen = HashSet::new();
    let mut once = |row: &&QueuedTrack| row.uid.is_empty() || seen.insert(row.uid.clone());
    let ahead: Vec<_> = [track]
        .into_iter()
        .chain(&now.upcoming)
        .filter(&mut once)
        .collect();
    let past: Vec<_> = now.previous.iter().filter(&mut once).collect();

    let at = past.len();
    let from = window_start(at + ahead.len(), at, LIMIT, PAST);
    let mut last = -1.;
    let entries = past
        .into_iter()
        .chain(ahead)
        .skip(from)
        .take(LIMIT)
        .map(|row| {
            // a song the collection lacks goes half a step behind the one before it
            let order = row.place.map_or(last + 0.5, f64::from);
            if row.place.is_some() {
                last = order;
            }
            Entry {
                key: match row.uid.is_empty() {
                    true => format!("sonora-{:016x}", fastrand::u64(..)),
                    false => row.uid.clone(),
                },
                id: row.id.clone(),
                order,
                tag: match row {
                    row if row.queued => NEXT.to_owned(),
                    row if row.recommended => SMART.to_owned(),
                    row if row.suggested => ENDLESS.to_owned(),
                    _ => String::new(),
                },
            }
        })
        .collect();
    Some((entries, at - from))
}

/// Where the part of a queue of `len` songs starts that holds `limit` of them, with `past` before
/// the one at `at`.
pub(super) fn window_start(len: usize, at: usize, limit: usize, past: usize) -> usize {
    at.saturating_sub(past).min(len.saturating_sub(limit))
}

/// The entries as rows of a queue whose song at `at` plays. Their places are counted anew, without
/// the songs the collection lacks.
pub(super) fn rows_of(entries: &[Entry], at: usize) -> Vec<QueuedTrack> {
    // one that was moved in among the others has become one of them
    let trailing = entries
        .iter()
        .rposition(|entry| entry.tag != ENDLESS)
        .map_or(0, |last| last + 1);
    let endless =
        |index: usize| entries[index].tag == ENDLESS && (index <= at || index >= trailing);
    let mut own: Vec<usize> = (0..entries.len())
        .filter(|at| !matches!(entries[*at].tag.as_str(), NEXT | SMART) && !endless(*at))
        .collect();
    own.sort_by(|a, b| entries[*a].order.total_cmp(&entries[*b].order));
    let mut places = vec![None; entries.len()];
    for (place, at) in (0..).zip(own) {
        places[at] = Some(place);
    }
    entries
        .iter()
        .zip(places)
        .enumerate()
        .map(|(index, (entry, place))| QueuedTrack {
            uid: entry.key.clone(),
            queued: entry.tag == NEXT,
            recommended: entry.tag == SMART,
            suggested: endless(index),
            place,
            ..QueuedTrack::new(entry.id.clone(), false)
        })
        .collect()
}

/// How the server names `context`, or `None` for one it has no name for.
pub(super) fn source_of(context: Option<&Collection>) -> Option<Source> {
    let (kind, id) = match context? {
        Collection::Album(id) => ("album", id.as_str()),
        Collection::Playlist(id) => ("playlist", id.as_str()),
        Collection::Radio(id) => ("radio", id.as_str()),
        Collection::CollectionRadio(..) => ("radio", ""),
        Collection::Saved => return None,
    };
    Some(Source {
        kind: kind.to_owned(),
        id: id.to_owned(),
        name: String::new(),
    })
}

/// The collection `source` names. A radio that names no song goes on from the last of `entries`.
pub(super) fn context_of(source: Option<&Source>, entries: &[Entry]) -> Option<Collection> {
    let source = source?;
    let id = source.id.clone();
    match source.kind.as_str() {
        "album" if !id.is_empty() => Some(Collection::Album(id)),
        "playlist" if !id.is_empty() => Some(Collection::Playlist(id)),
        "radio" if !id.is_empty() => Some(Collection::Radio(id)),
        "radio" => Some(Collection::Radio(entries.last()?.id.clone())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use music::connect::{QueuedTrack, Snapshot};

    use super::{Edit, Entry, LIMIT, PAST, Shared, entries_of, rows_of, splices};

    fn entries(keys: &str) -> Vec<Entry> {
        keys.chars()
            .enumerate()
            .map(|(at, key)| Entry {
                key: key.to_string(),
                id: key.to_string(),
                order: at as f64,
                tag: String::new(),
            })
            .collect()
    }

    fn keys(entries: &[Entry]) -> String {
        entries.iter().map(|entry| entry.key.as_str()).collect()
    }

    /// The places stay with the songs, as they do when a shuffled queue is edited.
    fn rearranged(old: &[Entry], keys: &str) -> Vec<Entry> {
        keys.chars()
            .map(|key| {
                let known = old.iter().find(|entry| entry.key == key.to_string());
                known
                    .cloned()
                    .unwrap_or_else(|| entries(&key.to_string()).remove(0))
            })
            .collect()
    }

    fn snapshot(songs: usize, at: usize) -> Snapshot {
        let mut rows: Vec<_> = (0..songs)
            .map(|index| QueuedTrack {
                uid: format!("k{index}"),
                place: u32::try_from(index).ok(),
                ..QueuedTrack::new(index.to_string(), false)
            })
            .collect();
        let upcoming = rows.split_off(at + 1);
        Snapshot {
            track: rows.pop(),
            previous: rows,
            upcoming,
            ..Snapshot::default()
        }
    }

    #[test]
    fn an_edit_turns_one_queue_into_the_other() {
        let old = entries("abcdefgh");
        for new in [
            "abcdefgh",
            "acdefgh",
            "abxycdefgh",
            "bcdefgah",
            "habcdefg",
            "",
        ] {
            let new = rearranged(&old, new);
            let mut shared = Shared {
                number: 7,
                version: 1,
                source: None,
                entries: old.clone(),
            };
            let edit = Edit {
                number: 7,
                base: 1,
                version: 2,
                splices: splices(&old, &new).unwrap(),
            };
            assert!(shared.apply(edit));
            assert_eq!(shared.entries, new);
        }
    }

    #[test]
    fn a_song_that_moved_far_brings_nothing_along() {
        let old = entries("abcdefgh");
        let moved = splices(&old, &rearranged(&old, "bcdefgah")).unwrap();
        assert_eq!(
            moved
                .iter()
                .map(|splice| splice.insert.len())
                .sum::<usize>(),
            1
        );
    }

    #[test]
    fn an_edit_of_another_queue_is_refused() {
        let mut shared = Shared {
            number: 7,
            version: 3,
            source: None,
            entries: entries("ab"),
        };
        for (number, base) in [(6, 3), (7, 2)] {
            let edit = Edit {
                number,
                base,
                version: 4,
                splices: Vec::new(),
            };
            assert!(!shared.apply(edit));
        }
        assert_eq!(keys(&shared.entries), "ab");
    }

    #[test]
    fn a_new_order_of_a_long_queue_is_sent_whole() {
        let old: Vec<_> = (0..1_000)
            .map(|at| Entry {
                key: at.to_string(),
                ..Entry::default()
            })
            .collect();
        let new: Vec<_> = old.iter().rev().cloned().collect();
        assert_eq!(splices(&old, &new), None);
    }

    #[test]
    fn rows_keep_their_marks_and_places_through_the_server() {
        let mut now = snapshot(5, 1);
        // shuffled, with a song played next, a pick among the others and two behind them
        now.upcoming.swap(0, 2);
        now.upcoming.insert(
            0,
            QueuedTrack {
                uid: "next".to_owned(),
                ..QueuedTrack::new("n".to_owned(), true)
            },
        );
        let pick = |uid: &str, recommended| QueuedTrack {
            uid: uid.to_owned(),
            recommended,
            suggested: !recommended,
            ..QueuedTrack::new("s".to_owned(), false)
        };
        now.upcoming.insert(2, pick("mixed", true));
        now.upcoming
            .extend([pick("more", false), pick("last", false)]);

        let (entries, at) = entries_of(&now).unwrap();
        let rows = rows_of(&entries, at);

        assert_eq!(at, 1);
        assert_eq!(rows[at], now.track.unwrap());
        assert_eq!(rows[at + 1..], now.upcoming);
    }

    #[test]
    fn a_song_lined_up_again_is_kept_once() {
        let mut now = snapshot(4, 2);
        now.upcoming.push(now.previous[0].clone());
        let (entries, at) = entries_of(&now).unwrap();
        assert_eq!((keys(&entries).as_str(), at), ("k1k2k3k0", 1));
    }

    #[test]
    fn a_queue_longer_than_the_server_keeps_is_cut_around_the_song() {
        let (entries, at) = entries_of(&snapshot(LIMIT + 5_000, 4_000)).unwrap();
        assert_eq!((entries.len(), at), (LIMIT, PAST));
        assert_eq!(entries[at].id, "4000");
        let shared = Arc::new(Shared {
            entries,
            ..Shared::default()
        });
        assert_eq!(shared.place("gone", "4002", 0), Some(PAST + 2));
    }
}
