// SPDX-License-Identifier: AGPL-3.0-or-later
use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;

use super::PresetConfig;

/// A single entry in a transformer `use` array.
///
/// In the Node.js config this is either a bare string `"deepseek"` or a
/// tuple `["maxtoken", {"max_tokens": 65536}]`.
#[derive(Debug, Clone, Serialize)]
pub enum TransformerEntry {
    /// A transformer referenced by name with no options, e.g. `"deepseek"`.
    Name(String),
    /// A transformer with options, e.g. `["maxtoken", {"max_tokens": 65536}]`.
    WithOptions {
        name: String,
        options: serde_json::Value,
    },
}

impl TransformerEntry {
    pub fn name(&self) -> &str {
        match self {
            Self::Name(n) => n,
            Self::WithOptions { name, .. } => name,
        }
    }

    pub fn options(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Name(_) => None,
            Self::WithOptions { options, .. } => Some(options),
        }
    }
}

impl<'de> Deserialize<'de> for TransformerEntry {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EntryVisitor;

        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = TransformerEntry;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(r#"a transformer name string or ["name", {options}] tuple"#)
            }

            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(TransformerEntry::Name(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
                Ok(TransformerEntry::Name(v))
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let name: String = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &"a [name, options] tuple"))?;
                let options: serde_json::Value = seq
                    .next_element()?
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
                Ok(TransformerEntry::WithOptions { name, options })
            }
        }

        deserializer.deserialize_any(EntryVisitor)
    }
}

/// A `use` list: an ordered sequence of transformer entries applied in order.
///
/// Corresponds to e.g. `"use": ["deepseek", ["maxtoken", {"max_tokens": 65536}]]`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[allow(dead_code)]
pub struct TransformerUseList {
    pub use_list: Vec<TransformerEntry>,
}

/// Model-specific transformer overrides.
///
/// In the Node.js config, any key in the `transformer` object that is *not*
/// `"use"` is treated as a model name whose value is an object containing its
/// own `"use"` array. For example:
///
/// ```json
/// "deepseek-chat": { "use": ["tooluse"] }
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelTransformerConfig {
    #[serde(rename = "use", default)]
    pub use_list: Vec<TransformerEntry>,
}

/// Full nested transformer configuration for a provider.
///
/// Mirrors the Node.js config pattern where the `transformer` object contains:
///   - `"use"`: provider-level transformer chain (applied to all models)
///   - `"<model-name>"`: model-specific transformer chain overrides
///
/// Example:
/// ```json
/// {
///   "transformer": {
///     "use": ["deepseek"],
///     "deepseek-chat": { "use": ["tooluse"] }
///   }
/// }
/// ```
#[derive(Debug, Clone, Serialize, Default)]
pub struct ProviderTransformer {
    /// Provider-level transformers applied to all models.
    pub use_list: Vec<TransformerEntry>,
    /// Model-specific transformer overrides keyed by model name.
    pub model_overrides: HashMap<String, ModelTransformerConfig>,
}

impl ProviderTransformer {
    /// Get the provider-level transformer chain.
    pub fn provider_transformers(&self) -> &[TransformerEntry] {
        &self.use_list
    }

    /// Get model-specific transformers, if any are configured for `model`.
    pub fn model_transformers(&self, model: &str) -> Option<&[TransformerEntry]> {
        self.model_overrides
            .get(model)
            .map(|m| m.use_list.as_slice())
    }

    /// Check whether this provider has any transformers configured at all.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.use_list.is_empty() && self.model_overrides.is_empty()
    }

    /// Check whether there is exactly one provider-level transformer and it
    /// matches `name`, with no model overrides. Used by the bypass/passthrough
    /// logic that mirrors the Node.js `shouldBypassTransformers`.
    pub fn is_sole_transformer(&self, name: &str) -> bool {
        self.use_list.len() == 1
            && self.use_list[0].name() == name
            && self.model_overrides.is_empty()
    }

    /// Check bypass eligibility for a specific model, matching the Node.js
    /// logic: provider has exactly one transformer matching `name`, and the
    /// model either has no overrides or a single override also matching `name`.
    #[allow(dead_code)]
    pub fn should_bypass(&self, transformer_name: &str, model: &str) -> bool {
        if self.use_list.len() != 1 || self.use_list[0].name() != transformer_name {
            return false;
        }
        match self.model_overrides.get(model) {
            None => true,
            Some(m) if m.use_list.is_empty() => true,
            Some(m) => m.use_list.len() == 1 && m.use_list[0].name() == transformer_name,
        }
    }
}

impl<'de> Deserialize<'de> for ProviderTransformer {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Deserialize the whole object as a generic JSON map first, then pull
        // out "use" separately from model-keyed overrides.
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::Map::deserialize(deserializer)?;

        let mut use_list = Vec::new();
        let mut model_overrides = HashMap::new();

        for (key, value) in map {
            if key == "use" {
                // Provider-level use list
                use_list = serde_json::from_value(value).map_err(de::Error::custom)?;
            } else {
                // Model-specific override
                let model_config: ModelTransformerConfig =
                    serde_json::from_value(value).map_err(de::Error::custom)?;
                model_overrides.insert(key, model_config);
            }
        }

        Ok(ProviderTransformer {
            use_list,
            model_overrides,
        })
    }
}

/// Token pricing for a provider or model override, in USD per million tokens.
///
/// Pricing is optional at the provider level. When supplied, both base rates
/// are explicit so cost comparisons never silently treat a missing component
/// as free. A model-specific entry takes precedence over the provider default.
///
/// Cached-input rates are separately optional because providers publish them
/// independently. An unset cached rate means the discounted price is unknown:
/// those tokens then contribute nothing to the estimate, keeping the total an
/// honest lower bound instead of billing cached traffic at the full rate.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct ModelPricing {
    #[serde(alias = "inputPerMillionTokens")]
    pub input_per_million_tokens: f64,

    #[serde(alias = "outputPerMillionTokens")]
    pub output_per_million_tokens: f64,

    /// Discounted rate for cache-read (cached input) tokens.
    #[serde(
        default,
        alias = "cacheReadPerMillionTokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_read_per_million_tokens: Option<f64>,

    /// Surcharged rate for cache-creation (cache write) tokens.
    #[serde(
        default,
        alias = "cacheCreationPerMillionTokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache_creation_per_million_tokens: Option<f64>,
}

impl ModelPricing {
    /// Estimate the request cost for the supplied token counts, treating the
    /// whole input volume as uncached. Invalid negative or non-finite base
    /// rates are treated as unpriced.
    pub fn estimate_request_cost_usd(&self, input_tokens: u64, output_tokens: u64) -> Option<f64> {
        self.estimate_request_cost_usd_with_cache(input_tokens, 0, 0, output_tokens)
    }

