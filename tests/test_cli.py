"""Pair the real Sidekick CLI with Home Assistant over a private TLS test server."""

import asyncio
from contextlib import suppress
import json
import os
from pathlib import Path
import re
import stat
import sys

import pytest
from homeassistant.config_entries import SOURCE_RECONFIGURE
from homeassistant.helpers import entity_registry as er

from custom_components.sidekick.const import DOMAIN
from custom_components.sidekick.pairing import digest
from .conftest import eventually
from .test_integration import begin

pytestmark = pytest.mark.parametrize("pairing_server", ["tls"], indirect=True)


class Sidekick:
    def __init__(self, directory, server):
        self.binary = Path(
            "target/debug/sidekick.exe" if sys.platform == "win32" else "target/debug/sidekick"
        ).resolve()
        if not self.binary.is_file():
            pytest.fail("Build the Sidekick CLI with cargo build -p sidekick --locked")
        self.directory = directory
        self.url = str(server.make_url("/")).rstrip("/")
        self.ca = server.trust_ca
        self.processes = set()
        self.launch_requested = False
        self.output = bytearray()
        self.secrets = []

    async def spawn(self, *args, trusted=True):
        env = {k: v for k, v in os.environ.items() if k not in ("SSL_CERT_FILE", "SSL_CERT_DIR")}
        if trusted:
            env["SSL_CERT_FILE"] = self.ca
        process = await asyncio.create_subprocess_exec(
            self.binary,
            "--config-dir",
            self.directory,
            *args,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            env=env,
        )
        self.processes.add(process)
        return process

    async def finish(self, process, *, success=True):
        stdout, stderr = await asyncio.wait_for(process.communicate(), 15)
        self.processes.remove(process)
        self.output.extend(stdout + stderr)
        assert (process.returncode == 0) == success, stderr.decode(errors="replace")
        return stdout

    async def run(self, *args):
        return await self.finish(await self.spawn(*args))

    async def message(self, process, pattern):
        async with asyncio.timeout(10):
            while line := await process.stderr.readline():
                self.output.extend(line)
                if match := re.search(pattern, line):
                    return match.group().decode()
            pytest.fail(f"Sidekick exited before reporting {pattern!r}: {self.output.decode(errors='replace')}")

    async def status(self):
        status = json.loads(await self.run("status", "--json"))
        assert status["credential_store"] == ("file" if status["paired"] else None)
        assert (status["pid"] is not None) == status["running"]
        return status

    async def headless(self, command="--headless"):
        # Teardown must stop this profile even if the launcher fails to report readiness.
        self.launch_requested = True
        launcher = await self.spawn(command, "--json")
        result = json.loads(await self.finish(launcher))
        assert result["running"] and result["headless"]
        assert result["pid"] > 0 and result["pid"] != launcher.pid
        status = await self.status()
        assert status["running"] and status["headless"] and status["pid"] == result["pid"]
        return status

    async def stop(self):
        await self.run("stop")
        status = await self.status()
        assert not status["running"] and status["connection"] == "stopped"
        return status

    async def pair(self, hass, *, trusted=True, reconfigure=None):
        if reconfigure is None:
            flow, code = await begin(hass)
        else:
            flow = await hass.config_entries.flow.async_init(
                DOMAIN, context={"source": SOURCE_RECONFIGURE, "entry_id": reconfigure.entry_id}
            )
            code = flow["description_placeholders"]["code"]
        self.secrets.extend((code.encode(), code.replace("-", "").encode()))
        # Never touch the macOS Keychain. Exercise Linux's default on first pairing.
        store = ("--credential-store", "file") if sys.platform == "darwin" or reconfigure is not None else ()
        client = await self.spawn("pair", self.url, "--code-stdin", *store, trusted=trusted)
        client.stdin.write(f"{code}\n".encode())
        await client.stdin.drain()
        if trusted:
            comparison = await self.message(client, rb"\b[0-9]{6}\b")
            confirm = await hass.config_entries.flow.async_configure(flow["flow_id"], {})
            assert confirm["step_id"] == "confirm"
            assert confirm["description_placeholders"]["comparison"] == comparison
        return flow["flow_id"], client


@pytest.fixture
async def cli(tmp_path, pairing_server):
    _, server = pairing_server
    cli = Sidekick(tmp_path / "sidekick profile", server)
    try:
        yield cli
    finally:
        try:
            # Cancel any unfinished pair client before stopping its daemon.
            for process in cli.processes:
                if process.returncode is None:
                    with suppress(ProcessLookupError):
                        process.kill()
            if cli.launch_requested:
                await cli.stop()
        finally:
            for process in cli.processes:
                if process.returncode is None:
                    with suppress(ProcessLookupError):
                        process.kill()
                stdout, stderr = await asyncio.wait_for(process.communicate(), 5)
                cli.output.extend(stdout + stderr)
    path = cli.directory / "config.json"
    config = await asyncio.to_thread(path.read_bytes) if path.is_file() else b""
    if any(secret in cli.output or secret in config for secret in cli.secrets):
        pytest.fail("A pairing secret appeared in CLI output or config.json")


@pytest.mark.usefixtures("expect_unknown_ca")
async def test_cli_rejects_untrusted_certificate(hass, pairing_server, cli):
    manager, _ = pairing_server
    flow_id, client = await cli.pair(hass, trusted=False)
    await cli.finish(client, success=False)
    assert b"Could not connect securely" in cli.output
    assert manager.pairings[flow_id].device is None
    hass.config_entries.flow.async_abort(flow_id)
    assert not (await cli.status())["paired"]


