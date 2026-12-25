//! Settings > Remote Control: pairing a phone with this Mac by a code, and the phones
//! that are paired (Varp; see `local_control::remote::phone`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use pathfinder_color::ColorU;
use warp_core::ui::appearance::Appearance;
use warpui::elements::{
    ConstrainedBox, Container, CornerRadius, CrossAxisAlignment, Element, Empty, Flex,
    MainAxisAlignment, MainAxisSize, MouseStateHandle, ParentElement, Radius,
};
use warpui::ui_components::button::ButtonVariant;
use warpui::ui_components::components::{Coords, UiComponent, UiComponentStyles};
use warpui::{AppContext, Entity, SingletonEntity, TypedActionView, View, ViewContext, ViewHandle};

use super::SettingsSection;
use super::settings_page::{
    MatchData, PageType, SettingsPageEvent, SettingsPageMeta, SettingsPageViewHandle,
    SettingsWidget, render_separator, render_sub_header,
};
use crate::drive::sharing::qr_code::{QUIET_ZONE_MODULES, QrMatrix, qr_matrix_for_url};
use crate::editor::{EditorView, Event as EditorEvent, SingleLineEditorOptions, TextOptions};
use crate::local_control::remote::phone;

/// At most.
const QR_SIZE: f32 = 220.;

#[derive(Clone, Debug, PartialEq)]
pub enum PhonePageAction {
    /// Remote Control on or off.
    Enable(bool),
    /// Connect from anywhere (the way by key), on or off.
    Route(bool),
    Pair,
    Stop,
    Copy,
    /// One of the offered codes was clicked.
    Pick(u64, String),
    Deny(u64),
    /// Rename was clicked for the phone with this key: its name becomes a text field.
    Rename(String),
    SaveName,
    CancelName,
    /// Remove was clicked: the row asks first.
    Remove(String),
    ConfirmRemove(String),
    CancelRemove,
}

/// The code last put on the clipboard with Copy code, shown under the buttons
/// while it is still the open code.
static COPIED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub struct PhonePageView {
    page: PageType<Self>,
    /// Pairing is open or a phone waits: the page looks again twice a second.
    ticking: bool,
    /// The field for a phone's new name, and the key of the phone being renamed.
    name_editor: ViewHandle<EditorView>,
    renaming: Option<String>,
    /// The key of the phone whose Remove was clicked, until it is confirmed.
    removing: Option<String>,
    /// What went wrong last, shown at the top until the next thing works.
    problem: Option<String>,
}

impl PhonePageView {
    pub fn new(ctx: &mut ViewContext<Self>) -> Self {
        let name_editor = ctx.add_typed_action_view(|ctx| {
            let options = SingleLineEditorOptions {
                text: TextOptions {
                    font_size_override: Some(Appearance::as_ref(ctx).ui_font_size()),
                    ..Default::default()
                },
                ..Default::default()
            };
            EditorView::single_line(options, ctx)
        });
        // Return saves, Escape keeps the old name. Clicking away leaves the field open
        // with its Save and Cancel buttons, so a click on Cancel never saves first.
        ctx.subscribe_to_view(&name_editor, |view, _, event, ctx| match event {
            EditorEvent::Enter => view.save_name(ctx),
            EditorEvent::Escape => {
                view.renaming = None;
                ctx.notify();
            }
            _ => {}
        });
        // A paired phone can turn Connect from anywhere on while this page is open.
        ctx.spawn_stream_local(phone::changes(), |_, _, ctx| ctx.notify(), |_, _| {});
        let mut view = Self {
            page: PageType::new_monolith(PhoneWidget::default(), Some("Remote Control"), false),
            ticking: false,
            name_editor,
            renaming: None,
            removing: None,
            problem: None,
        };
        view.tick(ctx);
        view
    }

    fn save_name(&mut self, ctx: &mut ViewContext<Self>) {
        let Some(key) = self.renaming.take() else {
            return;
        };
        let name = self.name_editor.as_ref(ctx).buffer_text(ctx);
        self.problem = phone::rename_phone(&key, &name)
            .err()
            .map(|error| format!("The phone was not renamed: {error}."));
        ctx.notify();
    }

