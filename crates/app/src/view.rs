mod resource;

use gpui_kit::base::StyledExt as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use typzed_preview::ResourceKind;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, Theme, ThemeMode, TitleBar,
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Editor, EditorState, Input, InputEdit, InputEditsEvent, InputState, Rope},
    list::ListItem,
    menu::{PopupMenu, PopupMenuItem},
    progress::Progress,
    resizable::{h_resizable, resizable_panel},
    tree::{TreeItem, TreeState, tree},
    v_flex,
};
use gpui_kit::{
    AppContext as _, Context, Entity, Image, ImageFormat, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, PathPromptOptions, Pixels, Point, Render, RenderImage,
    ScrollDelta, ScrollEvent, ScrollHandle, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, actions, canvas, div, img, prelude::FluentBuilder as _, px,
};
use typzed_document::{Document, FileContent, MAIN_FILE};
use typzed_protocol::{Diagnostic, JumpTarget, PageSize, Request, Response, Severity};

use crate::engine_client::{EngineClient, EngineEvent};
use crate::shortcuts::EditorCommand;

actions!(
    typzed,
    [
        OpenDocument,
        OpenFolder,
        SaveDocument,
        RefreshPreview,
        TogglePreview,
        ToggleFiles,
        ToggleProblems,
        PreviousPage,
        NextPage
    ]
);

struct CursorStatus {
    editor: Entity<EditorState>,
    _subscription: Subscription,
}

impl Render for CursorStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cursor = self.editor.read(cx).cursor_position();
        div().child(format!(
            "行 {}, 列 {}",
            cursor.line + 1,
            cursor.character + 1
        ))
    }
}

struct PreviewPage {
    width: f32,
    height: f32,
    svg: Option<Arc<Vec<u8>>>,
    image: Option<Arc<RenderImage>>,
    needs_render: bool,
    failed: bool,
    loading: bool,
}

pub struct TypzedView {
    app_icon: Arc<Image>,
    document: Document,
    open_task: Option<Task<()>>,
    open_progress: Option<u8>,
    pending_text: BTreeSet<String>,
    tree: Entity<TreeState>,
    editor: Entity<EditorState>,
    cursor: Entity<CursorStatus>,
    open_files: Vec<String>,
    current_file: String,
    resource: Option<resource::ResourceTab>,
    engine: Option<EngineClient>,
    engine_task: Option<Task<()>>,
    engine_ready: bool,
    compiling: bool,
    pending_compile: bool,
    compile_task: Option<Task<()>>,
    status: String,
    diagnostics: Vec<Diagnostic>,
    show_files: bool,
    show_problems: bool,
    show_preview: bool,
    preview_revision: Option<u64>,
    export_path: Option<(PathBuf, bool)>,
    saved_output: Option<u64>,
    generated_pdf: Option<PathBuf>,
    pages: Vec<PreviewPage>,
    preview_scroll: ScrollHandle,
    zoom_anchor: Option<(usize, Point<Pixels>, Point<f32>)>,
    render_generation: u64,
    preview_dpi: u16,
    zoom: f32,
    fit_width: bool,
    rename_input: Option<(String, Entity<InputState>)>,
    clipboard: Option<(String, bool)>,
    window_title: String,
    pending_source_jump: Option<(String, usize, usize)>,
    pending_editor_reset: bool,
    _subscriptions: Vec<Subscription>,
}

