//! What listens on the device while it sleeps (feature `wake`), with permissive licences only:
//!
//! - [`KeywordEngine`]: the household's word and its variants by keyword spotting with sherpa-onnx
//!   (<https://github.com/k2-fsa/sherpa-onnx>, Apache-2.0), for
//!   [`WakeEngines::keywords`](crate::WakeEngines::keywords). Keyword spotting is not transcription:
//!   each spelling is cut into the model's pieces and the transducer's decoder searches only for those
//!   sequences, each with a boosting score and a trigger threshold set by the sensitivity
//!   ([`KeywordTuning`]). By default it fetches `sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01`
//!   (English, Apache-2.0, 17.6 MB) once from sherpa-onnx's GitHub releases, checks its pinned size
//!   and SHA-256 and keeps it. sherpa-onnx's build script fetches its prebuilt static library (with
//!   ONNX Runtime) for macOS and Linux, x86_64 and arm64, from its GitHub releases. No engine for a
//!   dedicated model's format is shipped.
//! - [`EarshotVad`]: voice activity by Earshot (<https://github.com/pykeio/earshot>, MIT or
//!   Apache-2.0), pure Rust, its small network embedded.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use sherpa_onnx::{KeywordSpotter, KeywordSpotterConfig, OnlineStream};
use tokio::sync::Mutex;
use tracing::{info, warn};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::audio::Resampler;
use crate::wake::{
    Detection, KEYWORDS_DELAY, VoiceActivity, WakeWord, WakeWordEngine, WakeWordError, WakeWordSpec, word_span,
};

/// The keyword spotting model fetched by default, its size and SHA-256.
pub const KEYWORDS_MODEL: &str = "sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01";
const KEYWORDS_MODEL_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2";
const KEYWORDS_MODEL_SIZE: usize = 17_626_723;
const KEYWORDS_MODEL_SHA256: &str = "f170013b4716e41b62b9bfd809687c207cef798ef9bc6534d524e17af9b6561a";
/// How long fetching the default keyword spotting model may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);

/// The rate Earshot reads.
const RATE: u32 = 16_000;
/// How the model marks the start of a word.
const WORD_START: char = '▁';

/// How a sensitivity (0 to 1, higher wakes more easily) sets sherpa-onnx's keyword spotting, the
/// same in every Nestor SDK: `boost = 0.5 + s` (0.5 to 1.5) and `threshold = 0.45 - 0.4 s` (0.45 to
/// 0.05). At 0.5 they are sherpa-onnx's own defaults (`keywords_score` 1.0, `keywords_threshold`
/// 0.25). Both are written on each keyword line with 3 decimals: `▁NE S TOR :1.000 #0.250 @Nestor`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeywordTuning {
    /// What the decoder adds to each piece of a keyword's path: higher finds it more easily.
    pub boost: f64,
    /// How sure of each piece, from 0 to 1: lower triggers more easily.
    pub threshold: f64,
}

impl KeywordTuning {
    /// The tuning of `sensitivity`, held between 0 and 1.
    pub fn of(sensitivity: f64) -> Self {
        let s = sensitivity.clamp(0.0, 1.0);
        Self { boost: 0.5 + s, threshold: 0.45 - 0.4 * s }
    }
}

/// The household's word and its variants spotted by sherpa-onnx, in a keyword spotting model's
/// folder.
///
/// sherpa-onnx tells no probability, only that every piece of the word cleared its threshold: that
/// threshold, rounded to 3 decimals, is the score sent with the wake, a lower bound. Whichever
/// spelling was heard, the wake says the household's word.
pub struct KeywordWakeWord {
    spotter: KeywordSpotter,
    stream: OnlineStream,
    word: String,
    threshold: f64,
    /// As long as its longest spelling takes to say ([`word_span`]).
    span: Duration,
    /// The frame in floats, kept from one frame to the next.
    samples: Vec<f32>,
}

