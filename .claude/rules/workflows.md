---
paths:
  - ".github/workflows/**"
---

# Workflows

After a workflow edit, run `actionlint .github/workflows/*.yml` and `uvx zizmor .github/`:
`release.yml` runs only when a `v*` tag is pushed, so a fault in it surfaces during a release.
