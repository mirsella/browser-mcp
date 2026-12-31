use anyhow::{Context, Result, ensure};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Value, json};

pub fn attached_page_notices(result: &mut CallToolResult) -> Result<()> {
    let Some(data) = result
        .structured_content
        .as_mut()
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    if let Some(pages) = data.remove("openedPages") {
        let pages = pages
            .as_array()
            .context("invalid upstream opened-page list")?;
        ensure!(!pages.is_empty(), "empty upstream opened-page list");
        let mut section = String::from("## Opened pages");
        for page in pages {
            let id = page
                .get("id")
                .and_then(Value::as_u64)
                .context("invalid opened-page ID")?;
            let title = page
                .get("title")
                .and_then(Value::as_str)
                .context("invalid opened-page title")?;
            let url = page
                .get("url")
                .and_then(Value::as_str)
                .context("invalid opened-page URL")?;
            section.push_str(&format!("\n{id}: "));
            if title.is_empty() {
                section.push_str(url);
            } else {
                section.push_str(&format!("{title} ({url})"));
            }
        }
        let mut matches = 0;
        for block in &mut result.content {
            let ContentBlock::Text(text) = block else {
                continue;
            };
            let mut ranges = text
                .text
                .match_indices(&section)
                .filter_map(|(start, section)| {
                    let end = start + section.len();
                    let prefix = &text.text[..start];
                    let rest = &text.text[end..];
                    if (prefix.is_empty() || prefix.ends_with('\n'))
                        && (rest.is_empty() || rest.starts_with('\n'))
                    {
                        Some(start..end + usize::from(rest.starts_with('\n')))
                    } else {
                        None
                    }
                });
            if let Some(range) = ranges.next() {
                ensure!(
                    matches == 0 && ranges.next().is_none(),
                    "ambiguous upstream opened-page notice"
                );
                matches += 1;
                text.text.replace_range(range, "");
            }
        }
        ensure!(
            matches == 1,
            "upstream opened-page notice does not match its structured list"
        );
    }
    if let Some(url) = data.get_mut("navigatedToUrl") {
        let raw = url.as_str().context("invalid upstream navigation URL")?;
        let safe = super::privacy::url(raw);
        if raw != safe {
            let original = format!("Page navigated to {raw}.");
            let redacted = format!("Page navigated to {safe}.");
            for block in &mut result.content {
                if let ContentBlock::Text(text) = block {
                    text.text = text.text.replace(&original, &redacted);
                }
            }
            *url = safe.into();
        }
    }
    Ok(())
}

pub fn network_result(result: &mut CallToolResult) {
    if let Some(data) = result.structured_content.as_mut()
        && data.as_object().is_some_and(|object| {
            object.contains_key("networkRequests") || object.contains_key("networkRequest")
        })
    {
        super::privacy::network(data);
        // Only the request open in DevTools is worth marking on every row.
        for row in data
            .get_mut("networkRequests")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
        {
            row.retain(|key, value| key != "selectedInDevToolsUI" || *value != false);
        }
        result
            .content
            .retain(|block| !matches!(block, ContentBlock::Text(_)));
        result
            .content
            .insert(0, ContentBlock::text(data.to_string()));
    }
}

/// Output schemas for the actions whose results scripts consume. Hosts that
/// call tools from code hand these objects to the script instead of the text.
pub fn output_schema(name: &str) -> Option<Value> {
    let list = |key: &str, row: Value, required: &[&str]| {
        json!({"type":"object","properties":{
            key: {"type":"array","items":{"type":"object","properties":row,"required":required}}
        },"required":[key]})
    };
    let paginated = |key: &str, row: Value, required: &[&str]| {
        let mut schema = list(key, row, required);
        schema["properties"]["hasNextPage"] = json!({"type":"boolean"});
        schema["required"] = json!([key, "hasNextPage"]);
        schema
    };
    let mut schema = match name {
        "evaluate_script" => json!({"type":"object","properties":{
            "value": {"description":"The function's JSON-serializable return value."}
        },"required":["value"]}),
        "list_pages" => list(
            "pages",
            json!({
                "page": {"type":"string"}, "url": {"type":"string"},
                "title": {"type":"string"}, "selected": {"type":"boolean"}
            }),
            &["page", "url", "title", "selected"],
        ),
        // Issues carry `title` instead of `text`; `count` marks repeats.
        "list_console_messages" => paginated(
            "messages",
            json!({
                "id": {"type":"integer"}, "type": {"type":"string"}, "text": {"type":"string"},
                "title": {"type":"string"}, "count": {"type":"integer"},
                "argsCount": {"type":"integer"}, "stackTrace": {"type":"string"}
            }),
            &["id", "type"],
        ),
        "list_network_requests" => paginated(
            "requests",
            json!({
                "requestId": {"type":"integer"}, "method": {"type":"string"}, "url": {"type":"string"},
                "status": {"type":"string","description":"HTTP status code, failure text or \"pending\"."},
                "selectedInDevToolsUI": {"type":"boolean"}
            }),
            &["requestId", "method", "url", "status"],
        ),
        _ => return None,
    };
    schema["properties"]["notes"] = json!({
        "type":"string",
        "description":"Notices, such as an open dialog, a new page or a saved file."
    });
    Some(schema)
}