impl KeywordWakeWord {
    /// Listen for `spec`'s word and variants at its sensitivity with the model in `folder` (its
    /// encoder, decoder and joiner in ONNX, the int8 ones when there are both, and `tokens.txt`). A
    /// variant the model cannot spell is left out (logged); a word it cannot spell is refused.
    pub fn new(folder: impl AsRef<Path>, spec: &WakeWordSpec) -> Result<Self, WakeWordError> {
        let folder = folder.as_ref();
        let word = spec.word.split_whitespace().collect::<Vec<_>>().join(" ");
        let tuning = KeywordTuning::of(spec.sensitivity);
        // What it will send when it hears the word: refused now rather than at each wake.
        crate::wire::wake_word(&word, tuning.threshold).map_err(|error| WakeWordError(error.to_string()))?;
        let tokens = folder.join("tokens.txt");
        let vocabulary = std::fs::read_to_string(&tokens)
            .map_err(|error| WakeWordError(format!("{}: {error}", tokens.display())))?;
        let mut config = KeywordSpotterConfig::default();
        config.model_config.transducer.encoder = Some(part(folder, "encoder")?);
        config.model_config.transducer.decoder = Some(part(folder, "decoder")?);
        config.model_config.transducer.joiner = Some(part(folder, "joiner")?);
        config.model_config.tokens = Some(tokens.display().to_string());
        config.model_config.num_threads = 1;
        config.keywords_score = tuning.boost as f32;
        config.keywords_threshold = tuning.threshold as f32;
        config.keywords_buf = Some(keywords(&word, &spec.variants, tuning, &vocabulary)?);
        let spotter = KeywordSpotter::create(&config)
            .ok_or_else(|| WakeWordError(format!("{}: not a keyword spotting model", folder.display())))?;
        let stream = spotter.create_stream();
        // The score of a wake: the threshold as written on the keyword lines, 3 decimals.
        let threshold = (tuning.threshold * 1000.0).round() / 1000.0;
        let span = word_span(spec, KEYWORDS_DELAY);
        Ok(Self { spotter, stream, word, threshold, span, samples: Vec::new() })
    }
}

impl WakeWord for KeywordWakeWord {
    fn span(&self) -> Duration {
        self.span
    }

    fn hear(&mut self, pcm: &[i16], sample_rate: u32) -> Option<Detection> {
        self.samples.clear();
        self.samples.extend(pcm.iter().map(|&sample| f32::from(sample) / 32_768.0));
        self.stream.accept_waveform(sample_rate as i32, &self.samples);
        let mut found = None;
        while self.spotter.is_ready(&self.stream) {
            self.spotter.decode(&self.stream);
            if self.spotter.get_result(&self.stream).is_some_and(|result| !result.keyword.is_empty()) {
                self.spotter.reset(&self.stream);
                found = Some(Detection { word: self.word.clone(), score: self.threshold });
            }
        }
        found
    }

    fn reset(&mut self) {
        self.stream = self.spotter.create_stream();
    }
}

