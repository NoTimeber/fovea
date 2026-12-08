//! Versioned, human-readable JSON encoding of perspective rule trees
//! (`perspectives.filter_rules_json`).
//!
//! # Document (version 1)
//!
//! ```json
//! {"version":1,"rule":{"kind":"all","rules":[
//!   {"kind":"status","is":"available"},
//!   {"kind":"any","rules":[
//!     {"kind":"date","field":"due","match":"overdue"},
//!     {"kind":"date","field":"due","match":"today"},
//!     {"kind":"flagged","is":true}]},
//!   {"kind":"estimate","match":"at_most","minutes":30}]}}
//! ```
//!
//! The top level holds exactly `version` (a positive integer; only `1` exists) and `rule`.
//! Every rule node is an object whose `kind` selects the node type:
//!
//! | `kind` | Other fields |
//! | --- | --- |
//! | `all`, `any` | `rules`: array of nodes (may be empty) |
//! | `not` | `rule`: one node |
//! | `status` | `is`: `available` \| `next_action` \| `blocked` \| `remaining` \| `completed` \| `dropped` |
//! | `tags` | `match`: `any_of` \| `all_of` \| `none_of` with `tag_ids` (array of UUID strings), or `untagged` |
//! | `project` | `match`: `any_of` with `project_ids` (array of UUID strings), or `inbox` |
//! | `flagged` | `is`: boolean |
//! | `estimate` | `match`: `at_most` / `at_least` with `minutes`; `between` with `min` and `max`; or `missing` |
//! | `date` | `field`: `due` \| `planned` \| `defer` \| `completed` \| `created` \| `modified`; `match`: `exists`, `missing`, `today`, `overdue`, `due_soon`; `before` / `on` / `after` with `date`; `between` with `start` and `end`; `next_days` / `last_days` with `days` |
//!
//! Dates are strict `YYYY-MM-DD`; counts are non-negative JSON integers.
//!
//! # Strictness
//!
//! Parsing never guesses. An empty string, invalid JSON, a missing or unsupported `version`,
//! an unknown `kind` / `match` / `field` / `is` value, a missing field, an unexpected extra
//! field, a wrong JSON type, a malformed UUID or date, an out-of-range number, or a tree deeper
//! than [`MAX_PERSPECTIVE_RULE_DEPTH`](super::MAX_PERSPECTIVE_RULE_DEPTH) is a
//! [`CoreError::Validation`] whose message names the JSON path of the offending value (for
//! example `$.rule.rules[2].days`). Silently dropping an unknown condition would widen the
//! filter behind the user's back, which is worse than refusing to open the perspective.
//!
//! Serialization writes keys in the fixed order shown above (`kind` first) regardless of how
//! `serde_json` orders maps, so stored rules stay readable and byte-stable.

use std::str::FromStr;

use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::rule::{
    DateCondition, EstimateCondition, MAX_PERSPECTIVE_RULE_DEPTH, PerspectiveRule,
    ProjectCondition, ROOT_PATH, StatusCondition, TagCondition, TaskDateField, depth_error,
    format_date, parse_ymd, rule_error, validate_leaf,
};
use crate::error::{CoreError, CoreResult};

/// Version of the `filter_rules_json` document written by [`PerspectiveRule::to_json_string`].
pub const PERSPECTIVE_RULES_VERSION: u32 = 1;

type JsonObject = Map<String, Value>;

#[derive(Serialize)]
struct Document<'a> {
    version: u32,
    rule: &'a PerspectiveRule,
}

impl PerspectiveRule {
    /// Validates the tree and serializes it as a versioned JSON document for
    /// `perspectives.filter_rules_json`.
    pub fn to_json_string(&self) -> CoreResult<String> {
        self.validate()?;
        Ok(serde_json::to_string(&Document {
            version: PERSPECTIVE_RULES_VERSION,
            rule: self,
        })?)
    }

    /// Strictly parses and validates a `perspectives.filter_rules_json` document.
    pub fn from_json_str(raw: &str) -> CoreResult<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Validation(
                "perspective filter rules JSON must not be empty".to_string(),
            ));
        }
        let value: Value = serde_json::from_str(trimmed).map_err(|err| {
            CoreError::Validation(format!(
                "perspective filter rules are not valid JSON: {err}"
            ))
        })?;
        let document = expect_object(&value, "$", "perspective rules document")?;
        check_fields(
            document,
            &["version", "rule"],
            "$",
            "perspective rules document",
        )?;

        let version_value = required(document, "version", "$")?;
        let version = version_value.as_u64().ok_or_else(|| {
            rule_error(
                "$.version",
                format!(
                    "expected a positive integer, found {}",
                    json_type(version_value)
                ),
            )
        })?;
        if version != u64::from(PERSPECTIVE_RULES_VERSION) {
            return Err(rule_error(
                "$.version",
                format!(
                    "unsupported perspective rules version {version}; \
                     this build understands version {PERSPECTIVE_RULES_VERSION}"
                ),
            ));
        }

        parse_node(required(document, "rule", "$")?, ROOT_PATH, 1)
    }
}

