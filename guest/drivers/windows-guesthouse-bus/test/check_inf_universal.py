#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only OR MIT
"""Static InfVerif /h /w (Universal/WHQL attestation) preflight linter for ARM64 INFs."""

import re
import sys
from pathlib import Path

FORBIDDEN_SECTIONS = {"classinstall32", "coinstallers32"}
FORBIDDEN_REG_ROOTS = ("HKLM", "HKCU", "HKCR", "HKU")
TOKEN_RE = re.compile(r"%([A-Za-z0-9_.-]+)%")


def check_inf(path: Path) -> list[str]:
    errors: list[str] = []
    text = path.read_text(encoding="utf-8")
    sections: dict[str, list[str]] = {}
    current = ""
    for raw in text.splitlines():
        line = raw.split(";", 1)[0].strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            current = line[1:-1].strip()
            sections.setdefault(current.lower(), [])
            if current.lower() in FORBIDDEN_SECTIONS:
                errors.append(f"{path.name}: forbidden non-universal section [{current}]")
            continue
        sections.setdefault(current.lower(), []).append(line)

    version_lines = "\n".join(sections.get("version", []))
    if not re.search(r"(?i)\bPnpLockdown\s*=\s*1\b", version_lines):
        errors.append(f"{path.name}: missing PnpLockdown = 1 in [Version]")
    if not re.search(r"(?i)\bCatalogFile\s*=\s*\S+\.cat\b", version_lines):
        errors.append(f"{path.name}: missing CatalogFile in [Version]")
    if not re.search(r"(?i)\bDriverVer\s*=\s*\d{2}/\d{2}/\d{4},\d+\.\d+\.\d+\.\d+\b", version_lines):
        errors.append(f"{path.name}: invalid or missing DriverVer in [Version]")

    dest_lines = "\n".join(sections.get("destinationdirs", []))
    uses_dirid_13 = bool(re.search(r"(?i)\bDefaultDestDir\s*=\s*13\b", dest_lines)) or "%13%" in text
    if not uses_dirid_13:
        errors.append(f"{path.name}: expected DefaultDestDir = 13 (Driver Store isolation)")

    mfg_lines = sections.get("manufacturer", [])
    if not mfg_lines:
        errors.append(f"{path.name}: missing [Manufacturer]")
    for line in mfg_lines:
        if "=" not in line:
            continue
        rhs = line.split("=", 1)[1]
        parts = [p.strip() for p in rhs.split(",")]
        if len(parts) < 2:
            errors.append(f"{path.name}: [Manufacturer] entry missing TargetOSVersion decoration: {line}")
            continue
        base = parts[0]
        for deco in parts[1:]:
            if uses_dirid_13 and deco.lower() == "ntarm64":
                errors.append(
                    f"{path.name}: bare NTarm64 with DIRID 13 fails InfVerif ERROR(1199); "
                    f"use NTarm64.10.0...16299"
                )
            if not deco.lower().startswith("ntarm64.10.0...16299"):
                errors.append(f"{path.name}: unexpected TargetOSVersion decoration '{deco}'")
            model_sec = f"{base}.{deco}".lower()
            if model_sec not in sections:
                errors.append(f"{path.name}: missing models section [{base}.{deco}]")

    for sec, lines in sections.items():
        for line in lines:
            if re.match(r"(?i)^ServiceBinary\s*=", line) and "%13%\\" not in line:
                errors.append(f"{path.name}: [{sec}] ServiceBinary must use %13%\\: {line}")
            for root in FORBIDDEN_REG_ROOTS:
                if re.match(rf"(?i)^{root}\s*,", line):
                    errors.append(f"{path.name}: [{sec}] non-universal AddReg root {root}: {line}")

    strings: set[str] = set()
    for line in sections.get("strings", []):
        if "=" in line:
            strings.add(line.split("=", 1)[0].strip().lower())

    for sec, lines in sections.items():
        if sec == "strings":
            continue
        for line in lines:
            for tok in TOKEN_RE.findall(line):
                if tok.isdigit():
                    continue
                if tok.lower() not in strings:
                    errors.append(f"{path.name}: [{sec}] undefined string token %{tok}%")

    return errors


def main(argv: list[str]) -> int:
    if not argv:
        print("usage: check_inf_universal.py FILE.inf ...", file=sys.stderr)
        return 2
    all_errors: list[str] = []
    for arg in argv:
        p = Path(arg)
        errs = check_inf(p)
        if errs:
            all_errors.extend(errs)
        else:
            print(f"inf-check: {p.name} PASS")
    if all_errors:
        for e in all_errors:
            print(f"ERROR: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
