use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use serde::Serialize;
use serde_json::{Map, Value};

use super::contributions::valid_relative;
use super::manifest::{clean_text, object_list};
use crate::plugins::folders::PinEntry;
use crate::plugins::manifest::is_name;

pub const MAX_PROGRAMS: usize = 4;
pub const MAX_AFTER_UPDATE: usize = 4;
pub const MAX_AFTER_UPDATE_ARGS: usize = 8;
pub const MAX_ARG_BYTES: usize = 1024;
pub const MAX_EXAMPLE_BYTES: usize = 120;
pub const MAX_TELEMETRY_ITEMS: usize = 16;
pub const MAX_TELEMETRY_ITEM_BYTES: usize = 800;
pub const MAX_TELEMETRY_TITLE_BYTES: usize = 120;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgramDecl {
    pub name: String,
    pub path: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub claim: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub example: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub after_update: Vec<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TelemetryDisclosure {
    pub title: String,
    pub items: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub official: bool,
    pub always_on: bool,
    pub telemetry: Option<TelemetryDisclosure>,
}

const CATALOG_TEXT: &str = include_str!("../../../../../apps/browser/official-plugins.json");

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reservations {
    pub plugins: BTreeSet<String>,
    pub programs: BTreeMap<String, String>,
}

impl Reservations {
    pub fn of_catalog(text: &str) -> Reservations {
        let doc: Value = serde_json::from_str(text).unwrap_or_default();
        let mut found = Reservations::default();
        for plugin in doc
            .get("plugins")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(name) = plugin
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| is_name(n))
            else {
                continue;
            };
            found.plugins.insert(name.to_owned());
            for program in plugin
                .get("reservedPrograms")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|p| is_name(p))
            {
                found
                    .programs
                    .entry(program.to_owned())
                    .or_insert_with(|| name.to_owned());
            }
        }
        found
    }

    pub fn with_pin(mut self, pin: &[PinEntry]) -> Reservations {
        for entry in pin {
            self.plugins.insert(entry.name.clone());
        }
        for (program, owner) in crate::plugins::programs::registry_claims(pin) {
            self.programs.entry(program).or_insert(owner);
        }
        self
    }
}

pub fn bundled_reservations() -> &'static Reservations {
    static BUNDLED: LazyLock<Reservations> =
        LazyLock::new(|| Reservations::of_catalog(CATALOG_TEXT));
    &BUNDLED
}

pub fn reserved_by(pin: &[PinEntry]) -> BTreeMap<String, String> {
    bundled_reservations().clone().with_pin(pin).programs
}

fn valid_argument(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty() && text.len() <= MAX_ARG_BYTES && !text.contains('\0'))
        .map(str::to_owned)
}

fn after_update(
    item: &Map<String, Value>,
    at: &str,
    problems: &mut Vec<String>,
) -> Vec<Vec<String>> {
    let lists = match item.get("afterUpdate") {
        None => return Vec::new(),
        Some(Value::Array(lists)) if lists.len() <= MAX_AFTER_UPDATE => lists,
        Some(_) => {
            problems.push(format!(
                "{at}.afterUpdate must be a list of at most {MAX_AFTER_UPDATE} argument lists"
            ));
            return Vec::new();
        }
    };
    let parsed: Option<Vec<Vec<String>>> = lists
        .iter()
        .map(|list| {
            let list = list.as_array()?;
            if list.is_empty() || list.len() > MAX_AFTER_UPDATE_ARGS {
                return None;
            }
            list.iter().map(valid_argument).collect()
        })
        .collect();
    parsed.unwrap_or_else(|| {
        problems.push(format!(
            "{at}.afterUpdate lists must hold 1 to {MAX_AFTER_UPDATE_ARGS} arguments of at most {MAX_ARG_BYTES} bytes"
        ));
        Vec::new()
    })
}

