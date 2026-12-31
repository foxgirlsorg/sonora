//! The rules of smart shuffle, which mixes songs a shuffled collection lacks in with its own.
//! [`crate::queue::Order`] decides where they go, and this decides where they come from.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use music::features::{CollectionRadio, Radio, SmartShuffle, SoundAlikes};
use music::{Features, MusicApi, RadioSeed, Track};

use crate::station::{self, dry_after, ran_dry};

/// How many songs like one of the collection's a draw asks for.
const ALIKES: usize = 25;
/// How many songs like the current one keep a queue going that never ends. It is more than the
/// queue takes, since many of them were heard already.
const ONWARD: usize = 100;

/// What recommendations are drawn for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mixed {
    /// A playlist by its provider's id.
    Playlist(String),
    /// Songs by their provider's ids, for a collection no provider builds a radio from, such as
    /// the saved songs.
    Songs(Vec<String>),
}

/// Where the next recommendations come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Source {
    /// The provider's own recommendations, or the radio when it has none.
    #[default]
    Provider,
    /// The collection's radio, from its start or from a continuation.
    Radio(Option<station::Next>),
}

/// How far the recommendations for one collection have been drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Supply {
    next: Option<Source>,
    /// How many draws in a row brought nothing new.
    dry: u8,
    /// Whether anything new came since the supply last started from its beginning.
    fruitful: bool,
}

impl Default for Supply {
    fn default() -> Self {
        Self {
            next: Some(Source::default()),
            dry: 0,
            fruitful: false,
        }
    }
}

impl Supply {
    /// A supply there is nothing to draw from.
    pub fn spent() -> Self {
        Self {
            next: None,
            ..Self::default()
        }
    }

    /// What to draw from next, or `None` once nothing new is left.
    pub fn next(&self) -> Option<&Source> {
        self.next.as_ref()
    }

    /// Notes a draw that brought `fresh` songs the queue had not heard and goes on at `next`. A
    /// supply that ran out starts over, since the radio is seeded differently each time, unless
    /// the whole of it brought nothing new.
    pub fn landed(&mut self, fresh: usize, next: Option<Source>) {
        self.dry = dry_after(self.dry, fresh);
        self.fruitful |= fresh > 0;
        self.next = match next {
            _ if ran_dry(self.dry) => None,
            None if self.fruitful => {
                self.fruitful = false;
                Some(Source::default())
            }
            next => next,
        };
    }
}

/// A radio of nothing but songs that sound like its seed, so a collection's recommendations are
/// blended from them the way its radio is.
struct Alike(Arc<dyn SoundAlikes>);

#[async_trait]
impl Radio for Alike {
    async fn track_radio(
        &self,
        track_id: &str,
        _from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        Ok((self.0.sound_alikes(track_id, ALIKES).await?, None))
    }
}

/// Whether a provider with `features` can recommend songs to mix in. A radio alone is not
/// enough, since a server may fill one with songs picked at random.
pub fn offered(features: &Features) -> bool {
    features.has::<dyn SmartShuffle>() || features.has::<dyn SoundAlikes>()
}

/// What the recommendations are blended from: the songs that sound like the collection's, or the
/// provider's radio where it cannot tell.
pub(crate) fn blended(features: &Features) -> Option<Arc<dyn Radio>> {
    match features.get::<dyn SoundAlikes>() {
        Some(alikes) => Some(Arc::new(Alike(alikes))),
        None => features.get::<dyn Radio>(),
    }
}

/// Songs that keep a queue going after `seed`: the ones that sound like it, or its radio for a song
/// the provider knows nothing like.
pub(crate) async fn onward(features: &Features, seed: &str) -> Result<Vec<Track>> {
    if let Some(alikes) = features.get::<dyn SoundAlikes>() {
        match alikes.sound_alikes(seed, ONWARD).await {
            Ok(tracks) if !tracks.is_empty() => return Ok(tracks),
            Ok(_) => {}
            Err(error) => log::warn!("smart shuffle: nothing sounds like {seed}: {error:#}"),
        }
    }
    let radio = features
        .get::<dyn Radio>()
        .context("the provider seeds no radio")?;
    Ok(radio.track_radio(seed, None).await?.0)
}

