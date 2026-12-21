//! Messages on the link: one JSON envelope `{"type", "id", "at", "payload"}` per WebSocket text frame.
//!
//! The satellite sends `hello` first, then `ack`s, observations (`observation.wake`,
//! `observation.wake.cancelled`, `observation.wake_word` and `observation.tool.result` included),
//! typed text, `update.status` and `media.snapshot`; the core sends `welcome` and `intent.*`
//! (`intent.media.*`, `intent.listen`, `intent.sleep`, `intent.wake_word`, `intent.tool.call`,
//! `intent.acknowledge`, `intent.attention` and `intent.ice` included).
//! Decoding is as strict as the server's: exactly the four envelope keys,
//! an id of 1 to 64 characters, an ISO 8601 time, and a payload without unknown fields. A message
//! *type* this SDK does not know is not an error, though ([`Message::Unknown`]): a newer core does
//! not break an older driver.

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};

use crate::protocol::{Attention, Behavior, Expression, Manifest, Meaning, ProtocolError, WakeBy, WakeEngine};

/// `hello`: the first message of a link, the device's manifest and its token.
pub const HELLO: &str = "hello";
/// `ack`: an intent was received.
pub const ACK: &str = "ack";
/// `input.text`: what a person typed on the device.
pub const INPUT_TEXT: &str = "input.text";
/// `observation.person.detected`: people seen by the device's own detector.
pub const PERSON_DETECTED: &str = "observation.person.detected";
/// `observation.speech.activity`: voice activity started or stopped.
pub const SPEECH_ACTIVITY: &str = "observation.speech.activity";
/// `observation.wake`: the device woke, its microphone goes to the core.
pub const WAKE: &str = "observation.wake";
/// `observation.wake.cancelled`: a person cut the device off while it was awake.
pub const WAKE_CANCELLED: &str = "observation.wake.cancelled";
/// `observation.wake_word`: what listens for the household's word, once a word or model given is
/// applied.
pub const WAKE_WORD: &str = "observation.wake_word";
/// `update.status`: where the device's own software stands.
pub const UPDATE_STATUS: &str = "update.status";
/// `observation.tool.result`: what a tool of the device gave, or why it did not.
pub const TOOL_RESULT: &str = "observation.tool.result";
/// `media.snapshot`: a still picture the core asked for.
pub const MEDIA_SNAPSHOT: &str = "media.snapshot";
/// `welcome`: the core's answer to `hello`.
pub const WELCOME: &str = "welcome";
/// `intent.behavior`: the assistant's attitude changed.
pub const INTENT_BEHAVIOR: &str = "intent.behavior";
/// `intent.expression`: an expression to perform now.
pub const INTENT_EXPRESSION: &str = "intent.expression";
/// `intent.beat`: a word is being played.
pub const INTENT_BEAT: &str = "intent.beat";
/// `intent.identify`: a person asks the device to make itself noticed.
pub const INTENT_IDENTIFY: &str = "intent.identify";
/// `intent.text`: the assistant's words, to show.
pub const INTENT_TEXT: &str = "intent.text";
/// `intent.update`: a person asks the device to install a newer version of its software.
pub const INTENT_UPDATE: &str = "intent.update";
/// `intent.media.open`: a person opened a session to watch or call through the device.
pub const INTENT_MEDIA_OPEN: &str = "intent.media.open";
/// `intent.media.close`: a session ends.
pub const INTENT_MEDIA_CLOSE: &str = "intent.media.close";
/// `intent.media.snapshot`: a person asks for a still picture.
pub const INTENT_MEDIA_SNAPSHOT: &str = "intent.media.snapshot";
/// `intent.listen`: listen for the answer to what the core just said aloud.
pub const INTENT_LISTEN: &str = "intent.listen";
/// `intent.sleep`: back to sleep, only silence goes out.
pub const INTENT_SLEEP: &str = "intent.sleep";
/// `intent.wake_word`: the household's wake word or its model changed.
pub const INTENT_WAKE_WORD: &str = "intent.wake_word";
/// `intent.tool.call`: the assistant calls a tool of the device.
pub const INTENT_TOOL_CALL: &str = "intent.tool.call";
/// `intent.acknowledge`: what the core says of a turn (heard, done, failed); show it briefly, say nothing.
pub const INTENT_ACKNOWLEDGE: &str = "intent.acknowledge";
/// `intent.attention`: how far the awake device turns to the person (glance, conversation).
pub const INTENT_ATTENTION: &str = "intent.attention";
/// `intent.ice`: the STUN and TURN servers to connect with from now on (R1).
pub const INTENT_ICE: &str = "intent.ice";

/// At most this many characters typed in one `input.text`.
pub const MAX_INPUT_TEXT: usize = 4_000;
/// At most this many characters in one `intent.text`.
pub const MAX_INTENT_TEXT: usize = 16_000;
/// At most this many characters in a media session's id.
pub const MAX_SESSION_ID: usize = 64;
/// The longest a media session may last, in seconds.
pub const MAX_MEDIA_S: u32 = 3_600;
/// At most this many characters in a wake word.
pub const MAX_WAKE_WORD: usize = 64;
/// At most this many characters in why a wake word model could not be used.
pub const MAX_WAKE_ERROR: usize = 500;
/// At most this many written variants of the household's wake word.
pub const MAX_WAKE_VARIANTS: usize = 10;
/// The sensitivity of a wake word when none is given: the middle.
pub const DEFAULT_WAKE_SENSITIVITY: f64 = 0.5;
/// At most this many characters in a tool call's id.
pub const MAX_CALL_ID: usize = 64;
/// At most this many characters in what a tool gave (`output`): more is cut.
pub const MAX_TOOL_OUTPUT: usize = 8_000;
/// At most this many characters in why a tool did not answer (`error`): more is cut.
pub const MAX_TOOL_ERROR: usize = 500;
/// At most this many characters of base64 in a `media.snapshot`: about 3 MB of JPEG.
pub const MAX_SNAPSHOT: usize = 4_000_000;
/// At most this many ICE servers in `welcome.ice` or `intent.ice`.
pub const MAX_ICE_SERVERS: usize = 4;
/// At most this many URLs for one ICE server.
pub const MAX_ICE_URLS: usize = 8;
/// At most this many characters in an ICE server's URL, `username` or `credential`.
pub const MAX_ICE_TEXT: usize = 512;

