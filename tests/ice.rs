//! The STUN and TURN servers the core gives (R1): every new WebRTC connection of a link uses exactly
//! the last ones, with their credentials; a session already open is left alone, the voice is made
//! again through newer ones once nothing occupies the device. Each fake TURN
//! server answers an allocation 401, then notes who authenticated with its password and refuses (403),
//! which ends the gathering at once.
#![cfg(feature = "voice")]
#![allow(clippy::unwrap_used)] // test helpers fail loudly

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use nestor_satellite::{Device, Language, Manifest, Satellite, Use};
use rtc::stun::attributes::{ATTR_NONCE, ATTR_REALM, ATTR_USERNAME};
use rtc::stun::error_code::{CODE_FORBIDDEN, CODE_UNAUTHORIZED, ErrorCode};
use rtc::stun::integrity::MessageIntegrity;
use rtc::stun::message::{CLASS_ERROR_RESPONSE, CLASS_REQUEST, METHOD_ALLOCATE, Message, MessageType, Setter};
use rtc::stun::textattrs::TextAttribute;
use serde_json::{Value, json};
use support::{FakeCore, envelope, tokens, wait_for};
use tokio::sync::Notify;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, RTCPeerConnectionState, RTCSessionDescription, Registry, register_default_interceptors,
};

const REALM: &str = "nestor";

/// A TURN server over UDP that knows one password.
struct Turn {
    url: String,
    /// Each authenticated allocation: its username, and whether its integrity matches the password.
    heard: Arc<Mutex<Vec<(String, bool)>>>,
}

impl Turn {
    async fn serve(password: &'static str) -> Self {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let url = format!("turn:{}?transport=udp", socket.local_addr().unwrap());
        let heard = Arc::new(Mutex::new(Vec::new()));
        let noted = heard.clone();
        tokio::spawn(async move {
            let provider = rtc::crypto::default_provider().unwrap();
            let crypto = provider.crypto();
            let mut buffer = [0; 1500];
            loop {
                let (size, from) = socket.recv_from(&mut buffer).await.unwrap();
                let mut request = Message::new();
                if request.unmarshal_binary(&buffer[..size]).is_err()
                    || request.typ != MessageType::new(METHOD_ALLOCATE, CLASS_REQUEST)
                {
                    continue;
                }
                let answer = match TextAttribute::get_from_as(&request, ATTR_USERNAME) {
                    Err(_) => CODE_UNAUTHORIZED,
                    Ok(username) => {
                        let username = username.text;
                        let key = MessageIntegrity::long_term_integrity_key(
                            username.clone(),
                            REALM.into(),
                            password.into(),
                            crypto,
                        )
                        .unwrap();
                        let signed = MessageIntegrity::check(&mut request, &key, crypto).is_ok();
                        noted.lock().unwrap().push((username, signed));
                        CODE_FORBIDDEN
                    }
                };
                let response = refusal(&request, answer);
                let _ = socket.send_to(&response, from).await;
            }
        });
        Self { url, heard }
    }

    fn heard(&self) -> Vec<(String, bool)> {
        self.heard.lock().unwrap().clone()
    }
}

/// The error response to `request`, with the realm and nonce a client signs with.
fn refusal(request: &Message, answer: ErrorCode) -> Vec<u8> {
    let setters: Vec<Box<dyn Setter>> = vec![
        Box::new(request.clone()),
        Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
        Box::new(answer),
        Box::new(TextAttribute::new(ATTR_REALM, REALM.into())),
        Box::new(TextAttribute::new(ATTR_NONCE, "n0nce".into())),
    ];
    let mut response = Message::new();
    response.build(&setters).unwrap();
    response.raw
}

fn acked(core: &FakeCore) -> Vec<String> {
    core.received_of("ack").iter().map(|ack| ack["payload"]["of"].as_str().unwrap().to_owned()).collect()
}

fn server(turn: &Turn, username: &str, password: &str) -> Value {
    json!({"urls": [turn.url, "turns:127.0.0.1:5349?transport=tcp"], "username": username, "credential": password})
}

#[tokio::test]
async fn every_new_connection_takes_the_last_servers_given_and_an_open_one_is_left_alone() {
    let (welcomed, renewed) = (Turn::serve("pa").await, Turn::serve("pb").await);
    let core = FakeCore {
        // webrtc-rs cannot use a URL it cannot read: skipped, the rest kept.
        ice: Some(json!([
            {"urls": ["turn:127.0.0.1:9?transport=UDP"], "username": "x", "credential": "y"},
            server(&welcomed, "1765400000:a", "pa"),
        ])),
        media_hold: Duration::from_secs(30),
        ..Default::default()
    };
    let (url, core) = core.serve().await;
    let (_dir, tokens) = tokens();
    tokens.save(&url, "enceinte-salon", "nst1_p0").unwrap();
    let shown = Arc::new(Mutex::new(Vec::new()));
    let light = shown.clone();
    let device = Device::new("enceinte-salon", "raspberry-pi-4", "salon").unwrap();
    let satellite = Satellite::builder(&url, Manifest::new(device, Vec::<&str>::new()).unwrap(), tokens)
        .language(Language::En)
        .backoff(Duration::from_millis(20), Duration::from_millis(40))
        .test_audio()
        .media_indicator(move |active: bool| light.lock().unwrap().push(active))
        .build()
        .unwrap();
    let observer = satellite.observer();
    let talking = async {
        wait_for(|| !welcomed.heard().is_empty()).await; // the voice, through the welcome's server
        core.send(envelope(
            "intent.media.open",
            "open-1",
            json!({"session": "call", "video": false, "audio": true, "max_s": 60}),
        ));
        wait_for(|| core.media_offers().len() == 1).await; // the call, its offer held by the core
        let servers = json!([server(&renewed, "1765443200:a", "pb")]);
        core.send(envelope("intent.ice", "ice-1", json!({"servers": servers})));
        wait_for(|| acked(&core).contains(&"ice-1".to_owned())).await;
        let before = welcomed.heard().len(); // the call's connection gathered before its offer
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(core.media_offers().len(), 1, "the open call is not offered again");
        assert_eq!(*shown.lock().unwrap(), [true], "nor ended");
        core.send(envelope("intent.media.close", "close-1", json!({"session": "call"})));
        wait_for(|| !renewed.heard().is_empty()).await; // the voice again, through the new server
        assert_eq!(welcomed.heard().len(), before, "the welcome's server is no longer used");
    };
    tokio::time::timeout(Duration::from_secs(20), satellite.run_until(talking)).await.unwrap().unwrap();
    assert_eq!(observer.welcome().unwrap().ice.len(), 2, "the welcome keeps the servers it gave");
    assert!(welcomed.heard().iter().all(|heard| *heard == ("1765400000:a".to_owned(), true)), "{:?}", welcomed.heard());
    assert!(renewed.heard().iter().all(|heard| *heard == ("1765443200:a".to_owned(), true)), "{:?}", renewed.heard());
}

