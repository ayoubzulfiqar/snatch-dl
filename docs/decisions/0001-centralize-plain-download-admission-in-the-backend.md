---
id: "0001"
title: "Centralize plain-download admission in the backend"
status: Accepted
date: 2026-12-29
tags: ["downloads", "ipc", "scheduling"]
---

# Centralize plain-download admission in the backend

## Context

GTK and the Unix IPC handler each selected the downloader, looked up checksums, and recorded scheduled starts. A partially accepted handoff could leave aria2 paused without a schedule row.

## Decision

Route GTK and IPC plain-download requests through Backend::queue_download. Serialize aria2 admission and schedule reconciliation, persist held jobs under a chosen GID before submitting them, and deduplicate native transport retries with a bounded receipt cache.

## Consequences

SQLite and aria2 are reconciled through the selected GID. Handoff receipts are bounded and live in the desktop process. Other engine adapters retain their own execution and cancellation models.
