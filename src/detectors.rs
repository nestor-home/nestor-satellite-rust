//! What listens on the device while it sleeps (feature `wake`), with permissive licences only:
//!
//! - [`KeywordWakeWord`]: a wake word spotted by sherpa-onnx (<https://github.com/k2-fsa/sherpa-onnx>,
//!   Apache-2.0), any word the model can spell, e.g. "hey jarvis", in the folder of a keyword
//!   spotting model such as `sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01` (English,
//!   Apache-2.0):
//!
//!   ```sh
//!   curl -L https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2 | tar xj
//!   ```
//!
//!   sherpa-onnx's build script fetches its prebuilt static library (with ONNX Runtime) for macOS and
//!   Linux, x86_64 and arm64, from its GitHub releases.
//! - [`EarshotVad`]: voice activity by Earshot (<https://github.com/pykeio/earshot>, MIT or
//!   Apache-2.0), pure Rust, its small network embedded.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sherpa_onnx::{KeywordSpotter, KeywordSpotterConfig, OnlineStream};
use thiserror::Error;

use crate::audio::Resampler;
use crate::wake::{Detection, VoiceActivity, WakeWord};

/// The rate Earshot reads.
const RATE: u32 = 16_000;
/// What Earshot reads at a time: 16 ms at 16 kHz.
const EARSHOT_CHUNK: usize = 256;
/// How the model marks the start of a word.
const WORD_START: char = '▁';

/// A wake word that cannot be listened for.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("wake word: {0}")]
pub struct WakeWordError(pub String);

/// A wake word spotted by sherpa-onnx, in a keyword spotting model's folder.
///
/// sherpa-onnx tells no probability, only that every piece of the word cleared its threshold: that
/// threshold is the score sent with the wake, a lower bound.
pub struct KeywordWakeWord {
    spotter: KeywordSpotter,
    stream: OnlineStream,
    word: String,
    threshold: f32,
    /// The frame in floats, kept from one frame to the next.
    samples: Vec<f32>,
}

impl KeywordWakeWord {
    /// Listen for `word` (as people say it: "hey jarvis") with the model in `folder` (its encoder,
    /// decoder and joiner in ONNX, the int8 ones when there are both, and `tokens.txt`).
    /// `threshold`: how sure each piece of the word must be, from 0 to 1 (default 0.25, sherpa-onnx's).
    pub fn new(folder: impl AsRef<Path>, word: &str, threshold: Option<f32>) -> Result<Self, WakeWordError> {
        let folder = folder.as_ref();
        let word = word.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let threshold = threshold.unwrap_or(0.25);
        // What it will send when it hears the word: refused now rather than at each wake.
        crate::wire::wake_word(&word, f64::from(threshold)).map_err(|error| WakeWordError(error.to_string()))?;
        let tokens = folder.join("tokens.txt");
        let vocabulary = std::fs::read_to_string(&tokens)
            .map_err(|error| WakeWordError(format!("{}: {error}", tokens.display())))?;
        let pieces = spell(&word, &vocabulary)?;
        let mut config = KeywordSpotterConfig::default();
        config.model_config.transducer.encoder = Some(part(folder, "encoder")?);
        config.model_config.transducer.decoder = Some(part(folder, "decoder")?);
        config.model_config.transducer.joiner = Some(part(folder, "joiner")?);
        config.model_config.tokens = Some(tokens.display().to_string());
        config.model_config.num_threads = 1;
        config.keywords_threshold = threshold;
        config.keywords_buf = Some(format!("{pieces} @{}", word.replace(' ', "_")));
        let spotter = KeywordSpotter::create(&config)
            .ok_or_else(|| WakeWordError(format!("{}: not a keyword spotting model", folder.display())))?;
        let stream = spotter.create_stream();
        Ok(Self { spotter, stream, word, threshold, samples: Vec::new() })
    }
}

impl WakeWord for KeywordWakeWord {
    /// Measured on a synthetic voice (Kokoro): "hey jarvis" spotted 0.32 s after its end.
    fn delay(&self) -> Duration {
        Duration::from_millis(400)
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
                found = Some(Detection { word: self.word.clone(), score: f64::from(self.threshold) });
            }
        }
        found
    }

    fn reset(&mut self) {
        self.stream = self.spotter.create_stream();
    }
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

/// `word` in the model's pieces (`tokens.txt`: one piece and its id a line), each word marked as one
/// and cut longest piece first: "hey jarvis" is `▁HE Y ▁JA R VI S` for the GigaSpeech model.
fn spell(word: &str, vocabulary: &str) -> Result<String, WakeWordError> {
    let known: BTreeSet<&str> = vocabulary.lines().filter_map(|line| line.split_whitespace().next()).collect();
    let mut pieces = Vec::new();
    for part in word.split(' ') {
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
        Self { detector: Box::default(), threshold, waiting: Vec::new(), resampler: None, speech: false }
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
        let (chunks, _) = self.waiting.as_chunks::<EARSHOT_CHUNK>();
        for chunk in chunks {
            self.speech = self.detector.predict_f32(chunk) >= self.threshold;
        }
        let read = chunks.len() * EARSHOT_CHUNK;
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

    #[test]
    fn a_word_is_cut_in_the_model_s_pieces_longest_first() {
        let vocabulary = "<blk> 0\n▁HE 1\nY 2\n▁JA 3\nR 4\nVI 5\nS 6\n▁J 7\nH 8\nE 9\n";
        assert_eq!(spell("hey jarvis", vocabulary).unwrap(), "▁HE Y ▁JA R VI S");
        assert!(spell("hey zoe", vocabulary).is_err(), "no piece for Z");
    }
}
