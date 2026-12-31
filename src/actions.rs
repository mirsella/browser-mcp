//! Broker-owned actions and the deliberately small, pinned JSON-schema dialect.
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

fn tool(
    name: &'static str,
    description: &'static str,
    properties: Value,
    required: &[&str],
) -> Tool {
    let mut tool = Tool::new(name, description, json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}).as_object().unwrap().clone());
    annotate(&mut tool).expect("every builtin has hints");
    tool
}

/// Sets MCP behavior hints for every exposed action: (read-only, destructive,
/// idempotent, open-world). "Destructive" means it can submit, delete or lose
/// page state; "open-world" means it can trigger page or network activity.
/// Optional file output (filePath) does not make an observer non-read-only.
fn annotate(tool: &mut Tool) -> Result<()> {
    let (read_only, destructive, idempotent, open_world) = match tool.name.as_ref() {
        "status"
        | "list_pages"
        | "take_snapshot"
        | "take_screenshot"
        | "take_heapsnapshot"
        | "list_console_messages"
        | "get_console_message"
        | "list_network_requests"
        | "get_network_request"
        | "performance_analyze_insight"
        | "wait_for" => (true, false, true, false),
        "select_page" | "resize_page" | "emulate" => (false, false, true, false),
        "hover" => (false, false, true, true),
        "handoff" | "performance_stop_trace" | "screencast_start" | "screencast_stop" => {
            (false, false, false, false)
        }
        "navigate_page" | "new_page" | "lighthouse_audit" | "performance_start_trace" => {
            (false, false, false, true)
        }
        "close_page" => (false, true, false, false),
        "click" | "drag" | "fill" | "fill_form" | "type_text" | "press_key" | "upload_file"
        | "handle_dialog" | "evaluate_script" | "fill_secret" | "batch" => {
            (false, true, false, true)
        }
        name => bail!("no behavior hints for {name}"),
    };
    tool.annotations = Some(
        ToolAnnotations::new()
            .read_only(read_only)
            .destructive(destructive)
            .idempotent(idempotent)
            .open_world(open_world),
    );
    Ok(())
}

pub fn builtins(secrets: bool) -> Vec<Tool> {
    let mut tools = vec![
        tool(
            "status",
            "Observe this session without starting a browser or worker.",
            json!({}),
            &[],
        ),
        tool(
            "select_page",
            "Change the session's current owned page. Does not focus the window unless requested.",
            json!({"page":{"type":"string"},"bringToFront":{"type":"boolean","default":false}}),
            &["page"],
        ),
        tool(
            "handoff",
            "Let the user do a step only they can, such as a login or CAPTCHA. start brings the page to the front and pauses automation on it; then end your turn and ask the user. After they confirm, call finish and take a new snapshot.",
            json!({"mode":{"type":"string","enum":["start","finish"]},"page":{"type":"string","description":"Page handle from list_pages; defaults to the current page."},"message":{"type":"string","maxLength":1000,"description":"Note appended to the start reply."}}),
            &["mode"],
        ),
        tool(
            "batch",
            "Run up to 8 known actions in order, stopping on error without replay. Only the last step may produce a snapshot. Compact mode only.",
            json!({"steps":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"object","properties":{"action":{"type":"string"},"arguments":{"type":"object","additionalProperties":true}},"required":["action"],"additionalProperties":false}}}),
            &["steps"],
        ),
    ];
    if secrets {
        tools.push(tool("fill_secret", "Fill a snapshot input from the configured secrets file, on an allowed HTTPS top-level origin. No secret value is returned.", json!({"name":{"type":"string"},"uid":{"type":"string"},"page":{"type":"string"}}), &["name","uid"]));
    }
    tools
}

pub fn expose_upstream(name: &str, recording: bool) -> bool {
    match name {
        "screencast_start" | "screencast_stop" => recording,
        "click"
        | "close_page"
        | "drag"
        | "emulate"
        | "evaluate_script"
        | "fill"
        | "fill_form"
        | "get_console_message"
        | "get_network_request"
        | "handle_dialog"
        | "hover"
        | "lighthouse_audit"
        | "list_console_messages"
        | "list_network_requests"
        | "list_pages"
        | "navigate_page"
        | "new_page"
        | "performance_analyze_insight"
        | "performance_start_trace"
        | "performance_stop_trace"
        | "press_key"
        | "resize_page"
        | "take_heapsnapshot"
        | "take_screenshot"
        | "take_snapshot"
        | "type_text"
        | "upload_file"
        | "wait_for" => true,
        _ => false,
    }
}