    /// Estimate the request cost with the cached share of the prompt split out.
    ///
    /// `uncached_input_tokens` must exclude `cache_read_tokens` and
    /// `cache_creation_tokens`; callers subtract the provider-reported cached
    /// counts from the total prompt volume first. Cached tokens are billed at
    /// their configured rates when present. An unset or invalid cached rate
    /// contributes zero so the estimate stays a lower bound of the true cost.
    pub fn estimate_request_cost_usd_with_cache(
        &self,
        uncached_input_tokens: u64,
        cache_read_tokens: u64,
        cache_creation_tokens: u64,
        output_tokens: u64,
    ) -> Option<f64> {
        fn valid_rate(rate: f64) -> bool {
            rate.is_finite() && rate >= 0.0
        }

        if !valid_rate(self.input_per_million_tokens) || !valid_rate(self.output_per_million_tokens)
        {
            return None;
        }

        let mut estimated = (uncached_input_tokens as f64 * self.input_per_million_tokens
            + output_tokens as f64 * self.output_per_million_tokens)
            / 1_000_000.0;
        if let Some(rate) = self
            .cache_read_per_million_tokens
            .filter(|r| valid_rate(*r))
        {
            estimated += cache_read_tokens as f64 * rate / 1_000_000.0;
        }
        if let Some(rate) = self
            .cache_creation_per_million_tokens
            .filter(|r| valid_rate(*r))
        {
            estimated += cache_creation_tokens as f64 * rate / 1_000_000.0;
        }
        estimated.is_finite().then_some(estimated)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Provider {
    pub name: String,
    pub api_base_url: String,
    pub api_key: String,
    pub models: Vec<String>,

    /// Default token pricing for this provider.
    #[serde(default)]
    pub pricing: Option<ModelPricing>,

    /// Optional model-specific token pricing overrides.
    #[serde(default, alias = "modelPricing")]
    pub model_pricing: HashMap<String, ModelPricing>,

    /// Provider-level model alias map.
    ///
    /// Maps a requested model id to the upstream model id this provider
    /// actually serves, so a retired model name can be aliased onto its
    /// successor without changing client pins. The lookup happens at
    /// dispatch time and takes precedence over the built-in canonicalization
    /// rules. Every target must be listed in this provider's `models` list.
    #[serde(default, rename = "modelMap", alias = "model_map")]
    pub model_map: HashMap<String, String>,

    /// Upstream API protocol for this provider.
    ///
    /// - `openai` (default): send OpenAI-compatible `/chat/completions` requests.
    /// - `anthropic`: send Anthropic-compatible `/messages` requests.
    /// - `responses`: send OpenAI Responses-compatible `/responses` requests.
    #[serde(default)]
    pub protocol: ProviderProtocol,

    /// Anthropic API version header for `protocol=anthropic`.
    ///
    /// Defaults to the canonical Anthropic-compatible version when omitted.
    #[serde(default)]
    pub anthropic_version: Option<String>,

    /// Authentication header style for `protocol=anthropic`.
    ///
    /// Defaults to `x-api-key`, matching Anthropic. Set to `authorization`
    /// for Anthropic-compatible providers that require `Authorization: Bearer`.
    #[serde(default)]
    pub auth_header: Option<String>,

    #[serde(default)]
    pub transformer: Option<ProviderTransformer>,

    /// Optional display name for metrics/dashboard (e.g., "ccr-glm").
    /// If not specified, defaults to the provider name.
    #[serde(default)]
    pub tier_name: Option<String>,

    /// Extra headers to include in requests to this provider.
    ///
    /// Useful for providers that require specific headers (e.g., `User-Agent`
    /// for Kimi's coding agent identity check).
    #[serde(default)]
    pub extra_headers: Option<std::collections::HashMap<String, String>>,

    /// When true (default), proactively skip this tier if upstream reports
    /// `X-RateLimit-Remaining: 0` on a successful response.  Set to `false`
    /// for providers like Z.AI that include rate-limit headers on every 200
    /// as informational warnings without actually rejecting at quota zero.
    #[serde(default = "default_honor_ratelimit_headers")]
    pub honor_ratelimit_headers: bool,

    /// When true, this provider streams natively even when the global
    /// `forceNonStreaming` is enabled.  Useful for providers where
    /// non-streaming mode causes excessive latency (e.g. Gemini).
    #[serde(default)]
    pub allow_streaming: bool,

    /// Force one OpenAI Chat Completions reasoning effort for every request.
    ///
    /// Applied after frontend normalization so caller defaults cannot weaken
    /// a provider-specific requirement.
    #[serde(default)]
    pub force_reasoning_effort: Option<String>,

    /// Force providers whose non-thinking mode requires adaptive thinking
    /// state, such as SenseNova with `reasoning_effort: none`.
    #[serde(default)]
    pub force_adaptive_thinking: bool,

    /// Initial and maximum in-flight attempts for AIMD admission control.
    /// Omitting it uses the global default of 8 with a minimum of 1 and
    /// maximum of 64.
    #[serde(default, alias = "maxInflight")]
    pub max_inflight: Option<usize>,

    /// Optional in-flight token budget for this provider.
    ///
    /// Admission control then admits a request only while the provider's
    /// in-flight token total stays inside this budget, which is what
    /// providers whose 429s come from concurrent prefill volume need: their
    /// request count stays low while their token volume collides. The budget
    /// is static, never AIMD-adjusted, and must be between 1,000 and
    /// 4,000,000 tokens.
    #[serde(default, alias = "maxInflightTokens")]
    pub max_inflight_tokens: Option<u64>,

    /// Optional cache-read price multiplier relative to regular input tokens
    /// (`alpha` in `x-ccr-cache-economics`). When unset, defaults per protocol.
    #[serde(default, rename = "cacheReadDiscount", alias = "cache_read_discount")]
    pub cache_read_discount: Option<f64>,

    /// Optional cache-write price multiplier relative to regular input tokens
    /// (`beta` in `x-ccr-cache-economics`). When unset, defaults per protocol.
    #[serde(
        default,
        rename = "cacheWriteMultiplier",
        alias = "cache_write_multiplier"
    )]
    pub cache_write_multiplier: Option<f64>,

    /// Optional override indicating whether reasoning effort is part of the
    /// provider's KV-cache key (`effort_in_cache_key` in `x-ccr-cache-economics`).
    /// When unset, defaults per protocol.
    #[serde(default, rename = "effortInCacheKey", alias = "effort_in_cache_key")]
    pub effort_in_cache_key: Option<bool>,
}

fn default_honor_ratelimit_headers() -> bool {
    true
}

impl Provider {
    /// Resolve model-specific pricing, falling back to the provider default.
    pub fn pricing_for_model(&self, model: &str) -> Option<&ModelPricing> {
        self.model_pricing
            .get(model)
            .or_else(|| self.model_pricing.get(self.canonical_model_alias(model)))
            .or(self.pricing.as_ref())
    }

    /// Resolve a provider-neutral model alias to the model ID this provider
    /// actually serves, so pricing keyed by the canonical ID still applies when
    /// a route names an alias such as `MiniMax-M3`.
    fn canonical_model_alias<'a>(&self, model: &'a str) -> &'a str {
        if crate::transform::minimax::is_minimax_provider_name(&self.name, &self.api_base_url)
            && crate::transform::minimax::is_m3_model(model)
        {
            crate::transform::minimax::MINIMAX_M3_1_FLASH
        } else {
            model
        }
    }

    /// Get the provider-level transformer chain, or an empty slice if none.
    pub fn provider_transformers(&self) -> &[TransformerEntry] {
        self.transformer
            .as_ref()
            .map(|t| t.use_list.as_slice())
            .unwrap_or(&[])
    }

    /// Get model-specific transformers, if configured.
    pub fn model_transformers(&self, model: &str) -> Option<&[TransformerEntry]> {
        self.transformer
            .as_ref()
            .and_then(|t| t.model_transformers(model))
    }
}

/// Provider upstream API protocol.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProviderProtocol {
    #[default]
    Openai,
    Anthropic,
    Responses,
}

impl ProviderProtocol {
    /// Protocol-level KV-cache pricing defaults: `(alpha, beta, effort_in_cache_key)`.
    pub(crate) const fn cache_economics_defaults(self) -> (f64, f64, bool) {
        match self {
            Self::Responses => (0.10, 1.0, true),
            Self::Anthropic => (0.10, 1.25, false),
            Self::Openai => (0.10, 1.0, false),
        }
    }
}

/// Web search routing (`enabled`: `[search]`/`[web]` detection; `search_provider`: target `provider,model`, accepting legacy snake_case).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, alias = "search_provider")]
    pub search_provider: Option<String>,
}

/// Acquisition strategies for the experimental GP reranker.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum GpAcquisitionStrategy {
    #[default]
    Ucb,
    Thompson,
    Greedy,
    EpsilonGreedy,
}

/// Runtime settings for the optional GP-based tier reranker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpRoutingRuntimeConfig {
    /// Enable GP reranking on top of EWMA ordering.
    #[serde(default)]
    pub enabled: bool,

    /// Maximum number of configured tiers to expose to the GP.
    #[serde(default = "default_gp_max_candidates")]
    pub max_candidates: usize,

    /// Number of observations retained in the in-memory training buffer.
    #[serde(default = "default_gp_buffer_capacity")]
    pub buffer_capacity: usize,

    /// Minimum observations before the surrogate is fit.
    #[serde(default = "default_gp_min_observations")]
    pub min_observations: usize,

    /// Number of new observations between automatic refits. `0` disables
    /// periodic refits after the initial fit.
    #[serde(default = "default_gp_refit_interval")]
    pub refit_interval: usize,

    /// UCB exploration weight when `acquisition = "ucb"`.
    #[serde(default = "default_gp_ucb_kappa")]
    pub ucb_kappa: f32,

    /// Nugget (jitter) passed to the GP model.
    #[serde(default = "default_gp_nugget")]
    pub nugget: f32,

    /// Optional KPLS dimensionality reduction for the surrogate.
    #[serde(default)]
    pub kpls_dim: Option<usize>,

    /// Prior mean used before a fitted model is available.
    #[serde(default = "default_gp_prior_mean")]
    pub prior_mean: f32,

    /// Prior variance used before a fitted model is available.
    #[serde(default = "default_gp_prior_variance")]
    pub prior_variance: f32,

    /// Acquisition strategy used for reranking.
    #[serde(default)]
    pub acquisition: GpAcquisitionStrategy,

    /// Random exploration rate when `acquisition = "epsilonGreedy"`.
    #[serde(default = "default_gp_epsilon")]
    pub epsilon: f32,
}

