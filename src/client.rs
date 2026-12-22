//! A satellite's life: pair once, then hold its link to the core, reconnecting when it drops.
//!
//! The link is one WebSocket (`/satellites/{device_id}/link`) that carries every message: `hello`
//! (manifest and token) then `welcome`, intents (acknowledged), observations and typed text. With
//! the `voice` feature, a device allowed audio also offers WebRTC once welcomed, for audio only, when
//! the core talks (`welcome.voice`). Sessions a person opens to watch or call through the device, and
//! still pictures, follow the rules of [`crate::sessions`]. The microphone goes to the core only
//! while the device is awake, from its wake word or [`Observer::wake`] to the core's `intent.sleep`
//! (`crate::wake`); the word is the household's, given by the core (`crate::words`). With an [`Updater`], it reports and installs newer versions of its software
//! ([`crate::update`]). With [`Tool`]s, it answers the assistant's calls ([`crate::tools`]). What
//! occupies the device (awake, a call, a live view, a picture, a tool) is told to the body as one set
//! ([`Body::engaged`]).

use std::collections::{BTreeSet, HashSet};
use std::future::{Future, pending};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tracing::{debug, info, warn};

#[cfg(feature = "voice")]
use crate::audio::{AudioSink, AudioSource, Drain, ToneSource};
use crate::body::{Body, NoBody, Use};
use crate::codes::{Enrollment, EnrollmentCode, base_url};
use crate::dispatch::{Dispatcher, Outcome};
use crate::engaged::Engagement;
use crate::error::{Error, Result};
use crate::i18n::{CORE_UNREACHABLE, Language};
use crate::pairing::{Display, Enroller, Handed, Pairing, Presenter, TokenStore, Voice, code_for};
use crate::protocol::{self, EnrollmentMethod, Manifest, PairingMethod, Waking};
use crate::sessions::{MediaIndicator, MediaLink, MediaSessions, VoiceHold};
use crate::text::TextDisplay;
use crate::tools::{self, TOOL_TIMEOUT, Tool, Tools};
use crate::update::{GRACE, Restart, Updater, Updates};
use crate::voice::{Audio, Fetch, Gate, RecordedVoice, VoiceSetup};
#[cfg(feature = "voice")]
use crate::wake::{VoiceActivity, WakeEngines};
use crate::wire::{self, Welcome};

/// Where an enrollment code handed in is waiting for the pairing in progress.
type Slot = Arc<StdMutex<Option<mpsc::UnboundedSender<Handed>>>>;

/// The environment variable holding a pairing URI (`nestor+http://host:port/?code=K7QF2M9X`).
pub const PAIRING_URI_ENV: &str = "NESTOR_PAIRING_URI";
/// The environment variable holding an enrollment code alone (`K7QF-2M9X`), the core's address
/// being given separately.
pub const PAIRING_CODE_ENV: &str = "NESTOR_PAIRING_CODE";

/// The core closes a link with these (L2, L4, L5).
const OFF_CONTRACT: u16 = 4400;
const TOKEN_REFUSED: u16 = 4401;
const REPLACED: u16 = 4409;
/// The core pings every 20 s: this long without hearing from it, the link is lost (L4).
const LINK_SILENCE: Duration = Duration::from_secs(60);
/// How long opening the WebSocket may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A satellite of a Nestor core. Build it with [`Satellite::builder`], then [`run`](Self::run) it.
pub struct Satellite {
    core: String,
    manifest: Manifest,
    tokens: TokenStore,
    body: Arc<dyn Body>,
    text: Option<Arc<dyn TextDisplay>>,
    indicator: Option<Arc<dyn MediaIndicator>>,
    presenter: Presenter,
    voice: VoiceSetup,
    /// The device code is said through the sink with the bundled clips.
    speaks: bool,
    /// The meanings of `intent.acknowledge` the speaker plays a cue for.
    cues: BTreeSet<protocol::Meaning>,
    configured: StdMutex<Option<Handed>>,
    refused: StdMutex<HashSet<EnrollmentCode>>,
    slot: Slot,
    poll: Duration,
    backoff: Backoff,
    welcome_timeout: Duration,
    link_silence: Duration,
    shared: Arc<Shared>,
    updates: Option<Arc<Updates>>,
    tools: Arc<Tools>,
}

/// Configures a [`Satellite`].
pub struct SatelliteBuilder {
    satellite: Satellite,
    enrollment: Option<(Enrollment, EnrollmentMethod)>,
    accepted: BTreeSet<EnrollmentMethod>,
    /// The driver sends typed text through the [`Observer`].
    typed: bool,
    updater: Option<Arc<dyn Updater>>,
    restart: Option<Restart>,
    update_grace: Duration,
    tools: Vec<Tool>,
}

impl Satellite {
    /// A satellite of the core at `core` (`http://nestor.local:8471`), keeping its token in `tokens`.
    ///
    /// The manifest declares what the device does beyond talking (`device.identify`, expressions,
    /// observations…); the builder declares `text.*` and `audio.*` from what it is given.
    pub fn builder(core: impl Into<String>, manifest: Manifest, tokens: TokenStore) -> SatelliteBuilder {
        SatelliteBuilder {
            satellite: Satellite {
                core: core.into(),
                manifest,
                tokens,
                body: Arc::new(NoBody),
                text: None,
                indicator: None,
                presenter: Presenter { display: None, voice: None, speech: None, language: Language::from_env() },
                voice: VoiceSetup::default(),
                speaks: false,
                cues: protocol::Meaning::ALL.into(),
                configured: StdMutex::new(None),
                refused: StdMutex::new(HashSet::new()),
                slot: Arc::new(StdMutex::new(None)),
                poll: Duration::from_secs(1),
                backoff: Backoff::new(Duration::from_millis(500), Duration::from_secs(30)),
                welcome_timeout: Duration::from_secs(10),
                link_silence: LINK_SILENCE,
                shared: Arc::new(Shared::default()),
                updates: None,
                tools: Arc::new(Tools::default()),
            },
            enrollment: None,
            accepted: BTreeSet::new(),
            typed: false,
            updater: None,
            restart: None,
            update_grace: GRACE,
            tools: Vec::new(),
        }
    }

