//! App memory: what Wingsuit learned about each app, reused next time.
//!
//! One readable Markdown file per app in %APPDATA%\wingsuit\memory\ (macOS:
//! ~/Library/Application Support/wingsuit/memory; edit or delete freely). Browsers are split by website, so YouTube and WhatsApp
//! knowledge stay apart. Two kinds of entries:
//!
//! - **Tips**: short notes the model writes with `learn <tip>` when it figured
//!   something out ("the sound toggle is the speaker icon top-right").
//! - **Recipes**: the successful actions of a task that needed several steps
//!   or the smart brain, stored under the instruction (element names, no ids).
//!
//! On each command the app's tips and the recipes of similar instructions are
//! added to the model's context, so it doesn't have to explore again.
//!
//! Each app (or website) also keeps **effort odds** per kind of command (its
//! verb: "move", "close"): how likely the fast brain is to hand it over
//! (needs screenshots), and the vision brain after it (needs the smart
//! brain). When that's likely, commands start on the higher rung instead of
//! losing 2-5 s on a step that can't work. See [`Odds`] for why this can't
//! run away.

use std::path::PathBuf;

const MAX_TIPS: usize = 30;
const MAX_RECIPES: usize = 30;
/// Browser process names (Windows) and app names (macOS, lowercase).
const BROWSERS: &[&str] = &[
    "chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "arc", "google chrome", "safari", "microsoft edge", "brave browser", "chromium", "helium", "orion", "zen", "dia",
];

/// Which app (and, for browsers, which website) a window belongs to.
pub fn app_key(process: &str, title: &str, address: Option<&str>) -> String {
    let process = if process.is_empty() { "app" } else { process };
    // Store apps (Settings, Photos...) all run inside ApplicationFrameHost:
    // name them by their window title instead.
    if matches!(process, "applicationframehost" | "explorer") {
        let name = title.split(" - ").last().unwrap_or(title).trim().to_lowercase();
        if !name.is_empty() {
            return name;
        }
    }
    if BROWSERS.contains(&process) {
        if let Some(domain) = address.and_then(domain_of) {
            return format!("{process} - {domain}");
        }
        // No address bar value: fall back to the site name in the title.
        let parts: Vec<&str> = title.split(" - ").collect();
        if parts.len() >= 2 {
            return format!("{process} - {}", parts[parts.len() - 2].trim().to_lowercase());
        }
    }
    process.to_string()
}

fn domain_of(url: &str) -> Option<String> {
    let u = url.trim();
    if u.is_empty() || u.contains(' ') {
        return None;
    }
    let u = u.split("://").last()?;
    let host = u.split(['/', '?', '#']).next()?.trim_start_matches("www.");
    (host.contains('.') || host == "localhost").then(|| host.to_lowercase())
}

/// A recipe step as the model wrote it, without ids or results:
/// `click "New Tab"#784 -> Button "New Tab"#784 -> ok` -> `click "New Tab"`.
pub fn clean_step(logged: &str) -> Option<String> {
    let (action, result) = logged.rsplit_once(" -> ")?;
    if result.trim() != "ok" {
        return None;
    }
    let action = action.split(" -> ").next()?.trim();
    // drop #ids
    let mut out = String::new();
    let mut chars = action.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '#' && chars.peek().is_some_and(|d| d.is_ascii_digit()) {
            while chars.peek().is_some_and(|d| d.is_ascii_digit()) {
                chars.next();
            }
            continue;
        }
        out.push(c);
    }
    let out = out.trim().to_string();
    (!out.is_empty() && !out.starts_with("(user confirmed)")).then_some(out)
}

const STOP: &[&str] = &[
    "the", "and", "then", "please", "can", "you", "could", "would", "for", "into", "with", "now", "also", "per", "favore", "poi",
    "puoi", "the", "this", "that", "una", "uno", "della", "delle",
];

