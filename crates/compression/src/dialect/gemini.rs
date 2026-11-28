// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Gemini `generateContent`. A tool's output is a `functionResponse` part naming its function;
//! rig puts the output under `response.result` (a string, or an array for several parts) and a
//! failure under `response.error`, which is left alone.

use serde_json::Value;

use super::Site;
use crate::policy::rewritable;

pub(super) fn sites(body: &mut Value) -> Vec<Site<'_>> {
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for content in contents {
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            let Some(response) = part.get_mut("functionResponse") else {
                continue;
            };
            let Some(tool) = response
                .get("name")
                .and_then(Value::as_str)
                .filter(|t| rewritable(t))
                .map(str::to_owned)
            else {
                continue;
            };
            let Some(result) = response
                .get_mut("response")
                .filter(|r| r.get("error").is_none())
                .and_then(|r| r.get_mut("result"))
            else {
                continue;
            };
            match result {
                Value::String(text) => out.push(Site { tool, text }),
                Value::Array(items) => {
                    for item in items {
                        if let Value::String(text) = item {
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn finds_successful_function_responses() {
        let mut b = json!({
            "contents": [
                {"role": "user", "parts": [{"text": "hi"}]},
                {"role": "model", "parts": [{"functionCall": {"name": "shell", "args": {}}, "thoughtSignature": "sig"}]},
                {"role": "user", "parts": [
                    {"functionResponse": {"name": "shell", "response": {"result": "out"}}, "thought": false},
                    {"functionResponse": {"name": "shell", "response": {"result": ["a", {"k": 1}, "b"]}}},
                    {"functionResponse": {"name": "Read", "response": {"result": "file"}}},
                    {"functionResponse": {"name": "shell", "response": {"error": "boom"}}},
                    {"functionResponse": {"name": "shell", "response": {"result": {"json": true}}}}
                ]}
            ]
        });
        let found: Vec<String> = sites(&mut b).into_iter().map(|s| s.text.clone()).collect();
        assert_eq!(found, ["out", "a", "b"]);
        for site in sites(&mut b) {
            site.text.push('!');
        }
        assert_eq!(
            b["contents"][2]["parts"][0]["functionResponse"]["response"]["result"],
            "out!"
        );
        assert_eq!(
            b["contents"][2]["parts"][2]["functionResponse"]["response"]["result"],
            "file"
        );
        assert_eq!(b["contents"][1]["parts"][0]["thoughtSignature"], "sig");
    }
}
