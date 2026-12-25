use gpui::accesskit::Role;
use gpui::prelude::*;
use gpui::{Context, Entity, Hsla, IntoElement, Pixels, Render, SharedString, Window, div, hsla, img, px, relative};
use i18n::t;
use music::SignInPrompt;

use crate::shared::popups::{AccountPicker, Credentials};
use state::{Session, SessionState};
use ui::ActiveTheme as _;
use ui::Label;
use ui::{Button, Field, Form, LEADING, Lattice, Text};

/// How wide the sign-in card stands.
const CARD: Pixels = px(400.);
/// The app icon over the welcome.
const ICON: Pixels = px(64.);
/// The app icon as this platform shows it, registered by the binary's asset source.
const APP_ICON: &str = "brand/sonora.svg";
/// How hard the frosted card blurs the lattice behind it.
const FROST: Pixels = px(28.);
/// The pools that light the lattice: indigo, violet and a cool teal.
const POOLS: [(f32, f32, f32, f32); 3] = [
    (0.66, 0.75, 0.62, 0.95),
    (0.78, 0.70, 0.64, 0.85),
    (0.50, 0.65, 0.52, 0.7),
];

/// The first screen: the sign-in to a Navidrome server.
pub struct LoginView {
    session: Entity<Session>,
    credentials: Credentials,
}

impl LoginView {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        Self {
            session,
            credentials: Credentials::new(cx),
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.read(cx).is_pending() || !self.credentials.complete(window, cx) {
            return;
        }
        let Some(slug) = self.session.read(cx).providers().next().map(|info| info.slug) else {
            return;
        };
        let Some(method) = self.credentials.filled(slug, false, cx) else {
            return;
        };
        self.session
            .update(cx, |session, cx| session.sign_in(slug, method, cx));
    }

    fn abandon(&mut self, cx: &mut Context<Self>) {
        self.session
            .update(cx, |session, cx| session.cancel_sign_in(cx));
    }
}

impl Render for LoginView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.session.read(cx).state().clone();
        let pending = self.session.read(cx).is_pending();
        let failure = self
            .session
            .read(cx)
            .providers()
            .find_map(|info| info.error.clone());
        let accounts = match &state {
            SessionState::Authorizing(Some(SignInPrompt::Accounts(accounts))) => {
                Some(accounts.clone())
            }
            _ => None,
        };
        let status: SharedString = match &state {
            SessionState::Restoring => t!("login-restoring"),
            SessionState::Authorizing(None) => t!("login-connecting"),
            SessionState::SignedIn(profile) => t!("login-signed-in", name = &profile.display_name),
            _ => t!("login-welcome-detail"),
        };

        let theme = *cx.theme();

        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let radius = crate::chrome::window_radius(
            state::Sonora::global(cx).settings.read(cx),
            cx,
            window,
        );
        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        let radius: Option<Pixels> = {
            let _ = window;
            None
        };

        let welcome = div()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .child(img(APP_ICON).size(ICON).mb_2())
            .child(Label::new(t!("login-welcome-title")).title().heading("login-title", 1))
            .child(
                div()
                    .id("login-status")
                    .role(Role::Status)
                    .aria_label(status.clone())
                    .text_center()
                    .line_height(relative(LEADING))
                    .text_size(theme.text(Text::Body))
                    .text_color(theme.muted_foreground)
                    .child(status),
            );

        let form = Form::new("login-form")
            .field(
                Field::new(&self.credentials.server, cx)
                    .label(t!("common-server-address"))
                    .required(true),
            )
            .field(
                Field::new(&self.credentials.username, cx)
                    .label(t!("login-username-hint"))
                    .required(true),
            )
            .field(
                Field::new(&self.credentials.password, cx)
                    .label(t!("login-password-hint"))
                    .required(true),
            )
            .on_submit(cx.listener(|this, _: &(), window, cx| this.submit(window, cx)));

        let button = match pending {
            true => Button::new("login-cancel")
                .outline()
                .large()
                .w_full()
                .label(t!("common-cancel"))
                .on_click(cx.listener(|this, _, _, cx| this.abandon(cx))),
            false => Button::new("login-submit")
                .primary()
                .large()
                .w_full()
                .label(t!("login-server-submit"))
                .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
        };

        let card = div()
            .flex()
            .flex_col()
            .gap_4()
            .w(CARD)
            .max_h_full()
            .p_8()
            .rounded(ui::corners(theme.radius))
            .border_1()
            .border_color(theme.border.opacity(0.7))
            .bg(theme.background.opacity(0.62))
            .backdrop_blur(FROST)
            .shadow_lg()
            .child(welcome)
            .when_some(failure, |this, failure| {
                this.child(crate::shared::trouble::trouble(failure, true, cx))
            })
            .child(form)
            .child(button);

        let backdrop = Lattice::new(POOLS.map(|(h, s, l, a)| hsla(h, s, l, a)))
            .stage(Hsla {
                a: 1.,
                ..theme.background
            })
            .when_some(radius, |this, radius| this.corner_radius(radius));

        div()
            .id("login")
            .relative()
            .size_full()
            .overflow_hidden()
            .when_some(radius, |this, radius| this.rounded(radius))
            .child(div().absolute().inset_0().child(backdrop))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .size_full()
                    .p(theme.metrics.pad)
                    .pt(theme.metrics.title_bar)
                    .child(card),
            )
            .when_some(accounts, |this, accounts| {
                let picker = AccountPicker::new(accounts)
                    .on_pick(cx.listener(|this, id: &SharedString, _, cx| {
                        let id = id.to_string();
                        this.session
                            .update(cx, |session, cx| session.submit_input(id, cx));
                    }))
                    .on_cancel(cx.listener(|this, _, _, cx| this.abandon(cx)));
                this.child(picker.into_any_element())
            })
    }
}
