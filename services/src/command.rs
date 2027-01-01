//! Command declarations, parameter specifications, derived JSON Schema, and argument validation.

use crate::id::{is_valid_enum_value, is_valid_name, is_valid_revision, summary_from_doc};
use crate::json::is_rfc8785_safe_number;
use crate::{MAX_COMMANDS, MAX_ENUM_VALUES, MAX_PARAMS, WireError, obj};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

fn is_false(b: &bool) -> bool {
    !*b
}

/// Flat parameter type in `ting.service.1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamType {
    Text,
    Number,
    Flag,
    Enum,
}

/// One parameter specification inside a declared command.
/// Strictly deserializes from a JSON object only (rejects positional arrays and
/// explicit `null` for optional fields such as `values`, `required`, or `doc`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParamSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub param_type: ParamType,
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

impl<'de> Deserialize<'de> for ParamSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let name = obj::take_string(&mut map, "name").map_err(de::Error::custom)?;
        let type_str = obj::take_string(&mut map, "type").map_err(de::Error::custom)?;
        let param_type = match type_str.as_str() {
            "text" => ParamType::Text,
            "number" => ParamType::Number,
            "flag" => ParamType::Flag,
            "enum" => ParamType::Enum,
            other => {
                return Err(de::Error::custom(format!(
                    "unknown parameter type '{other}'"
                )));
            }
        };
        let required = obj::take_opt_bool(&mut map, "required").map_err(de::Error::custom)?;
        let values = match map.remove("values") {
            None => None,
            Some(Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Value::String(s) = item else {
                        return Err(de::Error::custom("enum values must be strings"));
                    };
                    out.push(s);
                }
                Some(out)
            }
            Some(_) => {
                return Err(de::Error::custom(
                    "field 'values' must be an array of strings (not null or scalar)",
                ));
            }
        };
        let doc = obj::take_opt_string(&mut map, "doc").map_err(de::Error::custom)?;
        obj::finish(&map).map_err(de::Error::custom)?;
        Ok(Self {
            name,
            param_type,
            required,
            values,
            doc,
        })
    }
}

impl ParamSpec {
    pub fn validate(&self) -> Result<(), WireError> {
        if !is_valid_name(&self.name) {
            return Err(WireError::InvalidParams(format!(
                "Invalid parameter name '{}'",
                self.name
            )));
        }
        match self.param_type {
            ParamType::Enum => {
                let Some(values) = &self.values else {
                    return Err(WireError::InvalidParams(format!(
                        "Enum parameter '{}' must define values",
                        self.name
                    )));
                };
                if values.is_empty() || values.len() > MAX_ENUM_VALUES {
                    return Err(WireError::InvalidParams(format!(
                        "Enum parameter '{}' must define 1 to {MAX_ENUM_VALUES} unique values",
                        self.name
                    )));
                }
                let mut seen = BTreeSet::new();
                for v in values {
                    if !is_valid_enum_value(v) {
                        return Err(WireError::InvalidParams(format!(
                            "Invalid enum value '{v}' on parameter '{}'",
                            self.name
                        )));
                    }
                    if !seen.insert(v.as_str()) {
                        return Err(WireError::InvalidParams(format!(
                            "Duplicate enum value '{v}' on parameter '{}'",
                            self.name
                        )));
                    }
                }
            }
            ParamType::Text | ParamType::Number | ParamType::Flag => {
                if self.values.is_some() {
                    return Err(WireError::InvalidParams(format!(
                        "Parameter '{}' of non-enum type must not define values",
                        self.name
                    )));
                }
            }
        }
        Ok(())
    }

    /// Derives the JSON Schema fragment for this parameter.
    pub fn json_schema(&self) -> Value {
        match self.param_type {
            ParamType::Text => json!({ "type": "string" }),
            ParamType::Number => json!({ "type": "number" }),
            ParamType::Flag => json!({ "type": "boolean" }),
            ParamType::Enum => json!({
                "type": "string",
                "enum": self.values.as_deref().unwrap_or(&[]),
            }),
        }
    }
}

/// One declared command in a service's `declare` payload.
/// Strictly deserializes from a JSON object only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandSpec {
    pub name: String,
    pub doc: String,
    pub params: Vec<ParamSpec>,
}