pub fn extend(tool: &mut Tool, page_scoped: bool) -> Result<()> {
    if tool.output_schema.is_some() {
        bail!(
            "upstream {} now declares an output schema; update response handling before upgrading the worker",
            tool.name
        );
    }
    let mut schema = (*tool.input_schema).clone();
    check_schema(&Value::Object(schema.clone()))?;
    schema.remove("$schema");
    schema.insert("additionalProperties".into(), false.into());
    let required = match tool.name.as_ref() {
        "evaluate_script" => Some(json!(["function"])),
        "upload_file" => Some(json!(["uid", "filePath"])),
        _ => None,
    };
    if let Some(required) = required {
        schema.insert("required".into(), required);
    }
    let props = schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow!("{} has no object properties", tool.name))?;
    if page_scoped
        && props.insert("page".into(), json!({"type":"string","description":"Page handle from list_pages; defaults to the current page."})).is_some() {
        bail!("upstream {} conflicts with broker page option", tool.name);
    }
    if tool.name == "screencast_start" {
        props.remove("filePath");
        tool.description = Some("Start an explicitly enabled recording to a broker-assigned workspace artifact. Stop it before cleanup.".into());
    }
    match tool.name.as_ref() {
        "evaluate_script" => {
            props.remove("sourcePath");
            props.remove("format");
        }
        "upload_file" => {
            let paths = props
                .remove("filePaths")
                .context("upstream upload_file is missing filePaths")?;
            let path = paths
                .get("items")
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("string"))
                .context("upstream upload_file must accept an array of paths")?;
            props.insert("filePath".into(), path.clone());
        }
        _ => {}
    }
    if tool.name == "new_page" {
        props.remove("isolatedContext");
        if let Some(background) = props.get_mut("background").and_then(Value::as_object_mut) {
            background.insert("default".into(), true.into());
            background.insert("description".into(), "Open in the background by default. Window-per-session placement may briefly activate its anchor window.".into());
        }
    }
    if tool.name == "take_snapshot" {
        for (key, value) in [
            (
                "find",
                json!({"type":"string","description":"Case-insensitive text search, with ancestors."}),
            ),
            (
                "within",
                json!({"type":"string","description":"Snapshot UID whose subtree to show."}),
            ),
            (
                "interactive",
                json!({"type":"boolean","description":"Show controls, headings and their ancestors."}),
            ),
            (
                "diff",
                json!({"type":"boolean","description":"Show changes since the previous compatible snapshot."}),
            ),
            (
                "maxLines",
                json!({"type":"integer","minimum":1,"maximum":2000,"default":300}),
            ),
        ] {
            if props.insert(key.into(), value).is_some() {
                bail!("upstream take_snapshot conflicts with broker {key} option");
            }
        }
    }
    concise(tool, props)?;
    tool.input_schema = Arc::new(schema);
    tool.output_schema = super::responses::output_schema(&tool.name)
        .and_then(|schema| schema.as_object().cloned())
        .map(Arc::new);
    annotate(tool)
}

