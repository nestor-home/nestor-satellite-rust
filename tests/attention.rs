//! The conversation, over a link to a fake core: `intent.attention` holds it while the device is
//! awake, once, and it ends with the voice.
#![cfg(feature = "voice")]
#![allow(clippy::unwrap_used)] // test helpers fail loudly

mod support;

use std::time::Duration;

use nestor_satellite::{Device, Language, Manifest, Satellite, Use};
use serde_json::json;
use support::answerer::Answerer;
use support::{FakeCore, Outputs, envelope, tokens, wait_for};

#[tokio::test]
async fn the_conversation_asked_for_is_held_while_awake_once_and_sleeps_with_the_voice() {
    let answerer = Answerer::default();
    let core = FakeCore { answer_audio: Some(answerer.answering()), ..Default::default() };
    let (url, core) = core.serve().await;
    let (_dir, tokens) = tokens();
    tokens.save(&url, "robot-salon", "nst1_p0").unwrap();
    let device = Device::new("robot-salon", "reachy-mini", "salon").unwrap();
    let body = Outputs::default();
    let satellite = Satellite::builder(&url, Manifest::new(device, Vec::<&str>::new()).unwrap(), tokens)
        .language(Language::En)
        .body(body.clone())
        .test_audio()
        .build()
        .unwrap();
    let observer = satellite.observer();
    let acked = |id: &str| core.received_of("ack").iter().any(|ack| ack["payload"]["of"] == id);
    let talking = async {
        wait_for(|| answerer.connected() == 1).await;
        assert!(observer.wake().unwrap());
        for id in ["a-1", "a-2"] {
            core.send(envelope("intent.attention", id, json!({})));
            wait_for(|| acked(id)).await; // the second changes nothing
        }
        core.send(envelope("intent.sleep", "s-1", json!({"reason": "ended"})));
        wait_for(|| acked("s-1")).await;
        core.send(envelope("intent.attention", "a-3", json!({})));
        wait_for(|| acked("a-3")).await; // asleep: nothing changes
        assert!(observer.wake().unwrap());
        wait_for(|| observer.engaged().contains(&Use::Voice)).await;
        let shown: Vec<String> = body.noted().into_iter().filter(|n| n.starts_with("engaged")).collect();
        assert_eq!(shown, ["engaged [voice]", "engaged [voice conversation]", "engaged []", "engaged [voice]"]);
    };
    tokio::time::timeout(Duration::from_secs(20), satellite.run_until(talking)).await.unwrap().unwrap();
}
