# Code health and change check

Three commands for a Rust repository, in plain Python 3.11+ with no packages
to install. The first two read the sources, `git` and `cargo metadata` and build
nothing; the third runs `cargo clippy`. None sends anything anywhere.

| Command | Answers |
|---|---|
| `code-health.py` | What state is the code in? Long functions, deep nesting, large files, files that change often or together, module cycles, and what the repository's own rule tests list as debt. Writes `target/code-health/report.md`, `report.json` and, with `--open`, an interactive page. |
| `change-check.py` | What does this change do, and does it need a person? Size against the repository's own history, formatting-only edits, weakened tests, new suppressions and dependencies, edited rule files, what it adds to the architecture, protected components, and how much existing code it reworks. Exit code 0 pass, 1 fix, 2 ask a human, 3 the tool failed. |
| `lint-ratchet.py` | Did a lint that is not switched on yet get a new hit? Counts the lints listed under `[lint_ratchet]` per crate and compares with a checked-in baseline. |

## Using it on another repository

The scripts hold no project names or paths. Run them inside any Rust
workspace, or point them at one:

```bash
py -3 scripts/code-health.py --repo /path/to/checkout --open
py -3 scripts/change-check.py --repo /path/to/checkout --base origin/main
```

With no configuration they use their defaults: every limit on change size
is a percentile of that repository's own recent commits, and the rules
that are new (`ARCH-*`, `ADR-001`) only report.

To teach the tool about a project, add `code-health.toml` (at the root, in
`scripts/` or in `.config/`), or pass `--config`. Everything
project-specific goes there:

| Section | Says |
|---|---|
| `[thresholds]` | Function length, file length, nesting and parameter limits. |
| `[history]` | The windows for churn and coupling, and their cut-offs. |
| `[generated]` | Paths nobody writes by hand, left out of every measure. |
| `[workspace]` | `kind_dirs`: directories whose crates are grouped by kind. |
| `[[layers]]` | The architecture's layers and the crates in each, for the map. |
| `[[functionality]]` | What each part of the tree is for, by path. |
| `[[debt_list]]` | Shrink-only lists your rule tests keep in a Rust file. An entry is shown as known debt, at the line it is about. |
| `[change]` | Size limits, protected lints, rule files, realtime paths, decision records, `report_only`. |
| `[change.refactoring]` | How much existing code a change may rework before it must be justified. |
| `[[change.protected]]` | Components that change only for a stated reason. |
| `[lint_ratchet]` | `baseline` file, `cargo_args`, and a `[[lint_ratchet.lint]]` per lint: `name`, `why`, and `only` or `exclude` globs on crate directories. |

`scripts/code-health.toml` in this repository is a worked example.

## The lint ratchet

A ratchet turns one way. Some lints are worth having and fire hundreds of
times, so switching them on means one huge change. The ratchet records
today's count per lint and crate in a baseline file; after that a count may
fall and may not rise. What is there is known debt, and a new hit is
reported with the crate and the lint's `why`.

    py -3 scripts/lint-ratchet.py              # count and compare
    py -3 scripts/lint-ratchet.py --update     # lock in the counts that fell

`--update` never raises a count; `--update --accept-rise` does, and is a
person's decision. The baseline is a rule file, so the change check asks
before it is edited. The run compiles the workspace, which takes minutes, so
it belongs in CI or before a push, not in the agent's stop hook. Counts
depend on the features and platform compiled: build the baseline with the
same `cargo_args`, on the same platform, as the job that checks it. Once a
lint's count reaches zero, move it to the workspace lint table.

Each run writes `target/code-health/lints.json`. `code-health.py --open` loads
the last one into the page's **Lint debt** tab: count against baseline per
lint, what rose, and where each hit is. The page warns when the counts are
from another commit than the health report.

Every tab, section heading, column and label with a dotted underline explains
itself on hover: what it measures and what to read from it. The texts are in
one table, `HELP`, in `viewer/index.html`.

## Turning it off and on

Each checkout has its own switch, stored in `.git/config` and never committed:

```bash
py -3 scripts/change-check.py --show-mode
py -3 scripts/change-check.py --set-mode off       # checks nothing, exits 0
py -3 scripts/change-check.py --set-mode report    # prints the findings, exits 0 (the default)
py -3 scripts/change-check.py --set-mode enforce   # exits 1 (fix) or 2 (ask a human) on findings
```

`--mode <m>` overrides it for one run, as CI would with `--mode enforce`.
The `CODE_HEALTH_MODE` environment variable does the same for a shell, and
`mode = "..."` under `[change]` in the configuration sets the default for
everyone. The first of those that is set wins, in that order after `--mode`.

## Reasons

The author of a change states the task and why each part was needed, in
`target/code-health/change-notes.toml` while the work is uncommitted and as
`Why <path> [RULE-ID]: <reason>` lines in the commit message afterwards.
The reason is printed beside the finding it answers. It never clears a
question to a person; it does settle the two findings that only ask for a
reason (a protected component, reworked code).

## Adding a rule

A new rule starts in `report_only`. Run `change-check.py --replay 100` to
see how often it would have fired on the last hundred commits, and promote
it once it fires rarely and is right when it does. A question that comes up
on a third of changes gets approved unread.

Tests: `py -3 -m unittest discover -s scripts/codehealth/tests -t scripts`.
