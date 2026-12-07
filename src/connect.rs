use crate::{chrome_cdp, secrets};
use anyhow::{bail, ensure, Context, Result};
use std::{fs, io::{self, BufRead, Write}, path::Path, process::{Command, Stdio}};

pub fn run(state_dir: &Path, service: &str, port: u16) -> Result<()> {
    let skills = state_dir.join("skills");
    fs::create_dir_all(&skills)?;
    match service.to_ascii_lowercase().as_str() {
        "browser" => {
            let ep = chrome_cdp::launch_browser(state_dir, port, false, None)?;
            fs::write(skills.join("browser.md"), "# Signed-In Browser\n- Persistent profile: `$YOHAKU_CHROME_PROFILE`; connect via `YOHAKU_CHROME_CDP_URL`.\n- Isolated parallel browsers: `yohaku browser --profile <name> --port 0 --headless --json`.\n")?;
            println!("Browser ready at {} (profile: {})", ep.ws_url, state_dir.join("chrome-profile").display());
        }
        "linkedin" => {
            let ep = chrome_cdp::launch_browser(state_dir, port, false, Some("https://www.linkedin.com/login"))?;
            fs::write(skills.join("linkedin.md"), "# LinkedIn\n- Use signed-in Chrome (`YOHAKU_CHROME_CDP_URL`). If redirected to login, run `yohaku handoff browser` and share the 1-time link.\n- Never re-submit if an application is already on file.\n")?;
            println!("Opened LinkedIn in Yohaku Chrome ({}). Sign in once there.", ep.http_url);
        }
        "gmail" => {
            println!("Connect Gmail via:\n  1) Gmail App Password (fast IMAP)\n  2) Signed-in Chrome (mail.google.com)");
            if prompt_line("Choose [1/2]: ")? == "2" {
                let ep = chrome_cdp::launch_browser(state_dir, port, false, Some("https://mail.google.com"))?;
                fs::write(skills.join("gmail.md"), "# Gmail (Browser)\n- Open https://mail.google.com in signed-in Chrome (`YOHAKU_CHROME_CDP_URL`).\n")?;
                println!("Opened Gmail in Yohaku Chrome ({}). Sign in once there.", ep.http_url);
            } else {
                let email = prompt_line("Gmail address: ")?;
                ensure!(!email.is_empty(), "email cannot be empty");
                let app_pass = read_hidden("Gmail App Password (myaccount.google.com/apppasswords): ")?;
                secrets::set(state_dir, "GMAIL_EMAIL", &email)?;
                secrets::set(state_dir, "GMAIL_APP_PASS", &app_pass)?;
                fs::write(skills.join("gmail.md"), "# Gmail (IMAP)\n- Injected as `YOHAKU_SECRET_GMAIL_EMAIL` and `YOHAKU_SECRET_GMAIL_APP_PASS`; read via Python `imaplib.IMAP4_SSL('imap.gmail.com')`.\n")?;
                println!("Saved blind secrets YOHAKU_SECRET_GMAIL_EMAIL and YOHAKU_SECRET_GMAIL_APP_PASS.");
            }
        }
        "1password" | "op" => {
            ensure!(Command::new("op").arg("whoami").stdout(Stdio::inherit()).stderr(Stdio::inherit()).status().context("install 1Password CLI (`op`) first")?.success(), "`op whoami` failed");
            fs::write(skills.join("1password.md"), "# 1Password\n- Store `op://Vault/Item/field` via `yohaku secret set <name>` for blind resolution with auto-redaction.\n")?;
            println!("1Password CLI verified.");
        }
        other => bail!("Unknown service '{other}'. Supported: browser, gmail, linkedin, 1password"),
    }
    Ok(())
}

fn prompt_line(label: &str) -> Result<String> {
    print!("{label}");
    io::stdout().flush()?;
    let mut s = String::new();
    io::stdin().lock().read_line(&mut s)?;
    Ok(s.trim().to_owned())
}

pub fn read_hidden(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    #[cfg(windows)]
    {
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "$s = Read-Host -AsSecureString; [Runtime.InteropServices.Marshal]::PtrToStringAuto([Runtime.InteropServices.Marshal]::SecureStringToBSTR($s))"])
            .output().context("read masked input")?;
        return Ok(String::from_utf8_lossy(&out.stdout).trim_end_matches(&['\r', '\n'][..]).to_owned());
    }
    #[cfg(not(windows))]
    {
        struct EchoGuard(Option<libc::termios>);
        impl Drop for EchoGuard {
            fn drop(&mut self) {
                if let Some(orig) = self.0 { unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig) }; }
            }
        }
        let guard = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut t) == 0 {
                let orig = t;
                t.c_lflag &= !libc::ECHO;
                let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t);
                EchoGuard(Some(orig))
            } else { EchoGuard(None) }
        };
        let mut input = String::new();
        let res = io::stdin().lock().read_line(&mut input);
        drop(guard);
        println!();
        res?;
        Ok(input.trim_end_matches(&['\r', '\n'][..]).to_owned())
    }
}
