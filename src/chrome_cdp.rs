use crate::session::{env_str, http_fast, now_ms, read_json, sanitize_session_id, write_json};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, net::{TcpListener, TcpStream, ToSocketAddrs}, path::{Path, PathBuf}, process::{Command, Stdio}, thread, time::{Duration, Instant}};
use tungstenite::Message;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeEndpoints { pub ws_url: String, pub http_url: String }
#[derive(Debug, Clone)]
pub struct ChromeLaunch { pub endpoints: ChromeEndpoints, pub profile_dir: PathBuf, pub pid: Option<u32> }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedBrowser {
    pub profile: String, pub profile_dir: PathBuf, #[serde(skip_serializing_if = "Option::is_none")] pub pid: Option<u32>,
    pub ws_url: String, pub http_url: String, pub started_at_ms: u64,
}

fn endpoint_alive(http_url: &str, ws_url: &str) -> bool {
    port_reachable(http_url) && fetch_http_cdp(http_url).is_none_or(|p| p.ws_url == ws_url)
}

// A stale port file may name a port another browser now owns; no HTTP reply is OK (WebSocket-only mode).
fn active_port_if_reachable(dir: &Path) -> Option<ChromeEndpoints> {
    from_devtools_active_port(dir).filter(|ep| endpoint_alive(&ep.http_url, &ep.ws_url))
}

fn endpoint_for_dir(state_dir: Option<&Path>, dir: &Path) -> Option<ChromeEndpoints> {
    active_port_if_reachable(dir).or_else(|| {
        read_json::<Vec<ManagedBrowser>>(&browsers_path(state_dir?))?.into_iter()
            .find(|b| b.profile_dir == dir && endpoint_alive(&b.http_url, &b.ws_url))
            .map(|b| ChromeEndpoints { ws_url: b.ws_url, http_url: b.http_url })
    })
}

pub fn discover(state_dir: Option<&Path>, explicit_cdp: Option<&str>, explicit_data_dir: Option<&Path>) -> Option<ChromeEndpoints> {
    if let Some(ep) = explicit_cdp.map(str::to_owned).or_else(|| env_str("YOHAKU_CHROME_CDP_URL")).and_then(|r| parse_cdp_url(&r)) { return Some(ep); }
    let data_dir = explicit_data_dir.map(Path::to_path_buf).or_else(|| env_str("YOHAKU_CHROME_DATA_DIR").map(PathBuf::from));
    let own = state_dir.map(|sd| sd.join("chrome-profile"));
    if let Some(ep) = data_dir.into_iter().chain(own).find_map(|d| endpoint_for_dir(state_dir, &d)) { return Some(ep); }
    default_browser_data_dirs_for(cfg!(target_os = "macos"), cfg!(target_os = "windows"), env_str("HOME").map(PathBuf::from).as_deref(), env_str("LOCALAPPDATA").map(PathBuf::from).as_deref())
        .into_iter()
        .find_map(|d| active_port_if_reachable(&d))
        .or_else(|| probe_http_cdp("http://127.0.0.1:9222"))
}

