//! From samples to timed speech events: Apple's built-in recognizer (macOS).
//!
//! Unlike Parakeet, the recognizer streams: audio is fed as it arrives and
//! partial transcripts come back on their own, so ending a turn only waits for
//! the last bit of audio to be decoded.
//!
//! Apple's recognizer works in one language, and makes up words in it for
//! speech in another ("apri Rendimento" -> "Ari Demento" in English). With
//! several languages configured ("en-US,it-IT"), each gets its own recognizer
//! fed the same audio, and every utterance takes the transcript that fits
//! best (see [`crate::pick`]). One language costs nothing extra.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::Result;
use wingsuit_macos::speech::{self, Hosted, Recognizer, Session};

use crate::pick::{self, Candidate, Heard, Word};
use crate::vad::{Edge, EnergyVad};
use crate::{MAX_SPEECH, Mode, PipelineConfig, SAMPLE_RATE, VoiceEvent};

/// Words the recognizer should expect (the wake phrase).
const HINTS: &[&str] = &["Wingsuit", "Hey Wingsuit", "Ehi Wingsuit"];
/// Most phrases given to the recognizer (Apple recommends at most 100).
const MAX_HINTS: usize = 100;
/// Longest wait for the final transcript after the audio ends.
const FINAL_TIMEOUT: Duration = Duration::from_secs(5);
/// Several languages: once one final is in, how long the others get.
const GRACE: Duration = Duration::from_millis(80);
/// Last ~0.4 s before speech was detected, so the first syllable isn't lost.
const PREROLL: usize = (SAMPLE_RATE as usize) * 2 / 5;
/// Loudest sample (-40 dBFS) below which a turn held no speech: the
/// recognizer makes up words for near-silence ("No" from a silent
/// push-to-talk turn), so it isn't asked.
const QUIET_PEAK: f32 = 0.01;

/// One language's recognizer and its utterance in progress.
struct Lane {
    engine: Engine,
    /// "en-US".
    id: String,
    /// Its latest partial transcript in this utterance.
    partial: String,
}

/// macOS runs one recognition at a time per process: the main language runs
/// here, every other one in a helper process (see [`speech::Hosted`]).
enum Engine {
    Local(Recognizer, Option<Session>),
    Hosted(Hosted),
}

impl Lane {
    fn start(&mut self) {
        self.partial.clear();
        match &mut self.engine {
            Engine::Local(r, s) => *s = Some(r.start()),
            Engine::Hosted(h) => h.start(),
        }
    }

    fn feed(&mut self, samples: &[f32]) {
        match &mut self.engine {
            Engine::Local(_, Some(s)) => s.feed(samples),
            Engine::Local(_, None) => {}
            Engine::Hosted(h) => h.feed(samples),
        }
    }

    /// Update [`Self::partial`]; whether it changed.
    fn poll_partial(&mut self) -> bool {
        let p = match &mut self.engine {
            Engine::Local(_, s) => s.as_mut().and_then(Session::partial),
            Engine::Hosted(h) => h.partial(),
        };
        match p {
            Some(p) => {
                self.partial = p;
                true
            }
            None => false,
        }
    }

    fn end_audio(&mut self) {
        match &mut self.engine {
            Engine::Local(_, Some(s)) => s.end_audio(),
            Engine::Local(_, None) => {}
            Engine::Hosted(h) => h.end_audio(),
        }
    }

    fn done(&self) -> bool {
        match &self.engine {
            Engine::Local(_, s) => s.as_ref().is_none_or(Session::done),
            Engine::Hosted(h) => h.done(),
        }
    }

    /// The final transcript (ends the utterance).
    fn result(&mut self) -> Result<Heard> {
        let h = match &mut self.engine {
            Engine::Local(_, s) => match s.take() {
                Some(mut s) => {
                    s.wait_until(Instant::now());
                    s.result()
                }
                None => Ok(Default::default()),
            },
            Engine::Hosted(h) => h.result(),
        }?;
        let words = h.words.into_iter().map(|w| Word { text: w.text, confidence: w.confidence, start: w.start, duration: w.duration }).collect();
        Ok(Heard { text: h.text, words })
    }

    /// Drop the utterance in progress.
    fn cancel(&mut self) {
        match &mut self.engine {
            Engine::Local(_, s) => *s = None,
            Engine::Hosted(h) => h.cancel(),
        }
    }
}

