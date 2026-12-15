"""Read-only code health report and change check for this workspace.

`scripts/codehealth/code-health.py` and `scripts/codehealth/change-check.py` are the entry points.
Nothing here builds or runs the workspace: it reads source text, `git` and
`cargo metadata`.
"""

SCHEMA_VERSION = 1