pub fn launch_browser_with_profile(state_dir: &Path, profile: Option<&str>, port: u16, headless: bool, initial_url: Option<&str>) -> Result<ChromeLaunch> {
    let profile_dir = resolve_profile_dir(state_dir, profile);
    fs::create_dir_all(&profile_dir)?;
    if let Some(ep) = endpoint_for_dir(Some(state_dir), &profile_dir)
        .or_else(|| (profile.is_none() && port > 0).then(|| probe_http_cdp(&format!("http://127.0.0.1:{port}"))).flatten())
    {
        if let Some(url) = initial_url {
            let enc: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
            let _ = http_fast().put(format!("{}/json/new?{enc}", ep.http_url.trim_end_matches('/'))).send();
        }
        return Ok(ChromeLaunch { endpoints: ep, profile_dir, pid: None });
    }
    let actual_port = if port == 0 { pick_free_port()? } else { port };
    let http_base = format!("http://127.0.0.1:{actual_port}");
    anyhow::ensure!(!port_reachable(&http_base), "CDP port {actual_port} is already in use by another process; pass --port 0 for an isolated port");
    let chrome_bin = find_chrome_binary()?;
    let mut cmd = Command::new(&chrome_bin);
    cmd.args([&format!("--remote-debugging-port={actual_port}"), "--remote-debugging-address=127.0.0.1", &format!("--user-data-dir={}", profile_dir.display()), "--no-first-run", "--no-default-browser-check"]);
    #[cfg(unix)]
    let is_root = unsafe { libc::geteuid() == 0 };
    #[cfg(not(unix))]
    let is_root = false;
    cmd.args(extra_chrome_args(cfg!(target_os = "linux"), headless, env_str("DISPLAY").is_some() || env_str("WAYLAND_DISPLAY").is_some(), is_root));
    cmd.arg(initial_url.unwrap_or("about:blank")).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    unsafe { use std::os::unix::process::CommandExt; cmd.pre_exec(|| { libc::setsid(); Ok(()) }); }
    #[cfg(windows)]
    { use std::os::windows::process::CommandExt; cmd.creation_flags(0x0000_0008 | 0x0000_0200); }
    let pid = Some(cmd.spawn().with_context(|| format!("launch Chrome at {}", chrome_bin.display()))?.id());
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(ep) = probe_http_cdp(&http_base).or_else(|| active_port_if_reachable(&profile_dir)) {
            let label = profile.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("default").to_owned();
            let _ = record_managed_browser(state_dir, ManagedBrowser { profile: label, profile_dir: profile_dir.clone(), pid, ws_url: ep.ws_url.clone(), http_url: ep.http_url.clone(), started_at_ms: now_ms() });
            return Ok(ChromeLaunch { endpoints: ep, profile_dir, pid });
        }
        thread::sleep(Duration::from_millis(80));
    }
    bail!("Chrome started but CDP did not become ready on {http_base}")
}

fn browsers_path(state_dir: &Path) -> PathBuf { state_dir.join("browsers.json") }
fn lock_browsers(state_dir: &Path) -> Result<crate::control::SessionLockGuard> {
    crate::control::acquire_flock(&state_dir.join("browsers.lock"), 5_000, "timed out waiting for browser registry lock")
}

pub fn list_cdp_pages(http_base: &str) -> Result<Vec<Value>> {
    let pages: Vec<Value> = http_fast().get(format!("{}/json/list", http_base.trim_end_matches('/'))).send().context("query Chrome CDP /json/list")?.json()?;
    Ok(pages.into_iter().filter(|p| p["type"].as_str() == Some("page")).collect())
}

fn record_managed_browser(state_dir: &Path, entry: ManagedBrowser) -> Result<()> {
    let _g = lock_browsers(state_dir)?;
    let mut list: Vec<ManagedBrowser> = read_json(&browsers_path(state_dir)).unwrap_or_default();
    list.retain(|b| b.profile != entry.profile && b.profile_dir != entry.profile_dir && b.http_url != entry.http_url);
    list.push(entry);
    write_json(&browsers_path(state_dir), &list, true)
}

pub fn list_managed_browsers(state_dir: &Path) -> Vec<ManagedBrowser> {
    match lock_browsers(state_dir) { Ok(_g) => list_managed_browsers_unlocked(state_dir), Err(_) => read_json(&browsers_path(state_dir)).unwrap_or_default() }
}

fn list_managed_browsers_unlocked(state_dir: &Path) -> Vec<ManagedBrowser> {
    let raw: Vec<ManagedBrowser> = read_json(&browsers_path(state_dir)).unwrap_or_default();
    let live: Vec<ManagedBrowser> = raw.iter().filter(|b| endpoint_alive(&b.http_url, &b.ws_url)).cloned().collect();
    if live.len() != raw.len() { let _ = write_json(&browsers_path(state_dir), &live, true); }
    live
}

pub fn list_tabs(state_dir: &Path, profile: Option<&str>) -> Result<Vec<Value>> {
    let ep = if let Some(prof) = profile.map(str::trim).filter(|s| !s.is_empty()) {
        list_managed_browsers(state_dir).into_iter().find(|b| b.profile == prof)
            .map(|b| ChromeEndpoints { ws_url: b.ws_url, http_url: b.http_url })
            .or_else(|| active_port_if_reachable(&resolve_profile_dir(state_dir, Some(prof))))
            .with_context(|| format!("no running browser found for profile '{prof}'"))?
    } else { discover(Some(state_dir), None, None).context("no active Chrome CDP endpoint found")? };
    Ok(list_cdp_pages(&ep.http_url)?.into_iter().map(|t| json!({"id": t["id"], "title": t["title"], "url": t["url"]})).collect())
}

