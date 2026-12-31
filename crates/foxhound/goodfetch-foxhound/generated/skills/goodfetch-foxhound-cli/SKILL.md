---
name: goodfetch-foxhound-cli
description: "Drives a browser from a shell with the goodfetch-foxhound command line: starts a Run, opens a page, navigates it, clicks, fills and reads it, then finishes the Run and reads its report. Use when a task needs a web page loaded, acted on or read from a terminal or a script."
---
# Driving a browser with the goodfetch-foxhound command line

Each command makes one call and prints its answer. Add `--json` to read the answer as one JSON object; the examples below do.

## Where the calls run

A Run outlives the command that starts it, so `goodfetch-foxhound run start` reaches the Daemon, starting it when none runs, and every later command reaches the same Daemon while it runs. `goodfetch-foxhound daemon status` says whether it runs. A command given `--attached` runs on an engine in its own process, which stops with the command and stops the Runs it started: never pass it to a command of a Run that must last.

## A Run, step by step

Start a Run. Its answer's `run_id` names the Run in every later command:

```console
$ goodfetch-foxhound run start --json
```

Open a page in it. The first page launches the Run's browser, and the answer's `page_id` names the page:

```console
$ goodfetch-foxhound run new-page <run-id> --json
```

Navigate the page. A 404 or a 500 is an answer, not a failure; a navigation that reaches no document fails with `navigation_failed`:

```console
$ goodfetch-foxhound page goto <page-id> --url https://example.com/ --json
```

Read named fields of the page's document in one call. Each field finds its element with a CSS or XPath locator; a field the page does not give is null, and the answer's `unread` says why:

```console
$ goodfetch-foxhound page read <page-id> --fields '{"title":{"locator":{"kind":"css","selector":"h1"}}}' --json
```

Act on an element. A locator names its page and a CSS selector, and the action waits until the element is unique, visible, enabled and stable:

```console
$ goodfetch-foxhound locator click --locator '{"page_id":"<page-id>","selector":"a.next"}' --json
$ goodfetch-foxhound locator fill --locator '{"page_id":"<page-id>","selector":"input[name=q]"}' --value 'browser automation' --json
$ goodfetch-foxhound locator press --locator '{"page_id":"<page-id>","selector":"input[name=q]"}' --key Enter --json
```

Finish the Run. Its answer is the Run report; `goodfetch-foxhound run report` reads it again later:

```console
$ goodfetch-foxhound run finish <run-id> --json
$ goodfetch-foxhound run report <run-id> --json
```

## When a Run stops short

- `goodfetch-foxhound run usage <run-id>` answers what the Run used and what each of its Limits leaves.
- `goodfetch-foxhound run stop <run-id>` stops a Run at its next safe point, resumable by its Run ID: a later `goodfetch-foxhound run start --run-id <run-id>` resumes it.
- `goodfetch-foxhound needs-you list` lists what waits for a person across every Run.

## What only a person answers

Some answers are a person's, never an agent's: raising a Limit, pinning a host's changed certificate key, and removing a host's pin. Each is refused with `person_required` under `--json` and when standard input is no terminal. When a task stops on one of them, stop and ask the person to answer it at their own terminal:

- To raise a Limit, ask the person to run `goodfetch-foxhound usage raise`.
- To pin a host's changed key, ask the person to run `goodfetch-foxhound certs accept <host>`.
- To remove a host's pin, ask the person to run `goodfetch-foxhound certs forget <host>`.
