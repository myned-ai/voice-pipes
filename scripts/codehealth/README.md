# Code health and change check

Everything is in this folder, so the kit is one folder to copy:

| Here | Is |
|---|---|
| `code-health.py`, `change-check.py`, `lint-ratchet.py` | The three commands. |
| `hooks/` | Scripts a coding agent's hooks call: `agent-stop-check.py`, `agent-edit-context.py`. |
| `code-health.toml` | Everything the tool knows about this repository. |
| `lint-baseline.json` | The lint ratchet's baseline. |
| `*.py` without a hyphen | The package the commands import. `viewer/` is the report page, `tests/` the tests. |

Three commands for a Rust repository, in plain Python 3.11+ with no packages
to install. The first two read the sources, `git` and `cargo metadata` and build
nothing; the third runs `cargo clippy`. None sends anything anywhere, unless a
person passes `--review` or `--followup`: those hand the change to a coding
agent you configured, which sends it wherever that agent sends its prompts.

| Command | Answers |
|---|---|
| `code-health.py` | What state is the code in? Long functions, deep nesting, large files, files that change often or together, module cycles, and what the repository's own rule tests list as debt. Writes `target/code-health/report.md`, `report.json` and, with `--open`, an interactive page. |
| `change-check.py` | What does this change do, and does it need a person? Size against the repository's own history, formatting-only edits, weakened tests, new suppressions and dependencies, edited rule files, what it adds to the architecture, protected components, and how much existing code it reworks. Exit code 0 pass, 1 fix, 2 ask a human, 3 the tool failed. |
| `lint-ratchet.py` | Did a lint that is not switched on yet get a new hit? Counts the lints listed under `[lint_ratchet]` per crate and compares with a checked-in baseline. |

## Using it on another repository

The scripts hold no project names or paths. Run them inside any Rust
workspace, or point them at one:

```bash
py -3 scripts/codehealth/code-health.py --repo /path/to/checkout --open
py -3 scripts/codehealth/change-check.py --repo /path/to/checkout --base origin/main
```

With no configuration they use their defaults: every limit on change size
is a percentile of that repository's own recent commits, and the rules
that are new (`ARCH-*`, `ADR-001`) only report.