/// The value an `evaluate_script` call returned; upstream reports it only as a
/// fenced JSON block in its text.
pub fn evaluate_value(result: &CallToolResult) -> Option<Value> {
    result
        .content
        .iter()
        .filter_map(|block| block.as_text())
        .find_map(|text| {
            let (_, rest) = text.text.split_once("```json\n")?;
            let (value, _) = rest.split_once("\n```")?;
            serde_json::from_str(value).ok()
        })
}

/// What the text says beyond the typed data. Hosts that show only the typed
/// copy would otherwise hide it.
fn notes(name: &str, result: &CallToolResult) -> Option<String> {
    let mut blocks = result.content.iter().filter_map(|block| block.as_text());
    let upstream = blocks.next().map_or("", |block| block.text.as_str());
    // Our own short notices come first; console errors can be long and get cut.
    let mut notes: Vec<_> = blocks.map(|block| block.text.trim().to_owned()).collect();
    if name == "evaluate_script" {
        // The value is one line of JSON, or `undefined`.
        let rest = upstream
            .split_once("Script ran on page and returned:\n```json\n")
            .and_then(|(before, rest)| Some((before, rest.split_once("\n```")?.1)));
        match rest {
            Some((before, after)) => notes.extend([before.trim(), after.trim()].map(str::to_owned)),
            None => notes.push(upstream.trim().to_owned()),
        }
    } else if let Some(dialog) = result
        .structured_content
        .as_ref()
        .and_then(|data| data.get("dialog"))
    {
        let kind = dialog["type"].as_str().unwrap_or("page");
        let default = match dialog.get("defaultValue") {
            Some(value) if kind == "prompt" => format!(" (default value: {value})"),
            _ => String::new(),
        };
        notes.push(format!(
            "Open {kind} dialog: {}{default}. Call handle_dialog before continuing.",
            dialog["message"]
        ));
    }
    notes.retain(|note| !note.is_empty());
    (!notes.is_empty()).then(|| notes.join("\n"))
}

/// Builds the typed result declared by `output_schema`, before the raw
/// upstream data is discarded.
fn typed(name: &str, result: &CallToolResult) -> Option<Value> {
    if result.is_error == Some(true) {
        return None;
    }
    let data = result.structured_content.as_ref();
    let has_next = || {
        data.and_then(|data| data.pointer("/pagination/hasNextPage"))
            .cloned()
            .unwrap_or(false.into())
    };
    let list = |key: &str| {
        data.and_then(|data| data.get(key))
            .cloned()
            .unwrap_or(json!([]))
    };
    let mut typed = match name {
        "evaluate_script" => {
            // undefined, functions and filePath output have no JSON block.
            json!({ "value": evaluate_value(result).unwrap_or(Value::Null) })
        }
        "list_pages" => {
            let pages = list("pages")
                .as_array()
                .into_iter()
                .flatten()
                .filter(|page| page.get("page").is_some())
                .map(|page| {
                    json!({
                        "page": page["page"],
                        "url": page.get("url").cloned().unwrap_or("".into()),
                        "title": page.get("title").cloned().unwrap_or("".into()),
                        "selected": page.get("selected").cloned().unwrap_or(false.into()),
                    })
                })
                .collect::<Vec<_>>();
            json!({"pages": pages})
        }
        "list_console_messages" => {
            json!({"messages": list("consoleMessages"), "hasNextPage": has_next()})
        }
        "list_network_requests" => {
            json!({"requests": list("networkRequests"), "hasNextPage": has_next()})
        }
        _ => return None,
    };
    if let Some(notes) = notes(name, result) {
        typed["notes"] = notes.into();
    }
    Some(typed)
}

