"""Aura MCP HTTP Server — SSE transport for Make.com, n8n, and remote clients.

Implements MCP over HTTP+SSE as per the spec:
  GET  /sse          — SSE stream (client connects here)
  POST /message      — client sends JSON-RPC messages here

Also exposes plain REST for simple HTTP integrations:
  POST /store
  POST /recall
  GET  /search
  GET  /stats

Usage:
    python -m aura serve [path] [--host 127.0.0.1] [--port 8080] [--api-key KEY]

Security:
  The server binds to 127.0.0.1 by default. Binding to any other interface
  requires an API key (``--api-key`` or ``AURA_API_KEY``). When a key is set,
  every endpoint except ``/health`` requires ``Authorization: Bearer <key>``
  or ``X-API-Key: <key>``. Cross-origin browser access is disabled unless
  ``AURA_CORS_ORIGINS`` lists allowed origins (comma-separated).
"""

from __future__ import annotations

import asyncio
import hmac
import ipaddress
import json
import os
import threading
import uuid
from typing import AsyncGenerator, List, Optional

from fastapi import FastAPI, Request, HTTPException
from fastapi.middleware.cors import CORSMiddleware
from fastapi.responses import StreamingResponse, JSONResponse
from pydantic import BaseModel

from aura import Aura, Level, __version__
from aura.mcp_server import model_write_provenance

# ── App ──

app = FastAPI(title="Aura MCP Server", version=__version__)

_cors_origins = [
    origin.strip()
    for origin in os.environ.get("AURA_CORS_ORIGINS", "").split(",")
    if origin.strip()
]
if _cors_origins:
    app.add_middleware(
        CORSMiddleware,
        allow_origins=_cors_origins,
        allow_methods=["GET", "POST"],
        allow_headers=["Authorization", "X-API-Key", "Content-Type"],
    )

_UNAUTHENTICATED_PATHS = {"/health"}


def _configured_api_key() -> str | None:
    key = os.environ.get("AURA_API_KEY", "")
    return key or None


def _request_api_key(request: Request) -> str | None:
    header = request.headers.get("authorization", "")
    if header.lower().startswith("bearer "):
        return header[7:].strip()
    return request.headers.get("x-api-key")


def _host_name(host_header: str) -> str:
    """The name part of a ``Host`` header: ``[::1]:8080`` -> ``[::1]``."""
    host = host_header.strip().lower()
    if host.startswith("["):
        end = host.find("]")
        return host[: end + 1] if end != -1 else host
    return host.rsplit(":", 1)[0] if host.count(":") == 1 else host


def _loopback_host_header(host_header: str) -> bool:
    name = _host_name(host_header)
    return _is_loopback(name.strip("[]"))


@app.middleware("http")
async def _require_api_key(request: Request, call_next):
    expected = _configured_api_key()
    needs_auth = request.method != "OPTIONS" and request.url.path not in _UNAUTHENTICATED_PATHS
    if expected is not None and needs_auth:
        supplied = _request_api_key(request) or ""
        if not hmac.compare_digest(supplied.encode(), expected.encode()):
            return JSONResponse({"detail": "Unauthorized"}, status_code=401)
    elif expected is None and needs_auth:
        # Without a key the server is loopback-only; a web page that rebinds
        # its own name onto 127.0.0.1 still sends its own name as Host.
        if not _loopback_host_header(request.headers.get("host", "")):
            return JSONResponse({"detail": "Forbidden host"}, status_code=403)
    return await call_next(request)


# ── Brain singleton ──

_brain: Aura | None = None
_brain_lock = threading.Lock()

def get_brain() -> Aura:
    global _brain
    if _brain is None:
        with _brain_lock:
            if _brain is None:
                path = os.environ.get("AURA_BRAIN_PATH", "./aura_brain")
                password = os.environ.get("AURA_PASSWORD") or None
                security = os.environ.get("AURA_SECURITY") or None
                _brain = Aura(path, password=password, security=security)
    return _brain


