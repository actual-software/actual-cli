---
version: 2
name: cross-cutting-controllers-call-services-not-repositori-1fec
description: Controllers call services, not repositories
metadata:
  actual:
    adr_id: 1fec03a3-efca-4888-90be-3180c4e23e0f
    status: accepted
    source:
      origin: local
      path: docs/adr/1fec03a3-efca-4888-90be-3180c4e23e0f-controllers-call-services-not-repositories.md
      digest: sha256:7ad85bbd12027dabd89e03b1f3cdd9f72abe1d0c887794277d0a57f5a66cae7b
  scope:
    root: .
---

# Controllers call services, not repositories

Scope: applies to the whole repository.

### Rules

- **R-1FEC03A3-001** MUST NOT: Web controllers call Spring Data repositories directly; they go through a service.
