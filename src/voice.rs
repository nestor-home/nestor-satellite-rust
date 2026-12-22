//! Talking aloud (feature `voice`): once the link is welcomed with `audio.capture` or
//! `audio.playback` allowed, the satellite offers a WebRTC connection that carries Opus audio only,
//! the microphone to the core and the core's voice to the speaker. It lives with the link, and is
//! offered again, waiting longer between attempts, when it fails while the link is up.
//!
//! Offers are sent once ICE gathering is complete (no trickle ICE), so no candidate follows. Every
//! peer connection uses exactly the STUN and TURN servers the core last gave the link (R1, [`Ice`]),
//! and the voice's is made again through newer ones once nothing occupies the device;
//! webrtc-rs reaches them over plain UDP only, so `stuns:`, `turns:`, TURN over TCP, and any URL it
//! cannot read or TURN URL without credentials, are skipped and said once.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::StatusCode;
use rtc::ice::url::{ProtoType, SchemeType};
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, trace, warn};
use webrtc::media_stream::MediaStreamTrack;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, RTCIceServer, RTCPeerConnectionState, RTCSessionDescription, Registry,
    register_default_interceptors,
};

use crate::audio::{AudioSink, AudioSource, Drain, SilenceSource};
use crate::client::Given;
use crate::error::{Error, Result};
use crate::i18n::Language;
use crate::media::{self, Played};
use crate::pairing::success;
use crate::sessions::{Hear, Means, MediaLink};
pub(crate) use crate::speech::RecordedVoice;
use crate::volume::Volume;
pub(crate) use crate::wake::{Gate, Hearing};
use crate::wake::{VoiceActivity, WakeEngines};
use crate::wire::{IceServer, WakeSetting};
pub(crate) use crate::words::{Fetch, Words};

/// What the driver gave to talk aloud and film with, before the satellite runs.
pub(crate) struct VoiceSetup {
    /// The microphone: the satellite declares `audio.capture`.
    pub(crate) source: Option<Box<dyn AudioSource>>,
    /// Build the detectors of the household's word.
    pub(crate) engines: Option<WakeEngines>,
    /// The word listened for until the core gives one.
    pub(crate) word: Option<WakeSetting>,
    /// Where the core's wake word models are kept.
    pub(crate) models: PathBuf,
    /// Tells speech in the microphone: the satellite declares `audio.speech_activity`.
    pub(crate) vad: Option<Box<dyn VoiceActivity>>,
    /// The speaker: the satellite declares `audio.playback`.
    pub(crate) sink: Option<Box<dyn AudioSink>>,
    /// The sink is a real speaker the device code can be said through.
    pub(crate) audible: bool,
    /// The level the sink plays at, once the satellite is built with one.
    pub(crate) volume: Option<Volume>,
    /// The camera: the satellite declares `video.capture`.
    #[cfg(feature = "video")]
    pub(crate) camera: Option<Box<dyn crate::camera::Camera>>,
    pub(crate) gathering_timeout: Duration,
}

impl Default for VoiceSetup {
    fn default() -> Self {
        Self {
            source: None,
            engines: None,
            word: None,
            models: PathBuf::new(),
            vad: None,
            sink: None,
            audible: false,
            volume: None,
            #[cfg(feature = "video")]
            camera: None,
            gathering_timeout: Duration::from_secs(5),
        }
    }
}

impl VoiceSetup {
    /// What it was given: a microphone, a speaker, a camera, a voice activity detector.
    pub(crate) fn given(&self) -> Given {
        #[cfg(feature = "video")]
        let camera = self.camera.is_some();
        #[cfg(not(feature = "video"))]
        let camera = false;
        Given {
            microphone: self.source.is_some(),
            speaker: self.sink.is_some(),
            camera,
            speech_activity: self.vad.is_some(),
        }
    }

    /// Whether the sink is a real speaker the device code can be said through.
    pub(crate) fn audible(&self) -> bool {
        self.audible
    }

    /// Wake word engines or a voice activity detector listen to a microphone: refused without one.
    pub(crate) fn check(&self) -> Result<()> {
        if (self.engines.is_some() || self.word.is_some() || self.vad.is_some()) && self.source.is_none() {
            return Err(Error::NoMicrophone);
        }
        if self.engines.is_some() && self.vad.is_none() {
            return Err(Error::NoVoiceActivity);
        }
        Ok(())
    }

