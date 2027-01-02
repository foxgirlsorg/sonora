//! The dialog that says what a release brings. It opens by itself the first time a release is on
//! offer or ready, and again from the notice's card.

use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{Context, Entity, FontWeight, Pixels, Render, SharedString, Window, div, px, relative};
use i18n::t;
use state::{Note, Release, Sonora, UpdateState, Updates};
use ui::{ActiveTheme as _, Button, Modal, ModalFocus, Text};

use crate::shared::format::{percent, stamp};

/// How many covers wide the dialog is.
const WIDTH: f32 = 4.;
/// How thick the download's progress bar is.
const BAR: Pixels = px(4.);
const BYTES_PER_MB: f64 = 1_000_000.;

pub(crate) struct ReleaseDialog {
    updates: Entity<Updates>,
    /// The release the dialog is showing, kept while its download runs or fails.
    shown: Option<Release>,
    /// The version the dialog has opened for by itself, so closing it keeps it closed.
    seen: Option<String>,
    focus: ModalFocus,
}

impl ReleaseDialog {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let updates = Sonora::global(cx).updates.clone();
        cx.observe(&updates, |this, _, cx| this.follow(cx)).detach();
        let mut dialog = Self {
            updates,
            shown: None,
            seen: None,
            focus: ModalFocus::new(cx),
        };
        dialog.follow(cx);
        dialog
    }

    pub fn open(&mut self, release: Release, cx: &mut Context<Self>) {
        self.shown = Some(release);
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.shown = None;
        cx.notify();
    }

    /// Closes the dialog and puts the release's card away with it.
    fn later(&mut self, cx: &mut Context<Self>) {
        self.updates.update(cx, |updates, cx| updates.dismiss(cx));
        self.close(cx);
    }

    fn follow(&mut self, cx: &mut Context<Self>) {
        match self.updates.read(cx).state() {
            UpdateState::Offered(release) | UpdateState::Ready(release) => {
                if self.seen.as_deref() != Some(release.version.as_str()) {
                    self.seen = Some(release.version.clone());
                    self.shown = Some(release.clone());
                } else if self.shown.is_some() {
                    self.shown = Some(release.clone());
                }
            }
            UpdateState::Quiet => {
                self.shown = None;
                self.seen = None;
            }
            UpdateState::Fetching(_) | UpdateState::Failed => {}
        }
        cx.notify();
    }
}

impl Render for ReleaseDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(release) = self.shown.clone() else {
            self.focus.leave(window, cx);
            return div().into_any_element();
        };
        self.focus.enter(window, cx);

        let theme = *cx.theme();
        let updates = self.updates.read(cx);
        let state = updates.state().clone();
        let progress = updates.progress();
        let installable = updates.installable();
        let fetching = matches!(state, UpdateState::Fetching(_));
        if fetching {
            window.request_animation_frame();
        }

        let mut facts = vec![t!("update-notes-running", running = state::version()).to_string()];
        if let Some(size) = release.size() {
            let megabytes = format!("{:.1}", size as f64 / BYTES_PER_MB);
            facts.push(t!("unit-mb", value = megabytes.as_str()).to_string());
        }
        let published = stamp(release.published);
        if !published.is_empty() {
            facts.push(published.to_string());
        }
        let facts = facts.join(" · ");
        let title = match state {
            UpdateState::Ready(_) => t!("update-ready", version = release.version.as_str()),
            _ => t!("update-available", version = release.version.as_str()),
        };

        let page = release.page.clone();
        let github = Button::new("release-github")
            .ghost()
            .label(t!("update-open-github"))
            .trailing("icons/external-link.svg")
            .on_click(move |_, _, cx| cx.open_url(&page));

        let modal = Modal::new("release-dialog", title)
            .detail(facts)
            .w(theme.metrics.cover * WIDTH)
            .close_button()
            .focus(self.focus.handle())
            .on_dismiss(cx.listener(|this, _, _, cx| this.close(cx)))
            .child(notes(&release.notes, cx))
            .when(fetching, |modal| {
                let done = progress.unwrap_or(0.);
                modal.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .mt_4()
                        .child(
                            div()
                                .flex_1()
                                .h(BAR)
                                .rounded_full()
                                .overflow_hidden()
                                .bg(theme.muted)
                                .child(
                                    div()
                                        .h_full()
                                        .w(relative(done))
                                        .rounded_full()
                                        .bg(theme.status_info),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(theme.text(Text::Small))
                                .text_color(theme.muted_foreground)
                                .child(percent(done)),
                        ),
                )
            })
            .when(matches!(state, UpdateState::Failed), |modal| {
                modal.child(
                    div()
                        .id("release-failed")
                        .role(Role::Alert)
                        .aria_label(t!("update-failed"))
                        .mt_4()
                        .text_color(theme.status_error)
                        .child(t!("update-failed")),
                )
            })
            .aside(github);

        let later = Button::new("release-later")
            .outline()
            .label(t!("update-later"))
            .on_click(cx.listener(|this, _, _, cx| this.later(cx)));
        let modal = match state {
            UpdateState::Offered(_) if installable => modal.action(later).action(
                Button::new("release-update")
                    .primary()
                    .label(t!("update-now"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.updates.update(cx, |updates, cx| updates.install(cx));
                    })),
            ),
            UpdateState::Ready(_) => modal.action(later).action(
                Button::new("release-restart")
                    .primary()
                    .label(t!("update-restart"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.updates.update(cx, |updates, cx| updates.restart(cx));
                    })),
            ),
            UpdateState::Failed => modal.action(later).action(
                Button::new("release-retry")
                    .primary()
                    .label(t!("update-retry"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close(cx);
                        this.seen = None;
                        this.updates.update(cx, |updates, cx| updates.check(cx));
                    })),
            ),
            UpdateState::Fetching(_) => modal.action(
                Button::new("release-cancel")
                    .outline()
                    .label(t!("common-cancel"))
                    .on_click(cx.listener(|this, _, _, cx| this.later(cx))),
            ),
            UpdateState::Offered(_) | UpdateState::Quiet => modal.action(later),
        };
        modal.into_any_element()
    }
}

/// The release's notes as headings, bulleted items and paragraphs.
fn notes(notes: &[Note], cx: &Context<ReleaseDialog>) -> impl IntoElement {
    let theme = *cx.theme();
    let lines = notes.iter().enumerate().map(|(index, note)| {
        let line = div().id(("release-note", index));
        match note {
            Note::Heading(text) => line
                .role(Role::Heading)
                .aria_label(SharedString::from(text.clone()))
                .mt_2()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.popover_foreground)
                .child(SharedString::from(text.clone())),
            Note::Item(text) => line
                .role(Role::ListItem)
                .aria_label(SharedString::from(text.clone()))
                .flex()
                .gap_2()
                .child(div().flex_none().child("•"))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(SharedString::from(text.clone())),
                ),
            Note::Text(text) => line
                .role(Role::Paragraph)
                .aria_label(SharedString::from(text.clone()))
                .child(SharedString::from(text.clone())),
        }
    });
    div()
        .flex()
        .flex_col()
        .gap_2()
        .text_color(theme.muted_foreground)
        .map(|body| match notes.is_empty() {
            true => body.child(t!("update-notes-empty")),
            false => body.children(lines),
        })
}
