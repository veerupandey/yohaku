use crate::session::{env_str, http_fast, sanitize_session_id};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::{
    fs,
    net::{TcpListener, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromeEndpoints { pub ws_url: String, pub http_url: String }
#[derive(Debug, Clone)]
pub struct ChromeLaunch { pub endpoints: ChromeEndpoints, pub profile_dir: PathBuf, pub pid: Option<u32> }

pub fn discover(state_dir: Option<&Path>, explicit_cdp: Option<&str>, explicit_data_dir: Option<&Path>) -> Option<ChromeEndpoints> {
    if let Some(ep) = explicit_cdp.map(str::to_owned).or_else(|| env_str("YOHAKU_CHROME_CDP_URL")).and_then(|r| parse_cdp_url(&r)) { return Some(ep); }
    let dirs: Vec<PathBuf> = explicit_data_dir.map(Path::to_path_buf).into_iter()
        .chain(env_str("YOHAKU_CHROME_DATA_DIR").map(PathBuf::from))
        .chain(state_dir.map(|s| s.join("chrome-profile")))
        .chain(default_browser_data_dirs_for(cfg!(target_os = "macos"), cfg!(target_os = "windows"), env_str("HOME").map(PathBuf::from).as_deref(), env_str("LOCALAPPDATA").map(PathBuf::from).as_deref()))
        .collect();
    dirs.into_iter().find_map(|d| from_devtools_active_port(&d).filter(|ep| port_reachable(&ep.http_url))).or_else(|| probe_http_cdp("http://127.0.0.1:9222"))
}

pub fn launch_browser(state_dir: &Path, port: u16, headless: bool, initial_url: Option<&str>) -> Result<ChromeEndpoints> {
    Ok(launch_browser_with_profile(state_dir, None, port, headless, initial_url)?.endpoints)
}

pub fn launch_browser_with_profile(state_dir: &Path, profile: Option<&str>, port: u16, headless: bool, initial_url: Option<&str>) -> Result<ChromeLaunch> {
    let profile_dir = resolve_profile_dir(state_dir, profile);
    fs::create_dir_all(&profile_dir)?;
    if let Some(ep) = from_devtools_active_port(&profile_dir).filter(|ep| port_reachable(&ep.http_url)).or_else(|| (profile.is_none() && port > 0).then(|| probe_http_cdp(&format!("http://127.0.0.1:{port}"))).flatten()) {
        if let Some(url) = initial_url {
            let enc: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
            let _ = http_fast().put(format!("{}/json/new?{enc}", ep.http_url.trim_end_matches('/'))).send();
        }
        return Ok(ChromeLaunch { endpoints: ep, profile_dir, pid: None });
    }
    let actual_port = if port == 0 { pick_free_port()? } else { port };
    let (http_base, chrome_bin) = (format!("http://127.0.0.1:{actual_port}"), find_chrome_binary()?);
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
        if let Some(ep) = probe_http_cdp(&http_base).or_else(|| from_devtools_active_port(&profile_dir).filter(|e| port_reachable(&e.http_url))) { return Ok(ChromeLaunch { endpoints: ep, profile_dir, pid }); }
        thread::sleep(Duration::from_millis(80));
    }
    bail!("Chrome started but CDP did not become ready on {http_base}")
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
        ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/Applications/Chromium.app/Contents/MacOS/Chromium", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"].into_iter().map(PathBuf::from).collect()
    } else if cfg!(target_os = "windows") {
        let mut v: Vec<PathBuf> = [r"C:\Program Files\Google\Chrome\Application\chrome.exe", r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe", r"C:\Program Files\Microsoft\Edge\Application\msedge.exe", r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"].into_iter().map(PathBuf::from).collect();
        if let Some(l) = env_str("LOCALAPPDATA") { v.extend([PathBuf::from(&l).join(r"Google\Chrome\Application\chrome.exe"), PathBuf::from(&l).join(r"BraveSoftware\Brave-Browser\Application\brave.exe")]); }
        v
    } else {
        ["/usr/bin/google-chrome", "/usr/bin/google-chrome-stable", "/usr/bin/chromium", "/usr/bin/chromium-browser", "/snap/bin/chromium", "/usr/bin/brave-browser"].into_iter().map(PathBuf::from).collect()
    };
    list.into_iter().find(|p| p.is_file()).context("No Chrome/Chromium binary found (set YOHAKU_CHROME_BIN)")
}

pub fn probe_http_cdp(http_base: &str) -> Option<ChromeEndpoints> {
    if !port_reachable(http_base) { return None; }
    let base = http_base.trim_end_matches('/');
    let payload: Value = http_fast().get(format!("{base}/json/version")).send().ok()?.json().ok()?;
    Some(ChromeEndpoints { ws_url: payload["webSocketDebuggerUrl"].as_str()?.to_owned(), http_url: base.to_owned() })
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
    match url.scheme() {
        "ws" | "wss" => Some(ChromeEndpoints { ws_url: trimmed.to_owned(), http_url: format!("{}://{host}:{port}", if url.scheme() == "wss" { "https" } else { "http" }) }),
        "http" | "https" => Some(ChromeEndpoints { ws_url: format!("{}://{host}:{port}", if url.scheme() == "https" { "wss" } else { "ws" }), http_url: format!("{}://{host}:{port}", url.scheme()) }),
        _ => None,
    }
}

fn port_reachable(http_url: &str) -> bool {
    let Ok(url) = Url::parse(http_url) else { return false };
    let (Some(h), Some(p)) = (url.host_str(), url.port_or_known_default()) else { return false };
    (h, p).to_socket_addrs().ok().and_then(|mut a| a.next()).is_some_and(|a| TcpStream::connect_timeout(&a, Duration::from_millis(120)).is_ok())
}

fn default_browser_data_dirs_for(is_macos: bool, is_windows: bool, home: Option<&Path>, local_appdata: Option<&Path>) -> Vec<PathBuf> {
    if is_windows { return local_appdata.map(|l| ["Google/Chrome/User Data", "Microsoft/Edge/User Data", "BraveSoftware/Brave-Browser/User Data"].iter().map(|p| l.join(p)).collect()).unwrap_or_default(); }
    let Some(home) = home else { return Vec::new() };
    let (base, list): (PathBuf, &[&str]) = if is_macos { (home.join("Library/Application Support"), &["Google/Chrome", "Google/Chrome Canary", "Chromium", "BraveSoftware/Brave-Browser", "Arc/User Data"]) } else { (home.join(".config"), &["google-chrome", "chromium", "BraveSoftware/Brave-Browser"]) };
    list.iter().map(|p| base.join(p)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_devtools_active_port() {
        let dir = std::env::temp_dir().join(format!("yh-cdp-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("DevToolsActivePort"), "9222\n/devtools/browser/12345678\n").unwrap();
        let ep = from_devtools_active_port(&dir).unwrap();
        assert_eq!(ep.ws_url, "ws://127.0.0.1:9222/devtools/browser/12345678");
        assert_eq!(ep.http_url, "http://127.0.0.1:9222");
        let _ = fs::remove_dir_all(&dir);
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
}