fn redact(value: &mut Value) {
    match value {
        Value::String(text) => {
            if let std::borrow::Cow::Owned(redacted) = super::privacy::known(text) {
                *text = redacted;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact),
        Value::Object(fields) => fields.values_mut().for_each(redact),
        _ => {}
    }
}

/// Text and typed results share one budget: some hosts (Codex) show the typed
/// copy to the model instead of the text, so it must be no larger.
const RESULT_LIMIT: usize = 32 * 1024;

/// Long console errors must not turn a small, successful result into an error.
const NOTES_LIMIT: usize = 4 * 1024;

/// Cuts `text` to at most `limit` bytes and returns whether it was too long.
fn truncate(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// `typed_action` names the direct tool whose declared output schema the
/// result must satisfy; compact dispatch passes `None` and returns text only.
pub fn model_result(mut result: CallToolResult, typed_action: Option<&str>) -> CallToolResult {
    // Ownership, snapshot and network processing have already consumed the raw
    // upstream data. Only declared output schemas are sent back as objects.
    let mut typed = typed_action.and_then(|name| typed(name, &result));
    result.structured_content = None;
    if let Some(value) = typed.as_mut() {
        redact(value);
        // After redaction, so a cut cannot leave part of a secret behind.
        if let Some(Value::String(notes)) = value.get_mut("notes")
            && truncate(notes, NOTES_LIMIT)
        {
            notes.push_str("\n[Notes limited to 4 KiB.]");
        }
        let serialized = serde_json::to_string(value).unwrap_or_default();
        // Strings are redacted above; a secret left in a number or object key
        // withholds the typed copy instead, leaving the redacted text.
        if matches!(
            super::privacy::known(&serialized),
            std::borrow::Cow::Owned(_)
        ) {
            typed = None;
        } else if serialized.len() > RESULT_LIMIT {
            return CallToolResult::error(vec![ContentBlock::text(format!(
                "Result is {} KiB, over the {} KiB limit. Return less data: filter, slice or paginate.",
                serialized.len() / 1024,
                RESULT_LIMIT / 1024
            ))]);
        }
    }
    let mut remaining = RESULT_LIMIT;
    let mut truncated = false;
    for block in &mut result.content {
        if let ContentBlock::Text(text) = block {
            if let std::borrow::Cow::Owned(redacted) = super::privacy::known(&text.text) {
                text.text = redacted;
            }
            truncated |= truncate(&mut text.text, remaining);
            remaining -= text.text.len();
        }
    }
    if truncated {
        result.content.push(ContentBlock::text("[Output limited to 32 KiB. Narrow the snapshot, paginate lists, or export to a workspace file.]"));
    }
    tracing::info!(
        text_bytes = 32 * 1024 - remaining,
        truncated,
        typed = typed.is_some(),
        "model-facing browser response"
    );
    result.structured_content = typed;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attached_page_notices_do_not_disclose_raw_urls_or_ids() {
        let mut result = CallToolResult::success(vec![ContentBlock::text(
            "Page navigated to https://example.com/?token=hidden.\n## Opened pages\n17: https://popup.test/?token=hidden\n## Latest page snapshot\nuid=1_0\n",
        )]);
        result.structured_content = Some(serde_json::json!({
            "navigatedToUrl":"https://example.com/?token=hidden",
            "openedPages":[{"id":17,"title":"","url":"https://popup.test/?token=hidden"}]
        }));
        attached_page_notices(&mut result).unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.starts_with("Page navigated to https://example.com/"));
        assert!(!text.contains("hidden"));
        assert!(!text.contains("17:"));
        assert!(text.ends_with("## Latest page snapshot\nuid=1_0\n"));
        assert!(
            result
                .structured_content
                .unwrap()
                .get("openedPages")
                .is_none()
        );
    }
    #[test]
    fn direct_tools_return_declared_typed_results() {
        let evaluate = CallToolResult::success(vec![ContentBlock::text(
            "Script ran on page and returned:\n```json\n[{\"a\":1}]\n```",
        )]);
        let typed = model_result(evaluate.clone(), Some("evaluate_script"));
        assert_eq!(typed.structured_content, Some(json!({"value":[{"a":1}]})));
        assert!(model_result(evaluate, None).structured_content.is_none());

        let mut pages = CallToolResult::success(vec![ContentBlock::text("## Pages")]);
        pages.structured_content = Some(json!({"pages":[
            {"id":7,"page":"p1","url":"https://a.test/","title":"A","selected":true},
            {"id":8,"url":"https://foreign.test/"}
        ]}));
        assert_eq!(
            model_result(pages, Some("list_pages")).structured_content,
            Some(
                json!({"pages":[{"page":"p1","url":"https://a.test/","title":"A","selected":true}]})
            )
        );

        let mut console = CallToolResult::success(vec![ContentBlock::text("## Console")]);
        console.structured_content = Some(json!({
            "pagination":{"hasNextPage":true},"consoleMessages":[{"id":1,"text":"hi"}]
        }));
        assert_eq!(
            model_result(console, Some("list_console_messages")).structured_content,
            Some(json!({"messages":[{"id":1,"text":"hi"}],"hasNextPage":true}))
        );

        let saved = CallToolResult::success(vec![
            ContentBlock::text("Script ran on page. Output saved to out.json."),
            ContentBlock::text("New owned page(s): p2."),
        ]);
        assert_eq!(
            model_result(saved, Some("evaluate_script")).structured_content,
            Some(json!({
                "value":null,
                "notes":"New owned page(s): p2.\nScript ran on page. Output saved to out.json."
            }))
        );
        let undefined = CallToolResult::success(vec![ContentBlock::text(
            "Script ran on page and returned:\n```json\nundefined\n```\n## Console errors during this call\nmsgid=1 [error] boom",
        )]);
        assert_eq!(
            model_result(undefined, Some("evaluate_script")).structured_content,
            Some(json!({
                "value":null,
                "notes":"## Console errors during this call\nmsgid=1 [error] boom"
            }))
        );
        let noisy = CallToolResult::success(vec![ContentBlock::text(format!(
            "Script ran on page and returned:\n```json\n1\n```\n{}",
            "é".repeat(RESULT_LIMIT)
        ))]);
        let noisy = model_result(noisy, Some("evaluate_script"));
        assert_ne!(noisy.is_error, Some(true));
        let noisy = noisy.structured_content.unwrap();
        assert_eq!(noisy["value"], 1);
        assert!(noisy["notes"].as_str().unwrap().len() < NOTES_LIMIT + 100);
        let mut blocked = CallToolResult::success(vec![ContentBlock::text("# Open dialog")]);
        blocked.structured_content = Some(json!({
            "networkRequests":[
                {"requestId":1,"selectedInDevToolsUI":false},
                {"requestId":2,"selectedInDevToolsUI":true}
            ],
            "dialog":{"type":"confirm","message":"Leave?","defaultValue":""}
        }));
        network_result(&mut blocked);
        let text = &blocked.content[0].as_text().unwrap().text;
        assert_eq!(text.matches("selectedInDevToolsUI").count(), 1, "{text}");
        assert_eq!(
            model_result(blocked, Some("list_network_requests")).structured_content,
            Some(json!({
                "requests":[{"requestId":1},{"requestId":2,"selectedInDevToolsUI":true}],
                "hasNextPage":false,
                "notes":"Open confirm dialog: \"Leave?\". Call handle_dialog before continuing."
            }))
        );
        let mut prompt = CallToolResult::success(vec![ContentBlock::text("# Open dialog")]);
        prompt.structured_content = Some(json!({
            "dialog":{"type":"prompt","message":"Name?","defaultValue":"Bob"}
        }));
        assert_eq!(
            notes("list_pages", &prompt).unwrap(),
            "Open prompt dialog: \"Name?\" (default value: \"Bob\"). Call handle_dialog before continuing."
        );
        for name in [
            "evaluate_script",
            "list_pages",
            "list_console_messages",
            "list_network_requests",
        ] {
            assert!(output_schema(name).is_some(), "{name}");
        }
        assert!(output_schema("take_snapshot").is_none());
    }
    #[test]
    fn secrets_outside_strings_withhold_the_typed_copy() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!(".scratch/typed-secret-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("secrets.json");
        std::fs::write(
            &path,
            r#"{"pin":{"value":"73915824","origins":["https://example.test"]}}"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        super::super::privacy::Secrets::load(Some(&path)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        let result = model_result(
            CallToolResult::success(vec![ContentBlock::text(
                "Script ran on page and returned:\n```json\n{\"pin\":73915824}\n```",
            )]),
            Some("evaluate_script"),
        );
        assert!(result.structured_content.is_none());
        let text = &result.content[0].as_text().unwrap().text;
        assert!(!text.contains("73915824"), "{text}");
    }
    #[test]
    fn oversized_typed_results_become_errors() {
        let big = format!(
            "Script ran on page and returned:\n```json\n\"{}\"\n```",
            "x".repeat(300 * 1024)
        );
        let result = model_result(
            CallToolResult::success(vec![ContentBlock::text(big)]),
            Some("evaluate_script"),
        );
        assert_eq!(result.is_error, Some(true));
        assert!(result.structured_content.is_none());
    }
    #[test]
    fn avoids_duplicate_snapshot_and_bounds_utf8_text() {
        let mut result = CallToolResult::success(vec![ContentBlock::text("é".repeat(20000))]);
        result.structured_content = Some(serde_json::json!({"snapshot":{"id":"raw"}}));
        let result = model_result(result, None);
        assert!(result.structured_content.is_none());
        assert_eq!(result.content[0].as_text().unwrap().text.len(), 32768);
        assert!(
            result.content[1]
                .as_text()
                .unwrap()
                .text
                .contains("limited")
        );
    }
}