    fn tick(&mut self, ctx: &mut ViewContext<Self>) {
        let snapshot = phone::snapshot();
        if self.ticking || (snapshot.invite.is_none() && snapshot.request.is_none()) {
            return;
        }
        self.ticking = true;
        ctx.spawn(
            async { warpui::r#async::Timer::after(Duration::from_millis(500)).await },
            |view, _, ctx| {
                view.ticking = false;
                ctx.notify();
                view.tick(ctx);
            },
        );
    }
}

impl Entity for PhonePageView {
    type Event = SettingsPageEvent;
}

impl TypedActionView for PhonePageView {
    type Action = PhonePageAction;

    fn handle_action(&mut self, action: &Self::Action, ctx: &mut ViewContext<Self>) {
        match action {
            PhonePageAction::Enable(on) => {
                self.problem = phone::set_enabled(*on).err().map(|error| {
                    format!(
                        "Remote Control was not turned {}: {error}.",
                        if *on { "on" } else { "off" }
                    )
                });
            }
            PhonePageAction::Route(on) => {
                self.problem = phone::set_route_enabled(*on).err().map(|error| {
                    format!(
                        "Connect from anywhere was not turned {}: {error}.",
                        if *on { "on" } else { "off" }
                    )
                });
            }
            PhonePageAction::Pair => {
                self.problem = phone::open_pairing()
                    .err()
                    .map(|error| format!("Pairing did not open: {error}."));
            }
            PhonePageAction::Stop => phone::close_pairing(),
            PhonePageAction::Copy => {
                if let Some(invite) = phone::snapshot().invite {
                    ctx.clipboard()
                        .write(warpui::clipboard::ClipboardContent::plain_text(
                            invite.text(),
                        ));
                    *COPIED.lock().unwrap_or_else(|e| e.into_inner()) = Some(invite.text());
                }
            }
            PhonePageAction::Pick(round, choice) => phone::pick(*round, choice),
            PhonePageAction::Deny(round) => phone::deny(*round),
            PhonePageAction::Rename(key) => {
                let name = phone::phones()
                    .into_iter()
                    .find(|paired| &paired.key == key)
                    .map(|paired| paired.name)
                    .unwrap_or_default();
                self.renaming = Some(key.clone());
                self.name_editor.update(ctx, |editor, ctx| {
                    editor.set_buffer_text(&name, ctx);
                    editor.select_all(ctx);
                });
                ctx.focus(&self.name_editor);
            }
            PhonePageAction::SaveName => self.save_name(ctx),
            PhonePageAction::CancelName => self.renaming = None,
            PhonePageAction::Remove(key) => {
                if self.renaming.as_ref() == Some(key) {
                    self.renaming = None;
                }
                self.removing = Some(key.clone());
            }
            PhonePageAction::ConfirmRemove(key) => {
                self.removing = None;
                self.problem = phone::remove_phone(key)
                    .err()
                    .map(|error| format!("The phone was not removed: {error}."));
            }
            PhonePageAction::CancelRemove => self.removing = None,
        }
        self.tick(ctx);
        ctx.notify();
    }
}

impl View for PhonePageView {
    fn ui_name() -> &'static str {
        "PhonePage"
    }

    fn render(&self, app: &AppContext) -> Box<dyn Element> {
        self.page.render(self, app)
    }
}

impl SettingsPageMeta for PhonePageView {
    fn section() -> SettingsSection {
        SettingsSection::Phone
    }

    fn should_render(&self, _ctx: &AppContext) -> bool {
        cfg!(target_os = "macos")
    }

    fn update_filter(&mut self, query: &str, ctx: &mut ViewContext<Self>) -> MatchData {
        self.page.update_filter(query, ctx)
    }

    fn scroll_to_widget(&mut self, widget_id: &'static str) {
        self.page.scroll_to_widget(widget_id)
    }

