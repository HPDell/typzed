mod config;
mod disk;
pub use disk::checked_path;

use std::{
    collections::BTreeMap,
    fs,
    io::{BufReader, Read, Write},
    ops::Range,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

pub const MAIN_FILE: &str = "main.typ";
const CONFIG_FILE: &str = ".typzed";
const MAX_FILES: usize = 10_000;
const MAX_ENTRY_SIZE: u64 = 64 * 1024 * 1024;
const MAX_TOTAL_SIZE: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "camelCase")]
pub enum FileContent {
    Text(String),
    Binary(Vec<u8>),
}

impl FileContent {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Binary(_) => None,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Binary(bytes) => bytes,
        }
    }
}

#[derive(Debug, Error)]
pub enum DocumentError {
    #[error("无法打开文档：{0}")]
    Open(#[from] std::io::Error),
    #[error("无效的 typz 压缩包：{0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("压缩包包含不安全或无效的路径：{0}")]
    InvalidPath(String),
    #[error("压缩包包含重复文件：{0}")]
    DuplicatePath(String),
    #[error("压缩包文件数量超过 {MAX_FILES}")]
    TooManyFiles,
    #[error("文件 {path} 超过大小限制")]
    EntryTooLarge { path: String },
    #[error("压缩包解压后的总大小超过限制")]
    ArchiveTooLarge,
    #[error("文档缺少 Typst 主文件")]
    MissingMain,
    #[error(".typzed 配置错误：{0}")]
    InvalidConfig(String),
    #[error("文件已在外部修改或存在同名文件：{0}")]
    Conflict(String),
    #[error("文件已存在：{0}")]
    AlreadyExists(String),
    #[error("文件不存在：{0}")]
    NotFound(String),
    #[error("不能删除或重命名编译入口")]
    MainFileRequired,
    #[error("{0} 是二进制文件，不能作为文本编辑")]
    NotText(String),
    #[error("文件内容不是有效 UTF-8：{0}")]
    InvalidUtf8(String),
}

#[derive(Debug, Clone)]
pub struct Document {
    path: Option<PathBuf>,
    config: toml_edit::DocumentMut,
    disk: Option<disk::Disk>,
    files: BTreeMap<String, FileContent>,
    revision: u64,
    saved_revision: u64,
}

impl Document {
    pub fn new() -> Self {
        let mut files = BTreeMap::new();
        files.insert(
            MAIN_FILE.to_owned(),
            FileContent::Text(
                "#set page(paper: \"a4\")\n#set text(lang: \"zh\")\n\n= 欢迎使用 Typzed\n\n开始编写你的 Typst 文档。\n"
                    .to_owned(),
            ),
        );
        Self {
            path: None,
            files,
            config: config::default_config(MAIN_FILE),
            disk: None,
            revision: 0,
            saved_revision: 0,
        }
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, DocumentError> {
        Self::open_with_progress(path, |_| {})
    }

    pub fn open_with_progress(
        path: impl AsRef<Path>,
        mut progress: impl FnMut(u8),
    ) -> Result<Self, DocumentError> {
        let path = path.as_ref();
        if path.is_dir()
            || path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("typ"))
        {
            return Self::open_disk(path, progress);
        }
        let mut archive = ZipArchive::new(BufReader::new(fs::File::open(path)?))?;
        if archive.len() > MAX_FILES {
            return Err(DocumentError::TooManyFiles);
        }
        let mut files = BTreeMap::new();
        let mut total_size = 0_u64;
        for index in 0..archive.len() {
            let entry = archive.by_index_raw(index)?;
            if entry.is_dir() {
                continue;
            }
            if entry.size() > MAX_ENTRY_SIZE {
                return Err(DocumentError::EntryTooLarge {
                    path: entry.name().to_owned(),
                });
            }
            total_size = total_size.saturating_add(entry.size());
            if total_size > MAX_TOTAL_SIZE {
                return Err(DocumentError::ArchiveTooLarge);
            }
        }
        let mut extracted = 0;
        let mut reported = 0;
        let mut buffer = vec![0; 128 * 1024];
        progress(0);
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            if entry.is_dir() {
                continue;
            }
            let name = normalize_path(entry.name())?;
            if files.contains_key(&name) {
                return Err(DocumentError::DuplicatePath(name));
            }
            let mut bytes = Vec::with_capacity(entry.size() as usize);
            loop {
                let read = entry.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                extracted += read as u64;
                if extracted > total_size || bytes.len() + read > entry.size() as usize {
                    return Err(DocumentError::EntryTooLarge { path: name });
                }
                bytes.extend_from_slice(&buffer[..read]);
                let percent = (extracted * 100 / total_size).min(99) as u8;
                if percent > reported {
                    reported = percent;
                    progress(percent);
                }
            }
            files.insert(name.clone(), decode_file(&name, bytes));
        }
        let config = config::load(&mut files)?;
        progress(100);
        Ok(Self {
            path: Some(path.to_path_buf()),
            files,
            config,
            disk: None,
            revision: 0,
            saved_revision: 0,
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn is_dirty(&self) -> bool {
        self.revision != self.saved_revision
            || self
                .disk
                .as_ref()
                .is_some_and(|disk| !disk.changes.is_empty())
    }

    pub fn files(&self) -> &BTreeMap<String, FileContent> {
        &self.files
    }

    pub fn file(&self, path: &str) -> Option<&FileContent> {
        self.files.get(path)
    }

    pub fn text(&self, path: &str) -> Result<&str, DocumentError> {
        self.files
            .get(path)
            .ok_or_else(|| DocumentError::NotFound(path.to_owned()))?
            .as_text()
            .ok_or_else(|| DocumentError::NotText(path.to_owned()))
    }

    pub fn set_text(&mut self, path: &str, text: String) -> Result<(), DocumentError> {
        let path = normalize_path(path)?;
        let file = self
            .files
            .get_mut(&path)
            .ok_or_else(|| DocumentError::NotFound(path.clone()))?;
        if !matches!(file, FileContent::Text(_)) {
            return Err(DocumentError::NotText(path));
        }
        *file = FileContent::Text(text);
        self.mark_changed(&path);
        self.touch();
        Ok(())
    }

    pub fn edit_text(
        &mut self,
        path: &str,
        range: Range<usize>,
        insert: &str,
    ) -> Result<(), DocumentError> {
        let Some(FileContent::Text(text)) = self.files.get_mut(path) else {
            return Err(DocumentError::NotText(path.to_owned()));
        };
        let previous = text
            .get(range.clone())
            .ok_or_else(|| DocumentError::InvalidUtf8(path.to_owned()))?;
        if previous == insert {
            return Ok(());
        }
        text.replace_range(range, insert);
        self.mark_changed(path);
        self.touch();
        Ok(())
    }

    pub fn insert(&mut self, path: &str, content: FileContent) -> Result<(), DocumentError> {
        let path = normalize_path(path)?;
        self.check_destination(&path)?;
        self.mark_changed(&path);
        self.files.insert(path, content);
        self.touch();
        Ok(())
    }

    pub fn remove(&mut self, path: &str) -> Result<Vec<String>, DocumentError> {
        let path = normalize_path(path)?;
        if self.is_entry(&path) {
            return Err(DocumentError::MainFileRequired);
        }
        let removed = self.matching_paths(&path);
        if removed.is_empty() {
            return Err(DocumentError::NotFound(path));
        }
        for file in &removed {
            self.files.remove(file);
            self.mark_changed(file);
        }
        self.touch();
        Ok(removed)
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<Vec<(String, String)>, DocumentError> {
        let from = normalize_path(from)?;
        let to = normalize_path(to)?;
        if self.is_entry(&from) {
            return Err(DocumentError::MainFileRequired);
        }
        if from == to && self.files.contains_key(&from) {
            return Ok(vec![(from, to)]);
        }
        let moves = self.transfer_paths(&from, &to)?;
        for (source, destination) in &moves {
            if let Some(content) = self.files.remove(source) {
                self.files.insert(destination.clone(), content);
                self.mark_changed(source);
                self.mark_changed(destination);
            }
        }
        self.touch();
        Ok(moves)
    }

    pub fn copy(&mut self, from: &str, to: &str) -> Result<Vec<String>, DocumentError> {
        let moves = self.transfer_paths(&normalize_path(from)?, &normalize_path(to)?)?;
        let mut copied = Vec::with_capacity(moves.len());
        for (source, destination) in moves {
            self.files
                .insert(destination.clone(), self.files[&source].clone());
            self.mark_changed(&destination);
            copied.push(destination);
        }
        self.touch();
        Ok(copied)
    }

    fn check_destination(&self, path: &str) -> Result<(), DocumentError> {
        if path.split('/').next() == Some(CONFIG_FILE)
            || !self.matching_paths(path).is_empty()
            || path
                .match_indices('/')
                .any(|(index, _)| self.files.contains_key(&path[..index]))
        {
            return Err(DocumentError::AlreadyExists(path.to_owned()));
        }
        Ok(())
    }

    fn transfer_paths(&self, from: &str, to: &str) -> Result<Vec<(String, String)>, DocumentError> {
        let sources = self.matching_paths(from);
        if sources.is_empty() {
            return Err(DocumentError::NotFound(from.to_owned()));
        }
        if to.starts_with(&format!("{from}/")) {
            return Err(DocumentError::InvalidPath(to.to_owned()));
        }
        self.check_destination(to)?;
        Ok(sources
            .into_iter()
            .map(|source| {
                let destination = format!("{to}{}", &source[from.len()..]);
                (source, destination)
            })
            .collect())
    }

    pub fn save(&mut self, path: Option<&Path>) -> Result<u64, DocumentError> {
        if self.disk.is_some()
            && (path.is_none() || path.map(Path::to_path_buf) == self.entry_path())
        {
            return self.save_disk();
        }
        let target = path
            .map(Path::to_path_buf)
            .or_else(|| self.path.clone())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "缺少保存路径"))?;
        if self.disk.is_some()
            && target
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("typ"))
        {
            let mut temporary =
                NamedTempFile::new_in(target.parent().unwrap_or_else(|| Path::new(".")))?;
            temporary.write_all(self.text(self.main_file())?.as_bytes())?;
            temporary.persist(&target).map_err(|error| error.error)?;
            return Ok(self.revision);
        }
        if target
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("typ"))
        {
            return Err(DocumentError::InvalidPath(target.display().to_string()));
        }
        let snapshot_revision = self.revision;
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        let mut temporary = NamedTempFile::new_in(parent)?;
        {
            let mut writer = ZipWriter::new(temporary.as_file_mut());
            let options = SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .unix_permissions(0o644);
            writer.start_file(CONFIG_FILE, options)?;
            writer.write_all(self.config.to_string().as_bytes())?;
            for (path, content) in &self.files {
                writer.start_file(path, options)?;
                writer.write_all(content.bytes())?;
            }
            writer.finish()?;
        }
        temporary.as_file_mut().sync_all()?;
        temporary.persist(&target).map_err(|error| error.error)?;
        if self.disk.is_none() {
            self.path = Some(target);
            self.saved_revision = snapshot_revision;
        }
        Ok(snapshot_revision)
    }