impl Default for GpRoutingRuntimeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_candidates: default_gp_max_candidates(),
            buffer_capacity: default_gp_buffer_capacity(),
            min_observations: default_gp_min_observations(),
            refit_interval: default_gp_refit_interval(),
            ucb_kappa: default_gp_ucb_kappa(),
            nugget: default_gp_nugget(),
            kpls_dim: None,
            prior_mean: default_gp_prior_mean(),
            prior_variance: default_gp_prior_variance(),
            acquisition: GpAcquisitionStrategy::default(),
            epsilon: default_gp_epsilon(),
        }
    }
}

/// Persistence backend mode.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PersistenceMode {
    #[default]
    None,
    Redis,
}

/// Runtime persistence configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistenceConfig {
    /// Persistence backend mode.
    #[serde(default)]
    pub mode: PersistenceMode,

    /// Redis URL used when mode = `redis`.
    ///
    /// Example: `redis://127.0.0.1:6379/0`
    #[serde(default)]
    pub redis_url: Option<String>,

    /// Prefix for Redis keys used by CCR-Rust persistence.
    #[serde(default = "default_redis_prefix")]
    pub redis_prefix: String,
}

impl Default for PersistenceConfig {
    fn default() -> Self {
        Self {
            mode: PersistenceMode::None,
            redis_url: None,
            redis_prefix: default_redis_prefix(),
        }
    }
}

/// Target for a bare-model alias: an explicit `provider,model` route with
/// optional client-facing metadata that `/v1/models` surfaces alongside the
/// alias id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ModelAliasTarget {
    Route(String),
    Detailed {
        route: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
}

impl ModelAliasTarget {
    pub fn route(&self) -> &str {
        match self {
            Self::Route(route) => route,
            Self::Detailed { route, .. } => route,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouterConfig {
    pub default: String,

    #[serde(default)]
    pub background: Option<String>,

    #[serde(default)]
    pub think: Option<String>,

    /// Exact bare-model aliases for requests that do not use provider,model syntax.
    /// Values name a configured provider and model, either as a bare
    /// `"provider,model"` string or as an object with `route` plus optional
    /// `display_name`/`description` metadata for `/v1/models`.
    #[serde(default)]
    #[serde(rename = "modelAliases")]
    pub model_aliases: HashMap<String, ModelAliasTarget>,

    /// Force all requests to use non-streaming mode.
    /// Useful for agent workloads where SSE frame limits cause parsing errors.
    /// Default: false (preserve client's stream preference).
    #[serde(default)]
    #[serde(rename = "forceNonStreaming")]
    pub force_non_streaming: bool,

    /// Ignore direct model routing requests (e.g., "openrouter,model").
    /// When true, always use tier order instead of honoring client's explicit model.
    /// Default: false (client can directly target specific backends).
    #[serde(default)]
    #[serde(rename = "ignoreDirect")]
    pub ignore_direct: bool,

    /// Make explicit `provider,model` requests strict: only the requested
    /// route is attempted, and no fallback tier can serve the request. The
    /// caller can also opt in per request with the `x-ccr-strict-model` header
    /// or the `strict:` model prefix. Unpinned requests still use the normal
    /// tier chain. Cannot be combined with `ignoreDirect` (rejected at config
    /// load): `ignoreDirect` disables the explicit routes this requires.
    /// Default: false.
    #[serde(default)]
    #[serde(rename = "strictDirect")]
    pub strict_direct: bool,

    /// Explicit tier ordering for cascading fallback.
    /// If present, overrides automatic tier construction from default/background/think.
    #[serde(default)]
    pub tiers: Option<Vec<String>>,

    /// Use the tier list as a strict preference chain: tiers are attempted in
    /// configured order and a tier only serves when every earlier tier fails,
    /// instead of EWMA latency-weighted reordering (which load-balances by
    /// measured latency and shuffles equal or unmeasured tiers). Direct-route
    /// requests still pin their tier to the front, and GP reranking never
    /// reorders a strict chain. Incompatible with `topK` (rejected at config
    /// load): the full chain always serves as fallback. Default: false.
    #[serde(default)]
    #[serde(rename = "strictTierOrder")]
    pub strict_tier_order: bool,

    #[serde(default)]
    #[serde(rename = "webSearch")]
    pub web_search: WebSearchConfig,

    /// Per-tier retry configuration. Keys are tier names ("tier-0", "tier-1", etc.).
    /// If absent, all tiers use the global default (3 retries, 100ms base backoff).
    #[serde(default)]
    #[serde(rename = "tierRetries")]
    pub tier_retries: HashMap<String, TierRetryConfig>,

    /// Router-level retry sweeps: hold an exhausted request open and re-cascade
    /// the full tier list instead of surfacing a synthesized 429/503 to the
    /// client. Disabled by default; see `RetrySweepConfig`.
    #[serde(default)]
    #[serde(rename = "retrySweeps")]
    pub retry_sweeps: RetrySweepConfig,

    /// Percentage of active requests allowed as in-flight retries, with a
    /// floor of three. Default 20; 0 disables retries.
    #[serde(default = "default_retry_budget_percent")]
    #[serde(rename = "retryBudgetPercent")]
    pub retry_budget_percent: u8,

    /// Wall-clock cap on the whole per-request tier cascade, in milliseconds.
    /// Unlike `retrySweeps.maxHoldMs`, which only governs re-sweeps and
    /// exempts the first cascade, this bounds the first cascade too: once the
    /// deadline passes the cascade stops starting new tiers, and each
    /// attempt's first-event budget is clamped to the time remaining. It
    /// bounds time-to-acquired-response, never an already-committed client
    /// stream, which stays governed by `streamIdleTimeoutMs`. 0 disables it.
    #[serde(default)]
    #[serde(rename = "requestDeadlineMs")]
    pub request_deadline_ms: u64,

    /// Conversation-provider stickiness. Disabled by default.
    #[serde(default)]
    #[serde(rename = "stickySessions")]
    pub sticky_sessions: StickySessionsConfig,

    /// Optional tail-latency hedging. Disabled by default.
    #[serde(default)]
    pub hedging: HedgingConfig,

    /// Named presets that override model parameters and routing.
    #[serde(default)]
    #[serde(rename = "presets")]
    pub presets: HashMap<String, PresetConfig>,

    /// Request batching configuration.
    #[serde(default)]
    #[serde(rename = "batching")]
    pub batching: Option<BatchingConfig>,

    /// Number of top-performing providers to consider for routing.
    #[serde(default)]
    #[serde(rename = "topK")]
    pub top_k: Option<usize>,

    /// Temperature for softmax routing. Higher values flatten the distribution.
    #[serde(default)]
    #[serde(rename = "routingTemperature")]
    pub routing_temperature: Option<f64>,

    /// Optional GP reranker layered on top of the EWMA ordering.
    #[serde(default)]
    #[serde(rename = "gpRouting")]
    pub gp_routing: GpRoutingRuntimeConfig,

    /// Named external quota headroom sources polled in the background.
    #[serde(default, rename = "quotaSources")]
    pub quota_sources: HashMap<String, QuotaSourceConfig>,

    /// Per-tier context and quota-reserve gates applied during candidate selection.
    #[serde(default, rename = "tierGates")]
    pub tier_gates: HashMap<String, TierGateConfig>,

    /// Optional optimized tier-ordering policy.
    #[serde(default, rename = "dynamicOrder")]
    pub dynamic_order: Option<super::DynamicOrderConfig>,

    /// SHA-256 of the signed policy document that produced this config, when present.
    #[serde(default, rename = "policySha256")]
    pub policy_sha256: Option<String>,

    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            default: String::new(),
            background: None,
            think: None,
            model_aliases: HashMap::new(),
            force_non_streaming: false,
            ignore_direct: false,
            strict_direct: false,
            tiers: None,
            strict_tier_order: false,
            web_search: WebSearchConfig::default(),
            tier_retries: HashMap::new(),
            retry_sweeps: RetrySweepConfig::default(),
            retry_budget_percent: default_retry_budget_percent(),
            request_deadline_ms: 0,
            sticky_sessions: StickySessionsConfig::default(),
            hedging: HedgingConfig::default(),
            presets: HashMap::new(),
            batching: None,
            top_k: None,
            routing_temperature: None,
            gp_routing: GpRoutingRuntimeConfig::default(),
            quota_sources: HashMap::new(),
            tier_gates: HashMap::new(),
            dynamic_order: None,
            policy_sha256: None,
            unknown_fields: BTreeMap::new(),
        }
    }
}

/// Kind of external quota headroom source.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSourceKind {
    MinimaxRemainsPercent,
    FileSnapshot,
}