pub fn stop_managed_browsers(state_dir: &Path, profile: Option<&str>, all: bool) -> Result<Vec<String>> {
    let _g = lock_browsers(state_dir)?;
    let (mut stopped, mut kept) = (Vec::new(), Vec::new());
    for b in list_managed_browsers_unlocked(state_dir) {
        if (all || profile.is_some_and(|p| b.profile == p || b.profile_dir.to_string_lossy() == p)) && close_cdp_browser(&b.ws_url).is_ok() { stopped.push(b.profile); }
        else { kept.push(b); }
    }
    let _ = write_json(&browsers_path(state_dir), &kept, true);
    Ok(stopped)
}

fn close_cdp_browser(ws_url: &str) -> Result<()> {
    let (mut ws, _) = tungstenite::connect(ws_url).with_context(|| format!("connect CDP {ws_url}"))?;
    ws.send(Message::Text(json!({"id": 1, "method": "Browser.close", "params": {}}).to_string().into()))?;
    let _ = ws.close(None);
    Ok(())
}

fn extra_chrome_args(is_linux: bool, headless: bool, has_display: bool, is_root: bool) -> Vec<&'static str> {
    let mut args = Vec::new();
    if is_linux { args.push("--disable-dev-shm-usage"); }
    if headless || (is_linux && !has_display) { args.push("--headless=new"); }
    if is_linux && is_root { args.push("--no-sandbox"); }
    args
}

pub fn pick_free_port() -> Result<u16> { Ok(TcpListener::bind(("127.0.0.1", 0)).context("reserve localhost port")?.local_addr()?.port()) }

pub fn resolve_profile_dir(state_dir: &Path, profile: Option<&str>) -> PathBuf {
    match profile.map(str::trim).filter(|s| !s.is_empty()) {
        None => state_dir.join("chrome-profile"),
        Some(raw) if raw.contains('/') || raw.contains('\\') || raw.starts_with('.') => PathBuf::from(raw),
        Some(raw) => state_dir.join("chrome-profiles").join(sanitize_session_id(raw)),
    }
}

pub fn find_chrome_binary() -> Result<PathBuf> {
    if let Some(p) = env_str("YOHAKU_CHROME_BIN").map(PathBuf::from).filter(|p| p.is_file()) { return Ok(p); }
    let list: Vec<PathBuf> = if cfg!(target_os = "macos") {
        ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/Applications/Chromium.app/Contents/MacOS/Chromium", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser", "/Applications/Comet.app/Contents/MacOS/Comet", "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"].into_iter().map(PathBuf::from).collect()
    } else if cfg!(target_os = "windows") {
        let mut v: Vec<PathBuf> = [r"C:\Program Files\Google\Chrome\Application\chrome.exe", r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe", r"C:\Program Files\Microsoft\Edge\Application\msedge.exe", r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"].into_iter().map(PathBuf::from).collect();
        if let Some(l) = env_str("LOCALAPPDATA") { v.extend([PathBuf::from(&l).join(r"Google\Chrome\Application\chrome.exe"), PathBuf::from(&l).join(r"BraveSoftware\Brave-Browser\Application\brave.exe")]); }
        v
    } else {
        ["/usr/bin/google-chrome", "/usr/bin/google-chrome-stable", "/usr/bin/chromium", "/usr/bin/chromium-browser", "/snap/bin/chromium", "/usr/bin/brave-browser"].into_iter().map(PathBuf::from).collect()
    };
    list.into_iter().find(|p| p.is_file()).context("No Chrome/Chromium binary found (set YOHAKU_CHROME_BIN)")
}

fn fetch_http_cdp(http_base: &str) -> Option<ChromeEndpoints> {
    let base = http_base.trim_end_matches('/');
    let payload: Value = http_fast().get(format!("{base}/json/version")).send().ok()?.json().ok()?;
    Some(ChromeEndpoints { ws_url: payload["webSocketDebuggerUrl"].as_str()?.to_owned(), http_url: base.to_owned() })
}

