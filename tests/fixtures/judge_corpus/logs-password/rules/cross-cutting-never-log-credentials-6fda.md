---
version: 2
name: cross-cutting-never-log-credentials-6fda
description: Never log credentials
metadata:
  actual:
    adr_id: 6fda62cd-bf71-4a71-ae97-f3031e9f7878
    status: accepted
    source:
      origin: local
      path: docs/adr/6fda62cd-bf71-4a71-ae97-f3031e9f7878-never-log-credentials.md
      digest: sha256:70be924816b2a5ba3981bc684718aa5a19dfce0ecb7c87b4f31014df989e7eaf
  scope:
    root: .
---

# Never log credentials

Scope: applies to the whole repository.

### Rules

- **R-6FDA62CD-001** MUST NOT: Code logs passwords, tokens or API keys.
