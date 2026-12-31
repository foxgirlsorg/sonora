use gpui::prelude::*;
use gpui::{App, Context, Entity, Render, ScrollHandle, SharedString, Window, div};
use i18n::t;
use music::Track;
use state::{Playback, SongRadio, Sonora};
use ui::{
    ActiveTheme as _, Label, Listing as _, Pending, Scrollbar, TableDelegate, TableEvent,
    TableState, runtime,
};

use crate::chrome::{Searchable, Tool, Toolbar, Tooled};
use crate::shared::blend::Joined;
use crate::shared::hero::{HeroMetaStrip, HeroPlayButton, PageHero};
use crate::shared::page::Page;
use crate::shared::stage::Stage;
use crate::shared::tracks::{SONGS_COLUMNS, TrackSource, TrackTable as _, Tracks};

struct RadioTracks(Entity<SongRadio>);

impl Tracks for RadioTracks {
    fn tracks<'a>(&self, cx: &'a App) -> Joined<'a, Track> {
        self.0.read(cx).tracks().into()
    }

    fn is_loading(&self, cx: &App) -> bool {
        self.0.read(cx).is_loading()
    }

    fn pending(&self, cx: &App) -> Option<Pending> {
        self.0.read(cx).is_loading().then_some(Pending::Screen)
    }
}

/// The page of a song's radio: the song and the songs that sound like it.
pub(crate) struct SongRadioView {
    radio: Entity<SongRadio>,
    playback: Entity<Playback>,
    scrollbar: Entity<Scrollbar>,
    table: Entity<TableState<TrackSource>>,
    toolbar: Entity<Toolbar>,
}

impl SongRadioView {
    pub(crate) fn new(
        radio: Entity<SongRadio>,
        playback: Entity<Playback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let library = Sonora::global(cx).library.clone();
        let width = Page::table_width(window, cx);
        let id = cx.entity_id();
        let scrollbar = cx.new(|_| Scrollbar::new(ScrollHandle::new()).watching(id));
        let table = cx.new(|cx| {
            let menu = cx.new(|_| Scrollbar::inset().watching(id));
            crate::shared::tracks::follow_downloads(cx);
            let source = TrackSource::new(
                SONGS_COLUMNS,
                RadioTracks(radio.clone()),
                playback.clone(),
                menu,
                cx,
            )
            .from({
                let radio = radio.clone();
                move |cx| radio.read(cx).origin()
            })
            .with_liked(library.clone())
            .table(cx.weak_entity());
            TableState::new(TableDelegate::new(source, width, cx), cx).follow(&scrollbar, cx)
        });

        let chrome = crate::chrome::Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        cx.observe(&radio, |this, _, cx| {
            this.table.rebuild(cx);
            cx.notify();
        })
        .detach();
        cx.observe(&library, |this, _, cx| {
            this.table.refresh(cx);
            cx.notify();
        })
        .detach();
        cx.observe(&playback, |this, _, cx| {
            this.table.refresh(cx);
            cx.notify();
        })
        .detach();
        cx.subscribe(&table, |this, _, event, cx| match event {
            TableEvent::DoubleClicked(display) => this.table.play(*display, cx),
            TableEvent::Activated(display) => this.table.play_or_toggle(*display, cx),
            TableEvent::Removed => this.table.drop_picked(cx),
            _ => {}
        })
        .detach();

        let toolbar = Toolbar::searchable(&cx.entity(), cx);
        Self {
            radio,
            playback,
            scrollbar,
            table,
            toolbar,
        }
    }

    fn note(&self, cx: &App) -> Option<SharedString> {
        let radio = self.radio.read(cx);
        if radio.is_loading() {
            return None;
        }
        match radio.tracks().len() {
            0 => Some(t!("song-radio-not-loaded")),
            1 => Some(t!("song-radio-empty")),
            _ if self.table.row_count(cx) > 0 => None,
            _ => Some(t!("library-no-matches")),
        }
    }

    fn header(&self, cx: &mut Context<Self>) -> PageHero {
        let radio = self.radio.read(cx);
        let tracks = radio.tracks();
        let title = radio.seed().map(|seed| seed.name.clone());
        let cover = radio.seed().and_then(|seed| seed.cover.clone());
        let duration: std::time::Duration = tracks.iter().map(|track| track.duration).sum();
        let mut strip = HeroMetaStrip::new();
        if !tracks.is_empty() {
            strip = strip.text(t!("count-songs", count = tracks.len()));
        }
        if !duration.is_zero() {
            strip = strip.text(runtime(duration));
        }

        PageHero::new(
            "song-radio-hero",
            match title {
                Some(name) => t!("queue-from-radio", name = name),
                None => t!("kind-song-radio"),
            },
        )
        .pending(radio.is_loading())
        .fallback("icons/radio.svg")
        .when(cover.is_some() && Stage::shown(cx), PageHero::shadowed)
        .cover(cover.map(|cover| cover.to_string()))
        .eyebrow(t!("kind-song-radio"))
        .meta(strip)
        .action(HeroPlayButton::listed(
            "play-song-radio",
            &self.table,
            self.playback.clone(),
        ))
        .action(HeroPlayButton::shuffle_listed(
            "shuffle-song-radio",
            &self.table,
            self.playback.clone(),
        ))
    }
}

impl Render for SongRadioView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let inset = cx.theme().metrics.inset;
        let note = self.note(cx);
        let page = Page::new("song-radio-page", &self.scrollbar)
            .pt(inset)
            .pb(inset)
            .sticky_header(
                Stage::backdrop(&self.scrollbar),
                self.header(cx),
                window,
                cx,
            )
            .table(&self.table)
            .when_some(note, |this, note| {
                this.child(Label::new(note).vacant().status("song-radio-note"))
            });

        div().size_full().child(page)
    }
}

impl Searchable for SongRadioView {
    fn search(&mut self, query: &str, cx: &mut Context<Self>) {
        self.table.set_query(query, cx);
        cx.notify();
    }

    fn hint() -> SharedString {
        "filter-song-radio".into()
    }
}

impl Tooled for SongRadioView {
    fn toolbar(&self) -> Entity<Toolbar> {
        self.toolbar.clone()
    }

    fn tools(&self, _cx: &App) -> Vec<Tool> {
        Vec::new()
    }
}
