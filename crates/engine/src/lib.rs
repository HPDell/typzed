use std::{
    borrow::Cow,
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    num::NonZeroUsize,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

use typst::{
    World,
    diag::{FileError, FileResult, Severity as TypstSeverity, SourceDiagnostic},
    ecow::{EcoVec, eco_format},
    foundations::Bytes,
    introspection::PagedPosition,
    layout::{Abs, Point},
    syntax::{FileId, Source, VirtualRoot},
};
use typst_as_lib::{
    TypstEngine, TypstTemplateCollection, TypstWorld,
    cached_file_resolver::IntoCachedFileResolver,
    conversions::IntoFileId,
    diagnostic::SourceDiagnostics,
    file_resolver::{FileResolver, FileSystemResolver},
};
use typst_ide::{IdeWorld, Jump, jump_from_click};
use typst_layout::PagedDocument;
use typzed_document::{MAIN_FILE, normalize_path};
use typzed_protocol::{Diagnostic, InitialFile, JumpTarget, PageSize, Request, Response, Severity};

#[derive(Clone)]
enum ArchiveEntry {
    Source(Source),
    Binary(Bytes),
}

#[derive(Clone, Default)]
struct ArchiveFiles {
    entries: Arc<Mutex<HashMap<FileId, ArchiveEntry>>>,
    root: Option<PathBuf>,
}

impl ArchiveFiles {
    fn read_dependency(&self, id: FileId) -> FileResult<Vec<u8>> {
        let root = self.root.as_ref().ok_or_else(|| not_found(id))?;
        let path = typzed_document::checked_path(root, &project_path(&id))
            .map_err(|_| FileError::AccessDenied)?;
        std::fs::read(&path).map_err(|error| FileError::from_io(error, &path))
    }

    fn insert_text(&self, path: &str, text: String) -> Result<(), String> {
        let id = file_id(path)?;
        let mut entries = self.lock()?;
        if let Some(ArchiveEntry::Source(source)) = entries.get_mut(&id) {
            source.replace(&text);
        } else {
            entries.insert(id, ArchiveEntry::Source(Source::new(id, text)));
        }
        Ok(())
    }

    fn insert_binary(&self, path: &str, data: Vec<u8>) -> Result<(), String> {
        let id = file_id(path)?;
        self.lock()?
            .insert(id, ArchiveEntry::Binary(Bytes::new(data)));
        Ok(())
    }

    fn delete(&self, path: &str) -> Result<(), String> {
        let path = normalize_path(path).map_err(|error| error.to_string())?;
        let prefix = format!("{path}/");
        self.lock()?.retain(|id, _| {
            let candidate = project_path(id);
            candidate != path && !candidate.starts_with(&prefix)
        });
        Ok(())
    }

    fn transfer(&self, from: &str, to: &str, copy: bool) -> Result<(), String> {
        let from = normalize_path(from).map_err(|error| error.to_string())?;
        let to = normalize_path(to).map_err(|error| error.to_string())?;
        let prefix = format!("{from}/");
        let mut entries = self.lock()?;
        let sources: Vec<_> = entries
            .keys()
            .filter(|id| {
                let path = project_path(id);
                path == from || path.starts_with(&prefix)
            })
            .copied()
            .collect();
        let mut moves = Vec::new();
        for source in sources {
            let path = project_path(&source);
            let suffix = path.strip_prefix(&from).unwrap_or_default();
            let destination = file_id(&format!("{to}{suffix}"))?;
            moves.push((source, destination));
        }
        for (source, destination) in moves {
            let entry = if copy {
                entries.get(&source).cloned()
            } else {
                entries.remove(&source)
            };
            if let Some(entry) = entry {
                let entry = match entry {
                    ArchiveEntry::Source(source) => {
                        ArchiveEntry::Source(Source::new(destination, source.text().to_owned()))
                    }
                    ArchiveEntry::Binary(bytes) => ArchiveEntry::Binary(bytes),
                };
                entries.insert(destination, entry);
            }
        }
        Ok(())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, HashMap<FileId, ArchiveEntry>>, String> {
        self.entries
            .lock()
            .map_err(|_| "文档文件锁已失效".to_owned())
    }
}

impl FileResolver for ArchiveFiles {
    fn resolve_binary(&self, id: FileId) -> FileResult<Cow<'_, Bytes>> {
        if id.root() != &VirtualRoot::Project {
            return Err(not_found(id));
        }
        let entries = self
            .entries
            .lock()
            .map_err(|_| FileError::Other(Some(eco_format!("文档文件锁已失效"))))?;
        match entries.get(&id) {
            Some(ArchiveEntry::Binary(bytes)) => Ok(Cow::Owned(bytes.clone())),
            Some(ArchiveEntry::Source(source)) => {
                Ok(Cow::Owned(Bytes::new(source.text().as_bytes().to_vec())))
            }
            None => self
                .read_dependency(id)
                .map(|data| Cow::Owned(Bytes::new(data))),
        }
    }

    fn resolve_source(&self, id: FileId) -> FileResult<Cow<'_, Source>> {
        if id.root() != &VirtualRoot::Project {
            return Err(not_found(id));
        }
        let entries = self
            .entries
            .lock()
            .map_err(|_| FileError::Other(Some(eco_format!("文档文件锁已失效"))))?;
        match entries.get(&id) {
            Some(ArchiveEntry::Source(source)) => Ok(Cow::Owned(source.clone())),
            Some(_) => Err(not_found(id)),
            None => {
                let text = String::from_utf8(self.read_dependency(id)?)
                    .map_err(|_| FileError::InvalidUtf8)?;
                Ok(Cow::Owned(Source::new(id, text)))
            }
        }
    }
}

