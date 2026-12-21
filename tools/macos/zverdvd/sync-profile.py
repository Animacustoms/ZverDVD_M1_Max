#!/usr/bin/env python3
"""Brings flags.json's "script_default" and "script_profiles" in line with tools/macos/forjavi-play.sh.

The script is where the profiles are written down; flags.json only repeats, for the switches it describes, what
the script sets, so that the catalogue can say so. Run it after the script's profiles change (a test fails until
it is run):   python3 -I tools/macos/zverdvd/sync-profile.py
Only switches forjavi-play.sh itself sets are touched; those play-main-mac.sh sets keep what flags.json says."""
import json, os, re

here = os.path.dirname(os.path.abspath(__file__))
text = open(os.path.join(here, "..", "forjavi-play.sh")).read()

settings, only, in_case = [], None, False
for raw in text.split("\n"):
    line = raw.strip()
    if line.startswith("#"):
        continue
    m = re.match(r'^if \[ "\$profile" = ([a-z-]+) \]; then$', line)
    if m:
        only = m.group(1)
        continue
    if line == "fi" and not in_case:
        only = None
        continue
    if line.startswith('case "$profile" in'):
        in_case = "esac" not in line  # a case written whole on one line opens nothing
        continue
    if line == "esac":
        in_case, only = False, None
        continue
    if in_case:
        m = re.match(r"^([a-z-]+)\)", line)
        if m:
            only = m.group(1)
            line = line[line.index(")") + 1:]
    for part in line.split(";"):
        words = part.strip().split(" ", 2)
        if len(words) == 3 and words[0] == "d" and (words[1].startswith("VICTORY_") or words[1].startswith("WINE")):
            value = words[2].strip()
            if "$" in value:
                continue
            if len(value) >= 2 and value[0] == "'" and value[-1] == "'":
                value = value[1:-1]
            settings.append((only, words[1], value))
    if in_case and ";;" in raw:
        only = None

path = os.path.join(here, "flags.json")
catalog = json.load(open(path))
changed = 0
for flag in catalog["flags"]:
    mine = [(p, v) for p, n, v in settings if n == flag["name"]]
    if not mine:
        continue
    # What the recommended profile gets (the first setting that is for it), else the first one.
    for_recommended = [v for p, v in mine if p in (None, "recomendado")]
    value = for_recommended[0] if for_recommended else mine[0][1]
    everywhere = any(p is None for p, _ in mine)
    profiles = None if everywhere else sorted({p for p, _ in mine})
    before = (flag.get("script_default"), flag.get("script_profiles"))
    flag["script_default"] = value
    if profiles is None:
        flag.pop("script_profiles", None)
    else:
        flag["script_profiles"] = profiles
    changed += before != (flag.get("script_default"), flag.get("script_profiles"))
json.dump(catalog, open(path, "w"), ensure_ascii=False, indent=1)
open(path, "a").write("\n")
print(f"flags.json: {changed} switches brought in line with forjavi-play.sh")
