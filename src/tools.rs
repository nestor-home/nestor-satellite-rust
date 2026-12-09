//! The device's own tools (`device.tools`): what the assistant can ask of it in a conversation that
//! goes through it (a robot's gestures, a lamp on the device, a reading of its sensors).
//!
//! A driver declares each with its name, what it does (for the model, in English), the JSON Schema of
//! its arguments, its [`Risk`] and an async handler; the manifest lists them. The SDK answers every
//! `intent.tool.call` with one `observation.tool.result`: the handler's text as `output` (cut to
//! 8,000 characters), or what went wrong as `error` (cut to 500): arguments its schema refuses (the
//! handler is not called), its error, an unknown tool, or no answer within [`TOOL_TIMEOUT`].

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde::Serialize;
use serde_json::{Map, Value};

use tracing::warn;

use crate::body::Use;
use crate::engaged::Engagement;
use crate::i18n::Language;
use crate::protocol::ProtocolError;
use crate::wire::{self, ToolCall};

/// At most this many tools on a device.
pub const MAX_TOOLS: usize = 20;
/// At most this many characters in what a tool does.
pub const MAX_TOOL_DESCRIPTION: usize = 500;
/// How long a tool may take: past it, the call ends with an error, just before the core gives up (10 s).
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(9);
const MAX_TOOL_NAME: usize = 48;
/// The tool every device that plays audio has (`crate::volume`): no application tool takes its name.
pub(crate) const BUILT_IN_VOLUME: &str = "volume";

/// What a tool does to the world: the household confirms what writes when it is sensitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    /// It only reads (a sensor, a state).
    Read,
    /// It changes something (a gesture, a light).
    Write,
}

impl Risk {
    /// Every risk, in the schema's order.
    pub const ALL: [Self; 2] = [Self::Read, Self::Write];

    /// The wire name (`"read"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

/// A tool as the manifest declares it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolSpec {
    name: String,
    description: String,
    parameters: Map<String, Value>,
    risk: Risk,
}

impl ToolSpec {
    /// Its name (`nod`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// What it does, for the model.
    pub fn description(&self) -> &str {
        &self.description
    }

    /// The JSON Schema of its arguments.
    pub fn parameters(&self) -> &Map<String, Value> {
        &self.parameters
    }

    /// What it does to the world.
    pub fn risk(&self) -> Risk {
        self.risk
    }
}

type Handler = Arc<dyn Fn(Map<String, Value>) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// A tool of the device: give it to [`SatelliteBuilder::tool`](crate::SatelliteBuilder::tool).
#[derive(Clone)]
pub struct Tool {
    spec: ToolSpec,
    arguments: Arc<jsonschema::Validator>,
    handler: Handler,
}

impl fmt::Debug for Tool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Tool").field(&self.spec).finish()
    }
}

