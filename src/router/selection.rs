// SPDX-License-Identifier: AGPL-3.0-or-later

//! Candidate selection for one request.
//!
//! This is the single place that turns the configured tier chain plus the
//! client's resolved model into the ordered candidate list. Strict requests
//! collapse to one route here; ordinary direct pins are reordered but retain
//! the rest of the chain as fallback.

use tracing::{debug, info};

use crate::config::Config;
use crate::routing::EwmaTracker;

use super::strict_model::ResolvedModel;

/// Build the ordered candidate list and the pinned-prefix length.
pub(super) fn candidate_order(
    config: &Config,
    ewma_tracker: &EwmaTracker,
    tiers: &[String],
    resolved_model: &ResolvedModel,
) -> (Vec<(String, String)>, usize) {
    let strict_model = resolved_model.strict.is_some();

    // strictTierOrder keeps the configured tier list as a strict preference
    // chain (first tier serves unless it fails, then the next in order)
    // instead of EWMA-weighted reordering, which redistributes traffic by
    // measured latency and shuffles equal/unmeasured tiers — fine for
    // load-balanced peers, wrong for a deliberate quality-ordered fallback
    // chain where a faster cheap model must not preempt a preferred one.
    let mut ordered = if strict_model {
        Vec::new()
    } else if config.router().strict_tier_order {
        let strict_order: Vec<(String, String)> = tiers
            .iter()
            .map(|t| (t.clone(), config.backend_abbreviation_with_config(t)))
            .collect();
        debug!(order = ?strict_order.iter().map(|(_, name)| name.clone()).collect::<Vec<_>>(), "tier routing order (strict)");
        strict_order
    } else {
        ewma_tracker.sort_tiers_with_config(tiers, config)
    };
    let mut pinned_prefix_len = 0_usize;

    if let Some(strict_route) = resolved_model.strict.clone() {
        // Exact-model contract: one candidate, no chain. Same-tier retries
        // and retry sweeps still apply, but no other provider or model can
        // answer this request.
        ordered = vec![(strict_route.route, strict_route.tier_name)];
        pinned_prefix_len = 1;
        info!(
            requested_model = %resolved_model.requested_model,
            "Strict model routing: fallback disabled"
        );
    } else if !config.router().ignore_direct && resolved_model.requested_model.contains(',') {
        // Explicit provider,model - find matching tier and prioritize it
        if let Some(pos) = ordered
            .iter()
            .position(|(tier, _)| tier == &resolved_model.requested_model)
        {
            // Move the requested tier to the front
            let target = ordered.remove(pos);
            ordered.insert(0, target);
            pinned_prefix_len = pinned_prefix_len.max(1);
            info!(
                "Direct routing: {} moved to front",
                resolved_model.requested_model
            );
        } else {
            // Requested model not in tiers - try it directly as a single-tier request
            let tier_name =
                config.backend_abbreviation_with_config(&resolved_model.requested_model);
            ordered = vec![(resolved_model.requested_model.clone(), tier_name)];
            pinned_prefix_len = pinned_prefix_len.max(1);
            info!(
                "Direct routing: {} (not in tier list)",
                resolved_model.requested_model
            );
        }
    } else if config.router().ignore_direct && resolved_model.requested_model.contains(',') {
        info!(
            "Ignoring direct routing request for {} (ignoreDirect=true)",
            resolved_model.requested_model
        );
    }

    (ordered, pinned_prefix_len)
}
