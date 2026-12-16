// SPDX-License-Identifier: AGPL-3.0-or-later
//! Read-only enumeration of `${VAR}` / `$VAR` references in a config file.
//!
//! `Config::from_file` records expansion failures and its credential gate
//! refuses to start the router on one. Diagnostics (`ccr-rust doctor`) need
//! the same information without aborting the whole report, so this module
//! re-reads the file and names each reference whose variable is unset or non-Unicode.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

/// One config string that still contains an unexpanded environment reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnexpandedEnvRef {
    /// JSON pointer of the string value holding the reference.
    pub pointer: String,
    /// Variable name, without the `$` or `${}` wrapper.
    pub variable: String,
}

/// Enumerate `${VAR}` / `$VAR` references in `path` whose variables are unset.
pub fn unexpanded_env_refs(path: &Path) -> Result<Vec<UnexpandedEnvRef>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))?;
    let value: Value = serde_json::from_str(&raw).context("Failed to parse config JSON")?;
    let mut references = Vec::new();
    collect_missing(&value, "", &mut references);
    Ok(references)
}

fn collect_missing(value: &Value, pointer: &str, out: &mut Vec<UnexpandedEnvRef>) {
    match value {
        Value::String(text) => {
            for variable in referenced_variables(text) {
                // `shellexpand::env` looks variables up with `std::env::var`,
                // so a set-but-non-Unicode value fails expansion just like an
                // unset one. `var_os` would report it as present and hide the
                // reference the loader rejects.
                if std::env::var(&variable).is_err() {
                    out.push(UnexpandedEnvRef {
                        pointer: pointer.to_string(),
                        variable,
                    });
                }
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                collect_missing(item, &format!("{pointer}/{index}"), out);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                let escaped = key.replace('~', "~0").replace('/', "~1");
                collect_missing(item, &format!("{pointer}/{escaped}"), out);
            }
        }
        _ => {}
    }
}

/// Characters valid in a braceless variable name, matching `shellexpand`'s
/// rule: Unicode alphanumeric or `_`. This accepts `$123` and `$CAFÉ`, which
/// the loader expands and therefore must appear in the report when unset.
fn is_valid_var_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Variable names referenced by one string, in both `${VAR}` and `$VAR` form.
///
/// The scan mirrors `shellexpand::env`: braceless names may start with a
/// digit or contain non-ASCII alphanumerics, `${...}` accepts any text up to
/// the first `}` (including spaces), and `${VAR:-default}` is not a missing
/// reference because the loader substitutes the default without failing.
fn referenced_variables(text: &str) -> Vec<String> {
    let mut variables = Vec::new();
    let mut index = 0;
    while let Some(offset) = text[index..].find('$') {
        let dollar = index + offset;
        let body = dollar + 1;
        let Some(rest) = text.get(body..) else {
            break;
        };
        let mut chars = rest.char_indices();
        match chars.next() {
            Some((_, '{')) => {
                let Some(close) = text[body..].find('}') else {
                    // Unbalanced `${` is literal text, not a reference.
                    index = body + 1;
                    continue;
                };
                let close = body + close;
                let name_start = body + 1;
                let name_end = match text[dollar..close].find(":-") {
                    // `${:-value}` has no name before the default marker, so
                    // the whole text is the name, as in shellexpand.
                    Some(split) if split != 2 => {
                        // A default means the loader never fails on this
                        // reference, unset or not, so it is never reported.
                        index = close + 1;
                        continue;
                    }
                    _ => close,
                };
                variables.push(text[name_start..name_end].to_string());
                index = close + 1;
            }
            Some((_, first)) if is_valid_var_name_char(first) => {
                let mut end = body + first.len_utf8();
                for (offset, c) in chars {
                    if !is_valid_var_name_char(c) {
                        break;
                    }
                    end = body + offset + c.len_utf8();
                }
                variables.push(text[body..end].to_string());
                index = end;
            }
            _ => {
                // `$$` escapes the dollar; any other `$` is literal.
                index = if text[body..].starts_with('$') {
                    body + 1
                } else {
                    body
                };
            }
        }
    }
    variables
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_both_reference_forms_with_json_pointers() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "Providers": [{
                    "name": "p",
                    "api_key": "${CCR_ENV_REFS_UNSET_ONE}",
                    "extra_headers": {"X-Test": "$CCR_ENV_REFS_UNSET_TWO"},
                    "models": ["literal"]
                }]
            })
            .to_string(),
        )
        .unwrap();

        let references = unexpanded_env_refs(&path).unwrap();
        let found: Vec<(&str, &str)> = references
            .iter()
            .map(|r| (r.pointer.as_str(), r.variable.as_str()))
            .collect();
        assert_eq!(
            found,
            vec![
                ("/Providers/0/api_key", "CCR_ENV_REFS_UNSET_ONE"),
                (
                    "/Providers/0/extra_headers/X-Test",
                    "CCR_ENV_REFS_UNSET_TWO"
                ),
            ]
        );
    }

    #[test]
    fn omits_variables_that_are_set() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "Providers": [{"api_key": "${PATH}", "models": []}]
            })
            .to_string(),
        )
        .unwrap();

        assert!(unexpanded_env_refs(&path).unwrap().is_empty());
    }

    #[test]
    fn reports_numeric_non_ascii_and_spaced_references() {
        let _guard = crate::config::env_test_lock();
        for name in ["1SECRET", "CAFÉ", "FOO BAR"] {
            std::env::remove_var(name);
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "numeric": "$1SECRET",
                "non_ascii": "$CAFÉ",
                "spaced": "${FOO BAR}",
                "brace": "${CCR_ENV_REFS_UNSET_THREE}"
            })
            .to_string(),
        )
        .unwrap();

        let references = unexpanded_env_refs(&path).unwrap();
        let mut found: Vec<(&str, &str)> = references
            .iter()
            .map(|r| (r.pointer.as_str(), r.variable.as_str()))
            .collect();
        found.sort_unstable();
        assert_eq!(
            found,
            vec![
                ("/brace", "CCR_ENV_REFS_UNSET_THREE"),
                ("/non_ascii", "CAFÉ"),
                ("/numeric", "1SECRET"),
                ("/spaced", "FOO BAR"),
            ]
        );
    }

    #[test]
    fn default_values_are_not_missing_references() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "with_default": "${CCR_ENV_REFS_UNSET_FOUR:-fallback}",
                "empty_default": "${CCR_ENV_REFS_UNSET_FIVE:-}",
                "nested_default": "${CCR_ENV_REFS_UNSET_SIX:-$CCR_ENV_REFS_UNSET_SEVEN}"
            })
            .to_string(),
        )
        .unwrap();

        assert!(unexpanded_env_refs(&path).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_env_values_are_reported() {
        use std::os::unix::ffi::OsStringExt;

        let _guard = crate::config::env_test_lock();
        let variable = "CCR_ENV_REFS_NON_UNICODE";
        std::env::set_var(variable, std::ffi::OsString::from_vec(vec![0xff]));
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(
            &path,
            serde_json::json!({"key": "$CCR_ENV_REFS_NON_UNICODE"}).to_string(),
        )
        .unwrap();

        let references = unexpanded_env_refs(&path).unwrap();
        std::env::remove_var(variable);
        assert_eq!(
            references.len(),
            1,
            "var_os must not hide a non-Unicode value"
        );
        assert_eq!(references[0].variable, "CCR_ENV_REFS_NON_UNICODE");
    }
}