/// The keywords sherpa-onnx searches for: one line per distinct spelling, the word first, then each
/// variant, all labelled with the word and tuned alike. A variant that cannot be spelled is left out.
fn keywords(word: &str, variants: &[String], tuning: KeywordTuning, vocabulary: &str) -> Result<String, WakeWordError> {
    let mut spellings = vec![spell(word, vocabulary)?];
    for variant in variants {
        match spell(variant, vocabulary) {
            Ok(spelled) if !spellings.contains(&spelled) => spellings.push(spelled),
            Ok(_) => {}
            Err(error) => warn!(variant, %error, "a variant of the wake word left out"),
        }
    }
    let label = word.replace(' ', "_");
    let (boost, threshold) = (tuning.boost, tuning.threshold);
    Ok(spellings
        .iter()
        .map(|pieces| format!("{pieces} :{boost:.3} #{threshold:.3} @{label}"))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Keyword spotting with sherpa-onnx: any word, at once.
pub struct KeywordEngine {
    model: Model,
}

enum Model {
    /// A keyword spotting model's folder.
    Folder(PathBuf),
    /// The default model, fetched into this folder when first needed, then kept.
    Fetched { cache: PathBuf, folder: Mutex<Option<PathBuf>> },
}

impl KeywordEngine {
    /// With the default keyword spotting model ([`KEYWORDS_MODEL`]), fetched into `cache` the first
    /// time a word needs it, checked, and kept there.
    pub fn new(cache: impl Into<PathBuf>) -> Self {
        Self { model: Model::Fetched { cache: cache.into(), folder: Mutex::new(None) } }
    }

    /// With the keyword spotting model in `folder` instead of the default one.
    pub fn with_model(folder: impl Into<PathBuf>) -> Self {
        Self { model: Model::Folder(folder.into()) }
    }

    /// The keyword spotting model's folder, fetched first when needed.
    async fn folder(&self) -> Result<PathBuf, WakeWordError> {
        match &self.model {
            Model::Folder(folder) => Ok(folder.clone()),
            Model::Fetched { cache, folder } => {
                let mut folder = folder.lock().await;
                if let Some(folder) = &*folder {
                    return Ok(folder.clone());
                }
                let fetched = fetch_keywords_model(cache).await?;
                *folder = Some(fetched.clone());
                Ok(fetched)
            }
        }
    }
}

#[async_trait]
impl WakeWordEngine for KeywordEngine {
    async fn build(&self, spec: &WakeWordSpec) -> Result<Box<dyn WakeWord>, WakeWordError> {
        let folder = self.folder().await?;
        let spec = spec.clone();
        match tokio::task::spawn_blocking(move || KeywordWakeWord::new(folder, &spec)).await {
            Ok(built) => built.map(|word| Box::new(word) as Box<dyn WakeWord>),
            Err(error) => Err(WakeWordError(format!("building the detector failed: {error}"))),
        }
    }
}

/// The default keyword spotting model in `cache`: fetched, checked and unpacked when it is not
/// there yet.
async fn fetch_keywords_model(cache: &Path) -> Result<PathBuf, WakeWordError> {
    let folder = cache.join(KEYWORDS_MODEL);
    if folder.join("tokens.txt").is_file() {
        return Ok(folder);
    }
    info!(url = KEYWORDS_MODEL_URL, "fetching the keyword spotting model, once");
    let failed =
        |error: &dyn std::fmt::Display| WakeWordError(format!("cannot fetch the keyword spotting model: {error}"));
    let http = crate::client::http_client(FETCH_TIMEOUT).map_err(|e| failed(&e))?;
    let mut response = http.get(KEYWORDS_MODEL_URL).send().await.map_err(|e| failed(&e))?;
    if !response.status().is_success() {
        return Err(failed(&response.status()));
    }
    let mut archive = Vec::with_capacity(KEYWORDS_MODEL_SIZE);
    while let Some(chunk) = response.chunk().await.map_err(|e| failed(&e))? {
        if archive.len() + chunk.len() > KEYWORDS_MODEL_SIZE {
            return Err(failed(&format!("larger than its {KEYWORDS_MODEL_SIZE} bytes")));
        }
        archive.extend_from_slice(&chunk);
    }
    let digest = crate::codes::sha256(&archive);
    if archive.len() != KEYWORDS_MODEL_SIZE || digest != KEYWORDS_MODEL_SHA256 {
        return Err(failed(&format!("its SHA-256 is {digest}, not {KEYWORDS_MODEL_SHA256}")));
    }
    let cache = cache.to_path_buf();
    let unpacked = tokio::task::spawn_blocking(move || unpack(&archive, &cache)).await;
    match unpacked {
        Ok(Ok(())) => Ok(folder),
        Ok(Err(error)) => Err(failed(&error)),
        Err(error) => Err(failed(&error)),
    }
}

/// The archive (tar in bzip2) unpacked in `cache`, whole or not at all: in a folder of its own, then
/// moved in place.
fn unpack(archive: &[u8], cache: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(cache)?;
    let partial = cache.join(format!(".{}.part", uuid::Uuid::new_v4().simple()));
    let unpacked = tar::Archive::new(bzip2::read::BzDecoder::new(Cursor::new(archive))).unpack(&partial);
    let moved = unpacked.and_then(|()| std::fs::rename(partial.join(KEYWORDS_MODEL), cache.join(KEYWORDS_MODEL)));
    let _ = std::fs::remove_dir_all(&partial);
    moved
}

/// The model file of `part` (encoder, decoder, joiner) in `folder`: its int8 version when there is one.
fn part(folder: &Path, part: &str) -> Result<String, WakeWordError> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(folder)
        .map_err(|error| WakeWordError(format!("{}: {error}", folder.display())))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            name.starts_with(part) && name.ends_with(".onnx")
        })
        .collect();
    // The int8 one first, then by name: the same file on every machine.
    found.sort_by_key(|path| (!path.to_string_lossy().ends_with(".int8.onnx"), path.clone()));
    found
        .first()
        .map(|path| path.display().to_string())
        .ok_or_else(|| WakeWordError(format!("no {part} in {}", folder.display())))
}

