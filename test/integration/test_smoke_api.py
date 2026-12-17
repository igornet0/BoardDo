"""HTTP smoke tests for SmartDo (require BOARDDO_BASE_URL)."""

from __future__ import annotations

import json
import os
import time
import unittest
import urllib.error
import urllib.request
from typing import Any


def base_url() -> str:
    url = os.environ.get("BOARDDO_BASE_URL", "http://127.0.0.1:8080").rstrip("/")
    return url


def request_json(
    method: str,
    path: str,
    body: dict[str, Any] | None = None,
    *,
    expected_status: int | range = 200,
) -> Any:
    data = None
    headers = {"Accept": "application/json"}
    token = os.environ.get("BOARDDO_API_TOKEN", "").strip()
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = "application/json"

    req = urllib.request.Request(
        f"{base_url()}{path}",
        data=data,
        headers=headers,
        method=method,
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            status = resp.status
            raw = resp.read().decode("utf-8")
    except urllib.error.HTTPError as err:
        status = err.code
        raw = err.read().decode("utf-8")
        if isinstance(expected_status, range):
            if status not in expected_status:
                raise AssertionError(f"{method} {path}: HTTP {status}: {raw}") from err
        elif status != expected_status:
            raise AssertionError(f"{method} {path}: HTTP {status}: {raw}") from err
        if not raw:
            return None
        return json.loads(raw)

    if isinstance(expected_status, range):
        assert status in expected_status, f"{method} {path}: HTTP {status}: {raw}"
    else:
        assert status == expected_status, f"{method} {path}: HTTP {status}: {raw}"
    if not raw:
        return None
    return json.loads(raw)


class SmokeApiTest(unittest.TestCase):
    def test_health(self) -> None:
        payload = request_json("GET", "/api/health")
        assert payload["status"] == "ok"
        assert payload["service"] == "smartdo"
        assert isinstance(payload.get("version"), str) and payload["version"]

    def test_telegram_capabilities_mock(self) -> None:
        payload = request_json("GET", "/api/telegram/capabilities")
        assert payload.get("mock_simulate") is True
        assert payload.get("tdlib") is False

    def test_workflow_manual_run_completes(self) -> None:
        created = request_json(
            "POST",
            "/api/workflows",
            {
                "name": "integration smoke",
                "description": "trigger.manual → debug.log",
                "nodes": [
                    {
                        "id": "t1",
                        "type_id": "trigger.manual",
                        "position": {"x": 0, "y": 0},
                        "config": {},
                    },
                    {
                        "id": "l1",
                        "type_id": "debug.log",
                        "position": {"x": 0, "y": 120},
                        "config": {"message": "boarddo smoke"},
                    },
                ],
                "edges": [{"id": "e1", "source": "t1", "target": "l1"}],
            },
            expected_status=201,
        )
        workflow_id = created["id"]

        validate = request_json("POST", f"/api/workflows/{workflow_id}/validate")
        assert validate["valid"] is True, validate

        run = request_json(
            "POST",
            f"/api/workflows/{workflow_id}/run",
            {"trigger": {"source": "integration"}},
        )
        execution_id = run["execution_id"]

        deadline = time.monotonic() + 30.0
        status = run["status"]
        detail: dict[str, Any] = run
        while status in ("pending", "running"):
            if time.monotonic() >= deadline:
                self.fail(f"execution {execution_id} stuck in {status}")
            time.sleep(0.2)
            detail = request_json("GET", f"/api/executions/{execution_id}")
            status = detail["status"]

        self.assertEqual(status, "completed", detail)

        listed = request_json("GET", "/api/workflows")
        ids = {row["id"] for row in listed}
        assert workflow_id in ids


if __name__ == "__main__":
    unittest.main()