impl<'de> Deserialize<'de> for CommandSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let name = obj::take_string(&mut map, "name").map_err(de::Error::custom)?;
        let doc = obj::take_string(&mut map, "doc").map_err(de::Error::custom)?;
        let raw_params = obj::take_array(&mut map, "params").map_err(de::Error::custom)?;
        obj::finish(&map).map_err(de::Error::custom)?;
        let mut params = Vec::with_capacity(raw_params.len());
        for item in raw_params {
            let p: ParamSpec = serde_json::from_value(item).map_err(de::Error::custom)?;
            params.push(p);
        }
        Ok(Self { name, doc, params })
    }
}

impl CommandSpec {
    pub fn validate(&self) -> Result<(), WireError> {
        if !is_valid_name(&self.name) {
            return Err(WireError::InvalidParams(format!(
                "Invalid command name '{}'",
                self.name
            )));
        }
        if self.params.len() > MAX_PARAMS {
            return Err(WireError::InvalidParams(format!(
                "Command '{}' exceeds maximum of {MAX_PARAMS} parameters",
                self.name
            )));
        }
        let mut seen = BTreeSet::new();
        for p in &self.params {
            p.validate()?;
            if !seen.insert(p.name.as_str()) {
                return Err(WireError::InvalidParams(format!(
                    "Duplicate parameter name '{}' in command '{}'",
                    p.name, self.name
                )));
            }
        }
        Ok(())
    }

    /// First paragraph of `doc`, truncated safely to 256 UTF-8 bytes.
    pub fn summary(&self) -> String {
        summary_from_doc(&self.doc)
    }

    /// Derives an object JSON Schema for the command's arguments.
    pub fn json_schema(&self) -> Value {
        let mut props = Map::new();
        let mut required = Vec::new();
        for p in &self.params {
            props.insert(p.name.clone(), p.json_schema());
            if p.required {
                required.push(Value::String(p.name.clone()));
            }
        }
        json!({
            "type": "object",
            "properties": props,
            "required": required,
            "additionalProperties": false,
        })
    }

    /// Validates named JSON arguments against this command specification.
    /// Returns `WireError::InvalidArgs` on unknown parameters, missing required
    /// parameters, wrong types, unsafe numbers, or out-of-range enum values.
    pub fn validate_args(&self, args: &Map<String, Value>) -> Result<(), WireError> {
        for key in args.keys() {
            if !self.params.iter().any(|p| p.name == *key) {
                return Err(WireError::InvalidArgs(format!("Unknown parameter '{key}'")));
            }
        }
        for p in &self.params {
            match args.get(&p.name) {
                None => {
                    if p.required {
                        return Err(WireError::InvalidArgs(format!(
                            "Missing required parameter '{}'",
                            p.name
                        )));
                    }
                }
                Some(val) => match p.param_type {
                    ParamType::Text => {
                        if !val.is_string() {
                            return Err(WireError::InvalidArgs(format!(
                                "Parameter '{}' must be a text string",
                                p.name
                            )));
                        }
                    }
                    ParamType::Number => {
                        let Some(num) = val.as_number() else {
                            return Err(WireError::InvalidArgs(format!(
                                "Parameter '{}' must be a number",
                                p.name
                            )));
                        };
                        if !is_rfc8785_safe_number(num) {
                            return Err(WireError::InvalidArgs(format!(
                                "Parameter '{}' must be an RFC 8785-representable JSON number",
                                p.name
                            )));
                        }
                    }
                    ParamType::Flag => {
                        if !val.is_boolean() {
                            return Err(WireError::InvalidArgs(format!(
                                "Parameter '{}' must be a boolean flag",
                                p.name
                            )));
                        }
                    }
                    ParamType::Enum => {
                        let allowed = p.values.as_deref().unwrap_or(&[]);
                        let list = allowed.join(", ");
                        let Some(s) = val.as_str() else {
                            return Err(WireError::InvalidArgs(format!(
                                "Invalid value for parameter '{}'; expected one of: {list}",
                                p.name
                            )));
                        };
                        if !allowed.iter().any(|v| v == s) {
                            return Err(WireError::InvalidArgs(format!(
                                "Invalid value for parameter '{}'; expected one of: {list}",
                                p.name
                            )));
                        }
                    }
                },
            }
        }
        Ok(())
    }
}