fn parse_node(value: &Value, path: &str, depth: usize) -> CoreResult<PerspectiveRule> {
    if depth > MAX_PERSPECTIVE_RULE_DEPTH {
        return Err(depth_error(path));
    }
    let node = expect_object(value, path, "rule")?;
    let kind = required_str(node, "kind", path)?;
    let rule = match kind {
        "all" | "any" => {
            check_fields(node, &["kind", "rules"], path, "group")?;
            let rules_path = format!("{path}.rules");
            let items = required(node, "rules", path)?
                .as_array()
                .ok_or_else(|| rule_error(&rules_path, "'rules' must be an array"))?;
            let children = items
                .iter()
                .enumerate()
                .map(|(index, child)| {
                    parse_node(child, &format!("{rules_path}[{index}]"), depth + 1)
                })
                .collect::<CoreResult<Vec<_>>>()?;
            if kind == "all" {
                PerspectiveRule::All(children)
            } else {
                PerspectiveRule::Any(children)
            }
        }
        "not" => {
            check_fields(node, &["kind", "rule"], path, "not")?;
            let child = required(node, "rule", path)?;
            PerspectiveRule::Not(Box::new(parse_node(
                child,
                &format!("{path}.rule"),
                depth + 1,
            )?))
        }
        "status" => {
            check_fields(node, &["kind", "is"], path, "status condition")?;
            PerspectiveRule::Status(parse_named::<StatusCondition>(node, "is", path)?)
        }
        "flagged" => {
            check_fields(node, &["kind", "is"], path, "flagged condition")?;
            PerspectiveRule::Flagged(required_bool(node, "is", path)?)
        }
        "tags" => PerspectiveRule::Tags(parse_tags(node, path)?),
        "project" => PerspectiveRule::Project(parse_project(node, path)?),
        "estimate" => PerspectiveRule::Estimate(parse_estimate(node, path)?),
        "date" => parse_date(node, path)?,
        other => {
            return Err(rule_error(
                path,
                format!(
                    "unknown condition kind '{other}'; expected one of: \
                     all, any, not, status, tags, project, flagged, estimate, date"
                ),
            ));
        }
    };
    validate_leaf(&rule, path)?;
    Ok(rule)
}

fn parse_tags(node: &JsonObject, path: &str) -> CoreResult<TagCondition> {
    let what = "tags condition";
    match required_str(node, "match", path)? {
        "untagged" => {
            check_fields(node, &["kind", "match"], path, what)?;
            Ok(TagCondition::Untagged)
        }
        matcher @ ("any_of" | "all_of" | "none_of") => {
            check_fields(node, &["kind", "match", "tag_ids"], path, what)?;
            let ids = required_uuid_list(node, "tag_ids", path)?;
            Ok(match matcher {
                "any_of" => TagCondition::AnyOf(ids),
                "all_of" => TagCondition::AllOf(ids),
                _ => TagCondition::NoneOf(ids),
            })
        }
        other => Err(unknown_match(
            path,
            what,
            other,
            "any_of, all_of, none_of, untagged",
        )),
    }
}

fn parse_project(node: &JsonObject, path: &str) -> CoreResult<ProjectCondition> {
    let what = "project condition";
    match required_str(node, "match", path)? {
        "inbox" => {
            check_fields(node, &["kind", "match"], path, what)?;
            Ok(ProjectCondition::Inbox)
        }
        "any_of" => {
            check_fields(node, &["kind", "match", "project_ids"], path, what)?;
            Ok(ProjectCondition::AnyOf(required_uuid_list(
                node,
                "project_ids",
                path,
            )?))
        }
        other => Err(unknown_match(path, what, other, "any_of, inbox")),
    }
}

fn parse_estimate(node: &JsonObject, path: &str) -> CoreResult<EstimateCondition> {
    let what = "estimate condition";
    match required_str(node, "match", path)? {
        "missing" => {
            check_fields(node, &["kind", "match"], path, what)?;
            Ok(EstimateCondition::Missing)
        }
        "at_most" => {
            check_fields(node, &["kind", "match", "minutes"], path, what)?;
            Ok(EstimateCondition::AtMost(required_u32(
                node, "minutes", path,
            )?))
        }
        "at_least" => {
            check_fields(node, &["kind", "match", "minutes"], path, what)?;
            Ok(EstimateCondition::AtLeast(required_u32(
                node, "minutes", path,
            )?))
        }
        "between" => {
            check_fields(node, &["kind", "match", "min", "max"], path, what)?;
            Ok(EstimateCondition::Between {
                min: required_u32(node, "min", path)?,
                max: required_u32(node, "max", path)?,
            })
        }
        other => Err(unknown_match(
            path,
            what,
            other,
            "at_most, at_least, between, missing",
        )),
    }
}

