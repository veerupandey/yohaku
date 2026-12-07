use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use serde_json::Value;
use std::{
    fs,
    net::{TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeEndpoints {
    pub ws_url: String,
    pub http_url: String,
}

/// Discover a live signed-in Chrome CDP endpoint without any single-tab wrapper.
/// Priority:
/// 1. Explicit URL (`explicit_cdp` or `YOHAKU_CHROME_CDP_URL`)
/// 2. Explicit Chrome data dir (`explicit_data_dir` or `YOHAKU_CHROME_DATA_DIR`)
/// 3. Dedicated persistent Yohaku Chrome profile (`<state_dir>/chrome-profile/DevToolsActivePort`)
/// 4. Personal Chrome / Chromium / Brave / Arc user data dirs (`DevToolsActivePort`)
/// 5. Local port 9222 (`http://127.0.0.1:9222/json/version`) if reachable
pub fn discover(
    state_dir: Option<&Path>,
    explicit_cdp: Option<&str>,
    explicit_data_dir: Option<&Path>,
) -> Option<ChromeEndpoints> {
    if let Some(raw) = explicit_cdp
        .map(str::to_owned)
        .or_else(|| env_non_empty("YOHAKU_CHROME_CDP_URL"))
    {
        if let Some(ep) = parse_cdp_url(&raw) {
            return Some(ep);
        }
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = explicit_data_dir {
        dirs.push(d.to_path_buf());
    }
    if let Some(env_dir) = env_non_empty("YOHAKU_CHROME_DATA_DIR") {
        dirs.push(PathBuf::from(env_dir));
    }
    if let Some(state) = state_dir {
        dirs.push(state.join("chrome-profile"));
    }
    if let Some(home) = env_non_empty("HOME") {
        let home = PathBuf::from(home);
        #[cfg(target_os = "macos")]
        {
            let app_support = home.join("Library/Application Support");
            dirs.push(app_support.join("Google/Chrome"));
            dirs.push(app_support.join("Google/Chrome Canary"));
            dirs.push(app_support.join("Chromium"));
            dirs.push(app_support.join("BraveSoftware/Brave-Browser"));
            dirs.push(app_support.join("Arc/User Data"));
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(local) = env_non_empty("LOCALAPPDATA") {
                let local = PathBuf::from(local);
                dirs.push(local.join("Google/Chrome/User Data"));
                dirs.push(local.join("Microsoft/Edge/User Data"));
                dirs.push(local.join("BraveSoftware/Brave-Browser/User Data"));
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let cfg = home.join(".config");
            dirs.push(cfg.join("google-chrome"));
            dirs.push(cfg.join("chromium"));
            dirs.push(cfg.join("BraveSoftware/Brave-Browser"));
        }
    }

    for dir in dirs {
        if let Some(ep) = from_devtools_active_port(&dir) {
            if port_reachable(&ep.http_url) {
                return Some(ep);
            }
        }
    }

    probe_http_cdp("http://127.0.0.1:9222")
}

/// Launch (or reuse) the dedicated persistent Yohaku Chrome profile with CDP enabled.
pub fn launch_browser(
    state_dir: &Path,
    port: u16,
    headless: bool,
    initial_url: Option<&str>,
) -> Result<ChromeEndpoints> {
    let profile_dir = state_dir.join("chrome-profile");
    fs::create_dir_all(&profile_dir)?;

    let http_base = format!("http://127.0.0.1:{port}");
    if let Some(existing) = from_devtools_active_port(&profile_dir)
        .filter(|ep| port_reachable(&ep.http_url))
        .or_else(|| probe_http_cdp(&http_base))
    {
        if let Some(url) = initial_url {
            let _ = open_tab_http(&existing.http_url, url);
        }
        return Ok(existing);
    }

    let chrome_bin = find_chrome_binary()?;
    let mut cmd = Command::new(&chrome_bin);
    cmd.arg(format!("--remote-debugging-port={port}"))
        .arg("--remote-debugging-address=127.0.0.1")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check");
    if headless {
        cmd.arg("--headless=new");
    }
    cmd.arg(initial_url.unwrap_or("about:blank"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    cmd.spawn()
        .with_context(|| format!("launch Chrome at {}", chrome_bin.display()))?;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(ep) = probe_http_cdp(&http_base) {
            return Ok(ep);
        }
        if let Some(ep) = from_devtools_active_port(&profile_dir) {
            if port_reachable(&ep.http_url) {
                return Ok(ep);
            }
        }
        thread::sleep(Duration::from_millis(150));
    }

    bail!("Chrome started but CDP did not become ready on {http_base}")
}

fn open_tab_http(http_base: &str, url: &str) -> Result<()> {
    let client = Client::builder().timeout(Duration::from_secs(3)).build()?;
    let encoded: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
    let _ = client
        .put(format!("{}/json/new?{encoded}", http_base.trim_end_matches('/')))
        .send()?;
    Ok(())
}

pub fn find_chrome_binary() -> Result<PathBuf> {
    if let Some(explicit) = env_non_empty("YOHAKU_CHROME_BIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Ok(p);
        }
    }
    let candidates: Vec<PathBuf> = if cfg!(target_os = "macos") {
        vec![
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into(),
            "/Applications/Chromium.app/Contents/MacOS/Chromium".into(),
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser".into(),
        ]
    } else if cfg!(target_os = "windows") {
        let mut v = vec![
            PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        ];
        if let Some(local) = env_non_empty("LOCALAPPDATA") {
            v.push(PathBuf::from(&local).join(r"Google\Chrome\Application\chrome.exe"));
            v.push(PathBuf::from(&local).join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
        }
        v
    } else {
        vec![
            "/usr/bin/google-chrome".into(),
            "/usr/bin/google-chrome-stable".into(),
            "/usr/bin/chromium".into(),
            "/usr/bin/chromium-browser".into(),
            "/usr/bin/brave-browser".into(),
        ]
    };
    for p in candidates {
        if p.is_file() {
            return Ok(p);
        }
    }
    bail!("No Chrome/Chromium binary found (set YOHAKU_CHROME_BIN to override)")
}

pub fn probe_http_cdp(http_base: &str) -> Option<ChromeEndpoints> {
    if !port_reachable(http_base) {
        return None;
    }
    let client = Client::builder()
        .timeout(Duration::from_millis(400))
        .build()
        .ok()?;
    let url = format!("{}/json/version", http_base.trim_end_matches('/'));
    let payload: Value = client.get(&url).send().ok()?.json().ok()?;
    let ws = payload["webSocketDebuggerUrl"].as_str()?;
    Some(ChromeEndpoints {
        ws_url: ws.to_owned(),
        http_url: http_base.trim_end_matches('/').to_owned(),
    })
}

pub fn from_devtools_active_port(dir: &Path) -> Option<ChromeEndpoints> {
    let raw = fs::read_to_string(dir.join("DevToolsActivePort")).ok()?;
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let port: u16 = lines.next()?.parse().ok()?;
    if port == 0 {
        return None;
    }
    let path = lines.next()?;
    if !path.starts_with('/') {
        return None;
    }
    Some(ChromeEndpoints {
        ws_url: format!("ws://127.0.0.1:{port}{path}"),
        http_url: format!("http://127.0.0.1:{port}"),
    })
}

pub fn parse_cdp_url(raw: &str) -> Option<ChromeEndpoints> {
    let trimmed = raw.trim();
    let url = Url::parse(trimmed).ok()?;
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    match url.scheme() {
        "ws" | "wss" => {
            let http_scheme = if url.scheme() == "wss" { "https" } else { "http" };
            Some(ChromeEndpoints {
                ws_url: trimmed.to_owned(),
                http_url: format!("{http_scheme}://{host}:{port}"),
            })
        }
        "http" | "https" => {
            let ws_scheme = if url.scheme() == "https" { "wss" } else { "ws" };
            let base = format!("{}://{host}:{port}", url.scheme());
            Some(ChromeEndpoints {
                ws_url: format!("{ws_scheme}://{host}:{port}"),
                http_url: base,
            })
        }
        _ => None,
    }
}

fn port_reachable(http_url: &str) -> bool {
    let Ok(url) = Url::parse(http_url) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let Some(port) = url.port_or_known_default() else {
        return false;
    };
    let Ok(mut addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    addrs
        .next()
        .is_some_and(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok())
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_devtools_active_port() {
        let dir = std::env::temp_dir().join(format!("yh-cdp-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("DevToolsActivePort"),
            "9222\n/devtools/browser/12345678-1234-1234-1234-1234567890ab\n",
        )
        .unwrap();
        let ep = from_devtools_active_port(&dir).unwrap();
        assert_eq!(
            ep.ws_url,
            "ws://127.0.0.1:9222/devtools/browser/12345678-1234-1234-1234-1234567890ab"
        );
        assert_eq!(ep.http_url, "http://127.0.0.1:9222");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_explicit_cdp_urls() {
        let ep = parse_cdp_url("http://127.0.0.1:9222").unwrap();
        assert_eq!(ep.http_url, "http://127.0.0.1:9222");
        assert_eq!(ep.ws_url, "ws://127.0.0.1:9222");
    }
}
