//! A recognizer in a helper process.
//!
//! macOS runs one speech recognition task per process at a time: a second
//! one started alongside fails with "No speech detected" (1110). Listening in
//! two languages at once therefore runs each extra language in a helper: this
//! same executable started with [`HOST_ARG`] (call [`run_host_if_requested`]
//! first thing in `main`, before `become_responsible`: the helper must stay
//! under its parent's speech permission). It inherits the parent's
//! permission, ends when the parent closes its stdin, and speaks a small
//! protocol on its pipes:
//!
//! - in: `S <n>` start utterance n; `A <n> <count>` and count f32 LE samples;
//!   `E <n>` end of audio; `C <n>` cancel; `H <hint>\x1f<hint>…` words to
//!   favour from the next utterance on.
//! - out: `R <language>` ready (or `X - <message>` and exit); `P <n> <text>`
//!   partial; `F <n> <text>\t<word>\x1f<confidence>\x1f<start>\x1f<duration>\x1e…` final; `X <n> <message>` failed.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use super::{Heard, Recognizer, Session, Word};

/// The helper's command-line flag.
pub const HOST_ARG: &str = "--speech-host";

/// If this process was started as a speech helper, serve and exit.
pub fn run_host_if_requested() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some(HOST_ARG) {
        return;
    }
    let language = args.get(2).filter(|l| !l.is_empty()).cloned();
    let hints: Vec<String> = args.get(3).map(|h| h.split('|').filter(|s| !s.is_empty()).map(str::to_string).collect()).unwrap_or_default();
    serve(language.as_deref(), &hints.iter().map(String::as_str).collect::<Vec<_>>());
    std::process::exit(0);
}

enum Cmd {
    Hints(Vec<String>),
    Start(u64),
    Audio(u64, Vec<f32>),
    End(u64),
    Cancel(u64),
}

fn one_line(s: &str) -> String {
    s.replace(['\n', '\r', '\t'], " ")
}

