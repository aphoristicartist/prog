"""A stdio MCP server for prompts, resource templates, open schemas, long
output, and startup or mid-request crashes. The mode is the first argument."""
import json
import os
import sys

mode = sys.argv[1]


def reply(message_id, result):
    print(json.dumps({"jsonrpc": "2.0", "id": message_id, "result": result}), flush=True)


def fail(message_id, code, message):
    error = {"code": code, "message": message}
    print(json.dumps({"jsonrpc": "2.0", "id": message_id, "error": error}), flush=True)


if mode == "startup_crash":
    print("Traceback: missing API_KEY setting", file=sys.stderr)
    print("Authorization: Bearer startup-secret", file=sys.stderr, flush=True)
    sys.exit(7)

READ_ONLY = {"readOnlyHint": True}
TOOLS = [
    {"name": "open", "inputSchema": {"type": "object"}, "annotations": READ_ONLY},
    {"name": "long_text", "inputSchema": {"type": "object"}, "annotations": READ_ONLY},
    {"name": "crash", "inputSchema": {"type": "object"}, "annotations": READ_ONLY},
    {"name": "refuse", "inputSchema": {"type": "object"}, "annotations": READ_ONLY},
    {"name": "huge_message", "inputSchema": {"type": "object"}, "annotations": READ_ONLY},
]
RESOURCES = [
    {"uri": "notes://a/readme", "name": "readme"},
    {"uri": "notes://b/readme", "name": "readme"},
    {"uri": "notes://a/todo", "name": "todo"},
]
TEMPLATES = [
    {"uriTemplate": "notes://{book}/{+page}{?lang}", "name": "note", "description": "One note"},
    {"uriTemplate": "notes://{book:3}", "name": "prefix"},
]
PROMPTS = [{"name": "review", "arguments": [{"name": "topic", "required": True}, {"name": "tone"}]}]

for line in sys.stdin:
    message = json.loads(line)
    message_id, method = message.get("id"), message.get("method")
    params = message.get("params") or {}
    if message_id is None:
        continue
    if method == "initialize":
        reply(message_id, {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": "features", "version": "1"},
        })
    elif method == "tools/list":
        reply(message_id, {"tools": TOOLS})
    elif method == "resources/list":
        reply(message_id, {"resources": RESOURCES})
    elif method == "resources/templates/list":
        if mode == "no_templates":
            fail(message_id, -32601, "Method not found")
        else:
            reply(message_id, {"resourceTemplates": TEMPLATES})
    elif method == "prompts/list":
        reply(message_id, {"prompts": PROMPTS})
    elif method == "prompts/get":
        args = params.get("arguments", {})
        text = f"Review {args.get('topic')} ({args.get('tone', 'neutral')})"
        reply(message_id, {
            "description": "A review request",
            "messages": [{"role": "user", "content": {"type": "text", "text": text}}],
        })
    elif method == "resources/read":
        uri = params["uri"]
        if uri.endswith("/mixed"):
            reply(message_id, {"contents": [
                {"uri": uri, "text": "contents of a mixed note"},
                {"uri": uri, "blob": "AAEC", "mimeType": "image/png"},
            ]})
            continue
        reply(message_id, {"contents": [{"uri": uri, "text": f"contents of {uri}"}]})
    elif method == "tools/call":
        name = params["name"]
        if name == "crash":
            print("panic: index out of range", file=sys.stderr, flush=True)
            os._exit(9)
        if name == "refuse":
            reply(message_id, {
                "content": [{"type": "text", "text": "quota exceeded"}], "isError": True,
            })
            continue
        if name == "long_text":
            text = "\n".join("the needle" if n == 777 else f"line {n}" for n in range(1500))
        elif name == "huge_message":
            text = "x" * 200_000
        else:
            text = json.dumps(params.get("arguments", {}))
        reply(message_id, {"content": [{"type": "text", "text": text}]})
    else:
        fail(message_id, -32601, "Method not found")
