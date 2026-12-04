use super::*;
use crate::config::Provider;

#[test]
fn minimax_m3_family_is_canonicalized_before_dispatch() {
    let minimax: Provider = serde_json::from_value(serde_json::json!({
        "name": "Minimax",
        "api_base_url": "https://api.minimax.example/v1",
        "api_key": "test",
        "models": ["MiniMax-M3", "MiniMax-M3.1-Flash"]
    }))
    .unwrap();
    let other: Provider = serde_json::from_value(serde_json::json!({
        "name": "other",
        "api_base_url": "https://api.other.example/v1",
        "api_key": "test",
        "models": ["MiniMax-M3"]
    }))
    .unwrap();
    // config.example.json ships this provider name for the MiniMax
    // Anthropic endpoint; it must canonicalize too.
    let aliased: Provider = serde_json::from_value(serde_json::json!({
        "name": "minimax-anthropic",
        "api_base_url": "https://api.minimax.io/anthropic/v1",
        "api_key": "test",
        "models": ["MiniMax-M3.1-Flash"]
    }))
    .unwrap();
    // An unrelated name that points at a MiniMax host also canonicalizes.
    let by_url: Provider = serde_json::from_value(serde_json::json!({
        "name": "personal-coding",
        "api_base_url": "https://api.minimax.io/anthropic/v1",
        "api_key": "test",
        "models": ["MiniMax-M3", "MiniMax-M3.1-Flash"]
    }))
    .unwrap();

    assert_eq!(
        canonical_model_name(&minimax, "MiniMax-M3"),
        "MiniMax-M3.1-Flash"
    );
    assert_eq!(
        canonical_model_name(&minimax, "minimax-m3.1-flash"),
        "MiniMax-M3.1-Flash"
    );
    assert_eq!(canonical_model_name(&other, "MiniMax-M3"), "MiniMax-M3");
    assert_eq!(
        canonical_model_name(&aliased, "MiniMax-M3.1-Flash"),
        "MiniMax-M3.1-Flash"
    );
    assert_eq!(
        canonical_model_name(&by_url, "MiniMax-M3"),
        "MiniMax-M3.1-Flash"
    );
    assert_eq!(
        canonical_model_name(&minimax, "MiniMax-M3.1-Flash-Preview"),
        "MiniMax-M3.1-Flash"
    );
    assert_eq!(
        canonical_model_name(&minimax, "MiniMax-M2.7"),
        "MiniMax-M2.7"
    );
}

#[test]
fn minimax_m3_family_never_serves_unlisted_m31_flash() {
    // The governed minimax provider lists only MiniMax-M4: no M3-family
    // pin may be served by MiniMax-M3.1-Flash through it.
    let minimax: Provider = serde_json::from_value(serde_json::json!({
        "name": "minimax",
        "api_base_url": "https://api.minimax.example/v1",
        "api_key": "test",
        "models": ["MiniMax-M4"]
    }))
    .unwrap();

    for requested in [
        "MiniMax-M3",
        "minimax-m3",
        "MiniMax-M3.1",
        "MiniMax-M3.1-Flash-Preview",
    ] {
        assert_eq!(
            canonical_model_name(&minimax, requested),
            "MiniMax-M4",
            "requested {requested} must not be served by MiniMax-M3.1-Flash"
        );
    }
}

#[test]
fn minimax_m3_family_still_pins_to_listed_m31_flash() {
    // A provider that still lists MiniMax-M3.1-Flash keeps the existing
    // M3-family canonicalization.
    let minimax: Provider = serde_json::from_value(serde_json::json!({
        "name": "minimax",
        "api_base_url": "https://api.minimax.example/v1",
        "api_key": "test",
        "models": ["MiniMax-M3.1-Flash"]
    }))
    .unwrap();

    for requested in [
        "MiniMax-M3",
        "minimax-m3",
        "MiniMax-M3.1",
        "MiniMax-M3.1-Flash-Preview",
    ] {
        assert_eq!(
            canonical_model_name(&minimax, requested),
            "MiniMax-M3.1-Flash",
            "requested {requested} must pin to the listed M3.1 Flash id"
        );
    }
}

#[test]
fn non_minimax_provider_m3_family_is_unchanged() {
    let other: Provider = serde_json::from_value(serde_json::json!({
        "name": "other",
        "api_base_url": "https://api.other.example/v1",
        "api_key": "test",
        "models": ["MiniMax-M4"]
    }))
    .unwrap();

    for requested in [
        "MiniMax-M3",
        "minimax-m3",
        "MiniMax-M3.1",
        "MiniMax-M3.1-Flash-Preview",
    ] {
        assert_eq!(canonical_model_name(&other, requested), requested);
    }
}

#[test]
fn minimax_alias_route_still_resolves_model_keyed_transformers() {
    // Canonicalization must not break configuration lookups: an alias route
    // must still find per-model transformers keyed by the requested name.
    let provider: Provider = serde_json::from_value(serde_json::json!({
        "name": "minimax",
        "api_base_url": "https://api.minimax.example/anthropic/v1",
        "api_key": "test",
        "models": ["MiniMax-M3"],
        "transformer": {
            "use": [],
            "MiniMax-M3": {"use": ["minimax"]}
        }
    }))
    .unwrap();

    assert!(provider
        .model_transformers("MiniMax-M3")
        .is_some_and(|entries| !entries.is_empty()));
    assert!(provider
        .model_transformers("MiniMax-M3.1-Flash-Preview")
        .is_none());
}

#[test]
fn minimax_alias_route_still_resolves_model_pricing() {
    // Pricing keyed by the canonical ID must still apply to an alias route.
    let provider: Provider = serde_json::from_value(serde_json::json!({
        "name": "minimax",
        "api_base_url": "https://api.minimax.example/anthropic/v1",
        "api_key": "test",
        "models": ["MiniMax-M3.1-Flash"],
        "model_pricing": {
            "MiniMax-M3.1-Flash": {
                "input_per_million_tokens": 1.0,
                "output_per_million_tokens": 2.0
            }
        }
    }))
    .unwrap();

    assert_eq!(
        provider
            .pricing_for_model("MiniMax-M3")
            .map(|p| p.input_per_million_tokens),
        Some(1.0)
    );

    // Pricing resolution must use the same MiniMax provider predicate as
    // dispatch canonicalization, so the shipped `minimax-anthropic` name
    // resolves identically instead of falling back to provider defaults.
    let aliased: Provider = serde_json::from_value(serde_json::json!({
        "name": "minimax-anthropic",
        "api_base_url": "https://api.minimax.io/anthropic/v1",
        "api_key": "test",
        "models": ["MiniMax-M3"],
        "model_pricing": {
            "MiniMax-M3.1-Flash": {
                "input_per_million_tokens": 3.0,
                "output_per_million_tokens": 6.0
            }
        }
    }))
    .unwrap();
    assert_eq!(
        aliased
            .pricing_for_model("MiniMax-M3")
            .map(|p| p.input_per_million_tokens),
        Some(3.0)
    );

    // A non-MiniMax provider must not pick up MiniMax canonical pricing.
    let unrelated: Provider = serde_json::from_value(serde_json::json!({
        "name": "other",
        "api_base_url": "https://api.other.example/v1",
        "api_key": "test",
        "models": ["MiniMax-M3"],
        "pricing": {"input_per_million_tokens": 9.0, "output_per_million_tokens": 9.0}
    }))
    .unwrap();
    assert_eq!(
        unrelated
            .pricing_for_model("MiniMax-M3")
            .map(|p| p.input_per_million_tokens),
        Some(9.0)
    );
}
