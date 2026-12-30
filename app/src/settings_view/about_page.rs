use warp_core::channel::ChannelState;
use warp_core::ui::appearance::Appearance;
use warp_core::ui::theme::ColorScheme;
use warpui::assets::asset_cache::AssetSource;
use warpui::elements::{
    Align, CacheOption, ChildView, ConstrainedBox, Container, CrossAxisAlignment, Element, Flex,
    Image, MainAxisAlignment, MouseStateHandle, ParentElement, Wrap,
};
use warpui::ui_components::components::UiComponent;
use warpui::{AppContext, Entity, TypedActionView, View, ViewContext, ViewHandle};

use super::SettingsSection;
use super::settings_page::{
    MatchData, PageType, SettingsPageEvent, SettingsPageMeta, SettingsPageViewHandle,
    SettingsWidget,
};
use crate::settings::{InstallUpdates, UpdatesEvery, VarpUpdateSettings};
use crate::view_components::{Dropdown, DropdownItem};
use crate::workspace::WorkspaceAction;

pub struct AboutPageView {
    page: PageType<Self>,
    /// Redrawing while a look for a new version is under way.
    ticking: bool,
    /// Fork (Varp): how often Varp looks for a new version, and what it does with one.
    looks: ViewHandle<Dropdown<AboutPageAction>>,
    installs: ViewHandle<Dropdown<AboutPageAction>>,
}

/// Fork (Varp): the new version section.
#[derive(Clone, Debug, PartialEq)]
pub enum AboutPageAction {
    CheckNow,
    Download(String),
    /// Sparkle's window, with what is new and "Install Update".
    Install,
    /// How often it looks by itself; `None`: never.
    SetLooks(Option<UpdatesEvery>),
    SetInstalls(InstallUpdates),
}

impl AboutPageView {
    pub fn new(ctx: &mut ViewContext<AboutPageView>) -> Self {
        use warpui::SingletonEntity as _;
        let looks = ctx.add_typed_action_view(Dropdown::new);
        let installs = ctx.add_typed_action_view(Dropdown::new);
        Self::fill(&looks, &installs, ctx);
        ctx.subscribe_to_model(&VarpUpdateSettings::handle(ctx), |me, _, _, ctx| {
            Self::fill(&me.looks, &me.installs, ctx);
            ctx.notify();
        });
        AboutPageView {
            page: PageType::new_monolith(AboutPageWidget::default(), None, false),
            ticking: false,
            looks,
            installs,
        }
    }

    /// The two choices as they stand in the settings.
    fn fill(
        looks: &ViewHandle<Dropdown<AboutPageAction>>,
        installs: &ViewHandle<Dropdown<AboutPageAction>>,
        ctx: &mut ViewContext<Self>,
    ) {
        use warpui::SingletonEntity as _;
        let settings = VarpUpdateSettings::as_ref(ctx);
        let on = *settings.check_for_new_versions;
        let every = *settings.check_for_new_versions_every;
        let install = *settings.install_new_versions;
        let choices = [
            ("Every day", Some(UpdatesEvery::Day)),
            ("Every week", Some(UpdatesEvery::Week)),
            ("Never", None),
        ];
        let now = on.then_some(every);
        looks.update(ctx, |dropdown, ctx| {
            dropdown.set_items(
                choices
                    .iter()
                    .map(|(words, every)| {
                        DropdownItem::new(*words, AboutPageAction::SetLooks(*every))
                    })
                    .collect(),
                ctx,
            );
            let at = choices.iter().position(|(_, every)| *every == now);
            dropdown.set_selected_by_index(at.unwrap_or(0), ctx);
        });
        let choices = [
            ("Ask me", InstallUpdates::Ask),
            ("When I quit Varp", InstallUpdates::OnQuit),
        ];
        installs.update(ctx, |dropdown, ctx| {
            dropdown.set_items(
                choices
                    .iter()
                    .map(|(words, how)| {
                        DropdownItem::new(*words, AboutPageAction::SetInstalls(*how))
                    })
                    .collect(),
                ctx,
            );
            let at = choices.iter().position(|(_, how)| *how == install);
            dropdown.set_selected_by_index(at.unwrap_or(0), ctx);
        });
    }