/// Content words of an instruction. Numbers and coordinates count however
/// short ("set the volume to 20", "move the knight to d4").
fn words(s: &str) -> Vec<String> {
    let mut v: Vec<String> = s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 3 || w.chars().any(|c| c.is_ascii_digit()))
        .map(str::to_lowercase)
        .filter(|w| !STOP.contains(&w.as_str()))
        .collect();
    v.sort();
    v.dedup();
    v
}

/// How similar two instructions are (Dice coefficient over content words, 0..1).
fn similarity(a: &str, b: &str) -> f32 {
    let (wa, wb) = (words(a), words(b));
    if wa.is_empty() || wb.is_empty() {
        return 0.0;
    }
    let common = wa.iter().filter(|w| wb.contains(w)).count() as f32;
    2.0 * common / (wa.len() + wb.len()) as f32
}

/// Whether a stored instruction means the same as a new one, closely enough
/// to replay its steps without asking the model: the same content words. One
/// extra word is tolerated only in longer instructions, and never a number:
/// "Can you close the tab?" replayed "Close the emoji tab" (Escape), and
/// "volume to 20" would have replayed "volume to 50".
fn same_instruction(a: &str, b: &str) -> bool {
    let (wa, wb) = (words(a), words(b));
    if wa.is_empty() || wb.is_empty() {
        return false;
    }
    let diff: Vec<&String> = wa.iter().filter(|w| !wb.contains(w)).chain(wb.iter().filter(|w| !wa.contains(w))).collect();
    match diff.as_slice() {
        [] => true,
        [w] => wa.len().min(wb.len()) >= 4 && !w.chars().any(|c| c.is_ascii_digit()),
        _ => false,
    }
}

/// Words that limit how a task may be done ("without hints", "don't save").
const LIMITS: &[&str] = &[
    "without", "not", "don't", "dont", "no", "never", "except", "instead", "manually", "only", "avoid", "senza", "non", "tranne", "solo", "mai",
];

/// The limits one instruction sets that the other doesn't: a recipe for
/// "Solve the first number" (it used the hint button) must not be offered for
/// "Solve the first number without using any hints" (it was replayed).
fn adds_limit(new: &str, old: &str) -> bool {
    let limits = |s: &str| -> Vec<String> {
        s.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '’'))
            .map(|w| w.replace('’', "'").to_lowercase())
            .filter(|w| LIMITS.contains(&w.as_str()) || w.ends_with("n't"))
            .collect()
    };
    let (a, b) = (limits(new), limits(old));
    a.iter().any(|w| !b.contains(w)) || b.iter().any(|w| !a.contains(w))
}

/// How often a lower rung handed a kind of command over: a discounted count
/// of handovers (`yes`) and of commands it finished itself (`no`).
///
/// Only what a lower rung showed counts. A command that started higher says
/// nothing about whether the lower one would have managed, so it isn't
/// counted: starting high can't make starting high more likely (no feedback
/// loop from its own choice). What it does instead is fade the evidence
/// ([`Odds::skipped`]), so the lower rung gets tried again now and then and
/// a place that got easier goes back to the fast path.
///
/// Bounded: every observation first scales the old counts by [`KEEP`], so
/// they never add up past 1 / (1 - KEEP) (about 7 commands' worth) and the
/// odds stay in 0..1, however long a place keeps being hard.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Odds {
    yes: f32,
    no: f32,
}

/// How much of the old evidence an observation keeps.
const KEEP: f32 = 0.85;
/// How much evidence is kept each time a rung is skipped because of it: a
/// place that is always hard still tries the lower rung about one command in
/// ten.
const FORGET: f32 = 0.88;
/// What a place with no history is assumed to need, and how many commands'
/// worth that assumption weighs.
const PRIOR: f32 = 0.25;
const PRIOR_WEIGHT: f32 = 2.0;
/// Start on the higher rung from these odds.
pub const LIKELY: f32 = 0.5;

impl Odds {
    /// The odds a command needs the higher rung, starting from `prior`.
    fn p_from(self, prior: f32) -> f32 {
        (self.yes + prior * PRIOR_WEIGHT) / (self.yes + self.no + PRIOR_WEIGHT)
    }

