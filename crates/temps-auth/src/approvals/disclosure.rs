// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a held request will do, for the person who decides it (ADR-136).
//!
//! A request's details are stored in plain text, so they carry names and
//! counts. An approver has to see more than that: the command that will run
//! and every field the request sets, including one nobody wrote a detail
//! for. [`request_fields`] reads them from the held body itself, when the
//! approver opens the request; the result is answered and dropped, never
//! stored, logged or audited.
//!
//! Every field is listed and nothing is cut. A value that is a secret is
//! hidden and its name is not: a field named like a credential, and every
//! value of a set of variables, where nothing says which one is secret. A
//! command is always shown whole, since hiding part of it would hide what
//! runs.

use serde_json::Value;

/// What stands in for a value that is not shown.
const HIDDEN: &str = "***";

/// One field a held request sets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestField {
    /// Where it is in the request, such as `services[0].name`.
    pub name: String,
    pub value: String,
    /// Whether the value, or part of it, is hidden because it is a secret.
    pub masked: bool,
}

/// Every field `uri` and `body` set, in the order they were sent.
pub(crate) fn request_fields(uri: &str, body: &str) -> Vec<RequestField> {
    let mut fields = Vec::new();
    if let Some((_, query)) = uri.split_once('?') {
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let decode = |text: &str| {
                urlencoding::decode(text).map_or_else(|_| text.to_string(), |text| text.to_string())
            };
            let name = decode(name);
            push_scalar(&mut fields, format!("?{name}"), &name, &decode(value));
        }
    }
    if body.trim().is_empty() {
        return fields;
    }
    match serde_json::from_str::<Value>(body) {
        Ok(value) => push(&mut fields, "", "", &value, false),
        // Every handler that can be held takes JSON. Should one not, say
        // that there is something here the approver cannot read.
        Err(_) => fields.push(RequestField {
            name: "(body)".to_string(),
            value: format!("Not JSON, {} bytes; not shown", body.len()),
            masked: true,
        }),
    }
    fields
}

/// Append `value`, found at `path` under the name `key`. `variables` is set
/// inside a set of variables, whose values are all hidden.
fn push(fields: &mut Vec<RequestField>, path: &str, key: &str, value: &Value, variables: bool) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            // `{"key": "PORT", "value": "80"}` names its own value.
            let named = ["key", "name"].iter().find_map(|name| {
                map.get(*name)
                    .and_then(Value::as_str)
                    .filter(|_| map.contains_key("value"))
                    .map(|entry| (*name, entry))
            });
            for (child, value) in map {
                match named {
                    Some((name, _)) if child == name => {}
                    Some((_, entry)) if child == "value" => push(
                        fields,
                        &format!("{path}.{}", visible(entry)),
                        entry,
                        value,
                        variables,
                    ),
                    Some((_, entry)) => push(
                        fields,
                        &format!("{path}.{}.{}", visible(entry), visible(child)),
                        child,
                        value,
                        // `is_secret: true` beside a value describes it.
                        variables,
                    ),
                    None => {
                        let child_path = if path.is_empty() {
                            visible(child)
                        } else {
                            format!("{path}.{}", visible(child))
                        };
                        push(
                            fields,
                            &child_path,
                            child,
                            value,
                            // `"environment": "production"` is a name.
                            variables
                                || (holds_variables(child)
                                    && (value.is_object() || value.is_array())),
                        );
                    }
                }
            }
        }
        Value::Array(items) if items.iter().any(|item| item.is_object() || item.is_array()) => {
            for (index, item) in items.iter().enumerate() {
                match item.as_array().map(Vec::as_slice) {
                    // `["PORT", "80"]`: a variable written as a pair.
                    Some([Value::String(entry), value]) if variables => {
                        push(
                            fields,
                            &format!("{path}.{}", visible(entry)),
                            entry,
                            value,
                            true,
                        );
                    }
                    _ if item.as_object().is_some_and(|map| {
                        map.contains_key("value")
                            && (map.get("key").is_some_and(Value::is_string)
                                || map.get("name").is_some_and(Value::is_string))
                    }) =>
                    {
                        push(fields, path, key, item, variables)
                    }
                    _ => push(fields, &format!("{path}[{index}]"), key, item, variables),
                }
            }
        }
        Value::String(text) if variables => hide(fields, path, text.chars().count()),
        Value::String(text) => push_scalar(fields, path.to_string(), key, text),
        // A list of plain values, such as a command, reads best on one line
        // and in JSON, where each element's quotes show where it ends.
        Value::Array(items) if !items.is_empty() && (variables || is_secret(key)) => {
            hide(fields, path, items.len())
        }
        Value::Number(number) if variables || is_secret(key) => {
            hide(fields, path, number.to_string().len())
        }
        Value::Array(_) | Value::Object(_) | Value::Number(_) | Value::Bool(_) | Value::Null => {
            fields.push(RequestField {
                name: path.to_string(),
                value: visible(&value.to_string()),
                masked: false,
            })
        }
    }
}