pub struct Pipeline {
    config: PipelineConfig,
    /// The first is the main language (ties go to it).
    lanes: Vec<Lane>,
    /// Whose partials are shown in this utterance.
    leader: usize,
    /// The last partial sent.
    shown: String,
    vad: Option<EnergyVad>,
    utterance: bool,
    preroll: VecDeque<f32>,
    /// Samples in the current utterance.
    heard: usize,
    /// Its loudest sample.
    peak: f32,
    last_partial: Instant,
    wake: fn(&str) -> bool,
    /// `WINGSUIT_SPEECH_DEBUG`: print every language's transcript.
    debug: bool,
    /// The phrases the recognizers favour now (wake phrase + vocabulary).
    hints: Vec<String>,
}

/// The wake phrase, then `words` (trimmed, without repeats), at most [`MAX_HINTS`].
fn merge_hints(words: &[String]) -> Vec<String> {
    let mut out: Vec<String> = HINTS.iter().map(|h| h.to_string()).collect();
    for w in words {
        let w = w.trim();
        if out.len() >= MAX_HINTS {
            break;
        }
        if !w.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(w)) {
            out.push(w.to_string());
        }
    }
    out
}

/// The languages in a setting: "en-US, it-IT" -> ["en-US", "it-IT"]; none = the system language.
pub(crate) fn languages(setting: Option<&str>) -> Vec<Option<String>> {
    let list: Vec<Option<String>> = setting
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| if l.eq_ignore_ascii_case("system") { None } else { Some(l.to_string()) })
        .collect();
    if list.is_empty() { vec![None] } else { list }
}

impl Pipeline {
    pub fn new(config: PipelineConfig) -> Result<Self> {
        speech::authorize()?;
        let mut lanes: Vec<Lane> = Vec::new();
        let wanted = languages(config.language.as_deref());
        // The helpers load their recognizers while this one does.
        let helpers: Vec<_> = wanted[1..]
            .iter()
            .cloned()
            .map(|l| std::thread::spawn(move || Hosted::spawn(l.as_deref(), HINTS).map_err(|e| e.context(format!("speech recognition in {}", l.as_deref().unwrap_or("the system language"))))))
            .collect();
        let main = Recognizer::new(wanted[0].as_deref(), HINTS)?;
        // Warm up (the first request loads the on-device model) and fail now,
        // not on every utterance, if recognition can't work.
        main.check()?;
        lanes.push(Lane { id: main.language(), engine: Engine::Local(main, None), partial: String::new() });
        for h in helpers {
            // An extra language that can't run (not installed) is left out:
            // the main one still works.
            let hosted = match h.join().map_err(|_| anyhow::anyhow!("speech helper thread panicked")).and_then(|r| r) {
                Ok(hosted) => hosted,
                Err(e) => {
                    eprintln!("{e:#}; listening without it");
                    continue;
                }
            };
            let id = hosted.language().to_string();
            if lanes.iter().any(|x| x.id == id) {
                continue;
            }
            lanes.push(Lane { id, engine: Engine::Hosted(hosted), partial: String::new() });
        }
        let vad = (config.mode == Mode::Vad).then(|| EnergyVad::new(config.min_silence));
        Ok(Self {
            config,
            lanes,
            leader: 0,
            shown: String::new(),
            vad,
            utterance: false,
            preroll: VecDeque::with_capacity(PREROLL),
            heard: 0,
            peak: 0.0,
            last_partial: Instant::now(),
            wake: pick::has_wake_word,
            debug: std::env::var_os("WINGSUIT_SPEECH_DEBUG").is_some(),
            hints: HINTS.iter().map(|h| h.to_string()).collect(),
        })
    }

    /// Whether [`Self::set_vocabulary`] does anything (Apple's recognizer
    /// takes contextual phrases; Parakeet doesn't).
    pub fn wants_vocabulary(&self) -> bool {
        true
    }

    /// Names to favour from the next utterance on (open windows, installed
    /// apps, known sites: "excalidraw.com" was heard as "kellydraw.com"),
    /// after the wake phrase; at most [`MAX_HINTS`] in all. Cheap when
    /// nothing changed.
    pub fn set_vocabulary(&mut self, words: &[String]) {
        let hints = merge_hints(words);
        if hints == self.hints {
            return;
        }
        let refs: Vec<&str> = hints.iter().map(String::as_str).collect();
        for lane in &mut self.lanes {
            match &mut lane.engine {
                Engine::Local(r, _) => r.set_hints(&refs),
                Engine::Hosted(h) => h.set_hints(&refs),
            }
        }
        self.hints = hints;
    }