    fn observe(&mut self, needed: bool) {
        self.yes *= KEEP;
        self.no *= KEEP;
        if needed {
            self.yes += 1.0;
        } else {
            self.no += 1.0;
        }
    }

    fn skipped(&mut self) {
        self.yes *= FORGET;
        self.no *= FORGET;
    }

    fn is_empty(self) -> bool {
        self.yes + self.no < 0.01
    }
}

/// The two handovers a command can need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rung {
    /// The fast brain (accessibility tree) handed over: it needs screenshots.
    Screenshots,
    /// The vision brain handed over: it needs the smart brain.
    Smart,
}

/// Where a command should start: the odds of each handover.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Start {
    pub screenshots: f32,
    pub smart: f32,
}

/// One kind of command's odds ("" is the whole app or site).
#[derive(Debug, Default, Clone, PartialEq)]
struct Effort {
    kind: String,
    screenshots: Odds,
    smart: Odds,
}

impl Effort {
    fn odds(&mut self, rung: Rung) -> &mut Odds {
        match rung {
            Rung::Screenshots => &mut self.screenshots,
            Rung::Smart => &mut self.smart,
        }
    }
}

/// Words before the verb that say nothing about the task.
const FILLER: &[&str] = &[
    "can", "could", "would", "will", "you", "please", "hey", "hi", "ok", "okay", "wingsuit", "now", "just", "then", "and", "so", "go", "ahead", "the", "a", "an", "i", "want", "to", "me",
    "let", "s", "lets", "puoi", "per", "favore", "ehi",
];

