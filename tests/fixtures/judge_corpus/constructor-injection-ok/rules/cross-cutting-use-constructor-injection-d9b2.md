---
version: 2
name: cross-cutting-use-constructor-injection-d9b2
description: Use constructor injection
metadata:
  actual:
    adr_id: d9b26888-0304-44bc-88dc-c6a2608c8395
    status: accepted
    source:
      origin: local
      path: docs/adr/d9b26888-0304-44bc-88dc-c6a2608c8395-use-constructor-injection.md
      digest: sha256:09179d674f93627efd8392bc1b80d4cad9ccb6571af2fb8f1a1f6e4a5a46bae0
  scope:
    root: .
---

# Use constructor injection

Scope: applies to the whole repository.

### Rules

- **R-D9B26888-001** MUST NOT: Spring beans inject dependencies with @Autowired on fields; they take them through the constructor.