    /// The recognizers' languages, e.g. "en-US" or "en-US, it-IT".
    pub fn language(&self) -> String {
        self.lanes.iter().map(|l| l.id.as_str()).collect::<Vec<_>>().join(", ")
    }

    /// Feed 16 kHz mono samples; returns any events they produced.
    pub fn push(&mut self, samples: &[f32]) -> Vec<VoiceEvent> {
        let mut events = Vec::new();
        match &mut self.vad {
            None => {
                // Push-to-talk: everything fed belongs to the utterance.
                if !self.utterance {
                    self.begin(&mut events);
                }
                self.feed(samples);
            }
            Some(vad) => {
                let edges = vad.push(samples);
                if self.utterance {
                    self.feed(samples);
                } else {
                    for &s in samples {
                        if self.preroll.len() == PREROLL {
                            self.preroll.pop_front();
                        }
                        self.preroll.push_back(s);
                    }
                }
                for edge in edges {
                    match edge {
                        Edge::Start if !self.utterance => {
                            self.begin(&mut events);
                            let pre: Vec<f32> = self.preroll.drain(..).collect();
                            self.feed(&pre);
                        }
                        Edge::End if self.utterance => {
                            // The VAD ends an utterance after this much quiet.
                            events.extend(self.finish(self.config.min_silence));
                            return events;
                        }
                        _ => {}
                    }
                }
                let too_long = self.heard as f32 / SAMPLE_RATE as f32 >= MAX_SPEECH.as_secs_f32();
                if self.utterance && too_long {
                    if let Some(vad) = &mut self.vad {
                        vad.force_end();
                    }
                    events.extend(self.finish(Duration::ZERO));
                    return events;
                }
            }
        }
        let every = self.config.partial_every;
        if self.utterance && !every.is_zero() && self.last_partial.elapsed() >= every && let Some(text) = self.partial() {
            self.last_partial = Instant::now();
            events.push(VoiceEvent::Partial { text, at: self.last_partial, decode: Duration::ZERO, pausing: false });
        }
        events
    }

    /// The partial to show, if it changed: the leading language's.
    fn partial(&mut self) -> Option<String> {
        for lane in &mut self.lanes {
            lane.poll_partial();
        }
        if self.lanes.len() > 1 {
            let partials: Vec<(&str, &str)> = self.lanes.iter().map(|l| (l.id.as_str(), l.partial.as_str())).collect();
            self.leader = pick::partial_leader(&partials, self.leader, self.wake);
        }
        let text = &self.lanes[self.leader].partial;
        if text.is_empty() || *text == self.shown {
            return None;
        }
        self.shown = text.clone();
        Some(text.clone())
    }

    /// Parakeet only (its partials re-transcribe the utterance); Apple's
    /// recognizer streams, so partials cost nothing extra.
    pub fn set_partial_window(&mut self, _window: Option<Duration>) {}

    /// How the caller spots the wake phrase: with several languages it helps
    /// pick the transcript (and keeps the phrase when another language heard it).
    pub fn set_wake_check(&mut self, check: Option<fn(&str) -> bool>) {
        self.wake = check.unwrap_or(pick::has_wake_word);
    }

    /// Forget the utterance in progress (after skipping audio the pipeline
    /// fell behind on).
    pub fn reset(&mut self) {
        for lane in &mut self.lanes {
            lane.cancel();
        }
        self.utterance = false;
        self.heard = 0;
        self.preroll.clear();
        if let Some(vad) = &mut self.vad {
            vad.force_end();
        }
    }

    /// End the turn now (push-to-talk released). Returns the final transcript.
    pub fn end_turn(&mut self) -> Option<VoiceEvent> {
        if self.heard == 0 {
            self.reset();
            return None;
        }
        self.finish(Duration::ZERO)
    }

    fn begin(&mut self, events: &mut Vec<VoiceEvent>) {
        for lane in &mut self.lanes {
            lane.start();
        }
        self.utterance = true;
        self.leader = 0;
        self.shown.clear();
        self.heard = 0;
        self.peak = 0.0;
        self.last_partial = Instant::now();
        events.push(VoiceEvent::SpeechStart { at: Instant::now() });
    }

    fn feed(&mut self, samples: &[f32]) {
        if !self.utterance {
            return;
        }
        for lane in &mut self.lanes {
            lane.feed(samples);
        }
        self.heard += samples.len();
        self.peak = samples.iter().fold(self.peak, |m, s| m.max(s.abs()));
    }