    /// A handle to hand in enrollment codes while the satellite waits to be paired.
    pub fn enroller(&self) -> Enroller {
        Enroller {
            core: self.core.clone(),
            methods: self.manifest.pairing_methods().collect(),
            slot: self.slot.clone(),
        }
    }

    /// A handle to report observations, send typed text and see the link, usable while the
    /// satellite runs.
    pub fn observer(&self) -> Observer {
        Observer { shared: self.shared.clone() }
    }

    /// The level of the speaker, to read and change from the device (hardware buttons): `None`
    /// without a [`sink`](SatelliteBuilder::sink).
    #[cfg(feature = "voice")]
    pub fn volume(&self) -> Option<crate::volume::Volume> {
        self.voice.volume.clone()
    }

    /// The manifest, with the capabilities and pairing methods the builder declared.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Run until a fatal error: pair when needed, hold the link, and reconnect with a growing delay.
    ///
    /// Only a core speaking another protocol, a pairing request it refuses as malformed, a newer link
    /// of the same device ([`Error::Replaced`]) or a speaker that cannot open stop it; a core that is
    /// down, a link that drops, a refused token (forgotten, then paired again), a microphone that
    /// fails (opened again with a growing delay) do not. With
    /// an [`Updater`], it also ends by starting again on another version of its software (by default
    /// replacing the process; with a [`Restart`] that returns, `run` returns `Ok`).
    pub async fn run(self) -> Result<()> {
        self.run_until(pending()).await
    }

    /// [`run`](Self::run) until `shutdown` completes, then release the audio devices.
    pub async fn run_until(mut self, shutdown: impl Future<Output = ()>) -> Result<()> {
        let http = http_client(Duration::from_secs(10))?;
        let language = self.presenter.language;
        let (mut audio, hearing) = self.voice.open(language).await?;
        let wiring: Arc<dyn Outlet> =
            Arc::new(Wiring { shared: self.shared.clone(), voice: audio.recorded(), language });
        audio.gate = hearing.as_ref().map(|hearing| Gate::new(hearing, wiring.clone(), language));
        self.shared.set_gate(audio.gate.clone());
        let session = Session { http: &http, audio: &audio };
        let late = async {
            match &self.updates {
                Some(updates) => updates.unless_welcomed().await,
                None => pending().await,
            }
        };
        let working = async {
            let restart = tokio::select! {
                outcome = self.serve(&session) => outcome.map(|()| true),
                () = late => Ok(true),
                () = shutdown => Ok(false),
            };
            if let Some(gate) = &audio.gate {
                gate.stop();
            }
            Ok::<_, Error>(restart)
        };
        // The microphone is heard until the work stops it; it ends the run first only when it cannot.
        // Meanwhile the household's word is listened for.
        let hearing = async {
            match (&audio.gate, hearing) {
                (Some(gate), Some(hearing)) => {
                    let words = async {
                        match &audio.words {
                            Some(words) => words.run(gate, &*wiring).await,
                            None => pending().await,
                        }
                    };
                    tokio::select! {
                        heard = gate.run(hearing, self.backoff.clone()) => heard,
                        () = words => Ok(()),
                    }
                }
                _ => Ok(()),
            }
        };
        let restart = tokio::try_join!(working, hearing).and_then(|(restart, ())| restart);
        if self.shared.set_link(None) {
            self.body.connected(false);
        }
        self.shared.set_gate(None);
        audio.close().await;
        match (restart?, &self.updates) {
            (true, Some(updates)) => Ok((updates.restart)()?),
            _ => Ok(()),
        }
    }

    /// Hold the link until a fatal error, or `Ok` once another version of the software is installed.
    async fn serve(&self, session: &Session<'_>) -> Result<()> {
        let mut backoff = self.backoff.clone();
        loop {
            let welcomed = match self.attempt(session).await {
                Ok(Linked::Updated) => return Ok(()),
                Ok(Linked::Ended { welcomed }) => welcomed,
                Err(Error::TokenRefused) => {
                    warn!("the core refused this satellite's token: pairing again");
                    self.tokens.forget()?;
                    continue;
                }
                Err(error @ (Error::ProtocolUnsupported(_) | Error::PairingRefused(_) | Error::Replaced)) => {
                    return Err(error);
                }
                Err(error) => {
                    warn!(%error, "satellite link failed");
                    false
                }
            };
            let delay = backoff.next(welcomed);
            debug!(?delay, "reconnecting");
            tokio::time::sleep(delay).await;
        }
    }

    async fn attempt(&self, session: &Session<'_>) -> Result<Linked> {
        let token = self.token(session).await?;
        self.link(session, &token).await
    }

    async fn token(&self, session: &Session<'_>) -> Result<String> {
        let device = self.manifest.device().id();
        if let Some(token) = self.tokens.load(&self.core, device) {
            return Ok(token);
        }
        let presenter =
            Presenter { speech: self.speaks.then(|| session.audio.recorded()).flatten(), ..self.presenter.clone() };
        let token = Pairing {
            http: session.http,
            core: &self.core,
            manifest: &self.manifest,
            tokens: &self.tokens,
            body: &*self.body,
            presenter: &presenter,
            poll: self.poll,
            configured: &self.configured,
            refused: &self.refused,
            slot: &self.slot,
        }
        .run()
        .await?;
        self.tokens.save(&self.core, device, &token)?;
        info!(path = %self.tokens.path().display(), "paired: token saved");
        Ok(token)
    }

    /// One link, until the core closes it, it is lost, or another version of the software is installed.
    async fn link(&self, session: &Session<'_>, token: &str) -> Result<Linked> {
        let device = self.manifest.device().id();
        let url = format!("{}/satellites/{device}/link", ws_url(&self.core));
        debug!(%url, "opening the link");
        let (socket, _) = tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(url.as_str()))
            .await
            .map_err(|_| Error::Timeout("opening the link"))??;
        let (mut write, mut read) = socket.split();
        write.send(Frame::text(wire::hello(&self.manifest, token).to_string())).await?;

