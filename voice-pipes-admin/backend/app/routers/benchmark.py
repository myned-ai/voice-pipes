from pathlib import Path
from typing import Any

import httpx
from fastapi import APIRouter, Depends, HTTPException, Request
from fastapi.responses import StreamingResponse
from pydantic import BaseModel, ConfigDict, Field

from ..core import auth as _auth
from ..core import config as _config
from ..core import features as _features
from ..core.config import ORCHESTRATOR_URL, orch_client
from ..core.upstream import upstream_error, upstream_path


def _require_benchmarks() -> None:
    if not _features.benchmarks_enabled():
        raise HTTPException(status_code=404, detail="Benchmarks feature is disabled")


def _require_test_suites() -> None:
    if not _features.test_suites_enabled():
        raise HTTPException(status_code=404, detail="Test Suites feature is disabled")


def _require_operator(request: Request) -> None:
    """Experiments and suites are fleet-wide: they run against shared workers
    and are stored by the orchestrator without a tenant. In multi-tenant mode
    only the operator may see or touch them."""
    _auth.require_operator(request)


router = APIRouter()
_benchmarks_router = APIRouter(dependencies=[Depends(_require_benchmarks), Depends(_require_operator)])
_suites_router = APIRouter(dependencies=[Depends(_require_test_suites), Depends(_require_operator)])


# The orchestrator owns these shapes and validates them in full; what is
# checked here is the outline and the sizes, so a malformed or outsized body
# is refused before it is forwarded. Fields the orchestrator adds later pass
# through unchanged.

class ExperimentBody(BaseModel):
    model_config = ConfigDict(extra="allow")

    name: str = Field(min_length=1, max_length=200)
    description: str | None = Field(default=None, max_length=4000)
    test_suite_id: str = Field(min_length=1, max_length=200)
    variants: list[dict[str, Any]] = Field(default_factory=list, max_length=64)
    repetitions: int = Field(default=1, ge=1, le=1000)


class SuiteBody(BaseModel):
    model_config = ConfigDict(extra="allow")

    id: str | None = Field(default=None, max_length=200)
    name: str = Field(min_length=1, max_length=200)
    description: str | None = Field(default=None, max_length=4000)
    created_at: str | None = Field(default=None, max_length=64)
    scenarios: list[dict[str, Any]] = Field(default_factory=list, max_length=1000)


class RescoreBody(BaseModel):
    model_config = ConfigDict(extra="allow")

    judges: list[str] | None = Field(default=None, max_length=32)


class ReviewEntryBody(BaseModel):
    model_config = ConfigDict(extra="allow")

    verdict: str | None = Field(default=None, max_length=16)
    note: str | None = Field(default=None, max_length=500)


def _forward(body: BaseModel) -> dict:
    """The body as the browser sent it. A field it left out stays out, so
    the orchestrator applies its own default rather than this model's."""
    return body.model_dump(mode="json", exclude_unset=True)



# ── Benchmark Proxy Routes ───────────────────────────────────

