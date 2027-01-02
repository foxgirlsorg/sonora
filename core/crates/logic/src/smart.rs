//! The rules of smart shuffle, which mixes songs like the listener's own in with them. Tenko follows
//! the same ones, so a queue goes on alike wherever it plays.
//! [`crate::queue::Order`] decides where the songs go, and this decides which ones they are.

use std::collections::HashSet;

use anyhow::{Context as _, Result};
use music::features::{AiMarks, Radio, SoundAlikes};
use music::{Features, Track};

use crate::ai::drop_marked;

/// How many songs like one of the listener's are asked for to pick from.
const ALIKES: usize = 40;
/// How many songs like a recent one keep a queue going that never ends. It is more than the queue
/// takes, since many of them were heard already.
const ONWARD: usize = 100;
/// The pick is one of this many that sound closest, so it is not always the same one.
const CLOSEST: usize = 8;

/// A place in the queue that takes a recommendation: right behind the occurrence `uid`, which plays
/// the song `id` it is to sound like.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Spot {
    pub uid: String,
    pub id: String,
}

/// Whether a provider with `features` can recommend songs to mix in. A radio alone is not
/// enough, since a server may fill one with songs picked at random.
pub fn offered(features: &Features) -> bool {
    features.has::<dyn SoundAlikes>()
}

/// The songs that sound like the one at each of `spots`, the closest first.
pub(crate) async fn alike(
    features: &Features,
    spots: &[Spot],
    skip_ai: bool,
) -> Result<Vec<(String, Vec<Track>)>> {
    let alikes = features
        .get::<dyn SoundAlikes>()
        .context("the provider recommends no songs")?;
    let mut found = Vec::with_capacity(spots.len());
    for spot in spots {
        let mut tracks = alikes.sound_alikes(&spot.id, ALIKES).await?;
        if skip_ai {
            drop_marked(features.get::<dyn AiMarks>(), &mut tracks).await;
        }
        found.push((spot.uid.clone(), tracks));
    }
    Ok(found)
}

/// Songs that keep a queue of the songs `queued` going. Everything like the first of `seeds` may be in
/// it already, and then the next one leads on.
pub(crate) async fn onward(
    features: &Features,
    seeds: &[String],
    queued: &[Track],
    skip_ai: bool,
) -> Result<Vec<Track>> {
    let mut known = Vec::new();
    for seed in seeds {
        let mut tracks = like(features, seed).await?;
        if skip_ai {
            drop_marked(features.get::<dyn AiMarks>(), &mut tracks).await;
        }
        if !fresh(&tracks, queued).is_empty() {
            return Ok(tracks);
        }
        known.append(&mut tracks);
    }
    Ok(known)
}

/// The songs that sound like `seed`, or its radio when the provider knows none.
async fn like(features: &Features, seed: &str) -> Result<Vec<Track>> {
    if let Some(alikes) = features.get::<dyn SoundAlikes>() {
        match alikes.sound_alikes(seed, ONWARD).await {
            Ok(tracks) if !tracks.is_empty() => return Ok(tracks),
            Ok(_) => {}
            Err(error) => log::warn!("autoplay: nothing sounds like {seed}: {error:#}"),
        }
    }
    let radio = features
        .get::<dyn Radio>()
        .context("the provider seeds no radio")?;
    Ok(radio.track_radio(seed, None).await?.0)
}

/// The playable songs of `found` that `queue` lacks, also as the same song from another album.
pub(crate) fn fresh<'a>(found: &[Track], queue: impl IntoIterator<Item = &'a Track>) -> Vec<Track> {
    let title = |track: &Track| (track.name.to_lowercase(), track.artists.to_lowercase());
    let mut ids = HashSet::new();
    let mut titles = HashSet::new();
    for track in queue {
        ids.insert(track.id.clone());
        titles.insert(title(track));
    }
    found
        .iter()
        .filter(|track| track.playable && track.id.is_some())
        .filter(|track| ids.insert(track.id.clone()) && titles.insert(title(track)))
        .cloned()
        .collect()
}

