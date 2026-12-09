//! The device's own tools (`device.tools`): what the assistant can ask of it in a conversation that
//! goes through it (a robot's gestures, a lamp on the device, a reading of its sensors).
//!
//! A driver declares each with its name, what it does (for the model, in English), the JSON Schema of
//! its arguments, its [`Risk`] and an async handler; the manifest lists them. The SDK answers every
//! `intent.tool.call` with one `observation.tool.result`: the handler's text as `output` (cut to
//! 8,000 characters), or what went wrong as `error` (cut to 500): arguments its schema refuses (the
//! handler is not called), its error, an unknown tool, or no answer within [`TOOL_TIMEOUT`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Serialize;
use serde_json::{Map, Value};

use tracing::warn;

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

    /// Carry out `call`: its `observation.tool.result`, within [`TOOL_TIMEOUT`] (and `timeout` in
    /// tests).
    pub(crate) async fn call(&self, call: ToolCall, timeout: Duration, language: Language) -> Value {
        let answer = match self.by_name.get(&call.name) {
            None => Err(format!("this device has no tool {}", call.name)),
            Some(tool) => match tool.arguments.validate(&Value::Object(call.arguments.clone())) {
                Err(refused) => Err(format!("invalid arguments: {refused}")),
                Ok(()) => match tokio::time::timeout(timeout, (tool.handler)(call.arguments)).await {
                    Ok(answer) => answer,
                    Err(_) => Err(format!("did not finish within {} s", timeout.as_secs_f64())),
                },
            },
        };
        if let Err(error) = &answer {
            warn!(
                "{}",
                language.say("tool-failed", &[("name", call.name.as_str().into()), ("error", error.as_str().into())])
            );
        }
        wire::tool_result(&call.call_id, answer.as_deref().map_err(String::as_str))
    }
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
        let many: Vec<Tool> = (0..=MAX_TOOLS).map(|i| tool(&format!("t{i}")).unwrap()).collect();
        assert!(Tools::new(many).is_err());
        assert!(Tools::new(vec![tool("nod").unwrap(), tool("nod").unwrap()]).is_err());
    }

    fn call(name: &str, arguments: Value) -> ToolCall {
        let Value::Object(arguments) = arguments else { panic!("an object") };
        ToolCall { call_id: "c-1".into(), name: name.into(), arguments }
    }

    #[tokio::test]
    async fn each_call_is_answered_once_with_its_output_or_what_went_wrong() {
        let parameters = json!({"type": "object", "properties": {"text": {"type": "string"}}});
        let echo = Tool::new("echo", "Say it back.", parameters, Risk::Read, |arguments| async move {
            match arguments.get("text").and_then(Value::as_str) {
                Some(text) => Ok(text.repeat(2)),
                None => Err(format!("no text in {}", Value::Object(arguments))),
            }
        })
        .unwrap();
        let stuck = Tool::new("stuck", "Never ends.", json!({"type": "object"}), Risk::Read, |_| async {
            std::future::pending::<Result<String, String>>().await
        })
        .unwrap();
        let tools = Tools::new(vec![echo, stuck]).unwrap();
        let payload = |result: Value| result["payload"].clone();
        let timeout = Duration::from_millis(50);
        assert_eq!(
            payload(tools.call(call("echo", json!({"text": "é".repeat(4_001)})), timeout, Language::En).await),
            json!({"call_id": "c-1", "output": "é".repeat(8_000)}),
            "the output cut to 8,000 characters"
        );
        assert_eq!(
            payload(tools.call(call("echo", json!({})), timeout, Language::En).await),
            json!({"call_id": "c-1", "error": "no text in {}"})
        );
        let refused = payload(tools.call(call("echo", json!({"text": 3})), timeout, Language::En).await);
        assert!(refused["error"].as_str().is_some_and(|e| e.starts_with("invalid arguments")), "{refused}");
        assert_eq!(
            payload(tools.call(call("dance", json!({})), timeout, Language::En).await),
            json!({"call_id": "c-1", "error": "this device has no tool dance"})
        );
        let late = payload(tools.call(call("stuck", json!({})), timeout, Language::En).await);
        assert_eq!(late["error"], "did not finish within 0.05 s");
    }
}