impl TypzedView {
    pub fn new(path: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let document = Document::new();
        let source = document.text(MAIN_FILE).unwrap_or_default().to_owned();
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("typst")
                .line_number(true)
                .folding(true)
                .default_value(source)
        });
        editor.update(cx, |editor, cx| editor.focus(window, cx));
        let tree = cx.new(|cx| {
            let mut state = TreeState::new(cx).items(build_tree_items(&document));
            state.set_selected_item(Some(&TreeItem::new(MAIN_FILE, MAIN_FILE)), cx);
            state
        });
        let mut skipped_edit = false;
        let subscription =
            cx.subscribe(&editor, move |this, state, event: &InputEditsEvent, cx| {
                let Some(last) = event.edits().last() else {
                    return;
                };
                if &last.1 != state.read(cx).text() {
                    skipped_edit = true;
                    return;
                }
                // Rapid commands can queue several events before the first callback.
                // The final delta alone cannot reconstruct the skipped edits.
                let resync = std::mem::take(&mut skipped_edit);
                let edits = if resync {
                    std::slice::from_ref(last)
                } else {
                    event.edits()
                };
                this.editor_changed(edits, resync, cx);
            });
        let cursor = cx.new(|cx| CursorStatus {
            editor: editor.clone(),
            _subscription: cx.observe(&editor, |_, _, cx| cx.notify()),
        });
        let mut this = Self {
            app_icon: Arc::new(Image::from_bytes(
                ImageFormat::Png,
                crate::APP_ICON.to_vec(),
            )),
            document,
            open_task: None,
            open_progress: None,
            pending_text: BTreeSet::new(),
            tree,
            editor,
            cursor,
            open_files: vec![MAIN_FILE.to_owned()],
            current_file: MAIN_FILE.to_owned(),
            resource: None,
            engine: None,
            engine_task: None,
            engine_ready: false,
            compiling: false,
            pending_compile: false,
            compile_task: None,
            status: "正在启动 Typst 引擎…".to_owned(),
            diagnostics: Vec::new(),
            show_files: true,
            show_problems: false,
            show_preview: true,
            preview_revision: None,
            export_path: None,
            saved_output: None,
            generated_pdf: None,
            pages: Vec::new(),
            preview_scroll: ScrollHandle::new(),
            zoom_anchor: None,
            render_generation: 0,
            preview_dpi: 0,
            zoom: 1.0,
            fit_width: true,
            rename_input: None,
            clipboard: None,
            window_title: "Typzed".to_owned(),
            pending_source_jump: None,
            pending_editor_reset: false,
            _subscriptions: vec![subscription],
        };
        if let Some(path) = path {
            this.open_document(path, cx);
        } else {
            this.start_engine(EngineClient::spawn(this.document.clone()), cx);
        }
        this
    }

    fn editor_changed(
        &mut self,
        edits: &[(InputEdit, Rope)],
        resync: bool,
        cx: &mut Context<Self>,
    ) {
        let before = self.document.revision();
        let dirty = self.document.is_dirty();
        for (edit, text) in edits {
            let Ok(current) = self.document.text(&self.current_file) else {
                return;
            };
            if resync || current.len() + edit.new_end_byte != text.len() + edit.old_end_byte {
                let snapshot = text.to_string();
                if current != snapshot {
                    let _ = self.document.set_text(&self.current_file, snapshot);
                }
                continue;
            }
            let inserted = text.slice(edit.start_byte..edit.new_end_byte).to_string();
            if self
                .document
                .edit_text(
                    &self.current_file,
                    edit.start_byte..edit.old_end_byte,
                    &inserted,
                )
                .is_err()
            {
                // A full replacement also handles IME and undo batches with stale ranges.
                let _ = self.document.set_text(&self.current_file, text.to_string());
            }
        }
        if self.document.revision() != before {
            self.pending_text.insert(self.current_file.clone());
            self.schedule_compile(cx);
            if !dirty {
                cx.notify();
            }
        }
    }

    fn flush_text(&mut self) -> anyhow::Result<()> {
        for path in std::mem::take(&mut self.pending_text) {
            let text = self.document.text(&path)?.to_owned();
            self.send(Request::SetText { path, text })?;
        }
        Ok(())
    }

    fn start_engine(
        &mut self,
        result: anyhow::Result<(EngineClient, async_channel::Receiver<EngineEvent>)>,
        cx: &mut Context<Self>,
    ) {
        self.engine_task = None;
        self.engine = None;
        self.engine_ready = false;
        self.compiling = false;
        self.pending_compile = false;
        match result {
            Ok((engine, events)) => {
                self.engine = Some(engine);
                self.engine_task = Some(cx.spawn(async move |this, cx| {
                    while let Ok(event) = events.recv().await {
                        let alive = this
                            .update(cx, |this, cx| {
                                this.handle_engine_event(event, cx);
                            })
                            .is_ok();
                        if !alive {
                            break;
                        }
                    }
                }));
            }
            Err(error) => self.status = format!("无法启动 Typst 引擎：{error}"),
        }
    }

    fn handle_engine_event(&mut self, event: EngineEvent, cx: &mut Context<Self>) {
        match event {
            EngineEvent::Disconnected(message) => {
                self.engine_ready = false;
                self.compiling = false;
                self.export_path = None;
                self.status = message;
            }
            EngineEvent::Response(Response::Ready { package_roots }, _) => {
                if !self.engine_ready {
                    self.engine_ready = true;
                    self.status = format!("Typst 已就绪 · {} 个本地包目录", package_roots.len());
                    self.request_compile(cx);
                }
            }
            EngineEvent::Response(
                Response::Compiled {
                    revision,
                    duration_ms,
                    diagnostics,
                    pages,
                },
                _,
            ) => {
                self.compiling = false;
                if revision == self.document.revision() {
                    self.diagnostics = diagnostics;
                    self.status = format!("预览已更新 · {duration_ms} ms");
                    self.load_pages(revision, pages);
                    self.export_saved_output();
                }
                self.compile_latest_if_needed(cx);
            }
            EngineEvent::Response(
                Response::CompileFailed {
                    revision,
                    diagnostics,
                },
                _,
            ) => {
                self.compiling = false;
                if revision == self.document.revision() {
                    let errors = diagnostics
                        .iter()
                        .filter(|diagnostic| diagnostic.severity == Severity::Error)
                        .count();
                    self.diagnostics = diagnostics;
                    self.show_problems = true;
                    self.status = if self.preview_revision.is_some() {
                        format!("编译失败 · {errors} 个错误，保留上次预览")
                    } else {
                        format!("编译失败 · {errors} 个错误")
                    };
                }
                self.compile_latest_if_needed(cx);
            }
            EngineEvent::Response(Response::PreviewPage { revision, page, .. }, svg) => {
                if Some(revision) == self.preview_revision
                    && let Some(index) = page.checked_sub(1)
                    && let Some(entry) = self.pages.get_mut(index)
                {
                    entry.loading = false;
                    entry.failed = svg.is_none();
                    entry.svg = svg.map(Arc::new);
                    if entry.failed && !self.compiling {
                        self.status = "无法加载预览页面".to_owned();
                    }
                }
            }
            EngineEvent::Response(Response::Exported { .. }, Some(pdf)) => {
                if let Some((path, automatic)) = self.export_path.take() {
                    let replace = !automatic || self.generated_pdf.as_ref() == Some(&path);
                    let project = self.document.path().map(Path::to_owned);
                    cx.spawn(async move |this, cx| {
                        let result = cx
                            .background_executor()
                            .spawn(async move { write_pdf(&path, &pdf, replace).map(|_| path) })
                            .await;
                        let _ = this.update(cx, |this, cx| {
                            if this.document.path() != project.as_deref() {
                                return;
                            }
                            this.status = match result {
                                Ok(path) => {
                                    if automatic {
                                        this.generated_pdf = Some(path.clone());
                                    }
                                    format!("已导出 {}", path.display())
                                }
                                Err(error) => error.to_string(),
                            };
                            cx.notify();
                        });
                    })
                    .detach();
                }
            }
            EngineEvent::Response(Response::Exported { .. }, None) => {
                self.export_path = None;
                self.status = "PDF 导出失败".to_owned();
            }
            EngineEvent::Response(Response::Jump { revision, target }, _) => {
                if Some(revision) == self.preview_revision {
                    self.handle_jump(target, cx);
                }
            }
            EngineEvent::Response(Response::Error { message }, _) => {
                self.compiling = false;
                self.export_path = None;
                self.status = message;
            }
        }
        cx.notify();
    }

    fn schedule_compile(&mut self, cx: &mut Context<Self>) {
        self.compile_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(350))
                .await;
            let _ = this.update(cx, |this, cx| this.request_compile(cx));
        }));
    }

    fn request_compile(&mut self, cx: &mut Context<Self>) {
        if !self.engine_ready {
            return;
        }
        if self.compiling {
            self.pending_compile = true;
            return;
        }
        self.pending_compile = false;
        let revision = self.document.revision();
        match self
            .flush_text()
            .and_then(|_| self.send(Request::Compile { revision }))
        {
            Ok(()) => {
                self.compiling = true;
                self.status = "正在编译…".to_owned();
            }
            Err(error) => self.status = format!("无法请求编译：{error}"),
        }
        cx.notify();
    }

    fn compile_latest_if_needed(&mut self, cx: &mut Context<Self>) {
        if self.pending_compile {
            self.pending_compile = false;
            self.schedule_compile(cx);
        }
    }

    fn send(&self, request: Request) -> anyhow::Result<()> {
        match &self.engine {
            Some(engine) => engine.send(request),
            None => Err(anyhow::anyhow!("Typst 引擎未运行")),
        }
    }

    fn load_pages(&mut self, revision: u64, pages: Vec<PageSize>) {
        self.preview_revision = Some(revision);
        self.render_generation = self.render_generation.wrapping_add(1);
        let mut previous = std::mem::take(&mut self.pages).into_iter();
        self.pages = pages
            .into_iter()
            .map(|size| PreviewPage {
                width: size.width,
                height: size.height,
                svg: None,
                image: previous.next().and_then(|page| page.image),
                needs_render: true,
                loading: false,
                failed: false,
            })
            .collect();
    }

    fn request_visible_pages(&mut self, cx: &mut Context<Self>) {
        if self.pages.is_empty() || !self.show_preview {
            return;
        }
        let first = self.preview_scroll.top_item().min(self.pages.len() - 1);
        let last = (self.preview_scroll.bottom_item() + 1).min(self.pages.len() - 1);
        let dpi = (96.0 * self.effective_zoom()).round().clamp(24.0, 300.0) as u16;
        if self.preview_dpi != dpi {
            self.preview_dpi = dpi;
            self.invalidate_page_images();
        }
        let generation = self.render_generation;
        let Some(revision) = self.preview_revision else {
            return;
        };
        for (index, page) in self.pages.iter_mut().enumerate() {
            if (index + 1 < first || index > last + 1) && !page.loading {
                page.image = None;
                page.svg = None;
                page.needs_render = true;
            }
        }
        for index in first..=last {
            let page = &mut self.pages[index];
            if !page.needs_render || page.loading || page.failed {
                continue;
            }
            page.loading = true;
            cx.notify();
            let Some(svg) = page.svg.clone() else {
                if let Err(error) = self.send(Request::PreviewPage {
                    revision,
                    page: index + 1,
                }) {
                    self.pages[index].failed = true;
                    self.pages[index].loading = false;
                    self.status = error.to_string();
                }
                continue;
            };
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move { render_image(&svg, dpi) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.render_generation != generation {
                        return;
                    }
                    let page = &mut this.pages[index];
                    page.loading = false;
                    match result {
                        Ok(image) => {
                            page.image = Some(image);
                            page.needs_render = false;
                        }
                        Err(error) => {
                            page.failed = true;
                            this.status = error.to_string();
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn effective_zoom(&self) -> f32 {
        if !self.fit_width {
            return self.zoom;
        }
        let Some(page) = self.pages.iter().max_by(|a, b| a.width.total_cmp(&b.width)) else {
            return self.zoom;
        };
        let viewport = f32::from(self.preview_scroll.bounds().size.width);
        if viewport <= 0.0 {
            return self.zoom;
        }
        ((viewport - 40.0) / (page.width * 96.0 / 72.0)).clamp(0.2, 4.0)
    }

    fn invalidate_page_images(&mut self) {
        self.render_generation = self.render_generation.wrapping_add(1);
        for page in &mut self.pages {
            page.needs_render = true;
            if page.svg.is_some() {
                page.loading = false;
                page.failed = false;
            }
        }
    }

    fn handle_jump(&mut self, target: Option<JumpTarget>, cx: &mut Context<Self>) {
        match target {
            Some(JumpTarget::Source {
                file,
                line,
                character,
            }) => {
                self.pending_source_jump = Some((file, line, character));
            }
            Some(JumpTarget::Position { page, .. }) => {
                if page > 0 {
                    self.preview_scroll.scroll_to_top_of_item(page - 1);
                }
            }
            Some(JumpTarget::Url { url }) => cx.open_url(&url),
            None => self.status = "该位置没有对应的源码".to_owned(),
        }
    }

    fn open_file_with_window(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(content) = self.document.file(path) else {
            return;
        };
        let resource = ResourceKind::from_path(path);
        if resource.is_none() && content.as_text().is_none() {
            self.status = format!("{path} 是不支持预览的二进制文件");
            cx.notify();
            return;
        }
        if !self.open_files.iter().any(|open| open == path) {
            self.open_files.push(path.to_owned());
        }
        self.current_file = path.to_owned();
        self.resource = None;
        if let Some(kind) = resource {
            let bytes = content.bytes().to_vec();
            self.open_resource(kind, bytes, cx);
        } else {
            let text = content.as_text().unwrap().to_owned();
            self.editor.update(cx, |editor, cx| {
                let language = if path.ends_with(".typ") {
                    "typst"
                } else {
                    "text"
                };
                if editor.language_name().as_ref() != language {
                    editor.set_highlighter(language, cx);
                    editor.set_folding(language == "typst", window, cx);
                }
                editor.set_value(text, window, cx);
                editor.focus(window, cx);
            });
        }
        self.tree.update(cx, |tree, cx| {
            tree.set_selected_item(Some(&TreeItem::new(path, path)), cx);
        });
        cx.notify();
    }

    fn new_file(&mut self, directory: &str, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.unique_path(&join_path(directory, "untitled.typ"));
        if let Err(error) = self
            .document
            .insert(&path, FileContent::Text(String::new()))
        {
            self.status = error.to_string();
            return;
        }
        self.send(Request::SetText {
            path: path.clone(),
            text: String::new(),
        })
        .ok();
        self.refresh_tree(cx);
        self.open_file_with_window(&path, window, cx);
        self.schedule_compile(cx);
    }

    fn import_files(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("导入文档资源".into()),
        });
        cx.spawn(async move |this, cx| {
            let paths = receiver.await;
            let _ = this.update(cx, |this, cx| {
                match paths {
                    Ok(Ok(Some(paths))) => {
                        for path in paths {
                            if let Err(error) = this.import_file(&path) {
                                this.status = error;
                                break;
                            }
                        }
                        this.refresh_tree(cx);
                        this.schedule_compile(cx);
                    }
                    Ok(Err(error)) => this.status = error.to_string(),
                    Err(error) => this.status = error.to_string(),
                    Ok(Ok(None)) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn import_file(&mut self, source: &Path) -> Result<(), String> {
        let name = source
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("无效文件名：{}", source.display()))?;
        let data = std::fs::read(source).map_err(|error| error.to_string())?;
        let path = self.unique_path(name);
        match String::from_utf8(data) {
            Ok(text) if !text.contains('\0') => {
                self.document
                    .insert(&path, FileContent::Text(text.clone()))
                    .map_err(|error| error.to_string())?;
                self.send(Request::SetText {
                    path: path.clone(),
                    text,
                })
                .map_err(|error| error.to_string())?;
            }
            Ok(text) => {
                let data = text.into_bytes();
                self.document
                    .insert(&path, FileContent::Binary(data.clone()))
                    .map_err(|error| error.to_string())?;
                self.send(Request::SetBinary {
                    path: path.clone(),
                    data,
                })
                .map_err(|error| error.to_string())?;
            }
            Err(error) => {
                let data = error.into_bytes();
                self.document
                    .insert(&path, FileContent::Binary(data.clone()))
                    .map_err(|error| error.to_string())?;
                self.send(Request::SetBinary {
                    path: path.clone(),
                    data,
                })
                .map_err(|error| error.to_string())?;
            }
        }
        self.status = format!("已导入 {path}");
        Ok(())
    }

    fn unique_path(&self, name: &str) -> String {
        let exists = |path: &str| {
            self.document.file(path).is_some()
                || self
                    .document
                    .files()
                    .keys()
                    .any(|key| key.starts_with(&format!("{path}/")))
        };
        if !exists(name) {
            return name.to_owned();
        }
        let (directory, leaf) = name.rsplit_once('/').unwrap_or(("", name));
        let (stem, extension) = leaf
            .rsplit_once('.')
            .map_or((leaf, String::new()), |(stem, ext)| {
                (stem, format!(".{ext}"))
            });
        for index in 2.. {
            let candidate = join_path(directory, &format!("{stem}-{index}{extension}"));
            if !exists(&candidate) {
                return candidate;
            }
        }
        unreachable!()
    }

    fn file_menu(
        &self,
        path: &str,
        folder: bool,
        menu: PopupMenu,
        cx: &mut Context<Self>,
    ) -> PopupMenu {
        let directory = if folder {
            path
        } else {
            path.rsplit_once('/').map_or("", |(parent, _)| parent)
        };
        let protected = self.document.is_entry(path);
        let mut menu = menu;
        if !folder && !protected && self.document.can_set_main(path) {
            let entry = path.to_owned();
            menu = menu
                .item(
                    PopupMenuItem::new("设为主文件")
                        .icon(IconName::FileCode)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            match this.document.set_main(&entry) {
                                Ok(()) => {
                                    this.saved_output = None;
                                    match this.send(Request::SetMain {
                                        path: entry.clone(),
                                    }) {
                                        Ok(()) => {
                                            this.status = format!("已设为主文件 · {entry}");
                                            this.compile_task = None;
                                            this.request_compile(cx);
                                        }
                                        Err(error) => this.status = error.to_string(),
                                    }
                                }
                                Err(error) => this.status = error.to_string(),
                            }
                            cx.notify();
                        })),
                )
                .separator();
        }
        for (label, icon, cut) in [
            ("剪切", IconName::Scissors, true),
            ("复制", IconName::Copy, false),
        ] {
            let source = path.to_owned();
            menu = menu.item(
                PopupMenuItem::new(label)
                    .icon(icon)
                    .disabled(cut && protected)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.clipboard = Some((source.clone(), cut));
                        this.status = format!("已{label} {source}");
                        cx.notify();
                    })),
            );
        }
        let destination = directory.to_owned();
        let new_directory = directory.to_owned();
        let rename = path.to_owned();
        let delete = path.to_owned();
        menu.item(
            PopupMenuItem::new("粘贴")
                .icon(IconName::ClipboardPaste)
                .disabled(self.clipboard.is_none())
                .on_click(cx.listener(move |this, _, _, cx| this.paste_file(&destination, cx))),
        )
        .separator()
        .item(
            PopupMenuItem::new("新建 Typst 文件")
                .icon(IconName::FilePlus)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.new_file(&new_directory, window, cx)
                })),
        )
        .item(
            PopupMenuItem::new("重命名")
                .icon(IconName::Pencil)
                .disabled(protected)
                .on_click(
                    cx.listener(move |this, _, window, cx| this.start_rename(&rename, window, cx)),
                ),
        )
        .item(
            PopupMenuItem::new("删除")
                .icon(IconName::Trash)
                .danger()
                .disabled(protected)
                .on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.confirm_delete(&delete, window, cx)
                    }),
                ),
        )
    }

    fn paste_file(&mut self, directory: &str, cx: &mut Context<Self>) {
        let Some((source, cut)) = self.clipboard.clone() else {
            return;
        };
        let leaf = source.rsplit('/').next().unwrap_or(&source);
        let target = join_path(directory, leaf);
        if cut && target == source {
            self.clipboard = None;
            self.status = "文件已在目标目录".to_owned();
            cx.notify();
            return;
        }
        let destination = self.unique_path(&target);
        let result = if cut {
            self.move_file(&source, &destination)
        } else {
            self.flush_text().and_then(|_| {
                self.document.copy(&source, &destination)?;
                self.send(Request::Copy {
                    from: source.clone(),
                    to: destination.clone(),
                })
            })
        };
        match result {
            Ok(()) => {
                if cut {
                    self.clipboard = None;
                }
                self.refresh_tree(cx);
                self.schedule_compile(cx);
                self.status = format!("已粘贴到 {destination}");
            }
            Err(error) => self.status = error.to_string(),
        }
        cx.notify();
    }

    fn move_file(&mut self, from: &str, to: &str) -> anyhow::Result<()> {
        self.flush_text()?;
        let moves = self.document.rename(from, to)?;
        self.send(Request::Rename {
            from: from.to_owned(),
            to: to.to_owned(),
        })?;
        for (source, destination) in moves {
            for open in &mut self.open_files {
                if *open == source {
                    *open = destination.clone();
                }
            }
            if self.current_file == source {
                self.current_file = destination;
            }
        }
        if let Some((path, _)) = &mut self.clipboard
            && (*path == from || path.starts_with(&format!("{from}/")))
        {
            *path = format!("{to}{}", &path[from.len()..]);
        }
        Ok(())
    }

    fn start_rename(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.document.is_entry(path) {
            self.status = "不能重命名编译入口".to_owned();
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).default_value(path.to_owned()));
        self.rename_input = Some((path.to_owned(), input.clone()));
        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .title("重命名文件或目录")
                .child(Input::new(&input).w(px(420.)))
                .footer(
                    h_flex().justify_end().child(
                        Button::new("confirm-rename")
                            .primary()
                            .label("重命名")
                            .on_click(move |_, window, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.finish_rename(window, cx);
                                });
                            }),
                    ),
                )
        });
    }

    fn finish_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((from, input)) = self.rename_input.take() else {
            return;
        };
        let to = input.read(cx).value().to_string();
        let to = to.strip_prefix('/').unwrap_or(&to);
        match self.move_file(&from, to) {
            Ok(()) => {
                self.refresh_tree(cx);
                self.schedule_compile(cx);
                self.status = format!("已重命名为 {to}");
                window.close_dialog(cx);
            }
            Err(error) => {
                self.status = error.to_string();
                self.rename_input = Some((from, input));
            }
        }
        cx.notify();
    }

    fn confirm_delete(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.document.is_entry(path) {
            self.status = "不能删除编译入口".to_owned();
            return;
        }
        let path = path.to_owned();
        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let target = path.clone();
            dialog
                .title(format!("删除 {path}？"))
                .child("此操作将移除所选项目及其内容，保存后生效。")
                .footer(
                    Button::new("confirm-delete")
                        .primary()
                        .label("删除")
                        .on_click(move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| {
                                this.delete_file(&target, window, cx);
                            });
                        }),
                )
        });
    }

    fn delete_file(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        match self.document.remove(path) {
            Ok(removed) => {
                self.send(Request::Delete {
                    path: path.to_owned(),
                })
                .ok();
                self.open_files.retain(|open| !removed.contains(open));
                self.pending_text.retain(|file| !removed.contains(file));
                if self.clipboard.as_ref().is_some_and(|(source, _)| {
                    source == path || source.starts_with(&format!("{path}/"))
                }) {
                    self.clipboard = None;
                }
                self.refresh_tree(cx);
                if removed.contains(&self.current_file) {
                    self.open_file_with_window(&self.document.main_file().to_owned(), window, cx);
                }
                self.schedule_compile(cx);
                self.status = format!("已删除 {path}");
                window.close_dialog(cx);
            }
            Err(error) => self.status = error.to_string(),
        }
        cx.notify();
    }

    fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let items = build_tree_items(&self.document);
        self.tree.update(cx, |tree, cx| {
            tree.set_items(items, cx);
            tree.set_selected_item(
                Some(&TreeItem::new(
                    self.current_file.clone(),
                    self.current_file.clone(),
                )),
                cx,
            );
        });
        cx.notify();
    }

    fn open_document_dialog(&mut self, folder: bool, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: Some(
                if folder {
                    "打开工作目录"
                } else {
                    "打开 .typz 或 .typ 文件"
                }
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            let paths = receiver.await;
            let _ = this.update(cx, |this, cx| {
                match paths {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            this.open_document(path.clone(), cx);
                        }
                    }
                    Ok(Err(error)) => this.status = error.to_string(),
                    Err(error) => this.status = error.to_string(),
                    Ok(Ok(None)) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_document(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.open_progress = Some(0);
        let revision = self.document.revision();
        let (sender, progress) = async_channel::bounded(1);
        let task = cx.background_executor().spawn(async move {
            let document = Document::open_with_progress(path, |value| {
                let _ = sender.force_send(value);
            })?;
            let engine = EngineClient::spawn(document.clone());
            Ok::<_, typzed_document::DocumentError>((document, engine))
        });
        self.open_task = Some(cx.spawn(async move |this, cx| {
            while let Ok(value) = progress.recv().await {
                if this
                    .update(cx, |this, cx| {
                        this.open_progress = Some(value);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.open_progress = None;
                if this.document.revision() != revision {
                    this.status = "打开期间当前文档已修改，已取消切换".to_owned();
                } else {
                    match result {
                        Ok((document, engine)) => {
                            this.install_document(document, cx);
                            this.start_engine(engine, cx);
                        }
                        Err(error) => this.status = error.to_string(),
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn install_document(&mut self, document: Document, cx: &mut Context<Self>) {
        self.document = document;
        self.current_file = self.document.main_file().to_owned();
        self.open_files = vec![self.current_file.clone()];
        self.resource = None;
        self.generated_pdf = None;
        self.saved_output = self
            .document
            .output_path()
            .filter(|path| !self.document.is_dirty() && !path.exists())
            .map(|_| self.document.revision());
        self.pending_text.clear();
        self.clipboard = None;
        self.rename_input = None;
        self.compile_task = None;
        self.preview_revision = None;
        self.export_path = None;
        self.render_generation = self.render_generation.wrapping_add(1);
        self.pages.clear();
        self.preview_scroll = ScrollHandle::new();
        self.zoom_anchor = None;
        self.diagnostics.clear();
        self.show_problems = false;
        self.pending_source_jump = None;
        self.pending_editor_reset = true;
        self.refresh_tree(cx);
        self.status = "正在启动 Typst 引擎…".to_owned();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.document.path().is_none() {
            self.save_as(cx);
            return;
        }
        match self.document.save(None) {
            Ok(revision) => {
                self.status = if self.document.is_dirty() {
                    "已保存快照，后续修改尚未保存".to_owned()
                } else {
                    format!("已保存 · 版本 {revision}")
                };
                if self.document.output_path().is_some() {
                    self.saved_output = Some(revision);
                    if self.preview_revision == Some(revision) {
                        self.export_saved_output();
                    } else if !self.compiling {
                        self.request_compile(cx);
                    }
                }
            }
            Err(error) => self.status = error.to_string(),
        }
        cx.notify();
    }

    fn save_as(&mut self, cx: &mut Context<Self>) {
        let directory = self
            .document
            .path()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("."));
        let directory = self.document.root().unwrap_or(directory);
        let extension = if self.document.dependency_root().is_some() {
            "typ"
        } else {
            "typz"
        };
        let suggested = if extension == "typ" {
            "document.typ"
        } else {
            "document.typz"
        };
        let receiver = cx.prompt_for_new_path(directory, Some(suggested));
        cx.spawn(async move |this, cx| {
            let result = receiver.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(Some(path))) => {
                        let path = ensure_extension(path, extension);
                        match this.document.save(Some(&path)) {
                            Ok(_) => this.status = format!("已保存到 {}", path.display()),
                            Err(error) => this.status = error.to_string(),
                        }
                    }
                    Ok(Err(error)) => this.status = error.to_string(),
                    Err(error) => this.status = error.to_string(),
                    Ok(Ok(None)) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn export_saved_output(&mut self) {
        if self.saved_output.is_none()
            || self.saved_output != self.preview_revision
            || self.export_path.is_some()
        {
            return;
        }
        let Some(path) = self.document.output_path() else {
            return;
        };
        let revision = self.saved_output.take().unwrap();
        if path.exists() && self.generated_pdf.as_ref() != Some(&path) {
            self.status = format!("已保存源码，已有 {}，请手动导出 PDF", path.display());
            return;
        }
        match self.send(Request::ExportPdf { revision }) {
            Ok(()) => self.export_path = Some((path, true)),
            Err(error) => self.status = error.to_string(),
        }
    }

    fn export_pdf(&mut self, cx: &mut Context<Self>) {
        let Some(revision) = self.preview_revision else {
            self.status = "当前没有可导出的成功预览".to_owned();
            cx.notify();
            return;
        };
        let directory = self
            .document
            .path()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("."));
        let directory = self.document.root().unwrap_or(directory);
        let output = self.document.output_path();
        let directory = output
            .as_deref()
            .and_then(Path::parent)
            .unwrap_or(directory);
        let name = output
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or("document.pdf");
        let receiver = cx.prompt_for_new_path(directory, Some(name));
        cx.spawn(async move |this, cx| {
            let result = receiver.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(Some(path))) => {
                        let path = ensure_extension(path, "pdf");
                        match this.send(Request::ExportPdf { revision }) {
                            Ok(()) => {
                                this.export_path = Some((path, false));
                                this.status = "正在导出 PDF…".to_owned();
                            }
                            Err(error) => this.status = error.to_string(),
                        }
                    }
                    Ok(Err(error)) => this.status = error.to_string(),
                    Err(error) => this.status = error.to_string(),
                    Ok(Ok(None)) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close_tab(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.open_files.iter().position(|file| file == path) else {
            return;
        };
        self.open_files.remove(index);
        if path == self.current_file {
            let next = self
                .open_files
                .get(index)
                .or_else(|| self.open_files.last())
                .cloned();
            if let Some(next) = next {
                self.open_file_with_window(&next, window, cx);
            } else {
                self.current_file.clear();
                self.resource = None;
                self.tree
                    .update(cx, |tree, cx| tree.set_selected_item(None, cx));
            }
        }
        cx.notify();
    }

    fn render_toolbar(&self, title: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let dirty = self.document.is_dirty() || self.document.path().is_none();
        TitleBar::new().h(px(42.)).child(
            h_flex()
                .h_full()
                .flex_1()
                .min_w_0()
                .items_center()
                .pr_2()
                .gap_1()
                .child(
                    h_flex()
                        .w(px(34.))
                        .justify_center()
                        .child(img(self.app_icon.clone()).size(px(26.))),
                )
                .child(
                    tool("open", IconName::FileInput, "打开 .typz 或 .typ  Ctrl+O").on_click(
                        cx.listener(|this, _, _, cx| this.open_document_dialog(false, cx)),
                    ),
                )
                .child(
                    tool(
                        "open-folder",
                        IconName::FolderOpen,
                        "打开工作目录  Ctrl+K Ctrl+O",
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.open_document_dialog(true, cx))),
                )
                .child(
                    tool("save", IconName::Save, "保存  Ctrl+S")
                        .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                )
                .child(
                    tool("save-as", IconName::SavePen, "另存为")
                        .on_click(cx.listener(|this, _, _, cx| this.save_as(cx))),
                )
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .justify_center()
                        .items_center()
                        .gap_2()
                        .child(IconName::FileArchive)
                        .child(div().truncate().child(title.to_owned()))
                        .when(dirty, |row| {
                            row.child(div().size(px(7.)).rounded_full().bg(theme.primary))
                        }),
                )
                .child(
                    tool("refresh", IconName::RefreshCw, "重新编译  Ctrl+Shift+R")
                        .on_click(cx.listener(|this, _, _, cx| this.request_compile(cx))),
                )
                .child(
                    tool(
                        "toggle-preview",
                        IconName::PanelRight,
                        "切换预览  Ctrl+Shift+P",
                    )
                    .selected(self.show_preview)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_preview = !this.show_preview;
                        cx.notify();
                    })),
                )
                .child(
                    Button::new("export")
                        .small()
                        .primary()
                        .icon(IconName::Download)
                        .label("导出 PDF")
                        .disabled(self.export_path.is_some())
                        .on_click(cx.listener(|this, _, _, cx| this.export_pdf(cx))),
                ),
        )
    }

    fn render_activity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .w(px(46.))
            .flex_shrink_0()
            .h_full()
            .items_center()
            .gap_1()
            .py_2()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(
                tool("files", IconName::Files, "资源管理器  Ctrl+B")
                    .selected(self.show_files)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_files = !this.show_files;
                        cx.notify();
                    })),
            )
            .child(
                tool("problems", IconName::TriangleAlert, "问题  Ctrl+Shift+M")
                    .selected(self.show_problems)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_problems = !this.show_problems;
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                tool(
                    "theme",
                    if theme.is_dark() {
                        IconName::Sun
                    } else {
                        IconName::Moon
                    },
                    "切换明暗主题",
                )
                .on_click(|_, window, cx| {
                    let mode = if cx.theme().is_dark() {
                        ThemeMode::Light
                    } else {
                        ThemeMode::Dark
                    };
                    Theme::change(mode, Some(window), cx);
                    cx.refresh_windows();
                }),
            )
    }

    fn render_file_panel(&self, title: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let menu_view = view.clone();
        let theme = cx.theme();
        v_flex()
            .size_full()
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .h(px(38.))
                    .px_3()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(theme.muted_foreground)
                            .child("资源管理器"),
                    )
                    .child(
                        tool("new-file", IconName::FilePlus, "新建 Typst 文件").on_click(
                            cx.listener(|this, _, window, cx| this.new_file("", window, cx)),
                        ),
                    )
                    .child(
                        tool("import", IconName::FileInput, "导入文件")
                            .on_click(cx.listener(|this, _, _, cx| this.import_files(cx))),
                    ),
            )
            .child(
                h_flex()
                    .h(px(32.))
                    .px_2()
                    .items_center()
                    .gap_1()
                    .bg(theme.sidebar)
                    .child(IconName::FolderOpen)
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .font_bold()
                            .child(title.to_owned()),
                    )
                    .child(
                        tool("rename", IconName::Pencil, "重命名当前文件")
                            .disabled(self.current_file.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_rename(&this.current_file.clone(), window, cx)
                            })),
                    )
                    .child(
                        tool("delete", IconName::Trash, "删除当前文件")
                            .disabled(self.current_file.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_delete(&this.current_file.clone(), window, cx)
                            })),
                    ),
            )
            .child(
                div().flex_1().min_h_0().pt_1().child(
                    tree(&self.tree, move |ix, entry, _, _, cx| {
                        let path = entry.item().id.to_string();
                        let folder = entry.is_folder();
                        let label = entry.item().label.clone();
                        view.update(cx, |this, cx| {
                            let main = path == this.document.main_file();
                            ListItem::new(ix)
                                .pl(px(10. + entry.depth() as f32 * 15.))
                                .text_size(px(13.))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(if folder {
                                            if entry.is_expanded() {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            }
                                        } else {
                                            file_icon(&path)
                                        })
                                        .child(div().truncate().child(label))
                                        .when(main, |row| {
                                            row.child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(cx.theme().primary)
                                                    .child("主文件"),
                                            )
                                        }),
                                )
                                .when(!folder, |item| {
                                    item.on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_file_with_window(&path, window, cx);
                                    }))
                                })
                        })
                    })
                    .context_menu(move |_, entry, menu, _, cx| {
                        menu_view.update(cx, |this, cx| {
                            this.file_menu(&entry.item().id, entry.is_folder(), menu, cx)
                        })
                    }),
                ),
            )
    }

    fn render_editor_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let mut tabs = h_flex()
            .id("tabs")
            .h(px(38.))
            .flex_shrink_0()
            .overflow_x_scroll()
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(theme.border);
        for path in &self.open_files {
            let active = path == &self.current_file;
            let file = path.clone();
            let close = path.clone();
            let middle = path.clone();
            let name = path.rsplit('/').next().unwrap_or(path).to_owned();
            tabs = tabs.child(
                h_flex()
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_tab(&middle, window, cx);
                        }),
                    )
                    .flex_shrink_0()
                    .h_full()
                    .items_center()
                    .gap_2()
                    .pl_3()
                    .pr_1()
                    .border_r_1()
                    .border_color(theme.border)
                    .when(active, |tab| {
                        tab.bg(theme.background)
                            .border_t_2()
                            .border_color(theme.primary)
                    })
                    .when(!active, |tab| tab.text_color(theme.muted_foreground))
                    .child(
                        h_flex()
                            .id(format!("tab-{path}"))
                            .cursor_pointer()
                            .items_center()
                            .gap_2()
                            .h_full()
                            .child(div().text_color(theme.primary).child(file_icon(path)))
                            .child(div().max_w(px(180.)).truncate().child(name))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_file_with_window(&file, window, cx)
                            })),
                    )
                    .child(
                        tool(format!("close-{path}"), IconName::X, "关闭标签").on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.close_tab(&close, window, cx)
                            }),
                        ),
                    ),
            );
        }
        let mut breadcrumbs = h_flex()
            .h(px(30.))
            .flex_shrink_0()
            .items_center()
            .px_3()
            .gap_1()
            .text_size(px(12.))
            .text_color(theme.muted_foreground);
        for (index, part) in self.current_file.split('/').enumerate() {
            breadcrumbs = breadcrumbs
                .when(index > 0, |row| row.child(IconName::ChevronRight))
                .child(part.to_owned());
        }
        let background = theme.background;
        let body = if let Some(tab) = &self.resource {
            self.render_resource(tab, cx).into_any_element()
        } else if self.current_file.is_empty() {
            div().into_any_element()
        } else {
            Editor::new(&self.editor)
                .size_full()
                .text_size(px(15.))
                .bordered(false)
                .appearance(false)
                .aria_label("Typst 源码编辑器")
                .into_any_element()
        };
        v_flex()
            .size_full()
            .bg(background)
            .child(tabs)
            .child(breadcrumbs)
            .child(div().flex_1().min_h_0().child(body))
            .when(self.show_problems, |panel| {
                panel.child(self.render_problems(cx))
            })
    }

    fn render_problems(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .h(px(150.))
            .flex_shrink_0()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .h(px(34.))
                    .px_3()
                    .items_center()
                    .justify_between()
                    .bg(theme.sidebar)
                    .child(format!("问题  {}", self.diagnostics.len()))
                    .child(
                        tool("close-problems", IconName::X, "关闭问题面板").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.show_problems = false;
                                cx.notify();
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .id("diagnostics")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_3()
                    .py_1()
                    .when(self.diagnostics.is_empty(), |list| list.child("没有问题"))
                    .children(
                        self.diagnostics
                            .iter()
                            .enumerate()
                            .map(|(index, diagnostic)| {
                                let error = diagnostic.severity == Severity::Error;
                                let file = diagnostic.file.clone().unwrap_or_default();
                                let line = diagnostic.line.unwrap_or(1);
                                let column = diagnostic.column.unwrap_or(1);
                                let can_jump = self.document.text(&file).is_ok();
                                h_flex()
                                    .id(("problem", index))
                                    .gap_2()
                                    .py_1()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_color(if error {
                                                theme.danger
                                            } else {
                                                theme.warning
                                            })
                                            .child(if error {
                                                IconName::CircleX
                                            } else {
                                                IconName::TriangleAlert
                                            }),
                                    )
                                    .child(div().flex_1().child(diagnostic.message.clone()))
                                    .when(!file.is_empty(), |row| {
                                        row.child(
                                            div()
                                                .text_color(theme.muted_foreground)
                                                .child(format!("{file}:{line}:{column}")),
                                        )
                                    })
                                    .when(can_jump, |row| {
                                        row.cursor_pointer()
                                            .hover(|row| row.bg(theme.accent))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if this.current_file != file {
                                                    this.open_file_with_window(&file, window, cx);
                                                }
                                                this.editor.update(cx, |editor, cx| {
                                                    editor.focus(window, cx);
                                                    editor.set_cursor_position(
                                                        gpui_kit::component::input::Position {
                                                            line: line.saturating_sub(1) as u32,
                                                            character: column.saturating_sub(1)
                                                                as u32,
                                                        },
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }))
                                    })
                            }),
                    ),
            )
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let errors = self
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count();
        h_flex()
            .h(px(26.))
            .flex_shrink_0()
            .px_3()
            .gap_3()
            .items_center()
            .text_size(px(12.))
            .bg(theme.sidebar)
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .id("problem-count")
                    .gap_1()
                    .cursor_pointer()
                    .items_center()
                    .child(IconName::CircleX)
                    .child(errors.to_string())
                    .child(IconName::TriangleAlert)
                    .child((self.diagnostics.len() - errors).to_string())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_problems = !this.show_problems;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(if self.open_progress.is_some() {
                        "正在打开文档…".to_owned()
                    } else if self.export_path.is_some() {
                        "正在导出 PDF…".to_owned()
                    } else if self.resource_loading() {
                        "正在加载资源…".to_owned()
                    } else if self.show_preview
                        && self.pages.iter().any(|page| page.loading)
                        && !self.compiling
                    {
                        "正在渲染预览…".to_owned()
                    } else {
                        self.status.clone()
                    }),
            )
            .when_some(self.open_progress, |row, percent| {
                row.child(
                    Progress::new("open-progress")
                        .value(f32::from(percent))
                        .w(px(150.))
                        .accessibility_label("文档解压进度"),
                )
                .child(format!("{percent}%"))
            })
            .when(
                !self.current_file.is_empty() && self.resource.is_none(),
                |row| {
                    row.child(self.cursor.clone()).child("UTF-8").child(
                        if self.current_file.ends_with(".typ") {
                            "Typst"
                        } else {
                            "文本"
                        },
                    )
                },
            )
            .when(self.resource.is_some(), |row| row.child("只读预览"))
    }

    fn current_page(&self) -> usize {
        let scroll = &self.preview_scroll;
        let viewport = scroll.bounds();
        let offset = scroll.offset().y;
        let last = self.pages.len().saturating_sub(1);
        let first = scroll.top_item().min(last);
        let mut current = first;
        let mut largest = px(0.);
        for index in first..=scroll.bottom_item().min(last) {
            let Some(bounds) = scroll.bounds_for_item(index) else {
                break;
            };
            let visible = (bounds.bottom() + offset).min(viewport.bottom())
                - (bounds.top() + offset).max(viewport.top());
            if visible > largest {
                largest = visible;
                current = index;
            }
        }
        current
    }

    fn change_page(&mut self, step: isize, cx: &mut Context<Self>) {
        if self.show_preview && !self.pages.is_empty() {
            let index = self.current_page().saturating_add_signed(step);
            self.preview_scroll
                .scroll_to_top_of_item(index.min(self.pages.len() - 1));
            cx.notify();
        }
    }

    fn change_zoom(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.zoom = (self.effective_zoom() + delta).clamp(0.2, 4.0);
        self.fit_width = false;
        cx.notify();
    }

    fn zoom_at_cursor(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        if self.pages.is_empty() || event.delta.pixel_delta(px(1.)).y == px(0.) {
            return;
        }
        let delta = match event.delta {
            ScrollDelta::Lines(lines) => lines.y.signum() * 0.1,
            ScrollDelta::Pixels(pixels) => (f32::from(pixels.y) / 400.).clamp(-0.1, 0.1),
        };
        let scroll = &self.preview_scroll;
        let position = event.position - scroll.offset();
        for index in scroll.top_item()..=scroll.bottom_item() {
            let Some(bounds) = scroll.bounds_for_item(index) else {
                continue;
            };
            if !bounds.contains(&position) {
                continue;
            }
            let local = position - bounds.origin;
            self.zoom_anchor = Some((
                index,
                event.position,
                gpui_kit::point(local.x / bounds.size.width, local.y / bounds.size.height),
            ));
            break;
        }
        self.change_zoom(delta, cx);
    }

    fn restore_zoom_anchor(&mut self, cx: &mut Context<Self>) {
        if let Some((index, cursor, fraction)) = self.zoom_anchor.take()
            && let Some(bounds) = self.preview_scroll.bounds_for_item(index)
        {
            let point = bounds.origin
                + gpui_kit::point(
                    bounds.size.width * fraction.x,
                    bounds.size.height * fraction.y,
                );
            self.preview_scroll.set_offset(cursor - point);
            cx.notify();
        }
    }

    fn preview_wheel_handler(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let scroll = self.preview_scroll.clone();
        let zoom = cx.listener(|this, event: &ScrollEvent, _, cx| {
            this.zoom_at_cursor(event, cx);
        });
        // GPUI's scroll container updates its offset before bubble-phase on_scroll callbacks.
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                    if phase.capture()
                        && event.modifiers.control
                        && scroll.bounds().contains(&event.position)
                    {
                        cx.stop_propagation();
                        zoom(event, window, cx);
                    }
                });
            },
        )
        .absolute()
        .size_full()
    }

    fn render_preview_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let zoom = self.effective_zoom();
        let mut rendered_pages = Vec::with_capacity(self.pages.len());
        for (index, page) in self.pages.iter().enumerate() {
            rendered_pages.push(self.render_preview_page(index, page, zoom, cx));
        }
        let page_indicator = if self.pages.is_empty() {
            "– / –".to_owned()
        } else {
            format!("{} / {}", self.current_page() + 1, self.pages.len())
        };
        v_flex()
            .relative()
            .w_full()
            .h_full()
            .child(
                h_flex()
                    .h(px(38.))
                    .flex_shrink_0()
                    .bg(cx.theme().sidebar)
                    .px_3()
                    .gap_1()
                    .items_center()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(IconName::Eye)
                    .child("预览")
                    .child(div().flex_1())
                    .child(
                        tool("previous-page", IconName::ChevronUp, "上一页  Alt+PageUp")
                            .on_click(cx.listener(|this, _, _, cx| this.change_page(-1, cx))),
                    )
                    .child(page_indicator)
                    .child(
                        tool("next-page", IconName::ChevronDown, "下一页  Alt+PageDown")
                            .on_click(cx.listener(|this, _, _, cx| this.change_page(1, cx))),
                    )
                    .child(
                        tool("fit-width", IconName::MoveHorizontal, "适应宽度")
                            .selected(self.fit_width)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fit_width = true;
                                cx.notify();
                            })),
                    )
                    .child(
                        tool("zoom-out", IconName::Minus, "缩小  Ctrl+滚轮向下").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.change_zoom(-0.2, cx);
                            }),
                        ),
                    )
                    .child(format!("{:.0}%", zoom * 100.0))
                    .child(
                        tool("zoom-in", IconName::Plus, "放大  Ctrl+滚轮向上").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.change_zoom(0.2, cx);
                            }),
                        ),
                    ),
            )
            .child(
                div()
                    .id("preview-scroll")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .p_4()
                    .bg(if cx.theme().is_dark() {
                        gpui_kit::rgb(0x282828)
                    } else {
                        gpui_kit::rgb(0xededed)
                    })
                    .overflow_scroll()
                    .track_scroll(&self.preview_scroll)
                    .on_scroll(cx.listener(|_, _, _, cx| {
                        cx.notify();
                    }))
                    .children(rendered_pages),
            )
            .child(self.preview_wheel_handler(cx))
    }

    fn render_preview_page(
        &self,
        index: usize,
        page: &PreviewPage,
        zoom: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let width = page.width * 96.0 / 72.0 * zoom;
        let height = page.height * 96.0 / 72.0 * zoom;
        let scroll = self.preview_scroll.clone();
        let page_width = page.width;
        let page_height = page.height;
        div()
            .flex_shrink_0()
            .mx_auto()
            .w(px(width))
            .h(px(height))
            .when(page.image.is_some(), |page| {
                page.bg(gpui_kit::white()).shadow_sm()
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    if this.pages.get(index).is_none_or(|page| page.needs_render) {
                        return;
                    }
                    let Some(bounds) = scroll.bounds_for_item(index) else {
                        return;
                    };
                    let origin = bounds.origin + scroll.offset();
                    let x = f32::from(event.position.x - origin.x) / width * page_width;
                    let y = f32::from(event.position.y - origin.y) / height * page_height;
                    let Some(revision) = this.preview_revision else {
                        return;
                    };
                    this.send(Request::Jump {
                        revision,
                        page: index + 1,
                        x: x as f64,
                        y: y as f64,
                    })
                    .ok();
                    cx.notify();
                }),
            )
            .children(
                page.image
                    .as_ref()
                    .map(|image| img(image.clone()).size_full()),
            )
    }
}

