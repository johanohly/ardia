use serde::Serialize;
use serde_json::{Map, Value};

use super::contributions;
use super::manifest::{MAX_DETAIL_BYTES, MAX_DETAILS, clean_text};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub process: Option<Vec<String>>,
    pub fs: Option<Vec<String>>,
    pub net: Option<Vec<String>>,
    pub tabs: bool,
    pub browser: bool,
    pub cdp: bool,
    pub secrets: bool,
    pub clipboard: bool,
    pub worker: bool,
    pub shortcuts: bool,
    pub chrome: bool,
    pub ui_overrides: bool,
    pub window_root: bool,
    pub tab_viewport: bool,
    pub webview: Vec<String>,
    pub private_windows: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub extensions: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scripts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub programs: bool,
}

fn details(value: &Value, key: &str, problems: &mut Vec<String>) -> Option<Vec<String>> {
    match value {
        Value::Bool(false) | Value::Null => None,
        Value::Bool(true) => Some(Vec::new()),
        Value::Array(items) => {
            if items.len() > MAX_DETAILS {
                problems.push(format!(
                    "capabilities.{key} lists at most {MAX_DETAILS} items"
                ));
                return None;
            }
            let mut found = Vec::new();
            for item in items {
                match item.as_str() {
                    Some(text) if !text.is_empty() && clean_text(text, MAX_DETAIL_BYTES) => {
                        found.push(text.to_owned())
                    }
                    _ => {
                        problems.push(format!(
                            "capabilities.{key} items must be short text with no control characters"
                        ));
                        return None;
                    }
                }
            }
            Some(found)
        }
        _ => {
            problems.push(format!(
                "capabilities.{key} must be true, false or a list of what it uses"
            ));
            None
        }
    }
}

fn flag(caps: &Map<String, Value>, key: &str, problems: &mut Vec<String>) -> bool {
    match caps.get(key) {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => {
            problems.push(format!("capabilities.{key} must be true or false"));
            false
        }
    }
}

pub(super) fn read_capabilities(value: Option<&Value>, problems: &mut Vec<String>) -> Capabilities {
    let Some(value) = value else {
        return Capabilities::default();
    };
    let Some(caps) = value.as_object() else {
        problems.push("capabilities must be an object".into());
        return Capabilities::default();
    };
    const KNOWN: &[&str] = &[
        "process",
        "fs",
        "net",
        "tabs",
        "browser",
        "cdp",
        "storage",
        "theme",
        "secrets",
        "clipboard",
        "worker",
        "shortcuts",
        "chrome",
        "uiOverrides",
        "windowRoot",
        "tabViewport",
        "webview",
        "privateWindows",
        "extensions",
        "scripts",
        "programs",
    ];
    for key in caps.keys() {
        if !KNOWN.contains(&key.as_str()) {
            problems.push(format!(
                "capabilities.{key} is not a capability Ardia knows"
            ));
        }
    }
    let webview = match caps.get("webview") {
        None => Vec::new(),
        Some(value) => details(value, "webview", problems)
            .unwrap_or_default()
            .into_iter()
            .filter(|origin| {
                let valid = ardia_ui::shell_widgets::valid_origin_pattern(origin);
                if !valid {
                    problems.push(format!(
                        "capabilities.webview: {origin:?} must be an http(s) origin like https://example.com or https://*.example.com"
                    ));
                }
                valid
            })
            .collect(),
    };
    Capabilities {
        process: caps
            .get("process")
            .and_then(|value| details(value, "process", problems)),
        fs: caps
            .get("fs")
            .and_then(|value| details(value, "fs", problems)),
        net: caps
            .get("net")
            .and_then(|value| details(value, "net", problems)),
        tabs: flag(caps, "tabs", problems),
        browser: flag(caps, "browser", problems),
        cdp: flag(caps, "cdp", problems),
        secrets: flag(caps, "secrets", problems),
        clipboard: flag(caps, "clipboard", problems),
        worker: flag(caps, "worker", problems),
        shortcuts: flag(caps, "shortcuts", problems),
        chrome: flag(caps, "chrome", problems),
        ui_overrides: flag(caps, "uiOverrides", problems),
        window_root: flag(caps, "windowRoot", problems),
        tab_viewport: flag(caps, "tabViewport", problems),
        webview,
        private_windows: flag(caps, "privateWindows", problems),
        extensions: flag(caps, "extensions", problems),
        programs: flag(caps, "programs", problems),
        scripts: caps
            .get("scripts")
            .and_then(|value| details(value, "scripts", problems))
            .map(|patterns| {
                patterns
                    .into_iter()
                    .filter(|pattern| {
                        let valid = contributions::valid_match(pattern);
                        if !valid {
                            problems.push(format!(
                                "capabilities.scripts: {pattern:?} must be an http(s) match pattern like https://*.example.com/*"
                            ));
                        }
                        valid
                    })
                    .collect()
            }),
    }
}

pub const PROGRAMS_DISCLOSURE: &str =
    "so terminals, scripts and agents can run it even while Ardia is closed";

pub fn programs_disclosure(programs: &[super::program_decls::ProgramDecl]) -> Option<String> {
    let names: Vec<&str> = programs
        .iter()
        .map(|program| program.name.as_str())
        .collect();
    match names.as_slice() {
        [] => None,
        [one] => Some(format!(
            "Puts the {one} command on your PATH {PROGRAMS_DISCLOSURE}"
        )),
        many => Some(format!(
            "Puts the {} commands on your PATH {PROGRAMS_DISCLOSURE}",
            many.join(", ")
        )),
    }
}
