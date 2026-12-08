//! The household's wake word, rule W7 of `nestor.satellite/1` (feature `voice`): one word for every
//! satellite, with its written variants and its sensitivity, given by the core in `welcome.wake` and
//! again in `intent.wake_word` when anything in it changes.
//!
//! With a dedicated model of a format the device has an engine for, the device fetches it from the
//! core (`GET /satellites/{device_id}/wake-model/{sha256}`, its token as bearer), checks its size and
//! SHA-256, keeps it on disk by its digest and never loads a file it has not checked. A model of
//! another format is not fetched. When the model cannot be used, the same word and variants are
//! heard by keyword spotting. Each setting applied is reported in `observation.wake_word`: the engine
//! that listens and why the model could not be used. Until the core gives a word, the one given on
//! the device (`--wake-word`) is listened for, and not reported.
//!
//! Engines build their detectors in their own time, never on the link: one setting at a time, the
//! last asked wins.

use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::{Client, StatusCode};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::client::Outlet;
use crate::i18n::Language;
use crate::protocol::{AUDIO_CAPTURE, WakeEngine};
use crate::wake::{Gate, ModelFile, WakeEngines, WakeWord, WakeWordSpec};
use crate::wire::{self, WakeModel, WakeSetting};

/// How long fetching a model may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// Where the core's models are fetched from, with the link's token.
#[derive(Clone)]
pub(crate) struct Fetch {
    pub(crate) http: Client,
    pub(crate) core: String,
    pub(crate) device_id: String,
    pub(crate) token: String,
}

/// A word to listen for.
#[derive(Clone)]
enum Asked {
    /// Given on the device until the core gives one: not reported.
    Local(WakeSetting),
    /// The household's, from the core: reported.
    Core { setting: WakeSetting, fetch: Fetch },
}

/// What listens for a word, as it turned out.
struct Applied {
    detector: Option<Box<dyn WakeWord>>,
    engine: WakeEngine,
    error: Option<String>,
}

/// The household's wake word on this device: asked by the link, applied by [`run`](Self::run).
pub(crate) struct Words {
    engines: WakeEngines,
    /// Where the core's models are kept, by digest.
    models: PathBuf,
    asked: watch::Sender<Option<Asked>>,
    language: Language,
}

impl Words {
    /// The word of `engines`, the core's models kept in `models`; `local` is listened for until the
    /// core gives its own.
    pub(crate) fn new(engines: WakeEngines, models: PathBuf, local: Option<WakeSetting>, language: Language) -> Self {
        Self { engines, models, asked: watch::Sender::new(local.map(Asked::Local)), language }
    }

    /// The core gave the household's word (`welcome.wake`, `intent.wake_word`): listen for it, and
    /// say so. Returns at once.
    pub(crate) fn ask(&self, setting: WakeSetting, fetch: Fetch) {
        self.asked.send_replace(Some(Asked::Core { setting, fetch }));
    }

    /// For the satellite's life: each setting asked built by the engines and handed to `gate`, the
    /// core's reported through `outlet`. A setting asked again as it was applied (the next link's
    /// welcome) is not built again, only reported.
    pub(crate) async fn run(&self, gate: &Gate, outlet: &dyn Outlet) {
        let mut asked = self.asked.subscribe();
        asked.mark_changed();
        // The core's last setting applied without an error, and how.
        let mut current: Option<(WakeSetting, WakeEngine)> = None;
        while asked.changed().await.is_ok() {
            let Some(next) = asked.borrow_and_update().clone() else { continue };
            match next {
                Asked::Local(setting) => {
                    let applied = self.apply(&setting, None).await;
                    current = None;
                    self.listen(gate, &setting.word, applied);
                }
                Asked::Core { setting, fetch } => {
                    if let Some((applied, engine)) = &current
                        && *applied == setting
                    {
                        self.report(outlet, &setting.word, *engine, None);
                        continue;
                    }
                    let applied = self.apply(&setting, Some(&fetch)).await;
                    let (engine, error) = (applied.engine, applied.error.clone());
                    self.listen(gate, &setting.word, applied);
                    current = error.is_none().then(|| (setting.clone(), engine));
                    self.report(outlet, &setting.word, engine, error.as_deref());
                }
            }
        }
    }