/// Configuration for a single external quota headroom source.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaSourceConfig {
    pub kind: QuotaSourceKind,

    #[serde(default)]
    pub url: Option<String>,

    #[serde(default, rename = "apiKey", alias = "api_key")]
    pub api_key: Option<String>,

    #[serde(
        default = "default_quota_poll_interval_ms",
        rename = "pollIntervalMs",
        alias = "poll_interval_ms"
    )]
    pub poll_interval_ms: u64,

    #[serde(
        default = "default_quota_stale_after_ms",
        rename = "staleAfterMs",
        alias = "stale_after_ms"
    )]
    pub stale_after_ms: u64,

    #[serde(
        default = "default_quota_request_timeout_ms",
        rename = "requestTimeoutMs",
        alias = "request_timeout_ms"
    )]
    pub request_timeout_ms: u64,

    #[serde(default, rename = "snapshotFile", alias = "snapshot_file")]
    pub snapshot_file: Option<String>,

    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

/// Normalized reasoning effort level for per-attempt modulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(alias = "xhigh")]
    Max,
}

impl ReasoningEffort {
    /// Parse an effort string case-insensitively, accepting OpenAI/Gemini `"xhigh"` as `Max`.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "max" => Some(Self::Max),
            _ => None,
        }
    }

    /// Canonical lowercase effort label used across Responses API and internal logs.
    pub fn as_canonical_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    /// Wire effort label for Anthropic `output_config.effort` (`Minimal` clamps to `"low"`).
    pub fn as_anthropic_str(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Minimal | Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::Max => Some("max"),
        }
    }

    /// Wire effort label for OpenAI Chat Completions (`Max` -> `"xhigh"`,
    /// `Minimal` -> `"low"` on Gemini because 2026-12-10 live probe against
    /// `gemini-4-hydrogen` returned HTTP 400: Thinking level MINIMAL is not
    /// supported for this model).
    pub fn as_openai_str(self, is_gemini: bool) -> &'static str {
        match self {
            Self::Max if is_gemini => "xhigh",
            Self::Minimal if is_gemini => "low",
            _ => self.as_canonical_str(),
        }
    }

    /// Step down along `[Minimal, Low, Medium, High, Max]` without disabling thinking.
    pub fn step_down_preserve_enabled(self, steps: u8) -> Self {
        const LADDER: [ReasoningEffort; 5] = [
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::Max,
        ];
        let idx: usize = match self {
            Self::None => return Self::None,
            Self::Minimal => 0,
            Self::Low => 1,
            Self::Medium => 2,
            Self::High => 3,
            Self::Max => 4,
        };
        LADDER[idx.saturating_sub(steps as usize)]
    }
}

/// Deterministic, zero-ML per-attempt reasoning-load modulation policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningPolicyConfig {
    #[serde(default)]
    pub default_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub max_effort: Option<ReasoningEffort>,
    /// Compaction is a lossy handoff; high effort tends to overthink a
    /// mechanical summary. An omitted field defaults to low for every
    /// reasoning policy. Explicit `"inherit"` or `null` disables the cap
    /// (`None`): the request keeps the effort the session already runs at.
    /// Use this on providers whose KV-cache key includes reasoning effort
    /// (`effort_in_cache_key`), where clamping compaction to low flips effort
    /// mid-session and busts the cache prefix. `None` serializes as
    /// `"inherit"` so a round trip does not silently restore the low cap.
    #[serde(
        default = "default_compaction_max_effort",
        deserialize_with = "deserialize_compaction_max_effort",
        serialize_with = "serialize_compaction_max_effort"
    )]
    pub compaction_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub tool_continuation_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub large_prompt_tokens: Option<u64>,
    #[serde(default)]
    pub large_prompt_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub quota_low_interval_pct: Option<f64>,
    #[serde(default)]
    pub quota_low_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub retry_step_down: u8,
    #[serde(default)]
    pub hedge_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub high_concurrency_threshold: Option<usize>,
    #[serde(default)]
    pub high_concurrency_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub max_thinking_budget_tokens: Option<u64>,
    #[serde(default = "default_true")]
    pub bypass_on_strict: bool,

    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl Default for ReasoningPolicyConfig {
    fn default() -> Self {
        Self {
            default_effort: None,
            max_effort: None,
            compaction_max_effort: default_compaction_max_effort(),
            tool_continuation_max_effort: None,
            large_prompt_tokens: None,
            large_prompt_max_effort: None,
            quota_low_interval_pct: None,
            quota_low_max_effort: None,
            retry_step_down: 0,
            hedge_max_effort: None,
            high_concurrency_threshold: None,
            high_concurrency_max_effort: None,
            max_thinking_budget_tokens: None,
            bypass_on_strict: default_true(),
            unknown_fields: BTreeMap::new(),
        }
    }
}

fn default_compaction_max_effort() -> Option<ReasoningEffort> {
    Some(ReasoningEffort::Low)
}

/// Wire spelling of "no compaction cap".
pub const COMPACTION_MAX_EFFORT_INHERIT: &str = "inherit";

/// Parse a compaction cap: an effort level, or `"inherit"` / `null` for no cap.
fn parse_compaction_max_effort(raw: &str) -> Result<Option<ReasoningEffort>, String> {
    if raw
        .trim()
        .eq_ignore_ascii_case(COMPACTION_MAX_EFFORT_INHERIT)
    {
        return Ok(None);
    }
    ReasoningEffort::parse(raw).map(Some).ok_or_else(|| {
        format!("unknown reasoning effort or `{COMPACTION_MAX_EFFORT_INHERIT}`: {raw:?}")
    })
}

fn deserialize_compaction_max_effort<'de, D>(
    deserializer: D,
) -> Result<Option<ReasoningEffort>, D::Error>
where
    D: Deserializer<'de>,
{
    struct CompactionMaxEffortVisitor;

    impl<'de> de::Visitor<'de> for CompactionMaxEffortVisitor {
        type Value = Option<ReasoningEffort>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a reasoning effort level, \"inherit\", or null")
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
            parse_compaction_max_effort(value).map_err(E::custom)
        }
    }

    deserializer.deserialize_any(CompactionMaxEffortVisitor)
}

fn serialize_compaction_max_effort<S>(
    value: &Option<ReasoningEffort>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        Some(effort) => effort.serialize(serializer),
        None => serializer.serialize_str(COMPACTION_MAX_EFFORT_INHERIT),
    }
}

/// Override parse: omitted stays untouched, `null`/`"inherit"` clears the cap.
fn deserialize_compaction_max_effort_override<'de, D>(
    deserializer: D,
) -> Result<Option<Option<ReasoningEffort>>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_compaction_max_effort(deserializer).map(Some)
}

fn serialize_compaction_max_effort_override<S>(
    value: &Option<Option<ReasoningEffort>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        Some(inner) => serialize_compaction_max_effort(inner, serializer),
        None => serializer.serialize_none(),
    }
}

/// Partial field-by-field override for [`ReasoningPolicyConfig`] inside a UTC window override.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningPolicyOverride {
    #[serde(default)]
    pub default_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub max_effort: Option<ReasoningEffort>,
    /// Omitted preserves the base cap; `"inherit"` or `null` clears it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_compaction_max_effort_override",
        serialize_with = "serialize_compaction_max_effort_override"
    )]
    pub compaction_max_effort: Option<Option<ReasoningEffort>>,
    #[serde(default)]
    pub tool_continuation_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub large_prompt_tokens: Option<u64>,
    #[serde(default)]
    pub large_prompt_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub quota_low_interval_pct: Option<f64>,
    #[serde(default)]
    pub quota_low_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub retry_step_down: Option<u8>,
    #[serde(default)]
    pub hedge_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub high_concurrency_threshold: Option<usize>,
    #[serde(default)]
    pub high_concurrency_max_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub max_thinking_budget_tokens: Option<u64>,
    #[serde(default)]
    pub bypass_on_strict: Option<bool>,

    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl ReasoningPolicyOverride {
    /// Merge configured fields over `base` (or [`ReasoningPolicyConfig::default()`]),
    /// preserving any base fields omitted from the override.
    pub fn apply_over(&self, base: Option<&ReasoningPolicyConfig>) -> ReasoningPolicyConfig {
        let mut merged = base.cloned().unwrap_or_default();
        if let Some(v) = self.default_effort {
            merged.default_effort = Some(v);
        }
        if let Some(v) = self.max_effort {
            merged.max_effort = Some(v);
        }
        if let Some(v) = self.compaction_max_effort {
            merged.compaction_max_effort = v;
        }
        if let Some(v) = self.tool_continuation_max_effort {
            merged.tool_continuation_max_effort = Some(v);
        }
        if let Some(v) = self.large_prompt_tokens {
            merged.large_prompt_tokens = Some(v);
        }
        if let Some(v) = self.large_prompt_max_effort {
            merged.large_prompt_max_effort = Some(v);
        }
        if let Some(v) = self.quota_low_interval_pct {
            merged.quota_low_interval_pct = Some(v);
        }
        if let Some(v) = self.quota_low_max_effort {
            merged.quota_low_max_effort = Some(v);
        }
        if let Some(v) = self.retry_step_down {
            merged.retry_step_down = v;
        }
        if let Some(v) = self.hedge_max_effort {
            merged.hedge_max_effort = Some(v);
        }
        if let Some(v) = self.high_concurrency_threshold {
            merged.high_concurrency_threshold = Some(v);
        }
        if let Some(v) = self.high_concurrency_max_effort {
            merged.high_concurrency_max_effort = Some(v);
        }
        if let Some(v) = self.max_thinking_budget_tokens {
            merged.max_thinking_budget_tokens = Some(v);
        }
        if let Some(v) = self.bypass_on_strict {
            merged.bypass_on_strict = v;
        }
        merged
    }
}

