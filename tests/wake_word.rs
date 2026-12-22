//! The household's wake word (W7) against a fake core: the word, variants and sensitivity of
//! `welcome.wake` and of `intent.wake_word`, a model fetched only for a format the device has an
//! engine for, with the token, checked and kept by its digest, keyword spotting when the model cannot
//! be used, and `observation.wake_word` as it turned out.
#![cfg(feature = "voice")]
#![allow(clippy::unwrap_used)] // test helpers fail loudly

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use nestor_satellite::wire::WakeSetting;
use nestor_satellite::{
    Detection, Device, IDENTIFY, Language, Manifest, Satellite, SatelliteBuilder, TokenStore, VoiceActivity,
    WakeEngines, WakeWord, WakeWordEngine, WakeWordError, WakeWordSpec,
};
use serde_json::{Value, json};
use support::{FakeCore, tokens, wait_for};

/// What the engines were asked to build, in order.
type Asked = Arc<Mutex<Vec<String>>>;

/// An engine that notes each spec it builds (`keywords Nestor [Nester] 0.7`, `livekit-v2 Nestor <the
/// model file's bytes>`) and builds a detector that never hears anything; it fails when `broken`.
#[derive(Clone)]
struct Noting {
    name: &'static str,
    asked: Asked,
    broken: bool,
}

struct Deaf;

impl WakeWord for Deaf {
    fn hear(&mut self, _pcm: &[i16], _sample_rate: u32) -> Option<Detection> {
        None
    }
}

#[async_trait]
impl WakeWordEngine for Noting {
    async fn build(&self, spec: &WakeWordSpec) -> Result<Box<dyn WakeWord>, WakeWordError> {
        let noted = match &spec.model {
            Some(model) => {
                assert_eq!(model.format, self.name);
                let bytes = String::from_utf8(std::fs::read(&model.path).unwrap()).unwrap();
                format!("{} {} {bytes}", self.name, spec.word)
            }
            None => format!("{} {} {:?} {}", self.name, spec.word, spec.variants, spec.sensitivity),
        };
        self.asked.lock().unwrap().push(noted);
        if self.broken {
            return Err(WakeWordError("not a streaming wake word model".into()));
        }
        Ok(Box::new(Deaf))
    }
}

/// Keyword spotting, and an engine for `livekit-v2` models (broken when `broken_model`), noting into
/// the same list.
fn engines(broken_model: bool) -> (WakeEngines, Asked) {
    let asked = Asked::default();
    let keywords = Noting { name: "keywords", asked: asked.clone(), broken: false };
    let model = Noting { name: "livekit-v2", asked: asked.clone(), broken: broken_model };
    (WakeEngines::new().keywords(keywords).model("livekit-v2", model), asked)
}

fn asked(asked: &Asked) -> Vec<String> {
    asked.lock().unwrap().clone()
}

fn builder(url: &str, tokens: &TokenStore) -> SatelliteBuilder {
    let device = Device::new("enceinte-salon", "raspberry-pi-4", "salon").unwrap();
    Satellite::builder(url, Manifest::new(device, [IDENTIFY]).unwrap(), tokens.clone())
        .language(Language::En)
        .backoff(Duration::from_millis(20), Duration::from_millis(40))
        .test_audio()
        .vad(Speaking)
}

/// Hears speech in every frame.
struct Speaking;

impl VoiceActivity for Speaking {
    fn speech(&mut self, _pcm: &[i16], _sample_rate: u32) -> bool {
        true
    }
}

fn paired(url: &str) -> (tempfile::TempDir, TokenStore) {
    let (dir, tokens) = tokens();
    tokens.save(url, "enceinte-salon", "nst1_p0").unwrap();
    (dir, tokens)
}

fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn reported(core: &FakeCore) -> Vec<Value> {
    core.received_of("observation.wake_word").into_iter().map(|m| m["payload"].clone()).collect()
}

/// The household's `word` at the default sensitivity, with `model` when given.
fn wake(word: &str, model: Option<Value>) -> Value {
    let mut wake = json!({"word": word, "variants": [], "sensitivity": 0.5});
    if let Some(model) = model {
        wake["model"] = model;
    }
    wake
}

