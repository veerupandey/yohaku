//! Shared declarative slash-command registry and allocation-free pure-grammar classifier
//! for CLI REPL and Telegram (zero filesystem lookups, never auto-executes typos).

use serde_json::{json, Value};

pub const CLI: u8 = 1;
pub const TG: u8 = 2;
pub const BOTH: u8 = CLI | TG;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Surface<'a> { Cli, Telegram { bot_username: Option<&'a str> } }
impl Surface<'_> { fn mask(self) -> u8 { match self { Self::Cli => CLI, Self::Telegram { .. } => TG } } }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandSpec {
    pub id: Cmd, pub name: &'static str, pub aliases: &'static [&'static str], pub usage: &'static str,
    pub description: &'static str, pub group: &'static str, pub surfaces: u8,
    pub min_args: u8, pub max_args: u8, pub destructive: bool,
}

macro_rules! define_commands {
    ($( $id:ident $name:literal [$($al:literal),*] $surf:expr, $grp:literal, ($min:literal, $max:literal), $dest:expr, $usage:literal, $desc:literal );* $(;)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum Cmd { $( $id ),* }
        pub static COMMANDS: &[CommandSpec] = &[ $(
            CommandSpec { id: Cmd::$id, name: $name, aliases: &[$($al),*], usage: $usage, description: $desc, group: $grp, surfaces: $surf, min_args: $min, max_args: $max, destructive: $dest }
        ),* ];
    };
}

