// SPDX-License-Identifier: AGPL-3.0-or-later
//! Integration tests ensuring `Config::from_file` (and `ccr-rust validate`)
//! rejects unknown transformer names across provider and model override chains.

use ccr_rust::config::Config;

fn write_config(transformer: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let raw = format!(
        r#"{{"Providers": [{{"name": "p1", "api_base_url": "http://x", "api_key": "real", "models": ["m"], "transformer": {transformer}}}], "Router": {{"default": "p1,m"}}}}"#,
    );
    std::fs::write(&path, raw).unwrap();
    (dir, path)
}

#[test]
fn unknown_provider_transformer_is_rejected() {
    let (_dir, path) = write_config(r#"{"use": ["no-such-transformer"]}"#);
    let error = Config::from_file(path.to_str().unwrap()).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("provider 'p1'"), "{message}");
    assert!(message.contains("no-such-transformer"), "{message}");
}

#[test]
fn unknown_model_override_transformer_is_rejected() {
    let (_dir, path) =
        write_config(r#"{"use": ["maxtoken"], "special": {"use": ["also-missing"]}}"#);
    let error = Config::from_file(path.to_str().unwrap()).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("model 'special'"), "{message}");
    assert!(message.contains("also-missing"), "{message}");
}

#[test]
fn known_transformers_pass_including_bare_maxtoken() {
    let (_dir, path) = write_config(
        r#"{"use": ["maxtoken", "deepseek"], "special": {"use": [["maxtoken", {"max_tokens": 8192}]]}}"#,
    );
    let result = Config::from_file(path.to_str().unwrap());
    assert!(result.is_ok(), "{:?}", result.err());
}

#[test]
fn malformed_maxtoken_options_are_rejected() {
    let (_dir, path) = write_config(r#"{"use": [["maxtoken", {"max_tokens": "8192"}]]}"#);
    let error = Config::from_file(path.to_str().unwrap()).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("maxtoken"), "{message}");
    assert!(message.contains("max_tokens"), "{message}");
}

#[test]
fn conflicting_maxtoken_options_are_rejected() {
    let (_dir, path) = write_config(
        r#"{"use": [["maxtoken", {"max_tokens": 4096, "only_if_missing": true, "override_if_higher": true}]]}"#,
    );
    let error = Config::from_file(path.to_str().unwrap()).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("maxtoken"), "{message}");
    assert!(message.contains("mutually exclusive"), "{message}");
}

#[test]
fn valid_maxtoken_options_pass_validation() {
    let (_dir, path) =
        write_config(r#"{"use": [["maxtoken", {"max_tokens": 8192, "only_if_missing": true}]]}"#);
    let result = Config::from_file(path.to_str().unwrap());
    assert!(result.is_ok(), "{:?}", result.err());
}

#[test]
fn configured_plugin_transformer_passes_validation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let raw = r#"{
        "Providers": [{"name": "p1", "api_base_url": "http://x", "api_key": "real", "models": ["m"], "transformer": {"use": ["redact-pii"]}}],
        "Router": {"default": "p1,m"},
        "Plugins": {"plugins": {"redact-pii": {"command": "/bin/cat"}}}
    }"#;
    std::fs::write(&path, raw).unwrap();
    let result = Config::from_file(path.to_str().unwrap());
    assert!(result.is_ok(), "{:?}", result.err());
}
