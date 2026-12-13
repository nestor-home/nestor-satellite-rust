//! `nestor-satellite run`: this machine's microphone and speaker as a satellite of a Nestor core, or
//! its terminal (`--text`, `--text-only`: lines typed on stdin, answers printed on stdout).
//!
//!     nestor-satellite run --core http://nestor.local:8471 --room salon
//!     NESTOR_PAIRING_URI=nestor+http://nestor.local:8471/?code=K7QF2M9X nestor-satellite run --room salon
//!     nestor-satellite run --core http://nestor.local:8471 --room bureau --text-only
//!     nestor-satellite run --core http://nestor.local:8471 --room salon --wake-word "Nestor" --wake-variants "Nester"
//!     nestor-satellite run --core http://nestor.local:8471 --room bureau --enter-to-talk
//!
//! Its microphone goes to Nestor only once woken: by the household's word, heard on the device, or by
//! Enter with `--enter-to-talk` (an empty line wakes it, another cuts it off), or right after a
//! question Nestor asks aloud. Nestor puts it back to sleep once the conversation ends or nothing more is
//! said to it. Short cues say what Nestor makes of a turn, never in words: a soft one when it heard you
//! and is at work (`--no-heard-cue` turns it off), a chime when a quick action was done, a low tone
//! when it could not answer. The word, its variants and its sensitivity are the ones Nestor gives,
//! heard by keyword spotting (a sherpa-onnx model fetched once into `~/.cache/nestor-satellite`, or
//! the folder given with `--keywords-model`); `--wake-word`, `--wake-variants` and
//! `--wake-sensitivity` apply until Nestor gives its own.
//!
//! With `--camera` (a V4L2 device such as /dev/video0 on Linux, or `test-pattern`), the people allowed
//! to can also watch through it from Nestor, and with the microphone and speaker call through it.
//! This SDK reads no QR codes: the camera does not pair.
//!
//! Useful on a Raspberry Pi with a USB speakerphone. The first run pairs with the enrollment code
//! it is given (`--pairing-uri`, `--pairing-code`, or their environment variables), else says a
//! device code through the speaker and logs it, to type in Nestor; the token (and the enrollment
//! codes refused, as digests) is then kept in `~/.config/nestor-satellite/<id>.json`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use nestor_satellite::camera::{Camera, TestPattern};
use nestor_satellite::detectors::{EarshotVad, KeywordEngine};
use nestor_satellite::devices::{Microphone, Speaker, device_names};
use nestor_satellite::wire::{DEFAULT_WAKE_SENSITIVITY, WakeSetting};
use nestor_satellite::{
    Device, Enrollment, EnrollmentCode, Error, IDENTIFY, Language, Manifest, Meaning, Observer, PairingUri, Satellite,
    TEXT_INPUT, TokenStore, Use, WakeEngines,
};
use tracing_subscriber::EnvFilter;

/// Run a Nestor satellite on this machine.
#[derive(Parser)]
#[command(name = "nestor-satellite", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)] // parsed once
enum Command {
    /// Run a microphone + speaker satellite, or a text one in this terminal.
    Run(Run),
    /// List the audio devices.
    Devices,
}