/// Agents read every tool's text when they list the catalog, so upstream prose
/// is replaced with shorter text that also matches broker behaviour (session
/// page handles, the default page size). A named parameter that disappears
/// upstream fails loudly instead of silently keeping stale text.
fn concise(tool: &mut Tool, props: &mut Map<String, Value>) -> Result<()> {
    const SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    fn walk(props: &mut Map<String, Value>) {
        for (key, value) in props.iter_mut() {
            let Some(object) = value.as_object_mut() else {
                continue;
            };
            for bound in ["minimum", "maximum"] {
                if object
                    .get(bound)
                    .and_then(Value::as_f64)
                    .is_some_and(|n| n.abs() == SAFE_INTEGER)
                {
                    object.remove(bound);
                }
            }
            let common = match key.as_str() {
                "includeSnapshot" => Some("Also return a snapshot after the action."),
                "timeout" => Some("Max wait in ms; 0 uses the default."),
                "uid" => Some("Element uid from take_snapshot."),
                _ => None,
            };
            if let Some(text) = common {
                object.insert("description".into(), text.into());
            }
            if let Some(items) = object.get_mut("items").and_then(Value::as_object_mut)
                && let Some(nested) = items.get_mut("properties").and_then(Value::as_object_mut)
            {
                walk(nested);
            }
        }
    }
    walk(props);

    const PAGE_SIZE: (&str, &str) = ("pageSize", "Entries per page; default 50.");
    const PAGE_INDEX: (&str, &str) = ("pageIdx", "0-based page index.");
    let (description, params): (&str, &[(&str, &str)]) = match tool.name.as_ref() {
        "click" => ("Click an element by snapshot uid.", &[]),
        "hover" => ("Hover over an element by snapshot uid.", &[]),
        "drag" => ("Drag one element onto another, by snapshot uids.", &[]),
        "fill" => (
            "Set the value of an input, textarea or <select> by snapshot uid.",
            &[(
                "value",
                "Text, the option label for a select, \"true\"/\"false\" for a checkbox, or \"true\" to pick a radio.",
            )],
        ),
        "fill_form" => (
            "Fill several inputs, selects, checkboxes and radios in one call. Prefer it over repeated fill or click.",
            &[(
                "elements",
                "Fields to set, each {uid, value} with values as for fill.",
            )],
        ),
        "type_text" => (
            "Type text into the focused element, optionally pressing a key afterwards.",
            &[("submitKey", "Key to press after typing, e.g. \"Enter\".")],
        ),
        "press_key" => (
            "Press a key or combination, e.g. Enter, Escape, PageDown or Control+A.",
            &[(
                "key",
                "Key or combination; modifiers are Control, Shift, Alt and Meta.",
            )],
        ),
        "upload_file" => (
            "Upload a local file through a file input, or an element that opens a file chooser.",
            &[("filePath", "Local path of the file to upload.")],
        ),
        "handle_dialog" => (
            "Accept or dismiss an open alert, confirm or prompt dialog.",
            &[(
                "promptText",
                "Text to enter into a prompt dialog. Accepting without it submits an empty answer, not the dialog's default.",
            )],
        ),
        "take_snapshot" => (
            "Text snapshot of the page's accessibility tree with a uid for each element, for click, fill and similar actions. \
             Prefer it to screenshots. Keep it small with find, within, interactive or maxLines; diff shows only changes. \
             Uids expire after navigation.",
            &[
                ("verbose", "Include every accessibility property."),
                (
                    "filePath",
                    "Write the snapshot to this file instead; its uids are not actionable.",
                ),
            ],
        ),
        "take_screenshot" => (
            "Screenshot the viewport, the full page, or one element.",
            &[
                ("uid", "Element uid; omit for the page."),
                (
                    "fullPage",
                    "Capture the whole scrollable page; not with uid.",
                ),
                ("quality", "JPEG or WebP quality, 0-100."),
                ("format", "Image format."),
                (
                    "filePath",
                    "Save the image to this file instead of returning it.",
                ),
            ],
        ),
        "evaluate_script" => (
            "Run a JavaScript function in the page and return its JSON-serializable result. \
             The cheapest way to read data: return only the fields you need.",
            &[
                (
                    "function",
                    "Function declaration, e.g. `() => document.title`, or `(el) => el.innerText` with args.",
                ),
                (
                    "args",
                    "Element uids from take_snapshot, passed to the function as elements.",
                ),
                (
                    "filePath",
                    "Save the result to this file instead of returning it.",
                ),
                (
                    "dialogAction",
                    "\"accept\" (default), \"dismiss\", or text to answer a prompt.",
                ),
                (
                    "waitForStableDom",
                    "Wait for the DOM to settle first (default true); pass false for read-only scripts.",
                ),
            ],
        ),
        "wait_for" => (
            "Wait until any of the texts appears on the page.",
            &[
                (
                    "text",
                    "Texts to wait for: a case-sensitive substring of the DOM text or an exact accessible name.",
                ),
                ("visible", "Match only visible text."),
            ],
        ),
        "navigate_page" => (
            "Load a URL in the page, or go back, forward or reload.",
            &[
                ("type", "Default url."),
                ("url", "URL to load."),
                (
                    "handleBeforeUnload",
                    "Accept (default) or dismiss beforeunload dialogs.",
                ),
                (
                    "initScript",
                    "Script to run before the page's own scripts on each new document.",
                ),
            ],
        ),
        "new_page" => (
            "Open a URL in a new page owned by this session. Navigate the current page instead unless you need several at once.",
            &[("url", "URL to load.")],
        ),
        "list_pages" => (
            "List this session's pages (p1, p2, ...) and mark the current one.",
            &[],
        ),
        "close_page" => (
            "Close one of this session's pages; defaults to the current page.",
            &[],
        ),
        "list_console_messages" => (
            "List the page's console messages since the last navigation.",
            &[
                PAGE_SIZE,
                PAGE_INDEX,
                ("types", "Only these message types; omit for all."),
                (
                    "includePreservedMessages",
                    "Include messages from the last 3 navigations.",
                ),
                (
                    "includeStackTraces",
                    "Include stack traces; makes the response larger.",
                ),
            ],
        ),
        "get_console_message" => (
            "Get one console message in full by msgid from list_console_messages.",
            &[("msgid", "msgid from list_console_messages.")],
        ),
        "list_network_requests" => (
            "List the page's network requests since the last navigation.",
            &[
                PAGE_SIZE,
                PAGE_INDEX,
                ("resourceTypes", "Only these resource types; omit for all."),
                (
                    "includePreservedRequests",
                    "Include requests from the last 3 navigations.",
                ),
            ],
        ),
        "get_network_request" => (
            "Get one request's headers and bodies by reqid from list_network_requests.",
            &[
                ("reqid", "reqid from list_network_requests."),
                (
                    "requestFilePath",
                    "Save the request body to this file instead of returning it.",
                ),
                (
                    "responseFilePath",
                    "Save the response body to this file instead of returning it.",
                ),
            ],
        ),
        "resize_page" => (
            "Resize the page's window to the given size.",
            &[
                ("width", "Width in CSS pixels."),
                ("height", "Height in CSS pixels."),
            ],
        ),
        "emulate" => (
            "Emulate device and media features. Each call replaces all previous settings except extraHttpHeaders.",
            &[
                ("colorScheme", "Color scheme; auto resets."),
                ("cpuThrottlingRate", "CPU slowdown factor; 1 disables."),
                ("forcedColors", "CSS forced-colors; auto resets."),
                ("networkConditions", "Network throttling; omit to disable."),
                ("prefersContrast", "CSS prefers-contrast; auto resets."),
                (
                    "prefersReducedMotion",
                    "CSS prefers-reduced-motion; auto resets.",
                ),
                ("userAgent", "User agent override; empty string clears."),
                (
                    "viewport",
                    "Viewport as widthxheightxdevicePixelRatio[,mobile][,touch][,landscape].",
                ),
                (
                    "extraHttpHeaders",
                    "JSON object of request headers, persisted across navigations. Pass an empty string to clear.",
                ),
                ("geolocation", "Latitude,longitude; omit to clear."),
            ],
        ),
        "performance_start_trace" => (
            "Start a performance trace to find load speed and Core Web Vitals (LCP, INP, CLS) issues. Navigate first if reload or autoStop is on.",
            &[
                (
                    "reload",
                    "Reload the page once tracing starts (default true).",
                ),
                ("autoStop", "Stop the trace automatically (default true)."),
                (
                    "ignoreCache",
                    "Bypass the HTTP cache on reload to measure a cold load.",
                ),
                (
                    "filePath",
                    "Also save the raw trace here, e.g. trace.json.gz.",
                ),
            ],
        ),
        "performance_stop_trace" => (
            "Stop the active performance trace.",
            &[(
                "filePath",
                "Also save the raw trace here, e.g. trace.json.gz.",
            )],
        ),
        "performance_analyze_insight" => (
            "Explain one insight from a trace result.",
            &[
                (
                    "insightSetId",
                    "Insight set id from the trace's \"Available insight sets\".",
                ),
                ("insightName", "Insight name, e.g. \"LCPBreakdown\"."),
            ],
        ),
        "take_heapsnapshot" => (
            "Save a heap snapshot to debug memory leaks.",
            &[("filePath", "Path of the .heapsnapshot file to write.")],
        ),
        _ => return Ok(()),
    };
    tool.description = Some(description.into());
    for &(key, text) in params {
        props
            .get_mut(key)
            .and_then(Value::as_object_mut)
            .with_context(|| format!("upstream {} is missing parameter {key}", tool.name))?
            .insert("description".into(), text.into());
    }
    Ok(())
}