    /// Open the speaker for the whole run, its bundled voice in `language`; the microphone and what
    /// listens to it come back to be heard through a [`Gate`] (none yet in the `Audio`). The camera
    /// opens only when a session or a picture needs it.
    pub(crate) async fn open(&mut self, language: Language) -> Result<(Audio, Option<Hearing>)> {
        let mut sink = self.sink.take().unwrap_or_else(|| Box::new(Drain));
        if let Some(volume) = &self.volume {
            sink = volume.applied(sink);
        }
        sink.start().await?;
        let sink = Arc::new(Mutex::new(sink));
        let voice = self.audible.then(|| Arc::new(RecordedVoice::new(sink.clone(), language)));
        let hearing = self.source.take().map(|source| Hearing { source, vad: self.vad.take() });
        let words = hearing.as_ref().map(|_| {
            let engines = self.engines.take().unwrap_or_default();
            Arc::new(Words::new(engines, self.models.clone(), self.word.take(), language))
        });
        let audio = Audio {
            gate: None,
            words,
            voice,
            sink,
            #[cfg(feature = "video")]
            camera: self.camera.take().map(|camera| Arc::new(crate::video::CameraFeed::new(camera))),
            ice: Ice::default(),
            gathering_timeout: self.gathering_timeout,
        };
        Ok((audio, hearing))
    }
}

/// The audio devices, open while the satellite runs, and the camera.
#[derive(Clone)]
pub(crate) struct Audio {
    /// The microphone, between the device and the core (heard by [`Gate::run`]).
    pub(crate) gate: Option<Arc<Gate>>,
    /// The household's word, listened for with the microphone.
    pub(crate) words: Option<Arc<Words>>,
    /// The bundled voice, through a real speaker.
    voice: Option<Arc<RecordedVoice>>,
    pub(crate) sink: Arc<Mutex<Box<dyn AudioSink>>>,
    #[cfg(feature = "video")]
    pub(crate) camera: Option<Arc<crate::video::CameraFeed>>,
    /// The STUN and TURN servers the core last gave (R1).
    pub(crate) ice: Ice,
    pub(crate) gathering_timeout: Duration,
}

impl Audio {
    /// The bundled voice, through a real speaker: the device code and a few sentences.
    pub(crate) fn recorded(&self) -> Option<Arc<RecordedVoice>> {
        self.voice.clone()
    }

    /// The voice of `link` with the assistant, sending the `microphone` or silence; a refused token
    /// is told on `refused`.
    pub(crate) fn hear(&self, link: &MediaLink, microphone: bool, refused: mpsc::UnboundedSender<()>) -> Option<Hear> {
        let call = Call { link: link.clone(), audio: self.clone(), microphone };
        Some(Arc::new(move || {
            let (call, refused) = (call.clone(), refused.clone());
            Box::pin(async move {
                if let Err(Error::TokenRefused) = call.run().await {
                    let _ = refused.send(());
                }
            })
        }))
    }

    /// What the sessions of `link` film and call with: the camera when it `films`, the microphone
    /// and the speaker when it `calls`.
    pub(crate) fn media(&self, link: &MediaLink, films: bool, calls: bool) -> Means {
        crate::session::means(self, link, films, calls)
    }

    /// Release the speaker and the camera (the microphone closes when [`Gate::run`] ends).
    pub(crate) async fn close(&self) {
        if let Some(voice) = &self.voice {
            voice.hush().await;
        }
        self.sink.lock().await.close().await;
        #[cfg(feature = "video")]
        if let Some(camera) = &self.camera {
            camera.shut().await;
        }
    }
}

/// The audio of one link: offered, and offered again when it fails, until the link ends (the task is
/// aborted then) or the core refuses the token.
#[derive(Clone)]
struct Call {
    link: MediaLink,
    audio: Audio,
    /// The microphone is sent (declared and allowed); silence otherwise.
    microphone: bool,
}