struct Session {
    engine: TypstEngine<TypstTemplateCollection>,
    files: ArchiveFiles,
    main: FileId,
    document: Option<PagedDocument>,
    revision: u64,
}

impl Session {
    fn new(
        initial_files: Vec<InitialFile>,
        main: &str,
        root: Option<PathBuf>,
    ) -> Result<Self, String> {
        let files = ArchiveFiles {
            root,
            ..Default::default()
        };
        for file in initial_files {
            if file.text {
                let text = String::from_utf8(file.data)
                    .map_err(|_| format!("{} 不是有效 UTF-8 文本", file.path))?;
                files.insert_text(&file.path, text)?;
            } else {
                files.insert_binary(&file.path, file.data)?;
            }
        }
        let main = file_id(main)?;
        if !files.lock()?.contains_key(&main) {
            return Err("文档缺少编译入口".to_owned());
        }
        let mut builder = TypstEngine::builder()
            .add_file_resolver(files.clone())
            .comemo_evict_max_age(Some(10))
            .search_fonts_with(typst_as_lib::typst_kit_options::TypstKitFontOptions::default());
        for root in package_roots() {
            builder = builder.add_file_resolver(
                FileSystemResolver::new(PathBuf::from("/__typzed_packages_only__"))
                    .local_package_root(root)
                    .into_cached(),
            );
        }
        Ok(Self {
            engine: builder.build(),
            files,
            main,
            document: None,
            revision: 0,
        })
    }

    fn compile(&mut self, revision: u64) -> Response {
        let started = Instant::now();
        let result = self.engine.with_world(self.main, |inner| {
            let world = SessionWorld { inner };
            let warned = typst::compile::<PagedDocument>(&world);
            let mut diagnostics = collect_diagnostics(&world, warned.warnings);
            match warned.output {
                Ok(document) => Ok((document, diagnostics)),
                Err(errors) => {
                    diagnostics.extend(collect_diagnostics(&world, errors));
                    Err(diagnostics)
                }
            }
        });
        match result {
            Ok(Ok((document, diagnostics))) => {
                let pages = document
                    .pages()
                    .iter()
                    .map(|page| PageSize {
                        width: page.frame.width().to_pt() as f32,
                        height: page.frame.height().to_pt() as f32,
                    })
                    .collect();
                self.document = Some(document);
                self.revision = revision;
                Response::Compiled {
                    revision,
                    duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    diagnostics,
                    pages,
                }
            }
            Ok(Err(diagnostics)) => Response::CompileFailed {
                revision,
                diagnostics,
            },
            Err(error) => Response::Error {
                message: error.to_string(),
            },
        }
    }