pub fn probe_http_cdp(http_base: &str) -> Option<ChromeEndpoints> {
    port_reachable(http_base).then(|| fetch_http_cdp(http_base)).flatten()
}

pub fn from_devtools_active_port(dir: &Path) -> Option<ChromeEndpoints> {
    let raw = fs::read_to_string(dir.join("DevToolsActivePort")).ok()?;
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let (port, path) = (lines.next()?.parse::<u16>().ok().filter(|&p| p > 0)?, lines.next().filter(|p| p.starts_with('/'))?);
    Some(ChromeEndpoints { ws_url: format!("ws://127.0.0.1:{port}{path}"), http_url: format!("http://127.0.0.1:{port}") })
}

pub fn parse_cdp_url(raw: &str) -> Option<ChromeEndpoints> {
    let trimmed = raw.trim();
    let url = Url::parse(trimmed).ok()?;
    let (host, port) = (url.host_str()?, url.port_or_known_default()?);
    let (http_s, ws_s) = match url.scheme() { "ws" | "http" => ("http", "ws"), "wss" | "https" => ("https", "wss"), _ => return None };
    let ws_url = if url.scheme().starts_with("ws") { trimmed.to_owned() } else { format!("{ws_s}://{host}:{port}") };
    Some(ChromeEndpoints { ws_url, http_url: format!("{http_s}://{host}:{port}") })
}

fn port_reachable(http_url: &str) -> bool {
    let Ok(url) = Url::parse(http_url) else { return false };
    let (Some(h), Some(p)) = (url.host_str(), url.port_or_known_default()) else { return false };
    (h, p).to_socket_addrs().ok().and_then(|mut a| a.next()).is_some_and(|a| TcpStream::connect_timeout(&a, Duration::from_millis(120)).is_ok())
}

