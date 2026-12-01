// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Anthropic Messages. A tool's output is a `tool_result` block in a user message; its tool is
//! named by the assistant `tool_use` block with the same id. rig sends `content` as an array of
//! `text` parts (a string only when empty), but both forms are handled.

use std::collections::HashMap;

use serde_json::Value;

use super::Site;
use crate::policy::rewritable;

pub(super) fn sites(body: &mut Value) -> Vec<Site<'_>> {
    let names = tool_names(body);
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_result")
                || block.get("is_error").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            // A result whose call we can't see might be a `Read`: leave it alone.
            let Some(tool) = block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .and_then(|id| names.get(id))
                .filter(|t| rewritable(t))
                .cloned()
            else {
                continue;
            };
            match block.get_mut("content") {
                Some(Value::String(text)) => out.push(Site { tool, text }),
                Some(Value::Array(parts)) => {
                    for part in parts {
                        if part.get("type").and_then(Value::as_str) != Some("text") {
                            continue;
                        }
                        if let Some(Value::String(text)) = part.get_mut("text") {
                            out.push(Site {
                                tool: tool.clone(),
                                text,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// `tool_use` id → tool name, over every message.
fn tool_names(body: &Value) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let messages = body.get("messages").and_then(Value::as_array);
    for message in messages.into_iter().flatten() {
        let blocks = message.get("content").and_then(Value::as_array);
        for block in blocks.into_iter().flatten() {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            if let (Some(id), Some(name)) = (
                block.get("id").and_then(Value::as_str),
                block.get("name").and_then(Value::as_str),
            ) {
                names.insert(id.to_owned(), name.to_owned());
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn body() -> Value {
        json!({
            "model": "claude-x",
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hi"}]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "t1", "name": "shell", "input": {"command": "ls"}},
                    {"type": "tool_use", "id": "t2", "name": "Read", "input": {"path": "a"}},
                    {"type": "tool_use", "id": "t3", "name": "shell", "input": {"command": "x"}},
                    {"type": "tool_use", "id": "t4", "name": "shell", "input": {"command": "y"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": [
                        {"type": "text", "text": "one"},
                        {"type": "image", "source": {"data": "…"}},
                        {"type": "document", "source": {"media_type": "application/pdf", "data": "…"}},
                        {"type": "text", "text": "two"}
                    ], "cache_control": {"type": "ephemeral"}},
                    {"type": "tool_result", "tool_use_id": "t2", "content": [{"type": "text", "text": "file"}]},
                    {"type": "tool_result", "tool_use_id": "t3", "content": "as a string"},
                    {"type": "tool_result", "tool_use_id": "t4", "is_error": true, "content": "boom"},
                    {"type": "tool_result", "tool_use_id": "unknown", "content": "whose?"}
                ]}
            ]
        })
    }

    #[test]
    fn finds_rewritable_results_only() {
        let mut b = body();
        let found: Vec<(String, String)> = sites(&mut b)
            .into_iter()
            .map(|s| (s.tool, s.text.clone()))
            .collect();
        assert_eq!(
            found,
            [
                ("shell".to_owned(), "one".to_owned()),
                ("shell".to_owned(), "two".to_owned()),
                ("shell".to_owned(), "as a string".to_owned()),
            ]
        );
    }

    #[test]
    fn edits_in_place() {
        let mut b = body();
        for site in sites(&mut b) {
            site.text.make_ascii_uppercase();
        }
        let results = &b["messages"][2]["content"];
        assert_eq!(results[0]["content"][0]["text"], "ONE");
        assert_eq!(results[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(results[1]["content"][0]["text"], "file", "Read untouched");
        assert_eq!(results[3]["content"], "boom", "errors untouched");
        assert_eq!(results[4]["content"], "whose?", "unknown calls untouched");
    }
}