fn hide(fields: &mut Vec<RequestField>, name: &str, length: usize) {
    fields.push(RequestField {
        name: name.to_string(),
        value: if length == 0 {
            "(empty)".to_string()
        } else {
            HIDDEN.to_string()
        },
        masked: length > 0,
    });
}

fn push_scalar(fields: &mut Vec<RequestField>, name: String, key: &str, text: &str) {
    if is_secret(key) {
        hide(fields, &name, text.chars().count());
        return;
    }
    let shown = without_url_secrets(text);
    fields.push(RequestField {
        name: visible(&name),
        masked: shown.is_some(),
        value: visible(shown.as_deref().unwrap_or(text)),
    });
}

/// The lowercase words of a `snake_case`, `kebab-case` or `camelCase` name.
fn words(name: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut after_lower = false;
    for letter in name.chars() {
        if !letter.is_alphanumeric() || (letter.is_uppercase() && after_lower) {
            words.push(String::new());
        }
        after_lower = letter.is_lowercase() || letter.is_numeric();
        if letter.is_alphanumeric() {
            if let Some(word) = words.last_mut() {
                word.extend(letter.to_lowercase());
            }
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

/// Whether a field called `name` holds a credential. Its last word decides:
/// `client_secret` is one, `token_endpoint` and `secret_name` are not, and
/// hiding those from an approver would hide where credentials are sent.
fn is_secret(name: &str) -> bool {
    let words = words(name);
    let Some((last, before)) = words.split_last() else {
        return false;
    };
    match last.as_str() {
        "password" | "passwd" | "pwd" | "passphrase" | "secret" | "secrets" | "token"
        | "tokens" | "credential" | "credentials" | "apikey" | "authorization" | "cookie" => true,
        "key" | "keys" => before.last().is_some_and(|word| {
            matches!(
                word.as_str(),
                "api" | "private" | "access" | "secret" | "signing" | "encryption" | "ssh" | "auth"
            )
        }),
        _ => false,
    }
}

/// Whether `name` holds a set of variables, whose values may be anything.
fn holds_variables(name: &str) -> bool {
    matches!(
        words(name).join("_").as_str(),
        "env"
            | "envs"
            | "env_vars"
            | "environment"
            | "environment_variables"
            | "variables"
            | "build_args"
            | "parameters"
            | "template_parameters"
    )
}

/// `text` without the credentials of the URL it is, or `None` when there is
/// nothing to hide. Only a value that is a URL or a path and nothing else is
/// changed: inside a command, what looks like a password may be what runs.
fn without_url_secrets(text: &str) -> Option<String> {
    if text.chars().any(char::is_whitespace) || !(text.contains("://") || text.starts_with('/')) {
        return None;
    }
    let mut shown = text.to_string();
    if let Some(start) = shown.find("://").map(|index| index + 3) {
        let end = shown[start..]
            .find(['/', '?', '#'])
            .map_or(shown.len(), |index| start + index);
        if let Some(at) = shown[start..end].rfind('@') {
            shown.replace_range(start..start + at, HIDDEN);
        }
    }
    if let Some((path, query)) = shown.split_once('?') {
        let query: Vec<String> = query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((name, value)) if !value.is_empty() && is_secret(name) => {
                    format!("{name}={HIDDEN}")
                }
                Some(_) | None => pair.to_string(),
            })
            .collect();
        shown = format!("{path}?{}", query.join("&"));
    }
    (shown != text).then_some(shown)
}

/// `text` with every character that would not be seen, or that would reorder
/// what is around it, written out: an approver decides on what they read.
pub(crate) fn visible(text: &str) -> String {
    let mut shown = String::with_capacity(text.len());
    for letter in text.chars() {
        let invisible = matches!(letter,
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}'
            | '\u{061c}' | '\u{feff}' | '\u{00ad}');
        if invisible || (letter.is_control() && letter != '\n' && letter != '\t') {
            shown.extend(letter.escape_unicode());
        } else {
            shown.push(letter);
        }
    }
    shown
}

#[cfg(test)]
mod tests;
