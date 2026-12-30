use gpui::prelude::*;
use gpui::{App, Context, Entity, Render, ScrollHandle, SharedString, Window, div};
use i18n::t;
use music::Track;
use state::{Library, LibraryState, Origin, Playback, Shelf, Sonora};
use ui::{
    ActiveTheme as _, Label, Listing as _, Scrollbar, TableDelegate, TableEvent, TableState,
    runtime,
};

use crate::chrome::{Searchable, Tool, Toolbar, Tooled};
use crate::shared::blend::Joined;
use crate::shared::hero::{HeroMetaStrip, PageHero};
use crate::shared::page::Page;
use crate::shared::stage::Stage;
use crate::shared::tracks::{SONGS_COLUMNS, TrackSource, TrackTable as _, Tracks};

struct FavoriteTracks(Entity<Library>);

impl Tracks for FavoriteTracks {
    fn tracks<'a>(&self, cx: &'a App) -> Joined<'a, Track> {
        self.0.read(cx).favorite_tracks(Shelf::Streaming).into()
    }

    fn is_loading(&self, cx: &App) -> bool {
        matches!(
            self.0.read(cx).state(Shelf::Streaming),
            LibraryState::Loading
        )
    }
}

/// The songs the account has favorited.
pub(crate) struct FavoritesView {
    library: Entity<Library>,
    scrollbar: Entity<Scrollbar>,
    table: Entity<TableState<TrackSource>>,
    toolbar: Entity<Toolbar>,
}

impl FavoritesView {
    pub(crate) fn new(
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
                FavoriteTracks(library.clone()),
                playback.clone(),
                menu,
                cx,
            )
            .from(|_| Some(Origin::saved()))
            .with_liked(library.clone())
            .table(cx.weak_entity());
            TableState::new(TableDelegate::new(source, width, cx), cx).follow(&scrollbar, cx)
        });

        let chrome = crate::chrome::Chrome::entity(cx);
        cx.observe(&chrome, |_, _, cx| cx.notify()).detach();
        cx.observe(&library, |this, _, cx| {
            this.table.rebuild(cx);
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
            library,
            scrollbar,
            table,
            toolbar,
        }
    }

    fn note(&self, cx: &App) -> Option<SharedString> {
        match self.library.read(cx).state(Shelf::Streaming) {
            LibraryState::Loading => None,
            _ if self.table.row_count(cx) > 0 => None,
            LibraryState::Failed(_) => Some(t!("library-not-loaded")),
            _ if self.table.filtering(cx) => Some(t!("library-no-matches")),
            _ => Some(t!("favorites-empty")),
        }
    }

    fn header(&self, cx: &mut Context<Self>) -> PageHero {
        let tracks = self.library.read(cx).favorite_tracks(Shelf::Streaming);
        let count = tracks.len();
        let duration: std::time::Duration = tracks.iter().map(|track| track.duration).sum();
        let mut strip = HeroMetaStrip::new().text(t!("count-songs", count = count));
        if !duration.is_zero() {
            strip = strip.text(runtime(duration));
        }

        PageHero::new("favorites-hero", t!("nav-favorites"))
            .fallback("icons/heart.svg")
            .accent()
            .when(Stage::shown(cx), PageHero::shadowed)
            .eyebrow(t!("kind-playlist"))
            .meta(strip)
    }
}

impl Render for FavoritesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let inset = cx.theme().metrics.inset;
        let note = self.note(cx);
        let page = Page::new("favorites-page", &self.scrollbar)
            .pt(inset)
            .pb(inset)
            .sticky_header(
                Stage::backdrop(&self.scrollbar).accent(),
                self.header(cx),
                window,
                cx,
            )
            .table(&self.table)
            .when_some(note, |this, note| {
                this.child(Label::new(note).vacant().status("favorites-empty"))
            });

        div().size_full().child(page)
    }
}

impl Searchable for FavoritesView {
    fn search(&mut self, query: &str, cx: &mut Context<Self>) {
        self.table.set_query(query, cx);
        cx.notify();
    }

    fn hint() -> SharedString {
        "filter-favorites".into()
    }
}

impl Tooled for FavoritesView {
    fn toolbar(&self) -> Entity<Toolbar> {
        self.toolbar.clone()
    }

    fn tools(&self, _cx: &App) -> Vec<Tool> {
        Vec::new()
    }
}
