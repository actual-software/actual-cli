---
version: 2
name: cross-cutting-validate-request-bodies-a756
description: Validate request bodies
metadata:
  actual:
    adr_id: a7560362-d8c7-4831-a337-9a31869f64c2
    status: accepted
    source:
      origin: local
      path: docs/adr/a7560362-d8c7-4831-a337-9a31869f64c2-validate-request-bodies.md
      digest: sha256:1ffcbebf2ba78a1770ba95cea688b471ead36c44238373a3f12174e340790e36
  scope:
    root: .
---

# Validate request bodies

Scope: applies to the whole repository.

### Rules

- **R-A7560362-001** MUST: Controller methods that take a @RequestBody annotate it with @Valid.