        let announced = Announced {
            body: self.body.clone(),
            language: self.presenter.language,
            voice: session.audio.recorded(),
            cues: self.cues.clone(),
            shared: self.shared.clone(),
        };
        let mut dispatcher = Dispatcher::new(Arc::new(announced));
        if let Some(text) = &self.text {
            dispatcher = dispatcher.with_text(text.clone());
        }
        let (outbox, mut outgoing) = mpsc::unbounded_channel::<String>();
        let (installed, mut updated) = mpsc::unbounded_channel::<()>();
        let (refusal, mut refused) = mpsc::unbounded_channel::<()>();
        let mut tasks: JoinSet<Result<()>> = JoinSet::new();
        let mut media: Option<(Arc<VoiceHold>, MediaSessions)> = None;
        let mut welcomed = false;
        let welcome_deadline = tokio::time::sleep(self.welcome_timeout);
        tokio::pin!(welcome_deadline);
        let silence = tokio::time::sleep(self.link_silence);
        tokio::pin!(silence);

        let end = loop {
            let reply = tokio::select! {
                frame = read.next() => {
                    silence.as_mut().reset(tokio::time::Instant::now() + self.link_silence);
                    match frame {
                        Some(Ok(Frame::Text(text))) => match dispatcher.handle(&text) {
                            Outcome::Nothing => None,
                            Outcome::Reply(reply) => Some(reply),
                            Outcome::Update { reply, version } => {
                                self.update(version, &outbox, &installed, &mut tasks);
                                Some(reply)
                            }
                            Outcome::ToolCall { reply, call } => {
                                let language = self.presenter.language;
                                if self.shared.allows(protocol::TOOLS) {
                                    let (tools, outbox) = (self.tools.clone(), outbox.clone());
                                    let engagement = self.shared.engagement.clone();
                                    tasks.spawn(async move {
                                        let answer = |result: Value| drop(outbox.send(result.to_string()));
                                        tools.call(call, TOOL_TIMEOUT, language, &engagement, answer).await;
                                        Ok(())
                                    });
                                } else {
                                    let _ = outbox.send(tools::not_allowed(&call, language).to_string());
                                }
                                Some(reply)
                            }
                            Outcome::Ice { reply, servers } => {
                                session.audio.ice.set(servers, self.presenter.language);
                                Some(reply)
                            }
                            Outcome::WakeWord { reply, setting } => {
                                self.listen_for(session, token, setting);
                                Some(reply)
                            }
                            Outcome::Attention { reply } => {
                                self.shared.engagement.converse();
                                Some(reply)
                            }
                            Outcome::Wake { reply, wake } => {
                                match self.shared.gate() {
                                    Some(gate) => gate.handle(wake),
                                    None => debug!("intent.listen or intent.sleep without a microphone: ignored"),
                                }
                                Some(reply)
                            }
                            Outcome::Media { reply, of, media: asked } => {
                                match &media {
                                    Some((_, sessions)) => sessions.handle(of, asked),
                                    None => debug!("a media intent before the welcome: ignored"),
                                }
                                Some(reply)
                            }
                            Outcome::Welcomed(welcome) => {
                                info!(room = %welcome.room, capabilities = ?welcome.capabilities, "welcomed by the core");
                                session.audio.ice.set(welcome.ice.clone(), self.presenter.language);
                                if !welcomed {
                                    welcomed = true;
                                    self.shared.connections.fetch_add(1, Ordering::SeqCst);
                                    if self.manifest.declares(protocol::VIDEO_CAPTURE)
                                        && url.starts_with("ws:")
                                        && !welcome.capabilities.contains(protocol::VIDEO_CAPTURE)
                                    {
                                        // M7: over a plain link the core does not let the device film.
                                        warn!("{}", self.presenter.language.say("link-insecure", &[]));
                                    }
                                    media = Some(self.media(session, token, &welcome, &outbox, &refusal));
                                    if let Some(updates) = &self.updates {
                                        updates.welcomed();
                                    }
                                    if let Some(updates) = self.allowed_updates(&welcome) {
                                        tasks.spawn(updates.report(outbox.clone()));
                                    }
                                    let wake = welcome.wake.clone();
                                    self.shared.set_welcome(welcome);
                                    self.shared.set_link(Some(outbox.clone()));
                                    self.body.connected(true);
                                    if let Some(setting) = wake {
                                        self.listen_for(session, token, setting);
                                    }
                                } else {
                                    self.shared.set_welcome(welcome);
                                }
                                None
                            }
                        },
                        Some(Ok(Frame::Close(frame))) => break End::Closed(frame.map(|f| u16::from(f.code))),
                        Some(Ok(_)) => None, // pings are answered by the WebSocket itself
                        Some(Err(error)) => {
                            warn!(%error, "the link broke");
                            break End::Lost;
                        }
                        None => break End::Closed(None),
                    }
                }
                Some(message) = outgoing.recv() => Some(message),
                Some(()) = updated.recv() => break End::Updated,
                Some(()) = refused.recv() => break End::Refused,
                Some(ended) = tasks.join_next() => {
                    if let Ok(Err(Error::TokenRefused)) = ended {
                        break End::Refused;
                    }
                    None
                }
                () = &mut welcome_deadline, if !welcomed => {
                    break End::Late;
                }
                () = &mut silence => {
                    warn!(seconds = self.link_silence.as_secs(), "nothing heard from the core: the link is lost");
                    break End::Lost;
                }
            };
            if let Some(message) = reply
                && let Err(error) = write.send(Frame::text(message)).await
            {
                warn!(%error, "the link broke");
                break End::Lost;
            }
        };