fn serve(language: Option<&str>, hints: &[&str]) {
    let out = std::io::stdout();
    let say = |line: String| {
        let mut o = out.lock();
        let _ = writeln!(o, "{line}");
        let _ = o.flush();
    };
    let mut recognizer = match Recognizer::new(language, hints).and_then(|r| r.check().map(|_| r)) {
        Ok(r) => r,
        Err(e) => {
            say(format!("X - {}", one_line(&format!("{e:#}"))));
            return;
        }
    };
    say(format!("R {}", recognizer.language()));
    let (tx, rx) = mpsc::channel::<Cmd>();
    std::thread::spawn(move || {
        let mut input = BufReader::new(std::io::stdin().lock());
        let mut line = String::new();
        loop {
            line.clear();
            if input.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if let Some(rest) = line.strip_prefix("H ") {
                let hints = rest.trim_end_matches(['\n', '\r']).split('\x1f').filter(|s| !s.is_empty()).map(str::to_string).collect();
                if tx.send(Cmd::Hints(hints)).is_err() {
                    return;
                }
                continue;
            }
            let mut w = line.split_whitespace();
            let (kind, n) = (w.next().unwrap_or(""), w.next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0));
            let cmd = match kind {
                "S" => Cmd::Start(n),
                "E" => Cmd::End(n),
                "C" => Cmd::Cancel(n),
                "A" => {
                    let count = w.next().and_then(|c| c.parse::<usize>().ok()).unwrap_or(0);
                    let mut bytes = vec![0u8; count * 4];
                    if input.read_exact(&mut bytes).is_err() {
                        return;
                    }
                    Cmd::Audio(n, bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect())
                }
                _ => continue,
            };
            if tx.send(cmd).is_err() {
                return;
            }
        }
    });
    let mut current: Option<(u64, Session)> = None;
    loop {
        // Waiting for a final: look often; otherwise partials are enough every 20 ms.
        let ending = current.as_ref().is_some_and(|(_, s)| s.ended);
        match rx.recv_timeout(Duration::from_millis(if ending { 2 } else { 20 })) {
            Ok(Cmd::Hints(hints)) => recognizer.set_hints(&hints.iter().map(String::as_str).collect::<Vec<_>>()),
            Ok(Cmd::Start(n)) => current = Some((n, recognizer.start())),
            Ok(Cmd::Audio(n, samples)) => {
                if let Some((m, s)) = &current
                    && *m == n
                {
                    s.feed(&samples);
                }
            }
            Ok(Cmd::End(n)) => {
                if let Some((m, s)) = &mut current
                    && *m == n
                {
                    s.end_audio();
                }
            }
            Ok(Cmd::Cancel(n)) => {
                if current.as_ref().is_some_and(|(m, _)| *m == n) {
                    current = None;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        let Some((n, s)) = &mut current else { continue };
        let n = *n;
        if let Some(p) = s.partial() {
            say(format!("P {n} {}", one_line(&p)));
        }
        if s.done() {
            s.wait_until(Instant::now());
            match s.result() {
                Ok(h) => {
                    let words: Vec<String> = h
                        .words
                        .iter()
                        .map(|w| format!("{}\x1f{}\x1f{}\x1f{}", one_line(&w.text).replace(['\x1e', '\x1f'], ""), w.confidence, w.start, w.duration))
                        .collect();
                    say(format!("F {n} {}\t{}", one_line(&h.text), words.join("\x1e")));
                }
                Err(e) => say(format!("X {n} {}", one_line(&format!("{e:#}")))),
            }
            current = None;
        }
    }
}

#[derive(Default)]
struct State {
    /// The utterance events are taken from.
    n: u64,
    partial: String,
    seq: u64,
    result: Option<std::result::Result<Heard, String>>,
}

/// A recognizer in a helper process, one utterance at a time (the same calls
/// as [`Recognizer`] and [`Session`] together).
pub struct Hosted {
    child: Child,
    stdin: Option<ChildStdin>,
    language: String,
    shared: Arc<(Mutex<State>, Condvar)>,
    n: u64,
    seen: u64,
    active: bool,
}

impl Hosted {
    /// Start a helper for `language` (`None`: the system language) and wait
    /// until its recognizer is loaded and checked.
    pub fn spawn(language: Option<&str>, hints: &[&str]) -> Result<Self> {
        let exe = std::env::current_exe()?;
        let mut child = Command::new(exe)
            .arg(HOST_ARG)
            .arg(language.unwrap_or(""))
            .arg(hints.join("|"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| anyhow!("couldn't start the speech helper: {e}"))?;
        let mut out = BufReader::new(child.stdout.take().ok_or_else(|| anyhow!("speech helper has no output"))?);
        let mut line = String::new();
        out.read_line(&mut line)?;
        let line = line.trim_end();
        let language = match line.split_once(' ') {
            Some(("R", id)) => id.to_string(),
            Some(("X", rest)) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow!("{}", rest.trim_start_matches("- ")));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow!("the speech helper for {} didn't start", language.unwrap_or("the system language")));
            }
        };
        let shared: Arc<(Mutex<State>, Condvar)> = Arc::default();
        let s = shared.clone();
        std::thread::Builder::new().name("wingsuit-speech-helper".into()).spawn(move || {
            let mut line = String::new();
            loop {
                line.clear();
                if out.read_line(&mut line).unwrap_or(0) == 0 {
                    // The helper is gone: whatever waits gets an error.
                    let (lock, cv) = &*s;
                    let mut st = lock.lock().unwrap();
                    if st.result.is_none() {
                        st.result = Some(Err("the speech helper stopped".into()));
                    }
                    cv.notify_all();
                    return;
                }
                let l = line.trim_end_matches(['\n', '\r']);
                let mut parts = l.splitn(3, ' ');
                let (kind, n, rest) = (parts.next().unwrap_or(""), parts.next().and_then(|n| n.parse::<u64>().ok()), parts.next().unwrap_or(""));
                let (lock, cv) = &*s;
                let mut st = lock.lock().unwrap();
                if n != Some(st.n) {
                    continue;
                }
                match kind {
                    "P" => {
                        st.partial = rest.to_string();
                        st.seq += 1;
                    }
                    "F" => {
                        let (text, words) = rest.split_once('\t').unwrap_or((rest, ""));
                        let words = words
                            .split('\x1e')
                            .filter(|w| !w.is_empty())
                            .map(|w| {
                                let f: Vec<&str> = w.split('\x1f').collect();
                                let num = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
                                Word { text: f[0].to_string(), confidence: num(1) as f32, start: num(2), duration: num(3) }
                            })
                            .collect();
                        st.result = Some(Ok(Heard { text: text.to_string(), words }));
                    }
                    "X" => st.result = Some(Err(rest.to_string())),
                    _ => {}
                }
                cv.notify_all();
            }
        })?;
        let stdin = child.stdin.take();
        Ok(Self { child, stdin, language, shared, n: 0, seen: 0, active: false })
    }

    /// The language in use, e.g. "it-IT".
    pub fn language(&self) -> &str {
        &self.language
    }

    fn send(&mut self, head: String, body: &[u8]) {
        let Some(stdin) = &mut self.stdin else { return };
        if stdin.write_all(head.as_bytes()).and_then(|_| stdin.write_all(body)).is_err() {
            self.stdin = None;
        }
    }

    /// Words to favour from the next utterance on (see [`Recognizer::set_hints`]).
    pub fn set_hints(&mut self, hints: &[&str]) {
        let line: Vec<String> = hints.iter().map(|h| one_line(h).replace('\x1f', " ")).filter(|h| !h.trim().is_empty()).collect();
        self.send(format!("H {}\n", line.join("\x1f")), &[]);
    }

    /// Start a new utterance (cancels one in progress).
    pub fn start(&mut self) {
        self.cancel();
        self.n += 1;
        {
            let mut st = self.shared.0.lock().unwrap();
            *st = State { n: self.n, ..Default::default() };
        }
        self.seen = 0;
        self.active = true;
        self.send(format!("S {}\n", self.n), &[]);
    }

    /// Append 16 kHz mono samples.
    pub fn feed(&mut self, samples: &[f32]) {
        if !self.active || samples.is_empty() {
            return;
        }
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        self.send(format!("A {} {}\n", self.n, samples.len()), &bytes);
    }

    /// The latest partial transcript, if it changed since the last call.
    pub fn partial(&mut self) -> Option<String> {
        let st = self.shared.0.lock().unwrap();
        if st.seq == self.seen || st.partial.is_empty() {
            return None;
        }
        self.seen = st.seq;
        Some(st.partial.clone())
    }

    /// No more audio for this utterance.
    pub fn end_audio(&mut self) {
        if self.active {
            self.send(format!("E {}\n", self.n), &[]);
        }
    }

    /// Whether the final transcript (or an error) is in.
    pub fn done(&self) -> bool {
        self.shared.0.lock().unwrap().result.is_some()
    }

    /// The final transcript; an error if it failed or isn't in yet.
    pub fn result(&mut self) -> Result<Heard> {
        self.active = false;
        match &self.shared.0.lock().unwrap().result {
            Some(Ok(h)) => Ok(h.clone()),
            Some(Err(e)) => Err(anyhow!("{e}")),
            None => Err(anyhow!("no transcript in time")),
        }
    }

    /// Drop the utterance in progress.
    pub fn cancel(&mut self) {
        if self.active {
            self.active = false;
            self.send(format!("C {}\n", self.n), &[]);
        }
    }
}

impl Drop for Hosted {
    fn drop(&mut self) {
        // Closing its stdin ends the helper.
        self.stdin = None;
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