    fn clear_highlighted_widget(&mut self) {
        self.page.clear_highlighted_widget();
    }
}

impl From<ViewHandle<PhonePageView>> for SettingsPageViewHandle {
    fn from(view_handle: ViewHandle<PhonePageView>) -> Self {
        SettingsPageViewHandle::Phone(view_handle)
    }
}

#[derive(Default)]
struct PhoneWidget {
    enable: MouseStateHandle,
    route: MouseStateHandle,
    pair: MouseStateHandle,
    stop: MouseStateHandle,
    copy: MouseStateHandle,
    choices: [MouseStateHandle; 3],
    deny: MouseStateHandle,
    remove: RefCell<HashMap<String, MouseStateHandle>>,
    rename: RefCell<HashMap<String, MouseStateHandle>>,
    save_name: MouseStateHandle,
    cancel_name: MouseStateHandle,
    keep: MouseStateHandle,
    qr_cache: RefCell<Option<(String, QrMatrix)>>,
}

impl PhoneWidget {
    fn button(
        &self,
        appearance: &Appearance,
        variant: ButtonVariant,
        state: &MouseStateHandle,
        label: &str,
        action: PhonePageAction,
    ) -> Box<dyn Element> {
        appearance
            .ui_builder()
            .button(variant, state.clone())
            .with_text_label(label.to_owned())
            .build()
            .on_click(move |ctx, _, _| ctx.dispatch_typed_action(action.clone()))
            .finish()
    }

    fn text(appearance: &Appearance, text: String) -> Box<dyn Element> {
        appearance.ui_builder().paragraph(text).build().finish()
    }

    fn row(children: Vec<Box<dyn Element>>) -> Box<dyn Element> {
        let mut row = Flex::row().with_cross_axis_alignment(CrossAxisAlignment::Center);
        for (index, child) in children.into_iter().enumerate() {
            row.add_child(
                Container::new(child)
                    .with_margin_left(if index == 0 { 0. } else { 8. })
                    .finish(),
            );
        }
        row.finish()
    }

    /// One rectangle for each run of dark modules, on whole points: what lies between two pixels
    /// is gray on a screen that is not a Retina one.
    fn qr(matrix: &QrMatrix) -> Box<dyn Element> {
        let modules = matrix.width() + QUIET_ZONE_MODULES * 2;
        let module = (QR_SIZE / modules as f32).floor().max(1.);
        let mut column = Flex::column().with_main_axis_size(MainAxisSize::Min);
        for y in 0..matrix.width() {
            let mut row = Flex::row().with_main_axis_size(MainAxisSize::Min);
            for (dark, count) in runs(matrix, y) {
                let mut run = Container::new(Empty::new().finish());
                if dark {
                    run = run.with_background(ColorU::black());
                }
                row.add_child(
                    ConstrainedBox::new(run.finish())
                        .with_width(module * count as f32)
                        .with_height(module)
                        .finish(),
                );
            }
            column.add_child(row.finish());
        }
        let size = module * modules as f32;
        ConstrainedBox::new(
            Container::new(column.finish())
                .with_uniform_padding(module * QUIET_ZONE_MODULES as f32)
                .with_background(ColorU::white())
                .with_corner_radius(CornerRadius::with_all(Radius::Pixels(8.)))
                .finish(),
        )
        .with_width(size)
        .with_height(size)
        .finish()
    }

    fn when(seconds: u64) -> String {
        let ago = phone_now().saturating_sub(seconds);
        match ago {
            0..60 => "just now".to_owned(),
            60..3600 => format!("{} min ago", ago / 60),
            3600..86400 => format!("{} h ago", ago / 3600),
            86400..172800 => "1 day ago".to_owned(),
            _ => format!("{} days ago", ago / 86400),
        }
    }
}