const MAX_ID: usize = 64;
const MAX_VERSION: usize = 64;

/// Where the device's own software stands (`update.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateState {
    /// Nothing newer was found.
    Current,
    /// A newer version can be installed.
    Available,
    /// It installs a version, then starts again on it.
    Installing,
    /// A version did not install or did not start: it went back to the one it runs.
    Failed,
}

/// A message in its envelope, with a fresh id and the current time.
pub fn envelope(message_type: &str, payload: Value) -> Value {
    json!({
        "type": message_type,
        "id": uuid::Uuid::new_v4().simple().to_string(),
        "at": Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false),
        "payload": payload,
    })
}

/// `hello {manifest, token}`.
pub fn hello(manifest: &Manifest, token: &str) -> Value {
    envelope(HELLO, json!({ "manifest": manifest.to_json(), "token": token }))
}

/// `ack {of}`: the intent `intent_id` was received.
pub fn ack(intent_id: &str) -> Value {
    envelope(ACK, json!({ "of": intent_id }))
}

/// `input.text {text}`: 1 to 4,000 characters, as typed.
pub fn input_text(text: &str) -> Result<Value, ProtocolError> {
    let length = text.chars().count();
    if !(1..=MAX_INPUT_TEXT).contains(&length) {
        return Err(ProtocolError::new(format!("typed text has 1 to {MAX_INPUT_TEXT} characters, not {length}")));
    }
    Ok(envelope(INPUT_TEXT, json!({ "text": text })))
}

/// `observation.person.detected {count, confidence}`; `confidence` is between 0 and 1.
pub fn person_detected(count: u32, confidence: f64) -> Result<Value, ProtocolError> {
    Ok(envelope(PERSON_DETECTED, json!({ "count": count, "confidence": unit(confidence)? })))
}

/// `observation.speech.activity {active}`.
pub fn speech_activity(active: bool) -> Value {
    envelope(SPEECH_ACTIVITY, json!({ "active": active }))
}

/// `observation.wake {by: word, word, score}`: the device heard its `word` (1 to 64 characters), as
/// sure as `score` (0 to 1), and woke (W2, W3).
pub fn wake_word(word: &str, score: f64) -> Result<Value, ProtocolError> {
    checked_word(word)?;
    Ok(envelope(WAKE, json!({ "by": WakeBy::Word.as_str(), "word": word, "score": unit(score)? })))
}

/// `observation.wake {by: manual}`: a person woke the device (W2, W3).
pub fn wake_manual() -> Value {
    envelope(WAKE, json!({ "by": WakeBy::Manual.as_str() }))
}

/// `observation.wake {by: listen}`: the device took the core's `intent.listen` (W5).
pub fn wake_listen() -> Value {
    envelope(WAKE, json!({ "by": WakeBy::Listen.as_str() }))
}

/// `observation.wake_word {word, engine, error?}`: what listens for `word` now, and why the model given
/// could not be used (`error`, cut to 500 characters; absent when nothing went wrong).
pub fn wake_word_engine(word: &str, engine: WakeEngine, error: Option<&str>) -> Result<Value, ProtocolError> {
    checked_word(word)?;
    let error = error.map(|error| problem(error, MAX_WAKE_ERROR, "unknown error"));
    let mut payload = json!({ "word": word, "engine": engine.as_str() });
    if let Some(error) = error {
        payload["error"] = json!(error);
    }
    Ok(envelope(WAKE_WORD, payload))
}

/// What went wrong, trimmed and cut to `max` characters; `fallback` when nothing is said.
fn problem(error: &str, max: usize, fallback: &str) -> String {
    let error = error.trim();
    let error = if error.is_empty() { fallback } else { error };
    error.chars().take(max).collect()
}

/// `observation.tool.result {call_id, output | error}`: what the tool of the call `call_id` gave
/// (`Ok`, cut to 8,000 characters) or why it did not (`Err`, cut to 500).
pub fn tool_result(call_id: &str, answer: Result<&str, &str>) -> Value {
    let payload = match answer {
        Ok(output) => json!({ "call_id": call_id, "output": output.chars().take(MAX_TOOL_OUTPUT).collect::<String>() }),
        Err(error) => json!({ "call_id": call_id, "error": problem(error, MAX_TOOL_ERROR, "failed") }),
    };
    envelope(TOOL_RESULT, payload)
}

fn checked_word(word: &str) -> Result<(), ProtocolError> {
    let length = word.chars().count();
    if (1..=MAX_WAKE_WORD).contains(&length) {
        Ok(())
    } else {
        Err(ProtocolError::new(format!("a wake word has 1 to {MAX_WAKE_WORD} characters, not {length}")))
    }
}

/// `observation.wake.cancelled {}`: a person cut the device off while it was awake (W4).
pub fn wake_cancelled() -> Value {
    envelope(WAKE_CANCELLED, json!({}))
}

/// `update.status {state, version}`: `version` (1 to 64 characters) goes with every state but
/// [`UpdateState::Current`], and only with them.
pub fn update_status(state: UpdateState, version: Option<&str>) -> Result<Value, ProtocolError> {
    match (state, version) {
        (UpdateState::Current, None) => Ok(envelope(UPDATE_STATUS, json!({ "state": state }))),
        (UpdateState::Current, Some(_)) | (_, None) => {
            Err(ProtocolError::new("update.status: a version goes with every state but current, and only with them"))
        }
        (_, Some(version)) => {
            Ok(envelope(UPDATE_STATUS, json!({ "state": state, "version": checked_version(version)? })))
        }
    }
}

