#!/usr/bin/env python3
"""Hold lint counts at or below a checked-in baseline.

Runs `cargo clippy` with the lints listed under `[lint_ratchet]` in the
configuration and reports any crate whose count rose. Exit codes: 0 pass,
1 a count rose (enforce mode only), 3 tool error.

    py -3 scripts/codehealth/lint-ratchet.py              # count and compare
    py -3 scripts/codehealth/lint-ratchet.py --update     # lock in the counts that fell
"""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from codehealth.lints import main  # noqa: E402

if __name__ == "__main__":
    sys.exit(main())
