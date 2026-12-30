use super::*;
use toml_edit::{DocumentMut, Item, value};

pub(super) fn default_config(main: &str) -> DocumentMut {
    let mut config = DocumentMut::new();
    config["main"] = value(main);
    config
}

pub(super) fn load(
    files: &mut BTreeMap<String, FileContent>,
) -> Result<DocumentMut, DocumentError> {
    let config = if let Some(content) = files.remove(CONFIG_FILE) {
        let source = content
            .as_text()
            .ok_or_else(|| DocumentError::InvalidUtf8(CONFIG_FILE.to_owned()))?;
        source
            .parse::<DocumentMut>()
            .map_err(|error| DocumentError::InvalidConfig(error.to_string()))?
    } else {
        let main = files
            .get_key_value(MAIN_FILE)
            .map(|(path, _)| path)
            .or_else(|| files.keys().find(|path| is_typ(path)))
            .ok_or(DocumentError::MissingMain)?;
        default_config(main)
    };
    let main = config
        .get("main")
        .and_then(Item::as_str)
        .ok_or_else(|| DocumentError::InvalidConfig("main 必须是字符串".into()))?;
    if !is_typ(main) || normalize_path(main).as_deref().ok() != Some(main) {
        return Err(DocumentError::InvalidConfig(format!(
            "无效的主文件路径 {main}"
        )));
    }
    let file = files
        .get(main)
        .ok_or_else(|| DocumentError::InvalidConfig(format!("找不到主文件 {main}")))?;
    if file.as_text().is_none() {
        return Err(DocumentError::InvalidUtf8(main.to_owned()));
    }
    Ok(config)
}

impl Document {
    pub fn main_file(&self) -> &str {
        self.config["main"]
            .as_str()
            .expect("validated project entry")
    }

    pub fn can_set_main(&self, path: &str) -> bool {
        self.dependency_root().is_none()
            && is_typ(path)
            && self.file(path).and_then(FileContent::as_text).is_some()
    }

    pub fn set_main(&mut self, path: &str) -> Result<(), DocumentError> {
        if !self.can_set_main(path) {
            return Err(DocumentError::InvalidPath(path.to_owned()));
        }
        if self.main_file() != path {
            let main = self.config["main"].as_value_mut().unwrap();
            let decor = main.decor().clone();
            *main = toml_edit::Value::from(path);
            *main.decor_mut() = decor;
            self.mark_changed(CONFIG_FILE);
            self.touch();
        }
        Ok(())
    }

    pub fn is_entry(&self, path: &str) -> bool {
        self.main_file() == path
            || self
                .main_file()
                .strip_prefix(path)
                .is_some_and(|suffix| suffix.starts_with('/'))
    }
}
