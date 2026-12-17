//! Speech-to-text with Apple's on-device recognizer (Speech framework).
//!
//! Nothing to download: macOS ships the recognizer for the languages Dictation
//! supports. Every request requires on-device recognition, so audio never
//! leaves the Mac. The process needs `NSSpeechRecognitionUsageDescription` in
//! its Info.plist (the CLI embeds one) or macOS kills it on the first request.

use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use block2::RcBlock;
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2_avf_audio::{AVAudioFormat, AVAudioPCMBuffer};
use objc2_foundation::{NSArray, NSError, NSLocale, NSOperationQueue, NSString};
use objc2_speech::{
    SFSpeechAudioBufferRecognitionRequest, SFSpeechRecognitionResult, SFSpeechRecognitionTask, SFSpeechRecognitionTaskHint,
    SFSpeechRecognizer, SFSpeechRecognizerAuthorizationStatus,
};

mod host;
pub use host::{HOST_ARG, Hosted, run_host_if_requested};

/// Sample rate of the audio fed to [`Session::feed`].
pub const SAMPLE_RATE: f64 = 16_000.0;

/// Ask for the speech recognition permission if it hasn't been answered yet
/// (blocks until the user answers the prompt).
pub fn authorize() -> Result<()> {
    let mut status = unsafe { SFSpeechRecognizer::authorizationStatus() };
    if status == SFSpeechRecognizerAuthorizationStatus::NotDetermined {
        let (tx, rx) = channel();
        let handler = RcBlock::new(move |s: SFSpeechRecognizerAuthorizationStatus| {
            let _ = tx.send(s);
        });
        unsafe { SFSpeechRecognizer::requestAuthorization(&handler) };
        status = rx
            .recv_timeout(Duration::from_secs(120))
            .map_err(|_| anyhow!("no answer to the speech recognition permission prompt"))?;
    }
    match status {
        SFSpeechRecognizerAuthorizationStatus::Authorized => Ok(()),
        SFSpeechRecognizerAuthorizationStatus::Denied => {
            bail!("speech recognition is turned off: allow it in System Settings > Privacy & Security > Speech Recognition")
        }
        SFSpeechRecognizerAuthorizationStatus::Restricted => bail!("speech recognition is restricted on this Mac"),
        _ => bail!("speech recognition permission not granted"),
    }
}

/// macOS asks the *responsible* process for the speech permission: when the CLI
/// runs from a terminal or another app, that's the parent app, whose Info.plist
/// usually has no speech entry, so macOS kills us. Relaunch ourselves as our
/// own responsible process so the prompt is Wingsuit's and uses the embedded
/// Info.plist. Returns in the relaunched process (or if relaunching failed);
/// the original process waits for it and exits with its status.
pub fn become_responsible() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    const MARK: &str = "WINGSUIT_RESPONSIBLE";
    unsafe extern "C" {
        fn responsibility_spawnattrs_setdisclaim(attrs: *mut libc::posix_spawnattr_t, disclaim: libc::c_int) -> libc::c_int;
    }
    if std::env::var_os(MARK).is_some() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let cstr = |b: &[u8]| CString::new(b).ok();
    let Some(path) = cstr(exe.as_os_str().as_bytes()) else { return };
    let args: Vec<CString> = std::env::args_os().filter_map(|a| cstr(a.as_bytes())).collect();
    let mut env: Vec<CString> =
        std::env::vars_os().filter_map(|(k, v)| cstr(&[k.as_bytes(), b"=", v.as_bytes()].concat())).collect();
    env.extend(cstr(format!("{MARK}=1").as_bytes()));
    let ptrs = |v: &[CString]| v.iter().map(|s| s.as_ptr() as *mut libc::c_char).chain([std::ptr::null_mut()]).collect::<Vec<_>>();
    let (argv, envp) = (ptrs(&args), ptrs(&env));
    unsafe {
        let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        if libc::posix_spawnattr_init(&mut attr) != 0 {
            return;
        }
        responsibility_spawnattrs_setdisclaim(&mut attr, 1);
        let mut pid: libc::pid_t = 0;
        let rc = libc::posix_spawn(&mut pid, path.as_ptr(), std::ptr::null(), &attr, argv.as_ptr(), envp.as_ptr());
        libc::posix_spawnattr_destroy(&mut attr);
        if rc != 0 {
            return;
        }
        // Ctrl+C reaches both processes; let the child handle it.
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        let mut status = 0;
        while libc::waitpid(pid, &mut status, 0) < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {}
        let code = if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 128 + libc::WTERMSIG(status) };
        std::process::exit(code);
    }
}