/// `media.snapshot {of, jpeg}`: the still picture asked by the intent `of`, a JPEG sent in base64.
pub fn snapshot(of: &str, jpeg: &[u8]) -> Result<Value, ProtocolError> {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(jpeg);
    if !(1..=MAX_SNAPSHOT).contains(&encoded.len()) {
        return Err(ProtocolError::new(format!("a still picture holds 1 to {MAX_SNAPSHOT} characters in base64")));
    }
    Ok(envelope(MEDIA_SNAPSHOT, json!({ "of": of, "jpeg": encoded })))
}

fn checked_version(version: &str) -> Result<&str, ProtocolError> {
    let length = version.chars().count();
    if (1..=MAX_VERSION).contains(&length) {
        Ok(version)
    } else {
        Err(ProtocolError::new(format!("a version has 1 to {MAX_VERSION} characters, not {length}")))
    }
}

/// The core's answer to `hello`: where the device is and what it was allowed to do.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Welcome {
    /// The paired device id.
    pub device_id: String,
    /// The paired room.
    pub room: String,
    /// What the household allowed, among what was declared.
    pub capabilities: BTreeSet<String>,
    /// The core talks with the device: allowed audio, it offers its voice (A1). Without, its audio
    /// only serves the calls a person opens.
    #[serde(default = "talks")]
    pub voice: bool,
    /// The household's wake word, and its model when it has one: given when `audio.capture` is
    /// allowed.
    #[serde(default, deserialize_with = "present")]
    pub wake: Option<WakeSetting>,
    /// The STUN and TURN servers every WebRTC connection of the link uses until `intent.ice` gives
    /// others (R1); none (absent) on a core reached directly.
    #[serde(default)]
    pub ice: Vec<IceServer>,
}

/// A STUN or TURN server the core gives (`welcome.ice`, `intent.ice`), named as the W3C's
/// `RTCIceServer`. Its credentials, short-lived, are never logged.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IceServer {
    /// 1 to 8 `stun:`, `stuns:`, `turn:` or `turns:` URLs.
    pub urls: Vec<String>,
    /// The username, given with `credential` when `urls` holds a `turn:` or `turns:` URL, absent
    /// otherwise.
    #[serde(default, deserialize_with = "present")]
    pub username: Option<String>,
    /// The TURN password, given with `username`.
    #[serde(default, deserialize_with = "present")]
    pub credential: Option<String>,
}

impl std::fmt::Debug for IceServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IceServer")
            .field("urls", &self.urls)
            .field("username", &self.username)
            .field("credential", &self.credential.as_ref().map(|_| "…"))
            .finish()
    }
}

/// Refused as the schemas refuse them.
fn checked_ice(servers: &[IceServer], message_type: &str) -> Result<(), ProtocolError> {
    let refused = |what: String| Err(ProtocolError::new(format!("{message_type}: {what}")));
    if servers.len() > MAX_ICE_SERVERS {
        return refused(format!("at most {MAX_ICE_SERVERS} servers"));
    }
    for server in servers {
        if !(1..=MAX_ICE_URLS).contains(&server.urls.len()) {
            return refused(format!("a server has 1 to {MAX_ICE_URLS} URLs"));
        }
        if let Some(url) = server.urls.iter().find(|url| !ice_url(url)) {
            return refused(format!(
                "{url:?} is not a stun:, stuns:, turn: or turns: URL of 6 to {MAX_ICE_TEXT} characters"
            ));
        }
        let turn = server.urls.iter().any(|url| url.starts_with("turn"));
        if server.username.is_some() != turn || server.credential.is_some() != turn {
            return refused("a TURN server has a username and a credential, a STUN server neither".into());
        }
        let sized = |text: &String| (1..=MAX_ICE_TEXT).contains(&text.chars().count());
        if !server.username.iter().chain(&server.credential).all(sized) {
            return refused(format!("username and credential have 1 to {MAX_ICE_TEXT} characters"));
        }
    }
    Ok(())
}

/// `^(stun|stuns|turn|turns):\S+$`, 6 to 512 characters.
fn ice_url(url: &str) -> bool {
    let address = ["stun:", "stuns:", "turn:", "turns:"].iter().find_map(|scheme| url.strip_prefix(scheme));
    address.is_some_and(|address| !address.is_empty() && !address.contains(char::is_whitespace))
        && (6..=MAX_ICE_TEXT).contains(&url.chars().count())
}

/// A field that may be missing, never `null`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// The household's wake word (`welcome.wake`, `intent.wake_word`): one for every satellite.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeSetting {
    /// The word as people say it, 1 to 64 characters.
    pub word: String,
    /// Other spellings that should wake the device too ("Ritchie"), 0 to 10, each 1 to 64 characters.
    pub variants: Vec<String>,
    /// From 0 to 1: higher wakes more easily (and more often by mistake).
    pub sensitivity: f64,
    /// A model trained elsewhere for the word, fetched from the core; absent (`None`): keyword spotting.
    #[serde(default, deserialize_with = "present")]
    pub model: Option<WakeModel>,
}

/// A wake word model the core holds (`GET /satellites/{device_id}/wake-model/{sha256}`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeModel {
    /// What reads it, as declared when it was uploaded (`livekit-v2`): a device fetches it only with
    /// an engine for this format.
    pub format: String,
    /// Its SHA-256, 64 lowercase hexadecimal digits: checked before it is used.
    pub sha256: String,
    /// Its size in bytes.
    pub size: u64,
}

