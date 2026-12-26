#!/usr/bin/env python3
"""
Provider API validation script.

Tests Z.AI and MiniMax modern APIs to understand their actual response format.
This helps ensure transformer updates match real API behavior.

Every configured provider is a required check: an API error, a missing optional
dependency, or a violated response contract raises, and ``main`` exits non-zero.
Providers without an API key are reported as skipped, never as tested.
"""

import os
import sys
from typing import Any

try:
    from openai import OpenAI  # ty: ignore[import-not-found]

    HAS_OPENAI = True
except ImportError:
    HAS_OPENAI = False


class ValidationError(RuntimeError):
    """Raised when a provider response violates the expected contract."""


def _request_zai_thinking(client: Any) -> dict[str, Any]:
    """Issue the mocked Z.AI thinking request and return its response contract."""
    response = client.chat.completions.create(
        model="glm-5.1",
        messages=[{"role": "user", "content": "What is 2+2? Think step by step."}],
        max_tokens=500,
        extra_body={"thinking": {"type": "enabled"}},
        stream=False,
    )
    choices = response.get("choices") if isinstance(response, dict) else None
    if not isinstance(choices, list) or not choices:
        raise ValidationError("Z.AI thinking request returned no choices")
    message = choices[0].get("message")
    _expect(message is not None, "Z.AI thinking request returned an empty message")
    return {"choices": choices}


def test_zai_thinking_request_mocked() -> None:
    """Assert the mocked request passes extra_body and surfaces request failures."""

    class _MockCompletions:
        def __init__(self, response: dict[str, Any] | None = None) -> None:
            self.response = response
            self.kwargs: dict[str, Any] | None = None

        def create(self, **kwargs: Any) -> dict[str, Any]:
            self.kwargs = kwargs
            if self.response is None:
                raise RuntimeError("upstream request failed")
            return self.response

    def _client(response: dict[str, Any] | None) -> tuple[Any, _MockCompletions]:
        completions = _MockCompletions(response)
        chat = type("_Chat", (), {"completions": completions})()
        client = type("_Client", (), {"chat": chat})()
        return client, completions

    success_client, success = _client(
        {"choices": [{"message": {"role": "assistant", "content": "4"}}]},
    )
    _request_zai_thinking(success_client)
    _expect(
        success.kwargs is not None
        and success.kwargs["extra_body"] == {"thinking": {"type": "enabled"}},
        "thinking request must pass extra_body={'thinking': {'type': 'enabled'}}",
    )
    failure_client, _ = _client(None)
    try:
        _request_zai_thinking(failure_client)
    except RuntimeError as exc:
        _expect(
            str(exc) == "upstream request failed",
            f"unexpected request failure: {exc}",
        )
    else:
        raise ValidationError("expected the mocked request failure to propagate")


def _require_openai() -> None:
    if not HAS_OPENAI:
        raise ValidationError(
            "the openai package is required to validate provider APIs"
        )


def _expect(condition: bool, message: str) -> None:
    """Raise a validation failure when a response contract is violated."""
    if not condition:
        raise ValidationError(message)


def test_zai_api() -> dict[str, Any]:
    """Test Z.AI GLM-5.2 API response format."""
    api_key = os.environ.get("ZAI_API_KEY")
    if not api_key:
        print("SKIP: ZAI_API_KEY not set")
        return {"status": "skipped"}

    _require_openai()
    print("\n=== Testing Z.AI GLM-5.2 ===")

    client = OpenAI(api_key=api_key, base_url="https://api.z.ai/api/coding/paas/v4")
    failures: list[str] = []

    # Test 1: Basic request with reasoning_effort
    print("\n1. Testing with reasoning_effort parameter...")
    try:
        response = client.chat.completions.create(
            model="glm-5.2",
            messages=[
                {"role": "system", "content": "You are a helpful assistant."},
                {"role": "user", "content": "What is 2+2? Think step by step."},
            ],
            max_tokens=500,
            reasoning_effort="high",  # New parameter for GLM-5.2
            stream=False,
        )
        print(f"Response structure: {response.model_dump(exclude={'choices'})}")
        _expect(bool(response.choices), "Z.AI returned no choices")
        print(
            f"First choice keys: {response.choices[0].model_dump(exclude={'message'}).keys()}"
        )
        msg = response.choices[0].message
        _expect(msg is not None, "Z.AI returned an empty message")
        print(
            f"Message keys: {msg.model_dump(exclude={'content'}).keys() if hasattr(msg, 'model_dump') else dir(msg)}"
        )
        print(f"Content preview: {msg.content[:200] if msg.content else 'None'}...")
        if hasattr(msg, "reasoning_content"):
            print(
                f"Reasoning: {msg.reasoning_content[:100] if msg.reasoning_content else 'None'}..."
            )
    except Exception as exc:
        failures.append(f"reasoning_effort request: {exc}")

    # Test 2: Check if thinking parameter works
    print("\n2. Testing with thinking parameter...")
    try:
        response = client.chat.completions.create(
            model="glm-5.1",
            messages=[{"role": "user", "content": "What is 2+2? Think step by step."}],
            max_tokens=500,
            extra_body={"thinking": {"type": "enabled"}},
            stream=False,
        )
        _expect(bool(response.choices), "Z.AI thinking request returned no choices")
        msg = response.choices[0].message
        _expect(msg is not None, "Z.AI thinking request returned an empty message")
        print(f"Content: {msg.content[:200] if msg.content else 'None'}...")
        if hasattr(msg, "reasoning_content"):
            print(f"Reasoning present: {bool(msg.reasoning_content)}")
    except Exception as exc:
        failures.append(f"thinking parameter: {exc}")

    # Test 3: Streaming check
    print("\n3. Testing streaming response...")
    try:
        stream = client.chat.completions.create(
            model="glm-5.2",
            messages=[{"role": "user", "content": "Say 'hello'"}],
            max_tokens=50,
            stream=True,
        )
        chunks = []
        for chunk in stream:
            chunks.append(chunk)
            if len(chunks) >= 5:
                break
        _expect(bool(chunks), "Z.AI streaming returned no chunks")
        print(f"First chunk keys: {chunks[0].model_dump(exclude={'choices'}).keys()}")
        if chunks[0].choices:
            delta = chunks[0].choices[0].delta
            print(
                f"Delta keys: {delta.model_dump(exclude={'content'}).keys() if hasattr(delta, 'model_dump') else [k for k in dir(delta) if not k.startswith('_')]}"
            )
    except Exception as exc:
        failures.append(f"streaming: {exc}")

    if failures:
        raise ValidationError("Z.AI validation failed: " + "; ".join(failures))
    return {"status": "passed"}