/// The modules of a row of the code, as many next to each other as are alike.
fn runs(matrix: &QrMatrix, y: usize) -> Vec<(bool, usize)> {
    let mut runs: Vec<(bool, usize)> = Vec::new();
    for x in 0..matrix.width() {
        let dark = matrix.is_dark(x, y);
        match runs.last_mut() {
            Some((last, count)) if *last == dark => *count += 1,
            _ => runs.push((dark, 1)),
        }
    }
    runs
}

fn phone_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl SettingsWidget for PhoneWidget {
    type View = PhonePageView;

    fn search_terms(&self) -> &str {
        "remote control phone iphone pair pairing qr code nearby mobile companion varp app vpn relay anywhere"
    }

    fn render(
        &self,
        view: &PhonePageView,
        appearance: &Appearance,
        _app: &AppContext,
    ) -> Box<dyn Element> {
        let snapshot = phone::snapshot();
        let mut column = Flex::column().with_cross_axis_alignment(CrossAxisAlignment::Start);
        column.add_child(Self::text(
            appearance,
            "Use Varp from your iPhone: follow your coding agents and answer them in the Varp \
             app. The phone connects to Varp itself, over your network or VPN; macOS Remote Login \
             is not needed. Click Pair a phone, then scan the code in the app. On the same Wi-Fi \
             you can also pick this Mac there and click here the code the phone shows. Pair only \
             phones you own: a paired phone can type into your terminals."
                .to_owned(),
        ));
        let (status, button, turn) = if snapshot.enabled {
            (
                format!(
                    "Remote Control is on: paired phones can connect to this Mac on port {}.",
                    phone::PORT
                ),
                "Turn Off",
                false,
            )
        } else {
            (
                "Remote Control is off: no phone can connect, and this Mac is not shown to \
                 phones nearby. Pairing a phone turns it on."
                    .to_owned(),
                "Turn On",
                true,
            )
        };
        column.add_child(
            Container::new(
                Flex::column()
                    .with_cross_axis_alignment(CrossAxisAlignment::Start)
                    .with_child(Self::text(appearance, status))
                    .with_child(
                        Container::new(self.button(
                            appearance,
                            ButtonVariant::Secondary,
                            &self.enable,
                            button,
                            PhonePageAction::Enable(turn),
                        ))
                        .with_margin_top(8.)
                        .finish(),
                    )
                    .finish(),
            )
            .with_margin_top(12.)
            .finish(),
        );
        if let Some(problem) = &view.problem {
            column.add_child(
                Container::new(Self::text(appearance, problem.clone()))
                    .with_margin_top(8.)
                    .finish(),
            );
        }
        if let Some(Err(error)) = &snapshot.listening {
            column.add_child(
                Container::new(Self::text(
                    appearance,
                    format!("Phones cannot connect right now: {error}."),
                ))
                .with_margin_top(8.)
                .finish(),
            );
        }
        let pairing: Box<dyn Element> = if let Some(asking) = &snapshot.request {
            let mut block = Flex::column()
                .with_cross_axis_alignment(CrossAxisAlignment::Start)
                .with_child(Self::text(
                    appearance,
                    format!("\u{201c}{}\u{201d} wants to control this Mac.", asking.name),
                ));
            if asking.contested {
                block.add_child(
                    Container::new(Self::text(
                        appearance,
                        "Another phone tried to pair with the same code. Unless you are sure this \
                         is your phone, click Deny and pair again."
                            .to_owned(),
                    ))
                    .with_margin_top(8.)
                    .finish(),
                );
            }
            block.add_child(
                Container::new(Self::text(
                    appearance,
                    "Click the code your phone shows. If your phone shows none of them, click Deny."
                        .to_owned(),
                ))
                .with_margin_top(8.)
                .finish(),
            );
            let mut buttons: Vec<Box<dyn Element>> = asking
                .choices
                .iter()
                .zip(self.choices.iter())
                .map(|(choice, state)| {
                    appearance
                        .ui_builder()
                        .button(ButtonVariant::Secondary, state.clone())
                        .with_text_label(choice.clone())
                        .with_style(warpui::ui_components::components::UiComponentStyles {
                            font_size: Some(22.),
                            ..Default::default()
                        })
                        .build()
                        .on_click({
                            let (choice, round) = (choice.clone(), asking.round);
                            move |ctx, _, _| {
                                ctx.dispatch_typed_action(PhonePageAction::Pick(
                                    round,
                                    choice.clone(),
                                ))
                            }
                        })
                        .finish()
                })
                .collect();
            buttons.push(self.button(
                appearance,
                ButtonVariant::Secondary,
                &self.deny,
                "Deny",
                PhonePageAction::Deny(asking.round),
            ));
            block.add_child(
                Container::new(Self::row(buttons))
                    .with_margin_top(12.)
                    .finish(),
            );
            block.finish()
        } else if let Some(invite) = &snapshot.invite {
            let left = invite
                .expires
                .duration_since(SystemTime::now())
                .unwrap_or_default()
                .as_secs();
            // Drawn once for each code, not on every look twice a second.
            let text = invite.text();
            let mut cached = self.qr_cache.borrow_mut();
            if cached
                .as_ref()
                .is_none_or(|(for_text, _)| *for_text != text)
            {
                *cached = qr_matrix_for_url(&text)
                    .ok()
                    .map(|matrix| (text.clone(), matrix));
            }
            let qr = cached
                .as_ref()
                .map(|(_, matrix)| Self::qr(matrix))
                .ok_or(())
                .unwrap_or_else(|_| {
                    Self::text(appearance, "The code could not be drawn.".to_owned())
                });
            Flex::column()
                .with_cross_axis_alignment(CrossAxisAlignment::Start)
                .with_child(qr)
                .with_children(snapshot.typed.as_ref().map(|digits| {
                    // The short code, large enough to read across the desk.
                    Container::new(
                        appearance
                            .ui_builder()
                            .span(format!("{} {}", &digits[..3], &digits[3..]))
                            .with_style(warpui::ui_components::components::UiComponentStyles {
                                font_size: Some(30.),
                                font_weight: Some(warpui::fonts::Weight::Bold),
                                ..Default::default()
                            })
                            .build()
                            .finish(),
                    )
                    .with_margin_top(14.)
                    .finish()
                }))
                .with_children((snapshot.typed.is_some() && !snapshot.away.is_empty()).then(|| {
                    // Away from this Wi-Fi the phone cannot find the Mac by itself: the
                    // address to type with the digits, over the person's VPN.
                    let mut lines = Flex::column().with_cross_axis_alignment(CrossAxisAlignment::Start);
                    lines.add_child(Self::text(
                        appearance,
                        "Not on the same Wi-Fi? Also type this Mac's address:".to_owned(),
                    ));
                    for address in &snapshot.away {
                        lines.add_child(
                            appearance
                                .ui_builder()
                                .span(address.clone())
                                .with_style(warpui::ui_components::components::UiComponentStyles {
                                    font_size: Some(17.),
                                    font_weight: Some(warpui::fonts::Weight::Bold),
                                    ..Default::default()
                                })
                                .build()
                                .finish(),
                        );
                    }
                    Container::new(lines.finish()).with_margin_top(10.).finish()
                }))
                .with_child(
                    Container::new(Self::text(
                        appearance,
                        match &snapshot.typed {
                            Some(_) => format!(
                                "In the Varp app, tap Pair a Computer and scan this code, or tap Enter Code and type \
                                 the six digits. It works once, for {}:{:02} more.",
                                left / 60,
                                left % 60
                            ),
                            None => format!(
                                "In the Varp app, tap Pair a Computer and scan this code. It works once, for {}:{:02} more.",
                                left / 60,
                                left % 60
                            ),
                        },
                    ))
                    .with_margin_top(12.)
                    .finish(),
                )
                .with_child({
                    let copied = COPIED.lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(invite.text().as_str());
                    let mut column = Flex::column()
                        .with_cross_axis_alignment(CrossAxisAlignment::Start)
                        .with_child(Self::row(vec![
                            self.button(
                                appearance,
                                ButtonVariant::Secondary,
                                &self.copy,
                                if copied { "Copied \u{2713}" } else { "Copy code" },
                                PhonePageAction::Copy,
                            ),
                            self.button(appearance, ButtonVariant::Secondary, &self.stop, "Stop", PhonePageAction::Stop),
                        ]));
                    if copied {
                        column.add_child(
                            Container::new(Self::text(
                                appearance,
                                "Copied. On an iPhone signed in to the same Apple Account, tap Paste in the Varp app."
                                    .to_owned(),
                            ))
                            .with_margin_top(10.)
                            .finish(),
                        );
                    }
                    Container::new(column.finish()).with_margin_top(12.).finish()
                })
                .finish()
        } else {
            self.button(
                appearance,
                ButtonVariant::Accent,
                &self.pair,
                "Pair a phone",
                PhonePageAction::Pair,
            )
        };
        column.add_child(Container::new(pairing).with_margin_top(16.).finish());

        column.add_child(
            Container::new(render_separator(appearance))
                .with_vertical_margin(20.)
                .finish(),
        );
        column.add_child(render_sub_header(appearance, "Paired phones", None));
        let phones = phone::phones();
        if phones.is_empty() {
            column.add_child(Self::text(appearance, "No phones yet.".to_owned()));
        }
        let mut states = self.remove.borrow_mut();
        let mut rename_states = self.rename.borrow_mut();
        for paired in phones {
            let state = states.entry(paired.key.clone()).or_default().clone();
            let rename_state = rename_states.entry(paired.key.clone()).or_default().clone();
            if view.renaming.as_ref() == Some(&paired.key) {
                let field = appearance
                    .ui_builder()
                    .text_input(view.name_editor.clone())
                    .with_style(UiComponentStyles {
                        width: Some(280.),
                        padding: Some(Coords {
                            top: 6.,
                            bottom: 6.,
                            left: 10.,
                            right: 10.,
                        }),
                        background: Some(appearance.theme().surface_2().into()),
                        ..Default::default()
                    })
                    .build()
                    .finish();
                column.add_child(
                    Container::new(Self::row(vec![
                        field,
                        self.button(
                            appearance,
                            ButtonVariant::Accent,
                            &self.save_name,
                            "Save",
                            PhonePageAction::SaveName,
                        ),
                        self.button(
                            appearance,
                            ButtonVariant::Secondary,
                            &self.cancel_name,
                            "Cancel",
                            PhonePageAction::CancelName,
                        ),
                    ]))
                    .with_vertical_margin(4.)
                    .finish(),
                );
                continue;
            }
            if view.removing.as_ref() == Some(&paired.key) {
                column.add_child(
                    Container::new(
                        Flex::row()
                            .with_main_axis_alignment(MainAxisAlignment::SpaceBetween)
                            .with_cross_axis_alignment(CrossAxisAlignment::Center)
                            .with_child(Self::text(
                                appearance,
                                format!(
                                    "Remove \u{201c}{}\u{201d}? It is disconnected and can no longer control this Mac.",
                                    paired.name
                                ),
                            ))
                            .with_child(Self::row(vec![
                                self.button(
                                    appearance,
                                    ButtonVariant::Accent,
                                    &state,
                                    "Remove",
                                    PhonePageAction::ConfirmRemove(paired.key.clone()),
                                ),
                                self.button(appearance, ButtonVariant::Secondary, &self.keep, "Keep", PhonePageAction::CancelRemove),
                            ]))
                            .finish(),
                    )
                    .with_vertical_margin(4.)
                    .finish(),
                );
                continue;
            }
            let details = format!(
                "{} \u{b7} paired {} \u{b7} last seen {}",
                paired.name,
                Self::when(paired.paired),
                Self::when(paired.seen)
            );
            column.add_child(
                Container::new(
                    Flex::row()
                        .with_main_axis_alignment(MainAxisAlignment::SpaceBetween)
                        .with_cross_axis_alignment(CrossAxisAlignment::Center)
                        .with_child(Self::text(appearance, details))
                        .with_child(Self::row(vec![
                            self.button(
                                appearance,
                                ButtonVariant::Secondary,
                                &rename_state,
                                "Rename",
                                PhonePageAction::Rename(paired.key.clone()),
                            ),
                            self.button(
                                appearance,
                                ButtonVariant::Secondary,
                                &state,
                                "Remove",
                                PhonePageAction::Remove(paired.key.clone()),
                            ),
                        ]))
                        .finish(),
                )
                .with_vertical_margin(4.)
                .finish(),
            );
        }
        column.add_child(render_sub_header(appearance, "Connect from anywhere", None));
        // What it is now, in one line, and under it what a person needs to know to decide.
        let (status, detail, button, turn) = if snapshot.route {
            let status = match (&snapshot.route_problem, snapshot.enabled, snapshot.route_runs) {
                (Some(problem), _, _) => format!("On, but not working right now: {problem}."),
                (None, false, _) => "On. It starts when Remote Control is turned on.".to_owned(),
                (None, true, true) => {
                    "On. Your paired phones reach this Mac from any network, with no VPN to set up.".to_owned()
                }
                (None, true, false) => "On. Starting\u{2026}".to_owned(),
            };
            let detail = if snapshot.route_problem.is_some() {
                "Your own network and your VPN work as always."
            } else {
                "A new phone can also be paired from anywhere with the QR code. Your own network \
                 and your VPN are still used first."
            };
            (status, detail.to_owned(), "Turn Off", false)
        } else {
            (
                "Off. Your paired phones reach this Mac on your network or over your VPN only.".to_owned(),
                "Turn it on to reach this Mac from any network, mobile data included, with no VPN \
                 to set up. Phone and Mac meet at Varp\u{2019}s relay and connect directly whenever \
                 they can. Everything stays encrypted between the two: the relay cannot read what \
                 you type and never sees your keys. It does see the network addresses of both, and \
                 a list of random ids tells it which phones belong to this Mac."
                    .to_owned(),
                "Turn On",
                true,
            )
        };
        // Said here too: the notification of it is missed while Varp has no window open.
        let status = match &snapshot.route_by {
            Some((name, on, at)) if *on == snapshot.route => format!(
                "{status} Turned {} by \u{201c}{name}\u{201d} {}.",
                if *on { "on" } else { "off" },
                Self::when(*at)
            ),
            _ => status,
        };
        column.add_child(
            Flex::column()
                .with_cross_axis_alignment(CrossAxisAlignment::Start)
                .with_child(Self::text(appearance, status))
                .with_child(
                    Container::new(Self::text(appearance, detail))
                        .with_margin_top(6.)
                        .finish(),
                )
                .with_child(
                    Container::new(self.button(
                        appearance,
                        ButtonVariant::Secondary,
                        &self.route,
                        button,
                        PhonePageAction::Route(turn),
                    ))
                    .with_margin_top(8.)
                    .finish(),
                )
                .finish(),
        );

        column.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rows_of_a_code_are_whole_and_made_of_few_pieces() {
        let text = format!("VARP:1/{}", "GEZDGNBVGY3TQOJQ".repeat(9));
        let matrix = qr_matrix_for_url(&text).unwrap();
        let mut pieces = 0;
        for y in 0..matrix.width() {
            let runs = runs(&matrix, y);
            pieces += runs.iter().filter(|(dark, _)| *dark).count();
            let row: Vec<bool> = runs
                .into_iter()
                .flat_map(|(dark, count)| std::iter::repeat_n(dark, count))
                .collect();
            let wanted: Vec<bool> = (0..matrix.width()).map(|x| matrix.is_dark(x, y)).collect();
            assert_eq!(row, wanted);
        }
        // Each module and all of the white edge had a rectangle of its own before.
        let each = (matrix.width() + QUIET_ZONE_MODULES * 2).pow(2);
        assert!(pieces * 4 < each, "{pieces} of {each}");
    }
}
