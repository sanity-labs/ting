//! What an agent did, read from its stdout one line at a time.
//!
//! Two line formats are understood:
//! - `events`: one JSON object per line, `{"type":"tool_call","id"?,"command",
//!   "tool"?}`, `{"type":"tool_result","id"?,"output","is_error"?}` and
//!   `{"type":"final","text"}`. A harness without a native format is wrapped
//!   to print this.
//! - `stream-json`: assistant messages with `tool_use` blocks, user messages
//!   with `tool_result` blocks and a closing `result` event.

use std::collections::HashMap;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Events,
    StreamJson,
}

impl Format {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "events" => Some(Self::Events),
            "stream-json" => Some(Self::StreamJson),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Call {
    pub tool: String,
    /// The shell command, or the tool name and its main argument.
    pub command: String,
    /// The tool's output, when the format carries it.
    pub result: Option<String>,
    pub is_error: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Transcript {
    pub calls: Vec<Call>,
    pub final_text: Option<String>,
}

pub struct Parser {
    format: Format,
    t: Transcript,
    pending: HashMap<String, usize>,
    last_text: Option<String>,
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str).or_else(|| b.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The command of a tool call: a shell command, a path or the raw input.
fn command_of(tool: &str, input: &Value) -> String {
    for key in ["command", "cmd"] {
        if let Some(s) = input.get(key).and_then(Value::as_str) {
            return s.to_string();
        }
    }
    for key in ["file_path", "path", "pattern", "url", "query"] {
        if let Some(s) = input.get(key).and_then(Value::as_str) {
            return format!("{tool} {s}");
        }
    }
    format!("{tool} {input}")
}

impl Parser {
    pub fn new(format: Format) -> Self {
        Self {
            format,
            t: Transcript::default(),
            pending: HashMap::new(),
            last_text: None,
        }
    }

    fn add_call(&mut self, id: Option<&str>, tool: &str, command: String) {
        self.t.calls.push(Call {
            tool: tool.to_string(),
            command,
            result: None,
            is_error: None,
        });
        let idx = self.t.calls.len() - 1;
        self.pending.insert(
            id.map(str::to_owned).unwrap_or_else(|| format!("#{idx}")),
            idx,
        );
    }

    fn add_result(&mut self, id: Option<&str>, output: String, is_error: Option<bool>) {
        let idx = match id {
            Some(id) => self.pending.get(id).copied(),
            // No ID: the latest call that has no result yet.
            None => self.t.calls.iter().rposition(|c| c.result.is_none()),
        };
        if let Some(call) = idx.and_then(|i| self.t.calls.get_mut(i)) {
            call.result = Some(output);
            call.is_error = is_error;
        }
    }

    /// Feeds one stdout line. Returns how many tool calls it added.
    /// Lines that are not JSON are ignored.
    pub fn push_line(&mut self, line: &str) -> usize {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return 0;
        };
        let before = self.t.calls.len();
        match self.format {
            Format::Events => self.push_event(&v),
            Format::StreamJson => self.push_stream(&v),
        }
        self.t.calls.len() - before
    }

    fn push_event(&mut self, v: &Value) {
        match v["type"].as_str() {
            Some("tool_call") => {
                let tool = v["tool"].as_str().unwrap_or("shell");
                let command = v["command"].as_str().unwrap_or_default().to_string();
                self.add_call(v["id"].as_str(), tool, command);
            }
            Some("tool_result") => {
                self.add_result(
                    v["id"].as_str(),
                    text_of(&v["output"]),
                    v["is_error"].as_bool(),
                );
            }
            Some("final") => self.t.final_text = Some(text_of(&v["text"])),
            _ => {}
        }
    }

    fn push_stream(&mut self, v: &Value) {
        let blocks = v["message"]["content"].as_array();
        match v["type"].as_str() {
            Some("assistant") => {
                for b in blocks.into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("tool_use") => {
                            let tool = b["name"].as_str().unwrap_or("tool");
                            let command = command_of(tool, &b["input"]);
                            self.add_call(b["id"].as_str(), tool, command);
                        }
                        Some("text") => self.last_text = b["text"].as_str().map(str::to_owned),
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for b in blocks.into_iter().flatten() {
                    if b["type"] == "tool_result" {
                        self.add_result(
                            b["tool_use_id"].as_str(),
                            text_of(&b["content"]),
                            b["is_error"].as_bool(),
                        );
                    }
                }
            }
            Some("result") => {
                if let Some(s) = v["result"].as_str() {
                    self.t.final_text = Some(s.to_string());
                }
            }
            _ => {}
        }
    }

    pub fn calls_so_far(&self) -> usize {
        self.t.calls.len()
    }

    pub fn finish(mut self) -> Transcript {
        if self.t.final_text.is_none() {
            self.t.final_text = self.last_text.take();
        }
        self.t
    }
}

pub fn parse(format: Format, text: &str) -> Transcript {
    let mut p = Parser::new(format);
    for line in text.lines() {
        p.push_line(line);
    }
    p.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_format() {
        let t = parse(
            Format::Events,
            r#"not json
{"type":"tool_call","id":"a","command":"ting commands"}
{"type":"tool_call","id":"b","command":"ting status"}
{"type":"tool_result","id":"a","output":"t-1/iam-x/spawn@V","is_error":false}
{"type":"tool_result","id":"b","output":"boom","is_error":true}
{"type":"final","text":"done"}"#,
        );
        assert_eq!(t.calls.len(), 2);
        assert_eq!(t.calls[0].result.as_deref(), Some("t-1/iam-x/spawn@V"));
        assert_eq!(t.calls[1].is_error, Some(true));
        assert_eq!(t.final_text.as_deref(), Some("done"));
    }

    #[test]
    fn events_results_without_ids_pair_in_order() {
        let t = parse(
            Format::Events,
            r#"{"type":"tool_call","command":"one"}
{"type":"tool_result","output":"r1"}
{"type":"tool_call","command":"two"}
{"type":"tool_result","output":"r2"}"#,
        );
        assert_eq!(t.calls[0].result.as_deref(), Some("r1"));
        assert_eq!(t.calls[1].result.as_deref(), Some("r2"));
        assert_eq!(t.final_text, None);
    }

    #[test]
    fn stream_json_format() {
        let t = parse(
            Format::StreamJson,
            r#"{"type":"system","subtype":"init"}
{"type":"assistant","message":{"content":[{"type":"text","text":"Let me look."},{"type":"tool_use","id":"u1","name":"Bash","input":{"command":"ting commands"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"u1","content":[{"type":"text","text":"listing"}],"is_error":false}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","id":"u2","name":"Read","input":{"file_path":"/x/skills/start/SKILL.md"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"u2","content":"text"}]}}
{"type":"result","result":"all done"}"#,
        );
        assert_eq!(t.calls.len(), 2);
        assert_eq!(t.calls[0].command, "ting commands");
        assert_eq!(t.calls[0].result.as_deref(), Some("listing"));
        assert_eq!(t.calls[1].command, "Read /x/skills/start/SKILL.md");
        assert_eq!(t.final_text.as_deref(), Some("all done"));
    }

    #[test]
    fn stream_json_falls_back_to_the_last_assistant_text() {
        let t = parse(
            Format::StreamJson,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"nova is running"}]}}"#,
        );
        assert_eq!(t.final_text.as_deref(), Some("nova is running"));
    }
}