        if let Some((voice, sessions)) = &media {
            voice.end().await;
            sessions.close().await;
        }
        tasks.shutdown().await;
        if let End::Updated = end {
            // `select!` may take the end of the install before the statuses it queued (`installing`).
            while let Ok(message) = outgoing.try_recv() {
                if write.send(Frame::text(message)).await.is_err() {
                    break;
                }
            }
        }
        if self.shared.set_link(None) {
            self.body.connected(false);
        }
        if let End::Lost | End::Late | End::Refused | End::Updated = end {
            let _ = tokio::time::timeout(Duration::from_secs(1), write.send(Frame::Close(None))).await;
        }
        match end {
            End::Updated => Ok(Linked::Updated),
            End::Closed(Some(TOKEN_REFUSED)) | End::Refused => Err(Error::TokenRefused),
            End::Closed(Some(REPLACED)) => {
                warn!("a newer link of this device replaced this one: stopping");
                Err(Error::Replaced)
            }
            End::Closed(Some(OFF_CONTRACT)) => {
                warn!("the core turned the hello away (4400): reconnecting");
                Ok(Linked::Ended { welcomed })
            }
            End::Closed(code) => {
                info!(code = code.unwrap_or(u16::from(CloseCode::Status)), "the core closed the link");
                Ok(Linked::Ended { welcomed })
            }
            End::Lost => Ok(Linked::Ended { welcomed }),
            End::Late => Err(Error::Timeout("no welcome from the core")),
        }
    }

    /// The household's word (`welcome.wake`, `intent.wake_word`): listened for when the device hears
    /// its microphone and was allowed `audio.capture` (W7).
    fn listen_for(&self, session: &Session<'_>, token: &str, setting: wire::WakeSetting) {
        let allowed = self.shared.allows(protocol::AUDIO_CAPTURE);
        match &session.audio.words {
            Some(words) if allowed => {
                let fetch = Fetch {
                    http: session.http.clone(),
                    core: self.core.clone(),
                    device_id: self.manifest.device().id().to_owned(),
                    token: token.to_owned(),
                };
                words.ask(setting, fetch);
            }
            _ => debug!("a wake word without a microphone allowed: ignored"),
        }
    }

    /// `intent.update`: install `version` in the background when this device updates itself and was
    /// allowed to; the link ends once it is installed.
    fn update(
        &self,
        version: String,
        outbox: &mpsc::UnboundedSender<String>,
        installed: &mpsc::UnboundedSender<()>,
        tasks: &mut JoinSet<Result<()>>,
    ) {
        let Some(updates) = self.shared.welcome().and_then(|welcome| self.allowed_updates(&welcome)) else {
            debug!("intent.update without device.update allowed: ignored");
            return;
        };
        let (outbox, installed) = (outbox.clone(), installed.clone());
        tasks.spawn(async move {
            if updates.install(&version, &outbox).await {
                let _ = installed.send(());
            }
            Ok(())
        });
    }

    /// The updates, when this device updates itself and `welcome` allowed it (`device.update`).
    fn allowed_updates(&self, welcome: &Welcome) -> Option<Arc<Updates>> {
        self.updates.clone().filter(|_| welcome.capabilities.contains(protocol::UPDATE))
    }

    /// The voice and the media sessions of a link `welcome`d: the voice is offered when the welcome
    /// allows audio the device declared and the core talks (A1); sessions film when the device has
    /// a camera allowed `video.capture`, and call when it has a microphone and a speaker allowed both
    /// (M1).
    fn media(
        &self,
        session: &Session<'_>,
        token: &str,
        welcome: &Welcome,
        outbox: &mpsc::UnboundedSender<String>,
        refusal: &mpsc::UnboundedSender<()>,
    ) -> (Arc<VoiceHold>, MediaSessions) {
        let granted = |capability| self.manifest.declares(capability) && welcome.capabilities.contains(capability);
        let link = MediaLink {
            http: session.http.clone(),
            core: self.core.clone(),
            token: token.to_owned(),
            device_id: self.manifest.device().id().to_owned(),
            body: self.body.clone(),
            engagement: self.shared.engagement.clone(),
            backoff: self.backoff.clone(),
        };
        let audio = granted(protocol::AUDIO_CAPTURE) || granted(protocol::AUDIO_PLAYBACK);
        let hear = if audio && welcome.voice {
            session.audio.hear(&link, granted(protocol::AUDIO_CAPTURE), refusal.clone())
        } else {
            debug!(audio, voice = welcome.voice, "no voice offered");
            None
        };
        let voice = Arc::new(VoiceHold::new(hear));
        voice.start();
        let films = granted(protocol::VIDEO_CAPTURE);
        let calls = granted(protocol::AUDIO_CAPTURE) && granted(protocol::AUDIO_PLAYBACK);
        let means = session.audio.media(&link, films, calls);
        let sessions = MediaSessions::new(
            means,
            outbox.clone(),
            voice.clone(),
            self.indicator.clone(),
            self.shared.engagement.clone(),
            self.presenter.language,
        );
        (voice, sessions)
    }
}

/// What one run holds: the HTTP client, the open audio devices.
struct Session<'a> {
    http: &'a Client,
    audio: &'a Audio,
}

/// How a link ended.
enum Linked {
    /// The core closed it or it was lost, after a welcome or not.
    Ended { welcomed: bool },
    /// Another version of the software is installed: start again on it.
    Updated,
}

/// Why a link ended.
enum End {
    /// The core closed it, with this code.
    Closed(Option<u16>),
    /// Nothing heard for too long, or the connection broke.
    Lost,
    /// No welcome in time.
    Late,
    /// The core refused the token on an audio offer.
    Refused,
    /// Another version of the software is installed.
    Updated,
}

/// The link's address: the core's base URL with `ws` for `http`, `wss` for `https`.
/// An HTTP client that gives up after `timeout`. reqwest comes without a crypto provider: the
/// process's is ring, which the SDK already uses, unless the application installed its own first.
pub(crate) fn http_client(timeout: Duration) -> reqwest::Result<Client> {
    #[expect(deprecated, reason = "ring is the SDK's provider; its post-quantum key exchange needs aws-lc-rs")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder().timeout(timeout).build()
}

fn ws_url(core: &str) -> String {
    match core.strip_prefix("http") {
        Some(rest) => format!("ws{rest}"),
        None => core.to_owned(),
    }
}

impl SatelliteBuilder {
    /// The body carrying out the core's intents (default: [`NoBody`]).
    pub fn body(mut self, body: impl Body) -> Self {
        self.satellite.body = Arc::new(body);
        self
    }

    /// A shared body, when the driver keeps a handle on it too.
    pub fn shared_body(mut self, body: Arc<dyn Body>) -> Self {
        self.satellite.body = body;
        self
    }

    /// Where the assistant's words are shown: the satellite declares `text.display`.
    pub fn text_display(mut self, display: impl TextDisplay) -> Self {
        self.satellite.text = Some(Arc::new(display));
        self
    }

    /// A person types on the device and the driver sends it with [`Observer::input_text`]: the
    /// satellite declares `text.input`.
    pub fn text_input(mut self) -> Self {
        self.typed = true;
        self
    }

    /// The microphone: the satellite declares `audio.capture`.
    #[cfg(feature = "voice")]
    pub fn source(mut self, source: impl AudioSource) -> Self {
        self.satellite.voice.source = Some(Box::new(source));
        self
    }