/// Time-of-day UTC window override for a [`TierGateConfig`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct TierGateWindowOverride {
    #[serde(rename = "startHourUtc", alias = "start_hour_utc")]
    pub start_hour_utc: u8,

    #[serde(rename = "endHourUtc", alias = "end_hour_utc")]
    pub end_hour_utc: u8,

    #[serde(default, rename = "maxPromptTokens", alias = "max_prompt_tokens")]
    pub max_prompt_tokens: Option<u64>,

    #[serde(
        default,
        rename = "maxPromptTokensAtFullQuota",
        alias = "max_prompt_tokens_at_full_quota"
    )]
    pub max_prompt_tokens_at_full_quota: Option<u64>,

    #[serde(
        default,
        rename = "minIntervalRemainingPct",
        alias = "min_interval_remaining_pct"
    )]
    pub min_interval_remaining_pct: Option<f64>,

    #[serde(
        default,
        rename = "minWeeklyRemainingPct",
        alias = "min_weekly_remaining_pct"
    )]
    pub min_weekly_remaining_pct: Option<f64>,

    #[serde(
        default,
        rename = "promoteMinIntervalRemainingPct",
        alias = "promote_min_interval_remaining_pct"
    )]
    pub promote_min_interval_remaining_pct: Option<f64>,

    #[serde(
        default,
        rename = "promoteMinWeeklyRemainingPct",
        alias = "promote_min_weekly_remaining_pct"
    )]
    pub promote_min_weekly_remaining_pct: Option<f64>,

    #[serde(
        default,
        rename = "promoteMinUrgencyPctPerHour",
        alias = "promote_min_urgency_pct_per_hour"
    )]
    pub promote_min_urgency_pct_per_hour: Option<f64>,

    #[serde(
        default,
        rename = "intervalResetTaperWindowMs",
        alias = "interval_reset_taper_window_ms"
    )]
    pub interval_reset_taper_window_ms: Option<u64>,

    #[serde(
        default,
        rename = "minIntervalRemainingPctAtReset",
        alias = "min_interval_remaining_pct_at_reset"
    )]
    pub min_interval_remaining_pct_at_reset: Option<f64>,

    #[serde(default, rename = "promoteToFront", alias = "promote_to_front")]
    pub promote_to_front: Option<bool>,

    #[serde(default, rename = "bypassOnDirect", alias = "bypass_on_direct")]
    pub bypass_on_direct: Option<bool>,

    #[serde(default, rename = "bypassOnStrict", alias = "bypass_on_strict")]
    pub bypass_on_strict: Option<bool>,

    #[serde(default, rename = "minPromptTokens", alias = "min_prompt_tokens")]
    pub min_prompt_tokens: Option<u64>,

    #[serde(default, rename = "maxMessageCount", alias = "max_message_count")]
    pub max_message_count: Option<usize>,

    #[serde(
        default,
        rename = "excludeToolContinuations",
        alias = "exclude_tool_continuations"
    )]
    pub exclude_tool_continuations: Option<bool>,

    #[serde(default, rename = "requireThinking", alias = "require_thinking")]
    pub require_thinking: Option<bool>,

    #[serde(default, rename = "excludeImages", alias = "exclude_images")]
    pub exclude_images: Option<bool>,

    #[serde(default, rename = "reasoningPolicy", alias = "reasoning_policy")]
    pub reasoning_policy: Option<ReasoningPolicyOverride>,

    /// Optional UTC weekdays this window applies to. Canonical 3-letter
    /// names (`mon`..`sun`), case-insensitive.
    #[serde(default, rename = "daysOfWeek", alias = "days_of_week")]
    pub days_of_week: Option<Vec<String>>,

    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl TierGateWindowOverride {
    pub fn matches_utc_hour(&self, utc_hour: u8) -> bool {
        if self.start_hour_utc == self.end_hour_utc {
            return false;
        }
        if self.start_hour_utc < self.end_hour_utc {
            utc_hour >= self.start_hour_utc && utc_hour < self.end_hour_utc
        } else {
            utc_hour >= self.start_hour_utc || utc_hour < self.end_hour_utc
        }
    }

    /// Match a UTC weekday and hour against this window.
    ///
    /// `daysOfWeek` constrains the weekday on which the window starts. For a
    /// wrap-around window, hours after midnight belong to the window that
    /// started on the previous weekday (for example Friday 10:00Z through
    /// Monday 01:00Z with `daysOfWeek: ["fri","sat","sun"]`). An absent or
    /// empty weekday list applies on every day.
    pub fn matches_utc_datetime(&self, weekday: chrono::Weekday, hour: u8) -> bool {
        if !self.matches_utc_hour(hour) {
            return false;
        }
        let Some(days) = self.days_of_week.as_ref().filter(|d| !d.is_empty()) else {
            return true;
        };
        let allowed = |day: chrono::Weekday| {
            days.iter()
                .any(|name| parse_utc_weekday(name).is_some_and(|parsed| parsed == day))
        };
        let target_day = if self.start_hour_utc < self.end_hour_utc || hour >= self.start_hour_utc {
            weekday
        } else {
            previous_weekday(weekday)
        };
        allowed(target_day)
    }
}

/// Parse a canonical three-letter UTC weekday name (`mon`..`sun`),
/// case-insensitively.
pub fn parse_utc_weekday(raw: &str) -> Option<chrono::Weekday> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mon" => Some(chrono::Weekday::Mon),
        "tue" => Some(chrono::Weekday::Tue),
        "wed" => Some(chrono::Weekday::Wed),
        "thu" => Some(chrono::Weekday::Thu),
        "fri" => Some(chrono::Weekday::Fri),
        "sat" => Some(chrono::Weekday::Sat),
        "sun" => Some(chrono::Weekday::Sun),
        _ => None,
    }
}

fn previous_weekday(weekday: chrono::Weekday) -> chrono::Weekday {
    use chrono::Weekday;
    match weekday {
        Weekday::Mon => Weekday::Sun,
        Weekday::Tue => Weekday::Mon,
        Weekday::Wed => Weekday::Tue,
        Weekday::Thu => Weekday::Wed,
        Weekday::Fri => Weekday::Thu,
        Weekday::Sat => Weekday::Fri,
        Weekday::Sun => Weekday::Sat,
    }
}

/// Resolved [`TierGateConfig`] parameters for a single UTC hour.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveTierGate<'a> {
    pub max_prompt_tokens: Option<u64>,
    pub max_prompt_tokens_at_full_quota: Option<u64>,
    pub quota_source: Option<&'a str>,
    pub min_interval_remaining_pct: Option<f64>,
    pub min_weekly_remaining_pct: Option<f64>,
    pub promote_min_interval_remaining_pct: Option<f64>,
    pub promote_min_weekly_remaining_pct: Option<f64>,
    pub promote_min_urgency_pct_per_hour: Option<f64>,
    pub interval_reset_taper_window_ms: Option<u64>,
    pub min_interval_remaining_pct_at_reset: Option<f64>,
    pub bypass_on_direct: bool,
    pub bypass_on_strict: bool,
    pub promote_to_front: bool,
    pub min_prompt_tokens: Option<u64>,
    pub max_message_count: Option<usize>,
    pub exclude_tool_continuations: bool,
    pub require_thinking: bool,
    pub exclude_images: bool,
    pub reasoning_policy: Option<ReasoningPolicyConfig>,
}

