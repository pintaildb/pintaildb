"""Loads the build of the native module that suits the processor.

On Linux x86_64 the wheel carries two builds of `pintaildb._pintaildb`: `_pintaildb.abi3.so`, which runs on any x86-64,
and `_pintaildb_x86_64_v3.abi3.so`, compiled for x86-64-v3 processors (AVX2, BMI2, FMA: Intel since 2013, AMD since
2015), which is faster on them. Where the processor has all of v3, `load()` loads the second under the module's own
name, so that `PyInit__pintaildb` is found in it and every `from pintaildb._pintaildb import ...` gets it; elsewhere,
or with PINTAILDB_X86_64_V3=0 in the environment, the plain build is imported as usual.
"""

from __future__ import annotations

import os
import platform
import sys
from pathlib import Path

NAME = "pintaildb._pintaildb"
# x86-64-v3 as Linux lists it in /proc/cpuinfo (LZCNT is `abm`). The kernel lists avx only when it saves the AVX
# registers, so a listed avx2 can be used.
X86_64_V3 = ("avx", "avx2", "bmi1", "bmi2", "fma", "f16c", "movbe", "abm")


def has_x86_64_v3(cpuinfo: str = "/proc/cpuinfo") -> bool:
    try:
        with open(cpuinfo) as f:
            for line in f:
                if line.startswith("flags"):
                    flags = set(line.partition(":")[2].split())
                    return all(flag in flags for flag in X86_64_V3)
    except OSError:
        pass
    return False


def v3_build() -> Path | None:
    """The x86-64-v3 build, if this system should load it."""
    if sys.platform != "linux" or platform.machine() != "x86_64":
        return None
    if os.environ.get("PINTAILDB_X86_64_V3", "1") == "0":
        return None
    found = sorted(Path(__file__).parent.glob("_pintaildb_x86_64_v3*.so"))
    if not found or not has_x86_64_v3():
        return None
    return found[0]


def load() -> None:
    if NAME in sys.modules:
        return
    path = v3_build()
    if path is None:
        return
    from importlib.machinery import ExtensionFileLoader
    from importlib.util import module_from_spec, spec_from_file_location

    loader = ExtensionFileLoader(NAME, str(path))
    spec = spec_from_file_location(NAME, path, loader=loader)
    assert spec is not None
    module = module_from_spec(spec)
    sys.modules[NAME] = module
    try:
        loader.exec_module(module)
    except BaseException:
        del sys.modules[NAME]
        raise
    setattr(sys.modules["pintaildb"], "_pintaildb", module)