    /// The speaker: the satellite declares `audio.playback`. When the device has neither
    /// [`display`](Self::display) nor [`voice`](Self::voice), it says its device code through it
    /// with the bundled recorded clips (English or French): it declares `device_code.speech`. All it
    /// plays is at the device's [`Volume`](crate::Volume), which the assistant changes with the
    /// built-in tool `volume`.
    #[cfg(feature = "voice")]
    pub fn sink(mut self, sink: impl AudioSink) -> Self {
        self.satellite.voice.sink = Some(Box::new(sink));
        self.satellite.voice.audible = true;
        self
    }

    /// Audio both ways without a sound card (tests, conformance runs): a microphone that hears a
    /// steady tone ([`ToneSource`]), the core's voice decoded and dropped, and no device code said.
    #[cfg(feature = "voice")]
    pub fn test_audio(mut self) -> Self {
        self.satellite.voice.source = Some(Box::new(ToneSource::new()));
        self.satellite.voice.sink = Some(Box::new(Drain));
        self.satellite.voice.audible = false;
        self
    }

    /// The meanings of `intent.acknowledge` the [`sink`](Self::sink) plays a short bundled cue for:
    /// all by default (a soft note when heard, a chime when done, a low tone when failed). Leave
    /// [`Meaning::Heard`](crate::Meaning::Heard) out for a device that stays silent while the
    /// assistant works. The [`Body`] receives every meaning either way.
    #[cfg(feature = "voice")]
    pub fn cues(mut self, cues: impl IntoIterator<Item = protocol::Meaning>) -> Self {
        self.satellite.cues = cues.into_iter().collect();
        self
    }

    /// What hears the household's wake word in the [`source`](Self::source) on the device: woken by
    /// it, the microphone goes to the core from before the word, said whole, until the core puts it
    /// back to sleep.
    /// The word, its variants and sensitivity are the ones the core gives (`welcome.wake`,
    /// `intent.wake_word`): by the household's model when `engines` has an engine for its format,
    /// else by keyword spotting; the satellite reports which in `observation.wake_word`. Without
    /// engines, only [`Observer::wake`] (a button, a touch) wakes it, or the core right after a
    /// question it asked aloud. `nestor_satellite::detectors::KeywordEngine` (feature `wake`) spots
    /// any word. Needs a [`vad`](Self::vad) ([`Error::NoVoiceActivity`]).
    #[cfg(feature = "voice")]
    pub fn wake_engines(mut self, engines: WakeEngines) -> Self {
        self.satellite.voice.engines = Some(engines);
        self
    }

    /// The word listened for until the core gives the household's (before pairing, or without a
    /// core that gives one): [`WakeSetting::new`](wire::WakeSetting::new).
    #[cfg(feature = "voice")]
    pub fn wake_word(mut self, word: wire::WakeSetting) -> Self {
        self.satellite.voice.word = Some(word);
        self
    }

    /// Tells speech in the [`source`](Self::source) on the device: the satellite declares
    /// `audio.speech_activity` and says when people speak while it sleeps, sending no sound; awake,
    /// what was heard since the word catches up with real time, so [`wake_engines`](Self::wake_engines)
    /// need one. `nestor_satellite::detectors` (feature `wake`) has one.
    #[cfg(feature = "voice")]
    pub fn vad(mut self, vad: impl VoiceActivity) -> Self {
        self.satellite.voice.vad = Some(Box::new(vad));
        self
    }

    /// The camera, filmed only in the sessions a person opens in Nestor and for the still pictures
    /// they ask for: the satellite declares `video.capture`. With a [`source`](Self::source) and a
    /// [`sink`](Self::sink), people can also call through the device. A core reached over plain
    /// `http` accepts a device that films only from its own machine: use `https` otherwise.
    #[cfg(feature = "video")]
    pub fn camera(mut self, camera: impl crate::camera::Camera) -> Self {
        self.satellite.voice.camera = Some(Box::new(camera));
        self
    }

    /// Shows when something is filmed or heard in a session, or a picture taken (a light, a screen):
    /// the satellite declares `media.indicator`.
    pub fn media_indicator(mut self, indicator: impl MediaIndicator) -> Self {
        self.satellite.indicator = Some(Arc::new(indicator));
        self
    }

    /// A screen to show the device code on: the satellite declares `device_code.display`.
    pub fn display(mut self, display: impl Display) -> Self {
        self.satellite.presenter.display = Some(Arc::new(display));
        self
    }

    /// A voice to say the device code with, instead of the bundled clips: the satellite declares
    /// `device_code.speech`.
    pub fn voice(mut self, voice: impl Voice) -> Self {
        self.satellite.presenter.voice = Some(Arc::new(voice));
        self
    }

    /// The language the satellite speaks to people in (default: from `LANG`, else English).
    pub fn language(mut self, language: Language) -> Self {
        self.satellite.presenter.language = language;
        self
    }

    /// The enrollment code or pairing URI set in the device's configuration
    /// (`enrollment.provisioning`): sent with the first pairing request, no device code presented
    /// unless it is refused. Without one, [`build`](Self::build) reads `NESTOR_PAIRING_URI`, then
    /// `NESTOR_PAIRING_CODE`.
    pub fn enrollment(self, enrollment: Enrollment) -> Self {
        self.enrollment_by(enrollment, EnrollmentMethod::Provisioning)
    }

    /// [`enrollment`](Self::enrollment), received another way (typed) before the satellite
    /// started; that method is declared.
    pub fn enrollment_by(mut self, enrollment: Enrollment, method: EnrollmentMethod) -> Self {
        self.enrollment = Some((enrollment, method));
        self
    }

    /// The driver hands in enrollment codes this way through an [`Enroller`], typed on the device
    /// (`enrollment.input`): the method is declared.
    pub fn accepts_enrollment(mut self, method: EnrollmentMethod) -> Self {
        self.accepted.insert(method);
        self
    }

    /// Where newer versions of the device's software come from and how they are installed: the
    /// satellite declares `device.update`, reports what it finds once welcomed and once a day, and
    /// installs it when a person asks in Nestor, then starts again on it. The manifest names the
    /// software ([`Manifest::with_software`]).
    pub fn updater(mut self, updater: impl Updater) -> Self {
        self.updater = Some(Arc::new(updater));
        self
    }