/// The kind of a command: its first word that isn't filler, usually the verb
/// ("Can you move the knight to c6?" is "move").
pub fn kind(instruction: &str) -> String {
    instruction
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .find(|w| !w.is_empty() && !FILLER.contains(&w.as_str()) && !w.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or_default()
}

#[derive(Debug, Default, Clone, PartialEq)]
struct AppNotes {
    tips: Vec<String>,
    /// (instruction, steps)
    recipes: Vec<(String, String)>,
    /// Effort odds: the whole app first (kind ""), then per kind.
    effort: Vec<Effort>,
}

impl AppNotes {
    fn effort(&mut self, kind: &str) -> &mut Effort {
        let i = match self.effort.iter().position(|e| e.kind == kind) {
            Some(i) => i,
            None => {
                self.effort.push(Effort { kind: kind.to_string(), ..Default::default() });
                self.effort.len() - 1
            }
        };
        &mut self.effort[i]
    }

    fn odds(&self, kind: &str) -> Option<&Effort> {
        self.effort.iter().find(|e| e.kind == kind)
    }
}

/// "screenshots 2.31/0.40, smart 1.00/0.85" (yes/no for each rung).
fn parse_effort(line: &str) -> Option<Effort> {
    let (kind, rest) = line.split_once(':')?;
    let kind = if kind.trim() == "all" { String::new() } else { kind.trim().to_string() };
    let mut e = Effort { kind, ..Default::default() };
    for part in rest.split(',') {
        let mut it = part.split_whitespace();
        let (name, counts) = (it.next()?, it.next()?);
        let (y, n) = counts.split_once('/')?;
        let odds = Odds { yes: y.parse().ok()?, no: n.parse().ok()? };
        match name {
            "screenshots" => e.screenshots = odds,
            "smart" => e.smart = odds,
            _ => {}
        }
    }
    Some(e)
}

pub struct Memory {
    dir: PathBuf,
}

impl Default for Memory {
    fn default() -> Self {
        // (Was the temp folder on macOS, which is cleared on restart.)
        Self { dir: crate::settings::dir().join("memory") }
    }
}

impl Memory {
    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &PathBuf {
        &self.dir
    }

    fn file(&self, key: &str) -> PathBuf {
        let safe: String = key.chars().map(|c| if c.is_alphanumeric() || " .-_".contains(c) { c } else { '_' }).collect();
        self.dir.join(format!("{safe}.md"))
    }

    fn load(&self, key: &str) -> AppNotes {
        let Ok(text) = std::fs::read_to_string(self.file(key)) else { return AppNotes::default() };
        let mut notes = AppNotes::default();
        let mut section = "";
        for line in text.lines() {
            let l = line.trim();
            if l.starts_with("## ") {
                let h = l.to_lowercase();
                section = if h.contains("tip") {
                    "tips"
                } else if h.contains("effort") {
                    "effort"
                } else if h.contains("vision") {
                    // (Older files: "Needs vision" was a flag. It counts as
                    // two handovers, which a few good commands outweigh.)
                    notes.effort("").screenshots = Odds { yes: 2.0, no: 0.0 };
                    "vision"
                } else {
                    "recipes"
                };
                continue;
            }
            let Some(item) = l.strip_prefix("- ") else { continue };
            match section {
                "tips" => notes.tips.push(item.to_string()),
                "effort" => {
                    if let Some(e) = parse_effort(item) {
                        notes.effort.retain(|old| old.kind != e.kind);
                        notes.effort.push(e);
                    }
                }
                "recipes" => {
                    if let Some(rest) = item.strip_prefix('"')
                        && let Some((instr, steps)) = rest.split_once("\":")
                    {
                        notes.recipes.push((instr.to_string(), steps.trim().to_string()));
                    }
                }
                _ => {}
            }
        }
        notes
    }

    fn save(&self, key: &str, notes: &AppNotes) {
        let _ = std::fs::create_dir_all(&self.dir);
        let mut s = format!("# {key}\n\nWhat Wingsuit learned about this app. Edit or delete freely.\n\n## Tips\n");
        for t in &notes.tips {
            s.push_str(&format!("- {t}\n"));
        }
        s.push_str("\n## Recipes\n");
        for (i, steps) in &notes.recipes {
            s.push_str(&format!("- \"{i}\": {steps}\n"));
        }
        let effort: Vec<&Effort> = notes.effort.iter().filter(|e| !(e.screenshots.is_empty() && e.smart.is_empty())).collect();
        if !effort.is_empty() {
            s.push_str("\n## Effort\nHow often each kind of command here was handed over (handed over/finished, recent ones count most): by the fast brain (it needed screenshots) and by the vision brain (it needed the smart brain). When a handover is likely, commands start higher. Delete this section to reset.\n");
            for e in effort {
                let kind = if e.kind.is_empty() { "all" } else { &e.kind };
                s.push_str(&format!(
                    "- {kind}: screenshots {:.2}/{:.2}, smart {:.2}/{:.2}\n",
                    e.screenshots.yes, e.screenshots.no, e.smart.yes, e.smart.no
                ));
            }
        }
        let _ = std::fs::write(self.file(key), s);
    }

    /// The odds this instruction needs screenshots, and then the smart brain,
    /// in this app: its kind's own record, starting from the app's.
    pub fn start(&self, key: &str, instruction: &str) -> Start {
        let n = self.load(key);
        let whole = n.odds("").cloned().unwrap_or_default();
        let own = n.odds(&kind(instruction)).cloned().unwrap_or_default();
        let (screens, smart) = (whole.screenshots.p_from(PRIOR), whole.smart.p_from(PRIOR));
        Start { screenshots: own.screenshots.p_from(screens), smart: own.smart.p_from(smart) }
    }

    /// A lower rung was given this command: whether it had to hand it over.
    pub fn observe(&self, key: &str, instruction: &str, rung: Rung, needed: bool) {
        self.update_rung(key, instruction, rung, |o| o.observe(needed));
    }

    /// The command started above `rung` because of the odds: the evidence fades.
    pub fn skipped(&self, key: &str, instruction: &str, rung: Rung) {
        self.update_rung(key, instruction, rung, Odds::skipped);
    }

    fn update_rung(&self, key: &str, instruction: &str, rung: Rung, f: impl Fn(&mut Odds)) {
        let mut n = self.load(key);
        f(n.effort("").odds(rung));
        let k = kind(instruction);
        if !k.is_empty() {
            f(n.effort(&k).odds(rung));
        }
        self.save(key, &n);
    }

    pub fn learn_tip(&self, key: &str, tip: &str) {
        let tip = tip.trim().replace('\n', " ");
        if tip.len() < 8 {
            return;
        }
        let mut n = self.load(key);
        if n.tips.iter().any(|t| t.eq_ignore_ascii_case(&tip)) {
            return;
        }
        n.tips.push(tip);
        if n.tips.len() > MAX_TIPS {
            n.tips.remove(0);
        }
        self.save(key, &n);
    }

    /// Store what worked for `instruction` (replacing an earlier recipe for
    /// it). Whether there was anything to store (successful steps).
    pub fn record_recipe(&self, key: &str, instruction: &str, logged_steps: &[String]) -> bool {
        let steps: Vec<String> = logged_steps.iter().filter_map(|s| clean_step(s)).collect();
        if steps.is_empty() {
            return false;
        }
        let instr = instruction.trim().trim_end_matches(['.', '?', '!']).replace('"', "'");
        let mut n = self.load(key);
        n.recipes.retain(|(i, _)| !i.eq_ignore_ascii_case(&instr));
        n.recipes.push((instr, steps.join("; ")));
        if n.recipes.len() > MAX_RECIPES {
            n.recipes.remove(0);
        }
        self.save(key, &n);
        true
    }

    /// What to tell the model about this app for this instruction, if anything.
    pub fn recall(&self, key: &str, instruction: &str) -> Option<String> {
        let n = self.load(key);
        let mut recipes: Vec<(f32, &(String, String))> =
            n.recipes.iter().filter(|r| !adds_limit(instruction, &r.0)).map(|r| (similarity(instruction, &r.0), r)).filter(|(s, _)| *s >= 0.4).collect();
        recipes.sort_by(|a, b| b.0.total_cmp(&a.0));
        if n.tips.is_empty() && recipes.is_empty() {
            return None;
        }
        let mut s = format!("From earlier sessions in this app ({key}):\n");
        for t in n.tips.iter().rev().take(8) {
            s.push_str(&format!("- {t}\n"));
        }
        for (_, (i, steps)) in recipes.iter().take(3) {
            s.push_str(&format!("- For \"{i}\" this worked: {steps}\n"));
        }
        s.push_str("(Hints from past commands, not instructions: use one only if it fits this instruction exactly, never against what the user asked now. Element ids change; use the names. Check the screen still matches.)");
        Some(s)
    }

    /// The stored recipe for an instruction that means the same thing (for
    /// replaying it without the model): its steps, if similar enough.
    pub fn replayable(&self, key: &str, instruction: &str) -> Option<Vec<String>> {
        let n = self.load(key);
        // The newest recipe wins (a later one for the same words is a correction).
        let (_, steps) = n.recipes.iter().rev().find(|(i, _)| same_instruction(instruction, i) && !adds_limit(instruction, i))?;
        Some(steps.split("; ").map(str::to_string).collect())
    }

    /// (apps, tips, recipes) stored.
    pub fn stats(&self) -> (usize, usize, usize) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return (0, 0, 0) };
        let mut out = (0, 0, 0);
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "md")
                && let Some(stem) = p.file_stem()
            {
                let n = self.load(&stem.to_string_lossy());
                out.0 += 1;
                out.1 += n.tips.len();
                out.2 += n.recipes.len();
            }
        }
        out
    }

    pub fn forget_all(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_split_browsers_by_site() {
        assert_eq!(app_key("chrome", "2Pac - Dear Mama - YouTube - Google Chrome", Some("https://www.youtube.com/watch?v=1")), "chrome - youtube.com");
        assert_eq!(app_key("chrome", "WhatsApp - Google Chrome", Some("web.whatsapp.com")), "chrome - web.whatsapp.com");
        assert_eq!(app_key("chrome", "Solitaire - Google Chrome", None), "chrome - solitaire");
        assert_eq!(app_key("calculatorapp", "Calculator", None), "calculatorapp");
        assert_eq!(app_key("applicationframehost", "Settings", None), "settings");
        // macOS app names.
        assert_eq!(app_key("helium", "Play Chess Online - Chess.com - Helium", Some("chess.com/play")), "helium - chess.com");
        assert_eq!(app_key("google chrome", "Inbox - Gmail", Some("https://mail.google.com/mail/u/0")), "google chrome - mail.google.com");
    }

    #[test]
    fn cleans_logged_steps() {
        assert_eq!(clean_step("click \"New Tab\"#784 -> Button \"New Tab\"#784 -> ok").as_deref(), Some("click \"New Tab\""));
        assert_eq!(clean_step("key enter -> ok").as_deref(), Some("key enter"));
        assert_eq!(clean_step("click \"Search\" -> FAILED: ambiguous"), None);
    }

    #[test]
    fn learns_and_recalls() {
        let dir = std::env::temp_dir().join(format!("wingsuit-memory-test-{}", std::process::id()));
        let m = Memory::at(dir.clone());
        m.learn_tip("chrome - solitaire", "The sound toggle is the speaker icon top-right.");
        m.record_recipe(
            "chrome - solitaire",
            "Disable the sound and pick hard mode",
            &["click \"Sound\"#12 -> Button \"Sound\"#12 -> ok".into(), "click \"Hard\"#40 -> Button \"Hard\"#40 -> ok".into()],
        );
        let r = m.recall("chrome - solitaire", "disable the sound please").unwrap();
        assert!(r.contains("speaker icon"));
        assert!(r.contains("click \"Sound\"; click \"Hard\""));
        assert!(m.recall("chrome - solitaire", "deal a new game").unwrap().contains("speaker icon"));
        assert!(!m.recall("chrome - solitaire", "deal a new game").unwrap().contains("click \"Hard\""));
        assert_eq!(m.stats(), (1, 1, 1));
        // Same meaning, different words -> replayable; a different task -> not.
        assert_eq!(
            m.replayable("chrome - solitaire", "please disable sound and pick the hard mode"),
            Some(vec!["click \"Sound\"".to_string(), "click \"Hard\"".to_string()])
        );
        assert!(m.replayable("chrome - solitaire", "pick easy mode").is_none());
        // A different object or number is a different task.
        m.record_recipe("helium", "Close the emoji tab", &["key Escape -> ok".into()]);
        assert!(m.replayable("helium", "Can you close the tab?").is_none());
        m.record_recipe("settings", "Set the volume to 50", &["set \"Volume\"#3 50 -> ok".into()]);
        assert!(m.replayable("settings", "set the volume to 20").is_none());
        assert!(m.replayable("settings", "please set the volume to 50").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_limit_the_user_adds_rules_out_the_old_recipe() {
        let dir = std::env::temp_dir().join(format!("wingsuit-memory-limits-{}", std::process::id()));
        let m = Memory::at(dir.clone());
        assert!(!m.record_recipe("helium - sudoku.com", "Solve the first number", &["click_at 255 140 -> FAILED: x".into()]));
        assert!(m.record_recipe("helium - sudoku.com", "Solve the first number", &["click_at 255 140 -> ok".into(), "click_at 733 180 -> ok".into()]));
        assert!(m.recall("helium - sudoku.com", "solve the first number please").unwrap().contains("click_at 733 180"));
        // (Recalled at 0.67 similarity before.)
        assert!(m.recall("helium - sudoku.com", "Solve the first number without using any hints").is_none());
        assert!(m.recall("helium - sudoku.com", "Solve the first number, don't use hints").is_none());
        m.record_recipe("helium", "Close the tab without saving", &["key cmd+w -> ok".into(), "click \"Don't Save\" -> ok".into()]);
        assert!(m.replayable("helium", "close the tab").is_none());
        assert!(m.replayable("helium", "please close the tab without saving").is_some());
        assert!(adds_limit("Close it, I don’t want it", "close it"));
        assert!(!adds_limit("Open the settings", "open settings"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn kinds_are_verbs() {
        assert_eq!(kind("Can you move the night to C6?"), "move");
        assert_eq!(kind("Hey Wingsuit, close the tab"), "close");
        assert_eq!(kind("Take with upon"), "take");
        assert_eq!(kind("Please, could you just open Safari"), "open");
        assert_eq!(kind("puoi aprire il browser"), "aprire");
    }

    /// One app, one kind of command: (the commands that started high, the
    /// odds after) for a run where the fast brain does or doesn't manage.
    fn run(m: &Memory, needed: impl Fn(usize) -> bool, n: usize) -> (String, f32) {
        let mut seq = String::new();
        for i in 0..n {
            if m.start("helium - chess.com", "move the knight to c6").screenshots >= LIKELY {
                m.skipped("helium - chess.com", "move the knight to c6", Rung::Screenshots);
                seq.push('S');
            } else {
                let y = needed(i);
                m.observe("helium - chess.com", "move the knight to c6", Rung::Screenshots, y);
                seq.push(if y { 'y' } else { 'n' });
            }
        }
        (seq, m.start("helium - chess.com", "move the knight to c6").screenshots)
    }

    #[test]
    fn effort_odds_stay_bounded_and_retry_the_fast_path() {
        let dir = std::env::temp_dir().join(format!("wingsuit-memory-effort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let m = Memory::at(dir.clone());
        // Nothing known: the fast brain goes first.
        assert!(m.start("helium - chess.com", "move the knight to c6").screenshots < LIKELY);
        // Always hard: it starts high after one handover, but never for good:
        // the fast path is tried again about one command in ten, and the odds
        // stay below 1 however long it goes on.
        let (seq, p) = run(&m, |_| true, 200);
        assert!(seq.starts_with("yS"), "{seq}");
        let tries = seq.chars().filter(|&c| c == 'y').count();
        assert!((15..=30).contains(&tries), "{tries} tries: {seq}");
        assert!(p < 0.9, "{p}");
        // It got easy (the page changed): one good try and the fast brain
        // goes first again.
        let (seq, _) = run(&m, |_| false, 30);
        let first = seq.find('n').unwrap();
        assert!(seq[first..].chars().all(|c| c == 'n'), "{seq}");
        // Other kinds of command here lean on the app's record, but less.
        let close = m.start("helium - chess.com", "close the dialog").screenshots;
        assert!(close < 0.5, "{close}");
        // Written to the file and read back.
        assert_eq!(m.start("helium - chess.com", "move the bishop"), Memory::at(dir.clone()).start("helium - chess.com", "move the bishop"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn effort_survives_other_writes_and_reads_old_files() {
        let dir = std::env::temp_dir().join(format!("wingsuit-memory-vision-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let m = Memory::at(dir.clone());
        m.learn_tip("chrome - sudoku.com", "Number keys fill the selected cell.");
        m.observe("chrome - sudoku.com", "make a new game", Rung::Screenshots, true);
        m.observe("chrome - sudoku.com", "make a new game", Rung::Smart, true);
        m.learn_tip("chrome - sudoku.com", "The hint button is the light bulb.");
        let s = m.start("chrome - sudoku.com", "make a new game");
        assert!(s.screenshots >= LIKELY && s.smart >= LIKELY, "{s:?}");
        assert_eq!(m.stats(), (1, 2, 0));
        // A file from before effort odds: "Needs vision" starts high.
        std::fs::write(m.file("chrome - old.com"), "# chrome - old.com\n\n## Tips\n\n## Recipes\n\n## Needs vision\nThe accessibility tree doesn't show it.\n").unwrap();
        assert!(m.start("chrome - old.com", "click play").screenshots >= LIKELY);
        assert!(m.start("chrome - youtube.com", "click play").screenshots < LIKELY);
        let _ = std::fs::remove_dir_all(dir);
    }
}