pub fn check_schema(schema: &Value) -> Result<()> {
    let object = schema
        .as_object()
        .ok_or_else(|| anyhow!("schema must be an object"))?;
    for (key, value) in object {
        match key.as_str() {
            "type"
                if matches!(
                    value.as_str(),
                    Some("object" | "array" | "string" | "boolean" | "number" | "integer" | "null")
                ) => {}
            "description" | "title" | "$schema" if value.is_string() => {}
            "default" => {}
            "enum" if value.as_array().is_some_and(|values| !values.is_empty()) => {}
            "required"
                if value
                    .as_array()
                    .is_some_and(|values| values.iter().all(Value::is_string)) => {}
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum"
                if value.is_number() => {}
            "minLength" | "maxLength" | "minItems" | "maxItems" if value.as_u64().is_some() => {}
            "properties" => {
                for child in value
                    .as_object()
                    .ok_or_else(|| anyhow!("invalid properties"))?
                    .values()
                {
                    check_schema(child)?;
                }
            }
            "items" => check_schema(value)?,
            "additionalProperties" if value.is_boolean() => {}
            _ => bail!(
                "unsupported pinned tool schema constraint {key:?}; update the broker validator before upgrading the worker"
            ),
        }
    }
    Ok(())
}

pub fn validate(tool: &Tool, arguments: &Map<String, Value>) -> Result<()> {
    validate_value(
        &tool.input_schema,
        &Value::Object(arguments.clone()),
        "arguments",
    )
    .map_err(|error| anyhow!("{error}. {}", signature(tool)))
}