/// Whether the speech recognition permission was never answered.
pub fn undecided() -> bool {
    unsafe { SFSpeechRecognizer::authorizationStatus() == SFSpeechRecognizerAuthorizationStatus::NotDetermined }
}

/// Whether the speech recognition permission has been granted.
pub fn authorized() -> bool {
    unsafe { SFSpeechRecognizer::authorizationStatus() == SFSpeechRecognizerAuthorizationStatus::Authorized }
}

/// Languages the recognizer knows (BCP 47, e.g. "it-IT"), sorted, each with
/// whether it can run on-device right now (Wingsuit only uses those).
pub fn languages() -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = quietly(|| {
        supported_ids()
            .into_iter()
            .map(|id| {
                let on_device = recognizer_for(&id).is_some_and(|r| unsafe { r.supportsOnDeviceRecognition() });
                (id, on_device)
            })
            .collect()
    });
    out.sort();
    out
}

/// Run `f` with stderr pointed at /dev/null: asking a recognizer whether it
/// runs on-device makes the framework log "No Assistant asset for language …"
/// for every language that isn't installed (dozens of lines). Brief, so other
/// threads' output lost in the meantime doesn't matter.
fn quietly<T>(f: impl FnOnce() -> T) -> T {
    unsafe {
        let saved = libc::dup(2);
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
        if saved >= 0 && null >= 0 {
            libc::dup2(null, 2);
        }
        let out = f();
        if saved >= 0 {
            libc::dup2(saved, 2);
            libc::close(saved);
        }
        if null >= 0 {
            libc::close(null);
        }
        out
    }
}

fn supported_ids() -> Vec<String> {
    unsafe { SFSpeechRecognizer::supportedLocales() }.iter().map(|l| l.localeIdentifier().to_string().replace('_', "-")).collect()
}

fn recognizer_for(id: &str) -> Option<Retained<SFSpeechRecognizer>> {
    let locale = NSLocale::localeWithLocaleIdentifier(&NSString::from_str(id));
    unsafe { SFSpeechRecognizer::initWithLocale(SFSpeechRecognizer::alloc(), &locale) }
}

/// Turn what the user typed ("it", "it_IT", "pt-br") into a supported locale id.
/// A bare language prefers the user's own region, then the language's home
/// region ("it" -> "it-IT", "en" -> "en-US"), then the first one alphabetically.
fn resolve(language: &str, supported: &[String], region: Option<&str>) -> Option<String> {
    let want = language.trim().replace('_', "-").to_lowercase();
    if let Some(exact) = supported.iter().find(|s| s.to_lowercase() == want) {
        return Some(exact.clone());
    }
    let lang = want.split('-').next().unwrap_or(&want);
    let mut same: Vec<&String> = supported.iter().filter(|s| s.to_lowercase().split('-').next() == Some(lang)).collect();
    same.sort();
    let with_region = |r: &str| same.iter().find(|s| s.to_lowercase().ends_with(&format!("-{}", r.to_lowercase()))).map(|s| (*s).clone());
    region
        .and_then(with_region)
        .or_else(|| with_region(home_region(lang)))
        .or_else(|| same.first().map(|s| (*s).clone()))
}

/// Where a language is "at home" when its code isn't also a region code
/// ("en" would otherwise fall to "en-AE", the first alphabetically).
fn home_region(lang: &str) -> &str {
    match lang {
        "en" => "us",
        "ar" => "sa",
        "ca" => "es",
        "cs" => "cz",
        "da" => "dk",
        "el" => "gr",
        "he" => "il",
        "hi" => "in",
        "ja" => "jp",
        "ko" => "kr",
        "ms" => "my",
        "nb" => "no",
        "sv" => "se",
        "uk" => "ua",
        "vi" => "vn",
        "zh" | "wuu" | "yue" => "cn",
        other => other,
    }
}