fn parse_date(node: &JsonObject, path: &str) -> CoreResult<PerspectiveRule> {
    let what = "date condition";
    let field = parse_named::<TaskDateField>(node, "field", path)?;
    let simple = ["kind", "field", "match"];
    let condition = match required_str(node, "match", path)? {
        "exists" => checked(node, &simple, path, DateCondition::Exists)?,
        "missing" => checked(node, &simple, path, DateCondition::Missing)?,
        "today" => checked(node, &simple, path, DateCondition::Today)?,
        "overdue" => checked(node, &simple, path, DateCondition::Overdue)?,
        "due_soon" => checked(node, &simple, path, DateCondition::DueSoon)?,
        matcher @ ("before" | "on" | "after") => {
            check_fields(node, &["kind", "field", "match", "date"], path, what)?;
            let date = required_date(node, "date", path)?;
            match matcher {
                "before" => DateCondition::Before(date),
                "on" => DateCondition::On(date),
                _ => DateCondition::After(date),
            }
        }
        "between" => {
            check_fields(
                node,
                &["kind", "field", "match", "start", "end"],
                path,
                what,
            )?;
            DateCondition::Between {
                start: required_date(node, "start", path)?,
                end: required_date(node, "end", path)?,
            }
        }
        matcher @ ("next_days" | "last_days") => {
            check_fields(node, &["kind", "field", "match", "days"], path, what)?;
            let days = required_u32(node, "days", path)?;
            if matcher == "next_days" {
                DateCondition::NextDays(days)
            } else {
                DateCondition::LastDays(days)
            }
        }
        other => {
            return Err(unknown_match(
                path,
                what,
                other,
                "exists, missing, before, on, after, between, today, next_days, last_days, \
                 overdue, due_soon",
            ));
        }
    };
    Ok(PerspectiveRule::Date { field, condition })
}

fn checked(
    node: &JsonObject,
    allowed: &[&str],
    path: &str,
    condition: DateCondition,
) -> CoreResult<DateCondition> {
    check_fields(node, allowed, path, "date condition")?;
    Ok(condition)
}

fn unknown_match(path: &str, what: &str, found: &str, expected: &str) -> CoreError {
    rule_error(
        &format!("{path}.match"),
        format!("unknown {what} match '{found}'; expected one of: {expected}"),
    )
}

fn expect_object<'v>(value: &'v Value, path: &str, what: &str) -> CoreResult<&'v JsonObject> {
    value.as_object().ok_or_else(|| {
        rule_error(
            path,
            format!("expected {what} object, found {}", json_type(value)),
        )
    })
}

fn check_fields(node: &JsonObject, allowed: &[&str], path: &str, what: &str) -> CoreResult<()> {
    match node.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(unknown) => Err(rule_error(
            path,
            format!(
                "unknown field '{unknown}' in {what}; allowed fields: {}",
                allowed.join(", ")
            ),
        )),
        None => Ok(()),
    }
}

fn required<'v>(node: &'v JsonObject, key: &str, path: &str) -> CoreResult<&'v Value> {
    node.get(key)
        .ok_or_else(|| rule_error(path, format!("missing required field '{key}'")))
}

fn required_str<'v>(node: &'v JsonObject, key: &str, path: &str) -> CoreResult<&'v str> {
    let value = required(node, key, path)?;
    value.as_str().ok_or_else(|| {
        rule_error(
            &format!("{path}.{key}"),
            format!("'{key}' must be a string, found {}", json_type(value)),
        )
    })
}

fn required_bool(node: &JsonObject, key: &str, path: &str) -> CoreResult<bool> {
    let value = required(node, key, path)?;
    value.as_bool().ok_or_else(|| {
        rule_error(
            &format!("{path}.{key}"),
            format!("'{key}' must be a boolean, found {}", json_type(value)),
        )
    })
}

fn required_u32(node: &JsonObject, key: &str, path: &str) -> CoreResult<u32> {
    let value = required(node, key, path)?;
    let field_path = format!("{path}.{key}");
    let number = value.as_u64().ok_or_else(|| {
        rule_error(
            &field_path,
            format!(
                "'{key}' must be a non-negative integer, found {}",
                json_type(value)
            ),
        )
    })?;
    u32::try_from(number).map_err(|_| {
        rule_error(
            &field_path,
            format!("'{key}' value {number} is out of range (max {})", u32::MAX),
        )
    })
}