fn validate_value(schema: &Map<String, Value>, value: &Value, path: &str) -> Result<()> {
    if let Some(kind) = schema.get("type").and_then(Value::as_str) {
        let valid = match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "number" => value.is_number(),
            "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
            "null" => value.is_null(),
            _ => bail!("unsupported schema type {kind}"),
        };
        if !valid {
            bail!("{path} must be {kind}");
        }
    }
    if schema
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.contains(value))
    {
        bail!("{path} is outside the allowed enum");
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    bail!("{path}.{key} is required");
                }
            }
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (key, child) in object {
                let child_schema = properties
                    .get(key)
                    .ok_or_else(|| anyhow!("unknown field {path}.{key}"))?;
                validate_value(
                    child_schema.as_object().expect("catalog schema checked"),
                    child,
                    &format!("{path}.{key}"),
                )?;
            }
        } else if schema.get("additionalProperties") == Some(&Value::Bool(false))
            && !object.is_empty()
        {
            bail!("{path} accepts no fields");
        }
    }
    if let Some(array) = value.as_array() {
        for (key, too_small) in [("minItems", true), ("maxItems", false)] {
            if let Some(bound) = schema.get(key).and_then(Value::as_u64)
                && if too_small {
                    array.len() < bound as usize
                } else {
                    array.len() > bound as usize
                }
            {
                bail!("{path} violates {key}={bound}");
            }
        }
        if let Some(items) = schema.get("items") {
            for (index, item) in array.iter().enumerate() {
                validate_value(
                    items.as_object().expect("catalog schema checked"),
                    item,
                    &format!("{path}[{index}]"),
                )?;
            }
        }
    }
    if let Some(text) = value.as_str() {
        for (key, too_small) in [("minLength", true), ("maxLength", false)] {
            if let Some(bound) = schema.get(key).and_then(Value::as_u64)
                && if too_small {
                    text.chars().count() < bound as usize
                } else {
                    text.chars().count() > bound as usize
                }
            {
                bail!("{path} violates {key}={bound}");
            }
        }
    }
    if let Some(number) = value.as_f64() {
        for (key, valid) in [
            (
                "minimum",
                schema
                    .get("minimum")
                    .and_then(Value::as_f64)
                    .is_none_or(|n| number >= n),
            ),
            (
                "maximum",
                schema
                    .get("maximum")
                    .and_then(Value::as_f64)
                    .is_none_or(|n| number <= n),
            ),
            (
                "exclusiveMinimum",
                schema
                    .get("exclusiveMinimum")
                    .and_then(Value::as_f64)
                    .is_none_or(|n| number > n),
            ),
            (
                "exclusiveMaximum",
                schema
                    .get("exclusiveMaximum")
                    .and_then(Value::as_f64)
                    .is_none_or(|n| number < n),
            ),
        ] {
            if !valid {
                bail!("{path} violates {key}");
            }
        }
    }
    Ok(())
}