@_benchmarks_router.get("/api/v1/benchmark/scorers")
async def list_benchmark_scorers():
    """Proxy to orchestrator: list configured round-trip TTS ASR judges."""
    async with orch_client() as client:
        try:
            response = await client.get(f"{ORCHESTRATOR_URL}/api/v1/benchmark/scorers", timeout=5.0)
            response.raise_for_status()
            return response.json()
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.get("/api/v1/benchmark/configs")
async def list_benchmark_configs():
    """Proxy to orchestrator: list pipeline TOML configs available for variant selection."""
    async with orch_client() as client:
        try:
            response = await client.get(f"{ORCHESTRATOR_URL}/api/v1/benchmark/configs", timeout=5.0)
            response.raise_for_status()
            return response.json()
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.get("/api/v1/benchmark/experiments")
async def list_experiments():
    """Proxy to orchestrator: list benchmark experiments."""
    async with orch_client() as client:
        try:
            response = await client.get(f"{ORCHESTRATOR_URL}/api/v1/benchmark/experiments", timeout=5.0)
            response.raise_for_status()
            return response.json()
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.post("/api/v1/benchmark/experiments")
async def create_experiment(body: ExperimentBody):
    """Proxy to orchestrator: create a benchmark experiment."""
    async with orch_client() as client:
        try:
            response = await client.post(f"{ORCHESTRATOR_URL}/api/v1/benchmark/experiments", json=_forward(body), timeout=10.0)
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.get("/api/v1/benchmark/experiments/{experiment_id}")
async def get_experiment(experiment_id: str):
    """Proxy to orchestrator: get a single experiment."""
    async with orch_client() as client:
        try:
            response = await client.get(ORCHESTRATOR_URL + upstream_path("/api/v1/benchmark/experiments/{experiment_id}", experiment_id=experiment_id), timeout=5.0)
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.delete("/api/v1/benchmark/experiments/{experiment_id}")
async def delete_experiment(experiment_id: str):
    """Proxy to orchestrator: delete a benchmark experiment."""
    async with orch_client() as client:
        try:
            response = await client.delete(ORCHESTRATOR_URL + upstream_path("/api/v1/benchmark/experiments/{experiment_id}", experiment_id=experiment_id), timeout=5.0)
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.post("/api/v1/benchmark/experiments/{experiment_id}/run")
async def run_experiment(experiment_id: str, request: Request):
    """Proxy to orchestrator: trigger experiment execution.

    Forwards query params (``speed``, ``timeout_s``, ``variants``,
    ``scenarios``, ``worker_id``) so the UI can pin a run to a specific
    registered worker or filter the variants/scenarios that run.
    """
    params = dict(request.query_params)
    async with orch_client() as client:
        try:
            response = await client.post(
                ORCHESTRATOR_URL + upstream_path("/api/v1/benchmark/experiments/{experiment_id}/run", experiment_id=experiment_id),
                params=params,
                timeout=30.0,
            )
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.post("/api/v1/benchmark/experiments/{experiment_id}/cancel")
async def cancel_experiment(experiment_id: str):
    """Proxy to orchestrator: cooperatively cancel a running benchmark experiment."""
    async with orch_client() as client:
        try:
            response = await client.post(
                ORCHESTRATOR_URL
                + upstream_path("/api/v1/benchmark/experiments/{experiment_id}/cancel", experiment_id=experiment_id),
                timeout=10.0,
            )
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.get("/api/v1/benchmark/experiments/{experiment_id}/events")
async def experiment_events_sse(experiment_id: str):
    """Proxy to orchestrator: live SSE progress stream for a running experiment.

    Served with ``media_type="text/event-stream"`` so Starlette's GZipMiddleware
    skips compression and EventSource frames flush immediately.
    """
    url = ORCHESTRATOR_URL + upstream_path(
        "/api/v1/benchmark/experiments/{experiment_id}/events",
        experiment_id=experiment_id,
    )

    async def event_stream():
        async with orch_client() as client:
            async with client.stream("GET", url, timeout=None) as upstream:
                async for chunk in upstream.aiter_bytes():
                    if chunk:
                        yield chunk

    return StreamingResponse(
        event_stream(),
        media_type="text/event-stream",
        headers={
            "Cache-Control": "no-cache",
            "X-Accel-Buffering": "no",
        },
    )


