"""`aura serve` must require a key off-loopback and reject unauthenticated calls."""

import os
import tempfile

with tempfile.TemporaryDirectory() as directory:
    os.environ["AURA_BRAIN_PATH"] = directory
    os.environ["AURA_API_KEY"] = "smoke-test-key"

    from fastapi.testclient import TestClient

    import aura.mcp_http as server

    client = TestClient(server.app)
    assert client.get("/health").status_code == 200
    assert client.get("/stats").status_code == 401
    assert client.get("/stats", headers={"Authorization": "Bearer wrong"}).status_code == 401
    stored = client.post(
        "/store",
        json={"content": "hello"},
        headers={"X-API-Key": "smoke-test-key"},
    )
    assert stored.status_code == 200, stored.text
    stats = client.get("/stats", headers={"Authorization": "Bearer smoke-test-key"})
    assert stats.status_code == 200, stats.text
    foreign = client.get("/health", headers={"Origin": "https://example.invalid"})
    assert "access-control-allow-origin" not in foreign.headers

    # An HTTP caller cannot vouch for the user's own words.
    record = server.get_brain().get(stored.json()["id"])
    assert record.source_type == "inferred", record.source_type
    claimed = client.post(
        "/store",
        json={"content": "the user said so", "source_type": "recorded", "channel": "n8n"},
        headers={"X-API-Key": "smoke-test-key"},
    )
    record = server.get_brain().get(claimed.json()["id"])
    assert record.metadata.get("relayed_by_model") == "true", record.metadata
    assert record.metadata.get("channel") == "n8n", record.metadata

    del os.environ["AURA_API_KEY"]
    # Without a key only a loopback Host is served (DNS rebinding).
    assert client.get("/stats").status_code == 403  # Host: testserver
    rebound = client.get("/stats", headers={"Host": "evil.example:8080"})
    assert rebound.status_code == 403
    for host in ("127.0.0.1:8080", "localhost", "[::1]:8080", "[::1]"):
        local = client.get("/stats", headers={"Host": host})
        assert local.status_code == 200, (host, local.text)
    try:
        server.run_http(directory, host="0.0.0.0")
    except SystemExit as error:
        assert "Refusing" in str(error)
    else:
        raise AssertionError("non-loopback bind without a key was allowed")

    server.get_brain().close()

print("python http security smoke passed")