pub fn signature(tool: &Tool) -> String {
    let required = tool.input_schema.get("required").and_then(Value::as_array);
    let args = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, schema)| {
            let mark = if required
                .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(name)))
            {
                ""
            } else {
                "?"
            };
            let kind = schema.get("enum").map(Value::to_string).unwrap_or_else(|| {
                schema
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("value")
                    .into()
            });
            format!("{name}{mark}: {kind}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("{}({args})", tool.name)
}

pub fn help(tool: &Tool) -> String {
    fn compact(value: &mut Value) {
        if let Some(object) = value.as_object_mut() {
            for key in ["$schema", "title"] {
                object.remove(key);
            }
            for child in object.values_mut() {
                compact(child);
            }
        } else if let Some(array) = value.as_array_mut() {
            for child in array {
                compact(child);
            }
        }
    }
    let mut schema = Value::Object((*tool.input_schema).clone());
    compact(&mut schema);
    format!(
        "{}\n{}\n{schema}",
        signature(tool),
        tool.description.as_deref().unwrap_or_default(),
    )
}

pub fn batch_steps(
    arguments: &Map<String, Value>,
    tools: &[Tool],
) -> Result<Vec<(String, Map<String, Value>)>> {
    let steps = arguments
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("batch steps must be an array"))?;
    if steps.is_empty() || steps.len() > 8 {
        bail!("batch requires 1..8 steps");
    }
    let mut planned = Vec::with_capacity(steps.len());
    for (index, step) in steps.iter().enumerate() {
        let name = step
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("step {} has no action", index + 1))?;
        if !matches!(
            name,
            "navigate_page"
                | "click"
                | "hover"
                | "fill"
                | "fill_form"
                | "press_key"
                | "type_text"
                | "drag"
                | "wait_for"
                | "take_snapshot"
                | "evaluate_script"
                | "list_pages"
                | "list_network_requests"
                | "get_network_request"
                | "list_console_messages"
                | "get_console_message"
        ) {
            bail!("action {name} is not allowed in a batch");
        }
        let empty = Map::new();
        let args = match step.get("arguments") {
            None => &empty,
            Some(Value::Object(args)) => args,
            _ => bail!("step arguments must be an object"),
        };
        if index + 1 < steps.len()
            && (matches!(name, "take_snapshot" | "wait_for")
                || args.get("includeSnapshot") == Some(&Value::Bool(true)))
        {
            bail!(
                "only the final batch step may produce a snapshot; use refs from an earlier visible snapshot"
            );
        }
        let tool = tools
            .iter()
            .find(|tool| tool.name == name)
            .ok_or_else(|| anyhow!("unknown batch action {name}"))?;
        validate(tool, args)?;
        planned.push((name.to_owned(), args.clone()));
    }
    Ok(planned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Fixture {
        version: String,
        tools: Vec<Tool>,
    }

    fn fixture() -> Fixture {
        serde_json::from_str(include_str!("../tests/fixtures/chrome-devtools-mcp.json")).unwrap()
    }

    #[test]
    fn schema_fixture_matches_pinned_devtools() {
        assert_eq!(
            format!("chrome-devtools-mcp@{}", fixture().version),
            crate::DEVTOOLS_PACKAGE,
            "run `bun scripts/refresh-devtools-fixture.ts` after changing DEVTOOLS_PACKAGE"
        );
    }

    fn catalog() -> Vec<Tool> {
        let mut tools = fixture().tools;
        tools.retain(|tool| expose_upstream(&tool.name, false));
        for tool in &mut tools {
            let mut schema = (*tool.input_schema).clone();
            let scoped = crate::remove_schema_property(&mut schema, "pageId");
            tool.input_schema = Arc::new(schema);
            extend(tool, scoped).unwrap();
        }
        tools.extend(builtins(false));
        tools
    }

    #[test]
    fn context_budgets_and_pinned_schema_dialect() {
        let tools = catalog();
        let initial = serde_json::to_vec(&crate::broker::compact_tools())
            .unwrap()
            .len();
        let action_names = tools
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect::<Vec<_>>()
            .join(", ")
            .len();
        let (maximum, longest) = tools
            .iter()
            .map(|tool| (help(tool).len(), tool.name.as_ref()))
            .max()
            .unwrap();
        println!(
            "context bytes: initial={initial}, names={action_names}, largest action help={maximum}, full direct={}",
            serde_json::to_vec(&tools).unwrap().len()
        );
        assert_eq!(crate::broker::compact_tools().len(), 2);
        assert!(initial <= 1800, "initial context grew: {initial}");
        assert!(action_names <= 1200);
        assert!(maximum <= 2400, "{longest} action help grew: {maximum}");
        // Agents read the whole catalog when they search it; keep it lean.
        // Hosts don't show annotations to the model, so they are not counted.
        let shown: Vec<Tool> = tools
            .iter()
            .cloned()
            .map(|mut tool| {
                tool.annotations = None;
                tool
            })
            .collect();
        let full = serde_json::to_vec(&shown).unwrap().len();
        assert!(full <= 22_000, "full direct catalog grew: {full}");
        assert!(include_str!("../skills/browser-automation/SKILL.md").len() <= 4000);
        let evaluate = tools
            .iter()
            .find(|tool| tool.name == "evaluate_script")
            .unwrap();
        assert!(validate(evaluate, &Map::new()).is_err());
        assert!(!expose_upstream("unreviewed_tool", true));
        assert!(!expose_upstream("screencast_start", false));
        let resize = tools
            .iter()
            .find(|tool| tool.name == "resize_page")
            .unwrap();
        assert!(
            validate(
                resize,
                json!({"width":800.0,"height":600}).as_object().unwrap()
            )
            .is_ok()
        );
        assert!(
            validate(
                resize,
                json!({"width":800.5,"height":600}).as_object().unwrap()
            )
            .is_err()
        );
        let upload = tools
            .iter()
            .find(|tool| tool.name == "upload_file")
            .unwrap();
        assert!(
            validate(
                upload,
                json!({"uid":"1_2","filePath":"a.txt"}).as_object().unwrap()
            )
            .is_ok()
        );
    }

    #[test]
    fn validates_before_effects_and_rejects_new_constraints() {
        let tools = catalog();
        let fill = tools.iter().find(|tool| tool.name == "fill").unwrap();
        assert!(
            validate(
                fill,
                json!({"uid":"v1:1_2","value":"hello","typo":true})
                    .as_object()
                    .unwrap()
            )
            .unwrap_err()
            .to_string()
            .contains("typo")
        );
        assert!(validate(fill, json!({"uid":1,"value":"hello"}).as_object().unwrap()).is_err());
        assert!(check_schema(&json!({"type":"string","pattern":".*"})).is_err());
        assert!(check_schema(&json!({"type":["string","null"]})).is_err());
        assert!(check_schema(&json!({"type":"string","maxLength":"10"})).is_err());
        let invalid = json!({"steps":[{"action":"click","arguments":{"uid":"v1:1_2"}},{"action":"fill","arguments":{"uid":"v1:1_3"}}]});
        assert!(batch_steps(invalid.as_object().unwrap(), &tools).is_err());
        let intermediate = json!({"steps":[{"action":"take_snapshot"},{"action":"click","arguments":{"uid":"v1:1_2"}}]});
        assert!(batch_steps(intermediate.as_object().unwrap(), &tools).is_err());
        assert!(
            batch_steps(
                json!({"steps":[{"action":"batch","arguments":{}}]})
                    .as_object()
                    .unwrap(),
                &tools
            )
            .is_err()
        );
    }
}
