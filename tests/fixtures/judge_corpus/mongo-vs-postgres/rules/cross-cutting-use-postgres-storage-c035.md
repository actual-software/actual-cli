---
version: 2
name: cross-cutting-use-postgres-storage-c035
description: Use Postgres for storage
metadata:
  actual:
    adr_id: c035010d-e98a-4ab1-8860-e40aab260dc3
    status: accepted
    source:
      origin: local
      path: docs/adr/use-postgres-for-storage.md
      digest: sha256:acbb8adf555110f0b4f28778a59ae82bb96aee9dc5b341a359b88926dcdec552
  scope:
    root: .
---

# Use Postgres for storage

Scope: applies to the whole repository.

### Rules

- **R-C035010D-001** MUST: Services store relational data in Postgres.
