//! When desktop notifications are shown: quiet hours, notifications about what
//! is already on screen, and one summary of what was held back (`notify.*` in
//! init.lua).

use std::collections::BTreeMap;
use std::sync::Mutex;

/// `notify.quiet`, `notify.unfocused` and `notify.digest`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rules {
    /// Minutes of the day; may cross midnight.
    pub quiet: Option<(u32, u32)>,
    pub unfocused: bool,
    pub digest: bool,
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Show,
    /// Kept for the summary.
    Hold,
    Drop,
}

/// What a notification is about, as far as the rules care.
#[derive(Clone, Copy, Debug, Default)]
pub struct About {
    /// Shown whatever the rules say (`urgent = true`).
    pub urgent: bool,
    /// Something waits for the user: not left for the summary.
    pub needs_user: bool,
    /// Its session is in front of the user.
    pub on_screen: bool,
    /// No window of the app is active.
    pub away: bool,
}

/// The most held notifications listed by name.
const LISTED: usize = 4;
const KEPT: usize = 200;

static RULES: Mutex<Rules> = Mutex::new(Rules { quiet: None, unfocused: false, digest: false });
static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl Rules {
    pub fn from_settings(settings: &BTreeMap<String, serde_json::Value>) -> Rules {
        let on = |k: &str| settings.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
        Rules {
            quiet: settings.get("notify.quiet").and_then(|v| v.as_str()).and_then(span),
            unfocused: on("notify.unfocused"),
            digest: on("notify.digest"),
        }
    }

    fn is_quiet(&self, minute: u32) -> bool {
        self.quiet.is_some_and(|(from, to)| if from < to { (from..to).contains(&minute) } else { minute >= from || minute < to })
    }

    fn verdict(&self, about: About, minute: u32) -> Verdict {
        if about.urgent {
            return Verdict::Show;
        }
        if self.unfocused && about.on_screen {
            return Verdict::Drop;
        }
        if self.is_quiet(minute) || (self.digest && about.away && !about.needs_user) {
            return Verdict::Hold;
        }
        Verdict::Show
    }
}

/// `22:00-08:00` as minutes of the day.
fn span(s: &str) -> Option<(u32, u32)> {
    let time = |t: &str| {
        let (h, m) = t.trim().split_once(':')?;
        let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
        (h < 24 && m < 60).then_some(h * 60 + m)
    };
    let (from, to) = s.split_once('-')?;
    Some((time(from)?, time(to)?)).filter(|(a, b)| a != b)
}

fn minute() -> u32 {
    use chrono::Timelike as _;
    let now = chrono::Local::now();
    now.hour() * 60 + now.minute()
}

pub fn set_rules(rules: Rules) {
    if let Ok(mut r) = RULES.lock() {
        *r = rules;
    }
}

/// Whether to show a notification now. One that is held is summed up later.
pub fn allow(title: &str, body: &str, about: About) -> bool {
    let Ok(rules) = RULES.lock().map(|r| r.clone()) else { return true };
    match rules.verdict(about, minute()) {
        Verdict::Show => true,
        Verdict::Drop => false,
        Verdict::Hold => {
            if let Ok(mut held) = HELD.lock() {
                if held.len() < KEPT {
                    held.push(if body.is_empty() { title.to_string() } else { format!("{title}: {body}") });
                }
            }
            false
        }
    }
}

/// The summary of what was held, once it can be shown: the user is back, or
/// quiet hours ended and it isn't waiting for that.
pub fn take_summary(away: bool) -> Option<(String, String)> {
    let rules = RULES.lock().map(|r| r.clone()).unwrap_or_default();
    if rules.is_quiet(minute()) || (away && rules.digest) {
        return None;
    }
    let held = std::mem::take(&mut *HELD.lock().ok()?);
    summary(&held)
}

fn summary(held: &[String]) -> Option<(String, String)> {
    if held.is_empty() {
        return None;
    }
    let title = format!("While you were away: {} notification{}", held.len(), if held.len() == 1 { "" } else { "s" });
    // The latest ones say most.
    let mut lines: Vec<String> = held.iter().rev().take(LISTED).map(|l| l.chars().take(120).collect()).collect();
    if held.len() > LISTED {
        lines.push(format!("and {} more", held.len() - LISTED));
    }
    Some((title, lines.join("\n")))
}

#[cfg(test)]
#[path = "notify_tests.rs"]
mod tests;
