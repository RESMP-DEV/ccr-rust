import copy
import hashlib
import json
import os
import plistlib
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
import unittest.mock
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import ccr_fallback_policy as policy


class PolicyTests(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.policy: dict[str, Any] = {
            "version": 1,
            "routes": ["fast,x", "fast,y", "full,z", "last,k"],
            "providers": [{"name": "last", "models": ["k"], "api_key": "${LAST_KEY}"}],
            "consumers": {
                "worker.json": {"primary": "fast,x"},
                "interactive.json": {"primary": "full,z"},
            },
        }
        self.config: dict[str, Any] = {
            "Providers": [
                {"name": "fast", "models": ["x", "y"]},
                {"name": "full", "models": ["z"]},
            ],
            "Router": {
                "default": "full,z",
                "retrySweeps": {"enabled": True, "maxHoldMs": 12345},
                "modelAliases": {"outside": "unrelated,model"},
            },
            "PORT": 1234,
        }
        self.write_policy()
        for name in self.policy["consumers"]:
            policy.atomic_json(self.root / name, self.config)

    def write_policy(self) -> None:
        policy.atomic_json(self.root / "fallback-policy.json", self.policy)

    def test_sync_takes_pre_write_recovery_snapshot_only_when_writing(self) -> None:
        with (
            unittest.mock.patch("ccr_recovery.pre_snapshot") as pre,
            unittest.mock.patch.object(
                policy, "should_recovery_snapshot", lambda _: True
            ),
        ):
            policy.sync(self.root)
        self.assertTrue(pre.called)
        self.assertEqual(pre.call_args.kwargs.get("label"), "pre-sync")
        pre.reset_mock()
        policy.sync(self.root, check=True)
        self.assertFalse(pre.called)

    def test_module_imports_on_the_launchd_system_python(self) -> None:
        interpreter = Path("/usr/bin/python3")
        if not interpreter.is_file():
            self.skipTest("macOS system Python unavailable")
        script = Path(__file__).with_name("ccr_fallback_policy.py")
        completed = subprocess.run(
            [
                str(interpreter),
                "-c",
                (
                    "import os, sys; sys.path.insert(0, os.environ['SCRIPTS']); "
                    "import ccr_fallback_policy"
                ),
            ],
            capture_output=True,
            text=True,
            check=False,
            timeout=10,
            env={
                "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
                "SCRIPTS": str(script.parent),
            },
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)

    def test_missing_recovery_module_does_not_block_sync(self) -> None:
        with (
            unittest.mock.patch.dict(sys.modules, {"ccr_recovery": None}),
            unittest.mock.patch.object(
                policy, "should_recovery_snapshot", lambda _: True
            ),
            unittest.mock.patch("sys.stderr") as stderr,
        ):
            result = policy.sync(self.root)
        self.assertTrue(result["changed"])
        output = "".join(call.args[0] for call in stderr.write.call_args_list)
        self.assertIn("pre-write snapshot failed to launch", output)

    def test_shared_edit_reaches_all_consumers_without_losing_primary_or_limits(
        self,
    ) -> None:
        policy.sync(self.root)
        self.policy["routes"][0:2] = ["fast,y", "fast,x"]
        self.write_policy()
        self.assertEqual(policy.main(["check", "--root", str(self.root), "--json"]), 1)
        result = policy.sync(self.root)
        self.assertEqual(
            result["consumers"]["interactive.json"],
            ["full,z", "fast,y", "fast,x", "last,k"],
        )
        self.assertEqual(
            result["consumers"]["worker.json"], ["fast,x", "fast,y", "full,z", "last,k"]
        )
        for name, settings in self.policy["consumers"].items():
            config = policy.read_json(self.root / name)
            self.assertEqual(config["Router"]["retrySweeps"]["maxHoldMs"], 12345)
            self.assertEqual(
                config["Router"]["modelAliases"],
                {
                    "x": "fast,x",
                    "y": "fast,y",
                    "z": "full,z",
                    "k": "last,k",
                    "ccr-primary": settings["primary"],
                },
                "aliases outside the active chain are pruned, every"
                " unambiguous tier id is derived as an alias so advertised"
                " bare ids stay routable, and ccr-primary tracks each"
                " consumer's primary tier",
            )
            self.assertEqual(config["PORT"], 1234)
        self.assertFalse(policy.sync(self.root, check=True)["changed"])

    def test_invalid_consumer_prevents_all_writes(self) -> None:
        before = (self.root / "worker.json").read_bytes()
        incompatible = copy.deepcopy(self.config)
        incompatible["Router"]["topK"] = 1
        policy.atomic_json(self.root / "interactive.json", incompatible)
        with self.assertRaises(ValueError):
            policy.sync(self.root)
        self.assertEqual((self.root / "worker.json").read_bytes(), before)
        for override in ({"sweepCooldownMs": 0}, {"maxHoldMs": -1}, {"enabled": "yes"}):
            incompatible = copy.deepcopy(self.config)
            incompatible["Router"]["retrySweeps"].update(override)
            policy.atomic_json(self.root / "interactive.json", incompatible)
            with self.assertRaises(ValueError):
                policy.sync(self.root)
            self.assertEqual((self.root / "worker.json").read_bytes(), before)
        policy.atomic_json(self.root / "interactive.json", self.config)
        self.policy["consumers"]["interactive.json"]["primary"] = "missing,model"
        self.write_policy()
        with self.assertRaises(ValueError):
            policy.sync(self.root)
        self.assertEqual((self.root / "worker.json").read_bytes(), before)

    def test_final_fallback_cannot_be_promoted_by_extra_routes(self) -> None:
        self.policy["consumers"]["worker.json"]["additional_routes"] = [
            "fast,y",
        ]
        # Duplicate existing routes are harmless and cannot reorder the final fallback.
        result = policy.derive(self.config, self.policy, "worker.json")
        self.assertEqual(result["Router"]["tiers"][-1], "last,k")
        self.policy["consumers"]["worker.json"]["primary"] = "last,k"
        with self.assertRaises(ValueError):
            policy.derive(self.config, self.policy, "worker.json")

    def test_credentials_are_references_and_loaded_only_when_needed(self) -> None:
        source = copy.deepcopy(self.policy)
        source["providers"][0]["api_key"] = "literal-secret"
        with self.assertRaises(ValueError):
            policy.derive(self.config, source, "worker.json")
        path = self.root / "credentials.json"
        policy.atomic_json(
            path, {"LAST_KEY": "private-example", "UNRELATED_SECRET": "unused"}
        )
        path.chmod(0o600)
        config = policy.derive(self.config, self.policy, "worker.json")
        env = policy.credential_environment(config, path)
        self.assertEqual(env["LAST_KEY"], "private-example")
        self.assertNotIn("UNRELATED_SECRET", env)
        path.chmod(0o644)
        with self.assertRaises(ValueError):
            policy.credential_environment(config, path)
        # No file at all: inherited variables alone satisfy the references.
        with unittest.mock.patch.dict(os.environ, {"LAST_KEY": "from-env"}):
            env = policy.credential_environment(config, None)
        self.assertEqual(env["LAST_KEY"], "from-env")

    def test_path_escape_and_duplicate_chain_rejected(self) -> None:
        self.policy["consumers"]["../escape.json"] = {"primary": "fast,x"}
        self.write_policy()
        with self.assertRaises(ValueError):
            policy.load_policy(self.root)
        self.policy["consumers"].pop("../escape.json")
        # Glob metacharacters would turn the staging-file scan into a pattern.
        for name in ("wor[k].json", "glm*.json", "worker?.json"):
            self.policy["consumers"][name] = {"primary": "fast,x"}
            self.write_policy()
            with self.assertRaises(ValueError):
                policy.load_policy(self.root)
            self.policy["consumers"].pop(name)
        for reserved in ("fallback-policy.json", "runtime-credentials.json"):
            self.policy["consumers"][reserved] = {"primary": "fast,x"}
            self.write_policy()
            with self.assertRaises(ValueError):
                policy.load_policy(self.root)
            self.policy["consumers"].pop(reserved)
        self.policy["routes"].append("last,k")
        self.write_policy()
        with self.assertRaises(ValueError):
            policy.load_policy(self.root)

    def test_duplicate_provider_names_rejected(self) -> None:
        duplicated = copy.deepcopy(self.config)
        duplicated["Providers"].append({"name": "fast", "models": ["x"]})
        with self.assertRaises(ValueError):
            policy.derive(duplicated, self.policy, "worker.json")
        shared = copy.deepcopy(self.policy)
        shared["providers"].append(shared["providers"][0])
        with self.assertRaises(ValueError):
            policy.derive(self.config, shared, "worker.json")

    def test_tier_first_event_budget_lands_where_the_router_reads_it(self) -> None:
        # The router reads the first-event budget from the per-tier retry map.
        # A router-level streamFirstEventTimeoutMs is dropped by serde, so the
        # derived config must not rely on it.
        config = copy.deepcopy(self.config)
        config["Router"]["streamFirstEventTimeoutMs"] = 600_000
        derived = policy.derive(config, self.policy, "worker.json")
        router = derived["Router"]
        self.assertNotIn("streamFirstEventTimeoutMs", router)
        tier_retries = router["tierRetries"]
        self.assertEqual(sorted(tier_retries), ["fast", "full", "last"])
        for entry in tier_retries.values():
            self.assertEqual(entry["max_retries"], 0)
            self.assertEqual(
                entry["streamFirstEventTimeoutMs"],
                policy.MACHINE_DEFAULT_FIRST_EVENT_TIMEOUT_MS,
            )

    def test_a_route_with_a_measured_prefill_gets_its_own_budget(self) -> None:
        # The budget table is keyed by route, so a route with a measured
        # prefill gets a longer first-event budget than the default.
        route = next(iter(policy.MACHINE_TIER_FIRST_EVENT_TIMEOUT_MS))
        provider_name, model = route.split(",", 1)
        config = copy.deepcopy(self.config)
        config["Providers"].append(
            {"name": provider_name, "models": [model], "api_key": "${EXTRA_KEY}"}
        )
        self.policy["routes"] = [route, "fast,x", "fast,y", "last,k"]
        self.policy["consumers"]["worker.json"]["primary"] = route
        self.policy["providers"].append(
            {"name": provider_name, "models": [model], "api_key": "${EXTRA_KEY}"}
        )
        derived = policy.derive(config, self.policy, "worker.json")
        tier_retries = derived["Router"]["tierRetries"]
        self.assertEqual(
            tier_retries[provider_name]["streamFirstEventTimeoutMs"],
            policy.MACHINE_TIER_FIRST_EVENT_TIMEOUT_MS[route],
        )
        self.assertEqual(
            tier_retries["fast"]["streamFirstEventTimeoutMs"],
            policy.MACHINE_DEFAULT_FIRST_EVENT_TIMEOUT_MS,
        )

    def test_the_cascade_carries_a_true_request_deadline(self) -> None:
        # Per-tier budgets alone can sum past the caller budget once enough
        # tiers are chained, so the derived config must carry an explicit
        # per-request deadline that the router clamps each attempt to. It must
        # clear the largest per-tier first-event budget so the Strata prefill
        # stays expressible.
        route = next(iter(policy.MACHINE_TIER_FIRST_EVENT_TIMEOUT_MS))
        provider_name, model = route.split(",", 1)
        config = copy.deepcopy(self.config)
        config["Providers"].append(
            {"name": provider_name, "models": [model], "api_key": "${EXTRA_KEY}"}
        )
        self.policy["routes"] = [route, "fast,x", "fast,y", "last,k"]
        self.policy["consumers"]["worker.json"]["primary"] = route
        self.policy["providers"].append(
            {"name": provider_name, "models": [model], "api_key": "${EXTRA_KEY}"}
        )
        derived = policy.derive(config, self.policy, "worker.json")
        router = derived["Router"]
        self.assertEqual(
            router["requestDeadlineMs"], policy.MACHINE_REQUEST_DEADLINE_MS
        )
        max_first_event = max(
            entry["streamFirstEventTimeoutMs"]
            for entry in router["tierRetries"].values()
        )
        self.assertGreaterEqual(router["requestDeadlineMs"], max_first_event)

    def test_the_cascade_does_not_exceed_the_caller_budget(self) -> None:
        # One attempt per tier plus a per-tier first-event budget is what
        # keeps the cascade inside the launcher's wall-clock budget: the
        # measured-prefill tiers get their own budget and each fallback gets
        # the default, so the worst case does not exceed the 1800 s review
        # profile the launcher enforces.
        route = next(iter(policy.MACHINE_TIER_FIRST_EVENT_TIMEOUT_MS))
        provider_name, model = route.split(",", 1)
        config = copy.deepcopy(self.config)
        config["Providers"].append(
            {"name": provider_name, "models": [model], "api_key": "${EXTRA_KEY}"}
        )
        self.policy["routes"] = [route, "fast,x", "fast,y", "last,k"]
        self.policy["consumers"]["worker.json"]["primary"] = route
        self.policy["providers"].append(
            {"name": provider_name, "models": [model], "api_key": "${EXTRA_KEY}"}
        )
        derived = policy.derive(config, self.policy, "worker.json")
        budgets = [
            entry["streamFirstEventTimeoutMs"]
            for entry in derived["Router"]["tierRetries"].values()
        ]
        worst_case = sum(budgets) / 1000.0
        self.assertLessEqual(worst_case, 1800.0)

    def test_derive_prunes_dormant_providers_and_aliases(self) -> None:
        config = copy.deepcopy(self.config)
        config["Providers"].append(
            {
                "name": "dormant",
                "models": ["stale"],
                "api_key": "unused",
            }
        )
        config["Router"]["modelAliases"]["stale"] = "dormant,stale"
        derived = policy.derive(config, self.policy, "worker.json")
        provider_names = [provider["name"] for provider in derived["Providers"]]
        self.assertEqual(provider_names, ["fast", "full", "last"])
        self.assertEqual(
            [provider["models"] for provider in derived["Providers"]],
            [["x", "y"], ["z"], ["k"]],
        )
        self.assertNotIn("stale", derived["Router"]["modelAliases"])

    def test_bare_tier_ids_get_derived_aliases(self) -> None:
        # An operator alias is authoritative: injection never overrides it,
        # even when it points a tier's bare id at a different chain tier.
        config = copy.deepcopy(self.config)
        config["Router"]["modelAliases"]["y"] = "fast,x"
        derived = policy.derive(config, self.policy, "worker.json")
        self.assertEqual(
            derived["Router"]["modelAliases"],
            {
                "y": "fast,x",
                "x": "fast,x",
                "z": "full,z",
                "k": "last,k",
                "ccr-primary": "fast,x",
            },
        )
        # A model name offered by two providers is ambiguous: no alias is
        # derived for it rather than silently choosing one provider.
        self.policy["routes"].insert(3, "full,y")
        ambiguous = copy.deepcopy(self.config)
        ambiguous["Providers"][1]["models"].append("y")
        derived = policy.derive(ambiguous, self.policy, "worker.json")
        self.assertNotIn("y", derived["Router"]["modelAliases"])
        self.assertEqual(derived["Router"]["modelAliases"]["x"], "fast,x")
        # Rotating a consumer primary to another active tier must update
        # ccr-primary rather than preserving the previous primary target.
        rotated = copy.deepcopy(derived)
        self.policy["consumers"]["worker.json"]["primary"] = "fast,y"
        derived_rotated = policy.derive(rotated, self.policy, "worker.json")
        self.assertEqual(
            derived_rotated["Router"]["modelAliases"]["ccr-primary"], "fast,y"
        )

    def test_direct_route_is_kept_out_of_the_fallback_tiers(self) -> None:
        self.policy["consumers"]["worker.json"]["direct_routes"] = ["full,direct"]
        config = copy.deepcopy(self.config)
        config["Providers"][1]["models"].append("direct")
        derived = policy.derive(config, self.policy, "worker.json")
        self.assertNotIn("full,direct", derived["Router"]["tiers"])
        full = next(p for p in derived["Providers"] if p["name"] == "full")
        self.assertEqual(full["models"], ["z", "direct"])
        with self.assertRaisesRegex(ValueError, "must not be a fallback tier"):
            self.policy["consumers"]["worker.json"]["direct_routes"] = ["full,z"]
            policy.derive(config, self.policy, "worker.json")

    def test_machine_policy_is_pinned_to_source(self) -> None:
        machine_policy = policy.default_policy()
        expected_pin = hashlib.sha256(
            json.dumps(machine_policy, sort_keys=True).encode()
        ).hexdigest()
        self.assertEqual(expected_pin, policy.MACHINE_POLICY_INTEGRITY_SHA256)
        self.policy = machine_policy
        self.write_policy()
        with unittest.mock.patch.object(policy, "MACHINE_ROOT", self.root):
            policy.load_policy(self.root)

            self.policy["routes"].append("azure,gpt-6-astra")
            self.write_policy()
            with self.assertRaisesRegex(ValueError, "approved source policy"):
                policy.load_policy(self.root)
            self.policy["routes"].pop()

            missing = min(policy.MACHINE_CONSUMERS)
            original_settings = copy.deepcopy(self.policy["consumers"][missing])
            self.policy["consumers"].pop(missing)
            self.write_policy()
            with self.assertRaisesRegex(ValueError, "listener registrations"):
                policy.load_policy(self.root)
            self.policy["consumers"][missing] = original_settings

            original_extras = self.policy["consumers"]["config.json"][
                "additional_routes"
            ]
            self.policy["consumers"]["config.json"]["additional_routes"] = [
                "azure,gpt-6-astra"
            ]
            self.write_policy()
            with self.assertRaisesRegex(ValueError, "additional routes must remain"):
                policy.load_policy(self.root)
            self.policy["consumers"]["config.json"]["additional_routes"] = (
                original_extras
            )

            original_gates = copy.deepcopy(
                self.policy["consumers"]["config.json"]["tier_gates"]
            )
            self.policy["consumers"]["config.json"]["tier_gates"]["minimax,MiniMax-M4"][
                "maxPromptTokens"
            ] = 280000
            self.write_policy()
            with self.assertRaisesRegex(ValueError, "tier gates must remain"):
                policy.load_policy(self.root)
            self.policy["consumers"]["config.json"]["tier_gates"] = original_gates

            original_worker_gates = copy.deepcopy(
                self.policy["consumers"]["glm-workers.json"]["tier_gates"]
            )
            self.policy["consumers"]["glm-workers.json"]["tier_gates"] = {
                "minimax,MiniMax-M4": original_gates["minimax,MiniMax-M4"]
            }
            self.write_policy()
            with self.assertRaisesRegex(ValueError, "tier gates must remain"):
                policy.load_policy(self.root)
            self.policy["consumers"]["glm-workers.json"]["tier_gates"] = (
                original_worker_gates
            )

            original_quota_sources = copy.deepcopy(self.policy["quota_sources"])
            self.policy["quota_sources"]["minimax"]["pollIntervalMs"] = 1000
            self.write_policy()
            with self.assertRaisesRegex(ValueError, "Machine quota sources"):
                policy.load_policy(self.root)
            self.policy["quota_sources"] = original_quota_sources

            self.policy["providers"][0]["api_base_url"] = "https://tampered.invalid/v1"
            self.write_policy()
            with self.assertRaisesRegex(ValueError, "shared provider definitions"):
                policy.load_policy(self.root)

    def test_machine_policy_rejects_unconstrained_whole_body_edits(self) -> None:
        self.policy = policy.default_policy()
        self.write_policy()
        with unittest.mock.patch.object(policy, "MACHINE_ROOT", self.root):
            policy.load_policy(self.root)
            self.policy["unconstrained"] = {"route": "unapproved,model"}
            self.write_policy()
            with self.assertRaisesRegex(ValueError, "approved integrity pin"):
                policy.load_policy(self.root)

    def test_minimax_m4_is_direct_only_judgment_seat_and_m31_is_worker_primary(
        self,
    ) -> None:
        # 2026-12-04: MiniMax M4 is a direct-only first judgment seat (never in
        # Router.tiers). 2026-12-07: both Strata routes left the automatic
        # chains, and MiniMax-M3.1-Flash remains the task-worker primary.
        self.assertEqual(
            policy.MACHINE_CONSUMERS["glm-workers.json"],
            "minimax,MiniMax-M3.1-Flash",
        )
        self.assertEqual(
            policy.MACHINE_CONSUMER_ADDITIONAL_ROUTES,
            {
                "config.json": ("zai,glm-5.3-flash", "minimax,MiniMax-M4"),
                "config-auth.json": ("zai,glm-5.3-flash", "minimax,MiniMax-M4"),
                "glm-workers.json": (),
            },
        )
        self.assertEqual(
            policy.MACHINE_ROUTE_CHAIN[-1],
            "gemini-api,gemini-4-hydrogen",
        )
        self.assertNotIn("minimax,MiniMax-M4", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn("strata-b550,qwen4-35b-a3b-strata", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn(
            "strata-b550-b,qwen4-35b-a3b-strata", policy.MACHINE_ROUTE_CHAIN
        )
        self.assertIn("minimax,MiniMax-M3.1-Flash", policy.MACHINE_ROUTE_CHAIN)
        self.assertIn(
            "minimax,MiniMax-M4",
            policy.MACHINE_CONSUMER_DIRECT_ROUTES["glm-workers.json"],
        )
        for consumer in ("config.json", "config-auth.json", "ocr-reviewers.json"):
            self.assertNotIn(
                "minimax,MiniMax-M4",
                policy.MACHINE_CONSUMER_DIRECT_ROUTES[consumer],
            )
        minimax = policy.MACHINE_SHARED_PROVIDERS["minimax"]
        self.assertEqual(minimax["auth_header"], "authorization")
        self.assertNotIn("modelMap", minimax)
        self.assertEqual(minimax["models"], ["MiniMax-M4", "MiniMax-M3.1-Flash"])
        self.assertEqual(minimax["transformer"], {"use": ["minimax"]})
        # The 2026-10-22 token-collision budget was removed 2026-10-25 by
        # user direction: during Z.AI window walls, deferral became
        # queueing. Count AIMD now bounds request concurrency.
        self.assertNotIn("maxInflightTokens", minimax)

    def test_meta_and_deepseek_are_registered_but_unrouted(self) -> None:
        # 2026-12-02: Meta and DeepSeek left the chain for noise reduction
        # but stay registered so a dated re-approval restores them without
        # rewiring credentials.
        self.assertNotIn("meta,muse-spark-1.3", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn("deepseek,deepseek-flash", policy.MACHINE_ROUTE_CHAIN)
        meta = policy.MACHINE_SHARED_PROVIDERS["meta"]
        self.assertEqual(meta["api_base_url"], "https://api.meta.ai/v1")
        self.assertEqual(meta["api_key"], "${CCR_META_API_KEY}")
        self.assertEqual(meta["protocol"], "anthropic")
        self.assertEqual(meta["auth_header"], "authorization")
        self.assertEqual(meta["models"], ["muse-spark-1.3"])
        deepseek = policy.MACHINE_SHARED_PROVIDERS["deepseek"]
        self.assertEqual(deepseek["models"], ["deepseek-flash"])
        # The Messages adapter requires max_tokens; Codex requests that omit
        # one must get the only-if-missing injection or the tier 400s.
        self.assertEqual(
            meta["transformer"],
            {"use": [["maxtoken", {"max_tokens": 32768, "only_if_missing": True}]]},
        )

    def test_probe_extra_headers_ride_with_the_credential(self) -> None:
        gmi = policy.MACHINE_SHARED_PROVIDERS["gmi"]
        requests = policy._probe_requests(gmi, "secret")
        self.assertEqual([kind for kind, _ in requests], ["models"])
        headers = {key.lower(): value for key, value in requests[0][1].header_items()}
        self.assertEqual(headers["authorization"], "Bearer secret")
        self.assertEqual(headers["user-agent"], "ccr-fallback-policy-preflight/1")

    def test_removed_tiers_stay_registered_providers(self) -> None:
        # 2026-10-11: gmi (unreliable) and deepseek (balance exhausted) left
        # the chain but stay registered so re-adding a chain entry restores
        # them without rewiring credentials. Qwen joined that group on
        # 2026-10-19 when its monthly window ran out; Tetra joined it on
        # 2026-11-23 pending authorization, tunnel, credential, and health.
        # 2026-12-02: DeepSeek and Meta left the chain for noise reduction
        # but stay registered so a dated re-approval restores them.
        # 2026-12-04: Strata B550 first left the chain when its single-flight
        # FIFO (16384-token context) could not hold the observed 77K-token
        # worker shape; 2026-12-07: both Strata Qwen4-35B routes left every
        # automatic chain while their providers stayed registered. MiniMax M4
        # remains a direct-only first judgment seat on main, auth, and worker
        # consumers.
        # 2026-12-09: zai-alt and local35 left the chain because they could
        # not serve a request: the Z.AI weekly window behind the second key
        # was exhausted, and the resident MLX server could not start under
        # torch-guard. Both providers stay registered.
        self.assertEqual(
            policy.MACHINE_ROUTE_CHAIN,
            (
                "zai,glm-5.3-flash",
                "minimax,MiniMax-M3.1-Flash",
                "zai,glm-5.4",
                "gemini-api,gemini-4-hydrogen",
            ),
        )
        self.assertNotIn("zai-alt,glm-5.4", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn(
            "local35,/Users/kearm/models/Qwen4-35B-A3B-MLX-GPTQ-MXFP4",
            policy.MACHINE_ROUTE_CHAIN,
        )
        self.assertNotIn("minimax,MiniMax-M4", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn("strata-b550,qwen4-35b-a3b-strata", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn(
            "strata-b550-b,qwen4-35b-a3b-strata", policy.MACHINE_ROUTE_CHAIN
        )
        self.assertNotIn(
            "strata-b550,qwen3.8-flash-next-coder", policy.MACHINE_ROUTE_CHAIN
        )
        self.assertNotIn("gmi,Qwen/Qwen3.8-Max-0902", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn("deepseek,deepseek-flash", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn("meta,muse-spark-1.3", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn("qwen,qwen3.8-flash", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn("qwen,deepseek-v4.1-flash", policy.MACHINE_ROUTE_CHAIN)
        self.assertIn("gmi", policy.MACHINE_SHARED_PROVIDERS)
        self.assertIn("deepseek", policy.MACHINE_SHARED_PROVIDERS)
        self.assertIn("meta", policy.MACHINE_SHARED_PROVIDERS)
        self.assertIn("qwen", policy.MACHINE_SHARED_PROVIDERS)
        self.assertIn("tetra-vllm", policy.MACHINE_SHARED_PROVIDERS)
        self.assertIn("strata-b550", policy.MACHINE_SHARED_PROVIDERS)
        self.assertEqual(
            policy.MACHINE_SHARED_PROVIDERS["gmi"]["api_base_url"],
            "https://api.gmi-serving.com/v1",
        )
        self.assertIn(
            "User-Agent", policy.MACHINE_SHARED_PROVIDERS["gmi"]["extra_headers"]
        )

    def test_sensenova_stays_out_of_generic_code_review_chains(self) -> None:
        sensenova = policy.MACHINE_SHARED_PROVIDERS["sensenova"]
        self.assertEqual(sensenova["api_base_url"], "https://token.sensenova.ai/v1")
        self.assertEqual(sensenova["api_key"], "${CCR_SENSENOVA_API_KEY}")
        self.assertEqual(sensenova["protocol"], "openai")
        self.assertEqual(sensenova["tier_name"], "ccr-sensenova")
        self.assertEqual(sensenova["models"], ["sensenova-6.8-flash-lite"])
        self.assertEqual(
            [
                route
                for route in policy.MACHINE_ROUTE_CHAIN
                if route.startswith("sensenova,")
            ],
            [],
        )
        self.assertNotIn(
            "sensenova", policy.MACHINE_CONSUMER_ADDITIONAL_ROUTES.values()
        )

    def test_sensenova_vision_stays_unrouted(self) -> None:
        vision = policy.MACHINE_SHARED_PROVIDERS["sensenova-vision"]
        self.assertEqual(vision["api_base_url"], "https://token.sensenova.ai/v1")
        self.assertEqual(vision["api_key"], "${CCR_SENSENOVA_API_KEY}")
        self.assertEqual(vision["force_adaptive_thinking"], True)
        self.assertEqual(vision["force_reasoning_effort"], "none")
        self.assertEqual(
            [
                route
                for route in policy.MACHINE_ROUTE_CHAIN
                if route.startswith("sensenova-")
            ],
            [],
        )
        self.assertIn(
            "sensenova-vision,sensenova-6.8-flash-lite",
            policy.MACHINE_CONSUMER_DIRECT_ROUTES["glm-workers.json"],
        )
        self.assertEqual(
            policy.MACHINE_CONSUMERS["ocr-reviewers.json"],
            "zai,glm-5.4",
        )
        # 2026-11-23 user direction: the former OCR primary keeps a
        # direct-only seat so an explicit OpenRouter pin still resolves.
        self.assertIn(
            "openrouter,nvidia/nemotron-3-ultra-550b-a55b:free",
            policy.MACHINE_CONSUMER_DIRECT_ROUTES["ocr-reviewers.json"],
        )

    def test_local_fallback_order_and_main_auth_primary_unchanged(
        self,
    ) -> None:
        # 2026-12-04: GLM-5.4 stays the main/auth primary and the fourth
        # shared tier; GLM-5.3-Flash is a real cheap route ahead of it. The
        # Strata routes left the chain on 2026-12-07. 2026-12-09: the dead
        # local35 crawl-back left the chain too, so no local tier remains and
        # the paid-per-query Gemini tier is final after the 2026-11-23 Tetra
        # cordon.
        self.assertNotIn("zai,glm-5.3-flashx", policy.MACHINE_ROUTE_CHAIN)
        self.assertEqual(
            policy.MACHINE_ROUTE_CHAIN[-1],
            "gemini-api,gemini-4-hydrogen",
        )
        self.assertNotIn("tetra-vllm,", str(policy.MACHINE_ROUTE_CHAIN))
        self.assertEqual(len(policy.MACHINE_ROUTE_CHAIN), 4)
        self.assertFalse(
            [route for route in policy.MACHINE_ROUTE_CHAIN if route.startswith("local")]
        )
        self.assertEqual(
            policy.MACHINE_CONSUMERS["glm-workers.json"],
            "minimax,MiniMax-M3.1-Flash",
        )
        self.assertEqual(policy.MACHINE_CONSUMERS["config.json"], "zai,glm-5.4")

    def test_worker_chain_uses_m31_flash_primary_ahead_of_glm54(
        self,
    ) -> None:
        # 2026-12-04: MiniMax-M3.1-Flash leads the task-worker lane ahead of
        # GLM-5.3-Flash and GLM-5.4; paid-per-query Gemini 4 Hydrogen is the
        # last cloud fallback, and MiniMax M4 is a direct-only judgment seat.
        # 2026-12-07: Strata left the automatic chain. 2026-12-09: zai-alt
        # and local35 left the automatic chain too.
        self.assertEqual(
            policy.MACHINE_ROUTE_CHAIN,
            (
                "zai,glm-5.3-flash",
                "minimax,MiniMax-M3.1-Flash",
                "zai,glm-5.4",
                "gemini-api,gemini-4-hydrogen",
            ),
        )
        self.assertNotIn("zai,glm-5.3", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn("minimax,MiniMax-M4", policy.MACHINE_ROUTE_CHAIN)
        self.assertEqual(policy.MACHINE_CONSUMERS["config.json"], "zai,glm-5.4")
        self.assertEqual(
            policy.MACHINE_CONSUMERS["glm-workers.json"],
            "minimax,MiniMax-M3.1-Flash",
        )

    def test_gemini_hydrogen_is_the_last_cloud_fallback(self) -> None:
        # 2026-12-02: Gemini 4 Hydrogen is the cheap, high-context cloud
        # fallback. 2026-12-04: because Hydrogen is paid per query, it sits
        # below all flat-rate cloud tiers as the last cloud fallback. 2026-12-09:
        # with the dead local35 crawl-back gone it is the final fallback tier.
        # Dynamic reasoning is left to the caller, so the provider must not
        # carry a static force_reasoning_effort.
        self.assertEqual(
            policy.MACHINE_ROUTE_CHAIN,
            (
                "zai,glm-5.3-flash",
                "minimax,MiniMax-M3.1-Flash",
                "zai,glm-5.4",
                "gemini-api,gemini-4-hydrogen",
            ),
        )
        gemini = policy.MACHINE_SHARED_PROVIDERS["gemini-api"]
        self.assertEqual(
            gemini["api_base_url"],
            "https://generativelanguage.googleapis.com/v1beta/openai",
        )
        self.assertEqual(gemini["api_key"], "${GEMINI_API_KEY}")
        self.assertEqual(gemini["protocol"], "openai")
        self.assertEqual(gemini["models"], ["gemini-4-hydrogen"])
        self.assertNotIn("force_reasoning_effort", gemini)

    def test_main_and_auth_share_the_chain_after_the_qwen_removal(self) -> None:
        machine_policy = policy.default_policy()
        config: dict[str, Any] = {
            "Providers": [],
            "Router": {
                "default": policy.MACHINE_CONSUMERS["config.json"],
                "retrySweeps": {"enabled": True, "maxHoldMs": 60_000},
            },
        }
        derived = policy.derive(config, machine_policy, "config.json")
        # The private Qwen Max seat left with the rest of the lane, so main and
        # auth now run the plain shared chain behind their GLM-5.4 primary.
        # The chain's own Z.AI tier collapses the duplicate GLM-5.4 route,
        # while GLM-5.3-Flash stays as a real cheap route. 2026-12-09: the
        # dead zai-alt and local35 seats left the chain, so they derive no
        # tier here.
        self.assertEqual(
            derived["Router"]["tiers"],
            [
                "zai,glm-5.4",
                "zai,glm-5.3-flash",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash",
                "gemini-api,gemini-4-hydrogen",
            ],
        )
        self.assertEqual(
            policy.MACHINE_CONSUMER_ADDITIONAL_ROUTES,
            {
                "config.json": ("zai,glm-5.3-flash", "minimax,MiniMax-M4"),
                "config-auth.json": ("zai,glm-5.3-flash", "minimax,MiniMax-M4"),
                "glm-workers.json": (),
            },
        )

    def test_derived_tiers_match_the_per_use_design(self) -> None:
        machine_policy = policy.default_policy()
        config: dict[str, Any] = {
            "Providers": [],
            "Router": {
                "default": policy.MACHINE_CONSUMERS["config.json"],
                "retrySweeps": {"enabled": True, "maxHoldMs": 60_000},
            },
        }
        expected = {
            "config.json": [
                "zai,glm-5.4",
                "zai,glm-5.3-flash",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash",
                "gemini-api,gemini-4-hydrogen",
            ],
            "config-auth.json": [
                "zai,glm-5.4",
                "zai,glm-5.3-flash",
                "minimax,MiniMax-M4",
                "minimax,MiniMax-M3.1-Flash",
                "gemini-api,gemini-4-hydrogen",
            ],
            "ocr-reviewers.json": [
                "zai,glm-5.4",
                "zai,glm-5.3-flash",
                "minimax,MiniMax-M3.1-Flash",
                "gemini-api,gemini-4-hydrogen",
            ],
            "glm-workers.json": [
                "minimax,MiniMax-M3.1-Flash",
                "zai,glm-5.3-flash",
                "zai,glm-5.4",
                "gemini-api,gemini-4-hydrogen",
            ],
        }
        for consumer, tiers in expected.items():
            with self.subTest(consumer=consumer):
                derived = policy.derive(copy.deepcopy(config), machine_policy, consumer)
                self.assertEqual(derived["Router"]["tiers"], tiers)
                minimax = next(
                    p for p in derived["Providers"] if p["name"] == "minimax"
                )
                if consumer == "ocr-reviewers.json":
                    self.assertEqual(minimax["models"], ["MiniMax-M3.1-Flash"])
                else:
                    self.assertEqual(
                        minimax["models"], ["MiniMax-M4", "MiniMax-M3.1-Flash"]
                    )

    def test_m4_gate_is_main_auth_only_and_workers_ocr_carry_own_gates(self) -> None:
        machine_policy = policy.default_policy()
        expected_pin = hashlib.sha256(
            json.dumps(machine_policy, sort_keys=True).encode()
        ).hexdigest()
        self.assertEqual(expected_pin, policy.MACHINE_POLICY_INTEGRITY_SHA256)

        base_config: dict[str, Any] = {
            "Providers": [],
            "Router": {
                "default": policy.MACHINE_CONSUMERS["config.json"],
                "retrySweeps": {"enabled": True, "maxHoldMs": 60_000},
            },
        }
        expected_m4_gate = {
            "maxPromptTokens": 100000,
            "maxPromptTokensAtFullQuota": 160000,
            "quotaSource": "minimax",
            "minIntervalRemainingPct": 15.0,
            "minWeeklyRemainingPct": 10.0,
            "promoteMinIntervalRemainingPct": 50.0,
            "promoteMinWeeklyRemainingPct": 20.0,
            "intervalResetTaperWindowMs": 3600000,
            "minIntervalRemainingPctAtReset": 5.0,
            "bypassOnDirect": True,
            "bypassOnStrict": True,
            "promoteToFront": True,
            "reasoningPolicy": {
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 100000,
                "largePromptMaxEffort": "medium",
                "quotaLowIntervalPct": 35.0,
                "quotaLowMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "low",
                "bypassOnStrict": True,
            },
            "windowOverrides": [
                {
                    "startHourUtc": 15,
                    "endHourUtc": 1,
                    "promoteMinIntervalRemainingPct": 25.0,
                    "maxPromptTokensAtFullQuota": 200000,
                    "reasoningPolicy": {
                        "toolContinuationMaxEffort": "medium",
                        "largePromptTokens": 120000,
                        "largePromptMaxEffort": "medium",
                        "quotaLowIntervalPct": 25.0,
                        "quotaLowMaxEffort": "low",
                        "retryStepDown": 1,
                        "hedgeMaxEffort": "low",
                        "bypassOnStrict": True,
                    },
                }
            ],
        }
        expected_worker_m4_gate = {
            "maxPromptTokens": 100000,
            "quotaSource": "minimax",
            "minIntervalRemainingPct": 50.0,
            "minWeeklyRemainingPct": 20.0,
            "bypassOnDirect": False,
            "bypassOnStrict": True,
            "reasoningPolicy": {
                "maxEffort": "medium",
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 80000,
                "largePromptMaxEffort": "low",
                "retryStepDown": 1,
                "bypassOnStrict": True,
            },
        }
        expected_source = {
            "kind": "minimax_remains_percent",
            "url": "https://platform.minimax.io/backend/account/token_plan/remains_percent",
            "apiKey": "${CCR_MINIMAX_API_KEY}",
            "pollIntervalMs": 60000,
            "staleAfterMs": 300000,
            "requestTimeoutMs": 5000,
        }
        for consumer in ("config.json", "config-auth.json"):
            with self.subTest(consumer=consumer):
                derived = policy.derive(
                    copy.deepcopy(base_config), machine_policy, consumer
                )
                self.assertEqual(
                    derived["Router"]["tierGates"]["minimax,MiniMax-M4"],
                    expected_m4_gate,
                )
                self.assertIn(
                    "minimax,MiniMax-M3.1-Flash",
                    derived["Router"]["tierGates"],
                )
                self.assertEqual(
                    derived["Router"]["quotaSources"],
                    {"minimax": expected_source},
                )

        for consumer in ("glm-workers.json", "ocr-reviewers.json"):
            with self.subTest(consumer=consumer):
                stale_config = copy.deepcopy(base_config)
                stale_config["Router"]["tierGates"] = {
                    "minimax,MiniMax-M4": copy.deepcopy(expected_m4_gate)
                }
                stale_config["Router"]["quotaSources"] = {
                    "minimax": copy.deepcopy(expected_source)
                }
                derived = policy.derive(stale_config, machine_policy, consumer)
                if consumer == "glm-workers.json":
                    worker_m4 = derived["Router"]["tierGates"]["minimax,MiniMax-M4"]
                    self.assertEqual(worker_m4, expected_worker_m4_gate)
                    self.assertNotIn("promoteToFront", worker_m4)
                    self.assertFalse(worker_m4["bypassOnDirect"])
                else:
                    self.assertNotIn(
                        "minimax,MiniMax-M4", derived["Router"]["tierGates"]
                    )
                self.assertIn(
                    "minimax,MiniMax-M3.1-Flash",
                    derived["Router"]["tierGates"],
                )
                # 2026-12-10: both workers and OCR reviewers carry their own
                # MiniMax quota gate, so both publish the minimax source.
                self.assertEqual(
                    derived["Router"]["quotaSources"],
                    {"minimax": expected_source},
                )

    def test_phase35d_priority_stratified_gates_windows_and_reasoning_policy(
        self,
    ) -> None:
        machine_policy = policy.default_policy()
        base_config: dict[str, Any] = {
            "Providers": [],
            "Router": {
                "default": policy.MACHINE_CONSUMERS["config.json"],
                "retrySweeps": {"enabled": True, "maxHoldMs": 60_000},
            },
        }
        expected_m4_main = {
            "maxPromptTokens": 100000,
            "maxPromptTokensAtFullQuota": 160000,
            "quotaSource": "minimax",
            "minIntervalRemainingPct": 15.0,
            "minWeeklyRemainingPct": 10.0,
            "promoteMinIntervalRemainingPct": 50.0,
            "promoteMinWeeklyRemainingPct": 20.0,
            "intervalResetTaperWindowMs": 3600000,
            "minIntervalRemainingPctAtReset": 5.0,
            "bypassOnDirect": True,
            "bypassOnStrict": True,
            "promoteToFront": True,
            "reasoningPolicy": {
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 100000,
                "largePromptMaxEffort": "medium",
                "quotaLowIntervalPct": 35.0,
                "quotaLowMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "low",
                "bypassOnStrict": True,
            },
            "windowOverrides": [
                {
                    "startHourUtc": 15,
                    "endHourUtc": 1,
                    "promoteMinIntervalRemainingPct": 25.0,
                    "maxPromptTokensAtFullQuota": 200000,
                    "reasoningPolicy": {
                        "toolContinuationMaxEffort": "medium",
                        "largePromptTokens": 120000,
                        "largePromptMaxEffort": "medium",
                        "quotaLowIntervalPct": 25.0,
                        "quotaLowMaxEffort": "low",
                        "retryStepDown": 1,
                        "hedgeMaxEffort": "low",
                        "bypassOnStrict": True,
                    },
                }
            ],
        }
        expected_m31_main = {
            "quotaSource": "minimax",
            "minIntervalRemainingPct": 5.0,
            "minWeeklyRemainingPct": 5.0,
            "bypassOnDirect": True,
            "bypassOnStrict": True,
            "reasoningPolicy": {
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 120000,
                "largePromptMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "minimal",
                "bypassOnStrict": True,
            },
        }
        expected_m31_worker = {
            "quotaSource": "minimax",
            "minIntervalRemainingPct": 35.0,
            "minWeeklyRemainingPct": 15.0,
            "intervalResetTaperWindowMs": 1800000,
            "minIntervalRemainingPctAtReset": 10.0,
            "bypassOnDirect": False,
            "bypassOnStrict": True,
            "reasoningPolicy": {
                "maxEffort": "medium",
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 80000,
                "largePromptMaxEffort": "low",
                "quotaLowIntervalPct": 50.0,
                "quotaLowMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "minimal",
                "highConcurrencyThreshold": 4,
                "highConcurrencyMaxEffort": "low",
                "bypassOnStrict": True,
            },
            "windowOverrides": [
                {
                    "startHourUtc": 15,
                    "endHourUtc": 1,
                    "minIntervalRemainingPct": 10.0,
                    "minWeeklyRemainingPct": 10.0,
                    "intervalResetTaperWindowMs": 1800000,
                    "minIntervalRemainingPctAtReset": 5.0,
                    "reasoningPolicy": {
                        "maxEffort": "high",
                        "toolContinuationMaxEffort": "low",
                        "largePromptTokens": 100000,
                        "largePromptMaxEffort": "low",
                        "quotaLowIntervalPct": 25.0,
                        "quotaLowMaxEffort": "low",
                        "retryStepDown": 1,
                        "hedgeMaxEffort": "minimal",
                        "highConcurrencyThreshold": 6,
                        "highConcurrencyMaxEffort": "low",
                        "bypassOnStrict": True,
                    },
                }
            ],
        }
        expected_m4_worker_direct = {
            "maxPromptTokens": 100000,
            "quotaSource": "minimax",
            "minIntervalRemainingPct": 50.0,
            "minWeeklyRemainingPct": 20.0,
            "bypassOnDirect": False,
            "bypassOnStrict": True,
            "reasoningPolicy": {
                "maxEffort": "medium",
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 80000,
                "largePromptMaxEffort": "low",
                "retryStepDown": 1,
                "bypassOnStrict": True,
            },
        }
        expected_m31_ocr = {
            "quotaSource": "minimax",
            "minIntervalRemainingPct": 35.0,
            "minWeeklyRemainingPct": 15.0,
            "intervalResetTaperWindowMs": 1800000,
            "minIntervalRemainingPctAtReset": 10.0,
            "bypassOnDirect": False,
            "bypassOnStrict": True,
            "reasoningPolicy": {
                "maxEffort": "medium",
                "toolContinuationMaxEffort": "low",
                "retryStepDown": 1,
                "bypassOnStrict": True,
            },
            "windowOverrides": [
                {
                    "startHourUtc": 15,
                    "endHourUtc": 1,
                    "minIntervalRemainingPct": 10.0,
                    "minWeeklyRemainingPct": 10.0,
                    "intervalResetTaperWindowMs": 1800000,
                    "minIntervalRemainingPctAtReset": 5.0,
                    "reasoningPolicy": {
                        "maxEffort": "high",
                        "toolContinuationMaxEffort": "low",
                        "retryStepDown": 1,
                        "bypassOnStrict": True,
                    },
                }
            ],
        }

        for consumer in ("config.json", "config-auth.json"):
            with self.subTest(consumer=consumer):
                derived = policy.derive(
                    copy.deepcopy(base_config), machine_policy, consumer
                )
                gates = derived["Router"]["tierGates"]
                self.assertEqual(gates["minimax,MiniMax-M4"], expected_m4_main)
                self.assertEqual(
                    gates["minimax,MiniMax-M3.1-Flash"], expected_m31_main
                )
                self.assertIn("minimax", derived["Router"]["quotaSources"])

        workers = policy.derive(
            copy.deepcopy(base_config), machine_policy, "glm-workers.json"
        )
        w_gates = workers["Router"]["tierGates"]
        self.assertEqual(w_gates["minimax,MiniMax-M3.1-Flash"], expected_m31_worker)
        self.assertEqual(w_gates["minimax,MiniMax-M4"], expected_m4_worker_direct)
        self.assertIn("minimax", workers["Router"]["quotaSources"])

        ocr = policy.derive(
            copy.deepcopy(base_config), machine_policy, "ocr-reviewers.json"
        )
        o_gates = ocr["Router"]["tierGates"]
        self.assertEqual(o_gates["minimax,MiniMax-M3.1-Flash"], expected_m31_ocr)
        self.assertNotIn("minimax,MiniMax-M4", o_gates)
        self.assertIn("minimax", ocr["Router"]["quotaSources"])

    def test_phase35e_zai_and_gemini_reasoning_gates(self) -> None:
        machine_policy = policy.default_policy()
        base_config: dict[str, Any] = {
            "Providers": [],
            "Router": {
                "default": policy.MACHINE_CONSUMERS["config.json"],
                "retrySweeps": {"enabled": True, "maxHoldMs": 60_000},
            },
        }
        expected_glm54_main = {
            "reasoningPolicy": {
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 150000,
                "largePromptMaxEffort": "medium",
                "retryStepDown": 1,
                "hedgeMaxEffort": "low",
                "bypassOnStrict": True,
            },
        }
        expected_glm54_worker = {
            "reasoningPolicy": {
                "maxEffort": "medium",
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 100000,
                "largePromptMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "low",
                "highConcurrencyThreshold": 4,
                "highConcurrencyMaxEffort": "low",
                "bypassOnStrict": True,
            },
        }
        expected_glm53_flash_main = {
            "reasoningPolicy": {
                "maxEffort": "high",
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 120000,
                "largePromptMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "low",
                "bypassOnStrict": True,
            },
        }
        expected_glm53_flash_worker = {
            "reasoningPolicy": {
                "maxEffort": "medium",
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 80000,
                "largePromptMaxEffort": "low",
                "retryStepDown": 1,
                "hedgeMaxEffort": "low",
                "highConcurrencyThreshold": 4,
                "highConcurrencyMaxEffort": "low",
                "bypassOnStrict": True,
            },
        }
        expected_gemini_hydrogen = {
            "reasoningPolicy": {
                "maxEffort": "high",
                "toolContinuationMaxEffort": "low",
                "largePromptTokens": 120000,
                "largePromptMaxEffort": "medium",
                "retryStepDown": 1,
                "hedgeMaxEffort": "low",
                "bypassOnStrict": True,
            },
        }

        for consumer in ("config.json", "config-auth.json"):
            with self.subTest(consumer=consumer):
                derived = policy.derive(
                    copy.deepcopy(base_config), machine_policy, consumer
                )
                gates = derived["Router"]["tierGates"]
                self.assertEqual(gates["zai,glm-5.4"], expected_glm54_main)
                self.assertEqual(
                    gates["zai,glm-5.3-flash"], expected_glm53_flash_main
                )
                self.assertEqual(
                    gates["gemini-api,gemini-4-hydrogen"], expected_gemini_hydrogen
                )

        for consumer in ("glm-workers.json", "ocr-reviewers.json"):
            with self.subTest(consumer=consumer):
                derived = policy.derive(
                    copy.deepcopy(base_config), machine_policy, consumer
                )
                gates = derived["Router"]["tierGates"]
                self.assertEqual(gates["zai,glm-5.4"], expected_glm54_worker)
                self.assertEqual(
                    gates["zai,glm-5.3-flash"], expected_glm53_flash_worker
                )
                self.assertEqual(
                    gates["gemini-api,gemini-4-hydrogen"], expected_gemini_hydrogen
                )

    def test_strata_context_gate_remains_pinned_after_chain_removal(self) -> None:
        # The Strata Qwen4-35B server advertises the model's native
        # 1,048,576-token context and rejects an oversized prompt with HTTP 400
        # instead of truncating it. The provider transformer pins max_tokens at
        # 4096, so the prompt ceiling is 1048576 - 4096 = 1044480. The route
        # left every automatic chain on 2026-12-07, but its reviewed gate stays
        # pinned for restoration and derived policy integrity.
        machine_policy = policy.default_policy()
        expected_pin = hashlib.sha256(
            json.dumps(machine_policy, sort_keys=True).encode()
        ).hexdigest()
        self.assertEqual(expected_pin, policy.MACHINE_POLICY_INTEGRITY_SHA256)

        base_config: dict[str, Any] = {
            "Providers": [],
            "Router": {
                "default": policy.MACHINE_CONSUMERS["config.json"],
                "retrySweeps": {"enabled": True, "maxHoldMs": 60_000},
            },
        }
        expected_gate = {
            "maxPromptTokens": 1044480,
            "bypassOnDirect": False,
            "bypassOnStrict": False,
        }
        route = "strata-b550,qwen4-35b-a3b-strata"
        for consumer in policy.MACHINE_CONSUMERS:
            with self.subTest(consumer=consumer):
                derived = policy.derive(
                    copy.deepcopy(base_config), machine_policy, consumer
                )
                self.assertNotIn(route, derived["Router"]["tiers"])
                self.assertEqual(derived["Router"]["tierGates"][route], expected_gate)
                # The Strata gate names no quota source, while all four
                # machine consumers now carry MiniMax quota-gated tiers.
                self.assertEqual(
                    set(derived["Router"]["quotaSources"]), {"minimax"}
                )

    def test_derive_filters_unreferenced_quota_sources_and_rejects_unknown(
        self,
    ) -> None:
        custom_policy = copy.deepcopy(self.policy)
        custom_policy["quota_sources"] = {
            "used": {
                "kind": "minimax_remains_percent",
                "url": "https://example.invalid",
            },
            "unused": {
                "kind": "minimax_remains_percent",
                "url": "https://unused.invalid",
            },
        }
        custom_policy["consumers"]["worker.json"]["tier_gates"] = {
            "fast,x": {"maxPromptTokens": 50000, "quotaSource": "used"}
        }
        derived = policy.derive(
            copy.deepcopy(self.config), custom_policy, "worker.json"
        )
        self.assertEqual(list(derived["Router"]["quotaSources"]), ["used"])

        # A tier gate without quotaSource strips any stale Router.quotaSources.
        custom_policy["consumers"]["worker.json"]["tier_gates"] = {
            "fast,x": {"maxPromptTokens": 50000}
        }
        stale = copy.deepcopy(self.config)
        stale["Router"]["quotaSources"] = {"used": {"kind": "minimax_remains_percent"}}
        derived_no_source = policy.derive(stale, custom_policy, "worker.json")
        self.assertIn("tierGates", derived_no_source["Router"])
        self.assertNotIn("quotaSources", derived_no_source["Router"])

        custom_policy["consumers"]["worker.json"]["tier_gates"] = {
            "fast,x": {"quotaSource": "missing"}
        }
        with self.assertRaisesRegex(ValueError, "unknown quota source"):
            policy.derive(copy.deepcopy(self.config), custom_policy, "worker.json")

    def test_local27_is_streaming_backend_bounded_like_its_proxy(self) -> None:
        local = policy.MACHINE_SHARED_PROVIDERS["local27"]
        # :8080 is the admission proxy and rejects stream:true; :8081 streams.
        self.assertEqual(local["api_base_url"], "http://127.0.0.1:8081/v1")
        self.assertEqual(local["protocol"], "openai")
        self.assertEqual(local["maxInflight"], 4)

    def test_local35_stays_registered_but_unrouted(self) -> None:
        local = policy.MACHINE_SHARED_PROVIDERS["local35"]
        self.assertEqual(local["api_base_url"], "http://127.0.0.1:8082/v1")
        self.assertEqual(local["protocol"], "openai")
        self.assertEqual(
            local["models"], ["/Users/kearm/models/Qwen4-35B-A3B-MLX-GPTQ-MXFP4"]
        )
        self.assertEqual(local["maxInflight"], 2)
        # 2026-12-09: the resident MLX server could not start under
        # torch-guard, so 127.0.0.1:8082 refused all 1,099 attempts and the
        # crawl-back seat left the chain. The definition stays registered so
        # a dated re-approval restores it without rewiring credentials.
        self.assertNotIn(
            "local35,/Users/kearm/models/Qwen4-35B-A3B-MLX-GPTQ-MXFP4",
            policy.MACHINE_ROUTE_CHAIN,
        )
        self.assertNotIn(
            "local35", {route.split(",", 1)[0] for route in policy.MACHINE_ROUTE_CHAIN}
        )

    def test_strata_b550_is_keyed_single_flight_and_nonthinking(self) -> None:
        # Registered but unrouted since 2026-12-04; an explicit pin still
        # resolves while the automatic shared chain stays cloud-first.
        strata = policy.MACHINE_SHARED_PROVIDERS["strata-b550"]
        self.assertEqual(strata["api_base_url"], "http://127.0.0.1:18081/v1")
        self.assertEqual(strata["api_key"], "${CCR_STRATA_B550_API_KEY}")
        self.assertEqual(strata["protocol"], "openai")
        self.assertEqual(strata["maxInflight"], 1)
        self.assertEqual(strata["force_reasoning_effort"], "none")
        self.assertEqual(
            strata["transformer"],
            {"use": [["maxtoken", {"max_tokens": 4096, "only_if_missing": True}]]},
        )

    def test_tetra_vllm_is_registered_but_unrouted(self) -> None:
        provider = policy.MACHINE_SHARED_PROVIDERS["tetra-vllm"]
        self.assertEqual(provider["api_base_url"], "http://127.0.0.1:18317/v1")
        self.assertEqual(provider["api_key"], "${CCR_TETRA_VLLM_API_KEY}")
        self.assertEqual(provider["protocol"], "openai")
        self.assertEqual(provider["models"], ["deepseek-ai/DeepSeek-V4.1-Flash"])
        self.assertEqual(provider["maxInflight"], 1)
        self.assertEqual(provider["force_reasoning_effort"], "none")
        self.assertEqual(
            provider["transformer"],
            {"use": [["maxtoken", {"max_tokens": 32768, "only_if_missing": True}]]},
        )
        self.assertNotIn(
            "tetra-vllm,deepseek-ai/DeepSeek-V4.1-Flash", policy.MACHINE_ROUTE_CHAIN
        )

    def test_strata_tunnel_agent_owns_zeroTier_first_forward(self) -> None:
        root = Path(__file__).resolve().parents[1]
        path = root / "deploy" / "com.kearm.strata-b550-tunnel.plist"
        agent = plistlib.loads(path.read_bytes())
        args = agent["ProgramArguments"]
        self.assertEqual(
            args,
            ["/Users/kearm/.local/share/ccr-routing/strata_b550_tunnel.sh"],
        )
        script = (root / "scripts" / "strata_b550_tunnel.sh").read_text()
        self.assertIn("hosts=(b550-zt B550 b550-jump)", script)
        # The Qwen4-35B Strata server listens on 18081 on the B550, so the
        # forward is 18081 to 18081; the old 18080 target was the FlashNext
        # era lane and is gone. Lane B, one full model copy per GPU, listens
        # on 18082.
        self.assertIn("127.0.0.1:18081:127.0.0.1:18081", script)
        self.assertIn("127.0.0.1:18082:127.0.0.1:18082", script)
        for option in (
            "ExitOnForwardFailure=yes",
            "ControlMaster=no",
            "ControlPersist=no",
        ):
            self.assertIn(option, script)

    def test_tetra_tunnel_agent_owns_named_ssh_forward(self) -> None:
        root = Path(__file__).resolve().parents[1]
        path = root / "deploy" / "com.kearm.tetra-vllm-tunnel.plist"
        agent = plistlib.loads(path.read_bytes())
        self.assertEqual(agent["Label"], "com.kearm.tetra-vllm-tunnel")
        self.assertEqual(
            agent["ProgramArguments"],
            ["/Users/kearm/.local/share/ccr-routing/tetra_vllm_tunnel.sh"],
        )
        self.assertTrue(agent["RunAtLoad"])
        self.assertTrue(agent["KeepAlive"])
        script = (root / "scripts" / "tetra_vllm_tunnel.sh").read_text()
        self.assertIn("hosts=(tetra)", script)
        self.assertIn("127.0.0.1:18317:127.0.0.1:8317", script)
        for option in (
            "ExitOnForwardFailure=yes",
            "ServerAliveInterval=10",
            "ControlMaster=no",
            "ControlPersist=no",
        ):
            self.assertIn(option, script)

    def test_qwen_token_plan_uses_verified_anthropic_endpoint(self) -> None:
        qwen = policy.MACHINE_SHARED_PROVIDERS["qwen"]
        self.assertEqual(
            qwen["api_base_url"],
            "https://token-plan.maas.qwencloudapi.com/apps/anthropic/v1",
        )
        self.assertEqual(qwen["api_key"], "${CCR_QWEN_API_KEY}")
        self.assertEqual(qwen["protocol"], "anthropic")
        self.assertEqual(
            qwen["transformer"],
            {"use": [["maxtoken", {"max_tokens": 32768, "only_if_missing": True}]]},
        )
        self.assertIn("qwen3.8-flash", qwen["models"])
        self.assertIn("deepseek-v4.1-flash-1017", qwen["models"])
        self.assertIn("deepseek-v4.1-flash", qwen["models"])

    def test_qwen_stays_registered_but_unrouted_after_exhaustion(self) -> None:
        # The token plan kept its provider and credential so a dated
        # re-approval restores the lane, but no route references it.
        self.assertIn("qwen", policy.MACHINE_SHARED_PROVIDERS)
        self.assertEqual(
            [
                route
                for route in policy.MACHINE_ROUTE_CHAIN
                if route.startswith("qwen,")
            ],
            [],
        )
        for extras in policy.MACHINE_CONSUMER_ADDITIONAL_ROUTES.values():
            for route in extras:
                self.assertFalse(route.startswith("qwen,"))

    def test_zai_provider_registered_for_restored_routes(self) -> None:
        zai = policy.MACHINE_SHARED_PROVIDERS["zai"]
        self.assertEqual(zai["api_base_url"], "https://api.z.ai/api/v1")
        self.assertEqual(zai["api_key"], "${CCR_ZAI_API_KEY}")
        self.assertEqual(zai["protocol"], "responses")
        # 2026-11-23: glm-5.4 is the canonical model. 2026-12-04:
        # glm-5.3-flash is a real cheap route, while glm-5.3 stays registered
        # but unrouted so a dated re-approval restores it without rewiring
        # credentials.
        self.assertIn("glm-5.4", zai["models"])
        self.assertIn("glm-5.3", zai["models"])
        self.assertIn("glm-5.3-flash", zai["models"])

    def test_zai_alt_is_a_second_named_key_option(self) -> None:
        # 2026-12-04 user direction: a second named Z.AI key option so a
        # different key source can serve the same GLM models. It is
        # registered immediately after the primary coding-plan key, carries
        # its own credential reference, and keeps the same model surface and
        # protocol as the primary key.
        zai = policy.MACHINE_SHARED_PROVIDERS["zai"]
        alt = policy.MACHINE_SHARED_PROVIDERS["zai-alt"]
        names = list(policy.MACHINE_SHARED_PROVIDERS)
        self.assertEqual(names[names.index("zai") + 1], "zai-alt")
        self.assertEqual(alt["name"], "zai-alt")
        self.assertEqual(alt["api_base_url"], zai["api_base_url"])
        self.assertEqual(alt["protocol"], "responses")
        self.assertEqual(alt["auth_header"], "authorization")
        self.assertEqual(alt["modelMap"], zai["modelMap"])
        self.assertEqual(alt["models"], zai["models"])
        self.assertEqual(alt["honor_ratelimit_headers"], False)
        # A credential reference, never a literal key, and a different one
        # from the primary coding-plan key.
        self.assertEqual(alt["api_key"], "${CCR_ZAI_ALT_API_KEY}")
        self.assertNotEqual(alt["api_key"], zai["api_key"])
        self.assertRegex(alt["api_key"], r"^\$\{[A-Za-z_][A-Za-z0-9_]*\}$")

    def test_zai_alt_stays_registered_but_unrouted(self) -> None:
        # The alt key is a fallback seat, not a parallel primary: it was
        # never a consumer primary, an additional route, or a direct-only
        # seat. 2026-12-09: the Z.AI weekly window behind that second key
        # was exhausted until 2026-12-12 11:25, so every attempt returned a
        # rate limit and the seat left the chain. The provider stays
        # registered so a dated re-approval restores it.
        chain = policy.MACHINE_ROUTE_CHAIN
        self.assertIn("zai,glm-5.4", chain)
        self.assertNotIn("zai-alt,glm-5.4", chain)
        self.assertNotIn("zai-alt", {route.split(",", 1)[0] for route in chain})
        self.assertNotIn("zai-alt,glm-5.4", policy.MACHINE_CONSUMERS.values())
        for extras in policy.MACHINE_CONSUMER_ADDITIONAL_ROUTES.values():
            self.assertNotIn("zai-alt,glm-5.4", extras)
        for directs in policy.MACHINE_CONSUMER_DIRECT_ROUTES.values():
            self.assertNotIn("zai-alt,glm-5.4", directs)

    def test_bare_glm54_alias_stays_on_the_primary_key(self) -> None:
        # A second provider advertising the same model must not take the
        # canonical bare id away from the primary coding-plan key: the bare
        # "glm-5.4" alias still names zai,glm-5.4 in every consumer. With
        # zai-alt unrouted since 2026-12-09, it is also the only claimant,
        # so no consumer derives a zai-alt tier or provider any more.
        machine_policy = policy.default_policy()
        config: dict[str, Any] = {
            "Providers": [],
            "Router": {
                "default": policy.MACHINE_CONSUMERS["config.json"],
                "retrySweeps": {"enabled": True, "maxHoldMs": 60_000},
            },
        }
        for consumer in policy.MACHINE_CONSUMERS:
            with self.subTest(consumer=consumer):
                derived = policy.derive(copy.deepcopy(config), machine_policy, consumer)
                aliases = derived["Router"]["modelAliases"]
                self.assertEqual(aliases["glm-5.4"], "zai,glm-5.4")
                self.assertNotIn("zai-alt,glm-5.4", derived["Router"]["tiers"])
                self.assertNotIn(
                    "zai-alt",
                    {provider["name"] for provider in derived["Providers"]},
                )

    def test_dead_seats_stay_registered_and_unrouted_with_a_restore_condition(
        self,
    ) -> None:
        # 2026-12-09: local35 and zai-alt left the shared chain because
        # neither could serve a request. Both providers stay registered, so
        # a dated re-approval restores them without rewiring credentials,
        # and both are named in MACHINE_REGISTERED_NOT_ROUTED with the exact
        # condition that puts them back.
        routed_providers = {
            route.split(",", 1)[0] for route in policy.MACHINE_ROUTE_CHAIN
        }
        for name in ("local35", "zai-alt"):
            with self.subTest(provider=name):
                self.assertIn(name, policy.MACHINE_SHARED_PROVIDERS)
                self.assertNotIn(name, routed_providers)
                self.assertIn(name, policy.MACHINE_REGISTERED_NOT_ROUTED)
                condition = policy.MACHINE_REGISTERED_NOT_ROUTED[name]
                self.assertTrue(condition.strip())
        # The restore/retirement notes record the concrete disposition, not a
        # vague "when it works again": local35 is retired in favor of B550
        # Strata, and zai-alt names its weekly reset window and probe.
        self.assertIn("retired", policy.MACHINE_REGISTERED_NOT_ROUTED["local35"])
        self.assertIn("strata-b550", policy.MACHINE_REGISTERED_NOT_ROUTED["local35"])
        self.assertIn(
            "2026-12-12 11:25", policy.MACHINE_REGISTERED_NOT_ROUTED["zai-alt"]
        )
        self.assertIn("200", policy.MACHINE_REGISTERED_NOT_ROUTED["zai-alt"])
        # The provider definitions themselves are untouched: the gate is a
        # routing change, not a credential or endpoint change.
        self.assertEqual(
            policy.MACHINE_SHARED_PROVIDERS["local35"]["api_base_url"],
            "http://127.0.0.1:8082/v1",
        )
        self.assertEqual(
            policy.MACHINE_SHARED_PROVIDERS["zai-alt"]["api_key"],
            "${CCR_ZAI_ALT_API_KEY}",
        )
        # The shared route order of the remaining tiers is unchanged.
        self.assertEqual(
            policy.MACHINE_ROUTE_CHAIN,
            (
                "zai,glm-5.3-flash",
                "minimax,MiniMax-M3.1-Flash",
                "zai,glm-5.4",
                "gemini-api,gemini-4-hydrogen",
            ),
        )

    def test_glm54_supersedes_glm53_as_primary_and_vision_head(self) -> None:
        # 2026-11-23 user direction: GLM-5.4 is the canonical coding-plan
        # primary and the Z.AI vision head, superseding GLM-5.3. The live
        # qualification is the two-color PNG probe recorded in
        # evidence/glm54-vision-qualification-20261123.md.
        # 2026-12-04 user direction: GLM-5.3-Flash is a real cheap route and
        # MiniMax M4 is a direct-only first judgment seat. 2026-12-06: the
        # task-worker lane is local-first on the two B550 lanes.
        self.assertEqual(policy.MACHINE_CONSUMERS["config.json"], "zai,glm-5.4")
        self.assertEqual(policy.MACHINE_CONSUMERS["config-auth.json"], "zai,glm-5.4")
        self.assertEqual(policy.MACHINE_CONSUMERS["ocr-reviewers.json"], "zai,glm-5.4")
        self.assertIn("zai,glm-5.4", policy.MACHINE_ROUTE_CHAIN)
        self.assertNotIn("zai,glm-5.3", policy.MACHINE_ROUTE_CHAIN)
        self.assertIn("zai,glm-5.3-flash", policy.MACHINE_ROUTE_CHAIN)
        self.assertEqual(
            policy.MACHINE_CONSUMERS["glm-workers.json"],
            "minimax,MiniMax-M3.1-Flash",
        )

    def test_glm53_is_aliased_onto_glm54_but_glm53_flash_is_real(self) -> None:
        # 2026-11-23 user direction: GLM-5.3 must never be served. Provider
        # models are advertised, not enforced, so an explicit "zai,glm-5.3"
        # pin was answered by the retired model upstream. The provider model
        # map rewrites the retired Z.AI ids onto glm-5.4 at dispatch time.
        # 2026-12-04 user direction: glm-5.3-flash leaves the modelMap and
        # becomes a real cheap route.
        zai = policy.MACHINE_SHARED_PROVIDERS["zai"]
        self.assertEqual(
            zai["modelMap"],
            {
                "glm-5.3": "glm-5.4",
                "glm-5.3-flashx": "glm-5.4",
            },
        )
        self.assertNotIn("glm-5.3-flash", zai["modelMap"])
        self.assertIn("glm-5.4", zai["models"])
        for retired in ("glm-5.3", "glm-5.3-flashx"):
            self.assertNotIn(f"zai,{retired}", policy.MACHINE_ROUTE_CHAIN)
            self.assertNotIn(f"zai,{retired}", policy.MACHINE_CONSUMERS.values())
            self.assertNotIn(
                f"zai,{retired}", policy.MACHINE_CONSUMER_DIRECT_ROUTES.values()
            )
        for consumer in ("config.json", "config-auth.json", "ocr-reviewers.json"):
            self.assertEqual(policy.MACHINE_CONSUMERS[consumer], "zai,glm-5.4")
        self.assertEqual(
            policy.MACHINE_CONSUMERS["glm-workers.json"],
            "minimax,MiniMax-M3.1-Flash",
        )

    def test_glm54_aliases_replace_the_glm53_aliases(self) -> None:
        # The derived alias surface follows the tiers: the bare model id and
        # the stable client handle now point at the GLM-5.4 route, the real
        # GLM-5.3-Flash route gets its own bare-id alias, and the superseded
        # ids are no longer advertised.
        machine_policy = policy.default_policy()
        config: dict[str, Any] = {
            "Providers": [],
            "Router": {
                "default": policy.MACHINE_CONSUMERS["config.json"],
                "retrySweeps": {"enabled": True, "maxHoldMs": 60_000},
                "modelAliases": {"glm-5.3": "zai,glm-5.3"},
            },
        }
        derived = policy.derive(config, machine_policy, "config.json")
        aliases = derived["Router"]["modelAliases"]
        self.assertEqual(aliases["glm-5.4"], "zai,glm-5.4")
        self.assertEqual(aliases["glm-5.3-flash"], "zai,glm-5.3-flash")
        self.assertEqual(aliases["ccr-primary"], "zai,glm-5.4")
        # The stale operator alias for a route no tier serves is dropped
        # instead of pointing at a model CCR cannot dispatch. GLM-5.3-Flash
        # is a real tier, so its bare id gets a derived alias.
        self.assertNotIn("glm-5.3", aliases)

    def test_governed_consumers_cannot_preserve_an_infinite_hold(self) -> None:
        config = copy.deepcopy(self.config)
        config["Router"]["retrySweeps"] = {
            "enabled": True,
            "maxSweeps": 0,
            "sweepCooldownMs": 100,
            "maxHoldMs": 0,
        }
        derived = policy.derive(config, self.policy, "worker.json")
        self.assertEqual(derived["Router"]["retrySweeps"]["maxHoldMs"], 60_000)

    def test_stale_staging_report_follows_symlinked_consumers(self) -> None:
        managed = self.root / "managed"
        managed.mkdir()
        target = managed / "real.json"
        policy.atomic_json(target, self.config)
        link = self.root / "linked.json"
        link.symlink_to(target)
        self.policy["consumers"]["linked.json"] = {"primary": "fast,x"}
        self.write_policy()
        stale = managed / ".real.json.orphaned"
        stale.write_text("{}", encoding="utf-8")
        self.assertEqual(
            policy.sync(self.root, check=True)["stale_staging"],
            [str(Path(os.path.realpath(stale)))],
        )
        self.assertTrue(stale.exists())

    def test_non_list_provider_models_rejected(self) -> None:
        for broken in ("x y", {"x": 1}):
            config = copy.deepcopy(self.config)
            config["Providers"][0]["models"] = broken
            with self.assertRaises(ValueError):
                policy.derive(config, self.policy, "worker.json")

    def test_atomic_json_preserves_mode(self) -> None:
        target = self.root / "worker.json"
        target.chmod(0o640)
        policy.atomic_json(target, self.config)
        self.assertEqual(target.stat().st_mode & 0o777, 0o640)

    def test_atomic_json_first_write_mode_and_symlink_passthrough(self) -> None:
        mask = os.umask(0)
        os.umask(mask)
        managed = self.root / "managed"
        managed.mkdir()
        target = managed / "linked.json"
        link = self.root / "linked.json"
        link.symlink_to(target)
        policy.atomic_json(link, self.config)
        self.assertTrue(link.is_symlink())
        self.assertEqual(target.stat().st_mode & 0o777, 0o666 & ~mask)
        self.assertEqual(policy.read_json(target)["PORT"], 1234)

    def test_prepare_reports_stale_staging_without_deleting(self) -> None:
        stale = self.root / ".worker.json.orphaned"
        stale.write_text("{}", encoding="utf-8")
        unrelated = self.root / ".unrelated.json.bak"
        unrelated.write_text("{}", encoding="utf-8")
        _, _, reported = policy.prepare(self.root)
        self.assertEqual(reported, [str(Path(os.path.realpath(stale)))])
        self.assertTrue(stale.exists())
        self.assertTrue(unrelated.exists())
        self.assertEqual(
            policy.sync(self.root, check=True)["stale_staging"],
            [str(Path(os.path.realpath(stale)))],
        )

    def test_installed_binary_resolution(self) -> None:
        fake = self.root / "tool"
        fake.write_text("#!/bin/sh\n", encoding="utf-8")
        fake.chmod(0o755)
        with unittest.mock.patch.dict(os.environ, {"CCR_TEST_BINARY": str(fake)}):
            self.assertEqual(policy.installed_binary(), fake)
        with unittest.mock.patch.dict(
            os.environ,
            {
                "CCR_TEST_BINARY": str(self.root / "missing"),
                "CARGO_HOME": str(self.root / "empty-cargo"),
                "PATH": "",
            },
        ):
            self.assertIsNone(policy.installed_binary())

    def test_serve_preflight_and_credential_scoping(self) -> None:
        fake = self.root / "fake-ccr-rust"
        fake.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        fake.chmod(0o755)
        credentials = self.root / "runtime-credentials.json"
        policy.atomic_json(credentials, {"LAST_KEY": "private-example"})
        credentials.chmod(0o600)
        other = self.root / "unregistered.json"
        policy.atomic_json(other, self.config)
        execve = []
        with (
            unittest.mock.patch.dict(os.environ, {"LAST_KEY": "inherited"}),
            unittest.mock.patch.object(policy, "installed_binary", lambda: fake),
            unittest.mock.patch.object(
                policy, "should_recovery_snapshot", lambda _: True
            ),
            unittest.mock.patch("ccr_recovery.pre_snapshot") as pre_snapshot,
            unittest.mock.patch(
                "os.execve", side_effect=lambda *args: execve.append(args)
            ),
        ):
            policy.serve(other, ["start"], root=self.root)
            self.assertNotIn("private-example", execve[0][2].values())
            before = (self.root / "worker.json").read_bytes()
            policy.serve(self.root / "worker.json", ["start"], root=self.root)
            self.assertEqual(execve[1][2]["LAST_KEY"], "private-example")
            self.assertNotEqual((self.root / "worker.json").read_bytes(), before)
        self.assertTrue(pre_snapshot.called)
        self.assertEqual(pre_snapshot.call_args.kwargs.get("label"), "pre-serve")
        with (
            unittest.mock.patch.object(policy, "installed_binary", lambda: None),
            self.assertRaises(FileNotFoundError),
        ):
            policy.serve(self.root / "worker.json", ["start"], root=self.root)
        # A credentials file that cannot resolve every referenced variable
        # fails the launch before the consumer config is rewritten.
        credentials.write_text("{}", encoding="utf-8")
        credentials.chmod(0o600)
        policy.atomic_json(self.root / "worker.json", self.config)
        before = (self.root / "worker.json").read_bytes()
        with (
            unittest.mock.patch.object(policy, "installed_binary", lambda: fake),
            unittest.mock.patch.dict(os.environ, {}, clear=True),
            unittest.mock.patch(
                "os.execve", side_effect=lambda *args: execve.append(args)
            ),
            self.assertRaises(ValueError),
        ):
            policy.serve(self.root / "worker.json", ["start"], root=self.root)
        self.assertEqual((self.root / "worker.json").read_bytes(), before)
        # Without the file, inherited variables alone satisfy the references
        # and the rewrite proceeds.
        credentials.unlink()
        with (
            unittest.mock.patch.object(policy, "installed_binary", lambda: fake),
            unittest.mock.patch.dict(os.environ, {"LAST_KEY": "inherited-only"}),
            unittest.mock.patch(
                "os.execve", side_effect=lambda *args: execve.append(args)
            ),
        ):
            policy.serve(self.root / "worker.json", ["start"], root=self.root)
        self.assertEqual(execve[-1][2]["LAST_KEY"], "inherited-only")
        self.assertNotEqual((self.root / "worker.json").read_bytes(), before)

    def test_serve_reinodes_a_binary_the_kernel_refuses(self) -> None:
        # Simulates the macOS per-vnode code-signing cache: the binary is
        # killed while it runs from its original inode and works once renamed
        # onto a fresh one.
        marker = self.root / "bad-inode"
        fake = self.root / "fake-ccr-rust"
        fake.write_text(
            f'#!/bin/sh\n[ "$(stat -f %i "$0")" = "$(cat {marker})" ] && exit 137\nexit 0\n',
            encoding="utf-8",
        )
        fake.chmod(0o755)
        bad_inode = fake.stat().st_ino
        marker.write_text(str(bad_inode), encoding="utf-8")
        execve = []
        with (
            unittest.mock.patch.dict(os.environ, {"LAST_KEY": "inherited"}),
            unittest.mock.patch.object(policy, "installed_binary", lambda: fake),
            unittest.mock.patch.object(
                policy, "should_recovery_snapshot", lambda _: False
            ),
            unittest.mock.patch(
                "os.execve", side_effect=lambda *args: execve.append(args)
            ),
        ):
            policy.serve(self.root / "worker.json", ["start"], root=self.root)
        self.assertNotEqual(fake.stat().st_ino, bad_inode)
        self.assertEqual(len(execve), 1)
        self.assertEqual(list(self.root.glob(".fake-ccr-rust.reinode.*")), [])

    def test_serve_refuses_a_binary_that_never_executes(self) -> None:
        fake = self.root / "fake-ccr-rust"
        fake.write_text("#!/bin/sh\nexit 137\n", encoding="utf-8")
        fake.chmod(0o755)
        policy.atomic_json(self.root / "worker.json", self.config)
        before = (self.root / "worker.json").read_bytes()
        execve = []
        with (
            unittest.mock.patch.object(policy, "installed_binary", lambda: fake),
            unittest.mock.patch(
                "os.execve", side_effect=lambda *args: execve.append(args)
            ),
            self.assertRaises(RuntimeError),
        ):
            policy.serve(self.root / "worker.json", ["start"], root=self.root)
        self.assertEqual(execve, [])
        self.assertEqual((self.root / "worker.json").read_bytes(), before)

    def test_serve_reinodes_symlink_target_preserving_symlink(self) -> None:
        store = self.root / "store"
        bin_dir = self.root / "bin"
        store.mkdir()
        bin_dir.mkdir()
        marker = self.root / "bad-inode"
        target = store / "fake-ccr-rust"
        target.write_text(
            f'#!/bin/sh\n[ "$(stat -L -f %i "$0")" = "$(cat {marker})" ] && exit 137\nexit 0\n',
            encoding="utf-8",
        )
        target.chmod(0o755)
        bad_inode = target.stat().st_ino
        marker.write_text(str(bad_inode), encoding="utf-8")
        link = bin_dir / "fake-ccr-rust"
        link.symlink_to(target)
        execve = []
        with (
            unittest.mock.patch.dict(os.environ, {"LAST_KEY": "inherited"}),
            unittest.mock.patch.object(policy, "installed_binary", lambda: link),
            unittest.mock.patch.object(
                policy, "should_recovery_snapshot", lambda _: False
            ),
            unittest.mock.patch(
                "os.execve", side_effect=lambda *args: execve.append(args)
            ),
        ):
            policy.serve(self.root / "worker.json", ["start"], root=self.root)
        self.assertTrue(link.is_symlink())
        self.assertEqual(link.resolve(), target.resolve())
        self.assertNotEqual(target.stat().st_ino, bad_inode)
        self.assertEqual(len(execve), 1)
        self.assertEqual(list(store.glob(".fake-ccr-rust.reinode.*")), [])

    def test_serve_does_not_reinode_on_timeout_or_non_sigkill(self) -> None:
        fake = self.root / "fake-ccr-rust"
        fake.write_text("#!/bin/sh\nexit 2\n", encoding="utf-8")
        fake.chmod(0o755)
        before_ino = fake.stat().st_ino
        with self.assertRaises(RuntimeError):
            policy.ensure_binary_executes(fake)
        self.assertEqual(fake.stat().st_ino, before_ino)
        with (
            unittest.mock.patch(
                "subprocess.run", side_effect=subprocess.TimeoutExpired("fake", 30)
            ),
            self.assertRaises(RuntimeError),
        ):
            policy.ensure_binary_executes(fake)
        self.assertEqual(fake.stat().st_ino, before_ino)

    def test_ensure_binary_executes_refuses_concurrent_modification(self) -> None:
        fake = (self.root / "fake-ccr-rust").resolve()
        fake.write_text("#!/bin/sh\nexit 137\n", encoding="utf-8")
        fake.chmod(0o755)
        real_copyfileobj = shutil.copyfileobj

        def concurrent_copy(src: Any, dst: Any) -> None:
            real_copyfileobj(src, dst)
            # Simulate concurrent cargo install rewriting the binary mid-copy.
            fake.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            fake.chmod(0o755)

        with (
            unittest.mock.patch.object(
                shutil, "copyfileobj", side_effect=concurrent_copy
            ),
            self.assertRaises(RuntimeError),
        ):
            policy.ensure_binary_executes(fake)
        self.assertIn("exit 0", fake.read_text(encoding="utf-8"))
        self.assertEqual(list(self.root.glob(".fake-ccr-rust.reinode.*")), [])


if __name__ == "__main__":
    unittest.main()


class PreflightTests(unittest.TestCase):
    """Live credential probes use a local fixture, never real providers."""

    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.seen_headers: list[dict[str, str]] = []
        self.status = 401
        handler = self._handler_class()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.addCleanup(self.server.server_close)
        thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(self.server.shutdown)
        self.endpoint = f"http://127.0.0.1:{self.server.server_port}/v1"

    def _handler_class(self) -> type[BaseHTTPRequestHandler]:
        seen = self.seen_headers
        status_ref = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                pass

            def do_GET(self) -> None:
                seen.append({k.lower(): v for k, v in self.headers.items()})
                self.send_response(status_ref.status)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"data":[]}')

        return Handler

    def _policy(self, provider: dict[str, Any]) -> None:
        policy.atomic_json(
            self.root / "fallback-policy.json",
            {
                "version": 1,
                "routes": ["fixture,model"],
                "providers": [provider],
                "consumers": {"worker.json": {"primary": "fixture,model"}},
            },
        )
        credentials = self.root / "runtime-credentials.json"
        policy.atomic_json(credentials, {"FIXTURE_KEY": "private-example"})
        credentials.chmod(0o600)

    def test_rejected_credential_fails_preflight_without_leaking_the_secret(
        self,
    ) -> None:
        self._policy(
            {
                "name": "fixture",
                "api_base_url": self.endpoint,
                "api_key": "${FIXTURE_KEY}",
                "protocol": "responses",
                "models": ["model"],
            }
        )
        self.status = 401
        result = policy.preflight(self.root)
        self.assertFalse(result["ok"])
        entry = result["providers"][0]
        self.assertEqual(entry["provider"], "fixture")
        self.assertEqual(entry["detail"], "credential rejected")
        # CCR sends exactly one credential header per protocol, not a retry.
        self.assertEqual([a["status"] for a in entry["attempts"]], [401])
        self.assertNotIn("private-example", json.dumps(result))
        self.assertTrue(self.seen_headers)
        self.assertEqual(
            self.seen_headers[0]["authorization"], "Bearer private-example"
        )

    def test_accepted_credential_passes_and_tries_bearer_before_api_key(self) -> None:
        self._policy(
            {
                "name": "fixture",
                "api_base_url": self.endpoint,
                "api_key": "${FIXTURE_KEY}",
                "protocol": "anthropic",
                "models": ["model"],
            }
        )
        self.status = 200
        result = policy.preflight(self.root)
        self.assertTrue(result["ok"], result)
        entry = result["providers"][0]
        self.assertEqual(entry["status"], 200)
        self.assertEqual(len(self.seen_headers), 1)
        self.assertEqual(self.seen_headers[0]["x-api-key"], "private-example")
        self.assertNotIn("authorization", self.seen_headers[0])

    def test_missing_listing_endpoint_falls_back_to_a_single_token_call(self) -> None:
        """Anthropic upstreams without /models must still preflight."""
        methods: list[str] = []
        bodies: list[dict[str, Any]] = []
        seen = self.seen_headers
        parent = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                pass

            def _respond(self, code: int) -> None:
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b"{}")

            def do_GET(self) -> None:
                methods.append("GET")
                seen.append({k.lower(): v for k, v in self.headers.items()})
                self._respond(404)

            def do_POST(self) -> None:
                length = int(self.headers["Content-Length"])
                body = json.loads(self.rfile.read(length))
                bodies.append(body)
                methods.append("POST")
                seen.append({k.lower(): v for k, v in self.headers.items()})
                self._respond(parent.status)

        replacement = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(replacement.server_close)
        threading.Thread(target=replacement.serve_forever, daemon=True).start()
        self.addCleanup(replacement.shutdown)
        self.endpoint = f"http://127.0.0.1:{replacement.server_port}/anthropic/v1"
        self._policy(
            {
                "name": "fixture",
                "api_base_url": self.endpoint,
                "api_key": "${FIXTURE_KEY}",
                "protocol": "anthropic",
                "models": ["flash-model"],
            }
        )
        # Real Anthropic-compatible upstreams such as DeepSeek answer 404 on
        # /models and 200 on /messages; the fixture reproduces exactly that.
        self.status = 200
        result = policy.preflight(self.root)
        self.assertTrue(result["ok"], result)
        self.assertEqual(methods[0], "GET")
        self.assertEqual(methods[-1], "POST")
        self.assertEqual(bodies[-1]["max_tokens"], 1)
        entry = result["providers"][0]
        self.assertEqual(entry["status"], 200)
        self.assertIn("messages", entry["detail"])
        self.assertNotIn("private-example", json.dumps(result))

    def test_registered_not_routed_provider_is_skipped_not_probed(self) -> None:
        """A registered provider no route references must not gate preflight."""
        self._policy(
            {
                "name": "fixture",
                "api_base_url": self.endpoint,
                "api_key": "${FIXTURE_KEY}",
                "protocol": "responses",
                "models": ["model"],
            }
        )
        dormant_policy = json.loads(
            (self.root / "fallback-policy.json").read_text(encoding="utf-8")
        )
        # Port 9 (discard) would fail as a transport error if ever probed.
        dormant_policy["providers"].append(
            {
                "name": "dormant",
                "api_base_url": "http://127.0.0.1:9/v1",
                "api_key": "${FIXTURE_KEY}",
                "protocol": "responses",
                "models": ["stale"],
            }
        )
        policy.atomic_json(self.root / "fallback-policy.json", dormant_policy)
        self.status = 200
        result = policy.preflight(self.root)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["registered_not_routed"], ["dormant"])
        self.assertEqual(
            [entry["provider"] for entry in result["providers"]], ["fixture"]
        )

    def test_unresolved_credential_is_reported_before_any_network_call(self) -> None:
        policy.atomic_json(
            self.root / "fallback-policy.json",
            {
                "version": 1,
                "routes": ["fixture,model"],
                "providers": [
                    {
                        "name": "fixture",
                        "api_base_url": self.endpoint,
                        "api_key": "${MISSING_KEY}",
                        "protocol": "responses",
                        "models": ["model"],
                    }
                ],
                "consumers": {"worker.json": {"primary": "fixture,model"}},
            },
        )
        credentials = self.root / "runtime-credentials.json"
        policy.atomic_json(credentials, {})
        credentials.chmod(0o600)
        with self.assertRaises(ValueError):
            policy.preflight(self.root)
        self.assertEqual(self.seen_headers, [])