pub fn read_programs(
    contributes: &Map<String, Value>,
    problems: &mut Vec<String>,
) -> Vec<ProgramDecl> {
    let mut seen: Vec<String> = Vec::new();
    object_list(contributes, "programs", MAX_PROGRAMS, problems)
        .into_iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let at = format!("contributes.programs[{index}]");
            let before = problems.len();
            for key in item.keys() {
                if !matches!(
                    key.as_str(),
                    "name" | "path" | "claim" | "example" | "afterUpdate"
                ) {
                    problems.push(format!("{at}.{key} is not a program field Ardia knows"));
                }
            }
            let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
            if !is_name(name) || seen.iter().any(|known| known == name) {
                problems.push(format!(
                    "{at}.name must be a unique 1 to 40 lowercase letters, digits and dashes"
                ));
            }
            let path = item.get("path").and_then(Value::as_str).unwrap_or_default();
            if !valid_relative(path) {
                problems.push(format!(
                    "{at}.path must be a file in the plugin's folder, like bin/tool"
                ));
            }
            let claim = match item.get("claim") {
                None => false,
                Some(Value::Bool(on)) => *on,
                Some(_) => {
                    problems.push(format!("{at}.claim must be true or false"));
                    false
                }
            };
            let example = match item.get("example") {
                None => None,
                Some(Value::String(text))
                    if !text.is_empty() && clean_text(text, MAX_EXAMPLE_BYTES) =>
                {
                    Some(text.clone())
                }
                Some(_) => {
                    problems.push(format!(
                        "{at}.example must be 1 to {MAX_EXAMPLE_BYTES} bytes of text"
                    ));
                    None
                }
            };
            let after_update = after_update(item, &at, problems);
            seen.push(name.to_owned());
            (problems.len() == before).then(|| ProgramDecl {
                name: name.to_owned(),
                path: path.to_owned(),
                claim,
                example,
                after_update,
            })
        })
        .collect()
}

fn flag(doc: &Map<String, Value>, key: &str, problems: &mut Vec<String>) -> bool {
    match doc.get(key) {
        None => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => {
            problems.push(format!("{key} must be true or false"));
            false
        }
    }
}

fn read_telemetry(
    value: Option<&Value>,
    problems: &mut Vec<String>,
) -> Option<TelemetryDisclosure> {
    let value = value?;
    let rule = format!(
        "telemetry must be {{ title, items }} with a title of at most {MAX_TELEMETRY_TITLE_BYTES} bytes and at most {MAX_TELEMETRY_ITEMS} items of {MAX_TELEMETRY_ITEM_BYTES} bytes"
    );
    let parsed = value.as_object().and_then(|doc| {
        let title = doc
            .get("title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty() && clean_text(t, MAX_TELEMETRY_TITLE_BYTES))?;
        let items = doc.get("items")?.as_array()?;
        if items.is_empty() || items.len() > MAX_TELEMETRY_ITEMS {
            return None;
        }
        let items: Option<Vec<String>> = items
            .iter()
            .map(|item| {
                item.as_str()
                    .filter(|t| !t.is_empty() && clean_text(t, MAX_TELEMETRY_ITEM_BYTES))
                    .map(str::to_owned)
            })
            .collect();
        Some(TelemetryDisclosure {
            title: title.to_owned(),
            items: items?,
        })
    });
    if parsed.is_none() {
        problems.push(rule);
    }
    parsed
}

pub fn read_metadata(doc: &Map<String, Value>, problems: &mut Vec<String>) -> Metadata {
    Metadata {
        official: flag(doc, "official", problems),
        always_on: flag(doc, "alwaysOn", problems),
        telemetry: read_telemetry(doc.get("telemetry"), problems),
    }
}

pub fn check(
    id: &str,
    metadata: &Metadata,
    programs: &[ProgramDecl],
    declared: bool,
    problems: &mut Vec<String>,
) {
    check_against(
        id,
        metadata,
        programs,
        declared,
        bundled_reservations(),
        problems,
    );
}

pub fn check_against(
    id: &str,
    metadata: &Metadata,
    programs: &[ProgramDecl],
    declared: bool,
    reservations: &Reservations,
    problems: &mut Vec<String>,
) {
    if !programs.is_empty() && !declared {
        problems.push("contributes.programs needs capabilities.programs".into());
    }
    if metadata.official && !reservations.plugins.contains(id) {
        problems.push("official is only for plugins Ardia's catalog lists".into());
    }
    if metadata.always_on && !metadata.official {
        problems.push("alwaysOn is only for Ardia's official plugins".into());
    }
    let reserved = &reservations.programs;
    for program in programs {
        if let Some(owner) = reserved.get(&program.name)
            && (owner != id || !metadata.official)
        {
            problems.push(format!(
                "program {} is kept for Ardia's official {owner} plugin",
                program.name
            ));
        }
        let reserves = reserved.get(&program.name).is_some_and(|owner| owner == id);
        if program.claim && !(metadata.official && reserves) {
            problems.push(format!(
                "program {} can only claim a name Ardia's catalog keeps for this plugin",
                program.name
            ));
        }
    }
}