@_benchmarks_router.post("/api/v1/benchmark/experiments/{experiment_id}/rescore")
async def rescore_experiment(experiment_id: str, body: RescoreBody | None = None):
    """Proxy to orchestrator: offline multi-judge re-scoring of persisted TTS WAVs."""
    payload = _forward(body) if body is not None else {}
    async with orch_client() as client:
        try:
            response = await client.post(
                ORCHESTRATOR_URL + upstream_path("/api/v1/benchmark/experiments/{experiment_id}/rescore", experiment_id=experiment_id),
                json=payload,
                timeout=300.0,
            )
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.get("/api/v1/benchmark/experiments/{experiment_id}/results")
async def get_experiment_results(experiment_id: str):
    """Proxy to orchestrator: get experiment results."""
    async with orch_client() as client:
        try:
            response = await client.get(ORCHESTRATOR_URL + upstream_path("/api/v1/benchmark/experiments/{experiment_id}/results", experiment_id=experiment_id), timeout=10.0)
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.get("/api/v1/benchmark/experiments/{experiment_id}/variants/{variant_id}/config")
async def get_variant_config(experiment_id: str, variant_id: str):
    """Proxy to orchestrator: get frozen variant config TOML."""
    async with orch_client() as client:
        try:
            response = await client.get(
                ORCHESTRATOR_URL + upstream_path("/api/v1/benchmark/experiments/{experiment_id}/variants/{variant_id}/config", experiment_id=experiment_id, variant_id=variant_id),
                timeout=5.0,
            )
            response.raise_for_status()
            from fastapi.responses import PlainTextResponse
            return PlainTextResponse(content=response.text, media_type="text/plain")
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_benchmarks_router.patch(
    "/api/v1/benchmark/experiments/{experiment_id}/variants/{variant_id}/scenarios/{scenario_id}/entries/{entry_id}/review"
)
async def review_tts_entry(
    experiment_id: str,
    variant_id: str,
    scenario_id: str,
    entry_id: str,
    body: ReviewEntryBody,
):
    """Proxy to orchestrator: record or clear a human reviewer verdict on a TTS entry."""
    url = ORCHESTRATOR_URL + upstream_path(
        "/api/v1/benchmark/experiments/{experiment_id}/variants/{variant_id}/scenarios/{scenario_id}/entries/{entry_id}/review",
        experiment_id=experiment_id,
        variant_id=variant_id,
        scenario_id=scenario_id,
        entry_id=entry_id,
    )
    async with orch_client() as client:
        try:
            response = await client.patch(url, json=body.model_dump(mode="json"), timeout=10.0)
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


def _resolve_local_capture_wav(audio_path: str) -> Path | None:
    """Remap a recorded host/container WAV path onto local ``CAPTURES_DIR``.

    Handles cross-OS paths (e.g. a Windows host worker writing
    ``C:\\...\\captures\\<session>\\tts-only\\<id>.wav`` viewed through a Linux
    Docker stack mounting ``captures/`` at ``/app/captures``). Enforces strict
    containment inside ``CAPTURES_DIR``.
    """
    if not audio_path or ".." in audio_path or not _config.CAPTURES_DIR:
        return None
    normalized = audio_path.replace("\\", "/")
    if "/captures/" in normalized:
        rel = normalized.rsplit("/captures/", 1)[1]
    elif normalized.startswith("captures/"):
        rel = normalized[len("captures/"):]
    else:
        return None
    parts = [p for p in rel.split("/") if p and p != "."]
    if not parts or any(p == ".." or ":" in p for p in parts):
        return None
    try:
        root = Path(_config.CAPTURES_DIR).resolve()
        candidate = (root / Path(*parts)).resolve()
        if candidate.is_relative_to(root) and candidate.is_file():
            return candidate
    except OSError:
        return None
    return None


async def _fallback_tts_entry_audio(
    client: httpx.AsyncClient,
    experiment_id: str,
    variant_id: str,
    scenario_id: str,
    entry_id: str,
) -> bytes | None:
    """Look up ``audio_path`` in experiment results and read it from local ``CAPTURES_DIR``."""
    try:
        res = await client.get(
            ORCHESTRATOR_URL
            + upstream_path(
                "/api/v1/benchmark/experiments/{experiment_id}/results",
                experiment_id=experiment_id,
            ),
            timeout=10.0,
        )
        res.raise_for_status()
        data = res.json().get("data") or {}
    except Exception:  # noqa: BLE001 - best-effort fallback on 404
        return None

    for vr in data.get("variant_results") or []:
        if vr.get("variant_id") != variant_id:
            continue
        for sc in vr.get("scenarios") or []:
            if sc.get("scenario_id") != scenario_id:
                continue
            for entry in sc.get("tts_entries") or []:
                if entry.get("entry_id") == entry_id:
                    audio_path = entry.get("audio_path")
                    if isinstance(audio_path, str):
                        local_path = _resolve_local_capture_wav(audio_path)
                        if local_path is not None:
                            return local_path.read_bytes()
                    return None
    return None


