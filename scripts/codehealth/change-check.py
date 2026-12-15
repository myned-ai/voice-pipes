#!/usr/bin/env python3
"""Check what a change touches, and whether it needs a human.

It reads a diff and runs nothing from it. Exit codes: 0 pass, 1 fixable,
2 ask a human, 3 tool error.

    py -3 scripts/codehealth/change-check.py                     # working tree against HEAD
    py -3 scripts/codehealth/change-check.py --staged
    py -3 scripts/codehealth/change-check.py --base origin/main
    py -3 scripts/codehealth/change-check.py --replay 100        # how often each rule fires
"""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from codehealth.change import main  # noqa: E402

if __name__ == "__main__":
    sys.exit(main())