# ── SSE session store ──

_MAX_SESSIONS = 64
_MAX_QUEUED_MESSAGES = 256
_sessions: dict[str, asyncio.Queue] = {}


# ── MCP tool logic (shared with stdio server) ──

def _parse_level(s: str) -> Level:
    return {
        "working": Level.Working,
        "decisions": Level.Decisions,
        "domain": Level.Domain,
        "identity": Level.Identity,
    }.get(s.lower(), Level.Working)


def _handle_tool(name: str, args: dict) -> str:
    brain = get_brain()

    if name == "recall":
        # Model-facing context: untrusted memory is fenced and quoted (E10).
        return brain.recall(args["query"], token_budget=args.get("token_budget"),
                            format="provenance")

    if name == "recall_structured":
        results = brain.recall_structured(args["query"], top_k=args.get("top_k", 20))
        items = []
        for r in results:
            items.append({"id": r["id"], "content": r["content"],
                          "score": r["score"], "level": r.get("level", ""),
                          "tags": r.get("tags", [])})
        return json.dumps(items)

    if name == "store":
        level = _parse_level(args["level"]) if "level" in args else None
        source_type, metadata = model_write_provenance(args.get("source_type"))
        rid = brain.store(args["content"], level=level, tags=args.get("tags"),
                          source_type=source_type, metadata=metadata)
        return json.dumps({"id": rid})

    if name == "store_code":
        tags = args.get("tags", []) + ["code", args["language"]]
        if "filename" in args:
            tags.append(f"file:{args['filename']}")
        content = f"```{args['language']}\n{args['code']}\n```"
        rid = brain.store(content, level=Level.Domain, tags=tags, source_type="inferred")
        return json.dumps({"id": rid, "level": "DOMAIN"})

    if name == "store_decision":
        content = f"DECISION: {args['decision']}"
        if args.get("reasoning"):
            content += f"\nREASONING: {args['reasoning']}"
        if args.get("alternatives"):
            content += f"\nALTERNATIVES: {', '.join(args['alternatives'])}"
        tags = args.get("tags", []) + ["decision"]
        rid = brain.store(content, level=Level.Decisions, tags=tags, source_type="inferred")
        return json.dumps({"id": rid, "level": "DECISIONS"})

    if name == "search":
        level = _parse_level(args["level"]) if "level" in args else None
        results = brain.search(query=args.get("query"), level=level, tags=args.get("tags"))
        items = [{"id": r.id, "content": r.content,
                  "level": str(r.level), "tags": r.tags} for r in results]
        return json.dumps(items)

    if name == "insights":
        return json.dumps(brain.stats())

    if name == "consolidate":
        result = brain.consolidate()
        return json.dumps({"merged": result.get("merged", 0), "checked": result.get("checked", 0)})

    if name == "delete":
        deleted = brain.delete(args.get("id", ""))
        return json.dumps({"deleted": deleted, "id": args.get("id", "")})

    if name == "get":
        rec = brain.get(args.get("id", ""))
        if not rec:
            return json.dumps({"found": False})
        return json.dumps({
            "found": True,
            "id": rec.id,
            "content": rec.content,
            "level": str(rec.level),
            "tags": rec.tags,
            "strength": rec.strength,
            "source_type": rec.source_type,
        })

    if name == "maintain":
        report = brain.run_maintenance()
        return json.dumps({
            "total_records": report.total_records,
            "decayed": report.decay.decayed,
            "promoted": report.reflect.promoted,
            "archived": report.records_archived,
            "merged": report.consolidation.native_merged,
        })

    raise ValueError(f"Unknown tool: {name}")


