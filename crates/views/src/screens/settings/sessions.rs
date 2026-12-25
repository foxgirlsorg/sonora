use gpui::prelude::*;
use gpui::{AnyElement, Context};
use i18n::t;
use ui::Switch;

use super::Row;
use super::{Group, SettingsView, Slot};

impl SettingsView {
    /// The Sessions group: whether the player bar shows the devices button.
    pub(super) fn sessions_groups(&self) -> Vec<Group> {
        vec![Group::new("settings-group-sessions").rows(vec![Slot::SessionsButton])]
    }

    pub(super) fn sessions_button_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).sessions_button();
        Row::switch(
            t!("settings-sessions-button"),
            Switch::new("sessions-button", on).on_click(cx.listener(move |this, _, _, cx| {
                this.settings
                    .update(cx, |settings, cx| settings.set_sessions_button(!on, cx));
            })),
        )
        .into_any_element()
    }
}