    /// Sparkle is told at once what was chosen (the look in `update` reads it by itself).
    fn tell_sparkle(ctx: &mut ViewContext<Self>) {
        #[cfg(target_os = "macos")]
        {
            use warpui::SingletonEntity as _;
            let settings = VarpUpdateSettings::as_ref(ctx);
            let every = (*settings.check_for_new_versions)
                .then_some(*settings.check_for_new_versions_every);
            crate::local_control::remote::sparkle::apply(every, *settings.install_new_versions);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = ctx;
    }

    fn tick(&mut self, ctx: &mut ViewContext<Self>) {
        #[cfg(unix)]
        {
            use crate::local_control::remote::update;
            if self.ticking || update::status() != update::Status::Checking {
                return;
            }
            self.ticking = true;
            ctx.spawn(
                async {
                    warpui::r#async::Timer::after(std::time::Duration::from_millis(400)).await
                },
                |view, _, ctx| {
                    view.ticking = false;
                    ctx.notify();
                    view.tick(ctx);
                },
            );
        }
    }
}

impl Entity for AboutPageView {
    type Event = SettingsPageEvent;
}
impl TypedActionView for AboutPageView {
    type Action = AboutPageAction;

    fn handle_action(&mut self, action: &Self::Action, ctx: &mut ViewContext<Self>) {
        match action {
            AboutPageAction::CheckNow => {
                #[cfg(unix)]
                crate::local_control::remote::update::check_now();
                // Sparkle says in its own window what it found.
                #[cfg(target_os = "macos")]
                crate::local_control::remote::sparkle::check_now();
                self.tick(ctx);
            }
            AboutPageAction::Download(url) => ctx.open_url(url),
            AboutPageAction::Install => {
                #[cfg(target_os = "macos")]
                crate::local_control::remote::sparkle::check_now();
            }
            AboutPageAction::SetLooks(every) => {
                use ::settings::Setting as _;
                use warpui::SingletonEntity as _;
                let every = *every;
                VarpUpdateSettings::handle(ctx).update(ctx, |settings, ctx| {
                    let saved = settings
                        .check_for_new_versions
                        .set_value(every.is_some(), ctx)
                        .and_then(|_| match every {
                            Some(every) => {
                                settings.check_for_new_versions_every.set_value(every, ctx)
                            }
                            None => Ok(()),
                        });
                    if let Err(error) = saved {
                        log::warn!(
                            "how often Varp looks for a new version was not saved: {error:#}"
                        );
                    }
                });
                Self::tell_sparkle(ctx);
            }
            AboutPageAction::SetInstalls(how) => {
                use ::settings::Setting as _;
                use warpui::SingletonEntity as _;
                let how = *how;
                VarpUpdateSettings::handle(ctx).update(ctx, |settings, ctx| {
                    if let Err(error) = settings.install_new_versions.set_value(how, ctx) {
                        log::warn!("what Varp does with a new version was not saved: {error:#}");
                    }
                });
                Self::tell_sparkle(ctx);
            }
        }
        ctx.notify();
    }
}

impl View for AboutPageView {
    fn ui_name() -> &'static str {
        "AboutPage"
    }

    fn render(&self, app: &AppContext) -> Box<dyn Element> {
        self.page.render(self, app)
    }
}

#[derive(Default)]
struct AboutPageWidget {
    copy_version_button_mouse_state: MouseStateHandle,
    download: MouseStateHandle,
    install: MouseStateHandle,
    check_now: MouseStateHandle,
}

impl SettingsWidget for AboutPageWidget {
    type View = AboutPageView;

    fn search_terms(&self) -> &str {
        "about warp version update new version download"
    }