    fn export_pdf(&self, revision: u64) -> Result<Vec<u8>, String> {
        let document = self
            .document
            .as_ref()
            .filter(|_| self.revision == revision)
            .ok_or("预览版本已更新，请重新导出")?;
        typst_pdf::pdf(document, &Default::default()).map_err(|errors| {
            errors
                .iter()
                .map(|error| error.message.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
    }

    fn preview_page(&self, revision: u64, page: usize) -> Option<Vec<u8>> {
        if revision != self.revision {
            return None;
        }
        let page = self.document.as_ref()?.pages().get(page.checked_sub(1)?)?;
        Some(typst_svg::svg(page, &Default::default()).into_bytes())
    }

    fn jump(&self, revision: u64, page: usize, x: f64, y: f64) -> Option<JumpTarget> {
        if revision != self.revision {
            return None;
        }
        let page = NonZeroUsize::new(page)?;
        let document = self.document.as_ref()?;
        let position = PagedPosition {
            page,
            point: Point::new(Abs::pt(x), Abs::pt(y)),
        };
        let inner = self.engine.world_builder(self.main).build().ok()?;
        let world = SessionWorld { inner: &inner };
        match jump_from_click(&world, document, &position)? {
            Jump::File(id, offset) => {
                let source = world.source(id).ok()?;
                if id.root() != &VirtualRoot::Project {
                    return None;
                }
                let line = source.lines().byte_to_line(offset)?;
                let line_start = source.lines().line_to_byte(line)?;
                Some(JumpTarget::Source {
                    file: project_path(&id),
                    line,
                    character: source.text()[line_start..offset].encode_utf16().count(),
                })
            }
            Jump::Position(position) => Some(JumpTarget::Position {
                page: position.page.get(),
                x: position.point.x.to_pt(),
                y: position.point.y.to_pt(),
            }),
            Jump::Url(url) => Some(JumpTarget::Url {
                url: url.as_str().to_owned(),
            }),
        }
    }
}

struct SessionWorld<'a, 'b> {
    inner: &'a TypstWorld<'b>,
}

impl World for SessionWorld<'_, '_> {
    fn library(&self) -> &typst::utils::LazyHash<typst::Library> {
        self.inner.library()
    }

    fn book(&self) -> &typst::utils::LazyHash<typst::text::FontBook> {
        self.inner.book()
    }

    fn main(&self) -> FileId {
        self.inner.main()
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        self.inner.source(id)
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        self.inner.file(id)
    }

    fn font(&self, index: usize) -> Option<typst::text::Font> {
        self.inner.font(index)
    }

    fn today(
        &self,
        offset: Option<typst::foundations::Duration>,
    ) -> Option<typst::foundations::Datetime> {
        self.inner.today(offset)
    }
}

impl IdeWorld for SessionWorld<'_, '_> {
    fn upcast(&self) -> &dyn World {
        self
    }
}

pub fn run() -> Result<(), String> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    let mut session: Option<Session> = None;
    let mut input = stdin.lock();
    let mut line = String::new();
    loop {
        line.clear();
        if input
            .read_line(&mut line)
            .map_err(|error| error.to_string())?
            == 0
        {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let request = match serde_json::from_str::<Request>(&line) {
            Ok(request) => request,
            Err(error) => {
                write_response(
                    &mut stdout,
                    &Response::Error {
                        message: format!("引擎请求格式错误：{error}"),
                    },
                    None,
                )?;
                continue;
            }
        };
        if matches!(request, Request::Shutdown) {
            break;
        }
        let mut entry = None;
        let mut root_dir = None;
        let request = match request {
            Request::InitStream { files, main, root } => {
                entry = main;
                root_dir = root;
                let mut initial = Vec::with_capacity(files.len());
                for file in files {
                    let mut data = vec![0; file.length];
                    input
                        .read_exact(&mut data)
                        .map_err(|error| error.to_string())?;
                    initial.push(InitialFile {
                        path: file.path,
                        data,
                        text: file.text,
                    });
                }
                Request::Init { files: initial }
            }
            request => request,
        };
        let (response, payload) = match request {
            Request::InitStream { .. } => unreachable!(),
            Request::Init { files } => {
                match Session::new(files, entry.as_deref().unwrap_or(MAIN_FILE), root_dir) {
                    Ok(new_session) => {
                        session = Some(new_session);
                        (
                            Response::Ready {
                                package_roots: package_roots()
                                    .iter()
                                    .map(|path| path.to_string_lossy().into_owned())
                                    .collect(),
                            },
                            None,
                        )
                    }
                    Err(message) => (Response::Error { message }, None),
                }
            }
            Request::SetMain { path } => {
                let result = session
                    .as_mut()
                    .ok_or_else(|| "引擎尚未初始化".to_owned())
                    .and_then(|session| {
                        let id = file_id(&path)?;
                        if !session.files.lock()?.contains_key(&id) {
                            return Err("文档缺少编译入口".to_owned());
                        }
                        session.main = id;
                        Ok(())
                    });
                (request_result(result), None)
            }
            Request::SetText { path, text } => {
                let result =
                    with_session(&session, |session| session.files.insert_text(&path, text));
                (request_result(result), None)
            }
            Request::SetBinary { path, data } => {
                let result =
                    with_session(&session, |session| session.files.insert_binary(&path, data));
                (request_result(result), None)
            }
            Request::Rename { from, to } => {
                let result = with_session(&session, |session| {
                    session.files.transfer(&from, &to, false)
                });
                (request_result(result), None)
            }
            Request::Copy { from, to } => {
                let result =
                    with_session(&session, |session| session.files.transfer(&from, &to, true));
                (request_result(result), None)
            }
            Request::Delete { path } => {
                let result = with_session(&session, |session| session.files.delete(&path));
                (request_result(result), None)
            }
            Request::Compile { revision } => match session.as_mut() {
                Some(session) => (session.compile(revision), None),
                None => (
                    Response::Error {
                        message: "引擎尚未初始化".to_owned(),
                    },
                    None,
                ),
            },
            Request::ExportPdf { revision } => {
                match session
                    .as_ref()
                    .ok_or_else(|| "引擎尚未初始化".to_owned())
                    .and_then(|session| session.export_pdf(revision))
                {
                    Ok(pdf) => (
                        Response::Exported {
                            pdf_length: pdf.len(),
                        },
                        Some(pdf),
                    ),
                    Err(message) => (Response::Error { message }, None),
                }
            }
            Request::PreviewPage { revision, page } => {
                let svg = session
                    .as_ref()
                    .and_then(|session| session.preview_page(revision, page));
                (
                    Response::PreviewPage {
                        revision,
                        page,
                        svg_length: svg.as_ref().map_or(0, Vec::len),
                    },
                    svg,
                )
            }
            Request::Jump {
                revision,
                page,
                x,
                y,
            } => {
                let target = session
                    .as_ref()
                    .and_then(|session| session.jump(revision, page, x, y));
                (Response::Jump { revision, target }, None)
            }
            Request::Shutdown => unreachable!(),
        };
        write_response(&mut stdout, &response, payload.as_deref())?;
    }
    Ok(())
}

fn with_session(
    session: &Option<Session>,
    operation: impl FnOnce(&Session) -> Result<(), String>,
) -> Result<(), String> {
    match session {
        Some(session) => operation(session),
        None => Err("引擎尚未初始化".to_owned()),
    }
}

fn request_result(result: Result<(), String>) -> Response {
    match result {
        Ok(()) => Response::Ready {
            package_roots: Vec::new(),
        },
        Err(message) => Response::Error { message },
    }
}

fn write_response(
    stdout: &mut impl Write,
    response: &Response,
    payload: Option<&[u8]>,
) -> Result<(), String> {
    serde_json::to_writer(&mut *stdout, response).map_err(|error| error.to_string())?;
    stdout.write_all(b"\n").map_err(|error| error.to_string())?;
    if let Some(payload) = payload {
        stdout
            .write_all(payload)
            .map_err(|error| error.to_string())?;
    }
    stdout.flush().map_err(|error| error.to_string())
}

fn collect_diagnostics(
    world: &impl World,
    diagnostics: EcoVec<SourceDiagnostic>,
) -> Vec<Diagnostic> {
    let report = SourceDiagnostics::new(world, diagnostics);
    report
        .iter()
        .map(|diagnostic| {
            let location = report.location(diagnostic.span);
            Diagnostic {
                severity: match diagnostic.severity {
                    TypstSeverity::Error => Severity::Error,
                    TypstSeverity::Warning => Severity::Warning,
                },
                message: diagnostic.message.to_string(),
                hints: diagnostic
                    .hints
                    .iter()
                    .map(|hint| hint.v.to_string())
                    .collect(),
                file: location.as_ref().map(|location| location.file.to_string()),
                line: location.as_ref().map(|location| location.line),
                column: location.as_ref().map(|location| location.column),
                end_line: location.as_ref().map(|location| location.end_line),
                end_column: location.as_ref().map(|location| location.end_column),
            }
        })
        .collect()
}

fn package_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(data) = dirs::data_dir() {
        roots.push(data.join("typst/packages"));
    }
    if let Some(cache) = dirs::cache_dir() {
        roots.push(cache.join("typst/packages"));
    }
    roots
}

fn file_id(path: &str) -> Result<FileId, String> {
    let path = normalize_path(path).map_err(|error| error.to_string())?;
    format!("/{path}")
        .as_str()
        .try_into_file_id()
        .map_err(|error| error.to_string())
}

fn project_path(id: &FileId) -> String {
    id.get().vpath().get_without_slash().to_owned()
}

fn not_found(id: FileId) -> FileError {
    FileError::NotFound(PathBuf::from(project_path(&id)))
}
