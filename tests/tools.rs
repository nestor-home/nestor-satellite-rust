//! The device's tools and acknowledgements, over a link to a fake core: each call answered once, the
//! device engaged while a tool runs, each meaning of `intent.acknowledge` shown by the body and, with
//! a speaker, played as its cue.
#![allow(clippy::unwrap_used)] // test helpers fail loudly

mod support;

use std::sync::Arc;
use std::time::Duration;

use nestor_satellite::{
    ACKNOWLEDGE, Device, EXPRESSION, Error, IDENTIFY, Language, Manifest, Meaning, Risk, Satellite, SatelliteBuilder,
    TOOLS, TokenStore, Tool,
};
use serde_json::{Value, json};
use support::{FakeCore, Outputs, envelope, tokens, wait_for};
use tokio::sync::Semaphore;

fn builder(url: &str, tokens: &TokenStore) -> SatelliteBuilder {
    let device = Device::new("robot-salon", "reachy-mini", "salon").unwrap();
    Satellite::builder(url, Manifest::new(device, [IDENTIFY]).unwrap(), tokens.clone()).language(Language::En)
}

/// `nod` answers once `gate` lets it; `fail` always fails.
fn tools(gate: Arc<Semaphore>) -> [Tool; 2] {
    let times = json!({"type": "object", "properties": {"times": {"type": "integer"}}, "required": ["times"]});
    let nod = Tool::new("nod", "Nod the head.", times, Risk::Write, move |arguments| {
        let gate = gate.clone();
        async move {
            let _ = gate.acquire().await;
            Ok::<_, String>(format!("nodded {} times", arguments["times"]))
        }
    })
    .unwrap();
    let fail = Tool::new("fail", "Always fails.", json!({"type": "object"}), Risk::Read, |_| async {
        Err::<String, _>("the motors are off")
    })
    .unwrap();
    [nod, fail]
}

fn call(id: &str, name: &str, arguments: Value) -> Value {
    envelope("intent.tool.call", id, json!({"call_id": id, "name": name, "arguments": arguments}))
}

#[tokio::test]
async fn each_call_is_answered_once_and_the_device_is_engaged_while_a_tool_runs() {
    let script = vec![
        call("c-1", "nod", json!({"times": 2})),
        call("c-2", "fail", json!({})),
        call("c-3", "dance", json!({})),
        call("c-4", "nod", json!({"times": "twice"})),
    ];
    let (url, core) = FakeCore { script, ..Default::default() }.serve().await;
    let (_dir, tokens) = tokens();
    tokens.save(&url, "robot-salon", "nst1_p0").unwrap();
    let gate = Arc::new(Semaphore::new(0));
    let body = Outputs::default();
    let [nod, fail] = tools(gate.clone());
    let satellite = builder(&url, &tokens).body(body.clone()).tool(nod).tool(fail).build().unwrap();
    let manifest = satellite.manifest().to_json();
    assert!(manifest["capabilities"].as_array().unwrap().contains(&json!({"name": TOOLS})));
    assert_eq!(
        manifest["tools"].as_array().unwrap().iter().map(|t| (&t["name"], &t["risk"])).collect::<Vec<_>>(),
        [(&json!("fail"), &json!("read")), (&json!("nod"), &json!("write"))]
    );
    let answered = || core.received_of("observation.tool.result");
    let talking = async {
        wait_for(|| answered().len() == 3).await;
        assert_eq!(body.count("engaged [tool]"), 1, "nod still runs: {:?}", body.noted());
        gate.add_permits(1);
        wait_for(|| answered().len() == 4).await;
        wait_for(|| body.count("engaged []") == 1).await;
    };
    tokio::time::timeout(Duration::from_secs(10), satellite.run_until(talking)).await.unwrap().unwrap();

    let mut results: Vec<Value> = answered().into_iter().map(|m| m["payload"].clone()).collect();
    results.sort_by_key(|r| r["call_id"].as_str().unwrap().to_owned());
    assert_eq!(results[0], json!({"call_id": "c-1", "output": "nodded 2 times"}));
    assert_eq!(results[1], json!({"call_id": "c-2", "error": "the motors are off"}));
    assert_eq!(results[2], json!({"call_id": "c-3", "error": "this device has no tool dance"}));
    assert!(results[3]["error"].as_str().unwrap().starts_with("invalid arguments"), "{}", results[3]);
    assert_eq!(core.received_of("ack").len(), 4, "every call acknowledged");
}