impl Call {
    /// Talk until the token is refused ([`Error::TokenRefused`]); any other failure is offered again.
    async fn run(self) -> Result<()> {
        let mut backoff = self.link.backoff.clone();
        loop {
            let connected = match self.once().await {
                Ok(Ended::Renewed) => continue,
                Ok(Ended::Over { connected }) => connected,
                Err(Error::TokenRefused) => return Err(Error::TokenRefused),
                Err(error) => {
                    warn!(%error, "audio failed");
                    false
                }
            };
            let delay = backoff.next(connected);
            debug!(?delay, "offering audio again");
            tokio::time::sleep(delay).await;
        }
    }

    /// One peer connection, until it ends or newer ICE servers renew it.
    async fn once(&self) -> Result<Ended> {
        let mut ice = self.audio.ice.watch();
        let servers = ice.borrow_and_update().usable.clone();
        let (events, mut signals) = Events::new();
        let peer = self.peer(servers, events).await?;
        let mut tasks = JoinSet::new();
        let outcome = self.converse(&peer, &mut signals, &mut tasks, ice).await;
        tasks.shutdown().await;
        if let Err(error) = peer.close().await {
            debug!(%error, "closing the peer connection");
        }
        outcome
    }

    async fn peer(&self, servers: Vec<RTCIceServer>, events: Arc<Events>) -> Result<Arc<dyn PeerConnection>> {
        let mut media = MediaEngine::default();
        media.register_default_codecs()?;
        peer(media, servers, events).await
    }

    async fn converse(
        &self,
        peer: &Arc<dyn PeerConnection>,
        signals: &mut Signals,
        tasks: &mut JoinSet<()>,
        mut ice: watch::Receiver<Servers>,
    ) -> Result<Ended> {
        // Newer servers, then nothing occupying the device (asleep, no call, no tool): never in the
        // middle of a conversation (R1). Kept across the loop, so a wake before the rest only defers it.
        let engagement = self.link.engagement.clone();
        let renewal = async move {
            if ice.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
            engagement.at_rest().await;
        };
        tokio::pin!(renewal);

        let track = local_track(&self.link.device_id, "microphone", RtpCodecKind::Audio, opus_codec())?;
        let sender = peer.add_track(track.clone() as Arc<dyn TrackLocal>).await?;

        let local = gathered(peer, signals, self.audio.gathering_timeout).await?;
        trace!(sdp = %local, "offer");
        let answer = self.link.offer("audio", json!({"sdp": local, "type": "offer"})).await?;
        trace!(sdp = %answer, "answer");
        peer.set_remote_description(RTCSessionDescription::answer(answer)?).await?;

        let mut state = signals.state.clone();
        let gate = self.audio.gate.clone().filter(|_| self.microphone);
        tasks.spawn(async move {
            // Media flows once DTLS is up: earlier packets could not be encrypted.
            if state.wait_for(|s| *s == RTCPeerConnectionState::Connected).await.is_err() {
                return;
            }
            match gate {
                // Read while the connection lives: it ends asleep (W4).
                Some(gate) => log_end("microphone", media::send(gate.reader(), track, sender)).await,
                None => log_end("silence", media::send(SilenceSource::new(), track, sender)).await,
            }
        });
        let body = self.link.body.clone();
        let gate = self.audio.gate.clone();
        let played: Played = Arc::new(move |pcm: &[i16]| {
            body.heartbeat();
            if let Some(gate) = &gate {
                gate.played(pcm);
            }
        });

        let mut connected = false;
        loop {
            tokio::select! {
                () = &mut renewal => {
                    info!("new ICE servers and nothing occupies the device: audio offered again through them");
                    return Ok(Ended::Renewed);
                }
                Some(track) = signals.tracks.recv() => {
                    tasks.spawn(log_end("speaker", media::play(track, self.audio.sink.clone(), played.clone())));
                }
                changed = signals.state.changed() => {
                    let state = *signals.state.borrow();
                    if state == RTCPeerConnectionState::Connected && !connected {
                        connected = true;
                        info!("audio connected");
                    }
                    if changed.is_err() || matches!(state, RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed) {
                        info!(%state, "the audio ended");
                        return Ok(Ended::Over { connected });
                    }
                }
            }
        }
    }
}