    /// The detector of `setting`: by its model when there is one, its format has an engine and it
    /// can be fetched, checked and loaded; else by keyword spotting on the same word and variants;
    /// why the model could not be used.
    async fn apply(&self, setting: &WakeSetting, fetch: Option<&Fetch>) -> Applied {
        let mut spec = WakeWordSpec {
            word: setting.word.clone(),
            variants: setting.variants.clone(),
            sensitivity: setting.sensitivity,
            model: None,
        };
        let mut error = None;
        if let (Some(model), Some(fetch)) = (&setting.model, fetch) {
            match self.engines.model_engine(&model.format) {
                None => error = Some(format!("no engine for wake word models of format {:?}", model.format)),
                Some(engine) => match self.fetched(model, fetch).await {
                    Err(why) => error = Some(why),
                    Ok(path) => {
                        spec.model = Some(ModelFile { format: model.format.clone(), path });
                        match engine.build(&spec).await {
                            Ok(detector) => {
                                return Applied { detector: Some(detector), engine: WakeEngine::Model, error: None };
                            }
                            Err(why) => error = Some(format!("cannot load the model: {}", why.0)),
                        }
                        spec.model = None;
                    }
                },
            }
        }
        let Some(keywords) = self.engines.keyword_engine() else {
            return Applied { detector: None, engine: WakeEngine::None, error };
        };
        match keywords.build(&spec).await {
            Ok(detector) => Applied { detector: Some(detector), engine: WakeEngine::Keywords, error },
            Err(why) => {
                let error = match error {
                    Some(model) => format!("{model}; keyword spotting: {}", why.0),
                    None => format!("keyword spotting: {}", why.0),
                };
                Applied { detector: None, engine: WakeEngine::None, error: Some(error) }
            }
        }
    }

    /// Hand `applied` to the gate, and say what listens.
    fn listen(&self, gate: &Gate, word: &str, applied: Applied) {
        let engine = applied.engine.as_str();
        match &applied.error {
            Some(error) => {
                let args = [("word", word.into()), ("engine", engine.into()), ("error", error.clone().into())];
                warn!("{}", self.language.say("wake-word-degraded", &args));
            }
            None => {
                info!("{}", self.language.say("wake-word-applied", &[("word", word.into()), ("engine", engine.into())]))
            }
        }
        gate.listen_for(applied.detector);
    }

    fn report(&self, outlet: &dyn Outlet, word: &str, engine: WakeEngine, error: Option<&str>) {
        match wire::wake_word_engine(word, engine, error) {
            Ok(message) => {
                if !outlet.offer(AUDIO_CAPTURE, message) {
                    debug!("observation.wake_word not sent: no link, or audio.capture not allowed");
                }
            }
            Err(error) => warn!(%error, "observation.wake_word not sent"),
        }
    }

    /// The model `model`, checked, from the disk when it was fetched before, else from the core.
    async fn fetched(&self, model: &WakeModel, fetch: &Fetch) -> Result<PathBuf, String> {
        let path = self.models.join(&model.sha256);
        if let Ok(bytes) = tokio::fs::read(&path).await {
            if checked(&bytes, model).is_ok() {
                return Ok(path);
            }
            warn!(path = %path.display(), "a kept wake word model does not match its digest: fetched again");
        }
        let bytes = download(model, fetch).await?;
        checked(&bytes, model)?;
        keep(&self.models, &path, &bytes).await.map_err(|error| format!("cannot keep the model: {error}"))?;
        Ok(path)
    }
}

/// The model's bytes from the core, `model.size` at most.
async fn download(model: &WakeModel, fetch: &Fetch) -> Result<Vec<u8>, String> {
    let url = format!("{}/satellites/{}/wake-model/{}", fetch.core, fetch.device_id, model.sha256);
    let mut response = fetch
        .http
        .get(&url)
        .bearer_auth(&fetch.token)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .map_err(|error| format!("cannot fetch the model: {error}"))?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND => return Err("the core does not have this model (404)".into()),
        StatusCode::FORBIDDEN => return Err("the core refused the model to this device (403)".into()),
        status => return Err(format!("the core answered {status} for the model")),
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| format!("cannot fetch the model: {error}"))? {
        if (bytes.len() + chunk.len()) as u64 > model.size {
            return Err(format!("the model is larger than its {} bytes", model.size));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Whether `bytes` are `model`: its size and its SHA-256.
fn checked(bytes: &[u8], model: &WakeModel) -> Result<(), String> {
    if bytes.len() as u64 != model.size {
        return Err(format!("the model has {} bytes, not {}", bytes.len(), model.size));
    }
    let digest = crate::codes::sha256(bytes);
    if digest != model.sha256 {
        return Err(format!("the model's SHA-256 is {digest}, not {}", model.sha256));
    }
    Ok(())
}

/// Write `bytes` at `path` in `dir`, whole or not at all.
async fn keep(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    let partial = path.with_extension(format!("{}.part", uuid::Uuid::new_v4().simple()));
    tokio::fs::write(&partial, bytes).await?;
    tokio::fs::rename(&partial, path).await
}