impl Render for TypzedView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.show_preview && !self.pages.is_empty() {
            let width = self.preview_scroll.bounds().size.width;
            let current = self.current_page();
            cx.on_next_frame(window, move |this, _, cx| {
                this.restore_zoom_anchor(cx);
                this.request_visible_pages(cx);
                if this.preview_scroll.bounds().size.width != width
                    || this.current_page() != current
                {
                    cx.notify();
                }
            });
        }
        if self.pending_editor_reset {
            self.pending_editor_reset = false;
            self.open_file_with_window(&self.document.main_file().to_owned(), window, cx);
        }
        if let Some((file, line, character)) = self.pending_source_jump.take()
            && self.document.text(&file).is_ok()
            && ResourceKind::from_path(&file).is_none()
        {
            if file != self.current_file {
                self.open_file_with_window(&file, window, cx);
            }
            let text = self.editor.read(cx).value().to_string();
            if let Some(offset) = utf16_position_to_offset(&text, line, character) {
                self.editor.update(cx, |editor, cx| {
                    editor.set_selected_range(offset..offset, cx);
                });
            }
        }
        let title = self
            .document
            .path()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or("未命名.typz")
            .to_owned();
        let window_title = format!(
            "{title}{} - Typzed",
            if self.document.is_dirty() || self.document.path().is_none() {
                " *"
            } else {
                ""
            }
        );
        if self.window_title != window_title {
            window.set_window_title(&window_title);
            self.window_title = window_title;
        }
        let split = h_resizable("workspace")
            .child(
                resizable_panel()
                    .visible(self.show_files)
                    .size(px(232.))
                    .fixed()
                    .size_range(px(180.)..px(420.))
                    .child(self.render_file_panel(&title, cx)),
            )
            .child(
                resizable_panel()
                    .size_range(px(250.)..px(5000.))
                    .child(self.render_editor_panel(cx)),
            )
            .child(
                resizable_panel()
                    .visible(self.show_preview)
                    .size(window.viewport_size().width * 0.4)
                    .size_range(px(280.)..px(5000.))
                    .child(self.render_preview_panel(cx)),
            );
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .text_size(px(13.))
            .child(self.render_toolbar(&title, cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_activity(cx))
                    .child(div().flex_1().min_w_0().h_full().child(split)),
            )
            .child(self.render_status(cx))
            .on_action(cx.listener(|this, command: &EditorCommand, window, cx| {
                this.editor
                    .update(cx, |editor, cx| command.apply(editor, window, cx));
            }))
            .on_action(cx.listener(|this, _: &PreviousPage, _, cx| this.change_page(-1, cx)))
            .on_action(cx.listener(|this, _: &NextPage, _, cx| this.change_page(1, cx)))
            .on_action(cx.listener(|this, _: &ToggleFiles, _, cx| {
                this.show_files = !this.show_files;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleProblems, _, cx| {
                this.show_problems = !this.show_problems;
                cx.notify();
            }))
            .on_action(
                cx.listener(|this, _: &OpenFolder, _, cx| this.open_document_dialog(true, cx)),
            )
            .on_action(
                cx.listener(|this, _: &OpenDocument, _, cx| this.open_document_dialog(false, cx)),
            )
            .on_action(cx.listener(|this, _: &SaveDocument, _, cx| this.save(cx)))
            .on_action(cx.listener(|this, _: &RefreshPreview, _, cx| this.request_compile(cx)))
            .on_action(cx.listener(|this, _: &TogglePreview, _, cx| {
                this.show_preview = !this.show_preview;
                cx.notify();
            }))
    }
}

