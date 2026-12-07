use crate::{chrome_cdp, secrets};
use anyhow::{bail, ensure, Context, Result};
use std::{
    fs,
    io::{self, BufRead, Write},
    path::Path,
    process::{Command, Stdio},
};

pub fn run(state_dir: &Path, service: &str, port: u16) -> Result<()> {
    let skills_dir = state_dir.join("skills");
    fs::create_dir_all(&skills_dir)?;

    match service.to_ascii_lowercase().as_str() {
        "browser" => {
            let ep = chrome_cdp::launch_browser(state_dir, port, false, None)?;
            write_skill(
                &skills_dir.join("browser.md"),
                "# Signed-In Browser\n\
                 - Persistent Yohaku Chrome profile: `$YOHAKU_CHROME_PROFILE`.\n\
                 - When live, connect with Playwright `connect_over_cdp(os.environ['YOHAKU_CHROME_CDP_URL'])` (or `YOHAKU_CHROME_HTTP_URL`).\n\
                 - Keep background Chrome processes alive across user turns when waiting on verification codes or interactive handoffs.\n\
                 - For clean isolation, launch a separate headless/incognito Chromium with `--user-data-dir` inside `$YOHAKU_WORKSPACE`.\n",
            )?;
            println!("Browser ready at {} (profile: {})", ep.ws_url, state_dir.join("chrome-profile").display());
            println!("Sign into any accounts you want Yohaku to use (Gmail, LinkedIn, etc.).");
            println!("Saved playbook: {}", skills_dir.join("browser.md").display());
        }
        "linkedin" => {
            let ep = chrome_cdp::launch_browser(
                state_dir,
                port,
                false,
                Some("https://www.linkedin.com/login"),
            )?;
            write_skill(
                &skills_dir.join("linkedin.md"),
                "# LinkedIn\n\
                 - Connect to the signed-in Chrome CDP endpoint (`YOHAKU_CHROME_CDP_URL` / `YOHAKU_CHROME_HTTP_URL`) to access job postings, Easy Apply, and employer apply links.\n\
                 - If LinkedIn redirects to sign-in, run `yohaku handoff browser` in the background and send the 1-time link to the user so they can sign in with 2FA/passkey directly.\n\
                 - Never re-submit an application if LinkedIn or the employer portal shows an existing application on file.\n",
            )?;
            println!("Opened LinkedIn login in Yohaku Chrome ({}).", ep.http_url);
            println!("Sign in once in that window; cookies persist in {}.", state_dir.join("chrome-profile").display());
            println!("Saved playbook: {}", skills_dir.join("linkedin.md").display());
        }
        "gmail" => {
            println!("Connect Gmail via:");
            println!("  1) Gmail App Password (recommended — 200ms IMAP code/receipt lookup, no browser needed)");
            println!("  2) Signed-in Chrome browser (sign in at mail.google.com)");
            print!("Choose [1/2]: ");
            io::stdout().flush()?;
            let mut choice = String::new();
            io::stdin().lock().read_line(&mut choice)?;
            if choice.trim() == "2" {
                let ep = chrome_cdp::launch_browser(
                    state_dir,
                    port,
                    false,
                    Some("https://mail.google.com"),
                )?;
                write_skill(
                    &skills_dir.join("gmail.md"),
                    "# Gmail (Browser)\n\
                     - Open https://mail.google.com in the signed-in Chrome (`YOHAKU_CHROME_CDP_URL`) to read verification codes, check application receipts, or draft replies.\n",
                )?;
                println!("Opened Gmail in Yohaku Chrome ({}). Sign in once there.", ep.http_url);
            } else {
                print!("Gmail address: ");
                io::stdout().flush()?;
                let mut email = String::new();
                io::stdin().lock().read_line(&mut email)?;
                let email = email.trim();
                ensure!(!email.is_empty(), "email cannot be empty");
                let app_pass = read_hidden("Gmail App Password (from myaccount.google.com/apppasswords): ")?;
                secrets::set(state_dir, "GMAIL_EMAIL", email)?;
                secrets::set(state_dir, "GMAIL_APP_PASS", &app_pass)?;
                write_skill(
                    &skills_dir.join("gmail.md"),
                    "# Gmail (IMAP via Blind Secrets)\n\
                     - Credentials are injected as `YOHAKU_SECRET_GMAIL_EMAIL` and `YOHAKU_SECRET_GMAIL_APP_PASS` (never print them).\n\
                     - Use Python `imaplib.IMAP4_SSL('imap.gmail.com')` to search recent verification codes or job receipts quickly:\n\
                     ```python\n\
                     import imaplib, email, os\n\
                     m = imaplib.IMAP4_SSL('imap.gmail.com')\n\
                     m.login(os.environ['YOHAKU_SECRET_GMAIL_EMAIL'], os.environ['YOHAKU_SECRET_GMAIL_APP_PASS'])\n\
                     m.select('INBOX')\n\
                     _, ids = m.search(None, 'ALL')\n\
                     for num in ids[0].split()[-5:]:\n\
                         _, data = m.fetch(num, '(RFC822)')\n\
                         msg = email.message_from_bytes(data[0][1])\n\
                         print(msg['Date'], '|', msg['From'], '|', msg['Subject'])\n\
                     ```\n",
                )?;
                println!("Saved blind secrets YOHAKU_SECRET_GMAIL_EMAIL and YOHAKU_SECRET_GMAIL_APP_PASS.");
                println!("Saved playbook: {}", skills_dir.join("gmail.md").display());
            }
        }
        "1password" | "op" => {
            let status = Command::new("op")
                .arg("whoami")
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .context("run `op whoami` — install 1Password CLI first")?;
            ensure!(status.success(), "`op whoami` failed; sign into 1Password CLI first");
            write_skill(
                &skills_dir.join("1password.md"),
                "# 1Password (`op` CLI)\n\
                 - You can store 1Password references (`op://Vault/Item/field`) via `yohaku secret set <name>` so they resolve blindly into `YOHAKU_SECRET_<NAME>` with automatic output redaction.\n\
                 - Never echo raw secrets from `op read` to stdout; pass them directly inside Python/Playwright scripts.\n",
            )?;
            println!("1Password CLI verified. Saved playbook: {}", skills_dir.join("1password.md").display());
        }
        other => bail!("Unknown service '{other}'. Supported: browser, gmail, linkedin, 1password"),
    }

    Ok(())
}

