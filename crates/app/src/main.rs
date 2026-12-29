mod engine_client;
mod shortcuts;
mod view;

use std::{rc::Rc, sync::Arc};

use gpui_kit::assets::AllAssets;
use gpui_kit::component::{
    Theme, ThemeMode, ThemeSet, TitleBar,
    highlighter::{GrammarConfig, LanguageRegistry},
    input::{BracketPair, language_config::LanguageConfig, set_language_config},
};
use gpui_kit::{
    AppContext as _, Bounds, KeyBinding, TaskExt as _, WindowBounds, WindowDecorations,
    WindowOptions, application, open_window, point, px, size,
};
use view::{
    NextPage, OpenDocument, OpenFolder, PreviousPage, RefreshPreview, SaveDocument, ToggleFiles,
    TogglePreview, ToggleProblems, TypzedView,
};

const APP_ICON: &[u8] = include_bytes!("../assets/typzed.png");

fn main() -> anyhow::Result<()> {
    if std::env::args().any(|argument| argument == "--engine") {
        typzed_engine::run().map_err(anyhow::Error::msg)?;
        return Ok(());
    }
    let path = std::env::args_os().nth(1);
    #[cfg(target_os = "linux")]
    let app = if std::env::var_os("TYPZED_X11").is_some() {
        gpui_kit::platform::linux(gpui_kit::WindowingModes::X11)
    } else {
        application()
    };
    #[cfg(not(target_os = "linux"))]
    let app = application();
    let themes: ThemeSet = serde_json::from_str(include_str!("themes.json"))?;
    let icon = image::load_from_memory_with_format(APP_ICON, image::ImageFormat::Png)?
        .thumbnail(128, 128)
        .into_rgba8();
    app.with_assets(AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        Theme::update(cx, |theme| {
            for config in themes.themes {
                if config.mode.is_dark() {
                    theme.dark_theme = Rc::new(config);
                } else {
                    theme.light_theme = Rc::new(config);
                }
            }
        });
        Theme::change(ThemeMode::Dark, None, cx);
        shortcuts::bind(cx);
        cx.bind_keys([
            KeyBinding::new("alt-pageup", PreviousPage, None),
            KeyBinding::new("alt-pagedown", NextPage, None),
            KeyBinding::new("ctrl-b", ToggleFiles, None),
            KeyBinding::new("cmd-b", ToggleFiles, None),
            KeyBinding::new("ctrl-shift-m", ToggleProblems, None),
            KeyBinding::new("cmd-shift-m", ToggleProblems, None),
            KeyBinding::new("ctrl-k ctrl-o", OpenFolder, None),
            KeyBinding::new("cmd-k cmd-o", OpenFolder, None),
            KeyBinding::new("ctrl-o", OpenDocument, None),
            KeyBinding::new("cmd-o", OpenDocument, None),
            KeyBinding::new("ctrl-s", SaveDocument, None),
            KeyBinding::new("cmd-s", SaveDocument, None),
            KeyBinding::new("ctrl-shift-r", RefreshPreview, None),
            KeyBinding::new("cmd-shift-r", RefreshPreview, None),
            KeyBinding::new("ctrl-shift-p", TogglePreview, None),
            KeyBinding::new("cmd-shift-p", TogglePreview, None),
        ]);
        LanguageRegistry::singleton().register(
            "typst",
            &GrammarConfig::new(
                "typst",
                arborium_typst::language().into(),
                Vec::new(),
                arborium_typst::HIGHLIGHTS_QUERY,
                arborium_typst::INJECTIONS_QUERY,
                arborium_typst::LOCALS_QUERY,
            ),
        );
        set_language_config(
            "typst",
            LanguageConfig::default().brackets([
                BracketPair::new("(", ")"),
                BracketPair::new("[", "]"),
                BracketPair::new("{", "}"),
                BracketPair::new("$", "$"),
            ]),
            cx,
        );
        let options = WindowOptions {
            icon: Some(Arc::new(icon)),
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(40.), px(40.)),
                size(px(1440.), px(900.)),
            ))),
            window_min_size: Some(size(px(820.), px(480.))),
            window_decorations: Some(WindowDecorations::Client),
            ..TitleBar::window_options()
        };
        open_window(options, cx, |window, cx| {
            cx.new(|cx| TypzedView::new(path.map(Into::into), window, cx))
        })
        .detach_and_log_err(cx);
    });
    Ok(())
}