fn required_date(node: &JsonObject, key: &str, path: &str) -> CoreResult<chrono::NaiveDate> {
    let raw = required_str(node, key, path)?;
    parse_ymd(raw).ok_or_else(|| {
        rule_error(
            &format!("{path}.{key}"),
            format!("'{raw}' is not a valid calendar date in YYYY-MM-DD format"),
        )
    })
}

fn required_uuid_list(node: &JsonObject, key: &str, path: &str) -> CoreResult<Vec<Uuid>> {
    let value = required(node, key, path)?;
    let list_path = format!("{path}.{key}");
    let items = value.as_array().ok_or_else(|| {
        rule_error(
            &list_path,
            format!(
                "'{key}' must be an array of UUID strings, found {}",
                json_type(value)
            ),
        )
    })?;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let item_path = format!("{list_path}[{index}]");
            let raw = item.as_str().ok_or_else(|| {
                rule_error(
                    &item_path,
                    format!("expected a UUID string, found {}", json_type(item)),
                )
            })?;
            Uuid::parse_str(raw)
                .map_err(|err| rule_error(&item_path, format!("invalid UUID '{raw}': {err}")))
        })
        .collect()
}

/// Parses a snake_case enum value (status, date field) from a string field.
fn parse_named<T: FromStr<Err = CoreError>>(
    node: &JsonObject,
    key: &str,
    path: &str,
) -> CoreResult<T> {
    let raw = required_str(node, key, path)?;
    T::from_str(raw).map_err(|err| {
        let detail = match err {
            CoreError::Validation(message) => message,
            other => other.to_string(),
        };
        rule_error(&format!("{path}.{key}"), detail)
    })
}

const fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

impl Serialize for PerspectiveRule {
    /// Writes one rule node (without the versioned envelope) with `kind` first and the
    /// remaining keys in a fixed order.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        match self {
            Self::All(rules) => {
                map.serialize_entry("kind", "all")?;
                map.serialize_entry("rules", rules)?;
            }
            Self::Any(rules) => {
                map.serialize_entry("kind", "any")?;
                map.serialize_entry("rules", rules)?;
            }
            Self::Not(rule) => {
                map.serialize_entry("kind", "not")?;
                map.serialize_entry("rule", rule.as_ref())?;
            }
            Self::Status(status) => {
                map.serialize_entry("kind", "status")?;
                map.serialize_entry("is", status.as_str())?;
            }
            Self::Flagged(flagged) => {
                map.serialize_entry("kind", "flagged")?;
                map.serialize_entry("is", flagged)?;
            }
            Self::Tags(condition) => {
                map.serialize_entry("kind", "tags")?;
                map.serialize_entry("match", condition.match_str())?;
                if let Some(ids) = condition.tag_ids() {
                    map.serialize_entry("tag_ids", &uuid_strings(ids))?;
                }
            }
            Self::Project(condition) => {
                map.serialize_entry("kind", "project")?;
                map.serialize_entry("match", condition.match_str())?;
                if let ProjectCondition::AnyOf(ids) = condition {
                    map.serialize_entry("project_ids", &uuid_strings(ids))?;
                }
            }
            Self::Estimate(condition) => {
                map.serialize_entry("kind", "estimate")?;
                map.serialize_entry("match", condition.match_str())?;
                match condition {
                    EstimateCondition::AtMost(minutes) | EstimateCondition::AtLeast(minutes) => {
                        map.serialize_entry("minutes", minutes)?;
                    }
                    EstimateCondition::Between { min, max } => {
                        map.serialize_entry("min", min)?;
                        map.serialize_entry("max", max)?;
                    }
                    EstimateCondition::Missing => {}
                }
            }
            Self::Date { field, condition } => {
                map.serialize_entry("kind", "date")?;
                map.serialize_entry("field", field.as_str())?;
                map.serialize_entry("match", condition.match_str())?;
                match condition {
                    DateCondition::Before(date)
                    | DateCondition::On(date)
                    | DateCondition::After(date) => {
                        map.serialize_entry("date", &format_date(*date))?;
                    }
                    DateCondition::Between { start, end } => {
                        map.serialize_entry("start", &format_date(*start))?;
                        map.serialize_entry("end", &format_date(*end))?;
                    }
                    DateCondition::NextDays(days) | DateCondition::LastDays(days) => {
                        map.serialize_entry("days", days)?;
                    }
                    DateCondition::Exists
                    | DateCondition::Missing
                    | DateCondition::Today
                    | DateCondition::Overdue
                    | DateCondition::DueSoon => {}
                }
            }
        }
        map.end()
    }
}

/// Canonical lowercase hyphenated UUID strings, independent of the `uuid` crate's serde
/// representation.
fn uuid_strings(ids: &[Uuid]) -> Vec<String> {
    ids.iter().map(Uuid::to_string).collect()
}