    /// What starts the version just installed (default: the same program with the same arguments
    /// replaces the process, on Unix). A [`Restart`] that returns `Ok` makes [`Satellite::run`]
    /// return.
    pub fn restart(mut self, restart: impl Fn() -> std::io::Result<()> + Send + Sync + 'static) -> Self {
        self.restart = Some(Arc::new(restart));
        self
    }

    /// How long a version just installed has to be welcomed before going back to the one that ran
    /// before (default 60 s).
    pub fn update_grace(mut self, grace: Duration) -> Self {
        self.update_grace = grace;
        self
    }

    /// A tool of the device the assistant may call in the conversations that go through it (at most
    /// 20, each name once, the built-in `volume` of a device with a [`sink`](Self::sink) included):
    /// the satellite declares `device.tools` and lists them in its manifest.
    pub fn tool(mut self, tool: Tool) -> Self {
        self.tools.push(tool);
        self
    }

    /// How often the pairing is polled while waiting for approval (default 1 s).
    pub fn poll_interval(mut self, poll: Duration) -> Self {
        self.satellite.poll = poll;
        self
    }

    /// The reconnection delay: from `min`, doubled after each failure, up to `max` (default 0.5 s to 30 s).
    pub fn backoff(mut self, min: Duration, max: Duration) -> Self {
        self.satellite.backoff = Backoff::new(min, max.max(min));
        self
    }

    /// How long a link may wait for the core's `welcome` (default 10 s).
    pub fn welcome_timeout(mut self, timeout: Duration) -> Self {
        self.satellite.welcome_timeout = timeout;
        self
    }

    /// How long the link may stay silent before it is treated as lost (default 60 s; the core pings
    /// every 20 s).
    pub fn link_silence(mut self, silence: Duration) -> Self {
        self.satellite.link_silence = silence;
        self
    }

    /// The satellite, declaring the capabilities and pairing methods of what it was given.
    ///
    /// Fails when the core's address is not an http(s) URL, when the enrollment code (given here or
    /// in `NESTOR_PAIRING_URI` / `NESTOR_PAIRING_CODE`) is not one, when its pairing URI is for
    /// another core, or when the manifest declares `text.*` or `audio.*` without what carries it out
    /// ([`Error::NotProvided`]).
    pub fn build(mut self) -> Result<Satellite> {
        let satellite = &mut self.satellite;
        satellite.core = base_url(&satellite.core)?;
        satellite.voice.check()?;
        #[cfg(feature = "voice")]
        {
            // The core's wake word models, kept by digest next to the token.
            let tokens = satellite.tokens.path();
            satellite.voice.models = tokens.parent().unwrap_or(std::path::Path::new(".")).join("wake-models");
            // A device that plays audio has the built-in tool `volume`.
            if satellite.voice.given().speaker {
                let device = satellite.manifest.device().id();
                let volume = crate::volume::Volume::load(satellite.tokens.clone(), &satellite.core, device);
                self.tools.push(volume.tool()?);
                satellite.voice.volume = Some(volume);
            }
        }
        satellite.tools = Arc::new(Tools::new(std::mem::take(&mut self.tools))?);
        let given = self.given();
        let satellite = &mut self.satellite;
        for (capability, provided) in given {
            if satellite.manifest.declares(capability) && !provided {
                return Err(Error::NotProvided(capability.to_owned()));
            }
        }
        let provided = given.iter().filter(|(_, provided)| *provided).map(|(capability, _)| *capability);
        satellite.manifest = satellite.manifest.clone().declaring(provided)?.with_tools(satellite.tools.specs());

        let enrollment = match self.enrollment {
            Some(given) => Some(given),
            None => from_env()?.map(|enrollment| (enrollment, EnrollmentMethod::Provisioning)),
        };
        let mut methods = BTreeSet::from([PairingMethod::EnrollmentProvisioning]);
        methods.extend(self.accepted.iter().map(|&m| PairingMethod::from(m)));
        if let Some((enrollment, method)) = &enrollment {
            let code = code_for(enrollment, &satellite.core)?.clone();
            methods.insert((*method).into());
            satellite.configured = StdMutex::new(Some(Handed { code, method: *method }));
        }
        let presenter = &satellite.presenter;
        if presenter.display.is_some() {
            methods.insert(PairingMethod::DeviceCodeDisplay);
        }
        satellite.speaks = presenter.voice.is_none() && presenter.display.is_none() && satellite.voice.audible();
        if presenter.voice.is_some() || satellite.speaks {
            methods.insert(PairingMethod::DeviceCodeSpeech);
        }
        satellite.manifest = satellite.manifest.clone().with_pairing_methods(methods)?;
        let declared = satellite.manifest.capabilities().iter().map(|c| c.name().to_owned()).collect();
        let engagement = Arc::new(Engagement::new(satellite.body.clone()));
        satellite.shared = Arc::new(Shared { declared, engagement, ..Shared::default() });
        satellite.updates = self.updater.map(|updater| {
            let software = satellite.manifest.software().clone();
            Arc::new(Updates::new(updater, software, satellite.tokens.path(), self.restart, self.update_grace))
        });
        Ok(self.satellite)
    }

    /// The capabilities the builder declares, and whether it was given what carries each out.
    fn given(&self) -> [(&'static str, bool); 10] {
        let satellite = &self.satellite;
        let voice = satellite.voice.given();
        [
            (protocol::VIDEO_CAPTURE, voice.camera),
            (protocol::MEDIA_INDICATOR, satellite.indicator.is_some()),
            (protocol::UPDATE, self.updater.is_some()),
            (protocol::TEXT_INPUT, self.typed),
            (protocol::TEXT_DISPLAY, satellite.text.is_some()),
            (protocol::AUDIO_CAPTURE, voice.microphone),
            (protocol::AUDIO_PLAYBACK, voice.speaker),
            (protocol::SPEECH_ACTIVITY, voice.speech_activity),
            (protocol::TOOLS, !satellite.tools.is_empty()),
            (protocol::ACKNOWLEDGE, satellite.voice.audible() || satellite.manifest.declares(protocol::EXPRESSION)),
        ]
    }
}

/// The enrollment configured in the environment: `NESTOR_PAIRING_URI`, else `NESTOR_PAIRING_CODE`.
fn from_env() -> Result<Option<Enrollment>> {
    for name in [PAIRING_URI_ENV, PAIRING_CODE_ENV] {
        if let Some(value) = std::env::var(name).ok().filter(|v| !v.trim().is_empty()) {
            return Enrollment::parse(&value).map(Some).map_err(Error::InvalidEnrollment);
        }
    }
    Ok(None)
}

/// The driver's body, with identify requests said in the log too (a person looks for the device),
/// and each meaning of `intent.acknowledge` played as its cue when the device has a speaker allowed,
/// unless a call is open or its recorded voice speaks.
struct Announced {
    body: Arc<dyn Body>,
    language: Language,
    /// The bundled voice and its cues, through a real speaker.
    voice: Option<Arc<RecordedVoice>>,
    /// The meanings it plays a cue for.
    cues: BTreeSet<protocol::Meaning>,
    shared: Arc<Shared>,
}

impl Body for Announced {
    fn behavior(&self, behavior: protocol::Behavior) {
        self.body.behavior(behavior);
    }

