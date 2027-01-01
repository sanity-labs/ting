//! `trace.jsonl`: every frame the mock receives, one JSON value per line.
//! Used for scoring only.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use serde_json::{Value, json};

pub struct Trace {
    path: PathBuf,
}

impl Trace {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Appends one received frame. Text that is not JSON is kept as
    /// `{"raw": "..."}`. Failures to write are ignored: tracing never
    /// changes an answer.
    pub fn record(&self, frame: &str) {
        let value: Value = serde_json::from_str(frame).unwrap_or_else(|_| json!({"raw": frame}));
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(f, "{value}");
        }
    }
}