fn default_browser_data_dirs_for(is_macos: bool, is_windows: bool, home: Option<&Path>, local_appdata: Option<&Path>) -> Vec<PathBuf> {
    if is_windows { return local_appdata.map(|l| ["Google/Chrome/User Data", "Microsoft/Edge/User Data", "BraveSoftware/Brave-Browser/User Data"].iter().map(|p| l.join(p)).collect()).unwrap_or_default(); }
    let Some(home) = home else { return Vec::new() };
    let (base, list): (PathBuf, &[&str]) = if is_macos { (home.join("Library/Application Support"), &["Google/Chrome", "Google/Chrome Canary", "Chromium", "Comet", "Microsoft Edge", "BraveSoftware/Brave-Browser", "Arc/User Data"]) } else { (home.join(".config"), &["google-chrome", "chromium", "BraveSoftware/Brave-Browser"]) };
    list.iter().map(|p| base.join(p)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_devtools_active_port() {
        let dir = crate::test_util::TempDir::new("yh-cdp");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("DevToolsActivePort"), "9222\n/devtools/browser/12345678\n").unwrap();
        let ep = from_devtools_active_port(&dir).unwrap();
        assert_eq!(ep.ws_url, "ws://127.0.0.1:9222/devtools/browser/12345678");
        assert_eq!(ep.http_url, "http://127.0.0.1:9222");
    }

    #[test]
    fn parses_explicit_cdp_urls() {
        let ep = parse_cdp_url("http://127.0.0.1:9222").unwrap();
        assert_eq!((ep.http_url.as_str(), ep.ws_url.as_str()), ("http://127.0.0.1:9222", "ws://127.0.0.1:9222"));
    }

    #[test]
    fn discovers_windows_browser_dirs_without_home_env() {
        let dirs = default_browser_data_dirs_for(false, true, None, Some(Path::new(r"C:\Users\Ada\AppData\Local")));
        assert_eq!(dirs.len(), 3);
        assert!(dirs.iter().any(|p| p.to_string_lossy().contains("Google/Chrome/User Data")));
        assert!(dirs.iter().any(|p| p.to_string_lossy().contains("Microsoft/Edge/User Data")));
    }

    #[test]
    fn picks_free_port_and_isolates_named_profiles() {
        assert!(pick_free_port().unwrap() > 0);
        let s = Path::new("/tmp/yh-state");
        assert_eq!(resolve_profile_dir(s, None), PathBuf::from("/tmp/yh-state/chrome-profile"));
        assert_eq!(resolve_profile_dir(s, Some("worker 1")), PathBuf::from("/tmp/yh-state/chrome-profiles/worker_1"));
        assert_eq!(resolve_profile_dir(s, Some("/tmp/custom-prof")), PathBuf::from("/tmp/custom-prof"));
    }

    #[test]
    fn linux_chrome_args_auto_headless_and_sandbox() {
        assert_eq!(extra_chrome_args(true, false, false, false), vec!["--disable-dev-shm-usage", "--headless=new"]);
        assert_eq!(extra_chrome_args(true, false, true, false), vec!["--disable-dev-shm-usage"]);
        assert_eq!(extra_chrome_args(true, false, false, true), vec!["--disable-dev-shm-usage", "--headless=new", "--no-sandbox"]);
        assert!(extra_chrome_args(false, false, false, false).is_empty());
        assert_eq!(extra_chrome_args(false, true, false, false), vec!["--headless=new"]);
    }

    #[test]
    fn managed_browser_registry_lists_tabs_and_closes_via_cdp() {
        use std::io::{BufRead, BufReader, Write};
        let ws_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let ws_port = ws_l.local_addr().unwrap().port();
        let ws_h = thread::spawn(move || {
            let Ok((st, _)) = ws_l.accept() else { return false };
            let _ = st.set_read_timeout(Some(Duration::from_secs(2)));
            let Ok(mut ws) = tungstenite::accept(st) else { return false };
            matches!(ws.read(), Ok(Message::Text(txt)) if txt.contains("Browser.close"))
        });
        let http_l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let http_port = http_l.local_addr().unwrap().port();
        let ws_url = format!("ws://127.0.0.1:{ws_port}/devtools/browser/test");
        let ws2 = ws_url.clone();
        thread::spawn(move || for mut st in http_l.incoming().flatten() {
            let mut r = BufReader::new(st.try_clone().unwrap());
            let mut first = String::new();
            let _ = r.read_line(&mut first);
            let body = if first.contains("/json/version") {
                json!({"webSocketDebuggerUrl": ws2}).to_string()
            } else {
                json!([{"id": "t1", "type": "page", "title": "Home", "url": "https://example.com"}]).to_string()
            };
            let _ = st.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
        });

        let dir = crate::test_util::TempDir::new("yh-breg");
        fs::create_dir_all(&dir).unwrap();
        record_managed_browser(&dir, ManagedBrowser {
            profile: "default".into(), profile_dir: dir.join("chrome-profile"), pid: Some(12345),
            ws_url: ws_url.clone(), http_url: format!("http://127.0.0.1:{http_port}"), started_at_ms: now_ms(),
        }).unwrap();
        // Live managed browsers are found via browsers.json without DevToolsActivePort (not via discover(): it reads env).
        let found = endpoint_for_dir(Some(&dir), &dir.join("chrome-profile")).unwrap();
        assert_eq!(found.ws_url, ws_url);
        let reused = launch_browser_with_profile(&dir, None, 9222, false, None).unwrap();
        assert_eq!(reused.endpoints.ws_url, ws_url);
        // Stale DevToolsActivePort whose ws_url disagrees with the live CDP server on that port must be rejected.
        fs::create_dir_all(dir.join("stale")).unwrap();
        fs::write(dir.join("stale/DevToolsActivePort"), format!("{http_port}\n/devtools/browser/other\n")).unwrap();
        assert!(active_port_if_reachable(&dir.join("stale")).is_none());

        record_managed_browser(&dir, ManagedBrowser {
            profile: "research".into(), profile_dir: dir.join("p"), pid: Some(12345),
            ws_url, http_url: format!("http://127.0.0.1:{http_port}"), started_at_ms: now_ms(),
        }).unwrap();
        assert_eq!(list_managed_browsers(&dir).len(), 1);
        let tabs = list_tabs(&dir, Some("research")).unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0]["title"], "Home");
        let stopped = stop_managed_browsers(&dir, Some("research"), false).unwrap();
        assert_eq!(stopped, vec!["research"]);
        assert!(ws_h.join().unwrap());
    }
}