@pytest.mark.parametrize("running", [False, True], ids=["offline", "running"])
async def test_cli_cancellation_releases_claim_and_allows_retry(hass, pairing_server, cli, running):
    manager, _ = pairing_server
    if running:
        await cli.headless()
    flow_id, client = await cli.pair(hass)
    device_id = manager.pairings[flow_id].device["id"]
    if running:
        original_pid = (await cli.status())["pid"]
        await cli.finish(await cli.spawn("restart"), success=False)
        assert b"Finish or cancel pairing" in cli.output
        assert (await cli.status())["pid"] == original_pid
    client.kill()
    await cli.finish(client, success=False)
    await eventually(lambda: flow_id not in manager.pairings)
    hass.config_entries.flow.async_abort(flow_id)

    retry, client = await cli.pair(hass)
    assert manager.pairings[retry].device["id"] == device_id
    rejected = await hass.config_entries.flow.async_configure(retry, {"verified": False})
    assert rejected["errors"] == {"base": "confirmation_required"}
    hass.config_entries.flow.async_abort(retry)
    await cli.finish(client, success=False)
    status = await cli.status()
    assert status["running"] is running and not status["paired"]
    assert not hass.config_entries.async_entries(DOMAIN)
    assert not list((cli.directory / "credentials").glob("*"))


@pytest.mark.skipif(sys.platform not in ("linux", "darwin"), reason="Requires isolated file credentials")
@pytest.mark.parametrize("running", [False, True], ids=["offline", "running"])
async def test_cli_approval_live_settings_and_disconnect(hass, pairing_server, cli, running):
    manager, _ = pairing_server
    if running:
        await cli.headless("start")
    flow_id, client = await cli.pair(hass)
    approved = await hass.config_entries.flow.async_configure(flow_id, {"verified": True})
    entry = approved["result"]
    try:
        await cli.finish(client)
        await hass.async_block_till_done()
        credentials = cli.directory / "credentials"
        (credential,) = credentials.iterdir()
        assert stat.S_IMODE(credentials.stat().st_mode) == 0o700
        assert stat.S_IMODE(credential.stat().st_mode) == 0o600
        token = await asyncio.to_thread(credential.read_bytes)
        cli.secrets.append(token)
        assert digest(token.decode()) == entry.data["token_hash"]
        config = cli.directory / "config.json"
        original = await asyncio.to_thread(config.read_bytes)
        assert token not in original
        status = await cli.status()
        assert status["running"] is running and status["paired"]
        assert status["url"] == cli.url
        assert status["device"]["id"] == entry.unique_id
        assert credential.name.encode() not in cli.output

        if not running:
            # Fail after Sidekick saved the replacement, before HA commits the reconfiguration.
            retry, client = await cli.pair(hass, reconfigure=entry)
            pending = manager.pairings[retry]
            await manager.approve(pending)
            cli.secrets.append(pending.decision.result()["token"].encode())
            hass.config_entries.flow.async_abort(retry)
            await cli.finish(client, success=False)
            assert list(credentials.iterdir()) == [credential]
            assert digest(await asyncio.to_thread(credential.read_text)) == entry.data["token_hash"]
            assert await asyncio.to_thread(config.read_bytes) == original
            # A fresh agent must authenticate with the persisted choice and original credential.
            await cli.headless()
        await eventually(lambda: entry.runtime_data.connected, timeout=10)
        await cli.run("config", "set", "--memory", "on", "--interval", "1")
        await eventually(lambda: "memory_bytes" in entry.runtime_data.data["metrics"])
        status = await cli.status()
        assert status["connection"] == "connected" and type(status["metrics"]["memory_bytes"]) is int
        assert status["metrics"]["memory_bytes"] > 0 and "memory_percent" not in status["metrics"]
        assert re.search(rb"Memory usage\s+on\s+\d+\.\d{2} GB", await cli.run("status"))
        assert status["exposure"]["memory"] and status["sample_interval_seconds"] == 1
        await check_relaunch(hass, cli, entry, status, restart=running)
        assert digest(await asyncio.to_thread(credential.read_text)) == entry.data["token_hash"]
        await cli.run("disconnect")
        await eventually(lambda: not entry.runtime_data.connected)
        assert not (await cli.status())["paired"]
        assert not credential.exists()
    finally:
        await hass.config_entries.async_unload(entry.entry_id)


async def check_relaunch(hass, cli, entry, previous, *, restart):
    sensor = er.async_get(hass).async_get_entity_id("sensor", DOMAIN, f"{entry.unique_id}_memory_bytes")
    assert sensor and hass.states.get(sensor).state != "unavailable"
    assert hass.states.get(sensor).attributes["unit_of_measurement"] == "GB"
    session = entry.runtime_data.client
    if restart:
        current = await cli.headless("restart")
    else:
        stopped = await cli.stop()
        assert stopped["paired"] and stopped["device"]["id"] == entry.unique_id
        await eventually(lambda: not entry.runtime_data.connected and hass.states.get(sensor).state == "unavailable")
        assert entry.runtime_data.data["metrics"] == {}
        await cli.stop()
        current = await cli.headless("start")

    assert current["pid"] != previous["pid"]
    assert current["paired"] and current["device"]["id"] == entry.unique_id
    assert current["exposure"] == previous["exposure"] and current["sample_interval_seconds"] == 1
    await eventually(
        lambda: (
            entry.runtime_data.connected
            and entry.runtime_data.client is not session
            and "memory_bytes" in entry.runtime_data.data["metrics"]
            and hass.states.get(sensor).state != "unavailable"
        ),
        timeout=10,
    )
