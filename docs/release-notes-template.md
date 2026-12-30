---
title: Release notes template
description: Release notes sections for every minor and major release, including framework adapter peer ranges.
products: [collie, foxhound]
---

# Release notes template

This template lists the sections every minor and major release page carries (ADRs 0030 and 0070).

## Highlights

- Summarize user-visible additions and changes by Product (Both Products, Foxhound only).

## Breaking changes and upgrades

- List any breaking changes and the `upgrade-files` command when a stored format changed.

## Deprecations

- Include the generated deprecated-settings list when non-empty.

## Framework adapter peer ranges

Each framework adapter declares the framework's current major at its first publish and the previous major when its tool interface is unchanged (ADR 0070). The Release suite tests the lowest and highest version of each declared peer range and one version per major inside it.

| Product | Adapter | Ecosystem | Peer package | Declared range |
| --- | --- | --- | --- | --- |
| Goodfetch Collie | `@goodfetch/collie-ai-sdk` | npm | `ai` | `^7.0.0` |
| Collie | `@goodfetch/collie-langchain` | npm | `@langchain/core` | `^1.1.8` |
| Collie | `goodfetch-collie-langchain` | PyPI | `langchain-core` | `>=1.0.0,<2` |
| Collie | `@goodfetch/collie-mastra` | npm | `@mastra/core` | `^1.0.0` |
| Goodfetch Foxhound | `@goodfetch/foxhound-ai-sdk` | npm | `ai` | `^7.0.0` |
| Foxhound | `@goodfetch/foxhound-langchain` | npm | `@langchain/core` | `^1.1.8` |
| Foxhound | `goodfetch-foxhound-langchain` | PyPI | `langchain-core` | `>=1.0.0,<2` |
| Foxhound | `@goodfetch/foxhound-mastra` | npm | `@mastra/core` | `^1.0.0` |
| Foxhound | `goodfetch-foxhound-llamaindex` | PyPI | `llama-index-core` | `>=0.12.0,<1` |

## Supported lending library ranges

Each lending helper takes the caller's own automation library object, so no SDK package depends on Playwright or Puppeteer (ADR 0089). Each range's floor is the oldest release carrying the options the helper sets (`noDefaults` arrived in Playwright `1.60.0`; Puppeteer's helper sends the attach token via `wsOptions.headers` from `25.10.0` and falls back to top-level `headers` on earlier versions).

| Library | Ecosystem | Helper | Supported range | Safe connect options |
| --- | --- | --- | --- | --- |
| Playwright | npm | `lendToPlaywright` | `>=1.60.0` | `noDefaults: true` |
| Puppeteer | npm | `lendToPuppeteer` | `>=25.0.0` | `defaultViewport: null` |
