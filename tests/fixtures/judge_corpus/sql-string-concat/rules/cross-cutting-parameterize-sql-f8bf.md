---
version: 2
name: cross-cutting-parameterize-sql-f8bf
description: Parameterize SQL
metadata:
  actual:
    adr_id: f8bf5d4c-6698-4b1e-8a95-119ec8fa6b4e
    status: accepted
    source:
      origin: local
      path: docs/adr/f8bf5d4c-6698-4b1e-8a95-119ec8fa6b4e-parameterize-sql.md
      digest: sha256:8eb2549a3969d354efc4a33ce62709edd2ed363f0aa526d0601670a2f6aa2316
  scope:
    root: .
---

# Parameterize SQL

Scope: applies to the whole repository.

### Rules

- **R-F8BF5D4C-001** MUST: SQL queries pass user input as bind parameters, never by string concatenation.