/// How a voice connection ended.
enum Ended {
    /// It failed or closed; whether it had connected.
    Over { connected: bool },
    /// Newer ICE servers, the device at rest: offered again through them at once.
    Renewed,
}

impl MediaLink {
    /// Send `offer` to `…/satellites/{device_id}/{path}` (`audio`, `media`): the SDP of the core's
    /// answer. A 401 is a refused token.
    pub(crate) async fn offer(&self, path: &str, offer: serde_json::Value) -> Result<String> {
        #[derive(Deserialize)]
        struct Answer {
            sdp: String,
        }
        let url = format!("{}/satellites/{}/{path}", self.core, self.device_id);
        let response = self.http.post(url).bearer_auth(&self.token).json(&offer).send().await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(Error::TokenRefused);
        }
        Ok(success(response).await?.json::<Answer>().await?.sdp)
    }
}

/// The STUN and TURN servers as the core last gave them (`welcome.ice` of the link, then each
/// `intent.ice`): every new peer connection takes them (R1); the voice's is made again through newer
/// ones once nothing occupies the device, a session keeps its own.
#[derive(Clone)]
pub(crate) struct Ice(Arc<watch::Sender<Servers>>);

impl Default for Ice {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(Servers::default())))
    }
}

#[derive(Default)]
pub(crate) struct Servers {
    /// What webrtc-rs can use of them.
    usable: Vec<RTCIceServer>,
    /// The URLs it cannot, already said.
    skipped: BTreeSet<String>,
}

impl Ice {
    /// Connect through `given` from now on; a URL webrtc-rs cannot reach is skipped, said when it was
    /// not skipped already (not again at each renewal or link).
    pub(crate) fn set(&self, given: Vec<IceServer>, language: Language) {
        let mut usable = Vec::new();
        let mut skipped = BTreeSet::new();
        for server in given {
            let username = server.username.unwrap_or_default();
            let credential = server.credential.unwrap_or_default();
            let (urls, unusable): (Vec<String>, Vec<String>) =
                server.urls.into_iter().partition(|url| reachable(url, &username, &credential));
            skipped.extend(unusable);
            if !urls.is_empty() {
                usable.push(RTCIceServer { urls, username, credential });
            }
        }
        let mut new = Vec::new();
        // The voice hears of a change of what it can use, not of the same servers given again.
        self.0.send_if_modified(|servers| {
            new = skipped.difference(&servers.skipped).cloned().collect();
            let changed = servers.usable != usable;
            *servers = Servers { usable, skipped };
            changed
        });
        for url in new {
            warn!("{}", language.say("ice-skipped", &[("url", url.into())]));
        }
    }

    /// The servers a new peer connection uses.
    pub(crate) fn latest(&self) -> Vec<RTCIceServer> {
        self.0.borrow().usable.clone()
    }

    /// The servers, to hear of newer ones.
    fn watch(&self) -> watch::Receiver<Servers> {
        self.0.subscribe()
    }
}

/// A URL webrtc-rs reads, with the credentials a TURN URL needs, to a `stun:` or `turn:` server over
/// UDP: all it reaches. Its own parser decides, so a URL it would refuse never fails a whole connection.
fn reachable(url: &str, username: &str, credential: &str) -> bool {
    let server =
        RTCIceServer { urls: vec![url.to_owned()], username: username.to_owned(), credential: credential.to_owned() };
    server.urls().is_ok_and(|parsed| {
        parsed
            .iter()
            .all(|url| matches!(url.scheme, SchemeType::Stun | SchemeType::Turn) && url.proto == ProtoType::Udp)
    })
}

/// A peer connection with `media`'s codecs, its ICE candidates gathered on this machine's interfaces
/// and through the `ice` servers: it only connects out, it listens for nobody (M4).
pub(crate) async fn peer(
    mut media: MediaEngine,
    ice: Vec<RTCIceServer>,
    events: Arc<Events>,
) -> Result<Arc<dyn PeerConnection>> {
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let config = RTCConfigurationBuilder::new().with_ice_servers(ice).build();
    let peer = PeerConnectionBuilder::new()
        .with_configuration(config)
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_handler(events)
        .with_udp_addrs(vec!["0.0.0.0:0".to_owned()])
        .build()
        .await?;
    Ok(Arc::new(peer))
}

