//! `$name` theme-variable substitution over the raw config text.

use std::collections::HashMap;

use serde::Deserialize;

/// Replaces `$name` tokens with values from the `[vars]` table.
///
/// Substitution happens before TOML parsing, so a token can stand in for a
/// color, a number, or a command. Unresolved tokens are left untouched so TOML
/// reports a useful error instead of silently dropping text.
pub(crate) fn expand_vars(text: &str) -> String {
    #[derive(Default, Deserialize)]
    struct VarsFile {
        #[serde(default)]
        vars: HashMap<String, toml::Value>,
    }

    let Some(start) = text.find("[vars]").map(|index| index + "[vars]".len()) else {
        return text.to_string();
    };
    let rest = &text[start..];
    let end = rest.find("\n[").unwrap_or(rest.len());
    let section = format!("[vars]\n{}", &rest[..end]);
    let Ok(file) = toml::from_str::<VarsFile>(&section) else {
        return text.to_string();
    };
    let vars = file.vars;
    if vars.is_empty() {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(dollar) = rest.find('$') {
        out.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        let end = after
            .char_indices()
            .find(|(_, character)| !(character.is_ascii_alphanumeric() || *character == '_'))
            .map(|(index, _)| index)
            .unwrap_or(after.len());
        let name = &after[..end];

        match vars.get(name) {
            Some(value) if !name.is_empty() => {
                match value {
                    toml::Value::String(text) => out.push_str(text),
                    toml::Value::Integer(number) => out.push_str(&number.to_string()),
                    toml::Value::Float(number) => out.push_str(&number.to_string()),
                    toml::Value::Boolean(flag) => out.push_str(&flag.to_string()),
                    toml::Value::Datetime(date) => out.push_str(&date.to_string()),
                    _ => {}
                }
                rest = &after[end..];
            }
            _ => {
                out.push('$');
                rest = after;
            }
        }
    }

    out.push_str(rest);
    out
}