def test_minimax_api() -> dict[str, Any]:
    """Test MiniMax M3 API response format."""
    api_key = os.environ.get("MINIMAX_API_KEY")
    if not api_key:
        print("SKIP: MINIMAX_API_KEY not set")
        return {"status": "skipped"}

    _require_openai()
    print("\n=== Testing MiniMax M3 ===")

    client = OpenAI(api_key=api_key, base_url="https://api.minimax.io/v1")
    failures: list[str] = []

    # Test 1: OpenAI-compatible endpoint
    print("\n1. Testing OpenAI-compatible endpoint...")
    try:
        response = client.chat.completions.create(
            model="MiniMax-M3",
            messages=[
                {"role": "system", "content": "You are a helpful assistant."},
                {"role": "user", "content": "What is 2+2? Think step by step."},
            ],
            max_tokens=500,
            extra_body={"reasoning_split": True},  # Current transformer uses this
            stream=False,
        )
        _expect(bool(response.choices), "MiniMax returned no choices")
        msg = response.choices[0].message
        _expect(msg is not None, "MiniMax returned an empty message")
        print(f"Content preview: {msg.content[:200] if msg.content else 'None'}...")
        if hasattr(msg, "reasoning_details") or hasattr(msg, "reasoning_content"):
            reasoning = getattr(msg, "reasoning_details", None) or getattr(
                msg, "reasoning_content", None
            )
            print(f"Reasoning present: {bool(reasoning)}")
            if reasoning:
                text = str(reasoning)
                print(f"Reasoning preview: {text[:100]}...")
    except Exception as exc:
        failures.append(f"openai endpoint: {exc}")

    # Test 2: Try Anthropic-compatible endpoint
    print("\n2. Testing Anthropic-compatible endpoint...")
    try:
        import anthropic  # ty: ignore[import-not-found]

        a_client = anthropic.Anthropic(
            api_key=api_key, base_url="https://api.minimax.io/anthropic"
        )

        response = a_client.messages.create(
            model="MiniMax-M3",
            max_tokens=500,
            messages=[{"role": "user", "content": "What is 2+2? Think step by step."}],
            thinking={"type": "adaptive"},  # M3 uses adaptive thinking
        )

        print(f"Response type: {response.type}")
        _expect(
            bool(response.content),
            "MiniMax Anthropic endpoint returned no content blocks",
        )
        print(f"Number of content blocks: {len(response.content)}")
        for i, block in enumerate(response.content):
            print(f"Block {i}: type={block.type}, ", end="")
            if block.type == "thinking":
                print(f"thinking length={len(block.thinking)}")
            elif block.type == "text":
                print(f"text preview={block.text[:50]}...")
            else:
                print("other")
    except ImportError as exc:
        failures.append(f"anthropic dependency: {exc}")
    except Exception as exc:
        failures.append(f"anthropic endpoint: {exc}")

    # Test 3: Check M2.7 behavior for comparison
    print("\n3. Testing M2.7 for comparison...")
    try:
        response = client.chat.completions.create(
            model="MiniMax-M2.7",
            messages=[{"role": "user", "content": "What is 2+2?"}],
            max_tokens=200,
            extra_body={"reasoning_split": True},
            stream=False,
        )
        _expect(bool(response.choices), "MiniMax M2.7 returned no choices")
        msg = response.choices[0].message
        _expect(msg is not None, "MiniMax M2.7 returned an empty message")
        print(f"M2.7 Content: {msg.content[:200] if msg.content else 'None'}...")
    except Exception as exc:
        failures.append(f"m2.7 comparison: {exc}")

    if failures:
        raise ValidationError("MiniMax validation failed: " + "; ".join(failures))
    return {"status": "passed"}


def main() -> int:
    print("Provider API Validation Script")
    print("=" * 50)

    results: dict[str, dict[str, Any]] = {}
    failed: list[str] = []
    for name, test in (("zai", test_zai_api), ("minimax", test_minimax_api)):
        try:
            results[name] = test()
        except Exception as exc:
            results[name] = {"status": "failed", "error": str(exc)}
            failed.append(name)
            print(f"{name} validation failed: {exc}", file=sys.stderr)

    print("\n=== Summary ===")
    for name, result in results.items():
        print(f"{name}: {result['status']}")
        if "error" in result:
            print(f"  {result['error']}")

    if failed:
        print(f"Provider validation failed: {', '.join(failed)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