    /// `quiet`: how long ago speech ended.
    fn finish(&mut self, quiet: Duration) -> Option<VoiceEvent> {
        let speech_end = Instant::now().checked_sub(quiet).unwrap_or_else(Instant::now);
        if !self.utterance {
            return None;
        }
        self.utterance = false;
        let audio = Duration::from_secs_f32(self.heard as f32 / SAMPLE_RATE as f32);
        self.heard = 0;
        let t = Instant::now();
        let text = if self.peak < QUIET_PEAK {
            // Dropping the sessions cancels them.
            for lane in &mut self.lanes {
                lane.cancel();
            }
            String::new()
        } else if let [Lane { engine: Engine::Local(_, session), .. }] = self.lanes.as_mut_slice() {
            // One language: as it always was.
            session.take().map(|s| s.finish(FINAL_TIMEOUT)).unwrap_or(Ok(String::new())).unwrap_or_else(|e| {
                eprintln!("{e}");
                String::new()
            })
        } else {
            self.finish_all(t)
        };
        Some(VoiceEvent::Final { text, at: Instant::now(), decode: t.elapsed(), audio, speech_end })
    }

    /// Several languages: end them all, wait for the first final with words
    /// in it and a short grace for the others, keep the best.
    fn finish_all(&mut self, t: Instant) -> String {
        for lane in &mut self.lanes {
            lane.end_audio();
        }
        let deadline = t + FINAL_TIMEOUT;
        let n = self.lanes.len();
        let mut arrived: Vec<Option<Duration>> = vec![None; n];
        let mut results: Vec<Option<Result<Heard>>> = (0..n).map(|_| None).collect();
        let mut first: Option<Instant> = None;
        let mut sure = false;
        // A sure final without the wake phrase still waits if another language's partial had it.
        let wake = self.wake;
        let partial_woke = self.lanes.iter().any(|l| wake(&l.partial));
        loop {
            let now = Instant::now();
            for (i, lane) in self.lanes.iter_mut().enumerate() {
                if arrived[i].is_none() && lane.done() {
                    arrived[i] = Some(now - t);
                    let r = lane.result();
                    // Silence or an error doesn't start the grace: the others may still hear words.
                    if r.as_ref().is_ok_and(|h| !h.text.trim().is_empty()) {
                        first.get_or_insert(now);
                        // So sure it's the language spoken that the others needn't be heard.
                        sure |= r.as_ref().is_ok_and(|h| h.confidence() >= pick::SURE && (!partial_woke || wake(&h.text)));
                    }
                    results[i] = Some(r);
                }
            }
            let all = arrived.iter().all(Option::is_some);
            let grace_over = first.is_some_and(|f| now >= f + GRACE);
            if all || sure || grace_over || now >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut candidates = Vec::new();
        for (i, r) in results.into_iter().enumerate() {
            let lane = &mut self.lanes[i];
            let heard = match r {
                Some(Ok(h)) => h,
                Some(Err(e)) => {
                    if self.debug {
                        eprintln!("  {} failed: {e:#}", lane.id);
                    }
                    Heard::default()
                }
                None => {
                    lane.cancel();
                    Heard::default()
                }
            };
            candidates.push(Candidate { language: lane.id.clone(), heard, arrived: arrived[i] });
        }
        let (best, text) = pick::best(&candidates, self.wake);
        if self.debug {
            for (i, c) in candidates.iter().enumerate() {
                let words: Vec<String> = c.heard.words.iter().map(|w| format!("{}:{:.2}@{:.2}", w.text, w.confidence, w.start)).collect();
                eprintln!(
                    "  [{}] {} {:>5} conf {:.2} score {:.2} \"{}\" [{}]",
                    if i == best { "*" } else { " " },
                    c.language,
                    c.arrived.map(|d| format!("{}ms", d.as_millis())).unwrap_or_else(|| "late".into()),
                    c.heard.confidence(),
                    pick::score(c, self.wake),
                    c.heard.text,
                    words.join(" ")
                );
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_keep_the_wake_phrase_first_and_stay_bounded() {
        let words: Vec<String> = ["Excalidraw", "excalidraw", " Figma ", "", "wingsuit"].iter().map(|s| s.to_string()).chain((0..200).map(|i| format!("site{i}"))).collect();
        let h = merge_hints(&words);
        assert_eq!(&h[..5], &["Wingsuit", "Hey Wingsuit", "Ehi Wingsuit", "Excalidraw", "Figma"]);
        assert_eq!(h.len(), MAX_HINTS);
    }
}