    pub fn initial_files(&self) -> Vec<(String, FileContent)> {
        self.files
            .iter()
            .map(|(path, content)| (path.clone(), content.clone()))
            .collect()
    }

    fn matching_paths(&self, path: &str) -> Vec<String> {
        let prefix = format!("{path}/");
        self.files
            .keys()
            .filter(|candidate| *candidate == path || candidate.starts_with(&prefix))
            .cloned()
            .collect()
    }

    fn touch(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

pub fn normalize_path(path: &str) -> Result<String, DocumentError> {
    let path = path.strip_prefix('/').unwrap_or(path);
    if path.is_empty()
        || path.contains('\\')
        || path.contains('\0')
        || path.contains(':')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(DocumentError::InvalidPath(path.to_owned()));
    }
    Ok(path.to_owned())
}

fn is_typ(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("typ"))
}

fn decode_file(name: &str, bytes: Vec<u8>) -> FileContent {
    match String::from_utf8(bytes) {
        Ok(text) if is_text_path(name) || !text.contains('\0') => FileContent::Text(text),
        Ok(text) => FileContent::Binary(text.into_bytes()),
        Err(error) => FileContent::Binary(error.into_bytes()),
    }
}

fn is_text_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "typ"
                    | "bib"
                    | "json"
                    | "toml"
                    | "yaml"
                    | "yml"
                    | "csv"
                    | "txt"
                    | "md"
                    | "svg"
                    | "xml"
            )
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_file_and_folder_use_their_own_entry_and_output() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let chapter = root.join("chapter.typ");
        fs::write(&chapter, "chapter").unwrap();
        fs::write(root.join(MAIN_FILE), "main").unwrap();
        let mut single = Document::open(&chapter).unwrap();
        assert_eq!(single.files().len(), 1);
        assert!(single.set_main("chapter.typ").is_err());
        assert_eq!(single.dependency_root(), Some(root.as_path()));
        assert_eq!(single.output_path(), Some(root.join("chapter.pdf")));
        single.set_text("chapter.typ", "edited".into()).unwrap();
        single.save(Some(&chapter)).unwrap();
        assert!(!root.join(CONFIG_FILE).exists());
        assert!(!single.is_dirty());
        let mut folder = Document::open(&root).unwrap();
        assert_eq!(folder.main_file(), MAIN_FILE);
        assert_eq!(folder.text("chapter.typ").unwrap(), "edited");
        folder.set_main("chapter.typ").unwrap();
        assert_eq!(folder.output_path(), single.output_path());
        folder.set_text("chapter.typ", "pending".into()).unwrap();
        fs::write(&chapter, "external edit").unwrap();
        assert!(matches!(folder.save(None), Err(DocumentError::Conflict(_))));
        assert_eq!(fs::read_to_string(chapter).unwrap(), "external edit");
    }

    #[test]
    fn empty_folder_creates_main_only_on_save() {
        let directory = tempfile::tempdir().unwrap();
        let mut folder = Document::open(directory.path()).unwrap();
        let entry = directory.path().join(MAIN_FILE);
        assert!(folder.is_dirty());
        assert!(!entry.exists());
        folder.save(None).unwrap();
        assert!(entry.is_file());
        assert_eq!(
            fs::read_to_string(directory.path().join(CONFIG_FILE)).unwrap(),
            "main = \"main.typ\"\n"
        );
        assert!(!folder.is_dirty());
    }

    #[test]
    fn project_entry_survives_folder_and_archive_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::create_dir(root.join("chapters")).unwrap();
        fs::write(root.join(MAIN_FILE), "main").unwrap();
        fs::write(root.join("chapters/正文.typ"), "chapter").unwrap();
        let config = root.join(CONFIG_FILE);
        fs::write(
            &config,
            "main = 'main.typ' # entry\n[custom]\nflag = true\n",
        )
        .unwrap();
        let mut folder = Document::open(root).unwrap();
        folder.set_main("chapters/正文.typ").unwrap();
        assert!(folder.is_dirty());
        assert!(folder.remove("chapters").is_err());
        folder.save(None).unwrap();
        let saved = fs::read_to_string(&config).unwrap();
        assert!(saved.contains("# entry"));
        assert!(saved.contains("[custom]\nflag = true"));
        let mut folder = Document::open(root).unwrap();
        assert_eq!(folder.main_file(), "chapters/正文.typ");
        assert_eq!(
            folder.output_path(),
            Some(root.canonicalize().unwrap().join("chapters/正文.pdf"))
        );
        let path = root.join("book.typz");
        folder.save(Some(&path)).unwrap();
        let mut archive = Document::open(&path).unwrap();
        assert_eq!(archive.main_file(), "chapters/正文.typ");
        archive.set_main(MAIN_FILE).unwrap();
        archive.save(None).unwrap();
        let mut zip = ZipArchive::new(fs::File::open(&path).unwrap()).unwrap();
        let mut source = String::new();
        zip.by_name(CONFIG_FILE)
            .unwrap()
            .read_to_string(&mut source)
            .unwrap();
        assert!(source.contains("main = \"main.typ\" # entry"));
        assert!(source.contains("flag = true"));
        assert_eq!(Document::open(&path).unwrap().main_file(), MAIN_FILE);
    }

    #[test]
    fn legacy_archive_gains_config_on_save_and_accepts_non_default_entry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("legacy.typz");
        let mut writer = ZipWriter::new(fs::File::create(&path).unwrap());
        for name in [MAIN_FILE, "chapter.typ"] {
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"source").unwrap();
        }
        writer.finish().unwrap();
        let mut document = Document::open(&path).unwrap();
        assert_eq!(document.main_file(), MAIN_FILE);
        assert!(!document.is_dirty());
        document.set_main("chapter.typ").unwrap();
        document.remove(MAIN_FILE).unwrap();
        document.save(None).unwrap();
        let reopened = Document::open(path).unwrap();
        assert_eq!(reopened.main_file(), "chapter.typ");
        assert!(reopened.file(MAIN_FILE).is_none());
    }

    #[test]
    fn invalid_config_and_external_edits_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let path = root.join(CONFIG_FILE);
        fs::write(root.join(MAIN_FILE), "main").unwrap();
        fs::write(root.join("other.typ"), "other").unwrap();
        for source in [
            "main = 1",
            "main = 'missing.typ'",
            "main = '../main.typ'",
            "main = '/main.typ'",
            "main = [",
            "main = 'file.pdf'",
        ] {
            fs::write(&path, source).unwrap();
            assert!(matches!(
                Document::open(root),
                Err(DocumentError::InvalidConfig(_))
            ));
        }
        fs::write(&path, "main = 'main.typ'").unwrap();
        let mut document = Document::open(root).unwrap();
        document.set_main("other.typ").unwrap();
        fs::write(&path, "main = 'main.typ' # changed externally").unwrap();
        assert!(
            matches!(document.save(None), Err(DocumentError::Conflict(name)) if name == CONFIG_FILE)
        );
        assert!(
            fs::read_to_string(path)
                .unwrap()
                .contains("changed externally")
        );
    }

    #[test]
    fn opening_reports_bytes_and_preserves_binary_resources() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("test.typz");
        let mut document = Document::new();
        document
            .insert("assets/photo.png", FileContent::Binary(vec![0; 512 * 1024]))
            .unwrap();
        document.save(Some(&path)).unwrap();
        let mut progress = Vec::new();
        let opened = Document::open_with_progress(&path, |value| progress.push(value)).unwrap();
        assert_eq!(opened.files(), document.files());
        assert_eq!(progress.first(), Some(&0));
        assert_eq!(progress.last(), Some(&100));
        assert!(progress.len() > 2);
        assert!(progress.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(!opened.is_dirty());
    }

    #[test]
    fn edit_and_transfer_preserve_utf8_and_reject_conflicts() {
        let mut document = Document::new();
        document
            .insert("a/notes.typ", FileContent::Text("你好".to_owned()))
            .unwrap();
        document
            .insert("a/figure.png", FileContent::Binary(vec![0, 1, 2]))
            .unwrap();
        document.edit_text("a/notes.typ", 3..6, "世界").unwrap();
        assert!(document.edit_text("a/notes.typ", 1..3, "").is_err());
        assert_eq!(document.copy("a", "b").unwrap().len(), 2);
        assert_eq!(document.text("b/notes.typ").unwrap(), "你世界");
        let before = document.clone();
        assert!(document.rename("b", "b/sub").is_err());
        assert!(document.copy("a", "b").is_err());
        assert!(document.rename("a", MAIN_FILE).is_err());
        assert!(document.remove(MAIN_FILE).is_err());
        assert_eq!(before.files(), document.files());
        assert_eq!(before.revision(), document.revision());
        document.rename("b", "c").unwrap();
        assert_eq!(document.file("c/figure.png"), document.file("a/figure.png"));
        assert_eq!(document.remove("c").unwrap().len(), 2);
        assert!(document.file("a/figure.png").is_some());
    }
}