/// Per-tier context and quota-reserve gate evaluated during candidate selection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TierGateConfig {
    #[serde(default, rename = "maxPromptTokens", alias = "max_prompt_tokens")]
    pub max_prompt_tokens: Option<u64>,

    #[serde(
        default,
        rename = "maxPromptTokensAtFullQuota",
        alias = "max_prompt_tokens_at_full_quota"
    )]
    pub max_prompt_tokens_at_full_quota: Option<u64>,

    #[serde(default, rename = "quotaSource", alias = "quota_source")]
    pub quota_source: Option<String>,

    #[serde(
        default,
        rename = "minIntervalRemainingPct",
        alias = "min_interval_remaining_pct"
    )]
    pub min_interval_remaining_pct: Option<f64>,

    #[serde(
        default,
        rename = "minWeeklyRemainingPct",
        alias = "min_weekly_remaining_pct"
    )]
    pub min_weekly_remaining_pct: Option<f64>,

    #[serde(
        default,
        rename = "promoteMinIntervalRemainingPct",
        alias = "promote_min_interval_remaining_pct"
    )]
    pub promote_min_interval_remaining_pct: Option<f64>,

    #[serde(
        default,
        rename = "promoteMinWeeklyRemainingPct",
        alias = "promote_min_weekly_remaining_pct"
    )]
    pub promote_min_weekly_remaining_pct: Option<f64>,

    #[serde(
        default,
        rename = "promoteMinUrgencyPctPerHour",
        alias = "promote_min_urgency_pct_per_hour"
    )]
    pub promote_min_urgency_pct_per_hour: Option<f64>,

    #[serde(
        default,
        rename = "intervalResetTaperWindowMs",
        alias = "interval_reset_taper_window_ms"
    )]
    pub interval_reset_taper_window_ms: Option<u64>,

    #[serde(
        default,
        rename = "minIntervalRemainingPctAtReset",
        alias = "min_interval_remaining_pct_at_reset"
    )]
    pub min_interval_remaining_pct_at_reset: Option<f64>,

    #[serde(
        default = "default_true",
        rename = "bypassOnDirect",
        alias = "bypass_on_direct"
    )]
    pub bypass_on_direct: bool,

    #[serde(
        default = "default_true",
        rename = "bypassOnStrict",
        alias = "bypass_on_strict"
    )]
    pub bypass_on_strict: bool,

    #[serde(default, rename = "promoteToFront", alias = "promote_to_front")]
    pub promote_to_front: bool,

    #[serde(default, rename = "minPromptTokens", alias = "min_prompt_tokens")]
    pub min_prompt_tokens: Option<u64>,

    #[serde(default, rename = "maxMessageCount", alias = "max_message_count")]
    pub max_message_count: Option<usize>,

    #[serde(
        default,
        rename = "excludeToolContinuations",
        alias = "exclude_tool_continuations"
    )]
    pub exclude_tool_continuations: bool,

    #[serde(default, rename = "requireThinking", alias = "require_thinking")]
    pub require_thinking: bool,

    #[serde(default, rename = "excludeImages", alias = "exclude_images")]
    pub exclude_images: bool,

    #[serde(default, rename = "windowOverrides", alias = "window_overrides")]
    pub window_overrides: Vec<TierGateWindowOverride>,

    #[serde(default, rename = "reasoningPolicy", alias = "reasoning_policy")]
    pub reasoning_policy: Option<ReasoningPolicyConfig>,

    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl TierGateConfig {
    pub fn effective_at_utc_hour(&self, utc_hour: u8) -> EffectiveTierGate<'_> {
        let ov = self
            .window_overrides
            .iter()
            .find(|ov| ov.matches_utc_hour(utc_hour));
        self.effective_with_override(ov)
    }

    /// Resolve gate parameters for a concrete UTC weekday and hour, honoring
    /// `daysOfWeek` restrictions on window overrides.
    pub fn effective_at_utc_datetime(
        &self,
        weekday: chrono::Weekday,
        utc_hour: u8,
    ) -> EffectiveTierGate<'_> {
        let ov = self
            .window_overrides
            .iter()
            .find(|ov| ov.matches_utc_datetime(weekday, utc_hour));
        self.effective_with_override(ov)
    }

    fn effective_with_override(
        &self,
        ov: Option<&TierGateWindowOverride>,
    ) -> EffectiveTierGate<'_> {
        let mut eff = EffectiveTierGate {
            max_prompt_tokens: ov
                .and_then(|o| o.max_prompt_tokens)
                .or(self.max_prompt_tokens),
            max_prompt_tokens_at_full_quota: ov
                .and_then(|o| o.max_prompt_tokens_at_full_quota)
                .or(self.max_prompt_tokens_at_full_quota),
            quota_source: self.quota_source.as_deref(),
            min_interval_remaining_pct: ov
                .and_then(|o| o.min_interval_remaining_pct)
                .or(self.min_interval_remaining_pct),
            min_weekly_remaining_pct: ov
                .and_then(|o| o.min_weekly_remaining_pct)
                .or(self.min_weekly_remaining_pct),
            promote_min_interval_remaining_pct: ov
                .and_then(|o| o.promote_min_interval_remaining_pct)
                .or(self.promote_min_interval_remaining_pct),
            promote_min_weekly_remaining_pct: ov
                .and_then(|o| o.promote_min_weekly_remaining_pct)
                .or(self.promote_min_weekly_remaining_pct),
            promote_min_urgency_pct_per_hour: ov
                .and_then(|o| o.promote_min_urgency_pct_per_hour)
                .or(self.promote_min_urgency_pct_per_hour),
            interval_reset_taper_window_ms: ov
                .and_then(|o| o.interval_reset_taper_window_ms)
                .or(self.interval_reset_taper_window_ms),
            min_interval_remaining_pct_at_reset: ov
                .and_then(|o| o.min_interval_remaining_pct_at_reset)
                .or(self.min_interval_remaining_pct_at_reset),
            bypass_on_direct: ov
                .and_then(|o| o.bypass_on_direct)
                .unwrap_or(self.bypass_on_direct),
            bypass_on_strict: ov
                .and_then(|o| o.bypass_on_strict)
                .unwrap_or(self.bypass_on_strict),
            promote_to_front: ov
                .and_then(|o| o.promote_to_front)
                .unwrap_or(self.promote_to_front),
            min_prompt_tokens: ov
                .and_then(|o| o.min_prompt_tokens)
                .or(self.min_prompt_tokens),
            max_message_count: ov
                .and_then(|o| o.max_message_count)
                .or(self.max_message_count),
            exclude_tool_continuations: ov
                .and_then(|o| o.exclude_tool_continuations)
                .unwrap_or(self.exclude_tool_continuations),
            require_thinking: ov
                .and_then(|o| o.require_thinking)
                .unwrap_or(self.require_thinking),
            exclude_images: ov
                .and_then(|o| o.exclude_images)
                .unwrap_or(self.exclude_images),
            reasoning_policy: self.reasoning_policy.clone(),
        };
        if let Some(ov_rp) = ov.and_then(|o| o.reasoning_policy.as_ref()) {
            eff.reasoning_policy = Some(ov_rp.apply_over(eff.reasoning_policy.as_ref()));
        }
        eff
    }
}

impl Default for TierGateConfig {
    fn default() -> Self {
        Self {
            max_prompt_tokens: None,
            max_prompt_tokens_at_full_quota: None,
            quota_source: None,
            min_interval_remaining_pct: None,
            min_weekly_remaining_pct: None,
            promote_min_interval_remaining_pct: None,
            promote_min_weekly_remaining_pct: None,
            promote_min_urgency_pct_per_hour: None,
            interval_reset_taper_window_ms: None,
            min_interval_remaining_pct_at_reset: None,
            bypass_on_direct: default_true(),
            bypass_on_strict: default_true(),
            promote_to_front: false,
            min_prompt_tokens: None,
            max_message_count: None,
            exclude_tool_continuations: false,
            require_thinking: false,
            exclude_images: false,
            window_overrides: Vec::new(),
            reasoning_policy: None,
            unknown_fields: BTreeMap::new(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_quota_poll_interval_ms() -> u64 {
    60_000
}

fn default_quota_stale_after_ms() -> u64 {
    300_000
}

fn default_quota_request_timeout_ms() -> u64 {
    5_000
}

/// Per-tier retry limits and backoff configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TierRetryConfig {
    /// Maximum number of retry attempts for this tier.
    #[serde(default = "default_max_retries")]
    pub max_retries: usize,

    /// Base backoff delay in milliseconds.
    #[serde(default = "default_base_backoff_ms")]
    pub base_backoff_ms: u64,

    /// Backoff multiplier per attempt.
    #[serde(default = "default_backoff_multiplier")]
    pub backoff_multiplier: f64,

    /// Maximum backoff delay in milliseconds.
    #[serde(default = "default_max_backoff_ms")]
    pub max_backoff_ms: u64,

    /// Maximum time to wait for the first useful SSE frame after upstream headers arrive.
    #[serde(
        default = "default_stream_first_event_timeout_ms",
        alias = "streamFirstEventTimeoutMs"
    )]
    pub stream_first_event_timeout_ms: u64,

    /// Maximum idle time between useful SSE frames once streaming has started.
    #[serde(
        default = "default_stream_idle_timeout_ms",
        alias = "streamIdleTimeoutMs"
    )]
    pub stream_idle_timeout_ms: u64,
}

