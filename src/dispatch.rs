//! What the satellite does with each message from the core: hand intents to the body or the text
//! display and acknowledge them, hand updates, media sessions, the microphone's waking and
//! attention, tool calls and ICE servers to the link, take note of the welcome.
//!
//! It knows nothing of the transport: a driver with a link of its own can reuse it.

use std::sync::Arc;

use tracing::{debug, warn};

use crate::body::Body;
use crate::protocol::Attention;
use crate::text::TextDisplay;
use crate::wire::{self, IceServer, Intent, MediaIntent, Message, ToolCall, WakeIntent, WakeSetting, Welcome};

/// What the connection has to do after a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Nothing: the message was ignored or needs no answer.
    Nothing,
    /// The core welcomed the device: the link is up.
    Welcomed(Welcome),
    /// Send this reply (an `ack`, as JSON text).
    Reply(String),
    /// Send this reply (the `ack`), and install `version` if it is the one this device reported.
    Update {
        /// The `ack`, as JSON text.
        reply: String,
        /// The version asked for.
        version: String,
    },
    /// Send this reply (the `ack`), and open or end a media session, or take a still picture, as
    /// the rules of sessions allow.
    Media {
        /// The `ack`, as JSON text.
        reply: String,
        /// The intent's id (a still picture refers to it).
        of: String,
        /// What is asked.
        media: MediaIntent,
    },
    /// Send this reply (the `ack`), and listen or go back to sleep as the rules of waking allow.
    Wake {
        /// The `ack`, as JSON text.
        reply: String,
        /// What is asked.
        wake: WakeIntent,
    },
    /// Send this reply (the `ack`), and listen for the household's new word (W7).
    WakeWord {
        /// The `ack`, as JSON text.
        reply: String,
        /// The word, and its model when it has one.
        setting: WakeSetting,
    },
    /// Send this reply (the `ack`), and carry out the call with the device's tools.
    ToolCall {
        /// The `ack`, as JSON text.
        reply: String,
        /// The call.
        call: ToolCall,
    },
    /// Send this reply (the `ack`), and turn to the person as far as asked, while awake.
    Attention {
        /// The `ack`, as JSON text.
        reply: String,
        /// How far.
        attention: Attention,
    },
    /// Send this reply (the `ack`), and connect through these servers from now on (R1).
    Ice {
        /// The `ack`, as JSON text.
        reply: String,
        /// The STUN and TURN servers.
        servers: Vec<IceServer>,
    },
}

/// Turns the core's messages into calls on a [`Body`] and a [`TextDisplay`].
#[derive(Clone)]
pub struct Dispatcher {
    body: Arc<dyn Body>,
    text: Option<Arc<dyn TextDisplay>>,
}

impl Dispatcher {
    /// A dispatcher to `body`, without a text display: `intent.text` is acknowledged and dropped.
    pub fn new(body: Arc<dyn Body>) -> Self {
        Self { body, text: None }
    }

    /// Show the assistant's words (`intent.text`) on `display`.
    pub fn with_text(mut self, display: Arc<dyn TextDisplay>) -> Self {
        self.text = Some(display);
        self
    }