    fn expression(&self, expression: protocol::Expression, intensity: f64) {
        self.body.expression(expression, intensity);
    }

    fn beat(&self) {
        self.body.beat();
    }

    fn heartbeat(&self) {
        self.body.heartbeat();
    }

    fn identify(&self) {
        info!("{}", self.language.say("identify-requested", &[]));
        self.body.identify();
    }

    fn connected(&self, up: bool) {
        self.body.connected(up);
    }

    /// No cue during a call: it would play into the person's ear.
    fn acknowledge(&self, meaning: protocol::Meaning) {
        self.body.acknowledge(meaning);
        let quiet = || {
            !self.cues.contains(&meaning)
                || !self.shared.allows(protocol::AUDIO_PLAYBACK)
                || self.shared.engagement.uses().contains(&Use::Call)
        };
        if let Some(voice) = self.voice.as_ref().filter(|_| !quiet()) {
            voice.cue(meaning);
        }
    }
}

/// What a satellite was given to talk aloud and film with, which declares its capabilities.
#[derive(Default)]
pub(crate) struct Given {
    pub(crate) microphone: bool,
    pub(crate) speaker: bool,
    pub(crate) camera: bool,
    pub(crate) speech_activity: bool,
}

/// What the microphone's waking needs of the link and the body.
#[cfg_attr(not(feature = "voice"), allow(dead_code))] // without a microphone, nothing wakes
pub(crate) trait Outlet: Send + Sync + 'static {
    /// Queue a message the SDK sends of itself: `false` when not linked or not allowed.
    fn offer(&self, capability: &'static str, message: Value) -> bool;
    /// Woken with nobody to wake for: say so (returns at once).
    fn unreachable(&self);
    /// The microphone fell asleep or woke, its `turn`-th change: returns at once.
    fn changed(&self, state: Waking, turn: u64);
}

/// What the microphone's waking tells the link, the body and the people around.
struct Wiring {
    shared: Arc<Shared>,
    /// The bundled voice, through a real speaker.
    voice: Option<Arc<RecordedVoice>>,
    language: Language,
}

impl Outlet for Wiring {
    fn offer(&self, capability: &'static str, message: Value) -> bool {
        self.shared.allows(capability) && self.shared.post(message)
    }

    /// Linked to a core that does not take this microphone, it only logs it; otherwise Nestor cannot
    /// be reached, and the device says so with its recorded voice, unless it is speaking.
    fn unreachable(&self) {
        let welcome = self.shared.welcome().filter(|_| self.shared.link().is_some());
        if welcome.is_some_and(|welcome| !(welcome.voice && welcome.capabilities.contains(protocol::AUDIO_CAPTURE))) {
            warn!("{}", self.language.say("wake-not-allowed", &[]));
            return;
        }
        warn!("{}", self.language.say("core-unreachable", &[]));
        if let Some(voice) = self.voice.as_ref().filter(|voice| !voice.speaking()) {
            voice.say(CORE_UNREACHABLE);
        }
    }

    fn changed(&self, state: Waking, turn: u64) {
        self.shared.engagement.voice(state == Waking::Awake, turn);
    }
}

/// Reports observations, sends typed text, wakes the microphone and tells whether the link is up,
/// while the satellite runs.
#[derive(Clone)]
pub struct Observer {
    shared: Arc<Shared>,
}

impl Observer {
    /// Report people seen now; `false` when not connected (observations are not queued).
    pub fn person_detected(&self, count: u32, confidence: f64) -> Result<bool> {
        self.send(protocol::PERSON_DETECTION, wire::PERSON_DETECTED, wire::person_detected(count, confidence)?)
    }

    /// A person woke the device (a button, a touch, its program): its microphone goes to the core
    /// at once, until the core puts it back to sleep or [`cancel`](Self::cancel). `false` when it
    /// cannot: not running, no link or no audio to the core (the device says so, aloud with a
    /// speaker), or a call has the microphone. Any thread may call it; it returns at once.
    pub fn wake(&self) -> Result<bool> {
        Ok(self.gate()?.is_some_and(|gate| gate.wake()))
    }

    /// A person cut the device off while awake: back to sleep, the core told. `false` when it was
    /// not awake.
    pub fn cancel(&self) -> Result<bool> {
        Ok(self.gate()?.is_some_and(|gate| gate.cancel()))
    }

    /// What occupies the device now (awake, a call, a live view, a picture, a tool): the set
    /// [`Body::engaged`] last heard.
    pub fn engaged(&self) -> BTreeSet<Use> {
        self.shared.engagement.uses()
    }

    /// The microphone's gate while the satellite runs; an error when it has no microphone.
    fn gate(&self) -> Result<Option<Arc<Gate>>> {
        if !self.shared.declared.contains(protocol::AUDIO_CAPTURE) {
            return Err(Error::CapabilityNotAllowed { message_type: wire::WAKE, capability: protocol::AUDIO_CAPTURE });
        }
        Ok(self.shared.gate())
    }

    /// Send what a person typed (1 to 4,000 characters): a turn of the room's conversation, answered
    /// on the [`TextDisplay`] when the device has one and was allowed it, else aloud. `false` when
    /// not connected (nothing is queued). Needs [`SatelliteBuilder::text_input`].
    pub fn input_text(&self, text: &str) -> Result<bool> {
        self.send(protocol::TEXT_INPUT, wire::INPUT_TEXT, wire::input_text(text)?)
    }