#[derive(clap::Args)]
struct Run {
    /// The core's voice server, e.g. http://nestor.local:8471 (default: the pairing URI's).
    #[arg(long, env = "NESTOR_CORE")]
    core: Option<String>,
    /// The pairing URI made in Nestor (nestor+http://host:port/?code=K7QF2M9X): the core and an
    /// enrollment code.
    #[arg(long, env = "NESTOR_PAIRING_URI", conflicts_with = "pairing_code")]
    pairing_uri: Option<PairingUri>,
    /// An enrollment code made in Nestor (K7QF-2M9X), the core given by --core.
    #[arg(long, env = "NESTOR_PAIRING_CODE")]
    pairing_code: Option<EnrollmentCode>,
    /// The language it speaks to people: en or fr (default: from LANG, else en).
    #[arg(long, value_parser = parse_language)]
    language: Option<Language>,
    /// The room the satellite is in (a slug: salon, cuisine…).
    #[arg(long)]
    room: String,
    /// This device's id (default: the host name, as a slug).
    #[arg(long)]
    id: Option<String>,
    /// The device model it declares.
    #[arg(long, default_value = "rust-satellite")]
    model: String,
    /// Its maker, as a slug (optional).
    #[arg(long)]
    brand: Option<String>,
    /// Where the token is kept (default: ~/.config/nestor-satellite/<id>.json).
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Talk in writing too: lines typed on stdin are sent, the assistant's words printed on stdout.
    #[arg(long)]
    text: bool,
    /// Talk in writing only: no microphone, no speaker, no WebRTC.
    #[arg(long, conflicts_with_all = ["text", "test_audio", "input_device", "output_device", "wake_word", "wake_variants", "wake_sensitivity", "keywords_model", "enter_to_talk"])]
    text_only: bool,
    /// Wake on this word (e.g. "Nestor") until Nestor gives the household's.
    #[arg(long, conflicts_with = "test_audio")]
    wake_word: Option<String>,
    /// Other spellings of --wake-word that wake it too, separated by commas (e.g. "Nester,Nestore").
    #[arg(long, requires = "wake_word", value_delimiter = ',')]
    wake_variants: Vec<String>,
    /// How easily --wake-word wakes it, from 0 to 1 (default 0.5; higher: fewer misses, more false wakes).
    #[arg(long, requires = "wake_word", value_parser = sensitivity)]
    wake_sensitivity: Option<f64>,
    /// The folder of a sherpa-onnx keyword spotting model, instead of the default one fetched once.
    #[arg(long, conflicts_with = "test_audio")]
    keywords_model: Option<PathBuf>,
    /// An empty line on stdin wakes it, another cuts it off.
    #[arg(long)]
    enter_to_talk: bool,
    /// No soft cue when Nestor heard you and is at work on it (the cues of an action done and of a
    /// failure still play).
    #[arg(long, conflicts_with_all = ["text_only", "test_audio"])]
    no_heard_cue: bool,
    /// The input device (part of its name; default: the system's).
    #[arg(long)]
    input_device: Option<String>,
    /// The output device (part of its name; default: the system's).
    #[arg(long)]
    output_device: Option<String>,
    /// No sound card: a steady tone for a microphone, the core's voice dropped (conformance runs, CI).
    #[arg(long)]
    test_audio: bool,
    /// Film with this camera when a person opens a session in Nestor, and take the still pictures
    /// asked: a V4L2 device (/dev/video0, Linux) or `test-pattern` (colour bars).
    #[arg(long, conflicts_with = "text_only")]
    camera: Option<String>,
    /// Log more, down to each step of the link (`RUST_LOG` takes precedence).
    #[arg(short, long)]
    verbose: bool,
}

/// A sensitivity, from 0 to 1.
fn sensitivity(value: &str) -> Result<f64, String> {
    match value.parse::<f64>() {
        Ok(sensitivity) if (0.0..=1.0).contains(&sensitivity) => Ok(sensitivity),
        _ => Err(format!("{value} is not a number from 0 to 1")),
    }
}

fn default_id() -> String {
    let host = gethostname::gethostname().to_string_lossy().to_lowercase();
    let first = host.split('.').next().unwrap_or_default();
    let slug: String =
        first.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "satellite" } else { slug };
    slug.chars().take(64).collect()
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Devices => match device_names() {
            Ok((inputs, outputs)) => {
                println!("inputs:");
                inputs.iter().for_each(|name| println!("  {name}"));
                println!("outputs:");
                outputs.iter().for_each(|name| println!("  {name}"));
                ExitCode::SUCCESS
            }
            Err(error) => fail(&error),
        },
        Command::Run(run) => {
            init_logging(run.verbose);
            let language = run.language.unwrap_or_else(Language::from_env);
            let talking = run.enter_to_talk;
            let satellite = match satellite(run, language) {
                Ok(satellite) => satellite,
                Err(error) => return fail(&error),
            };
            let typing = satellite.manifest().declares(TEXT_INPUT);
            if typing || talking {
                follow_stdin(satellite.observer(), language, typing, talking);
            }
            match satellite.run_until(shutdown()).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => fail(&language.describe(&error)),
            }
        }
    }
}