    fn render(
        &self,
        view: &AboutPageView,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let theme = appearance.theme();
        let ui_builder = appearance.ui_builder();

        let image_path = if theme.inferred_color_scheme() == ColorScheme::LightOnDark {
            "bundled/svg/warp-logo-with-light-title.svg"
        } else {
            "bundled/svg/warp-logo-with-dark-title.svg"
        };

        let version = shown_version();

        let version_text = ui_builder
            .span(version.to_string())
            .with_soft_wrap()
            .build()
            .with_margin_top(16.)
            .finish();

        let copy_version_icon = appearance
            .ui_builder()
            .copy_button(16., self.copy_version_button_mouse_state.clone())
            .build()
            .on_click(move |ctx, _, _| {
                ctx.dispatch_typed_action(WorkspaceAction::CopyVersion(version));
            })
            .finish();

        let version_row = Wrap::row()
            .with_main_axis_alignment(MainAxisAlignment::Center)
            .with_children([
                version_text,
                Container::new(copy_version_icon)
                    .with_margin_top(16.)
                    .with_padding_left(6.)
                    .finish(),
            ]);

        Align::new(
            Flex::column()
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_child(
                    ConstrainedBox::new(
                        Image::new(
                            AssetSource::Bundled { path: image_path },
                            CacheOption::BySize,
                        )
                        .finish(),
                    )
                    .with_max_height(100.)
                    .with_max_width(350.)
                    .finish(),
                )
                .with_child(version_row.finish())
                .with_child(
                    ui_builder
                        .span(if ChannelState::has_warp_server() {
                            "Copyright 2026 Warp"
                        } else {
                            // Varp: the one place that names the app it is forked from.
                            "A fork of Warp (github.com/warpdotdev/warp). Copyright 2020-2026 Denver Technologies, Inc."
                        })
                        .build()
                        .with_margin_top(16.)
                        .finish(),
                )
                .with_children((!ChannelState::has_warp_server()).then(|| {
                    // The licence and where the source of this very version is (AGPL-3.0,
                    // section 6), and where the other licences are.
                    let tag = varp_version().map_or_else(|| "personal".to_owned(), |version| format!("v{version}"));
                    ui_builder
                        .span(format!(
                            "Free software under the GNU Affero General Public License v3, \
                             provided with no warranty. Source: github.com/iherdt/varp/tree/{tag}. \
                             Licences of the parts it uses: THIRD_PARTY_LICENSES.txt in the app."
                        ))
                        .with_soft_wrap()
                        .build()
                        .with_margin_top(8.)
                        .finish()
                }))
                .with_children(self.new_version(view, appearance, app))
                .finish(),
        )
        .finish()
    }
}

