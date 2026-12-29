use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InitialFile {
    pub path: String,
    pub data: Vec<u8>,
    pub text: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamFile {
    pub path: String,
    pub length: usize,
    pub text: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Request {
    Init {
        files: Vec<InitialFile>,
    },
    // A JSON header followed by each file's raw bytes in the listed order.
    InitStream {
        #[serde(default)]
        main: Option<String>,
        #[serde(default)]
        root: Option<std::path::PathBuf>,
        files: Vec<StreamFile>,
    },
    SetMain {
        path: String,
    },
    SetText {
        path: String,
        text: String,
    },
    SetBinary {
        path: String,
        data: Vec<u8>,
    },
    Rename {
        from: String,
        to: String,
    },
    Copy {
        from: String,
        to: String,
    },
    Delete {
        path: String,
    },
    Compile {
        revision: u64,
    },
    ExportPdf {
        revision: u64,
    },
    PreviewPage {
        revision: u64,
        page: usize,
    },
    Jump {
        revision: u64,
        page: usize,
        x: f64,
        y: f64,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Response {
    Ready {
        package_roots: Vec<String>,
    },
    Compiled {
        revision: u64,
        duration_ms: u64,
        diagnostics: Vec<Diagnostic>,
        pages: Vec<PageSize>,
    },
    Exported {
        pdf_length: usize,
    },
    PreviewPage {
        revision: u64,
        page: usize,
        svg_length: usize,
    },
    CompileFailed {
        revision: u64,
        diagnostics: Vec<Diagnostic>,
    },
    Jump {
        revision: u64,
        target: Option<JumpTarget>,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageSize {
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub message: String,
    pub hints: Vec<String>,
    pub file: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub end_line: Option<usize>,
    pub end_column: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum JumpTarget {
    Source {
        file: String,
        line: usize,
        character: usize,
    },
    Position {
        page: usize,
        x: f64,
        y: f64,
    },
    Url {
        url: String,
    },
}