@_benchmarks_router.get(
    "/api/v1/benchmark/experiments/{experiment_id}/variants/{variant_id}/scenarios/{scenario_id}/entries/{entry_id}/audio"
)
async def get_tts_entry_audio(experiment_id: str, variant_id: str, scenario_id: str, entry_id: str):
    """Proxy to orchestrator: stream recorded TTS audio for a compare-table entry.

    Binary passthrough (audio/wav) — unlike the JSON routes above, errors are
    raised as HTTPExceptions because the caller is an ``<audio>`` element that
    cannot consume the ``{"data": ..., "error": ...}`` envelope.
    """
    from fastapi.responses import Response as BinaryResponse

    async with orch_client() as client:
        try:
            response = await client.get(
                ORCHESTRATOR_URL + upstream_path(
                    "/api/v1/benchmark/experiments/{experiment_id}/variants/{variant_id}"
                    "/scenarios/{scenario_id}/entries/{entry_id}/audio",
                    experiment_id=experiment_id,
                    variant_id=variant_id,
                    scenario_id=scenario_id,
                    entry_id=entry_id,
                ),
                timeout=15.0,
            )
            response.raise_for_status()
            return BinaryResponse(
                content=response.content,
                media_type=response.headers.get("content-type", "audio/wav"),
                headers={"Cache-Control": response.headers.get("cache-control", "private, max-age=60")},
            )
        except httpx.HTTPStatusError as e:
            if e.response.status_code == 404:
                fallback_bytes = await _fallback_tts_entry_audio(
                    client, experiment_id, variant_id, scenario_id, entry_id
                )
                if fallback_bytes is not None:
                    return BinaryResponse(
                        content=fallback_bytes,
                        media_type="audio/wav",
                        headers={"Cache-Control": "private, max-age=60"},
                    )
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:
            raise HTTPException(status_code=502, detail={"data": None, "error": upstream_error(e)}) from e


@_suites_router.get("/api/v1/benchmark/suites")
async def list_suites():
    """Proxy to orchestrator: list test suites."""
    async with orch_client() as client:
        try:
            response = await client.get(f"{ORCHESTRATOR_URL}/api/v1/benchmark/suites", timeout=5.0)
            response.raise_for_status()
            return response.json()
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_suites_router.post("/api/v1/benchmark/suites")
async def create_suite(body: SuiteBody):
    """Proxy to orchestrator: create a test suite."""
    async with orch_client() as client:
        try:
            response = await client.post(f"{ORCHESTRATOR_URL}/api/v1/benchmark/suites", json=_forward(body), timeout=10.0)
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_suites_router.get("/api/v1/benchmark/suites/{suite_id}")
async def get_suite(suite_id: str):
    """Proxy to orchestrator: get a single test suite."""
    async with orch_client() as client:
        try:
            response = await client.get(ORCHESTRATOR_URL + upstream_path("/api/v1/benchmark/suites/{suite_id}", suite_id=suite_id), timeout=5.0)
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_suites_router.delete("/api/v1/benchmark/suites/{suite_id}")
async def delete_suite(suite_id: str):
    """Proxy to orchestrator: delete a test suite."""
    async with orch_client() as client:
        try:
            response = await client.delete(ORCHESTRATOR_URL + upstream_path("/api/v1/benchmark/suites/{suite_id}", suite_id=suite_id), timeout=5.0)
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


@_suites_router.put("/api/v1/benchmark/suites/{suite_id}")
async def update_suite(suite_id: str, body: SuiteBody):
    """Proxy to orchestrator: replace an existing test suite."""
    async with orch_client() as client:
        try:
            response = await client.put(
                ORCHESTRATOR_URL + upstream_path("/api/v1/benchmark/suites/{suite_id}", suite_id=suite_id),
                json=_forward(body),
                timeout=10.0,
            )
            response.raise_for_status()
            return response.json()
        except httpx.HTTPStatusError as e:
            raise HTTPException(status_code=e.response.status_code, detail=e.response.text) from e
        except Exception as e:  # noqa: BLE001 - any upstream failure becomes the error envelope
            return {"data": None, "error": upstream_error(e)}


router.include_router(_benchmarks_router)
router.include_router(_suites_router)
