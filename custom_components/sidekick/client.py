"""Versioned WebSocket protocol client; independent of Home Assistant."""

from __future__ import annotations

from typing import Any
from uuid import UUID

TEMPERATURE_POLICIES = ("cpu_temperature", "gpu_temperature")


class AgentError(Exception):
    """Agent communication or protocol failure."""


class InvalidAuth(AgentError):
    """Pairing token was rejected."""


class ActionError(AgentError):
    """An action failed or its outcome is unknown."""


def snapshot(message: Any) -> dict[str, Any]:
    """Validate the wire contract and discard metrics excluded by local policy."""
    try:
        if message["type"] != "snapshot":
            raise ValueError
        data = message["data"]
        if type(data["protocol"]) is not int or data["protocol"] != 1:
            raise ValueError
        device = data["device"]
        UUID(device["id"])
        for key in ("id", "name", "os", "version"):
            if not isinstance(device[key], str) or not 0 < len(device[key]) <= 255:
                raise ValueError
        exposure = {**data["exposure"]}
        if any(type(exposure[key]) is not bool for key in ("cpu", "memory", "shutdown")):
            raise ValueError
        # Earlier protocol-v1 agents omit these optional permissions.
        for policy in ("audio", *TEMPERATURE_POLICIES):
            if type(exposure.setdefault(policy, False)) is not bool:
                raise ValueError
        metrics = {}
        cpu = data["metrics"].get("cpu_percent")
        if exposure["cpu"] and cpu is not None:
            if type(cpu) not in (int, float) or not 0 <= cpu <= 100:
                raise ValueError
            metrics["cpu_percent"] = cpu
        # A percentage from an older agent cannot be converted without total RAM.
        memory = data["metrics"].get("memory_bytes")
        if exposure["memory"] and memory is not None:
            if type(memory) is not int or not 0 <= memory < 2**64:
                raise ValueError
            metrics["memory_bytes"] = memory
        for policy in TEMPERATURE_POLICIES:
            key = f"{policy}_c"
            value = data["metrics"].get(key)
            if exposure[policy] and value is not None:
                if type(value) not in (int, float) or not 0 < value <= 150:
                    raise ValueError
                metrics[key] = value
        muted = data["metrics"].get("audio_muted")
        if exposure["audio"] and muted is not None:
            if type(muted) is not bool:
                raise ValueError
            metrics["audio_muted"] = muted
        return {"protocol": 1, "device": dict(device), "exposure": exposure, "metrics": metrics}
    except (KeyError, TypeError, ValueError, AttributeError) as err:
        raise AgentError("Invalid or unsupported agent snapshot") from err
