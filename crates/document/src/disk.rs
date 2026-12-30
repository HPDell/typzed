use super::*;
use std::collections::BTreeSet;
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
}

fn stamp(path: &Path) -> Result<Option<Stamp>, DocumentError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(Stamp {
            len: meta.len(),
            modified: meta.modified()?,
        })),
        Ok(_) => Err(DocumentError::InvalidPath(path.display().to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug, Clone)]
pub(super) struct Disk {
    pub root: PathBuf,
    pub single: bool,
    originals: BTreeMap<String, Stamp>,
    pub changes: BTreeSet<String>,
}

impl Document {
    pub(super) fn open_disk(
        path: &Path,
        mut progress: impl FnMut(u8),
    ) -> Result<Self, DocumentError> {
        let path = path.canonicalize()?;
        let single = path.is_file();
        let root = if single {
            path.parent().unwrap().to_owned()
        } else {
            path.clone()
        };
        let mut paths = Vec::new();
        progress(0);
        if single {
            paths.push(path.clone());
        } else {
            collect_files(&root, &mut paths)?;
            let config = root.join(CONFIG_FILE);
            if stamp(&config)?.is_some() {
                paths.push(config);
            }
        }
        let mut files = BTreeMap::new();
        let mut originals = BTreeMap::new();
        let mut total = 0;
        for (index, file) in paths.iter().enumerate() {
            let name = file
                .strip_prefix(&root)
                .unwrap()
                .to_str()
                .ok_or_else(|| DocumentError::InvalidPath(file.display().to_string()))?
                .replace(std::path::MAIN_SEPARATOR, "/");
            let name = normalize_path(&name)?;
            let info = stamp(file)?.ok_or_else(|| DocumentError::NotFound(name.clone()))?;
            if info.len > MAX_ENTRY_SIZE {
                return Err(DocumentError::EntryTooLarge { path: name });
            }
            total += info.len;
            if total > MAX_TOTAL_SIZE {
                return Err(DocumentError::ArchiveTooLarge);
            }
            let bytes = fs::read(file)?;
            originals.insert(name.clone(), info);
            files.insert(name.clone(), decode_file(&name, bytes));
            progress(((index + 1) * 99 / paths.len()) as u8);
        }
        let mut changes = BTreeSet::new();
        if !files.contains_key(CONFIG_FILE) && !files.keys().any(|name| is_typ(name)) {
            files.insert(MAIN_FILE.to_owned(), FileContent::Text(String::new()));
            changes.insert(MAIN_FILE.to_owned());
        }
        let config = config::load(&mut files)?;
        progress(100);
        Ok(Self {
            path: Some(path),
            config,
            disk: Some(Disk {
                root,
                single,
                originals,
                changes,
            }),
            files,
            revision: 0,
            saved_revision: 0,
        })
    }

    pub fn root(&self) -> Option<&Path> {
        self.disk.as_ref().map(|disk| disk.root.as_path())
    }

    pub fn dependency_root(&self) -> Option<&Path> {
        self.disk
            .as_ref()
            .filter(|disk| disk.single)
            .map(|disk| disk.root.as_path())
    }

    pub(super) fn entry_path(&self) -> Option<PathBuf> {
        self.root().map(|root| root.join(self.main_file()))
    }

    pub fn output_path(&self) -> Option<PathBuf> {
        self.entry_path().map(|path| path.with_extension("pdf"))
    }

    pub(super) fn mark_changed(&mut self, path: &str) {
        if let Some(disk) = &mut self.disk {
            disk.changes.insert(path.to_owned());
        }
    }

    pub(super) fn save_disk(&mut self) -> Result<u64, DocumentError> {
        let disk = self.disk.as_mut().unwrap();
        if !disk.single && !disk.originals.contains_key(CONFIG_FILE) {
            disk.changes.insert(CONFIG_FILE.to_owned());
        }
        // Validate every pending path before writing, including new files and moved resources.
        for name in &disk.changes {
            let file = checked_path(&disk.root, name)?;
            if stamp(&file)?.as_ref() != disk.originals.get(name) {
                return Err(DocumentError::Conflict(name.clone()));
            }
        }
        let mut staged = Vec::new();
        // Persist the configuration after its target, including newly created entries.
        let config = self.config.to_string();
        let paths = disk
            .changes
            .iter()
            .filter(|name| name.as_str() != CONFIG_FILE)
            .chain(disk.changes.get(CONFIG_FILE));
        for name in paths {
            let content = if name == CONFIG_FILE {
                config.as_bytes()
            } else if let Some(content) = self.files.get(name) {
                content.bytes()
            } else {
                continue;
            };
            let file = disk.root.join(name);
            let parent = file.parent().unwrap();
            fs::create_dir_all(parent)?;
            let mut temp = NamedTempFile::new_in(parent)?;
            if disk.originals.contains_key(name) {
                temp.as_file()
                    .set_permissions(fs::metadata(&file)?.permissions())?;
            }
            temp.write_all(content)?;
            temp.as_file().sync_all()?;
            staged.push((name.clone(), file, temp));
        }
        for (name, file, temp) in staged {
            if disk.originals.contains_key(&name) {
                temp.persist(&file).map_err(|error| error.error)?;
            } else {
                temp.persist_noclobber(&file).map_err(|error| error.error)?;
            }
            disk.originals.insert(name.clone(), stamp(&file)?.unwrap());
            disk.changes.remove(&name);
        }
        for name in disk.changes.clone() {
            if disk.originals.contains_key(&name) {
                fs::remove_file(disk.root.join(&name))?;
                disk.originals.remove(&name);
            }
            disk.changes.remove(&name);
        }
        self.saved_revision = self.revision;
        Ok(self.revision)
    }
}

pub fn checked_path(root: &Path, name: &str) -> Result<PathBuf, DocumentError> {
    let name = normalize_path(name)?;
    let mut path = root.to_owned();
    for component in name.split('/') {
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(DocumentError::InvalidPath(name));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(path)
}

fn collect_files(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), DocumentError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || matches!(name.as_ref(), "node_modules" | "target") {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_files(&entry.path(), files)?;
        } else if kind.is_file() {
            files.push(entry.path());
            if files.len() > MAX_FILES {
                return Err(DocumentError::TooManyFiles);
            }
        }
    }
    Ok(())
}