/// `word` in the model's pieces (`tokens.txt`: one piece and its id a line): accents dropped (NFD,
/// combining marks removed), upper-cased, each word (between spaces and punctuation other than an
/// apostrophe: "Jean-Luc" is two) marked as one and cut longest piece first: "hey jarvis" is
/// `▁HE Y ▁JA R VI S` for the GigaSpeech model.
fn spell(word: &str, vocabulary: &str) -> Result<String, WakeWordError> {
    let known: BTreeSet<&str> = vocabulary.lines().filter_map(|line| line.split_whitespace().next()).collect();
    let plain: String = word
        .nfd()
        .filter(|&c| !is_combining_mark(c))
        .map(|c| if c.is_alphanumeric() || c == '\'' { c } else { ' ' })
        .collect();
    let mut pieces = Vec::new();
    for part in plain.split_whitespace() {
        let mut rest = format!("{WORD_START}{}", part.to_uppercase());
        while !rest.is_empty() {
            let piece = rest
                .char_indices()
                .map(|(at, c)| &rest[..at + c.len_utf8()])
                .rfind(|piece| known.contains(piece))
                .ok_or_else(|| WakeWordError(format!("the model cannot spell {word:?}")))?
                .to_owned();
            rest.drain(..piece.len());
            pieces.push(piece);
        }
    }
    Ok(pieces.join(" "))
}

/// Voice activity by Earshot.
pub struct EarshotVad {
    detector: Box<earshot::Detector>,
    threshold: f32,
    /// Earshot reads 16 ms at a time: what is left of the frames until then.
    waiting: Vec<f32>,
    /// From a rate that is not a multiple of 16 kHz, carried from one frame to the next.
    resampler: Option<Resampler>,
    speech: bool,
}

impl EarshotVad {
    /// Speech from a score of `threshold`, from 0 to 1.
    pub fn with_threshold(threshold: f32) -> Self {
        Self {
            detector: earshot::Detector::default_boxed(),
            threshold,
            waiting: Vec::new(),
            resampler: None,
            speech: false,
        }
    }

    /// `pcm` at 16 kHz, added to what waits: averaged down from a multiple of it (48 kHz), resampled
    /// otherwise.
    fn down(&mut self, pcm: &[i16], sample_rate: u32) {
        if sample_rate.is_multiple_of(RATE) {
            let step = (sample_rate / RATE) as usize;
            self.waiting.extend(pcm.chunks(step).map(|group| {
                group.iter().map(|&sample| f32::from(sample)).sum::<f32>() / (group.len() as f32 * 32_768.0)
            }));
            return;
        }
        let samples: Vec<f32> = pcm.iter().map(|&sample| f32::from(sample) / 32_768.0).collect();
        Resampler::kept(&mut self.resampler, sample_rate, RATE).process(&samples, &mut self.waiting);
    }
}

impl Default for EarshotVad {
    /// Speech from a score of 0.5, Earshot's default.
    fn default() -> Self {
        Self::with_threshold(0.5)
    }
}

impl VoiceActivity for EarshotVad {
    fn speech(&mut self, pcm: &[i16], sample_rate: u32) -> bool {
        self.down(pcm, sample_rate);
        let (chunks, _) = self.waiting.as_chunks::<{ earshot::FRAME_SIZE }>();
        for chunk in chunks {
            self.speech = self.detector.predict(chunk.as_slice()).as_f32() >= self.threshold;
        }
        let read = chunks.len() * earshot::FRAME_SIZE;
        self.waiting.drain(..read);
        self.speech
    }