fn satellite(run: Run, language: Language) -> Result<Satellite, String> {
    let id = run.id.unwrap_or_else(default_id);
    let mut device = Device::new(&id, run.model, run.room).map_err(|e| e.to_string())?;
    if let Some(brand) = run.brand {
        device = device.with_brand(brand).map_err(|e| e.to_string())?;
    }
    // No screen: it pairs with an enrollment code, or a device code said through the speaker (bundled
    // clips; not with --test-audio nor --text-only) and read in its log. Text and audio are declared
    // from what is given below.
    let manifest = Manifest::new(device, [IDENTIFY]).map_err(|e| e.to_string())?;
    let tokens = match run.token_file {
        Some(path) => TokenStore::new(path),
        None => TokenStore::new(format!("~/.config/nestor-satellite/{id}.json")),
    };
    let enrollment: Option<Enrollment> = run.pairing_uri.map(Into::into).or(run.pairing_code.map(Into::into));
    let core = match (run.core, enrollment.as_ref().and_then(Enrollment::core)) {
        (Some(core), _) => core,
        (None, Some(core)) => core.to_owned(),
        (None, None) => return Err("give the core's address (--core, NESTOR_CORE) or a pairing URI".to_owned()),
    };
    let mut builder = Satellite::builder(core, manifest, tokens).language(language);
    if let Some(enrollment) = enrollment {
        builder = builder.enrollment(enrollment);
    }
    if run.text || run.text_only {
        builder = builder.text_input().text_display(|text: &str, _last: bool| println!("{text}"));
    }
    if !run.text_only {
        builder = if run.test_audio {
            // A steady tone: no word to hear in it, woken by Enter or by Nestor only.
            builder.test_audio()
        } else {
            let microphone = run.input_device.map_or_else(Microphone::new, Microphone::named);
            let speaker = run.output_device.map_or_else(Speaker::new, Speaker::named);
            let keywords = match run.keywords_model {
                Some(folder) => KeywordEngine::with_model(folder),
                None => KeywordEngine::new(cache_dir()),
            };
            let engines = WakeEngines::new().keywords(keywords);
            builder = builder
                .source(microphone)
                .sink(speaker)
                .cues(Meaning::ALL.into_iter().filter(|m| !(run.no_heard_cue && *m == Meaning::Heard)))
                .wake_engines(engines)
                .vad(EarshotVad::default());
            if let Some(word) = run.wake_word {
                let sensitivity = run.wake_sensitivity.unwrap_or(DEFAULT_WAKE_SENSITIVITY);
                let variants = run.wake_variants.iter().map(|variant| variant.trim()).filter(|v| !v.is_empty());
                let word = WakeSetting::new(word, variants, sensitivity).map_err(|error| error.to_string())?;
                builder = builder.wake_word(word);
            }
            builder
        };
    }
    if let Some(camera) = run.camera {
        builder = builder.camera(camera_named(&camera)?);
    }
    builder.build().map_err(|error: Error| language.describe(&error))
}

/// Where the default keyword spotting model is kept: `$XDG_CACHE_HOME/nestor-satellite`, else
/// `~/.cache/nestor-satellite`.
fn cache_dir() -> PathBuf {
    let home = || std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache"));
    let cache = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or_else(home).unwrap_or_else(|| ".".into());
    cache.join("nestor-satellite")
}

/// The camera `name` designates: `test-pattern`, or a V4L2 device on Linux.
fn camera_named(name: &str) -> Result<Box<dyn Camera>, String> {
    if name == "test-pattern" {
        return Ok(Box::new(TestPattern::default()));
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(nestor_satellite::camera::V4l2Camera::new(name)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(format!("{name}: cameras are read through V4L2, on Linux; elsewhere only test-pattern"))
    }
}

/// The lines typed on stdin, until it ends (the satellite goes on): with `typing`, each line is sent
/// as typed text; with `talking`, an empty line (any line without `typing`) wakes the satellite, or
/// cuts it off when awake.
fn follow_stdin(observer: Observer, language: Language, typing: bool, talking: bool) {
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let line = line.trim();
            if talking && (line.is_empty() || !typing) {
                // Refused, the satellite says why in its log.
                let toggled =
                    if observer.engaged().contains(&Use::Voice) { observer.cancel() } else { observer.wake() };
                if let Err(error) = toggled {
                    tracing::warn!("{}", language.describe(&error));
                }
                continue;
            }
            if line.is_empty() {
                continue;
            }
            match observer.input_text(line) {
                Ok(true) => {}
                Ok(false) => tracing::warn!("not connected to the core: the line was not sent"),
                Err(error) => tracing::warn!(%error, "the line was not sent"),
            }
        }
    });
}

fn parse_language(tag: &str) -> Result<Language, String> {
    Language::parse(tag).ok_or_else(|| format!("{tag:?}: the languages are en and fr"))
}

fn init_logging(verbose: bool) {
    // webrtc-rs logs every unreachable candidate as an error: the SDK reports what matters.
    // The device code and pairing steps are logged at info: they are how a headless device is paired.
    let default = if verbose { "off,nestor_satellite=debug" } else { "off,nestor_satellite=info" };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
}

/// Ctrl-C, or SIGTERM (systemd, the conformance suite) on Unix.
async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn fail(error: &dyn std::fmt::Display) -> ExitCode {
    eprintln!("nestor-satellite: {error}");
    ExitCode::FAILURE
}
