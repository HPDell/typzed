use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
};

use typzed_document::Document;
use typzed_protocol::{Request, Response, StreamFile};

pub enum EngineEvent {
    Response(Response, Option<Vec<u8>>),
    Disconnected(String),
}

pub struct EngineClient {
    child: Child,
    requests: mpsc::Sender<Request>,
}

impl EngineClient {
    pub fn spawn(
        document: Document,
    ) -> anyhow::Result<(Self, async_channel::Receiver<EngineEvent>)> {
        let executable = std::env::current_exe()?;
        let mut child = Command::new(executable)
            .arg("--engine")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("engine stdin");
        let stdout = child.stdout.take().expect("engine stdout");
        let (sender, receiver) = async_channel::unbounded();
        let (requests, queue) = mpsc::channel();
        let writer_events = sender.clone();
        std::thread::spawn(move || {
            if let Err(error) = write_requests(&mut stdin, document, queue) {
                let _ = writer_events.send_blocking(EngineEvent::Disconnected(error.to_string()));
            }
        });
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) => {
                        let _ = sender.send_blocking(EngineEvent::Disconnected(
                            "Typst 编译进程已退出".to_owned(),
                        ));
                        break;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let _ = sender.send_blocking(EngineEvent::Disconnected(error.to_string()));
                        break;
                    }
                }
                if line.iter().all(|byte| byte.is_ascii_whitespace()) {
                    continue;
                }
                let response = match serde_json::from_slice::<Response>(&line) {
                    Ok(response) => response,
                    Err(error) => {
                        let _ = sender.send_blocking(EngineEvent::Disconnected(format!(
                            "无法解析编译进程响应：{error}；前 80 字节：{:?}",
                            &line[..line.len().min(80)]
                        )));
                        break;
                    }
                };
                let length = match &response {
                    Response::Exported { pdf_length } => *pdf_length,
                    Response::PreviewPage { svg_length, .. } => *svg_length,
                    _ => 0,
                };
                let payload = if length > 0 {
                    let mut bytes = vec![0; length];
                    if let Err(error) = reader.read_exact(&mut bytes) {
                        let _ = sender.send_blocking(EngineEvent::Disconnected(format!(
                            "无法读取引擎数据：{error}"
                        )));
                        break;
                    }
                    Some(bytes)
                } else {
                    None
                };
                if sender
                    .send_blocking(EngineEvent::Response(response, payload))
                    .is_err()
                {
                    break;
                }
            }
        });
        Ok((Self { child, requests }, receiver))
    }

    pub fn send(&self, request: Request) -> anyhow::Result<()> {
        self.requests
            .send(request)
            .map_err(|_| anyhow::anyhow!("Typst 引擎已停止接收请求"))
    }
}

fn write_requests(
    stdin: &mut ChildStdin,
    document: Document,
    queue: mpsc::Receiver<Request>,
) -> anyhow::Result<()> {
    let files = document
        .files()
        .iter()
        .map(|(path, content)| StreamFile {
            path: path.clone(),
            text: content.as_text().is_some(),
            length: content.bytes().len(),
        })
        .collect();
    serde_json::to_writer(
        &mut *stdin,
        &Request::InitStream {
            files,
            main: Some(document.main_file().to_owned()),
            root: document.dependency_root().map(Into::into),
        },
    )?;
    stdin.write_all(b"\n")?;
    for content in document.files().values() {
        stdin.write_all(content.bytes())?;
    }
    stdin.flush()?;
    drop(document);
    for request in queue {
        serde_json::to_writer(&mut *stdin, &request)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
    }
    Ok(())
}

impl Drop for EngineClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