define_commands! {
    Help        "help"        []       BOTH, "Chat",    (0, 0),   false, "/help",                                        "Show available commands";
    Start       "start"       []       TG,   "Chat",    (0, 1),   false, "/start",                                       "Show connection status and commands";
    New         "new"         []       BOTH, "Chat",    (0, 1),   false, "/new [name]",                                  "Start and switch to a new session";
    Use         "use"         []       BOTH, "Chat",    (1, 1),   false, "/use <session>",                               "Switch to an existing session";
    Resume      "resume"      []       CLI,  "Chat",    (0, 1),   false, "/resume [n|query]",                            "List or resume a recent session";
    Sessions    "sessions"    []       BOTH, "Chat",    (0, 1),   false, "/sessions [filter]",                           "List recent sessions";
    Workspace   "workspace"   []       CLI,  "Chat",    (0, 255), false, "/workspace [dir]",                             "Show or switch project workspace";
    Status      "status"      []       CLI,  "Chat",    (0, 1),   false, "/status [session]",                            "Show active session or daemon status";
    Reset       "reset"       []       BOTH, "Chat",    (0, 0),   true,  "/reset",                                       "Clear current session history and memory";
    Stop        "stop"        []       BOTH, "Chat",    (0, 1),   true,  "/stop [session|all]",                          "Stop running turn(s)";
    Model       "model"       []       BOTH, "Model",   (0, 3),   false, "/model [profile|model|@effort|add|rm|default]","Show or switch active model/profile";
    Meter       "meter"       []       BOTH, "Model",   (0, 0),   false, "/meter",                                       "Show token and cost usage";
    Memory      "memory"      []       BOTH, "Memory",  (0, 0),   false, "/memory",                                      "Inspect global and session memory";
    Consolidate "consolidate" []       BOTH, "Memory",  (0, 1),   false, "/consolidate [session|all]",                   "Consolidate memory and skills";
    Skills      "skills"      []       BOTH, "Memory",  (0, 0),   false, "/skills",                                      "List learned skills";
    Telegram    "telegram"    []       CLI,  "Connect", (0, 1),   false, "/telegram [status|unpair]",                    "Connect or inspect Telegram bot";
    Cdp         "cdp"         []       BOTH, "Connect", (0, 0),   false, "/cdp",                                         "Check signed-in Chrome CDP endpoint";
    Handoff     "handoff"     []       BOTH, "Connect", (1, 2),   false, "/handoff <secret NAME | browser>",             "Create a one-time handoff link";
    Schedules   "schedules"   []       BOTH, "Tools",   (0, 0),   false, "/schedules",                                   "List scheduled tasks";
    Secrets     "secrets"     []       BOTH, "Tools",   (0, 0),   false, "/secrets",                                     "List stored blind secret names";
    Doctor      "doctor"      []       CLI,  "Tools",   (0, 0),   false, "/doctor",                                      "Run health and configuration checks";
    Image       "image"       []       CLI,  "Tools",   (1, 255), false, "/image <path>",                                "Attach an image to the next message";
    Compose     "compose"     []       CLI,  "Tools",   (0, 0),   false, "/compose",                                     "Compose prompt in $VISUAL / $EDITOR";
    Quit        "quit"        ["exit"] CLI,  "Exit",    (0, 0),   true,  "/quit",                                        "Exit CLI chat";
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParsedInput<'a> {
    Empty, Prompt(&'a str), Literal(&'a str),
    Command { id: Cmd, args: &'a str },
    Suggest { original: &'a str, spec: &'static CommandSpec },
    Usage(&'static CommandSpec), ForeignBot,
}

#[cfg(test)]
pub fn spec_for(id: Cmd) -> &'static CommandSpec { COMMANDS.iter().find(|s| s.id == id).expect("missing Cmd") }

pub fn lookup(name: &str, surface: Surface<'_>) -> Option<&'static CommandSpec> {
    let mask = surface.mask();
    COMMANDS.iter().find(|s| (s.surfaces & mask) != 0 && (s.name.eq_ignore_ascii_case(name) || s.aliases.iter().any(|a| a.eq_ignore_ascii_case(name))))
}

/// Zero-allocation stack Optimal String Alignment distance (ASCII case-insensitive) for bounded command names (<=32 bytes).
fn osa_ascii_ci(a: &[u8], b: &[u8]) -> usize {
    let (n, m) = (a.len(), b.len());
    if n == 0 || m == 0 { return n + m; }
    let (mut p2, mut p1, mut cur) = ([0u8; 33], [0u8; 33], [0u8; 33]);
    for (j, slot) in p1.iter_mut().enumerate().take(m + 1) { *slot = j as u8; }
    for i in 1..=n {
        cur[0] = i as u8;
        let ai = a[i - 1].to_ascii_lowercase();
        for j in 1..=m {
            let bj = b[j - 1].to_ascii_lowercase();
            let mut d = (p1[j] + 1).min(cur[j - 1] + 1).min(p1[j - 1] + u8::from(ai != bj));
            if i > 1 && j > 1 && ai == b[j - 2].to_ascii_lowercase() && a[i - 2].to_ascii_lowercase() == bj { d = d.min(p2[j - 2] + 1); }
            cur[j] = d;
        }
        p2 = p1; p1 = cur;
    }
    usize::from(p1[m])
}

fn looks_like_path_arg(args: &str) -> bool {
    args.starts_with(['/', '~', '.', '"', '\'']) || args.contains(['/', '\\'])
}

pub fn classify<'a>(input: &'a str, surface: Surface<'_>) -> ParsedInput<'a> {
    let trimmed = input.trim();
    if trimmed.is_empty() { return ParsedInput::Empty; }
    if !trimmed.starts_with('/') { return ParsedInput::Prompt(input); }
    if trimmed.starts_with("//") { return ParsedInput::Literal(&trimmed[1..]); }
    if trimmed.contains('\n') { return ParsedInput::Prompt(input); }

    let (head, args) = trimmed.split_once(char::is_whitespace).map_or((trimmed, ""), |(h, r)| (h, r.trim()));
    let raw = &head[1..];
    if raw.is_empty() || raw.contains('/') { return ParsedInput::Prompt(input); }

    let name = match (surface, raw.split_once('@')) {
        (Surface::Telegram { bot_username }, Some((c, t))) => {
            if t.is_empty() { return ParsedInput::Prompt(input); }
            if bot_username.is_some_and(|me| !me.is_empty() && !t.eq_ignore_ascii_case(me)) { return ParsedInput::ForeignBot; }
            c
        }
        (Surface::Cli, Some(_)) => return ParsedInput::Prompt(input),
        (_, None) => raw,
    };
    let b = name.as_bytes();
    if !(1..=32).contains(&b.len()) || !b[0].is_ascii_alphabetic() || !b[1..].iter().all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')) {
        return ParsedInput::Prompt(input);
    }

    let argc = args.split_whitespace().take(256).count();
    if let Some(s) = lookup(name, surface) {
        if argc < usize::from(s.min_args) { return ParsedInput::Usage(s); }
        if matches!(s.id, Cmd::Workspace | Cmd::Image) && argc > 1 && !looks_like_path_arg(args) {
            return ParsedInput::Prompt(input);
        }
        if argc > usize::from(s.max_args) {
            return if s.destructive { ParsedInput::Usage(s) } else { ParsedInput::Prompt(input) };
        }
        return ParsedInput::Command { id: s.id, args };
    }

    if b.len() < 4 { return ParsedInput::Prompt(input); }
    let (mask, mut best_d, mut best_spec, mut tied) = (surface.mask(), usize::MAX, None::<&'static CommandSpec>, false);
    for s in COMMANDS.iter().filter(|s| (s.surfaces & mask) != 0 && argc <= usize::from(s.max_args)) {
        let mut d_min = usize::MAX;
        for &c in std::iter::once(&s.name).chain(s.aliases.iter()) {
            let k = if c.len() <= 3 { 0 } else if c.len() <= 7 || s.destructive { 1 } else { 2 };
            if k > 0 && b.len().abs_diff(c.len()) <= k {
                let d = osa_ascii_ci(b, c.as_bytes());
                if d <= k && d < d_min { d_min = d; }
            }
        }
        if d_min < best_d { best_d = d_min; best_spec = Some(s); tied = false; }
        else if d_min == best_d && d_min < usize::MAX { tied = true; }
    }
    if !tied { if let Some(spec) = best_spec { return ParsedInput::Suggest { original: head, spec }; } }
    ParsedInput::Prompt(input)
}

pub fn complete(prefix: &str, surface: Surface<'_>) -> Vec<&'static str> {
    let (mask, p) = (surface.mask(), prefix.trim_start_matches('/'));
    COMMANDS.iter().filter(|s| (s.surfaces & mask) != 0)
        .flat_map(|s| std::iter::once(s.name).chain(s.aliases.iter().copied()))
        .filter(|c| c.len() >= p.len() && c[..p.len()].eq_ignore_ascii_case(p)).collect()
}

pub fn help(surface: Surface<'_>) -> String {
    let mask = surface.mask();
    if matches!(surface, Surface::Cli) {
        let mut out = Vec::new();
        for (heading, groups) in [("Chat", &["Chat"][..]), ("Model & Connect", &["Model", "Connect"][..]), ("Memory & Tools", &["Memory", "Tools", "Exit"][..])] {
            out.push(format!("  {heading}"));
            for s in COMMANDS.iter().filter(|s| (s.surfaces & mask) != 0 && groups.contains(&s.group) && s.id != Cmd::Start && s.id != Cmd::Help) {
                let short_use = match s.id {
                    Cmd::Model => "/model [arg]",
                    Cmd::Telegram => "/telegram [action]",
                    Cmd::Handoff => "/handoff <target>",
                    Cmd::Consolidate => "/consolidate",
                    _ => s.usage,
                };
                out.push(format!("    {short_use:<21} {}", s.description));
            }
            out.push(String::new());
        }
        out.push("  Tip: prefix // to send a literal /word, or wrap multi-line prompts in \"\"\".".into());
        return out.join("\n");
    }
    ["Chat", "Model", "Memory", "Connect", "Tools", "Exit"].into_iter().filter_map(|g| {
        let items: Vec<&CommandSpec> = COMMANDS.iter().filter(|s| (s.surfaces & mask) != 0 && s.group == g && s.id != Cmd::Start).collect();
        (!items.is_empty()).then(|| format!("- {g}: {}", items.iter().map(|s| s.usage).collect::<Vec<_>>().join(" · ")))
    }).collect::<Vec<_>>().join("\n")
}

pub fn telegram_commands() -> Value {
    Value::Array(COMMANDS.iter().filter(|s| (s.surfaces & TG) != 0 && s.id != Cmd::Start).map(|s| json!({"command": s.name, "description": s.description})).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_grammar_escapes_arity_typos_and_telegram_menu() {
        let cli = Surface::Cli;
        for p in ["/Users/rakesh/project", "/tmp/a", "/etc/hosts explain", "/usr/bin/env", "/", "/usr", "/hello world", "/rest of the file is broken", "/modal dialogs are broken right now", "/help me", "/help me fix this bug", "/use the foo tool", "/new feature idea", "/workspace is broken, fix it", "/image is blurry, inspect it", "    indented code()", "C:\\Users\\foo", "/reset\n/model foo"] {
            assert_eq!(classify(p, cli), ParsedInput::Prompt(p), "{p:?}");
        }
        assert_eq!(classify("//reset", cli), ParsedInput::Literal("/reset"));
        assert_eq!(classify("///server/share", cli), ParsedInput::Literal("//server/share"));
        assert_eq!(classify("/model openai high", cli), ParsedInput::Command { id: Cmd::Model, args: "openai high" });
        assert_eq!(classify("/workspace", cli), ParsedInput::Command { id: Cmd::Workspace, args: "" });
        assert_eq!(classify("/workspace /my projects/kageha rust", cli), ParsedInput::Command { id: Cmd::Workspace, args: "/my projects/kageha rust" });
        assert_eq!(classify("/resume", cli), ParsedInput::Command { id: Cmd::Resume, args: "" });
        assert_eq!(classify("/resume 2", cli), ParsedInput::Command { id: Cmd::Resume, args: "2" });
        assert_eq!(classify("/resume the migration work", cli), ParsedInput::Prompt("/resume the migration work"));
        assert_eq!(classify("/resum", cli), ParsedInput::Suggest { original: "/resum", spec: spec_for(Cmd::Resume) });
        assert_eq!(classify("/use", cli), ParsedInput::Usage(spec_for(Cmd::Use)));
        assert_eq!(classify("/reset now", cli), ParsedInput::Usage(spec_for(Cmd::Reset)));
        assert_eq!(classify("/stop all now", cli), ParsedInput::Usage(spec_for(Cmd::Stop)));
        assert_eq!(classify("/modle", cli), ParsedInput::Suggest { original: "/modle", spec: spec_for(Cmd::Model) });
        assert_eq!(classify("/shedules", cli), ParsedInput::Suggest { original: "/shedules", spec: spec_for(Cmd::Schedules) });
        assert_eq!(classify("/telgram", cli), ParsedInput::Suggest { original: "/telgram", spec: spec_for(Cmd::Telegram) });
        assert_eq!(classify("/rset", cli), ParsedInput::Suggest { original: "/rset", spec: spec_for(Cmd::Reset) });
        assert_eq!(classify("/rsetx", cli), ParsedInput::Prompt("/rsetx"));

        let tg = Surface::Telegram { bot_username: Some("my_bot") };
        assert_eq!(classify("/help@MY_BOT", tg), ParsedInput::Command { id: Cmd::Help, args: "" });
        assert_eq!(classify("/reset@other_bot", tg), ParsedInput::ForeignBot);
        assert_eq!(classify("/quit", tg), ParsedInput::Prompt("/quit"));
        assert!(telegram_commands().as_array().unwrap().iter().any(|c| c["command"] == "model"));
    }
}