    /// Handle one message of the link (its text).
    pub fn handle(&self, text: &str) -> Outcome {
        let received = match wire::parse(text) {
            Ok(received) => received,
            Err(error) => {
                warn!(%error, "ignoring an off-contract message from the core");
                return Outcome::Nothing;
            }
        };
        self.body.heartbeat();
        match received.message {
            Message::Unknown(message_type) => {
                debug!(%message_type, "a message type this SDK does not know: ignored");
                Outcome::Nothing
            }
            Message::Welcome(welcome) => Outcome::Welcomed(welcome),
            Message::Intent(Intent::Update { version }) => {
                Outcome::Update { reply: wire::ack(&received.id).to_string(), version }
            }
            Message::Intent(Intent::Media(media)) => {
                Outcome::Media { reply: wire::ack(&received.id).to_string(), of: received.id, media }
            }
            Message::Intent(Intent::Wake(wake)) => Outcome::Wake { reply: wire::ack(&received.id).to_string(), wake },
            Message::Intent(Intent::WakeWord(setting)) => {
                Outcome::WakeWord { reply: wire::ack(&received.id).to_string(), setting }
            }
            Message::Intent(Intent::ToolCall(call)) => {
                Outcome::ToolCall { reply: wire::ack(&received.id).to_string(), call }
            }
            Message::Intent(Intent::Attention(attention)) => {
                Outcome::Attention { reply: wire::ack(&received.id).to_string(), attention }
            }
            Message::Intent(Intent::Ice(servers)) => {
                Outcome::Ice { reply: wire::ack(&received.id).to_string(), servers }
            }
            Message::Intent(intent) => {
                match intent {
                    Intent::Behavior(behavior) => self.body.behavior(behavior),
                    Intent::Expression { expression, intensity } => self.body.expression(expression, intensity),
                    Intent::Beat => self.body.beat(),
                    Intent::Identify => self.body.identify(),
                    Intent::Acknowledge(meaning) => self.body.acknowledge(meaning),
                    Intent::Text { text, last } => match &self.text {
                        Some(display) => display.show_text(&text, last),
                        None => debug!("intent.text without a text display: not shown"),
                    },
                    // handled above: the link carries them out
                    Intent::Update { .. }
                    | Intent::Media(_)
                    | Intent::Wake(_)
                    | Intent::WakeWord(_)
                    | Intent::ToolCall(_)
                    | Intent::Attention(_)
                    | Intent::Ice(_) => {}
                }
                Outcome::Reply(wire::ack(&received.id).to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::{Value, json};

    use super::*;
    use crate::protocol::{Behavior, Expression, Meaning};

    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn note(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl Body for Recorder {
        fn behavior(&self, behavior: Behavior) {
            self.note(format!("behavior {behavior}"));
        }
        fn expression(&self, expression: Expression, intensity: f64) {
            self.note(format!("expression {expression} {intensity}"));
        }
        fn beat(&self) {
            self.note("beat".into());
        }
        fn heartbeat(&self) {
            self.note("heartbeat".into());
        }
        fn identify(&self) {
            self.note("identify".into());
        }
        fn acknowledge(&self, meaning: Meaning) {
            self.note(format!("acknowledge {meaning}"));
        }
    }

    fn setup() -> (Arc<Recorder>, Dispatcher) {
        let body = Arc::new(Recorder::default());
        let shown = body.clone();
        let display = move |text: &str, last: bool| shown.note(format!("text {text} {last}"));
        (body.clone(), Dispatcher::new(body).with_text(Arc::new(display)))
    }

    fn message(message_type: &str, payload: Value) -> String {
        json!({"type": message_type, "id": "intent-7", "at": "2026-10-30T12:00:00+00:00", "payload": payload})
            .to_string()
    }

    fn acked(outcome: Outcome) -> Value {
        match outcome {
            Outcome::Reply(text) => serde_json::from_str(&text).unwrap(),
            other => panic!("no reply: {other:?}"),
        }
    }

    #[test]
    fn each_intent_reaches_the_body_and_is_acknowledged_by_its_id() {
        let (body, dispatcher) = setup();
        let replies = [
            dispatcher.handle(&message("intent.behavior", json!({"behavior": "speaking"}))),
            dispatcher.handle(&message("intent.expression", json!({"expression": "joy", "intensity": 0.8}))),
            dispatcher.handle(&message("intent.beat", json!({}))),
            dispatcher.handle(&message("intent.identify", json!({}))),
            dispatcher.handle(&message("intent.text", json!({"text": "Je regarde.", "final": false}))),
            dispatcher.handle(&message("intent.acknowledge", json!({"meaning": "heard"}))),
        ];
        for reply in replies {
            let ack = acked(reply);
            assert_eq!((ack["type"].as_str(), &ack["payload"]), (Some("ack"), &json!({"of": "intent-7"})));
        }
        assert_eq!(
            body.calls(),
            [
                "heartbeat",
                "behavior speaking",
                "heartbeat",
                "expression joy 0.8",
                "heartbeat",
                "beat",
                "heartbeat",
                "identify",
                "heartbeat",
                "text Je regarde. false",
                "heartbeat",
                "acknowledge heard"
            ]
        );
    }

    #[test]
    fn an_update_is_acknowledged_and_handed_to_the_link_not_the_body() {
        let (body, dispatcher) = setup();
        let Outcome::Update { reply, version } =
            dispatcher.handle(&message("intent.update", json!({"version": "0.6.0"})))
        else {
            panic!("not handed to the link");
        };
        assert_eq!(version, "0.6.0");
        assert_eq!(acked(Outcome::Reply(reply))["payload"], json!({"of": "intent-7"}));
        assert_eq!(body.calls(), ["heartbeat"]);
    }

    #[test]
    fn a_media_intent_is_acknowledged_and_handed_to_the_link_with_its_id() {
        let (body, dispatcher) = setup();
        let Outcome::Media { reply, of, media } = dispatcher.handle(&message("intent.media.snapshot", json!({})))
        else {
            panic!("not handed to the link");
        };
        assert_eq!((of.as_str(), media), ("intent-7", MediaIntent::Snapshot));
        assert_eq!(acked(Outcome::Reply(reply))["payload"], json!({"of": "intent-7"}));
        assert_eq!(body.calls(), ["heartbeat"]);
    }

    #[test]
    fn listening_and_sleeping_are_acknowledged_and_handed_to_the_link_not_the_body() {
        let (body, dispatcher) = setup();
        let Outcome::Wake { reply, wake } = dispatcher.handle(&message("intent.listen", json!({}))) else {
            panic!("not handed to the link");
        };
        assert_eq!(wake, WakeIntent::Listen);
        assert_eq!(acked(Outcome::Reply(reply))["payload"], json!({"of": "intent-7"}));
        assert!(matches!(
            dispatcher.handle(&message("intent.sleep", json!({"reason": "ended"}))),
            Outcome::Wake { wake: WakeIntent::Sleep, .. }
        ));
        assert_eq!(body.calls(), ["heartbeat", "heartbeat"]);
    }

    #[test]
    fn attention_is_acknowledged_and_handed_to_the_link_which_knows_whether_it_is_awake() {
        let (body, dispatcher) = setup();
        let Outcome::Attention { reply, attention } =
            dispatcher.handle(&message("intent.attention", json!({"attention": "conversation"})))
        else {
            panic!("not handed to the link");
        };
        assert_eq!(attention, Attention::Conversation);
        assert_eq!(acked(Outcome::Reply(reply))["payload"], json!({"of": "intent-7"}));
        assert_eq!(body.calls(), ["heartbeat"]);
    }

    #[test]
    fn a_tool_call_is_acknowledged_and_handed_to_the_link_not_the_body() {
        let (body, dispatcher) = setup();
        let asked = json!({"call_id": "c-1", "name": "nod", "arguments": {"times": 2}});
        let Outcome::ToolCall { reply, call } = dispatcher.handle(&message("intent.tool.call", asked)) else {
            panic!("not handed to the link");
        };
        assert_eq!((call.call_id.as_str(), call.name.as_str(), &call.arguments["times"]), ("c-1", "nod", &json!(2)));
        assert_eq!(acked(Outcome::Reply(reply))["payload"], json!({"of": "intent-7"}));
        assert_eq!(body.calls(), ["heartbeat"]);
    }

    #[test]
    fn the_welcome_is_reported_and_not_acknowledged() {
        let (_, dispatcher) = setup();
        let outcome = dispatcher
            .handle(&message("welcome", json!({"device_id": "a", "room": "salon", "capabilities": ["audio.capture"]})));
        assert!(matches!(outcome, Outcome::Welcomed(w) if w.room == "salon"));
    }

    #[test]
    fn without_a_text_display_the_assistant_s_words_are_still_acknowledged() {
        let body = Arc::new(Recorder::default());
        let dispatcher = Dispatcher::new(body.clone());
        let ack = acked(dispatcher.handle(&message("intent.text", json!({"text": "Bonjour."}))));
        assert_eq!(ack["payload"], json!({"of": "intent-7"}));
        assert_eq!(body.calls(), ["heartbeat"]);
    }

    #[test]
    fn an_unknown_type_is_heard_but_not_acknowledged_and_a_malformed_one_is_dropped() {
        let (body, dispatcher) = setup();
        assert_eq!(dispatcher.handle(&message("intent.dance", json!({}))), Outcome::Nothing);
        assert_eq!(dispatcher.handle(&message("intent.behavior", json!({"behavior": "x"}))), Outcome::Nothing);
        assert_eq!(dispatcher.handle("{"), Outcome::Nothing);
        assert_eq!(body.calls(), ["heartbeat"]);
    }
}