/// Parameters for the `declare` JSON-RPC request (`service -> ting`).
/// Strictly deserializes from a JSON object only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeclareParams {
    pub commands: Vec<CommandSpec>,
}

impl<'de> Deserialize<'de> for DeclareParams {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let raw_cmds = obj::take_array(&mut map, "commands").map_err(de::Error::custom)?;
        obj::finish(&map).map_err(de::Error::custom)?;
        let mut commands = Vec::with_capacity(raw_cmds.len());
        for item in raw_cmds {
            let cmd: CommandSpec = serde_json::from_value(item).map_err(de::Error::custom)?;
            commands.push(cmd);
        }
        Ok(Self { commands })
    }
}

impl DeclareParams {
    pub fn validate(&self) -> Result<(), WireError> {
        if self.commands.len() > MAX_COMMANDS {
            return Err(WireError::InvalidParams(format!(
                "Declaration exceeds maximum of {MAX_COMMANDS} commands"
            )));
        }
        let mut seen = BTreeSet::new();
        for cmd in &self.commands {
            cmd.validate()?;
            if !seen.insert(cmd.name.as_str()) {
                return Err(WireError::InvalidParams(format!(
                    "Duplicate command name '{}'",
                    cmd.name
                )));
            }
        }
        Ok(())
    }
}

/// Result of an accepted `declare` JSON-RPC request (`ting -> service`).
/// Strictly deserializes from a JSON object only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeclareResult {
    pub revision: String,
}

impl<'de> Deserialize<'de> for DeclareResult {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let revision = obj::take_string(&mut map, "revision").map_err(de::Error::custom)?;
        obj::finish(&map).map_err(de::Error::custom)?;
        Ok(Self { revision })
    }
}

