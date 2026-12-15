---
name: goodfetch-foxhound-mcp
description: "Drives a browser through the goodfetch-foxhound Model Context Protocol (MCP) server over stdio or Streamable HTTP: starts the server, chooses a tool profile or Code mode, calls projected Run, page and locator tools, and checks Run reports and Usage. Use when an MCP host needs a web page loaded, acted on or read."
---
# Driving a browser with the goodfetch-foxhound MCP server

`goodfetch-foxhound mcp` runs the Model Context Protocol server over standard input and output by default, or over Streamable HTTP with `--http`. Over stdio, standard output carries only JSON-RPC frames; logs go to standard error.

## Starting the server

Start the server over stdio in your MCP host configuration:

```console
$ goodfetch-foxhound mcp
```

To serve MCP over Streamable HTTP instead of stdio, pass `--http` with an optional bind address (`127.0.0.1:0` by default):

```console
$ goodfetch-foxhound mcp --http
$ goodfetch-foxhound mcp --http 127.0.0.1:8080
```

Before serving, `goodfetch-foxhound mcp --http` prints one JSON startup record on standard output (`{"address":"...","token":"..."}` on loopback) and serves MCP requests at `/mcp`. On loopback, callers authenticate with `Authorization: Bearer <token>` (query-string tokens are refused). Binding a non-loopback address requires TLS (daemon.tls.cert_file and daemon.tls.key_file, or daemon.tls.upstream behind an ingress that terminates TLS) and OAuth 2.1 (`mcp.oauth.issuer` and `mcp.oauth.audience` in user configuration or an Operator policy); remote OAuth 2.1 servers publish RFC 9728 protected-resource metadata at `/.well-known/oauth-protected-resource` and omit `token` from the startup record.

By default `goodfetch-foxhound mcp` connects to a running Daemon (starting one when configured) or runs an Attached engine in-process. Pass `--daemon` to require a Daemon, or `--attached` to run an in-process engine that stops when the MCP session ends. Pass `--profile <name>` to override `mcp.profile`, and `--code-mode` to expose `code_mode_run` alongside the active profile with `goodfetch://code-mode/declarations` trimmed to that profile.

## Tools and workflow

Each catalog operation is projected onto an MCP tool name with `_` in place of `.` (for example `run.start` becomes `run_start` and `page.goto` becomes `page_goto`). Arguments and `structuredContent` fields use `snake_case`, and tool errors return `isError: true` with a structured `CommandError` and its `fix` first in text. Concurrent tool calls share the engine's `max_calls_in_flight` cap in send order: extra calls queue against their `timeout` (failing unsent with `deadline_exceeded` if it expires in the queue, or `connection_overloaded` if local pending-call or write-byte bounds fill), and cancelling a tool withdraws queued calls unsent or sends `$/cancel` for cancellable in-flight operations.

A browser Run over MCP follows the same lifecycle as the CLI:

1. Start a Run with `run_start` (`run.start`), which returns `run_id`.
2. Open a Session with `run_new_session` (`run.new_session`) and a Page with `session_new_page` (`session.new_page`), which returns `page_id`.
3. Navigate with `page_goto` (`page.goto`), read fields with `page_read` (`page.read`), and interact with elements using `locator_click` (`locator.click`), `locator_fill` (`locator.fill`), and `locator_press` (`locator.press`).
4. Check progress with `run_progress` (`run.progress`), stop safely with `run_stop` (`run.stop`), or finish with `run_finish` (`run.finish`) and read the Run report with `run_report` (`run.report`).

## What only a person answers

Person-only and granting operations are never exposed as MCP tools. When a Run hits a Limit or waits on a certificate pin, stop and ask the person to answer it at their own terminal:

- To raise a Limit, ask the person to run `goodfetch-foxhound usage raise`.
- To pin a host's changed key, ask the person to run `goodfetch-foxhound certs accept <host>`.
- To remove a host's pin, ask the person to run `goodfetch-foxhound certs forget <host>`.