/// An offer for `peer`, once its ICE gathering is complete (no trickle): its SDP.
pub(crate) async fn gathered(peer: &Arc<dyn PeerConnection>, signals: &Signals, timeout: Duration) -> Result<String> {
    let offer = peer.create_offer(None).await?;
    peer.set_local_description(offer).await?;
    if tokio::time::timeout(timeout, signals.gathered.notified()).await.is_err() {
        warn!("ICE gathering still running: offering the candidates found so far");
    }
    Ok(peer.local_description().await.ok_or(Error::Link("no local description"))?.sdp)
}

/// A track the device sends, of `kind` in `codec`.
pub(crate) fn local_track(
    device_id: &str,
    name: &str,
    kind: RtpCodecKind,
    codec: RTCRtpCodec,
) -> Result<Arc<TrackLocalStaticSample>> {
    let encoding = RTCRtpEncodingParameters {
        rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(rand_ssrc()), ..Default::default() },
        codec,
        ..Default::default()
    };
    let track =
        MediaStreamTrack::new(format!("nestor-{device_id}"), name.to_owned(), name.to_owned(), kind, vec![encoding]);
    Ok(Arc::new(TrackLocalStaticSample::new(Instant::now(), track)?))
}

pub(crate) struct Signals {
    pub(crate) gathered: Arc<Notify>,
    pub(crate) state: watch::Receiver<RTCPeerConnectionState>,
    pub(crate) tracks: mpsc::UnboundedReceiver<Arc<dyn TrackRemote>>,
}

/// The peer connection's callbacks, turned into channels the connection loop selects on.
pub(crate) struct Events {
    gathered: Arc<Notify>,
    state: watch::Sender<RTCPeerConnectionState>,
    tracks: mpsc::UnboundedSender<Arc<dyn TrackRemote>>,
}

impl Events {
    pub(crate) fn new() -> (Arc<Self>, Signals) {
        let gathered = Arc::new(Notify::new());
        let (state, state_rx) = watch::channel(RTCPeerConnectionState::New);
        let (tracks, tracks_rx) = mpsc::unbounded_channel();
        let events = Arc::new(Self { gathered: gathered.clone(), state, tracks });
        let signals = Signals { gathered, state: state_rx, tracks: tracks_rx };
        (events, signals)
    }
}

#[async_trait]
impl PeerConnectionEventHandler for Events {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gathered.notify_one();
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        debug!(%state, "peer connection state");
        let _ = self.state.send(state);
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let _ = self.tracks.send(track);
    }
}

pub(crate) async fn log_end(what: &'static str, work: impl Future<Output = Result<()>>) {
    if let Err(error) = work.await {
        warn!(%error, "{what} stopped");
    }
}

pub(crate) fn opus_codec() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: rtc::peer_connection::configuration::media_engine::MIME_TYPE_OPUS.to_owned(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
        rtcp_feedback: vec![],
    }
}

fn rand_ssrc() -> u32 {
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    /// What was logged.
    #[derive(Clone, Default)]
    struct Logged(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Logged {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_url_it_cannot_use_is_said_once_however_often_the_core_gives_it() {
        let tls = "turns:relay.example.org:5349?transport=tcp".to_owned();
        let given = || {
            ["a", "b"]
                .map(|username| IceServer {
                    urls: vec![tls.clone(), "turn:relay.example.org:3478".into()],
                    username: Some(username.into()),
                    credential: Some("secret".into()),
                })
                .to_vec()
        };
        let logged = Logged::default();
        let writer = logged.clone();
        let subscriber = tracing_subscriber::fmt().with_writer(move || writer.clone()).finish();
        let ice = Ice::default();
        tracing::subscriber::with_default(subscriber, || {
            ice.set(given(), Language::En);
            ice.set(given(), Language::En);
        });
        let logged = String::from_utf8(logged.0.lock().unwrap().clone()).unwrap();
        assert_eq!(logged.matches(&tls).count(), 1, "{logged}");
        assert_eq!(ice.latest().len(), 2, "both servers kept through their UDP URL");
    }
}
