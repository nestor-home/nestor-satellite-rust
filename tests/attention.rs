//! How far the device turns to the person, over a link to a fake core: every wake starts at a
//! glance, `intent.attention` asks for the conversation while awake, and sleep ends it.
#![cfg(feature = "voice")]
#![allow(clippy::unwrap_used)] // test helpers fail loudly

mod support;

use std::sync::Arc;
use std::time::Duration;

use nestor_satellite::{Device, Language, Manifest, Satellite, Use};
use serde_json::json;
use support::answerer::Answerer;
use support::{FakeCore, Outputs, envelope, tokens, wait_for};

#[tokio::test]
async fn each_wake_starts_at_a_glance_and_the_conversation_asked_for_lasts_until_sleep() {
    let answerer = Answerer::default();
    let answering = answerer.clone();
    let core = FakeCore {
        answer_audio: Some(Arc::new(move |offer| {
            let answering = answering.clone();
            Box::pin(async move { answering.answer(offer).await })
        })),
        ..Default::default()
    };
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
        core.send(envelope("intent.attention", "a-1", json!({"attention": "conversation"})));
        wait_for(|| acked("a-1")).await;
        core.send(envelope("intent.sleep", "s-1", json!({"reason": "ended"})));
        wait_for(|| !observer.engaged().contains(&Use::Voice)).await;
        core.send(envelope("intent.attention", "a-2", json!({"attention": "conversation"})));
        wait_for(|| acked("a-2")).await; // asleep: it no longer applies
        assert!(observer.wake().unwrap());
        wait_for(|| observer.engaged().contains(&Use::Voice)).await;
        let shown: Vec<String> =
            body.noted().into_iter().filter(|n| n.starts_with("attention") || n.starts_with("engaged")).collect();
        assert_eq!(
            shown,
            [
                "attention glance",
                "engaged [voice]",
                "attention conversation",
                "engaged []",
                "attention glance",
                "engaged [voice]"
            ]
        );
    };
    tokio::time::timeout(Duration::from_secs(20), satellite.run_until(talking)).await.unwrap().unwrap();
}
