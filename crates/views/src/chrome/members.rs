//! The Members panel of the right sidebar: who is in the listening session, with the way out of
//! it. `state::Devices` answers everything, and this only draws it.

use gpui::accesskit::Role;
use gpui::prelude::*;
use std::sync::Arc;

use gpui::{Context, Div, Entity, Pixels, Render, SharedString, Window, div, px, svg};
use i18n::t;
use music::Contributor;
use music::connect::JamMember;
use state::{Devices, Sonora};
use ui::{ActiveTheme as _, Button, Glowing as _, Label, Switch, Text, snapped};

use crate::chrome::jam;

/// How many faces the summary shows before it counts the rest.
const FACES: usize = 6;
/// The ring round the face of whoever queued the song playing now, and the gap between it and
/// the face. Every face keeps the room for one, so the names line up whoever is ringed.
const PICK_RING: Pixels = px(1.5);
const PICK_GAP: Pixels = px(1.5);

/// The session the panel lists, on a server with a device network the listener keeps on.
struct Gathering {
    owner: bool,
    link: Option<String>,
    guest_control: Option<bool>,
    guest_queue: Option<bool>,
    /// The listener's other device that is in the session in place of this app.
    device: Option<String>,
}

pub(crate) struct Members {
    devices: Entity<Devices>,
}

impl Members {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let devices = Sonora::global(cx).devices.clone();
        cx.observe(&devices, |_, _, cx| cx.notify()).detach();
        // the face of whoever queued the song playing now is ringed, so a new song redraws
        let playback = Sonora::global(cx).playback.clone();
        cx.observe(&playback, |_, _, cx| cx.notify()).detach();
        Self { devices }
    }

    /// The session the listener is in and the people in it, the host first.
    fn gathering(&self, cx: &gpui::App) -> Option<(Gathering, Vec<JamMember>)> {
        let devices = self.devices.read(cx);
        let jam = devices.jam().filter(|_| devices.available())?;
        Some((
            Gathering {
                owner: jam.owner,
                link: jam.link.clone(),
                guest_control: jam.guest_control,
                guest_queue: jam.guest_queue,
                device: jam.device.clone(),
            },
            jam.members.clone(),
        ))
    }

    /// The buttons under the faces: the session's code to copy and the way out.
    fn actions(&self, gathering: &Gathering) -> Vec<Button> {
        let action = |id, icon, label| Button::new(id).ghost().small().icon(icon).label(label);
        let devices = self.devices.clone();
        let mut actions = Vec::new();
        if gathering.device.is_some() && !gathering.owner {
            let devices = devices.clone();
            actions.push(
                action(
                    "members-jam-here",
                    "icons/monitor-speaker.svg",
                    t!("devices-jam-here"),
                )
                .on_click(move |_, _, cx| devices.update(cx, |devices, _| devices.take_seat())),
            );
        }
        if let Some(link) = gathering.link.clone() {
            actions.push(
                action("members-jam-copy", "icons/copy.svg", t!("devices-jam-copy"))
                    .on_click(move |_, _, cx| jam::copy_link(&link, cx)),
            );
        }
        actions.push(
            action(
                "members-jam-leave",
                "icons/log-out.svg",
                match gathering.owner {
                    true => t!("devices-jam-end"),
                    false => t!("devices-jam-leave"),
                },
            )
            .on_click(move |_, _, cx| devices.update(cx, |devices, cx| devices.leave(cx))),
        );
        actions
    }

    /// What the host lets guests do, each with its switch. Empty for a guest.
    fn guest_switches(&self, gathering: &Gathering) -> Vec<Div> {
        let choices: [(_, _, _, fn(&Devices, bool)); 2] = [
            (
                "members-guest-control",
                t!("devices-jam-guest-control"),
                gathering.guest_control,
                Devices::set_guest_control,
            ),
            (
                "members-guest-queue",
                t!("devices-jam-guest-queue"),
                gathering.guest_queue,
                Devices::set_guest_queue,
            ),
        ];
        choices
            .into_iter()
            .filter_map(|(id, label, on, set)| {
                let on = on.filter(|_| gathering.owner)?;
                let devices = self.devices.clone();
                Some(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .w_full()
                        .child(div().flex_1().min_w_0().child(label.clone()))
                        .child(
                            Switch::new(id, on)
                                .name(label)
                                .on_click(move |_, _, cx| set(devices.read(cx), !on)),
                        ),
                )
            })
            .collect()
    }
}

impl Render for Members {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.theme();
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .h(snapped(theme.metrics.header, window))
            // The title starts where the queue's section labels do.
            .pl_4()
            .pr_2()
            .child(Label::new(t!("members-title")).eyebrow());
        let root = div()
            .id("members")
            .role(Role::Complementary)
            .aria_label(t!("members-title"))
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .min_w_0()
            .child(header);