impl AboutPageWidget {
    /// Fork (Varp): whether a new version is out, a way to look now, the way to get it, and
    /// the two choices: how often Varp looks, and what it does with a new version (see
    /// `local_control::remote::{update, sparkle}`).
    #[cfg(unix)]
    fn new_version(
        &self,
        view: &AboutPageView,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Option<Box<dyn Element>> {
        use warpui::SingletonEntity as _;
        use warpui::ui_components::button::ButtonVariant;

        use crate::local_control::remote::update::{self, Status};

        if ChannelState::has_warp_server() || update::own_version().is_none() {
            return None;
        }
        let ui_builder = appearance.ui_builder();
        let settings = VarpUpdateSettings::as_ref(app);
        let looks = *settings.check_for_new_versions;
        #[cfg(target_os = "macos")]
        let installs = crate::local_control::remote::sparkle::is_there();
        #[cfg(not(target_os = "macos"))]
        let installs = false;
        let status = update::status();
        let time = |at: &std::time::SystemTime| {
            chrono::DateTime::<chrono::Local>::from(*at)
                .format("%b %-d, %-I:%M %p")
                .to_string()
        };
        let said = match &status {
            Status::Available(available) => format!("Varp {} is available.", available.version),
            Status::Checking => "Looking for a new version\u{2026}".to_owned(),
            Status::UpToDate(at) => format!("Varp is up to date (looked {}).", time(at)),
            Status::Failed(error) => format!("Could not look for a new version: {error}."),
            Status::NotChecked if looks => "Varp looks for new versions by itself.".to_owned(),
            Status::NotChecked => "Varp does not look for new versions by itself.".to_owned(),
        };
        let button = |state: &MouseStateHandle, variant, label: &str, action: AboutPageAction| {
            ui_builder
                .button(variant, state.clone())
                .with_text_label(label.to_owned())
                .build()
                .on_click(move |ctx, _, _| ctx.dispatch_typed_action(action.clone()))
                .finish()
        };
        let mut buttons = Flex::row().with_cross_axis_alignment(CrossAxisAlignment::Center);
        let mut first = true;
        let mut add = |buttons: &mut Flex, one: Box<dyn Element>| {
            let margin = if first { 0. } else { 8. };
            first = false;
            buttons.add_child(Container::new(one).with_margin_left(margin).finish());
        };
        if let Status::Available(available) = &status {
            // With Sparkle, in its window: what is new, and a click installs it. The download stays
            // as the way that needs nothing else.
            if installs {
                let install = button(
                    &self.install,
                    ButtonVariant::Accent,
                    "Install\u{2026}",
                    AboutPageAction::Install,
                );
                add(&mut buttons, install);
            }
            let download = button(
                &self.download,
                if installs {
                    ButtonVariant::Secondary
                } else {
                    ButtonVariant::Accent
                },
                "Download",
                AboutPageAction::Download(available.url.clone()),
            );
            add(&mut buttons, download);
        }
        if status != Status::Checking {
            let check = button(
                &self.check_now,
                ButtonVariant::Secondary,
                "Check Now",
                AboutPageAction::CheckNow,
            );
            add(&mut buttons, check);
        }
        let choice = |words: &str, dropdown: &ViewHandle<Dropdown<AboutPageAction>>| {
            Flex::row()
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_child(
                    Container::new(ui_builder.span(words.to_owned()).build().finish())
                        .with_padding_right(12.)
                        .finish(),
                )
                .with_child(ChildView::new(dropdown).finish())
                .finish()
        };
        let mut section = Flex::column()
            .with_cross_axis_alignment(CrossAxisAlignment::Center)
            .with_child(ui_builder.span(said).with_soft_wrap().build().finish())
            .with_child(
                Container::new(buttons.finish())
                    .with_margin_top(10.)
                    .finish(),
            )
            .with_child(
                Container::new(choice("Check for updates:", &view.looks))
                    .with_margin_top(16.)
                    .finish(),
            );
        if installs {
            section.add_child(
                Container::new(choice("Install updates:", &view.installs))
                    .with_margin_top(8.)
                    .finish(),
            );
            section.add_child(
                Container::new(
                    ui_builder
                        .span("Varp never restarts by itself.".to_owned())
                        .build()
                        .finish(),
                )
                .with_margin_top(8.)
                .finish(),
            );
        }
        Some(
            Container::new(section.finish())
                .with_margin_top(28.)
                .finish(),
        )
    }

    #[cfg(not(unix))]
    fn new_version(
        &self,
        _view: &AboutPageView,
        _appearance: &Appearance,
        _app: &AppContext,
    ) -> Option<Box<dyn Element>> {
        None
    }
}

impl SettingsPageMeta for AboutPageView {
    fn section() -> SettingsSection {
        SettingsSection::About
    }

    fn should_render(&self, _ctx: &AppContext) -> bool {
        true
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

impl From<ViewHandle<AboutPageView>> for SettingsPageViewHandle {
    fn from(view_handle: ViewHandle<AboutPageView>) -> Self {
        SettingsPageViewHandle::About(view_handle)
    }
}

/// Varp's own version (script/personal/VERSION, written into the bundle by the build), then
/// the upstream Warp release it is built from. Read once.
fn shown_version() -> &'static str {
    static SHOWN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SHOWN.get_or_init(|| {
        let upstream = ChannelState::app_version().unwrap_or("v#.##.###");
        match varp_version() {
            Some(varp) => format!("Version {varp} (from Warp {upstream})"),
            None => upstream.to_owned(),
        }
    })
}

/// The version in the app bundle's Info.plist (`CFBundleShortVersionString`), when the app
/// runs from a bundle.
fn varp_version() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let info = exe.parent()?.parent()?.join("Info.plist");
    let value: plist::Value = plist::from_file(info).ok()?;
    let version = value
        .as_dictionary()?
        .get("CFBundleShortVersionString")?
        .as_string()?;
    (!version.is_empty()).then(|| version.to_owned())
}
