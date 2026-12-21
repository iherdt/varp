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
}

impl AboutPageView {
    pub fn new(_ctx: &mut ViewContext<AboutPageView>) -> Self {
        AboutPageView {
            page: PageType::new_monolith(AboutPageWidget::default(), None, false),
        }
    }
}

impl Entity for AboutPageView {
    type Event = SettingsPageEvent;
}
impl TypedActionView for AboutPageView {
    type Action = ();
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
}

impl SettingsWidget for AboutPageWidget {
    type View = AboutPageView;

    fn search_terms(&self) -> &str {
        "about warp version"
    }

    fn render(
        &self,
        _view: &AboutPageView,
        appearance: &Appearance,
        _app: &AppContext,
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
                .finish(),
        )
        .finish()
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
