import pytest
from custom_components.sidekick.client import AgentError, snapshot
from .conftest import make_snapshot


def test_disabled_values_are_discarded():
    data = snapshot(make_snapshot(cpu=False, memory=False))
    assert data["metrics"] == {}


@pytest.mark.parametrize("value", [0, 6_100_000_123, 2**64 - 1])
def test_ram_preserves_exact_unsigned_byte_counts(value):
    message = make_snapshot(cpu=False)
    message["data"]["metrics"].update(memory_bytes=value, memory_percent=61.0)
    assert snapshot(message)["metrics"] == {"memory_bytes": value}


@pytest.mark.parametrize("value", [True, False, -1, 1.0, 1.5, "1024", 2**64, float("nan"), float("inf")])
def test_ram_rejects_invalid_byte_counts_only_when_shared(value):
    message = make_snapshot()
    message["data"]["metrics"]["memory_bytes"] = value
    with pytest.raises(AgentError):
        snapshot(message)
    message["data"]["exposure"]["memory"] = False
    assert snapshot(message)["metrics"] == {"cpu_percent": 42.0}


@pytest.mark.parametrize(
    "mutate",
    [
        lambda m: m["data"].update(protocol=2),
        lambda m: m["data"]["device"].update(id="bad"),
        lambda m: m["data"]["exposure"].update(cpu="yes"),
        lambda m: m["data"]["metrics"].update(cpu_percent=float("nan")),
        lambda m: m["data"]["metrics"].update(cpu_percent=101),
        lambda m: m["data"].update(metrics=[]),
    ],
)
def test_invalid_snapshots(mutate):
    message = make_snapshot()
    mutate(message)
    with pytest.raises(AgentError):
        snapshot(message)


def test_audio_protocol_is_backward_compatible_and_permission_filtered():
    old = snapshot(make_snapshot())
    assert old["exposure"]["audio"] is False
    message = make_snapshot(audio=False)
    message["data"]["metrics"]["audio_muted"] = True
    assert "audio_muted" not in snapshot(message)["metrics"]
    message["data"]["exposure"]["audio"] = True
    assert snapshot(message)["metrics"]["audio_muted"] is True
    message["data"]["metrics"]["audio_muted"] = 1
    with pytest.raises(AgentError):
        snapshot(message)
    message["data"]["exposure"]["audio"] = "yes"
    with pytest.raises(AgentError):
        snapshot(message)


@pytest.mark.parametrize("policy", ["cpu_temperature", "gpu_temperature"])
def test_temperature_protocol_is_optional_and_independent_of_usage(policy):
    key = f"{policy}_c"
    message = make_snapshot(cpu=False, memory=False)
    message["data"]["metrics"][key] = 53.5
    assert snapshot(message)["exposure"][policy] is False
    assert snapshot(message)["metrics"] == {}
    message["data"]["exposure"][policy] = True
    assert snapshot(message)["metrics"] == {key: 53.5}
    message["data"]["metrics"][key] = 150
    assert snapshot(message)["metrics"] == {key: 150}
    message["data"]["metrics"][key] = None
    assert snapshot(message)["metrics"] == {}
    message["data"]["exposure"][policy] = 1
    with pytest.raises(AgentError):
        snapshot(message)


@pytest.mark.parametrize("value", [True, "42.5", 0, -1, 150.1, float("nan"), float("inf"), 10**400])
def test_invalid_temperature_readings_are_rejected(value):
    message = make_snapshot(gpu_temperature=True)
    message["data"]["metrics"]["gpu_temperature_c"] = value
    with pytest.raises(AgentError):
        snapshot(message)