impl WakeSetting {
    /// A word given on the device, without a model: refused as the schemas refuse it.
    pub fn new(
        word: impl Into<String>,
        variants: impl IntoIterator<Item = impl Into<String>>,
        sensitivity: f64,
    ) -> Result<Self, ProtocolError> {
        let setting = Self {
            word: word.into(),
            variants: variants.into_iter().map(Into::into).collect(),
            sensitivity,
            model: None,
        };
        setting.check("wake word")?;
        Ok(setting)
    }

    /// Refused as the schemas refuse it.
    fn check(&self, message_type: &str) -> Result<(), ProtocolError> {
        let refused = |what: String| ProtocolError::new(format!("{message_type}: {what}"));
        checked_word(&self.word).map_err(|e| refused(e.to_string()))?;
        if self.variants.len() > MAX_WAKE_VARIANTS {
            return Err(refused(format!("at most {MAX_WAKE_VARIANTS} variants")));
        }
        for (at, variant) in self.variants.iter().enumerate() {
            checked_word(variant).map_err(|e| refused(format!("variant: {e}")))?;
            if self.variants[..at].contains(variant) {
                return Err(refused(format!("the variant {variant:?} is given twice")));
            }
        }
        unit(self.sensitivity).map_err(|e| refused(format!("sensitivity: {e}")))?;
        if let Some(model) = &self.model {
            let hex = model.sha256.len() == 64 && model.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !hex {
                return Err(refused("model.sha256 is 64 lowercase hex digits".into()));
            }
            if model.size == 0 {
                return Err(refused("model.size is at least 1".into()));
            }
            if !format_name(&model.format) {
                return Err(refused(format!("model.format {:?} is not a format name", model.format)));
            }
        }
        Ok(())
    }
}

/// `^[a-z0-9][a-z0-9._-]{0,63}$`: lowercase letters and digits, then dots, underscores and dashes too.
fn format_name(format: &str) -> bool {
    let mut bytes = format.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && format.len() <= 64
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn talks() -> bool {
    true
}

/// An intent of the core, to carry out and acknowledge.
#[derive(Debug, Clone, PartialEq)]
pub enum Intent {
    /// The assistant's attitude changed: show it until the next one.
    Behavior(Behavior),
    /// An expression, sent as the matching audio is played.
    Expression {
        /// Which one.
        expression: Expression,
        /// How strong, between 0 and 1.
        intensity: f64,
    },
    /// A word is being played: a light speech accent.
    Beat,
    /// A person asks the device to make itself noticed for a few seconds.
    Identify,
    /// The assistant's words, to show (plain text, no Markdown).
    Text {
        /// What it says.
        text: String,
        /// The last message of its turn (`final`).
        last: bool,
    },
    /// A person asks the device to install `version` of its software, the newer one it reported,
    /// and start again on it.
    Update {
        /// The version to install.
        version: String,
    },
    /// A media session opens or ends, or a still picture is asked for.
    Media(MediaIntent),
    /// Listen for an answer, or go back to sleep.
    Wake(WakeIntent),
    /// The household's wake word or its model changed.
    WakeWord(WakeSetting),
    /// The assistant calls a tool of the device: answer with [`tool_result`].
    ToolCall(ToolCall),
    /// What the core says of a turn: show it briefly (a cue, a nod, a short tone), say nothing.
    Acknowledge(Meaning),
    /// How far the awake device turns to the person: the core asks for the conversation.
    Attention(Attention),
    /// The STUN and TURN servers every new WebRTC connection uses from now on (R1), replacing
    /// those of `welcome` or the previous `intent.ice`; the voice reconnects through them once
    /// nothing occupies the device, an open session keeps its own.
    Ice(Vec<IceServer>),
}

/// A call of a tool of the device (`intent.tool.call`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    /// The call's id (1 to 64 characters), which the result refers to.
    pub call_id: String,
    /// The tool's name.
    pub name: String,
    /// Its arguments, as the tool's parameters describe them.
    pub arguments: Map<String, Value>,
}

/// What the core asks of the device's microphone (rules W4, W5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeIntent {
    /// Listen for the answer to what the core just said aloud (`intent.listen`): taken only right
    /// after its voice played (W5).
    Listen,
    /// Back to sleep (`intent.sleep`), whatever the reason the core gives (the conversation ended, a
    /// quick action was done, or nothing was said to the assistant): the device does the same for
    /// every one.
    Sleep,
}

/// What a person asks of the device's camera, microphone and speaker, through the core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaIntent {
    /// A person opened a session: connect at once (`intent.media.open`).
    Open(MediaOpen),
    /// End the session `session` now (`intent.media.close`).
    Close {
        /// The session's id.
        session: String,
    },
    /// Take a still picture now and send it (`intent.media.snapshot`).
    Snapshot,
}

/// A session a person opened: the camera's video when `video`, the microphone and the speaker both
/// ways when `audio` (a call), for `max_s` seconds at most.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaOpen {
    /// The session's id, given by the core (1 to 64 characters).
    pub session: String,
    /// Send the camera's video.
    pub video: bool,
    /// A call: send the microphone and play what the core sends.
    pub audio: bool,
    /// The longest it lasts, in seconds (1 to 3,600), by the device's own clock.
    pub max_s: u32,
}

/// A message from the core.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    /// `welcome`.
    Welcome(Welcome),
    /// `intent.*`.
    Intent(Intent),
    /// A message type this SDK does not know (from a newer core): ignore it.
    Unknown(String),
}

/// A message from the core, with its envelope's id and time.
#[derive(Debug, Clone, PartialEq)]
pub struct Received {
    /// The message id, which an ack refers to.
    pub id: String,
    /// When the core sent it.
    pub at: DateTime<Utc>,
    /// The message.
    pub message: Message,
}

/// Read a message from the core (the text of one WebSocket frame).
pub fn parse(text: &str) -> Result<Received, ProtocolError> {
    let data: Value = serde_json::from_str(text).map_err(|error| ProtocolError::new(format!("not JSON: {error}")))?;
    decode(data)
}