/// The locale to use for `language`: among the supported ones, prefer those
/// installed for on-device recognition (`--language en` on a Mac with only
/// en-GB installed picks en-GB, not a missing en-US).
fn pick(language: &str) -> Option<String> {
    let supported = supported_ids();
    let region = current_region();
    let want = language.trim().replace('_', "-").to_lowercase();
    // An exact tag the user asked for wins even if it isn't installed (the
    // error then says what to install).
    if want.contains('-') && supported.iter().any(|s| s.to_lowercase() == want) {
        return resolve(language, &supported, region.as_deref());
    }
    let lang = want.split('-').next().unwrap_or_default();
    let ready: Vec<String> = quietly(|| {
        supported
            .iter()
            .filter(|s| s.to_lowercase().split('-').next() == Some(lang))
            .filter(|s| recognizer_for(s).is_some_and(|r| unsafe { r.supportsOnDeviceRecognition() }))
            .cloned()
            .collect()
    });
    resolve(language, &ready, region.as_deref()).or_else(|| resolve(language, &supported, region.as_deref()))
}

/// The user's region from the current locale ("IT" from "en_IT").
fn current_region() -> Option<String> {
    let id = NSLocale::currentLocale().localeIdentifier().to_string();
    id.split(['_', '-']).nth(1).map(str::to_string)
}

/// Apple's speech recognizer for one language.
pub struct Recognizer {
    inner: Retained<SFSpeechRecognizer>,
    // Result callbacks run here, not on the main queue (which nothing drains in a CLI).
    _queue: Retained<NSOperationQueue>,
    format: Retained<AVAudioFormat>,
    hints: Retained<NSArray<NSString>>,
}

// The recognizer and its sessions are used from one thread at a time; moving
// them to another thread (the voice worker) is fine.
unsafe impl Send for Recognizer {}

impl Recognizer {
    /// `language`: BCP 47 tag or bare language ("it-IT", "it"); `None` follows
    /// the system language. `hints`: words to favour (names like "Wingsuit").
    pub fn new(language: Option<&str>, hints: &[&str]) -> Result<Self> {
        let inner = match language {
            Some(l) => {
                let id = pick(l)
                    .ok_or_else(|| anyhow!("macOS speech recognition doesn't support \"{l}\" (see `wingsuit voice languages`)"))?;
                recognizer_for(&id).ok_or_else(|| anyhow!("couldn't create a speech recognizer for {id}"))?
            }
            None => unsafe { SFSpeechRecognizer::init(SFSpeechRecognizer::alloc()) }
                .ok_or_else(|| anyhow!("macOS speech recognition doesn't support the system language: pick one with --language"))?,
        };
        let id = unsafe { inner.locale() }.localeIdentifier().to_string().replace('_', "-");
        if !unsafe { inner.supportsOnDeviceRecognition() } {
            bail!(
                "on-device speech recognition for {id} isn't installed: turn on Dictation for that language in System Settings > Keyboard so macOS downloads it"
            );
        }
        if !unsafe { inner.isAvailable() } {
            bail!("speech recognition for {id} is unavailable right now");
        }
        let queue = NSOperationQueue::new();
        queue.setMaxConcurrentOperationCount(1);
        unsafe { inner.setQueue(&queue) };
        let format = unsafe { AVAudioFormat::initStandardFormatWithSampleRate_channels(AVAudioFormat::alloc(), SAMPLE_RATE, 1) }
            .ok_or_else(|| anyhow!("couldn't create the audio format"))?;
        let hints = NSArray::from_retained_slice(&hints.iter().map(|h| NSString::from_str(h)).collect::<Vec<_>>());
        Ok(Self { inner, _queue: queue, format, hints })
    }

    /// Words to favour from the next utterance on (names from the screen,
    /// installed apps, known sites), replacing the ones given before. Apple
    /// recommends at most 100 short phrases.
    pub fn set_hints(&mut self, hints: &[&str]) {
        self.hints = NSArray::from_retained_slice(&hints.iter().map(|h| NSString::from_str(h)).collect::<Vec<_>>());
    }

