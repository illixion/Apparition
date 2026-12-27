//! The Settings screen: relay, anisette, paired devices, login and updates.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::group_box::{GroupBox, GroupBoxVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, Theme, ThemeMode};
use gpui_kit::*;

use crate::strings::{self, LANGUAGES, t};

pub struct Model {
    relay: bool,
    advertise: bool,
    anisette: usize,
    login: bool,
    updates: bool,
    pairing: bool,
}

impl Default for Model {
    fn default() -> Self {
        Self { relay: true, advertise: true, anisette: 1, login: true, updates: false, pairing: true }
    }
}

pub struct Settings {
    model: Entity<Model>,
    server: Entity<InputState>,
    _watch: [Subscription; 2],
}

/// The anisette choices: title and explanation keys.
const MODES: [(&str, &str); 4] = [
    ("don_t_offer_it", "this_companion_relays_only"),
    ("this_mac_s_anisette_vm", "made_by_macos_in_the_vm_set_up_below_and_sent_th"),
    ("apparition_s_own_android_libraries", "made_in_this_app_with_the_libraries_of_apple_s_a"),
    ("a_third_party_anisette_server", "an_anisette_v3_server_at_an_address_you_give_you"),
];

impl Settings {
    pub fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let server = cx.new(|cx| InputState::new(window, cx).placeholder("https://ani.example.com"));
        let watch = [cx.observe(&model, |_, _, cx| cx.notify()), cx.observe_window_bounds(window, |_, _, cx| cx.notify())];
        Self { model, server, _watch: watch }
    }

    /// A switch bound to one of the model's flags.
    fn switch(&self, id: &'static str, label: String, value: bool, set: fn(&mut Model, bool), cx: &mut Context<Self>) -> Switch {
        let model = self.model.clone();
        Switch::new(id).label(label).checked(value).on_change(cx.listener(move |_, on: &bool, _, cx| {
            let on = *on;
            model.update(cx, |model, cx| {
                set(model, on);
                cx.notify();
            });
        }))
    }

    /// What to read off while moving the window between displays.
    fn diagnostics(&self, window: &Window) -> String {
        let bounds = window.viewport_size();
        format!("scale {:.2}× · {:.0}×{:.0} pt", window.scale_factor(), f32::from(bounds.width), f32::from(bounds.height))
    }
}

fn hint(text: String, cx: &App) -> Div {
    div().text_sm().text_color(cx.theme().muted_foreground).child(text)
}

fn row(cells: [String; 6], cx: &App) -> Div {
    div().flex().gap_2().py_1().border_b_1().border_color(cx.theme().border).text_sm().children(cells.map(|cell| div().flex_1().min_w_0().child(cell)))
}

impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.read(cx);
        let (relay, advertise, anisette, login, updates, pairing) = (model.relay, model.advertise, model.anisette, model.login, model.updates, model.pairing);
        let computer = t("this_computer", &[]);
        let menu_bar = t("menu_bar", &[]);

        let languages = div().flex().gap_1().children(LANGUAGES.iter().enumerate().map(|(index, code)| {
            let button = Button::new(*code).label(*code).small().on_click(cx.listener(move |_, _, _, cx| {
                strings::choose(index);
                cx.notify();
            }));
            if index == strings::current() { button.primary() } else { button.ghost() }
        }));
        let theme = Button::new("theme").label("◐").small().ghost().on_click(|_, window, cx| {
            let mode = if cx.theme().mode.is_dark() { ThemeMode::Light } else { ThemeMode::Dark };
            Theme::change(mode, Some(window), cx);
        });

        let relay_group = GroupBox::new()
            .outline()
            .title(t("relay", &[]))
            .child(self.switch("relay", t("relay_apparition_s_connections_back_to_its_devic", &[]), relay, |m, on| m.relay = on, cx))
            .child(hint(t("apparition_can_t_reach_its_own_device_s_pairing", &[("relay_port", "49160"), ("computer", &computer)]), cx))
            .child(self.switch("advertise", t("let_devices_on_this_network_find_this_computer", &[]), advertise, |m, on| m.advertise = on, cx))
            .child(hint(t("announces_computer_2_over_bonjour_mdns_so_find_c", &[("computer_2", &computer)]), cx))
            .child(
                div()
                    .v_flex()
                    .child(row(["started", "from", "port", "to_device", "from_device", "state"].map(|key| t(key, &[])), cx).font_semibold())
                    .child(row(["12:04:11", "192.0.2.14", "49160", "1.2 MB", "340 KB", "●"].map(String::from), cx))
                    .child(row(["12:09:52", "192.0.2.31", "49160", "18 KB", "4 KB", "○"].map(String::from), cx)),
            );

        // The Kit's radio doesn't let its own column shrink, so long descriptions run out of the box
        // unless their width is capped here.
        let description = window.viewport_size().width - px(132.);
        let model = self.model.clone();
        let modes = RadioGroup::vertical("anisette")
            .children(MODES.iter().map(|(title, text)| Radio::new(*title).w_full().label(t(title, &[])).child(hint(t(text, &[]), cx).max_w(description))))
            .selected_index(Some(anisette))
            .on_change(cx.listener(move |_, index: &usize, _, cx| {
                let index = *index;
                model.update(cx, |model, cx| {
                    model.anisette = index;
                    cx.notify();
                });
            }));

        let mut anisette_group = GroupBox::new()
            .outline()
            .title(t("anisette_for_your_devices", &[]))
            .child(hint(t("to_sign_in_to_apple_apparition_on_a_device_and_o", &[]), cx))
            .child(modes);
        if anisette == 3 {
            anisette_group = anisette_group
                .child(div().text_sm().child(t("anisette_server_address_server_address", &[("server_address", "")])))
                .child(Input::new(&self.server))
                .child(div().flex().gap_2().child(Button::new("use").primary().label(t("offer_this_server", &[]))).child(Button::new("check").label(t("check_it", &[]))));
        }
        if pairing {
            let answer = |id: &'static str, label: String, cx: &mut Context<Self>| {
                Button::new(id).label(label).on_click(cx.listener(|this, _, _, cx| {
                    this.model.update(cx, |model, cx| {
                        model.pairing = false;
                        cx.notify();
                    });
                }))
            };
            let device = t("a_device", &[]);
            anisette_group = anisette_group.child(
                div()
                    .v_flex()
                    .gap_2()
                    .p_3()
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(cx.theme().primary)
                    .child(t("pairing_device_pairing_peer_asks_to_use_this_mac", &[("pairing_device", &device), ("pairing_peer", "192.0.2.31")]))
                    .child(div().text_3xl().font_bold().child("482 913"))
                    .child(hint(t("allow_it_only_if_the_device_or_computer_shows_th", &[]), cx))
                    .child(div().flex().gap_2().child(answer("allow", t("allow", &[]), cx).primary()).child(answer("decline", t("decline", &[]), cx))),
            );
        }

        div()
            .v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(div().text_sm().text_color(cx.theme().muted_foreground).child(self.diagnostics(window)))
                    .child(div().flex().gap_2().child(languages).child(theme)),
            )
            .child(
                div().flex_1().min_h_0().child(
                    div()
                        .v_flex()
                        .gap_4()
                        .p_6()
                        .child(div().text_2xl().font_bold().child(t("settings", &[])))
                        .child(hint(t("apparition_on_your_devices_relies_on_this_comput", &[("where", &menu_bar)]), cx))
                        .child(div().flex().child(if relay { Tag::success().child("●  Companion running") } else { Tag::secondary().child(t("companion_stopped", &[])) }))
                        .child(relay_group)
                        .child(anisette_group)
                        .child(GroupBox::new().outline().title(t("at_login", &[])).child(self.switch("login", t("open_apparition_when_you_log_in_straight_to_the", &[("where", &menu_bar)]), login, |m, on| m.login = on, cx)))
                        .child(
                            GroupBox::new()
                                .outline()
                                .title(t("updates", &[]))
                                .child(self.switch("updates", t("automatically_check_for_desktop_updates", &[]), updates, |m, on| m.updates = on, cx))
                                .child(hint(t("off_unless_you_choose_it_when_enabled_apparition", &[]), cx)),
                        )
                        .overflow_y_scrollbar(),
                ),
            )
    }
}