/// Router-level retry sweep configuration ("hold the request open" mode).
///
/// By default, once every tier in the cascade has failed, the router
/// immediately synthesizes a 429 (all rate-limited) or 503 (other failures)
/// and the client harness runs its own retry loop, which eventually gives up
/// and kills the session's message.
///
/// With sweeps enabled, the router instead keeps the client's HTTP request
/// in flight and re-cascades the entire tier list after a cooldown. The
/// harness never observes the failure; it only sees elevated latency. This
/// trades strict fail-fast semantics for maximum message survival, which is
/// the right trade for long-lived agent sessions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrySweepConfig {
    /// Enable held-request re-cascading. Default: false (legacy fail-fast).
    #[serde(default)]
    pub enabled: bool,

    /// Additional full-cascade sweeps after the first one before giving up.
    /// 0 means unlimited (sweep until success, a deterministic rejection of
    /// every tier, or `max_hold_ms`).
    #[serde(default)]
    #[serde(rename = "maxSweeps")]
    pub max_sweeps: usize,

    /// Minimum cooldown between sweeps, in milliseconds. When the last sweep
    /// produced a Retry-After hint, the cooldown stretches to that hint
    /// (capped at 60s to match the rate-limit tracker's backoff ceiling).
    #[serde(default = "default_sweep_cooldown_ms")]
    #[serde(rename = "sweepCooldownMs")]
    pub sweep_cooldown_ms: u64,

    /// Wall-clock cap on how long a single request may be held open, in
    /// milliseconds. When exceeded, the next exhausted sweep synthesizes the
    /// 429/503 as usual. 0 is an explicit unlimited opt-in; an omitted value
    /// uses the bounded 60-second default.
    #[serde(default = "default_max_hold_ms")]
    #[serde(rename = "maxHoldMs")]
    pub max_hold_ms: u64,

    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl Default for RetrySweepConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_sweeps: 0,
            sweep_cooldown_ms: default_sweep_cooldown_ms(),
            max_hold_ms: default_max_hold_ms(),
            unknown_fields: BTreeMap::new(),
        }
    }
}

fn default_sweep_cooldown_ms() -> u64 {
    2000
}

fn default_max_hold_ms() -> u64 {
    60_000
}

/// Percentage of active client requests allowed as global retries, with a
/// floor of three. `0` disables retries entirely.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RetryBudgetConfig {
    /// Percent from 0..=100. Default 20; 0 disables retries.
    #[serde(default = "default_retry_budget_percent")]
    pub percent: u8,
}

/// Conversation-provider stickiness configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StickySessionsConfig {
    /// Keep fallback conversations on their last successful provider family
    /// while eligible. Disabled by default pending live verification.
    #[serde(default)]
    pub enabled: bool,

    /// TTL for a remembered provider family, in milliseconds.
    #[serde(default = "default_sticky_ttl_ms")]
    #[serde(rename = "ttlMs")]
    pub ttl_ms: u64,

    #[serde(flatten, default, skip_serializing)]
    pub unknown_fields: BTreeMap<String, serde_json::Value>,
}

impl Default for StickySessionsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ttl_ms: default_sticky_ttl_ms(),
            unknown_fields: BTreeMap::new(),
        }
    }
}

fn default_sticky_ttl_ms() -> u64 {
    3_600_000
}

/// Tail-latency hedging configuration.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct HedgingConfig {
    /// Launch one fallback attempt when the primary has not produced a usable
    /// first result before `ttft_threshold_ms`. Disabled by default.
    #[serde(default)]
    pub enabled: bool,

    /// Hedge threshold in milliseconds. Must be greater than zero when enabled.
    #[serde(default = "default_hedge_threshold_ms")]
    #[serde(rename = "ttftThresholdMs")]
    pub ttft_threshold_ms: u64,
}

impl Default for HedgingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ttft_threshold_ms: default_hedge_threshold_ms(),
        }
    }
}

fn default_hedge_threshold_ms() -> u64 {
    10_000
}

impl Default for RetryBudgetConfig {
    fn default() -> Self {
        Self {
            percent: default_retry_budget_percent(),
        }
    }
}

fn default_retry_budget_percent() -> u8 {
    20
}

/// Request batching configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchingConfig {
    /// Maximum number of requests to buffer before sending a batch.
    #[serde(default = "default_batching_max_requests")]
    pub max_requests: usize,

    /// Maximum time in milliseconds to wait before sending a batch, even if not full.
    #[serde(default = "default_batching_max_latency_ms")]
    pub max_latency_ms: u64,
}

impl Default for TierRetryConfig {
    fn default() -> Self {
        Self {
            max_retries: default_max_retries(),
            base_backoff_ms: default_base_backoff_ms(),
            backoff_multiplier: default_backoff_multiplier(),
            max_backoff_ms: default_max_backoff_ms(),
            stream_first_event_timeout_ms: default_stream_first_event_timeout_ms(),
            stream_idle_timeout_ms: default_stream_idle_timeout_ms(),
        }
    }
}

impl TierRetryConfig {
    /// Calculate backoff duration for a given attempt (0-indexed).
    #[allow(dead_code)]
    pub fn backoff_duration(&self, attempt: usize) -> std::time::Duration {
        let delay_ms = (self.base_backoff_ms as f64) * self.backoff_multiplier.powi(attempt as i32);
        let clamped_ms = delay_ms.min(self.max_backoff_ms as f64) as u64;
        std::time::Duration::from_millis(clamped_ms)
    }

    /// Calculate backoff duration scaled by the tier's EWMA latency.
    ///
    /// The backoff is dynamically adjusted based on the ratio of the tier's
    /// observed latency to a reference baseline. This allows faster tiers to
    /// retry more aggressively while slowing down retries for degraded tiers.
    ///
    /// # Formula
    /// ```text
    /// scaled_backoff = base_backoff * multiplier^attempt * latency_factor
    ///
    /// latency_factor = max(0.5, min(3.0, ewma / baseline_ewma))
    ///
    /// where baseline_ewma = 1.0 second (configurable via reference_latency_ms)
    /// ```
    ///
    /// # Arguments
    /// * `attempt` - Retry attempt index (0-indexed)
    /// * `ewma_secs` - The tier's current EWMA latency in seconds, if available
    ///
    /// # Returns
    /// The scaled backoff duration, clamped to `[base_backoff_ms, max_backoff_ms]`
    pub fn backoff_duration_with_ewma(
        &self,
        attempt: usize,
        ewma_secs: Option<f64>,
    ) -> std::time::Duration {
        // Base exponential backoff
        let base_delay_ms =
            (self.base_backoff_ms as f64) * self.backoff_multiplier.powi(attempt as i32);

        // Apply latency scaling if we have EWMA data
        let scaled_delay_ms = match ewma_secs {
            Some(ewma) if ewma > 0.0 => {
                // Convert EWMA to milliseconds for comparison
                let ewma_ms = ewma * 1000.0;

                // Calculate scaling factor relative to a 1-second baseline
                // Faster tiers (<500ms) get 0.5x scaling
                // Normal tiers (~1s) get 1.0x scaling
                // Slower tiers (>2s) get up to 3.0x scaling
                let reference_ms = 1000.0; // 1-second baseline
                let latency_factor = (ewma_ms / reference_ms).clamp(0.5, 3.0);

                base_delay_ms * latency_factor
            }
            _ => base_delay_ms,
        };

        // Clamp to max backoff, and floor at 0.5x of base (fast tier minimum)
        let clamped_ms = scaled_delay_ms.min(self.max_backoff_ms as f64);
        let min_backoff = self.base_backoff_ms as f64 * 0.5;

        std::time::Duration::from_millis(clamped_ms.max(min_backoff) as u64)
    }

    pub fn stream_first_event_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.stream_first_event_timeout_ms)
    }

    pub fn stream_idle_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.stream_idle_timeout_ms)
    }
}

fn default_max_retries() -> usize {
    3
}

fn default_base_backoff_ms() -> u64 {
    100
}

fn default_backoff_multiplier() -> f64 {
    2.0
}

fn default_max_backoff_ms() -> u64 {
    10000
}

fn default_stream_first_event_timeout_ms() -> u64 {
    120000
}

fn default_stream_idle_timeout_ms() -> u64 {
    120000
}

fn default_batching_max_requests() -> usize {
    16
}

fn default_batching_max_latency_ms() -> u64 {
    100
}

fn default_redis_prefix() -> String {
    "ccr-rust:persistence:v1".to_string()
}

fn default_gp_max_candidates() -> usize {
    // Matches the vendored GP encoder's bounded backend capacity. Keeping this
    // literal here avoids making config parsing depend on the optional crate.
    32
}

fn default_gp_buffer_capacity() -> usize {
    500
}