To teach the tool about a project, add `code-health.toml` (at the root, in
`.config/`, or beside the tool in this folder), or pass `--config`. Everything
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
| `[[invariant]]` | A rule of the project and what enforces it: `enforced_by` (type, lint, test, check or prose), and the `file` and `symbol` to find. |
| `[[exemplar]]` | The code to copy for a `kind` of crate (or `*`), optionally for one `rule`: a `path` and a `note`. |
| `[[agent]]` | A command-line coding agent: `name`, a `review` and an `edit` command, `timeout`, `prompt` (`stdin` or `file`), and `find` (globs to look in when the command is not on PATH, such as an editor extension's folder; the newest match is used). |
| `[[followup]]` | A scripted next change: `name`, `task`, and an optional `check` command that says whether the result builds. |
| `[[probe]]` | A command that prints JSON: `name`, `command`, `runs`, `timeout`, `env`, and `exact` (globs of the numbers that are deterministic). |

`scripts/codehealth/code-health.toml` in this repository is a worked example.

## The lint ratchet

A ratchet turns one way. Some lints are worth having and fire hundreds of
times, so switching them on means one huge change. The ratchet records
today's count per lint and crate in a baseline file; after that a count may
fall and may not rise. What is there is known debt, and a new hit is
reported with the crate and the lint's `why`.

    py -3 scripts/codehealth/lint-ratchet.py              # count and compare
    py -3 scripts/codehealth/lint-ratchet.py --update     # lock in the counts that fell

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

## Feedback for the author of a change

Seven things that give an author, human or agent, a consequence to react to.
The first four read only the tree and git. The last three launch something,
so they run only when a person passes the flag; each launch is one entry in
`target/code-health/runs.json`, shown on the page's **Runs** tab with how it
ended (done, failed, timed out, not installed).

**Invariants.** `[[invariant]]` lists each rule of the project and what
enforces it. The report checks that the named type, lint or test is still
there (`INV-PTR` when it is not) and the **Invariants** tab shows which rules
are held by the compiler or a test and which only by prose. The change check
asks a human when a change removes what enforces one (`INV-001`). The tool
checks that the pointer exists, not that it holds the rule.

**Code to copy.** `[[exemplar]]` names the crate to follow for each kind. A
finding in a crate of that kind links to it. A path that no longer exists is
a finding (`EX-PTR`).

**History of one file.** Before editing a file:

    py -3 scripts/codehealth/code-health.py --file voice-pipes/src/pipeline/orchestrate.rs

prints, in a few lines, how often the file changed and how many of those
commits were fixes, the latest fixes, the files that usually change with it,
its known debt, the invariants it enforces and the exemplar for its crate.
`--if-notable` prints nothing when none of that applies.
`scripts/codehealth/hooks/agent-edit-context.py` is a Claude Code `PreToolUse` hook that runs
it once per file and session. The page shows the same on a file's detail
panel, and **Fix commits** is a colour of the Files treemap.

**Design questions.** A change that adds a crate, reworks code at the scale
of a redesign, or breaks a public item of a protected component is a design
change. Its author writes down what they are least sure of:

```toml
# target/code-health/change-notes.toml
[design]
unsure = ["Whether the session or the provider should own the retry budget"]
alternatives = ["Keep retries in each provider"]
```

or as `Unsure: ...` and `Alternative: ...` lines in the commit message. With
none written, `DESIGN-001` asks for them; with some, it prints them for the
person to answer, and the Change tab lists them. The tool cannot know that a
person answered: it guarantees only that the questions were written and shown.

**Locked tests.** Write the tests first, then:

    py -3 scripts/codehealth/change-check.py --lock-tests      # lock this change's test files as they are
    py -3 scripts/codehealth/change-check.py --unlock-tests    # when the task is done

A later edit to a locked test asks a human (`TEST-LOCK-001`): the
implementation should change to meet the test, not the test to meet the
implementation. Every locked file is compared as it is now, so an edit that
was already committed, a deletion or a rename is flagged as well, until the
lock is removed. The lock is kept in the git directory, beside the mode
switch: outside the tree an agent edits, never committed. It is a tripwire,
not a vault; anything that can write to `.git` can remove it.

**A second agent's review.**

    py -3 scripts/codehealth/change-check.py --review                 # the first [[agent]]
    py -3 scripts/codehealth/change-check.py --review claude,other    # more than one

Each agent is handed the task, the diff and the check's findings, and none
of the author's reasons, and answers with a verdict (approve, concerns,
reject) and findings. The Change tab shows who reviewed this exact state of
the change. A review is an opinion to read: it never changes the exit code.
The prompt holds the diff, which nobody vetted, so it is never placed on a
command line: it goes to the agent on standard input, or in a file
(`prompt = "file"`, `{prompt_file}` in the arguments). The command and its
fixed arguments come from the configuration, which is a rule file.

**The next change.** A design is good when the next change is cheap:

    py -3 scripts/codehealth/change-check.py --followup add-stt-provider --agent claude

has the agent attempt the `[[followup]]` task on a throwaway checkout of
HEAD (uncommitted work is not in it), records how many files, crates and
protected components it touched and whether the `check` command passes, and
removes the checkout. Run it before and after a redesign and compare the two
rows on the Runs tab. It costs an agent run each time and one run is one
sample, so treat a small difference as noise.

**Probes.**

    py -3 scripts/codehealth/change-check.py --probe session

runs the `[[probe]]` command on the old side of the change (a throwaway
checkout) and on the working tree, and compares every number it printed as
JSON. With `runs = 3` or more, a difference inside the spread of the runs is
reported as noise; with one run a side the tool says the noise is unknown. A
number that disappeared is shown as no longer measured, never as zero. A
probe informs and blocks nothing. With `--commit` or `--base` the new side
is a checkout of that commit too. A checkout is deleted afterwards and holds
only what git tracks, so a probe that compiles is slow on every run unless
its `env` sets a shared `CARGO_TARGET_DIR`, and one that needs git-ignored
files (models, a local `.env`) must be given their location through `env`.

## Turning it off and on

Each checkout has its own switch, stored in `.git/config` and never committed:

```bash
py -3 scripts/codehealth/change-check.py --show-mode
py -3 scripts/codehealth/change-check.py --set-mode off       # checks nothing, exits 0
py -3 scripts/codehealth/change-check.py --set-mode report    # prints the findings, exits 0 (the default)
py -3 scripts/codehealth/change-check.py --set-mode enforce   # exits 1 (fix) or 2 (ask a human) on findings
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