        let Some((gathering, people)) = self.gathering(cx) else {
            return root.child(
                Label::new(t!("members-empty"))
                    .vacant()
                    .spoken("members-empty")
                    .flex_1(),
            );
        };

        let count = people.len();
        let status = t!("devices-jam-people", count = count);
        let actions = self.actions(&gathering);
        let switches = self.guest_switches(&gathering);
        let place = gathering
            .device
            .as_deref()
            .map(|device| t!("devices-jam-on", device = device));

        let picker = picked_by(cx).map(|added| added.id.clone());
        let ring = snapped(PICK_RING, window);
        let ring_gap = snapped(PICK_GAP, window);
        let rows = people.iter().enumerate().map(|(index, member)| {
            let picked = picker.as_deref() == Some(member.id.as_str());
            // the listener reads as "You", the way the list in a Jam names them
            let shown: SharedString = match member.you {
                true => t!("devices-jam-you"),
                false => SharedString::from(jam::name(member).to_owned()),
            };
            // the mark on the face is read out with the name
            let spoken = match member.provider.as_deref() {
                Some(slug) => {
                    let service = Sonora::global(cx)
                        .session
                        .read(cx)
                        .account(slug)
                        .map_or(slug, |(name, _)| name);
                    t!(
                        "members-listens-on",
                        name = shown.as_ref(),
                        service = service
                    )
                }
                None => shown.clone(),
            };
            div()
                .id(SharedString::from(format!("member-{}", member.id)))
                .role(Role::ListItem)
                .aria_label(spoken)
                .aria_position_in_set(index + 1)
                .aria_size_of_set(count)
                .when(picked, |this| this.aria_description(t!("members-picked")))
                .flex()
                .items_center()
                .gap_2()
                .h(theme.metrics.row)
                .px_2()
                .rounded(theme.radius)
                .child(
                    div()
                        .flex_none()
                        .p(ring_gap)
                        .rounded_full()
                        .border(ring)
                        .border_color(match picked {
                            true => theme.primary,
                            false => gpui::transparent_black(),
                        })
                        .child(
                            div()
                                .relative()
                                .child(jam::face(member, theme.metrics.control_small))
                                .when_some(member.provider.as_deref(), |this, slug| {
                                    this.child(jam::mark(
                                        slug,
                                        theme.metrics.control_small,
                                        theme.sidebar,
                                        window,
                                        cx,
                                    ))
                                }),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(ui::ClippedText::new("name", shown)),
                )
                .when(picked, |this| {
                    this.child(
                        svg()
                            .flex_none()
                            .path(icons::path("icons/music.svg"))
                            .size(theme.text(Text::Small))
                            .text_color(theme.primary),
                    )
                })
                .when(member.host, |this| {
                    this.child(jam::badge(
                        ("member-host", index),
                        t!("devices-jam-host"),
                        &theme,
                    ))
                })
                .glowed(theme.secondary_hover)
        });

        root.child(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .items_center()
                .gap_2()
                .p_3()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .id("members-faces")
                        .role(Role::Label)
                        .aria_value(status.clone())
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .max_w_full()
                        .child(jam::faces(
                            &people,
                            FACES,
                            theme.metrics.control,
                            0.,
                            window,
                            &theme,
                        ))
                        .child(
                            div()
                                .max_w_full()
                                .truncate()
                                .text_size(theme.text(Text::Small))
                                .text_color(theme.muted_foreground)
                                .child(ui::ClippedText::new("status", status)),
                        ),
                )
                .when_some(place, |this, place| {
                    this.child(Label::new(place).spoken("members-place"))
                })
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .children(actions),
                )
                .children(switches),
        )
        .child(
            div()
                .id("members-list")
                .role(Role::List)
                .aria_label(t!("members-title"))
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_2()
                .children(rows),
        )
    }
}

/// The people in the session the listener is in, the host first, or none.
pub(crate) fn gathered(cx: &gpui::App) -> Vec<JamMember> {
    let devices = Sonora::global(cx).devices.read(cx);
    devices
        .jam()
        .filter(|_| devices.available())
        .map(|jam| jam.members.clone())
        .unwrap_or_default()
}

/// Who queued the song playing now, while the listener shares playback with someone else in a
/// session. Alone, the song is always the listener's own and names nobody.
pub(crate) fn picked_by(cx: &gpui::App) -> Option<Arc<Contributor>> {
    if gathered(cx).len() < 2 {
        return None;
    }
    Sonora::global(cx).playback.read(cx).shown_adder(cx)
}
