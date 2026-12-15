#!/usr/bin/env python3
"""Report the state of the code, worst first, with suggestions.

Read-only: it measures source text, `git` history and `cargo metadata`, and
writes `target/code-health/report.md` and `report.json`. It blocks nothing.

    py -3 scripts/codehealth/code-health.py
    py -3 scripts/codehealth/code-health.py --component voice-pipes-sdk
    py -3 scripts/codehealth/code-health.py --view files --top 30
    py -3 scripts/codehealth/code-health.py --open
"""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from codehealth.health import main  # noqa: E402

if __name__ == "__main__":
    sys.exit(main())
