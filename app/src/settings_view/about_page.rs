use warp_core::channel::ChannelState;
use warp_core::ui::appearance::Appearance;
use warp_core::ui::theme::ColorScheme;
use warpui::assets::asset_cache::AssetSource;
use warpui::elements::{
    Align, CacheOption, ConstrainedBox, Container, CrossAxisAlignment, Element, Flex, Image,
    MainAxisAlignment, MouseStateHandle, ParentElement, Wrap,
};
use warpui::ui_components::components::UiComponent;
use warpui::{AppContext, Entity, TypedActionView, View, ViewContext, ViewHandle};

use super::SettingsSection;
use super::settings_page::{
    MatchData, PageType, SettingsPageEvent, SettingsPageMeta, SettingsPageViewHandle,
    SettingsWidget,
};
use crate::workspace::WorkspaceAction;

pub struct AboutPageView {
    page: PageType<Self>,
    /// Redrawing while a look for a new version is under way.
    ticking: bool,
}

/// Fork (Varp): the new version section.
#[derive(Clone, Debug)]
pub enum AboutPageAction {
    CheckNow,
    Download(String),
    ToggleDailyCheck,
}

impl AboutPageView {
    pub fn new(_ctx: &mut ViewContext<AboutPageView>) -> Self {
        AboutPageView {
            page: PageType::new_monolith(AboutPageWidget::default(), None, false),
            ticking: false,
        }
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
                async { warpui::r#async::Timer::after(std::time::Duration::from_millis(400)).await },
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
                self.tick(ctx);
            }
            AboutPageAction::Download(url) => ctx.open_url(url),
            AboutPageAction::ToggleDailyCheck => {
                use ::settings::ToggleableSetting as _;
                use warpui::SingletonEntity as _;
                crate::settings::VarpUpdateSettings::handle(ctx).update(ctx, |settings, ctx| {
                    if let Err(error) = settings.check_for_new_versions.toggle_and_save_value(ctx) {
                        log::warn!("the daily check setting was not saved: {error:#}");
                    }
                });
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
    check_now: MouseStateHandle,
    daily: warpui::ui_components::switch::SwitchStateHandle,
}

impl SettingsWidget for AboutPageWidget {
    type View = AboutPageView;

    fn search_terms(&self) -> &str {
        "about warp version update new version download"
    }

    fn render(
        &self,
        _view: &AboutPageView,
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
                             provided with no warranty. Source: github.com/iherdt/varp-macos/tree/{tag}. \
                             Licences of the parts it uses: THIRD_PARTY_LICENSES.txt in the app."
                        ))
                        .with_soft_wrap()
                        .build()
                        .with_margin_top(8.)
                        .finish()
                }))
                .with_children(self.new_version(appearance, app))
                .finish(),
        )
        .finish()
    }
}

impl AboutPageWidget {
    /// Fork (Varp): whether a new version is out, a way to look now, the download, and
    /// the daily look on or off (see `local_control::remote::update`).
    #[cfg(unix)]
    fn new_version(&self, appearance: &Appearance, app: &AppContext) -> Option<Box<dyn Element>> {
        use warpui::SingletonEntity as _;
        use warpui::ui_components::button::ButtonVariant;

        use crate::local_control::remote::update::{self, Status};

        if ChannelState::has_warp_server() || update::own_version().is_none() {
            return None;
        }
        let ui_builder = appearance.ui_builder();
        let daily = *crate::settings::VarpUpdateSettings::as_ref(app).check_for_new_versions;
        let status = update::status();
        let said = match &status {
            Status::Available(available) => format!("Varp {} is available.", available.version),
            Status::Checking => "Looking for a new version\u{2026}".to_owned(),
            Status::UpToDate(at) => format!(
                "Varp is up to date (looked at {}).",
                chrono::DateTime::<chrono::Local>::from(*at).format("%-I:%M %p")
            ),
            Status::Failed(error) => format!("Could not look for a new version: {error}."),
            Status::NotChecked if daily => "Varp looks for a new version once a day.".to_owned(),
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
        if let Status::Available(available) = &status {
            buttons.add_child(button(
                &self.download,
                ButtonVariant::Accent,
                "Download",
                AboutPageAction::Download(available.url.clone()),
            ));
        }
        if status != Status::Checking {
            buttons.add_child(
                Container::new(button(
                    &self.check_now,
                    ButtonVariant::Secondary,
                    "Check Now",
                    AboutPageAction::CheckNow,
                ))
                .with_margin_left(if matches!(status, Status::Available(_)) { 8. } else { 0. })
                .finish(),
            );
        }
        let switch = ui_builder
            .switch(self.daily.clone())
            .check(daily)
            .build()
            .on_click(|ctx, _, _| ctx.dispatch_typed_action(AboutPageAction::ToggleDailyCheck))
            .finish();
        let daily_row = Flex::row()
            .with_cross_axis_alignment(CrossAxisAlignment::Center)
            .with_child(switch)
            .with_child(
                Container::new(
                    ui_builder
                        .span("Look for a new version once a day (never installed by itself)".to_owned())
                        .build()
                        .finish(),
                )
                .with_padding_left(8.)
                .finish(),
            )
            .finish();
        Some(
            Flex::column()
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_child(ui_builder.span(said).with_soft_wrap().build().finish())
                .with_child(Container::new(buttons.finish()).with_margin_top(10.).finish())
                .with_child(Container::new(daily_row).with_margin_top(12.).finish())
                .finish(),
        )
        .map(|section| Container::new(section).with_margin_top(28.).finish())
    }

    #[cfg(not(unix))]
    fn new_version(&self, _appearance: &Appearance, _app: &AppContext) -> Option<Box<dyn Element>> {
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
    let version = value.as_dictionary()?.get("CFBundleShortVersionString")?.as_string()?;
    (!version.is_empty()).then(|| version.to_owned())
}
