"""`python -m pintaildb notebook [FILES]`: the notebook web app, with the options of the shell's `pintaildb notebook`."""

from __future__ import annotations

import signal
import sys

from pintaildb._pintaildb import notebook_main

_USAGE = """\
usage: python -m pintaildb notebook [OPTIONS] [FILES]

Opens the notebook web app; 'python -m pintaildb notebook --help' lists its options."""


def main() -> int:
    args = sys.argv[1:]
    if args[:1] == ["notebook"]:
        # Python's handler only notes Ctrl+C until Python code runs again, which is after the notebook has ended
        signal.signal(signal.SIGINT, signal.SIG_DFL)
        return notebook_main(["python -m pintaildb notebook", *args[1:]])
    asked = args[:1] in (["-h"], ["--help"])
    print(_USAGE, file=sys.stdout if asked else sys.stderr)
    return 0 if asked else 2


if __name__ == "__main__":
    sys.exit(main())
