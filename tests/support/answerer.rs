//! The core's side of the voice: a WebRTC peer that answers each offer (feature `voice`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Notify;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, RTCPeerConnectionState, RTCSessionDescription, Registry, register_default_interceptors,
};

/// The core's side of the voice: a peer that answers each offer and listens, kept up, each connection
/// counted.
#[derive(Clone, Default)]
pub struct Answerer {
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
    pub async fn answer(&self, offer: String) -> String {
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

    /// What a [`FakeCore`](super::FakeCore) answers the device's offers with: this answerer.
    pub fn answering(&self) -> super::AnswerAudio {
        let answerer = self.clone();
        std::sync::Arc::new(move |offer| {
            let answerer = answerer.clone();
            Box::pin(async move { answerer.answer(offer).await })
        })
    }

    pub fn connected(&self) -> usize {
        self.connected.load(Ordering::SeqCst)
    }
}