impl DeclareResult {
    pub fn validate(&self) -> Result<(), WireError> {
        if !is_valid_revision(&self.revision) {
            return Err(WireError::InvalidReply(format!(
                "Invalid revision '{}'",
                self.revision
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spawn() -> CommandSpec {
        CommandSpec {
            name: "spawn".into(),
            doc: "Start an agent with a brief.\n\nReplies at once.".into(),
            params: vec![
                ParamSpec {
                    name: "name".into(),
                    param_type: ParamType::Text,
                    required: true,
                    values: None,
                    doc: Some("Agent name".into()),
                },
                ParamSpec {
                    name: "role".into(),
                    param_type: ParamType::Enum,
                    required: false,
                    values: Some(vec!["worker".into(), "reviewer".into()]),
                    doc: Some("Agent role".into()),
                },
                ParamSpec {
                    name: "count".into(),
                    param_type: ParamType::Number,
                    required: false,
                    values: None,
                    doc: None,
                },
                ParamSpec {
                    name: "dry-run".into(),
                    param_type: ParamType::Flag,
                    required: false,
                    values: None,
                    doc: None,
                },
            ],
        }
    }

    #[test]
    fn validates_enum_bounds_and_default_optionality() {
        // Omitting `required` defaults to false
        let p: ParamSpec =
            serde_json::from_str(r#"{"name":"role","type":"enum","values":["worker","reviewer"]}"#)
                .unwrap();
        assert!(!p.required);
        p.validate().unwrap();
        assert_eq!(
            p.json_schema(),
            json!({"type": "string", "enum": ["worker", "reviewer"]})
        );

        // Explicit `values: null` on non-enum rejected at deserialization
        assert!(
            serde_json::from_str::<ParamSpec>(r#"{"name":"name","type":"text","values":null}"#)
                .is_err()
        );
        // Explicit `required: null` or `doc: null` rejected
        assert!(
            serde_json::from_str::<ParamSpec>(r#"{"name":"name","type":"text","required":null}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<ParamSpec>(r#"{"name":"name","type":"text","doc":null}"#)
                .is_err()
        );

        // Positional arrays rejected at every level
        assert!(serde_json::from_str::<DeclareParams>(r#"[[]]"#).is_err());
        assert!(serde_json::from_str::<CommandSpec>(r#"["spawn","doc",[]]"#).is_err());
        assert!(serde_json::from_str::<ParamSpec>(r#"["name","text",true,null,null]"#).is_err());
        assert!(serde_json::from_str::<DeclareResult>(r#"["Vx3q9k7DfPz2Lm8RtY4wAb"]"#).is_err());

        // Empty enum values rejected
        let empty = ParamSpec {
            name: "role".into(),
            param_type: ParamType::Enum,
            required: false,
            values: Some(vec![]),
            doc: None,
        };
        assert!(empty.validate().is_err());

        // > 32 enum values rejected
        let too_many = ParamSpec {
            name: "role".into(),
            param_type: ParamType::Enum,
            required: false,
            values: Some((0..33).map(|i| format!("v{i}")).collect()),
            doc: None,
        };
        assert!(too_many.validate().is_err());

        // 32 unique enum values accepted
        let exact_max = ParamSpec {
            name: "role".into(),
            param_type: ParamType::Enum,
            required: false,
            values: Some((0..32).map(|i| format!("v{i}")).collect()),
            doc: None,
        };
        exact_max.validate().unwrap();

        // Duplicate enum values rejected
        let dup = ParamSpec {
            name: "role".into(),
            param_type: ParamType::Enum,
            required: false,
            values: Some(vec!["worker".into(), "worker".into()]),
            doc: None,
        };
        assert!(dup.validate().is_err());

        // `values` on non-enum rejected
        let bad_text = ParamSpec {
            name: "name".into(),
            param_type: ParamType::Text,
            required: false,
            values: Some(vec!["a".into()]),
            doc: None,
        };
        assert!(bad_text.validate().is_err());
    }

    #[test]
    fn validates_declare_command_and_param_caps() {
        // 64 commands ok, 65 rejected
        let cmds64: Vec<_> = (0..64)
            .map(|i| CommandSpec {
                name: format!("cmd-{i}"),
                doc: "ok".into(),
                params: vec![],
            })
            .collect();
        DeclareParams {
            commands: cmds64.clone(),
        }
        .validate()
        .unwrap();

        let mut cmds65 = cmds64;
        cmds65.push(CommandSpec {
            name: "cmd-64".into(),
            doc: "too many".into(),
            params: vec![],
        });
        assert!(DeclareParams { commands: cmds65 }.validate().is_err());

        // 16 params ok, 17 rejected
        let params16: Vec<_> = (0..16)
            .map(|i| ParamSpec {
                name: format!("p-{i}"),
                param_type: ParamType::Text,
                required: false,
                values: None,
                doc: None,
            })
            .collect();
        CommandSpec {
            name: "ok".into(),
            doc: "ok".into(),
            params: params16.clone(),
        }
        .validate()
        .unwrap();

        let mut params17 = params16;
        params17.push(ParamSpec {
            name: "p-16".into(),
            param_type: ParamType::Text,
            required: false,
            values: None,
            doc: None,
        });
        assert!(
            CommandSpec {
                name: "bad".into(),
                doc: "bad".into(),
                params: params17,
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn validates_arguments_and_lists_allowed_enum_values() {
        let cmd = sample_spawn();
        let ok: Map<String, Value> =
            serde_json::from_str(r#"{"name":"nova","role":"reviewer","count":2,"dry-run":true}"#)
                .unwrap();
        cmd.validate_args(&ok).unwrap();

        let missing: Map<String, Value> = serde_json::from_str(r#"{}"#).unwrap();
        assert!(matches!(
            cmd.validate_args(&missing),
            Err(WireError::InvalidArgs(_))
        ));

        let bad_enum: Map<String, Value> =
            serde_json::from_str(r#"{"name":"nova","role":"admin"}"#).unwrap();
        let err = cmd.validate_args(&bad_enum).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("worker") && msg.contains("reviewer"), "{msg}");

        let bad_num: Map<String, Value> =
            serde_json::from_str(r#"{"name":"nova","count":9007199254740993}"#).unwrap();
        assert!(matches!(
            cmd.validate_args(&bad_num),
            Err(WireError::InvalidArgs(_))
        ));

        let unknown: Map<String, Value> =
            serde_json::from_str(r#"{"name":"nova","extra":1}"#).unwrap();
        assert!(matches!(
            cmd.validate_args(&unknown),
            Err(WireError::InvalidArgs(_))
        ));
    }
}
