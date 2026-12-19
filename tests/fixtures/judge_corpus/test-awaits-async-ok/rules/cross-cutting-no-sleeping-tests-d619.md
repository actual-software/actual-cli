---
version: 2
name: cross-cutting-no-sleeping-tests-d619
description: No sleeping in tests
metadata:
  actual:
    adr_id: d619ef1f-cc5c-4596-8c72-ddc7c42181eb
    status: accepted
    source:
      origin: local
      path: docs/adr/d619ef1f-cc5c-4596-8c72-ddc7c42181eb-no-sleeping-in-tests.md
      digest: sha256:c4c932bf48489909a66d05fb1494e6104c7b5837ba0ca15fd0409fdb48bb51a1
  scope:
    root: .
---

# No sleeping in tests

Scope: applies to the whole repository.

### Rules

- **R-D619EF1F-001** MUST NOT: Tests wait for asynchronous work with Thread.sleep.