/// The core's side of the voice: a peer that answers each offer and listens, kept up, each connection
/// counted.
#[derive(Clone, Default)]
struct Answerer {
    peers: Arc<Mutex<Vec<Arc<dyn PeerConnection>>>>,
    connected: Arc<AtomicUsize>,
}

struct Noted {
    gathered: Arc<Notify>,
    connected: Arc<AtomicUsize>,
}

#[async_trait]
impl PeerConnectionEventHandler for Noted {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gathered.notify_one();
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            self.connected.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Answerer {
    async fn answer(&self, offer: String) -> String {
        let mut media = MediaEngine::default();
        media.register_default_codecs().unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media).unwrap();
        let gathered = Arc::new(Notify::new());
        let noted = Noted { gathered: gathered.clone(), connected: self.connected.clone() };
        let peer = PeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().build())
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .with_handler(Arc::new(noted))
            .with_udp_addrs(vec!["0.0.0.0:0".to_owned()])
            .build()
            .await
            .unwrap();
        peer.set_remote_description(RTCSessionDescription::offer(offer).unwrap()).await.unwrap();
        let answer = peer.create_answer(None).await.unwrap();
        peer.set_local_description(answer).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), gathered.notified()).await;
        let sdp = peer.local_description().await.unwrap().sdp;
        self.peers.lock().unwrap().push(Arc::new(peer));
        sdp
    }

    fn connected(&self) -> usize {
        self.connected.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn newer_servers_remake_the_voice_once_nothing_occupies_the_device_never_during_a_conversation() {
    let (first, renewed, rested) = (Turn::serve("pa").await, Turn::serve("pb").await, Turn::serve("pc").await);
    let answerer = Answerer::default();
    let answering = answerer.clone();
    let core = FakeCore {
        ice: Some(json!([server(&first, "1765400000:a", "pa")])),
        answer_audio: Some(Arc::new(move |offer| {
            let answering = answering.clone();
            Box::pin(async move { answering.answer(offer).await })
        })),
        ..Default::default()
    };
    let (url, core) = core.serve().await;
    let (_dir, tokens) = tokens();
    tokens.save(&url, "enceinte-salon", "nst1_p0").unwrap();
    let device = Device::new("enceinte-salon", "raspberry-pi-4", "salon").unwrap();
    let satellite = Satellite::builder(&url, Manifest::new(device, Vec::<&str>::new()).unwrap(), tokens)
        .language(Language::En)
        .backoff(Duration::from_millis(20), Duration::from_millis(40))
        .test_audio()
        .build()
        .unwrap();
    let observer = satellite.observer();
    let talking = async {
        wait_for(|| answerer.connected() == 1).await; // the voice, up through the welcome's server
        assert!(observer.wake().unwrap(), "a person wakes it: a conversation");
        wait_for(|| observer.engaged().contains(&Use::Voice)).await;
        let servers = json!([server(&renewed, "1765443200:a", "pb")]);
        core.send(envelope("intent.ice", "ice-1", json!({"servers": servers})));
        wait_for(|| acked(&core).contains(&"ice-1".to_owned())).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(renewed.heard().is_empty(), "the conversation keeps its connection: nothing gathers anew");
        assert_eq!(core.offers().len(), 1, "nor is offered anew");
        core.send(envelope("intent.sleep", "sleep-1", json!({"reason": "ended"})));
        wait_for(|| answerer.connected() == 2).await; // asleep: the voice again, through the new server
        assert_eq!(core.offers().len(), 2, "once");
        let servers = json!([server(&rested, "1765486400:a", "pc")]);
        core.send(envelope("intent.ice", "ice-2", json!({"servers": servers})));
        wait_for(|| answerer.connected() == 3).await; // at rest already: at once, through the newest
    };
    tokio::time::timeout(Duration::from_secs(40), satellite.run_until(talking)).await.unwrap().unwrap();
    assert!(!renewed.heard().is_empty(), "the new offer gathered through the new server");
    assert!(renewed.heard().iter().all(|heard| *heard == ("1765443200:a".to_owned(), true)), "{:?}", renewed.heard());
    assert!(!rested.heard().is_empty());
    assert!(rested.heard().iter().all(|heard| *heard == ("1765486400:a".to_owned(), true)), "{:?}", rested.heard());
}