/// Draws recommendations for `mixed` from `source`, with where the next ones come from. The
/// provider's own come first, and the radio of the collection follows them or stands in when
/// there are none.
pub async fn draw(
    client: &dyn MusicApi,
    features: &Features,
    mixed: &Mixed,
    source: Source,
) -> Result<(Vec<Track>, Option<Source>)> {
    let from = match source {
        Source::Radio(from) => from,
        Source::Provider => {
            if let Mixed::Playlist(id) = mixed
                && let Some(tracks) = recommended(features, id).await
            {
                let next = blended(features).map(|_| Source::Radio(None));
                return Ok((tracks, next));
            }
            None
        }
    };
    let radio = blended(features).context("the provider recommends no songs")?;
    let (tracks, next) = match mixed {
        Mixed::Playlist(id) => {
            let native = features.get::<dyn CollectionRadio>();
            station::collection_radio(
                client,
                &*radio,
                native.as_deref(),
                RadioSeed::Playlist,
                id,
                from.as_ref(),
            )
            .await?
        }
        Mixed::Songs(songs) => station::songs_radio(&*radio, songs, from.as_ref()).await?,
    };
    Ok((tracks, next.map(|next| Source::Radio(Some(next)))))
}

/// The provider's own recommendations for a playlist, or `None` when it has none to give.
async fn recommended(features: &Features, playlist_id: &str) -> Option<Vec<Track>> {
    let smart = features.get::<dyn SmartShuffle>()?;
    match smart.recommendations(playlist_id).await {
        Ok(tracks) => Some(tracks).filter(|tracks| !tracks.is_empty()),
        Err(error) => {
            log::warn!("smart shuffle: no recommendations for {playlist_id}: {error:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use anyhow::Result;
    use async_trait::async_trait;
    use music::features::{Radio, SoundAlikes};
    use music::{Features, Track, TrackId};

    use super::{Source, Supply, blended, offered};
    use crate::station::{DRY_LIMIT, songs_radio};

    /// Answers a song named after how it was asked for one.
    struct Provider;

    fn song(id: String) -> Track {
        Track {
            id: Some(TrackId::Provider(id)),
            playable: true,
            ..Track::default()
        }
    }

    #[async_trait]
    impl Radio for Provider {
        async fn track_radio(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<(Vec<Track>, Option<String>)> {
            Ok((vec![song("random".to_owned())], None))
        }
    }

    #[async_trait]
    impl SoundAlikes for Provider {
        async fn sound_alikes(&self, track_id: &str, _: usize) -> Result<Vec<Track>> {
            Ok(vec![song(format!("like-{track_id}"))])
        }
    }

    #[test]
    fn a_radio_alone_offers_no_smart_shuffle() {
        let radio = Features::default().with::<dyn Radio>(Arc::new(Provider));
        assert!(!offered(&radio));
        assert!(offered(&radio.with::<dyn SoundAlikes>(Arc::new(Provider))));
    }

    #[test]
    fn recommendations_come_from_songs_that_sound_alike_over_the_radio() {
        let features = Features::default()
            .with::<dyn Radio>(Arc::new(Provider))
            .with::<dyn SoundAlikes>(Arc::new(Provider));
        let radio = blended(&features).unwrap();
        let (tracks, _) =
            futures::executor::block_on(songs_radio(&*radio, &["a".to_owned()], None)).unwrap();
        let ids: Vec<_> = tracks.iter().filter_map(Track::provider_id).collect();
        assert_eq!(ids, ["like-a"]);
    }

    #[test]
    fn a_supply_that_ran_out_starts_over_once_it_brought_something() {
        let mut supply = Supply::default();
        supply.landed(5, Some(Source::Radio(None)));
        supply.landed(0, None);
        assert_eq!(supply.next(), Some(&Source::Provider));
        supply.landed(0, None);
        assert_eq!(supply.next(), None);
    }

    #[test]
    fn a_supply_that_keeps_bringing_nothing_is_let_go() {
        let mut supply = Supply::default();
        for _ in 0..DRY_LIMIT {
            assert!(supply.next().is_some());
            supply.landed(0, Some(Source::Radio(None)));
        }
        assert_eq!(supply.next(), None);
    }
}