impl Tool {
    /// A tool `name` (`^[a-z][a-z0-9_]{0,47}$`) that does `description` (1 to 500 characters, in
    /// English: the model reads it), takes arguments described by `parameters` (a JSON Schema object,
    /// such as `{"type": "object", "properties": {…}}`, refused when it is not a valid schema) and is
    /// carried out by `handler`: its text is the result, its error (as text) what went wrong. The
    /// handler only receives arguments `parameters` accepts.
    ///
    /// The handler runs on the runtime, one task per call, while the link is up: it must not block.
    /// Physical safety stays in the driver.
    ///
    /// `volume` is refused: a device that plays audio has it built in.
    pub fn new<F, Fut, E>(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
        risk: Risk,
        handler: F,
    ) -> Result<Self, ProtocolError>
    where
        F: Fn(Map<String, Value>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, E>> + Send + 'static,
        E: Display,
    {
        let name = name.into();
        if name == BUILT_IN_VOLUME {
            return Err(ProtocolError::new(format!("tool {name} is built in: a device that plays audio has it")));
        }
        Self::built_in(name, description, parameters, risk, handler)
    }

    /// [`new`](Self::new), a built-in name allowed.
    pub(crate) fn built_in<F, Fut, E>(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
        risk: Risk,
        handler: F,
    ) -> Result<Self, ProtocolError>
    where
        F: Fn(Map<String, Value>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, E>> + Send + 'static,
        E: Display,
    {
        let (name, description) = (name.into(), description.into());
        if !is_tool_name(&name) {
            return Err(ProtocolError::new(format!("tool name {name:?} must match ^[a-z][a-z0-9_]{{0,47}}$")));
        }
        let length = description.chars().count();
        if !(1..=MAX_TOOL_DESCRIPTION).contains(&length) {
            return Err(ProtocolError::new(format!(
                "tool {name}: a description has 1 to {MAX_TOOL_DESCRIPTION} characters, not {length}"
            )));
        }
        let arguments = jsonschema::validator_for(&parameters)
            .map_err(|error| ProtocolError::new(format!("tool {name}: its parameters are no JSON Schema: {error}")))?;
        let Value::Object(parameters) = parameters else {
            return Err(ProtocolError::new(format!("tool {name}: its parameters are a JSON Schema of type object")));
        };
        if parameters.get("type").and_then(Value::as_str) != Some("object") {
            return Err(ProtocolError::new(format!("tool {name}: its parameters are a JSON Schema of type object")));
        }
        let handler: Handler = Arc::new(move |arguments| {
            let answer = handler(arguments);
            Box::pin(async move { answer.await.map_err(|error| error.to_string()) })
        });
        Ok(Self { spec: ToolSpec { name, description, parameters, risk }, arguments: Arc::new(arguments), handler })
    }

    /// The tool as the manifest declares it.
    pub fn spec(&self) -> &ToolSpec {
        &self.spec
    }
}

/// `^[a-z][a-z0-9_]{0,47}$`
pub(crate) fn is_tool_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && name.len() <= MAX_TOOL_NAME
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// The device's tools, by name.
#[derive(Clone, Default)]
pub(crate) struct Tools {
    by_name: BTreeMap<String, Tool>,
}

impl Tools {
    /// The tools a driver gave: at most [`MAX_TOOLS`], each name once.
    pub(crate) fn new(tools: Vec<Tool>) -> Result<Self, ProtocolError> {
        if tools.len() > MAX_TOOLS {
            return Err(ProtocolError::new(format!("at most {MAX_TOOLS} tools")));
        }
        let names: BTreeSet<&str> = tools.iter().map(|tool| tool.spec.name.as_str()).collect();
        if names.len() != tools.len() {
            return Err(ProtocolError::new("a tool is given twice"));
        }
        Ok(Self { by_name: tools.into_iter().map(|tool| (tool.spec.name.clone(), tool)).collect() })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    /// What the manifest declares.
    pub(crate) fn specs(&self) -> Vec<ToolSpec> {
        self.by_name.values().map(|tool| tool.spec.clone()).collect()
    }

    /// Carry out `call`, and give `answer` its `observation.tool.result` once: as the handler ends,
    /// or at `timeout` ([`TOOL_TIMEOUT`]) when it has not. The device is engaged in [`Use::Tool`]
    /// while the handler runs, until it really ends (past the timeout too); returns then.
    pub(crate) async fn call(
        &self,
        call: ToolCall,
        timeout: Duration,
        language: Language,
        engagement: &Arc<Engagement>,
        answer: impl FnOnce(Value),
    ) {
        let ToolCall { call_id, name, arguments } = call;
        let reply = |result: Result<String, String>| answer(result_of(&call_id, &name, result, language));
        let tool = match self.by_name.get(&name) {
            None => return reply(Err(format!("this device has no tool {name}"))),
            Some(tool) => tool,
        };
        if let Err(refused) = tool.arguments.validate(&Value::Object(arguments.clone())) {
            return reply(Err(format!("invalid arguments: {refused}")));
        }
        let _engaged = engagement.hold(Use::Tool);
        let handler = tool.handler.clone();
        let mut run = std::pin::pin!(AssertUnwindSafe(async move { handler(arguments).await }).catch_unwind());
        match tokio::time::timeout(timeout, &mut run).await {
            Ok(Ok(result)) => reply(result),
            Ok(Err(panic)) => reply(Err(panicked(panic.as_ref()))),
            Err(_) => {
                reply(Err(format!("did not finish within {} s", timeout.as_secs_f64())));
                let _ = run.await;
            }
        }
    }
}

/// The answer to a call that cannot run: `device.tools` is not allowed.
pub(crate) fn not_allowed(call: &ToolCall, language: Language) -> Value {
    result_of(&call.call_id, &call.name, Err("this device's tools are not allowed".into()), language)
}

/// The `observation.tool.result` of `call_id`, what went wrong logged.
fn result_of(call_id: &str, name: &str, result: Result<String, String>, language: Language) -> Value {
    if let Err(error) = &result {
        warn!("{}", language.say("tool-failed", &[("name", name.into()), ("error", error.as_str().into())]));
    }
    wire::tool_result(call_id, result.as_deref().map_err(String::as_str))
}

/// What a handler that panicked said, else that it failed.
fn panicked(panic: &(dyn Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|said| (*said).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "the tool failed".into())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tool(name: &str) -> Result<Tool, ProtocolError> {
        Tool::new(name, "Nod once.", json!({"type": "object"}), Risk::Write, |_| async { Ok::<_, String>("ok".into()) })
    }

    #[test]
    fn a_tool_is_refused_as_the_schemas_refuse_it() {
        assert!(tool("nod").is_ok() && tool(&format!("n{}", "o".repeat(47))).is_ok());
        for wrong in ["", "Nod", "1nod", "nod-once", "nod.once", &"n".repeat(49)] {
            assert!(tool(wrong).is_err(), "{wrong}");
        }
        let handler = |_| async { Ok::<_, String>(String::new()) };
        let object = || json!({"type": "object"});
        assert!(Tool::new("nod", "", object(), Risk::Read, handler).is_err(), "an empty description");
        assert!(Tool::new("nod", "é".repeat(501), object(), Risk::Read, handler).is_err());
        assert!(Tool::new("nod", "é".repeat(500), object(), Risk::Read, handler).is_ok(), "characters, not bytes");
        assert!(Tool::new("nod", "Nod.", json!([]), Risk::Read, handler).is_err(), "parameters are an object");
        assert!(Tool::new("nod", "Nod.", json!({}), Risk::Read, handler).is_err(), "of type object");
        assert!(Tool::new("nod", "Nod.", json!({"type": "nothing"}), Risk::Read, handler).is_err(), "a valid schema");
        let pointing = json!({"type": "object", "properties": {"a": {"$ref": "#/nowhere"}}});
        assert!(Tool::new("nod", "Nod.", pointing, Risk::Read, handler).is_err(), "a reference that resolves");
        let pattern = json!({"type": "object", "properties": {"a": {"type": "string", "pattern": "("}}});
        assert!(Tool::new("nod", "Nod.", pattern, Risk::Read, handler).is_err(), "a pattern that compiles");
        let many: Vec<Tool> = (0..=MAX_TOOLS).map(|i| tool(&format!("t{i}")).unwrap()).collect();
        assert!(Tools::new(many).is_err());
        assert!(Tools::new(vec![tool("nod").unwrap(), tool("nod").unwrap()]).is_err());
    }

    fn call(name: &str, arguments: Value) -> ToolCall {
        let Value::Object(arguments) = arguments else { panic!("an object") };
        ToolCall { call_id: "c-1".into(), name: name.into(), arguments }
    }

    /// What `tools` answers to `call`, once it really ended.
    async fn answer(tools: &Tools, call: ToolCall, timeout: Duration) -> Value {
        let mut answers = Vec::new();
        tools
            .call(call, timeout, Language::En, &Arc::default(), |answer| answers.push(answer["payload"].clone()))
            .await;
        assert_eq!(answers.len(), 1, "{answers:?}");
        answers.remove(0)
    }

    #[tokio::test(start_paused = true)]
    async fn each_call_is_answered_once_with_its_output_or_what_went_wrong() {
        let parameters = json!({"type": "object", "properties": {"text": {"type": "string"}}});
        let echo = Tool::new("echo", "Say it back.", parameters, Risk::Read, |arguments| async move {
            match arguments.get("text").and_then(Value::as_str) {
                Some(text) => Ok(text.repeat(2)),
                None => Err(format!("no text in {}", Value::Object(arguments))),
            }
        })
        .unwrap();
        let slow = Tool::new("slow", "Takes a second.", json!({"type": "object"}), Risk::Read, |_| async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok::<_, String>("done".into())
        })
        .unwrap();
        let broken = Tool::new("broken", "Panics.", json!({"type": "object"}), Risk::Read, |_| async {
            if true {
                panic!("the arm is jammed");
            }
            Ok::<_, String>(String::new())
        })
        .unwrap();
        let mute = Tool::new("mute", "Panics, saying nothing.", json!({"type": "object"}), Risk::Read, |_| {
            std::panic::panic_any(3);
            #[allow(unreachable_code)]
            async {
                Ok::<_, String>(String::new())
            }
        })
        .unwrap();
        let tools = Tools::new(vec![echo, slow, broken, mute]).unwrap();
        let timeout = Duration::from_millis(50);
        assert_eq!(
            answer(&tools, call("echo", json!({"text": "é".repeat(4_001)})), timeout).await,
            json!({"call_id": "c-1", "output": "é".repeat(8_000)}),
            "the output cut to 8,000 characters"
        );
        assert_eq!(
            answer(&tools, call("echo", json!({})), timeout).await,
            json!({"call_id": "c-1", "error": "no text in {}"})
        );
        let refused = answer(&tools, call("echo", json!({"text": 3})), timeout).await;
        assert!(refused["error"].as_str().is_some_and(|e| e.starts_with("invalid arguments")), "{refused}");
        assert_eq!(
            answer(&tools, call("dance", json!({})), timeout).await,
            json!({"call_id": "c-1", "error": "this device has no tool dance"})
        );
        assert_eq!(answer(&tools, call("slow", json!({})), timeout).await["error"], "did not finish within 0.05 s");
        assert_eq!(answer(&tools, call("broken", json!({})), timeout).await["error"], "the arm is jammed");
        assert_eq!(answer(&tools, call("mute", json!({})), timeout).await["error"], "the tool failed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_tool_past_its_time_is_answered_then_keeps_the_device_engaged_until_it_ends() {
        let slow = Tool::new("slow", "Takes a second.", json!({"type": "object"}), Risk::Read, |_| async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok::<_, String>("done".into())
        })
        .unwrap();
        let tools = Tools::new(vec![slow]).unwrap();
        let engagement = Arc::new(Engagement::default());
        let answers = Arc::new(std::sync::Mutex::new(Vec::new()));
        let running = tokio::spawn({
            let (engagement, answers) = (engagement.clone(), answers.clone());
            async move {
                let answered = |answer: Value| answers.lock().unwrap().push(answer["payload"]["error"].clone());
                tools
                    .call(call("slow", json!({})), Duration::from_millis(50), Language::En, &engagement, answered)
                    .await;
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(*answers.lock().unwrap(), [json!("did not finish within 0.05 s")]);
        assert_eq!(engagement.uses(), [Use::Tool].into(), "still running");
        running.await.unwrap();
        assert!(engagement.uses().is_empty());
        assert_eq!(answers.lock().unwrap().len(), 1, "answered once");
    }

    #[tokio::test]
    async fn only_a_tool_that_runs_engages_the_device() {
        let tools = Tools::new(vec![tool("nod").unwrap()]).unwrap();
        let body = Arc::new(crate::engaged::tests::Noted::default());
        let engagement = Arc::new(Engagement::new(body.clone()));
        for (name, arguments) in [("dance", json!({})), ("nod", json!({}))] {
            tools.call(call(name, arguments), TOOL_TIMEOUT, Language::En, &engagement, drop).await;
        }
        assert_eq!(body.sets(), [vec![Use::Tool], vec![]], "the unknown tool never engaged it");
    }
}