/// Read a message from the core, already parsed as JSON.
pub fn decode(data: Value) -> Result<Received, ProtocolError> {
    let Value::Object(mut data) = data else {
        return Err(ProtocolError::new("a message is a JSON object"));
    };
    let keys: BTreeSet<&str> = data.keys().map(String::as_str).collect();
    if keys != BTreeSet::from(["type", "id", "at", "payload"]) {
        return Err(ProtocolError::new("a message is an object with exactly type, id, at and payload"));
    }
    let message_type = match data.remove("type") {
        Some(Value::String(t)) => t,
        other => {
            return Err(ProtocolError::new(format!("message type {other:?} is not a string")));
        }
    };
    let id = match data.remove("id") {
        Some(Value::String(id)) if !id.is_empty() && id.chars().count() <= MAX_ID => id,
        _ => {
            return Err(ProtocolError::new("message id must be a non-empty string of at most 64 characters"));
        }
    };
    let at = match data.remove("at") {
        Some(Value::String(at)) => parse_time(&at)?,
        other => {
            return Err(ProtocolError::new(format!("message time {other:?} is not an ISO 8601 date-time")));
        }
    };
    let payload = match data.remove("payload") {
        Some(Value::Object(payload)) => payload,
        _ => {
            return Err(ProtocolError::new(format!("{message_type}: the payload must be an object")));
        }
    };
    let message = match message_type.as_str() {
        WELCOME => {
            let welcome: Welcome = payload_of(&message_type, payload)?;
            if let Some(wake) = &welcome.wake {
                wake.check("welcome.wake")?;
            }
            checked_ice(&welcome.ice, "welcome.ice")?;
            Message::Welcome(welcome)
        }
        INTENT_BEHAVIOR => {
            let p: BehaviorPayload = payload_of(&message_type, payload)?;
            Message::Intent(Intent::Behavior(p.behavior))
        }
        INTENT_EXPRESSION => {
            let p: ExpressionPayload = payload_of(&message_type, payload)?;
            let intensity = unit(p.intensity.unwrap_or(1.0))
                .map_err(|e| ProtocolError::new(format!("{message_type}.intensity: {e}")))?;
            Message::Intent(Intent::Expression { expression: p.expression, intensity })
        }
        INTENT_BEAT => {
            let _: EmptyPayload = payload_of(&message_type, payload)?;
            Message::Intent(Intent::Beat)
        }
        INTENT_IDENTIFY => {
            let _: EmptyPayload = payload_of(&message_type, payload)?;
            Message::Intent(Intent::Identify)
        }
        INTENT_TEXT => {
            let p: TextPayload = payload_of(&message_type, payload)?;
            let length = p.text.chars().count();
            if !(1..=MAX_INTENT_TEXT).contains(&length) {
                return Err(ProtocolError::new(format!(
                    "{message_type}.text has 1 to {MAX_INTENT_TEXT} characters, not {length}"
                )));
            }
            Message::Intent(Intent::Text { text: p.text, last: p.r#final.unwrap_or(true) })
        }
        INTENT_UPDATE => {
            let p: UpdatePayload = payload_of(&message_type, payload)?;
            checked_version(&p.version).map_err(|e| ProtocolError::new(format!("{message_type}.version: {e}")))?;
            Message::Intent(Intent::Update { version: p.version })
        }
        INTENT_MEDIA_OPEN => {
            let p: MediaOpen = payload_of(&message_type, payload)?;
            checked_session(&p.session).map_err(|e| ProtocolError::new(format!("{message_type}.session: {e}")))?;
            if !(1..=MAX_MEDIA_S).contains(&p.max_s) {
                return Err(ProtocolError::new(format!("{message_type}.max_s is 1 to {MAX_MEDIA_S}, not {}", p.max_s)));
            }
            Message::Intent(Intent::Media(MediaIntent::Open(p)))
        }
        INTENT_MEDIA_CLOSE => {
            let p: ClosePayload = payload_of(&message_type, payload)?;
            checked_session(&p.session).map_err(|e| ProtocolError::new(format!("{message_type}.session: {e}")))?;
            Message::Intent(Intent::Media(MediaIntent::Close { session: p.session }))
        }
        INTENT_MEDIA_SNAPSHOT => {
            let _: EmptyPayload = payload_of(&message_type, payload)?;
            Message::Intent(Intent::Media(MediaIntent::Snapshot))
        }
        INTENT_LISTEN => {
            let _: EmptyPayload = payload_of(&message_type, payload)?;
            Message::Intent(Intent::Wake(WakeIntent::Listen))
        }
        INTENT_SLEEP => {
            let _: SleepPayload = payload_of(&message_type, payload)?;
            Message::Intent(Intent::Wake(WakeIntent::Sleep))
        }
        INTENT_WAKE_WORD => {
            let setting: WakeSetting = payload_of(&message_type, payload)?;
            setting.check(&message_type)?;
            Message::Intent(Intent::WakeWord(setting))
        }
        INTENT_TOOL_CALL => {
            let call: ToolCall = payload_of(&message_type, payload)?;
            let length = call.call_id.chars().count();
            if !(1..=MAX_CALL_ID).contains(&length) {
                return Err(ProtocolError::new(format!(
                    "{message_type}.call_id has 1 to {MAX_CALL_ID} characters, not {length}"
                )));
            }
            if !crate::tools::is_tool_name(&call.name) {
                return Err(ProtocolError::new(format!("{message_type}.name {:?} is not a tool name", call.name)));
            }
            Message::Intent(Intent::ToolCall(call))
        }
        INTENT_ACKNOWLEDGE => {
            let p: AcknowledgePayload = payload_of(&message_type, payload)?;
            Message::Intent(Intent::Acknowledge(p.meaning))
        }
        INTENT_ATTENTION => {
            let p: AttentionPayload = payload_of(&message_type, payload)?;
            Message::Intent(Intent::Attention(p.attention))
        }
        INTENT_ICE => {
            let p: IcePayload = payload_of(&message_type, payload)?;
            checked_ice(&p.servers, &message_type)?;
            Message::Intent(Intent::Ice(p.servers))
        }
        _ => Message::Unknown(message_type),
    };
    Ok(Received { id, at, message })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BehaviorPayload {
    behavior: Behavior,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpressionPayload {
    expression: Expression,
    intensity: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyPayload {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextPayload {
    text: String,
    r#final: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdatePayload {
    version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcknowledgePayload {
    meaning: Meaning,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttentionPayload {
    attention: Attention,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SleepPayload {
    /// Any value: a reason a newer core added still puts the device to sleep.
    #[allow(dead_code)] // required, never read
    reason: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IcePayload {
    servers: Vec<IceServer>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClosePayload {
    session: String,
}

fn checked_session(session: &str) -> Result<(), ProtocolError> {
    let length = session.chars().count();
    if (1..=MAX_SESSION_ID).contains(&length) {
        Ok(())
    } else {
        Err(ProtocolError::new(format!("a session id has 1 to {MAX_SESSION_ID} characters, not {length}")))
    }
}

fn payload_of<T: DeserializeOwned>(message_type: &str, payload: Map<String, Value>) -> Result<T, ProtocolError> {
    serde_json::from_value(Value::Object(payload))
        .map_err(|error| ProtocolError::new(format!("{message_type}: {error}")))
}

/// An ISO 8601 date-time, as Python's `datetime.fromisoformat` writes it; without an offset, UTC.
fn parse_time(text: &str) -> Result<DateTime<Utc>, ProtocolError> {
    if let Ok(at) = DateTime::parse_from_rfc3339(text) {
        return Ok(at.with_timezone(&Utc));
    }
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
        .map(|naive| naive.and_utc())
        .map_err(|_| ProtocolError::new(format!("message time {text:?} is not an ISO 8601 date-time")))
}

fn unit(value: f64) -> Result<f64, ProtocolError> {
    if (0.0..=1.0).contains(&value) {
        Ok(value)
    } else {
        Err(ProtocolError::new(format!("expected a number between 0 and 1, not {value}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(message_type: &str, payload: Value) -> String {
        json!({"type": message_type, "id": "m-1", "at": "2026-10-30T12:00:00.123456+00:00", "payload": payload})
            .to_string()
    }

    fn nestor(text: &str) -> Received {
        parse(text).unwrap()
    }

    #[test]
    fn the_core_s_messages_are_read() {
        let welcome =
            nestor(&message(WELCOME, json!({"device_id": "a", "room": "salon", "capabilities": ["audio.capture"]})));
        assert_eq!(welcome.id, "m-1");
        assert_eq!(
            welcome.message,
            Message::Welcome(Welcome {
                device_id: "a".into(),
                room: "salon".into(),
                capabilities: BTreeSet::from(["audio.capture".to_owned()]),
                voice: true,
                wake: None,
                ice: Vec::new(),
            }),
            "a core that does not say talks"
        );
        let silent =
            nestor(&message(WELCOME, json!({"device_id": "a", "room": "b", "capabilities": [], "voice": false})));
        assert!(matches!(silent.message, Message::Welcome(Welcome { voice: false, .. })));
        assert_eq!(
            nestor(&message(INTENT_BEHAVIOR, json!({"behavior": "thinking"}))).message,
            Message::Intent(Intent::Behavior(Behavior::Thinking))
        );
        assert_eq!(
            nestor(&message(INTENT_EXPRESSION, json!({"expression": "sigh", "intensity": 0.4}))).message,
            Message::Intent(Intent::Expression { expression: Expression::Sigh, intensity: 0.4 })
        );
        assert_eq!(
            nestor(&message(INTENT_EXPRESSION, json!({"expression": "joy"}))).message,
            Message::Intent(Intent::Expression { expression: Expression::Joy, intensity: 1.0 })
        );
        assert_eq!(nestor(&message(INTENT_BEAT, json!({}))).message, Message::Intent(Intent::Beat));
        assert_eq!(nestor(&message(INTENT_IDENTIFY, json!({}))).message, Message::Intent(Intent::Identify));
        assert_eq!(
            nestor(&message(INTENT_TEXT, json!({"text": "Je regarde.", "final": false}))).message,
            Message::Intent(Intent::Text { text: "Je regarde.".into(), last: false })
        );
        assert_eq!(
            nestor(&message(INTENT_UPDATE, json!({"version": "0.6.0"}))).message,
            Message::Intent(Intent::Update { version: "0.6.0".into() })
        );
        assert_eq!(
            nestor(&message(INTENT_MEDIA_OPEN, json!({"session": "s-1", "video": true, "audio": false, "max_s": 60})))
                .message,
            Message::Intent(Intent::Media(MediaIntent::Open(MediaOpen {
                session: "s-1".into(),
                video: true,
                audio: false,
                max_s: 60
            })))
        );
        assert_eq!(
            nestor(&message(INTENT_MEDIA_CLOSE, json!({"session": "s-1"}))).message,
            Message::Intent(Intent::Media(MediaIntent::Close { session: "s-1".into() }))
        );
        assert_eq!(
            nestor(&message(INTENT_MEDIA_SNAPSHOT, json!({}))).message,
            Message::Intent(Intent::Media(MediaIntent::Snapshot))
        );
        assert_eq!(
            nestor(&message(INTENT_LISTEN, json!({}))).message,
            Message::Intent(Intent::Wake(WakeIntent::Listen))
        );
        assert_eq!(
            nestor(&message(INTENT_SLEEP, json!({"reason": "no_speech"}))).message,
            Message::Intent(Intent::Wake(WakeIntent::Sleep))
        );
        assert_eq!(
            nestor(&message(INTENT_SLEEP, json!({"reason": "bedtime"}))).message,
            Message::Intent(Intent::Wake(WakeIntent::Sleep)),
            "a reason from a newer core still puts it to sleep"
        );
        let Value::Object(arguments) = json!({"direction": "left"}) else { unreachable!() };
        assert_eq!(
            nestor(&message(
                INTENT_TOOL_CALL,
                json!({"call_id": "c-1", "name": "look_toward", "arguments": arguments})
            ))
            .message,
            Message::Intent(Intent::ToolCall(ToolCall {
                call_id: "c-1".into(),
                name: "look_toward".into(),
                arguments
            }))
        );
        for meaning in Meaning::ALL {
            assert_eq!(
                nestor(&message(INTENT_ACKNOWLEDGE, json!({"meaning": meaning}))).message,
                Message::Intent(Intent::Acknowledge(meaning))
            );
        }
        for attention in Attention::ALL {
            assert_eq!(
                nestor(&message(INTENT_ATTENTION, json!({"attention": attention}))).message,
                Message::Intent(Intent::Attention(attention))
            );
        }
        assert_eq!(
            nestor(&message(INTENT_TEXT, json!({"text": "Il fait 21 °C."}))).message,
            Message::Intent(Intent::Text { text: "Il fait 21 °C.".into(), last: true }),
            "an unprompted message is the last of its turn"
        );
    }

    #[test]
    fn the_household_s_wake_word_is_read_and_what_hears_it_is_told() {
        let model = json!({"format": "livekit-v2", "sha256": "0".repeat(64), "size": 12});
        let setting = WakeSetting {
            word: "Nestor".into(),
            variants: vec!["Nester".into()],
            sensitivity: 0.7,
            model: Some(WakeModel { format: "livekit-v2".into(), sha256: "0".repeat(64), size: 12 }),
        };
        let payload = json!({"word": "Nestor", "variants": ["Nester"], "sensitivity": 0.7, "model": model});
        let intent = nestor(&message(INTENT_WAKE_WORD, payload));
        assert_eq!(intent.message, Message::Intent(Intent::WakeWord(setting)));
        let wake = json!({"word": "Zoé", "variants": [], "sensitivity": 0.5});
        let welcome =
            nestor(&message(WELCOME, json!({"device_id": "a", "room": "b", "capabilities": [], "wake": wake})));
        let Message::Welcome(welcome) = welcome.message else { panic!("a welcome") };
        assert_eq!(welcome.wake, Some(WakeSetting::new("Zoé", Vec::<String>::new(), 0.5).unwrap()));

        let told = wake_word_engine("Nestor", WakeEngine::Keywords, Some(&"é".repeat(501))).unwrap();
        assert_eq!(told["payload"]["error"].as_str().unwrap().chars().count(), MAX_WAKE_ERROR);
        let told = wake_word_engine("Nestor", WakeEngine::Model, None).unwrap();
        assert_eq!(told["payload"], json!({"word": "Nestor", "engine": "model"}), "no error: absent");
        assert!(wake_word_engine("", WakeEngine::None, None).is_err());
    }

    #[test]
    fn a_message_type_from_a_newer_core_is_not_an_error() {
        assert_eq!(
            nestor(&message("intent.dance", json!({"style": "waltz"}))).message,
            Message::Unknown("intent.dance".into())
        );
    }

    #[test]
    fn off_contract_messages_are_refused_like_the_server_does() {
        let wrong = [
            "[]".to_owned(),
            "not json".to_owned(),
            message(INTENT_BEHAVIOR, json!({"behavior": "dancing"})),
            message(INTENT_BEHAVIOR, json!({"behavior": "idle", "extra": 1})),
            message(INTENT_BEHAVIOR, json!({})),
            message(INTENT_EXPRESSION, json!({"expression": "joy", "intensity": 1.5})),
            message(INTENT_EXPRESSION, json!({"expression": "joy", "intensity": true})),
            message(INTENT_BEAT, json!({"x": 1})),
            message(INTENT_IDENTIFY, json!({"seconds": 5})),
            message(WELCOME, json!({"device_id": "a", "room": "b"})),
            message(INTENT_TEXT, json!({"text": ""})),
            message(INTENT_TEXT, json!({"text": "é".repeat(16_001)})),
            message(INTENT_TEXT, json!({"text": "ok", "final": "yes"})),
            message(INTENT_TEXT, json!({"text": "ok", "markdown": true})),
            message(INTENT_UPDATE, json!({})),
            message(INTENT_UPDATE, json!({"version": ""})),
            message(INTENT_UPDATE, json!({"version": "1".repeat(65)})),
            message(INTENT_UPDATE, json!({"version": "0.6.0", "url": "https://example.org/x"})),
            message(WELCOME, json!({"device_id": "a", "room": "b", "capabilities": [], "voice": "yes"})),
            message(INTENT_MEDIA_OPEN, json!({"session": "s", "video": true, "audio": false})),
            message(INTENT_MEDIA_OPEN, json!({"session": "s", "video": 1, "audio": false, "max_s": 60})),
            message(INTENT_MEDIA_OPEN, json!({"session": "s", "video": true, "audio": false, "max_s": 0})),
            message(INTENT_MEDIA_OPEN, json!({"session": "s", "video": true, "audio": false, "max_s": 3601})),
            message(INTENT_MEDIA_OPEN, json!({"session": "s", "video": true, "audio": false, "max_s": 1.5})),
            message(INTENT_MEDIA_OPEN, json!({"session": "", "video": true, "audio": false, "max_s": 60})),
            message(INTENT_MEDIA_OPEN, json!({"session": "s".repeat(65), "video": true, "audio": false, "max_s": 60})),
            message(INTENT_MEDIA_OPEN, json!({"session": "s", "video": true, "audio": false, "max_s": 60, "url": "x"})),
            message(INTENT_MEDIA_CLOSE, json!({})),
            message(INTENT_MEDIA_SNAPSHOT, json!({"size": 1})),
            message(INTENT_LISTEN, json!({"seconds": 5})),
            message(INTENT_SLEEP, json!({})),
            message(INTENT_ATTENTION, json!({})),
            message(INTENT_ATTENTION, json!({"attention": "stare"})),
            message(INTENT_SLEEP, json!({"reason": "ended", "extra": 1})),
            message(INTENT_TOOL_CALL, json!({"call_id": "c", "name": "nod"})),
            message(INTENT_TOOL_CALL, json!({"call_id": "", "name": "nod", "arguments": {}})),
            message(INTENT_TOOL_CALL, json!({"call_id": "c".repeat(65), "name": "nod", "arguments": {}})),
            message(INTENT_TOOL_CALL, json!({"call_id": "c", "name": "Nod", "arguments": {}})),
            message(INTENT_TOOL_CALL, json!({"call_id": "c", "name": "nod", "arguments": []})),
            message(INTENT_TOOL_CALL, json!({"call_id": "c", "name": "nod", "arguments": {}, "risk": "read"})),
            message(INTENT_ACKNOWLEDGE, json!({})),
            message(INTENT_ACKNOWLEDGE, json!({"meaning": "thinking"})),
            message(INTENT_ACKNOWLEDGE, json!({"meaning": "done", "sound": true})),
            json!({"type": "intent.beat", "id": "m", "at": "2026-10-30T12:00:00Z"}).to_string(),
            json!({"type": "intent.beat", "id": "m", "at": "2026-10-30T12:00:00Z", "payload": {}, "x": 1}).to_string(),
            json!({"type": "intent.beat", "id": "", "at": "2026-10-30T12:00:00Z", "payload": {}}).to_string(),
            json!({"type": "intent.beat", "id": "m".repeat(65), "at": "2026-10-30T12:00:00Z", "payload": {}})
                .to_string(),
            json!({"type": "intent.beat", "id": "m", "at": "yesterday", "payload": {}}).to_string(),
            json!({"type": "intent.beat", "id": "m", "at": "2026-10-30T12:00:00Z", "payload": []}).to_string(),
            json!({"type": 3, "id": "m", "at": "2026-10-30T12:00:00Z", "payload": {}}).to_string(),
        ];
        for text in wrong {
            assert!(parse(&text).is_err(), "accepted {text}");
        }
    }

    #[test]
    fn a_time_without_offset_is_utc() {
        let received =
            nestor(&json!({"type": "intent.beat", "id": "m", "at": "2026-10-30T12:00:00", "payload": {}}).to_string());
        assert_eq!(received.at.to_rfc3339(), "2026-10-30T12:00:00+00:00");
    }

    #[test]
    fn what_the_satellite_sends_has_a_fresh_id_and_a_utc_time() -> Result<(), ProtocolError> {
        let (a, b) = (ack("intent-1"), ack("intent-1"));
        assert_ne!(a["id"], b["id"]);
        assert_eq!(a["payload"], json!({"of": "intent-1"}));
        assert!(a["at"].as_str().unwrap().ends_with("+00:00"));
        assert!(person_detected(1, 1.2).is_err());
        assert!(person_detected(1, f64::NAN).is_err());
        assert_eq!(person_detected(2, 0.5).unwrap()["payload"], json!({"count": 2, "confidence": 0.5}));
        assert_eq!(speech_activity(true)["payload"], json!({"active": true}));
        assert_eq!(wake_word("hey jarvis", 0.9)?["payload"], json!({"by": "word", "word": "hey jarvis", "score": 0.9}));
        assert_eq!(wake_listen()["payload"], json!({"by": "listen"}));
        assert!(wake_word("", 0.9).is_err());
        assert!(wake_word(&"é".repeat(65), 0.9).is_err());
        assert!(wake_word("hey jarvis", 1.2).is_err());
        assert_eq!(wake_cancelled()["payload"], json!({}));
        assert_eq!(tool_result("c-1", Ok(""))["payload"], json!({"call_id": "c-1", "output": ""}));
        assert_eq!(tool_result("c-1", Err(" "))["payload"], json!({"call_id": "c-1", "error": "failed"}));
        let cut = tool_result("c-1", Err(&"é".repeat(501)));
        assert_eq!(cut["payload"]["error"].as_str().unwrap().chars().count(), MAX_TOOL_ERROR);
        assert_eq!(input_text("Allume le salon")?["payload"], json!({"text": "Allume le salon"}));
        assert!(input_text("").is_err());
        assert!(input_text(&"é".repeat(4_000)).is_ok(), "characters, not bytes");
        assert!(input_text(&"é".repeat(4_001)).is_err());
        assert_eq!(update_status(UpdateState::Current, None)?["payload"], json!({"state": "current"}));
        assert_eq!(
            update_status(UpdateState::Available, Some("0.6.0"))?["payload"],
            json!({"state": "available", "version": "0.6.0"})
        );
        assert!(update_status(UpdateState::Current, Some("0.6.0")).is_err());
        assert!(update_status(UpdateState::Failed, None).is_err());
        assert!(update_status(UpdateState::Installing, Some("")).is_err());
        let picture = snapshot("intent-9", &[0xff, 0xd8, 0xff])?;
        assert_eq!(picture["payload"], json!({"of": "intent-9", "jpeg": "/9j/"}));
        assert!(snapshot("intent-9", &[]).is_err(), "a picture is not empty");
        assert!(snapshot("intent-9", &vec![0; MAX_SNAPSHOT / 4 * 3 + 1]).is_err(), "nor larger than the core takes");
        let manifest = Manifest::new(crate::Device::new("a", "m", "salon")?, ["text.input"])?;
        assert_eq!(hello(&manifest, "nst1_x")["payload"]["token"], "nst1_x");
        Ok(())
    }
}