    /// Run a moment of silence through the recognizer: loads the on-device
    /// model and fails early if recognition can't work (e.g. Dictation off).
    pub fn check(&self) -> Result<()> {
        let s = self.start();
        s.feed(&vec![0.0; SAMPLE_RATE as usize / 4]);
        s.finish(Duration::from_secs(5)).map(|_| ())
    }

    /// The language in use, e.g. "en-US".
    pub fn language(&self) -> String {
        unsafe { self.inner.locale() }.localeIdentifier().to_string().replace('_', "-")
    }

    /// Start recognising a new utterance. Feed it audio, then [`Session::finish`].
    pub fn start(&self) -> Session {
        let request = unsafe { SFSpeechAudioBufferRecognitionRequest::new() };
        unsafe {
            request.setShouldReportPartialResults(true);
            request.setRequiresOnDeviceRecognition(true);
            request.setAddsPunctuation(true);
            request.setTaskHint(SFSpeechRecognitionTaskHint::Dictation);
            request.setContextualStrings(&self.hints);
        }
        let shared: Arc<(Mutex<State>, Condvar)> = Arc::default();
        let s = shared.clone();
        let handler = RcBlock::new(move |result: *mut SFSpeechRecognitionResult, error: *mut NSError| {
            let (lock, cv) = &*s;
            let mut st = lock.lock().unwrap();
            if let Some(r) = unsafe { result.as_ref() } {
                let best = unsafe { r.bestTranscription() };
                st.text = unsafe { best.formattedString() }.to_string();
                st.seq += 1;
                if unsafe { r.isFinal() } {
                    // Confidence is only reported on the final result (0 on partials).
                    st.words = unsafe { best.segments() }
                        .iter()
                        .map(|g| unsafe {
                            Word { text: g.substring().to_string(), confidence: g.confidence(), start: g.timestamp(), duration: g.duration() }
                        })
                        .collect();
                    st.done = true;
                }
            }
            if let Some(e) = unsafe { error.as_ref() } {
                st.error = Some((e.code(), e.localizedDescription().to_string()));
                st.done = true;
            }
            cv.notify_all();
        });
        let task = unsafe { self.inner.recognitionTaskWithRequest_resultHandler(&request, &handler) };
        Session { request, task, format: self.format.clone(), shared, seen: 0, ended: false, finished: false }
    }
}

#[derive(Default)]
struct State {
    text: String,
    /// The final transcript's words.
    words: Vec<Word>,
    seq: u64,
    done: bool,
    error: Option<(isize, String)>,
}

/// A final transcript.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Heard {
    pub text: String,
    pub words: Vec<Word>,
}

/// One recognised word (a segment: sometimes a few words together).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Word {
    pub text: String,
    /// The recognizer's confidence, 0..1.
    pub confidence: f32,
    /// Start and length in the utterance, seconds.
    pub start: f64,
    pub duration: f64,
}

/// One utterance being recognised.
pub struct Session {
    request: Retained<SFSpeechAudioBufferRecognitionRequest>,
    task: Retained<SFSpeechRecognitionTask>,
    format: Retained<AVAudioFormat>,
    shared: Arc<(Mutex<State>, Condvar)>,
    seen: u64,
    ended: bool,
    finished: bool,
}

unsafe impl Send for Session {}

/// "No speech detected": silence or noise, not a failure.
const NO_SPEECH: isize = 1110;
/// "Siri and Dictation are disabled": the recognizer only runs with Dictation on.
const DICTATION_OFF: isize = 201;

impl Session {
    /// Append 16 kHz mono samples.
    pub fn feed(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let Some(buf) = (unsafe { AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(AVAudioPCMBuffer::alloc(), &self.format, samples.len() as u32) })
        else {
            return;
        };
        unsafe {
            buf.setFrameLength(samples.len() as u32);
            let channel = (*buf.floatChannelData()).as_ptr();
            std::ptr::copy_nonoverlapping(samples.as_ptr(), channel, samples.len());
            self.request.appendAudioPCMBuffer(&buf);
        }
    }