    fn reset(&mut self) {
        self.detector.reset();
        self.waiting.clear();
        self.resampler = None;
        self.speech = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earshot_hears_a_recorded_voice_at_every_opus_rate_and_not_the_silence_around_it() {
        let (clip_rate, voice) =
            crate::speech::decode(include_bytes!("../voice/en/i-can-t-reach-nestor-right-now.wav")).unwrap();
        for rate in crate::audio::OPUS_RATES {
            let frame = crate::audio::frame_samples(rate);
            let voice = Resampler::new(clip_rate, rate).pcm(&voice);
            let mut vad = EarshotVad::default();
            let mut heard = |pcm: &[i16]| pcm.chunks(frame).map(|pcm| vad.speech(pcm, rate)).collect::<Vec<_>>();
            let before = heard(&vec![0; frame * 25]);
            let during = heard(&voice);
            assert!(!before.contains(&true), "{rate} Hz: half a second of silence");
            assert!(during.iter().filter(|&&speech| speech).count() * 2 > during.len(), "{rate} Hz: {during:?}");
        }
    }

    /// How often `word` (with `variants`, at `sensitivity`) is spotted in the bundled clip "I can't reach Nestor right
    /// now", followed by a second of silence, and what each spotting says.
    async fn spotted(engine: &KeywordEngine, word: &str, variants: &[&str], sensitivity: f64) -> Vec<Detection> {
        let spec = WakeWordSpec {
            word: word.into(),
            variants: variants.iter().map(|&variant| variant.to_owned()).collect(),
            sensitivity,
            model: None,
        };
        let mut detector = engine.build(&spec).await.unwrap();
        let (rate, mut clip) =
            crate::speech::decode(include_bytes!("../voice/en/i-can-t-reach-nestor-right-now.wav")).unwrap();
        clip.extend(std::iter::repeat_n(0, rate as usize));
        clip.chunks(crate::audio::frame_samples(rate)).filter_map(|frame| detector.hear(frame, rate)).collect()
    }

    #[tokio::test]
    async fn the_default_model_is_fetched_checked_and_spots_the_word_said_and_no_other() {
        // Kept between runs: fetched once per machine (17.6 MB from sherpa-onnx's releases).
        let engine = KeywordEngine::new(std::env::temp_dir().join("nestor-satellite-tests"));
        let heard = spotted(&engine, "Nestor", &["Nester"], 0.5).await;
        assert_eq!(heard.len(), 1, "{heard:?}");
        assert_eq!(heard[0].word, "Nestor");
        assert_eq!(heard[0].score, 0.25, "the threshold at 0.5");
        let heard = spotted(&engine, "Nestor", &[], 0.7).await;
        assert_eq!(heard[0].score, 0.17, "the threshold at 0.7, 3 decimals");
        assert!(spotted(&engine, "Jarvis", &[], 0.5).await.is_empty(), "a word not said");
        assert_eq!(spotted(&engine, "Lucie", &["Nestor"], 0.5).await[0].word, "Lucie", "a variant said: the word told");
        let spec =
            WakeWordSpec { word: "Nestor".into(), variants: vec!["Ri-Nestor".into()], sensitivity: 0.5, model: None };
        let span = engine.build(&spec).await.unwrap().span();
        assert_eq!(span, Duration::from_millis(500 + 130 * 8), "its longest spelling whole: eight letters");
    }

    #[test]
    fn a_word_is_cut_in_the_model_s_pieces_longest_first_without_its_accents() {
        let vocabulary = "<blk> 0\n▁HE 1\nY 2\n▁JA 3\nR 4\nVI 5\nS 6\n▁J 7\nH 8\nE 9\n▁ZO 10\n▁L 11\nU 12\nC 13\n";
        assert_eq!(spell("hey jarvis", vocabulary).unwrap(), "▁HE Y ▁JA R VI S");
        assert_eq!(spell("Zoé", vocabulary).unwrap(), "▁ZO E", "the accent dropped");
        assert_eq!(spell("Je-Luc", vocabulary).unwrap(), "▁J E ▁L U C", "a dash between two words");
        assert!(spell("hey xavier", vocabulary).is_err(), "no piece for X");
    }

    #[test]
    fn the_sensitivity_sets_the_boost_and_the_threshold_as_in_every_sdk() {
        let at = |s: f64| {
            let tuning = KeywordTuning::of(s);
            (format!("{:.3}", tuning.boost), format!("{:.3}", tuning.threshold))
        };
        assert_eq!(at(0.0), ("0.500".into(), "0.450".into()));
        assert_eq!(at(0.5), ("1.000".into(), "0.250".into()), "sherpa-onnx's own defaults");
        assert_eq!(at(1.0), ("1.500".into(), "0.050".into()));
    }

    #[test]
    fn each_distinct_spelling_is_a_line_tuned_and_labelled_with_the_word_and_unspellable_variants_are_left_out() {
        let vocabulary = "<blk> 0\n▁RI 1\nCH 2\nIE 3\nT 4\n▁R 5\nI 6\nC 7\nH 8\n";
        let variants = ["Ritchie".to_owned(), "RICHIE".to_owned(), "Xavier".to_owned(), "Richi".to_owned()];
        let lines = keywords("Richie", &variants, KeywordTuning::of(0.5), vocabulary).unwrap();
        assert_eq!(
            lines,
            "▁RI CH IE :1.000 #0.250 @Richie\n▁RI T CH IE :1.000 #0.250 @Richie\n▁RI CH I :1.000 #0.250 @Richie"
        );
        let label = keywords("hey richie", &[], KeywordTuning::of(1.0), "▁HE 0\nY 1\n▁RI 2\nCH 3\nIE 4\n").unwrap();
        assert_eq!(label, "▁HE Y ▁RI CH IE :1.500 #0.050 @hey_richie");
        assert!(keywords("Xavier", &variants, KeywordTuning::of(0.5), vocabulary).is_err(), "the word itself");
    }
}