/// One of the closest of `found` that `queue` lacks.
pub(crate) fn pick<'a>(
    found: &[Track],
    queue: impl IntoIterator<Item = &'a Track>,
) -> Option<Track> {
    let mut fresh = fresh(found, queue);
    fresh.truncate(CLOSEST);
    (!fresh.is_empty()).then(|| fresh.swap_remove(fastrand::usize(..fresh.len())))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anyhow::Result;
    use async_trait::async_trait;
    use music::features::{Radio, SoundAlikes};
    use music::{Features, Track, TrackId};

    use super::{CLOSEST, Spot, alike, fresh, offered, onward, pick};

    /// Answers a song named after how it was asked for one.
    struct Provider;

    fn song(id: &str) -> Track {
        Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: id.to_owned(),
            playable: true,
            ..Track::default()
        }
    }

    fn names(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|track| track.name.as_str()).collect()
    }

    fn features() -> Features {
        Features::default()
            .with::<dyn Radio>(Arc::new(Provider))
            .with::<dyn SoundAlikes>(Arc::new(Provider))
    }

    #[async_trait]
    impl Radio for Provider {
        async fn track_radio(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<(Vec<Track>, Option<String>)> {
            Ok((vec![song("random")], None))
        }
    }

    #[async_trait]
    impl SoundAlikes for Provider {
        async fn sound_alikes(&self, track_id: &str, _: usize) -> Result<Vec<Track>> {
            Ok(match track_id {
                "unknown" => Vec::new(),
                id => vec![song(&format!("like-{id}"))],
            })
        }
    }

    #[test]
    fn a_radio_alone_offers_no_smart_shuffle() {
        let radio = Features::default().with::<dyn Radio>(Arc::new(Provider));
        assert!(!offered(&radio));
        assert!(offered(&features()));
    }

    #[test]
    fn every_spot_gets_songs_like_the_one_it_follows() {
        let spots = ["a", "b"].map(|id| Spot {
            uid: format!("uid-{id}"),
            id: id.to_owned(),
        });
        let found = futures::executor::block_on(alike(&features(), &spots, false)).unwrap();
        assert_eq!(found[0].0, "uid-a");
        assert_eq!(names(&found[0].1), ["like-a"]);
        assert_eq!(names(&found[1].1), ["like-b"]);
    }

    #[test]
    fn another_song_leads_on_once_everything_like_the_first_is_queued() {
        let seeds = ["a", "b", "c"].map(str::to_owned);
        let on = |queued: &[Track]| {
            futures::executor::block_on(onward(&features(), &seeds, queued, false)).unwrap()
        };
        assert_eq!(names(&on(&[song("like-a")])), ["like-b"]);
        let all = ["like-a", "like-b", "like-c"].map(song);
        assert_eq!(names(&on(&all)), ["like-a", "like-b", "like-c"]);
    }

    #[test]
    fn a_song_nothing_sounds_like_goes_on_with_its_radio() {
        let seeds = ["unknown".to_owned()];
        let found = futures::executor::block_on(onward(&features(), &seeds, &[], false)).unwrap();
        assert_eq!(names(&found), ["random"]);
    }

    #[test]
    fn the_same_song_from_another_album_is_no_new_one() {
        let single = Track {
            name: "A".to_owned(),
            ..song("single")
        };
        let found = [song("a"), single, song("b"), song("b")];
        assert_eq!(names(&fresh(&found, &[song("a")])), ["b"]);
    }

    #[test]
    fn a_pick_is_one_of_the_closest() {
        let found: Vec<_> = (0..40).map(|at| song(&at.to_string())).collect();
        for _ in 0..50 {
            let at: usize = pick(&found, &found[..2]).unwrap().name.parse().unwrap();
            assert!((2..2 + CLOSEST).contains(&at));
        }
        assert_eq!(pick(&found, &found), None);
    }
}