fn write_pdf(path: &Path, pdf: &[u8], replace: bool) -> std::io::Result<()> {
    use std::io::Write;
    let mut temporary =
        tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| Path::new(".")))?;
    temporary.write_all(pdf)?;
    if replace {
        temporary.persist(path).map_err(|error| error.error)?;
    } else {
        temporary
            .persist_noclobber(path)
            .map_err(|error| error.error)?;
    }
    Ok(())
}

fn render_image(svg: &[u8], dpi: u16) -> Result<Arc<RenderImage>, typzed_preview::PreviewError> {
    let pixmap = typzed_preview::render_page(svg, dpi)?;
    let (width, height) = (pixmap.width(), pixmap.height());
    let buffer = image::RgbaImage::from_raw(width, height, pixmap.take_demultiplied())
        .ok_or(typzed_preview::PreviewError::Allocation)?;
    Ok(render_frame(buffer))
}

fn render_frame(mut buffer: image::RgbaImage) -> Arc<RenderImage> {
    // GPUI takes straight-alpha BGRA frames.
    for pixel in buffer.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]))
}

fn tool(id: impl Into<gpui_kit::ElementId>, icon: IconName, tooltip: &'static str) -> Button {
    Button::new(id)
        .ghost()
        .small()
        .compact()
        .icon(icon)
        .tooltip(tooltip)
}

