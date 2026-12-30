use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{atomic::{AtomicUsize, Ordering}, Arc},
    thread,
};

pub(crate) struct TempDir(PathBuf);
impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self { Self(std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple()))) }
    pub(crate) fn to_path_buf(&self) -> PathBuf { self.0.clone() }
}
impl Deref for TempDir { type Target = Path; fn deref(&self) -> &Path { &self.0 } }
impl AsRef<Path> for TempDir { fn as_ref(&self) -> &Path { &self.0 } }
impl Drop for TempDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

pub(crate) fn mock_provider(url: impl Into<String>, model: &str) -> crate::model::ProviderConfig {
    crate::model::ProviderConfig {
        protocol: crate::model::Protocol::OpenAiCompat, url: url.into(), api_key: String::new(),
        model: model.into(), effort: None, context_window: None, pricing: crate::session::Pricing::default(), agy_skip_permissions: false,
    }
}

pub(crate) fn spawn_mock_http(handler: impl Fn(usize, Value) -> (u16, Value) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let step = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(handler);
    thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let (st, h) = (step.clone(), handler.clone());
            thread::spawn(move || {
                let mut r = BufReader::new(s.try_clone().unwrap());
                let (mut l, mut cl) = (String::new(), 0usize);
                while r.read_line(&mut l).unwrap_or(0) > 0 && !l.trim().is_empty() {
                    if let Some((k, v)) = l.trim().split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); }
                    }
                    l.clear();
                }
                let mut b = vec![0u8; cl];
                let _ = r.read_exact(&mut b);
                let n = st.fetch_add(1, Ordering::SeqCst);
                let (status, body) = h(n, serde_json::from_slice(&b).unwrap_or(Value::Null));
                let resp = serde_json::to_vec(&body).unwrap();
                let reason = if status == 200 { "OK" } else { "Bad Request" };
                let _ = s.write_all(format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp.len()).as_bytes());
                let _ = s.write_all(&resp);
            });
        }
    });
    format!("http://127.0.0.1:{port}/v1/chat/completions")
}