fn default_gp_min_observations() -> usize {
    40
}

fn default_gp_refit_interval() -> usize {
    200
}

fn default_gp_ucb_kappa() -> f32 {
    2.0
}

fn default_gp_nugget() -> f32 {
    1e-4
}

fn default_gp_prior_mean() -> f32 {
    0.5
}

fn default_gp_prior_variance() -> f32 {
    0.25
}

fn default_gp_epsilon() -> f32 {
    0.1
}

/// Tests for EWMA-aware backoff scaling.
#[cfg(test)]
mod backoff_tests {
    use super::*;

    fn default_retry_config() -> TierRetryConfig {
        TierRetryConfig::default()
    }

    #[test]
    fn retry_sweeps_absent_means_disabled() {
        let router: RouterConfig = serde_json::from_str(r#"{"default": "p,m"}"#).unwrap();
        assert!(!router.retry_sweeps.enabled);
        assert_eq!(router.retry_sweeps.max_sweeps, 0);
        assert_eq!(router.retry_sweeps.max_hold_ms, 60_000);
        // Cooldown still parses to its default so enabling later needs no
        // other fields.
        assert_eq!(router.retry_sweeps.sweep_cooldown_ms, 2000);
    }

    #[test]
    fn retry_sweeps_parses_camel_case_block() {
        let router: RouterConfig = serde_json::from_str(
            r#"{"default": "p,m", "retrySweeps": {"enabled": true, "maxSweeps": 5, "sweepCooldownMs": 500, "maxHoldMs": 600000}}"#,
        )
        .unwrap();
        assert!(router.retry_sweeps.enabled);
        assert_eq!(router.retry_sweeps.max_sweeps, 5);
        assert_eq!(router.retry_sweeps.sweep_cooldown_ms, 500);
        assert_eq!(router.retry_sweeps.max_hold_ms, 600000);
    }

    #[test]
    fn retry_sweeps_enabled_alone_uses_bounded_default() {
        let router: RouterConfig =
            serde_json::from_str(r#"{"default": "p,m", "retrySweeps": {"enabled": true}}"#)
                .unwrap();
        assert!(router.retry_sweeps.enabled);
        assert_eq!(router.retry_sweeps.max_sweeps, 0);
        assert_eq!(router.retry_sweeps.max_hold_ms, 60_000);
        assert_eq!(router.retry_sweeps.sweep_cooldown_ms, 2000);
    }

    #[test]
    fn retry_sweeps_zero_hold_is_explicit_unlimited_opt_in() {
        let router: RouterConfig = serde_json::from_str(
            r#"{"default": "p,m", "retrySweeps": {"enabled": true, "maxHoldMs": 0}}"#,
        )
        .unwrap();
        assert_eq!(router.retry_sweeps.max_hold_ms, 0);
    }

    #[test]
    fn request_deadline_absent_means_disabled() {
        let router: RouterConfig = serde_json::from_str(r#"{"default": "p,m"}"#).unwrap();
        assert_eq!(router.request_deadline_ms, 0);
    }

    #[test]
    fn request_deadline_parses_camel_case_field() {
        let router: RouterConfig =
            serde_json::from_str(r#"{"default": "p,m", "requestDeadlineMs": 1800000}"#).unwrap();
        assert_eq!(router.request_deadline_ms, 1_800_000);
    }

    #[test]
    fn request_deadline_zero_is_explicit_disabled() {
        let router: RouterConfig =
            serde_json::from_str(r#"{"default": "p,m", "requestDeadlineMs": 0}"#).unwrap();
        assert_eq!(router.request_deadline_ms, 0);
    }

    #[test]
    fn ewma_backoff_no_ewma_uses_base() {
        let config = default_retry_config();
        let duration = config.backoff_duration_with_ewma(0, None);
        // Without EWMA, should fall back to standard exponential backoff
        assert_eq!(duration.as_millis(), 100);
    }

    #[test]
    fn ewma_backoff_fast_tier_scales_down() {
        let config = default_retry_config();
        // Fast tier: 300ms EWMA (should scale down by 0.5x)
        let duration = config.backoff_duration_with_ewma(0, Some(0.3));
        assert_eq!(duration.as_millis(), 50); // 100ms * 0.5
    }

    #[test]
    fn ewma_backoff_normal_tier_no_scaling() {
        let config = default_retry_config();
        // Normal tier: 1.0s EWMA (baseline, 1.0x scaling)
        let duration = config.backoff_duration_with_ewma(0, Some(1.0));
        assert_eq!(duration.as_millis(), 100); // 100ms * 1.0
    }

    #[test]
    fn ewma_backoff_slow_tier_scales_up() {
        let config = default_retry_config();
        // Slow tier: 2.5s EWMA (should scale up by 2.5x)
        let duration = config.backoff_duration_with_ewma(0, Some(2.5));
        assert_eq!(duration.as_millis(), 250); // 100ms * 2.5
    }

    #[test]
    fn ewma_backoff_very_slow_tier_clamped_to_max() {
        let config = default_retry_config();
        // Very slow tier: 5.0s EWMA (would be 5.0x, but clamped to 3.0x)
        let duration = config.backoff_duration_with_ewma(0, Some(5.0));
        assert_eq!(duration.as_millis(), 300); // 100ms * 3.0 (clamped)
    }

    #[test]
    fn ewma_backoff_respects_max_backoff() {
        let config = TierRetryConfig {
            max_retries: 5,
            base_backoff_ms: 100,
            backoff_multiplier: 2.0,
            max_backoff_ms: 500,
            stream_first_event_timeout_ms: default_stream_first_event_timeout_ms(),
            stream_idle_timeout_ms: default_stream_idle_timeout_ms(),
        };
        // Even with slow tier scaling, should clamp to max
        let duration = config.backoff_duration_with_ewma(2, Some(5.0));
        // Base: 100 * 2^2 = 400, scaled by 3.0 = 1200, clamped to 500
        assert_eq!(duration.as_millis(), 500);
    }

    #[test]
    fn ewma_backoff_exponential_growth_with_scaling() {
        let config = default_retry_config();
        // Tier with 2.0s EWMA (2.0x scaling)
        let d0 = config.backoff_duration_with_ewma(0, Some(2.0));
        let d1 = config.backoff_duration_with_ewma(1, Some(2.0));
        let d2 = config.backoff_duration_with_ewma(2, Some(2.0));

        // Attempt 0: 100ms * 1 * 2.0 = 200ms
        assert_eq!(d0.as_millis(), 200);
        // Attempt 1: 100ms * 2 * 2.0 = 400ms
        assert_eq!(d1.as_millis(), 400);
        // Attempt 2: 100ms * 4 * 2.0 = 800ms
        assert_eq!(d2.as_millis(), 800);
    }

    #[test]
    fn ewma_backoff_never_below_base() {
        let config = default_retry_config();
        // Very fast tier (0.1s EWMA) would scale to 0.1x, but floors at 0.5x base
        let duration = config.backoff_duration_with_ewma(0, Some(0.1));
        assert_eq!(duration.as_millis(), 50); // 50ms = 0.5 * base_backoff_ms (floor)
    }

    #[test]
    fn ewma_backoff_zero_ewma_uses_base() {
        let config = default_retry_config();
        // Zero EWMA shouldn't cause division or scaling issues
        let duration = config.backoff_duration_with_ewma(0, Some(0.0));
        assert_eq!(duration.as_millis(), 100); // Falls back to base
    }

    #[test]
    fn gp_routing_defaults_disabled() {
        let router: RouterConfig = serde_json::from_str(
            r#"{
            "default": "mock,m"
        }"#,
        )
        .expect("parse RouterConfig");

        assert!(!router.gp_routing.enabled);
        assert_eq!(router.gp_routing.max_candidates, 32);
        assert_eq!(router.gp_routing.acquisition, GpAcquisitionStrategy::Ucb);
    }

    #[test]
    fn gp_routing_parses_custom_values() {
        let router: RouterConfig = serde_json::from_str(
            r#"{
            "default": "mock,m",
            "gpRouting": {
                "enabled": true,
                "maxCandidates": 6,
                "minObservations": 12,
                "refitInterval": 50,
                "ucbKappa": 1.25,
                "acquisition": "thompson"
            }
        }"#,
        )
        .expect("parse RouterConfig");

        assert!(router.gp_routing.enabled);
        assert_eq!(router.gp_routing.max_candidates, 6);
        assert_eq!(router.gp_routing.min_observations, 12);
        assert_eq!(router.gp_routing.refit_interval, 50);
        assert!((router.gp_routing.ucb_kappa - 1.25).abs() < f32::EPSILON);
        assert_eq!(
            router.gp_routing.acquisition,
            GpAcquisitionStrategy::Thompson
        );
    }
}