fn file_icon(path: &str) -> IconName {
    if let Some(kind) = ResourceKind::from_path(path) {
        return if kind == ResourceKind::Pdf {
            IconName::FileText
        } else {
            IconName::FileImage
        };
    }
    match Path::new(path).extension().and_then(|ext| ext.to_str()) {
        Some("typ") => IconName::FileCode,
        Some("bib") => IconName::BookOpen,
        _ => IconName::FileText,
    }
}

#[derive(Default)]
struct TreeNode {
    directories: BTreeMap<String, TreeNode>,
    files: BTreeSet<String>,
}

impl TreeNode {
    fn insert(&mut self, path: &str) {
        let mut parts = path.split('/').peekable();
        let mut node = self;
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                node.files.insert(part.to_owned());
            } else {
                node = node.directories.entry(part.to_owned()).or_default();
            }
        }
    }

    fn items(&self, parent: &str) -> Vec<TreeItem> {
        let mut items = Vec::new();
        for (name, node) in &self.directories {
            let path = join_path(parent, name);
            items.push(
                TreeItem::new(path.clone(), name)
                    .expanded(true)
                    .children(node.items(&path)),
            );
        }
        for name in &self.files {
            items.push(TreeItem::new(join_path(parent, name), name));
        }
        items
    }
}

fn build_tree_items(document: &Document) -> Vec<TreeItem> {
    let mut root = TreeNode::default();
    for path in document.files().keys() {
        root.insert(path);
    }
    root.items("")
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

fn ensure_extension(path: PathBuf, extension: &str) -> PathBuf {
    if path.extension().is_none() {
        path.with_extension(extension)
    } else {
        path
    }
}

fn utf16_position_to_offset(text: &str, line: usize, character: usize) -> Option<usize> {
    let start = text
        .split_inclusive('\n')
        .take(line)
        .map(str::len)
        .sum::<usize>();
    let line_text = text.get(start..)?.split('\n').next()?;
    let mut units = 0;
    for (offset, ch) in line_text.char_indices() {
        if units == character {
            return Some(start + offset);
        }
        units += ch.len_utf16();
        if units > character {
            return None;
        }
    }
    (units == character).then_some(start + line_text.len())
}