pub fn read_hidden(prompt: &str) -> Result<String> {
    #[cfg(windows)]
    {
        print!("{prompt}");
        io::stdout().flush()?;
        let out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                "$s = Read-Host -AsSecureString; [Runtime.InteropServices.Marshal]::PtrToStringAuto([Runtime.InteropServices.Marshal]::SecureStringToBSTR($s))",
            ])
            .output()
            .context("read masked input on Windows")?;
        return Ok(String::from_utf8_lossy(&out.stdout)
            .trim_end_matches(&['\r', '\n'][..])
            .to_owned());
    }
    #[cfg(not(windows))]
    {
        print!("{prompt}");
        io::stdout().flush()?;
        let tty_guard = disable_echo();
        let mut input = String::new();
        let read_res = io::stdin().lock().read_line(&mut input);
        drop(tty_guard);
        println!();
        read_res?;
        Ok(input.trim_end_matches(&['\r', '\n'][..]).to_owned())
    }
}

#[cfg(unix)]
struct EchoGuard {
    orig: Option<libc::termios>,
}

#[cfg(unix)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        if let Some(orig) = self.orig {
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig);
            }
        }
    }
}

#[cfg(unix)]
fn disable_echo() -> EchoGuard {
    unsafe {
        let mut term: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut term) == 0 {
            let orig = term;
            term.c_lflag &= !libc::ECHO;
            let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &term);
            return EchoGuard { orig: Some(orig) };
        }
    }
    EchoGuard { orig: None }
}

fn write_skill(path: &Path, content: &str) -> Result<()> {
    fs::write(path, content).with_context(|| format!("write {}", path.display()))
}