    /// The latest partial transcript, if it changed since the last call.
    pub fn partial(&mut self) -> Option<String> {
        let st = self.shared.0.lock().unwrap();
        if st.seq == self.seen || st.text.is_empty() {
            return None;
        }
        self.seen = st.seq;
        Some(st.text.clone())
    }

    /// End the audio and wait (up to `timeout`) for the final transcript.
    /// Silence gives an empty transcript, not an error.
    pub fn finish(mut self, timeout: Duration) -> Result<String> {
        self.end_audio();
        self.wait_until(Instant::now() + timeout);
        self.result().map(|h| h.text)
    }

    /// No more audio: the recognizer decodes what it has and sends the final.
    pub fn end_audio(&mut self) {
        if !self.ended {
            self.ended = true;
            unsafe { self.request.endAudio() };
        }
    }

    /// Whether the final transcript (or an error) is in.
    pub fn done(&self) -> bool {
        self.shared.0.lock().unwrap().done
    }

    /// Wait until the final transcript is in or `deadline` passes; whether it's in.
    pub fn wait_until(&mut self, deadline: Instant) -> bool {
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap();
        while !st.done {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            st = cv.wait_timeout(st, left).unwrap().0;
        }
        self.finished = st.done;
        st.done
    }

    /// The final transcript after [`Self::wait_until`] (what was heard so far
    /// if it timed out). Silence gives an empty transcript, not an error.
    pub fn result(&self) -> Result<Heard> {
        let st = self.shared.0.lock().unwrap();
        let heard = Heard { text: st.text.clone(), words: st.words.clone() };
        match &st.error {
            Some(_) if !st.text.is_empty() => Ok(heard),
            Some((NO_SPEECH, _)) => Ok(Heard::default()),
            Some((DICTATION_OFF, _)) => Err(anyhow!(
                "Dictation is turned off: turn it on in System Settings > Keyboard > Dictation (recognition still runs on this Mac)"
            )),
            Some((code, msg)) => Err(anyhow!("speech recognition failed ({code}): {msg}")),
            None => Ok(heard),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.finished {
            unsafe { self.task.cancel() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::resolve;

    #[test]
    fn resolves_languages() {
        let s: Vec<String> = ["en-GB", "en-US", "it-CH", "it-IT", "pt-BR", "pt-PT", "fr-CA", "fr-FR"].iter().map(|s| s.to_string()).collect();
        assert_eq!(resolve("it_IT", &s, None).as_deref(), Some("it-IT"));
        assert_eq!(resolve("pt-br", &s, None).as_deref(), Some("pt-BR"));
        assert_eq!(resolve("it", &s, None).as_deref(), Some("it-IT"));
        assert_eq!(resolve("it", &s, Some("CH")).as_deref(), Some("it-CH"));
        assert_eq!(resolve("en", &s, Some("GB")).as_deref(), Some("en-GB"));
        assert_eq!(resolve("en", &s, Some("IT")).as_deref(), Some("en-US"));
        assert_eq!(resolve("fr", &s, None).as_deref(), Some("fr-FR"));
        assert_eq!(resolve("de", &s, None), None);
    }

    #[test]
    fn bare_language_goes_home_not_alphabetical() {
        // What macOS really lists for English: "en" from an Italian region
        // (locale en_IT) used to resolve to en-AE.
        let s: Vec<String> = ["en-AE", "en-AU", "en-GB", "en-ID", "en-US", "zh-CN", "zh-TW", "ja-JP", "sv-SE"].iter().map(|s| s.to_string()).collect();
        assert_eq!(resolve("en", &s, Some("IT")).as_deref(), Some("en-US"));
        assert_eq!(resolve("en", &s, None).as_deref(), Some("en-US"));
        assert_eq!(resolve("en", &s, Some("AU")).as_deref(), Some("en-AU"));
        assert_eq!(resolve("zh", &s, None).as_deref(), Some("zh-CN"));
        assert_eq!(resolve("ja", &s, None).as_deref(), Some("ja-JP"));
        assert_eq!(resolve("sv", &s, None).as_deref(), Some("sv-SE"));
        // Only en-GB installed: picked among the installed ones.
        let ready = vec!["en-GB".to_string()];
        assert_eq!(resolve("en", &ready, Some("IT")).as_deref(), Some("en-GB"));
    }
}