const MODEL: &[u8] = b"a model trained for Nestor";

fn model(format: &str) -> Value {
    json!({"format": format, "sha256": sha256(MODEL), "size": MODEL.len()})
}

#[tokio::test]
async fn the_word_given_on_the_device_is_heard_until_the_core_gives_the_household_s_and_only_that_is_reported() {
    let given = json!({"word": "Richie", "variants": ["Ritchie", "Richi"], "sensitivity": 0.7});
    let script = vec![support::envelope("intent.wake_word", "i-1", given)];
    let (url, core) = FakeCore { script, script_after: Duration::from_millis(200), ..Default::default() }.serve().await;
    let (_dir, tokens) = paired(&url);
    let (engines, noted) = engines(false);
    let local = WakeSetting::new("hey jarvis", ["hey jarvice"], 0.2).unwrap();
    let satellite = builder(&url, &tokens).wake_engines(engines).wake_word(local).build().unwrap();
    satellite.run_until(wait_for(|| !reported(&core).is_empty())).await.unwrap();

    assert_eq!(
        asked(&noted),
        [r#"keywords hey jarvis ["hey jarvice"] 0.2"#, r#"keywords Richie ["Ritchie", "Richi"] 0.7"#],
        "the core's word, variants and sensitivity replace the device's"
    );
    assert_eq!(reported(&core), [json!({"word": "Richie", "engine": "keywords"})]);
    let acked: Vec<Value> = core.received_of("ack").iter().map(|a| a["payload"]["of"].clone()).collect();
    assert_eq!(acked, [json!("i-1")]);
}

#[tokio::test]
async fn a_model_of_a_supported_format_is_fetched_with_the_token_checked_kept_by_its_digest_and_heard_with() {
    let digest = sha256(MODEL);
    let closes = std::collections::VecDeque::from([1001]).into();
    let core = FakeCore {
        wake: Some(wake("Nestor", Some(model("livekit-v2")))),
        wake_models: [(digest.clone(), MODEL.to_vec())].into(),
        closes,
        close_after: Duration::from_millis(300),
        ..Default::default()
    };
    let (url, core) = core.serve().await;
    let (dir, tokens) = paired(&url);
    let (engines, noted) = engines(false);
    let satellite = builder(&url, &tokens).wake_engines(engines.clone()).build().unwrap();
    satellite.run_until(wait_for(|| reported(&core).len() == 2)).await.unwrap();

    let used = json!({"word": "Nestor", "engine": "model"});
    assert_eq!(reported(&core), [used.clone(), used], "reported again on the next link");
    assert_eq!(asked(&noted), ["livekit-v2 Nestor a model trained for Nestor"], "built once");
    assert_eq!(*core.model_fetches.lock().unwrap(), [("nst1_p0".to_owned(), digest.clone())], "fetched once");
    assert_eq!(std::fs::read(dir.path().join("wake-models").join(&digest)).unwrap(), MODEL);

    // Started again, the kept model is used without fetching it.
    let satellite = builder(&url, &tokens).wake_engines(engines).build().unwrap();
    satellite.run_until(wait_for(|| reported(&core).len() == 3)).await.unwrap();
    assert_eq!(core.model_fetches.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_model_that_cannot_be_used_is_reported_and_the_same_word_is_heard_by_keyword_spotting() {
    let digest = sha256(MODEL);
    let other = b"something else entirely!!!".to_vec(); // the same size, another digest
    assert_eq!(other.len(), MODEL.len());
    type Case = (&'static str, Option<Vec<u8>>, bool, &'static str);
    let cases: [Case; 4] = [
        ("not the file announced", Some(other), false, "SHA-256"),
        ("larger than announced", Some([MODEL, b"!"].concat()), false, "larger"),
        ("not on the core", None, false, "404"),
        ("not a model the engine can load", Some(MODEL.to_vec()), true, "not a streaming wake word model"),
    ];
    for (what, served, broken_model, why) in cases {
        let given = json!({"word": "Nestor", "variants": ["Nester"], "sensitivity": 0.3, "model": model("livekit-v2")});
        let wake_models = served.map(|served| [(digest.clone(), served)].into()).unwrap_or_default();
        let (url, core) = FakeCore { wake: Some(given), wake_models, ..Default::default() }.serve().await;
        let (dir, tokens) = paired(&url);
        let (engines, noted) = engines(broken_model);
        let satellite = builder(&url, &tokens).wake_engines(engines).build().unwrap();
        satellite.run_until(wait_for(|| !reported(&core).is_empty())).await.unwrap();

        let report = &reported(&core)[0];
        assert_eq!((&report["word"], &report["engine"]), (&json!("Nestor"), &json!("keywords")), "{what}");
        let error = report["error"].as_str().unwrap();
        assert!(error.contains(why), "{what}: {error}");
        assert_eq!(asked(&noted).last().unwrap(), r#"keywords Nestor ["Nester"] 0.3"#, "{what}");
        if !broken_model {
            assert_eq!(asked(&noted).len(), 1, "{what}: an unchecked file is never loaded");
            assert!(!dir.path().join("wake-models").join(&digest).exists(), "{what}: an unchecked file is never kept");
        }
    }
}

#[tokio::test]
async fn a_model_of_a_format_without_an_engine_is_not_fetched_and_keyword_spotting_hears_the_word() {
    let digest = sha256(MODEL);
    let core = FakeCore {
        wake: Some(wake("Nestor", Some(model("openwakeword")))),
        wake_models: [(digest, MODEL.to_vec())].into(),
        ..Default::default()
    };
    let (url, core) = core.serve().await;
    let (_dir, tokens) = paired(&url);
    let (engines, noted) = engines(false);
    let satellite = builder(&url, &tokens).wake_engines(engines).build().unwrap();
    satellite.run_until(wait_for(|| !reported(&core).is_empty())).await.unwrap();

    let error = r#"no engine for wake word models of format "openwakeword""#;
    assert_eq!(reported(&core), [json!({"word": "Nestor", "engine": "keywords", "error": error})]);
    assert!(core.model_fetches.lock().unwrap().is_empty(), "never fetched");
    assert_eq!(asked(&noted), [r#"keywords Nestor [] 0.5"#]);
}

#[tokio::test]
async fn a_device_without_engines_reports_that_nothing_hears_the_word() {
    let (url, core) = FakeCore { wake: Some(wake("Nestor", None)), ..Default::default() }.serve().await;
    let (_dir, tokens) = paired(&url);
    let satellite = builder(&url, &tokens).build().unwrap();
    satellite.run_until(wait_for(|| !reported(&core).is_empty())).await.unwrap();
    assert_eq!(reported(&core), [json!({"word": "Nestor", "engine": "none"})]);
}

#[tokio::test]
async fn a_device_without_engines_given_a_model_says_which_format_it_cannot_read() {
    let (url, core) =
        FakeCore { wake: Some(wake("Nestor", Some(model("livekit-v2")))), ..Default::default() }.serve().await;
    let (_dir, tokens) = paired(&url);
    let satellite = builder(&url, &tokens).build().unwrap();
    satellite.run_until(wait_for(|| !reported(&core).is_empty())).await.unwrap();
    let error = r#"no engine for wake word models of format "livekit-v2""#;
    assert_eq!(reported(&core), [json!({"word": "Nestor", "engine": "none", "error": error})]);
    assert!(core.model_fetches.lock().unwrap().is_empty(), "never fetched");
}

#[tokio::test]
async fn a_device_not_allowed_its_microphone_ignores_the_word() {
    let script = vec![support::envelope("intent.wake_word", "i-1", wake("Richie", None))];
    let core = FakeCore { script, withheld: vec!["audio.capture"], ..Default::default() };
    let (url, core) = core.serve().await;
    let (_dir, tokens) = paired(&url);
    let (engines, noted) = engines(false);
    let satellite = builder(&url, &tokens).wake_engines(engines).build().unwrap();
    let acked_then_a_while = async {
        wait_for(|| core.received_of("ack").len() == 1).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    satellite.run_until(acked_then_a_while).await.unwrap();
    assert!(asked(&noted).is_empty());
    assert!(reported(&core).is_empty());
}