    /// The core's last welcome: the paired room and what the household allowed.
    pub fn welcome(&self) -> Option<Welcome> {
        self.shared.welcome()
    }

    /// Whether the satellite is connected and welcomed now.
    pub fn is_connected(&self) -> bool {
        self.shared.link().is_some()
    }

    /// How many links the core welcomed so far.
    pub fn connections(&self) -> usize {
        self.shared.connections.load(Ordering::SeqCst)
    }

    fn send(&self, capability: &'static str, message_type: &'static str, message: Value) -> Result<bool> {
        if !self.shared.allows(capability) {
            return Err(Error::CapabilityNotAllowed { message_type, capability });
        }
        Ok(self.shared.post(message))
    }
}

/// The reconnection delay: back to `min` after a connection that was welcomed, doubled (up to
/// `max`) after one that was not.
#[derive(Debug, Clone)]
pub struct Backoff {
    min: Duration,
    max: Duration,
    current: Duration,
}

impl Backoff {
    /// From `min` to `max`.
    pub fn new(min: Duration, max: Duration) -> Self {
        Self { min, max, current: min }
    }

    /// The delay before the next attempt, after one that was `welcomed` or not.
    pub fn next(&mut self, welcomed: bool) -> Duration {
        self.current = if welcomed { self.min } else { (self.current * 2).min(self.max) };
        self.current
    }
}

#[derive(Default)]
struct Shared {
    declared: BTreeSet<String>,
    welcome: StdMutex<Option<Welcome>>,
    /// The welcomed link's outbox.
    link: StdMutex<Option<mpsc::UnboundedSender<String>>>,
    connections: AtomicUsize,
    /// The microphone, while the satellite runs.
    gate: StdMutex<Option<Arc<Gate>>>,
    /// What occupies the device, told to the body.
    engagement: Arc<Engagement>,
}

impl Shared {
    fn link(&self) -> Option<mpsc::UnboundedSender<String>> {
        self.link.lock().ok().and_then(|l| l.clone())
    }

    /// Set the link; whether one was up before.
    fn set_link(&self, link: Option<mpsc::UnboundedSender<String>>) -> bool {
        self.link.lock().map(|mut current| std::mem::replace(&mut *current, link).is_some()).unwrap_or(false)
    }

    fn welcome(&self) -> Option<Welcome> {
        self.welcome.lock().ok().and_then(|w| w.clone())
    }

    /// Whether a message needing `capability` may go: declared, and allowed by the last welcome.
    fn allows(&self, capability: &str) -> bool {
        self.declared.contains(capability)
            && self.welcome().is_none_or(|welcome| welcome.capabilities.contains(capability))
    }

    /// Queue `message` on the welcomed link; `false` when none is up (nothing is queued).
    fn post(&self, message: Value) -> bool {
        self.link().is_some_and(|link| link.send(message.to_string()).is_ok())
    }

    fn gate(&self) -> Option<Arc<Gate>> {
        self.gate.lock().ok().and_then(|gate| gate.clone())
    }

    fn set_gate(&self, gate: Option<Arc<Gate>>) {
        if let Ok(mut current) = self.gate.lock() {
            *current = gate;
        }
    }

    fn set_welcome(&self, welcome: Welcome) {
        if let Ok(mut current) = self.welcome.lock() {
            *current = Some(welcome);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{AUDIO_CAPTURE, Device, IDENTIFY, PERSON_DETECTION, TEXT_INPUT};

    fn observer(capabilities: &[&str]) -> (Satellite, Observer) {
        let device = Device::new("capteur-entree", "esp32", "entree").unwrap();
        let manifest = Manifest::new(device, capabilities.iter().copied()).unwrap();
        let satellite = Satellite::builder("http://127.0.0.1:9", manifest, TokenStore::new("unused.json"))
            .text_input()
            .build()
            .unwrap();
        let observer = satellite.observer();
        (satellite, observer)
    }

    #[test]
    fn an_observation_needs_its_capability_declared() {
        let (_satellite, observer) = observer(&[PERSON_DETECTION]);
        assert!(matches!(observer.wake(), Err(Error::CapabilityNotAllowed { capability: AUDIO_CAPTURE, .. })));
        assert!(matches!(observer.cancel(), Err(Error::CapabilityNotAllowed { capability: AUDIO_CAPTURE, .. })));
        assert!(!observer.person_detected(1, 0.9).unwrap(), "not connected: nothing is queued");
        assert!(observer.person_detected(1, 1.5).is_err(), "a confidence is between 0 and 1");
        assert!(!observer.input_text("bonjour").unwrap(), "typed text is declared by the builder");
        assert!(observer.input_text("").is_err());
    }

    #[test]
    fn a_message_the_household_did_not_allow_is_refused() {
        let (satellite, observer) = observer(&[PERSON_DETECTION, IDENTIFY]);
        satellite.shared.set_welcome(Welcome {
            device_id: "capteur-entree".into(),
            room: "entree".into(),
            capabilities: BTreeSet::from([IDENTIFY.to_owned()]),
            voice: true,
            wake: None,
            ice: Vec::new(),
        });
        assert!(matches!(
            observer.person_detected(1, 0.9),
            Err(Error::CapabilityNotAllowed { capability: PERSON_DETECTION, .. })
        ));
        assert!(matches!(
            observer.input_text("bonjour"),
            Err(Error::CapabilityNotAllowed { capability: TEXT_INPUT, .. })
        ));
        assert!(!observer.is_connected());
    }

    #[test]
    fn the_link_follows_the_core_s_scheme() {
        assert_eq!(ws_url("http://nestor.local:8471"), "ws://nestor.local:8471");
        assert_eq!(ws_url("https://nestor.example.org/proxy"), "wss://nestor.example.org/proxy");
    }

    #[test]
    fn the_delay_doubles_after_failures_and_resets_after_a_welcome() {
        let mut backoff = Backoff::new(Duration::from_millis(500), Duration::from_secs(3));
        let failures: Vec<_> = (0..4).map(|_| backoff.next(false).as_millis()).collect();
        assert_eq!(failures, [1000, 2000, 3000, 3000]);
        assert_eq!(backoff.next(true), Duration::from_millis(500));
        assert_eq!(backoff.next(false), Duration::from_secs(1));
    }
}