TOOLS = [
    {"name": "recall", "description": "Retrieve relevant memories for a query.", "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}, "token_budget": {"type": "integer"}}, "required": ["query"]}},
    {"name": "recall_structured", "description": "Retrieve memories as structured data.", "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}, "top_k": {"type": "integer"}}, "required": ["query"]}},
    {"name": "store", "description": "Store a memory; omit level for adaptive routing.", "inputSchema": {"type": "object", "properties": {"content": {"type": "string"}, "level": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}, "source_type": {"type": "string"}}, "required": ["content"]}},
    {"name": "store_code", "description": "Store a code snippet at DOMAIN level.", "inputSchema": {"type": "object", "properties": {"code": {"type": "string"}, "language": {"type": "string"}, "filename": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}, "required": ["code", "language"]}},
    {"name": "store_decision", "description": "Store a decision with reasoning.", "inputSchema": {"type": "object", "properties": {"decision": {"type": "string"}, "reasoning": {"type": "string"}, "alternatives": {"type": "array", "items": {"type": "string"}}}, "required": ["decision"]}},
    {"name": "search", "description": "Search memory by filters.", "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}, "level": {"type": "string"}, "tags": {"type": "array", "items": {"type": "string"}}}}},
    {"name": "insights", "description": "Get memory health stats.", "inputSchema": {"type": "object", "properties": {}}},
    {"name": "consolidate", "description": "Merge similar memory records.", "inputSchema": {"type": "object", "properties": {}}},
    {"name": "delete", "description": "Delete a memory record by ID.", "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}},
    {"name": "get", "description": "Get a memory record by ID with full metadata.", "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}},
    {"name": "maintain", "description": "Run a full maintenance cycle (decay, promote, consolidate, archive).", "inputSchema": {"type": "object", "properties": {}}},
]


def _handle_jsonrpc(msg: dict) -> dict | None:
    method = msg.get("method", "")
    msg_id = msg.get("id")
    params = msg.get("params", {})

    def result(r): return {"jsonrpc": "2.0", "id": msg_id, "result": r}
    def error(code, text): return {"jsonrpc": "2.0", "id": msg_id, "error": {"code": code, "message": text}}

    if method == "initialize":
        return result({
            "protocolVersion": params.get("protocolVersion", "2024-11-05"),
            "capabilities": {"tools": {"listChanged": False}},
            "serverInfo": {"name": "aura", "version": __version__},
            "instructions": "Aura cognitive memory. Recall before answering. Store durable information and usually omit level so Aura can route it.",
        })

    if method in ("notifications/initialized", "notifications/cancelled"):
        return None

    if method == "tools/list":
        return result({"tools": TOOLS})

    if method == "tools/call":
        tool_name = params.get("name", "")
        tool_args = params.get("arguments", {})
        try:
            text = _handle_tool(tool_name, tool_args)
            return result({"content": [{"type": "text", "text": text}], "isError": False})
        except Exception as e:
            return result({"content": [{"type": "text", "text": str(e)}], "isError": True})

    if method == "ping":
        return result({})

    if msg_id is not None:
        return error(-32601, f"Method not found: {method}")
    return None


# ── SSE transport ──

@app.get("/sse")
async def sse_endpoint(request: Request):
    """SSE stream — MCP client connects here."""
    if len(_sessions) >= _MAX_SESSIONS:
        raise HTTPException(status_code=503, detail="Too many open sessions")
    session_id = str(uuid.uuid4())
    queue: asyncio.Queue = asyncio.Queue(maxsize=_MAX_QUEUED_MESSAGES)
    _sessions[session_id] = queue

    async def event_stream() -> AsyncGenerator[str, None]:
        # Send endpoint event so client knows where to POST
        yield f"event: endpoint\ndata: /message?session_id={session_id}\n\n"
        try:
            while True:
                if await request.is_disconnected():
                    break
                try:
                    msg = await asyncio.wait_for(queue.get(), timeout=30.0)
                    yield f"data: {json.dumps(msg)}\n\n"
                except asyncio.TimeoutError:
                    yield ": ping\n\n"  # keep-alive
        finally:
            _sessions.pop(session_id, None)

    return StreamingResponse(
        event_stream(),
        media_type="text/event-stream",
        headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no"},
    )


@app.post("/message")
async def message_endpoint(request: Request, session_id: str):
    """Receive JSON-RPC from client, push response to SSE stream."""
    if session_id not in _sessions:
        raise HTTPException(status_code=404, detail="Session not found")

    body = await request.json()
    response = await asyncio.to_thread(_handle_jsonrpc, body)
    if response is not None:
        queue = _sessions.get(session_id)
        if queue is None:
            raise HTTPException(status_code=404, detail="Session not found")
        try:
            queue.put_nowait(response)
        except asyncio.QueueFull:
            raise HTTPException(status_code=429, detail="Session queue is full")

    return JSONResponse({"ok": True})


# ── Plain REST endpoints (for Make.com HTTP module / n8n) ──
# Pydantic and FastAPI evaluate these annotations at runtime, so they use
# typing.Optional/List: `X | None` breaks on Python 3.9.

class StoreRequest(BaseModel):
    content: str
    level: Optional[str] = None
    tags: Optional[List[str]] = None
    # Where the text came from (e.g. "n8n", "email"); shown to the model.
    channel: Optional[str] = None
    # An HTTP caller cannot vouch for the user's own words: omitted means
    # "inferred"; a claimed "recorded" is kept but marked as relayed.
    source_type: Optional[str] = None

class RecallRequest(BaseModel):
    query: str
    token_budget: Optional[int] = None
    top_k: int = 20

@app.post("/store")
def rest_store(req: StoreRequest):
    brain = get_brain()
    level = _parse_level(req.level) if req.level else None
    source_type, metadata = model_write_provenance(req.source_type)
    rid = brain.store(req.content, level=level, tags=req.tags, channel=req.channel,
                      source_type=source_type, metadata=metadata)
    return {"id": rid}

@app.post("/recall")
def rest_recall(req: RecallRequest):
    brain = get_brain()
    return {"context": brain.recall(req.query, token_budget=req.token_budget)}

@app.post("/recall_structured")
def rest_recall_structured(req: RecallRequest):
    brain = get_brain()
    results = brain.recall_structured(req.query, top_k=req.top_k)
    return {"results": results}

@app.get("/search")
def rest_search(query: Optional[str] = None, level: Optional[str] = None, tags: Optional[str] = None):
    brain = get_brain()
    tag_list = tags.split(",") if tags else None
    lv = _parse_level(level) if level else None
    results = brain.search(query=query, level=lv, tags=tag_list)
    return {"results": [{"id": r.id, "content": r.content,
                         "level": str(r.level), "tags": r.tags} for r in results]}

@app.get("/stats")
def rest_stats():
    return get_brain().stats()

@app.get("/health")
def health():
    return {"status": "ok", "version": __version__}


# ── Entry point ──

def _is_loopback(host: str) -> bool:
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def run_http(
    path: str = "./aura_brain",
    host: str = "127.0.0.1",
    port: int = 8080,
    password: str | None = None,
    api_key: str | None = None,
    security: str | None = None,
):
    if api_key:
        os.environ["AURA_API_KEY"] = api_key
    # The safety check comes first, so it holds even without the server extra.
    if not _is_loopback(host) and _configured_api_key() is None:
        raise SystemExit(
            f"Refusing to bind {host} without an API key. "
            "Pass --api-key or set AURA_API_KEY, or bind 127.0.0.1."
        )
    try:
        import uvicorn
    except ImportError:
        raise SystemExit(
            "The HTTP server needs the http extra: pip install 'aura-memory[http]'"
        ) from None
    os.environ["AURA_BRAIN_PATH"] = path
    if password:
        os.environ["AURA_PASSWORD"] = password
    if security:
        os.environ["AURA_SECURITY"] = security
    uvicorn.run(app, host=host, port=port)