#[tokio::test]
async fn a_call_is_answered_with_an_error_and_not_carried_out_when_the_household_did_not_allow_the_device_s_tools() {
    let script = vec![call("c-1", "fail", json!({})), envelope("intent.identify", "i-2", json!({}))];
    let (url, core) = FakeCore { script, withheld: vec![TOOLS], ..Default::default() }.serve().await;
    let (_dir, tokens) = tokens();
    tokens.save(&url, "robot-salon", "nst1_p0").unwrap();
    let body = Outputs::default();
    let [_, fail] = tools(Arc::new(Semaphore::new(0)));
    let satellite = builder(&url, &tokens).body(body.clone()).tool(fail).build().unwrap();
    let identified = async {
        wait_for(|| body.count("identify") == 1).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    satellite.run_until(identified).await.unwrap();
    let answered: Vec<Value> =
        core.received_of("observation.tool.result").iter().map(|m| m["payload"].clone()).collect();
    assert_eq!(answered, [json!({"call_id": "c-1", "error": "this device's tools are not allowed"})]);
    assert_eq!(body.count("engaged"), 0, "not carried out");
}

#[test]
fn tools_declared_without_a_tool_or_given_twice_are_refused() {
    let (_dir, tokens) = tokens();
    let device = Device::new("robot-salon", "reachy-mini", "salon").unwrap();
    let by_hand = Satellite::builder("http://127.0.0.1:9", Manifest::new(device, [TOOLS]).unwrap(), tokens.clone());
    assert!(matches!(by_hand.build(), Err(Error::NotProvided(c)) if c == TOOLS));
    let [_, fail] = tools(Arc::new(Semaphore::new(0)));
    let twice = builder("http://127.0.0.1:9", &tokens).tool(fail.clone()).tool(fail);
    assert!(matches!(twice.build(), Err(Error::Protocol(_))));
    let none = builder("http://127.0.0.1:9", &tokens).build().unwrap();
    assert!(none.manifest().to_json().get("tools").is_none(), "no tools, no speaker: no key");
    let volume = Tool::new("volume", "Louder.", json!({"type": "object"}), Risk::Write, |_| async {
        Ok::<_, String>(String::new())
    });
    assert!(volume.is_err(), "volume is built in");
}

#[test]
fn a_device_that_can_show_a_quick_action_declares_it_and_no_other_may() {
    let (_dir, tokens) = tokens();
    let declares = |capabilities: &[&str]| {
        let device = Device::new("robot-salon", "reachy-mini", "salon").unwrap();
        let manifest = Manifest::new(device, capabilities.iter().copied()).unwrap();
        Satellite::builder("http://127.0.0.1:9", manifest, tokens.clone()).build().map(|satellite| {
            satellite.manifest().to_json()["capabilities"].as_array().unwrap().contains(&json!({"name": ACKNOWLEDGE}))
        })
    };
    assert!(declares(&[EXPRESSION]).unwrap(), "a body that nods");
    assert!(!declares(&[IDENTIFY]).unwrap(), "neither a speaker nor expressions");
    assert!(matches!(declares(&[ACKNOWLEDGE]), Err(Error::NotProvided(c)) if c == ACKNOWLEDGE), "not by hand");
}

/// `intent.acknowledge` saying `meaning`.
fn acknowledge(id: &str, meaning: Meaning) -> Value {
    envelope("intent.acknowledge", id, json!({ "meaning": meaning }))
}

#[tokio::test]
async fn each_meaning_reaches_the_body() {
    let script = vec![
        acknowledge("i-1", Meaning::Heard),
        acknowledge("i-2", Meaning::Done),
        acknowledge("i-3", Meaning::Failed),
    ];
    let (url, core) = FakeCore { script, ..Default::default() }.serve().await;
    let (_dir, tokens) = tokens();
    tokens.save(&url, "robot-salon", "nst1_p0").unwrap();
    let body = Outputs::default();
    let satellite = builder(&url, &tokens).body(body.clone()).build().unwrap();
    satellite.run_until(wait_for(|| body.count("acknowledge") == 3)).await.unwrap();
    let shown: Vec<String> = body.noted().into_iter().filter(|n| n.starts_with("acknowledge")).collect();
    assert_eq!(shown, ["acknowledge heard", "acknowledge done", "acknowledge failed"]);
    wait_for(|| core.received_of("ack").len() == 3).await;
}

/// With a speaker, the cue of each meaning of `intent.acknowledge`, and the built-in tool `volume`.
#[cfg(feature = "voice")]
mod cues {
    use nestor_satellite::{AUDIO_PLAYBACK, RecordingSink, SilenceSource};

    use super::*;

    /// How many loud samples the speaker plays for `meaning`, with playback `withheld` or not, and
    /// the cues of `cues` only.
    async fn played(meaning: Meaning, withheld: Vec<&'static str>, cues: &[Meaning]) -> usize {
        let script = vec![acknowledge("i-1", meaning)];
        let (url, core) = FakeCore { script, withheld, ..Default::default() }.serve().await;
        let (_dir, tokens) = tokens();
        tokens.save(&url, "robot-salon", "nst1_p0").unwrap();
        let speaker = RecordingSink::new();
        let body = Outputs::default();
        let satellite =
            builder(&url, &tokens).body(body.clone()).sink(speaker.clone()).cues(cues.to_vec()).build().unwrap();
        let acknowledged = async {
            wait_for(|| core.received_of("ack").len() == 1).await;
            tokio::time::sleep(Duration::from_millis(400)).await;
        };
        satellite.run_until(acknowledged).await.unwrap();
        assert_eq!(body.count("acknowledge"), 1);
        speaker.played().iter().filter(|sample| sample.unsigned_abs() > 1_000).count()
    }

    #[test]
    fn a_speaker_declares_the_acknowledgement() {
        let (_dir, tokens) = tokens();
        let satellite = builder("http://127.0.0.1:9", &tokens).sink(RecordingSink::new()).build().unwrap();
        let declared = satellite.manifest().to_json()["capabilities"].clone();
        assert!(declared.as_array().unwrap().contains(&json!({"name": ACKNOWLEDGE})), "{declared}");
    }

    #[tokio::test]
    async fn a_speaker_plays_each_meaning_s_cue_only_when_it_may_play() {
        for meaning in Meaning::ALL {
            assert!(played(meaning, vec![], &Meaning::ALL).await > 0, "the cue of {meaning} is heard");
        }
        assert_eq!(
            played(Meaning::Done, vec![AUDIO_PLAYBACK], &Meaning::ALL).await,
            0,
            "playback not allowed: silence"
        );
    }

    #[tokio::test]
    async fn only_the_chosen_cues_play_and_the_body_still_receives_every_meaning() {
        let cues = [Meaning::Done, Meaning::Failed];
        assert_eq!(played(Meaning::Heard, vec![], &cues).await, 0, "no cue when heard");
        assert!(played(Meaning::Done, vec![], &cues).await > 0, "done still heard");
        assert!(played(Meaning::Failed, vec![], &cues).await > 0, "failed still heard");
    }

    #[tokio::test]
    async fn no_cue_during_a_call() {
        let core = FakeCore { media_hold: Duration::from_secs(30), ..Default::default() };
        let (url, core) = core.serve().await;
        let (_dir, tokens) = tokens();
        tokens.save(&url, "robot-salon", "nst1_p0").unwrap();
        let speaker = RecordingSink::new();
        let body = Outputs::default();
        let satellite = builder(&url, &tokens)
            .body(body.clone())
            .source(SilenceSource::new())
            .sink(speaker.clone())
            .build()
            .unwrap();
        let calling = async {
            wait_for(|| !core.offers().is_empty()).await;
            core.send(envelope(
                "intent.media.open",
                "open-1",
                json!({"session": "call", "video": false, "audio": true, "max_s": 60}),
            ));
            wait_for(|| core.media_offers().len() == 1).await;
            core.send(acknowledge("i-1", Meaning::Failed));
            wait_for(|| body.count("acknowledge") == 1).await;
            tokio::time::sleep(Duration::from_millis(400)).await;
        };
        tokio::time::timeout(Duration::from_secs(10), satellite.run_until(calling)).await.unwrap().unwrap();
        assert!(speaker.played().iter().all(|sample| sample.unsigned_abs() <= 1_000), "no cue over the call");
    }

    #[test]
    fn a_speaker_has_the_built_in_volume_tool() {
        let (_dir, tokens) = tokens();
        let satellite = builder("http://127.0.0.1:9", &tokens).sink(RecordingSink::new()).build().unwrap();
        let manifest = satellite.manifest().to_json();
        assert!(manifest["capabilities"].as_array().unwrap().contains(&json!({"name": TOOLS})));
        assert_eq!(
            manifest["tools"],
            json!([{
                "name": "volume",
                "description": "Turn this device's sound up or down, or set it to a level from 0 to 100.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "change": {"type": "string", "enum": ["up", "down", "set"]},
                        "level": {"type": "integer", "minimum": 0, "maximum": 100},
                    },
                    "required": ["change"],
                    "additionalProperties": false,
                },
                "risk": "write",
            }])
        );
        assert_eq!(satellite.volume().unwrap().level(), 100, "the sound unchanged by default");
        let silent = builder("http://127.0.0.1:9", &tokens).build().unwrap();
        assert!(silent.manifest().to_json().get("tools").is_none() && silent.volume().is_none());
    }

    /// The loudest sample played since `from`.
    fn peak(speaker: &RecordingSink, from: usize) -> u16 {
        speaker.played()[from..].iter().map(|sample| sample.unsigned_abs()).max().unwrap_or(0)
    }

    #[tokio::test]
    async fn the_assistant_turns_the_sound_down_and_it_stays_down_after_a_restart() {
        let (url, core) = FakeCore::default().serve().await;
        let (_dir, tokens) = tokens();
        tokens.save(&url, "robot-salon", "nst1_p0").unwrap();
        let speaker = RecordingSink::new();
        let satellite = builder(&url, &tokens).sink(speaker.clone()).build().unwrap();
        let answers = || -> Vec<Value> {
            core.received_of("observation.tool.result").iter().map(|m| m["payload"].clone()).collect()
        };
        let cued = |id: &'static str| {
            let (core, speaker) = (&core, &speaker);
            async move {
                let before = speaker.played().len();
                core.send(acknowledge(id, Meaning::Done));
                wait_for(|| speaker.played().len() > before + 4_800).await;
                tokio::time::sleep(Duration::from_millis(400)).await;
                before
            }
        };
        let (mut loud, mut soft) = (0, 0);
        let talking = async {
            wait_for(|| !core.linked().is_empty()).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            loud = peak(&speaker, cued("i-1").await);
            for (id, arguments) in [
                ("c-1", json!({"change": "up"})),
                ("c-2", json!({"change": "set"})),
                ("c-3", json!({"change": "set", "level": 45})),
                ("c-4", json!({"change": "down"})),
            ] {
                core.send(call(id, "volume", arguments));
                let answered = answers().len();
                wait_for(|| answers().len() > answered).await;
            }
            soft = peak(&speaker, cued("i-2").await);
        };
        tokio::time::timeout(Duration::from_secs(10), satellite.run_until(talking)).await.unwrap().unwrap();
        assert_eq!(
            answers(),
            [
                json!({"call_id": "c-1", "output": "The volume is now 100."}),
                json!({"call_id": "c-2", "error": "invalid arguments: set needs a level"}),
                json!({"call_id": "c-3", "output": "The volume is now 45."}),
                json!({"call_id": "c-4", "output": "The volume is now 30."}),
            ]
        );
        assert!(loud > 1_000, "the cue is heard: {loud}");
        let ratio = f64::from(soft) / f64::from(loud);
        assert!((0.28..=0.32).contains(&ratio), "played at 30: {soft} against {loud}");

        let restarted = builder(&url, &tokens).sink(RecordingSink::new()).build().unwrap();
        assert_eq!(restarted.volume().unwrap().level(), 30, "kept across a restart");
        restarted.volume().unwrap().set(100);
        let again = builder(&url, &tokens).sink(RecordingSink::new()).build().unwrap();
        assert_eq!(again.volume().unwrap().level(), 100, "the application changes it too");
        assert_eq!(tokens.load(&url, "robot-salon").as_deref(), Some("nst1_p0"), "the token stays");
    }
}
