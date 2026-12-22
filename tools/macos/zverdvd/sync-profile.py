#!/usr/bin/env python3
"""Brings flags.json's "script_default" in line with the profile's list, tools/macos/profile-zverdvd.txt.

The list is where the one profile (zverdvd) is written down; tools/macos/forjavi-play.sh, the launcher and the
tests read it. flags.json only repeats, for the switches it describes, the value the list gives, so that the
catalogue can say so; a switch the list does not name has no "script_default". There is one profile, so no switch
has "script_profiles" any more. Run it after the list changes (a test fails until it is run):
    python3 -I tools/macos/zverdvd/sync-profile.py
What the script's rules add (the memory budget, the mip drop on 24 GB, VICTORY_TITLE_ASYNC_COMPUTE) depends on the
Mac and is not written into the catalogue."""
import json, os, re

here = os.path.dirname(os.path.abspath(__file__))
profile = {}
for line in open(os.path.join(here, "..", "profile-zverdvd.txt")).read().split("\n"):
    if not line or line.startswith("#"):
        continue
    name, eq, value = line.partition("=")
    if not eq or not re.fullmatch(r"[A-Z0-9_]+", name):
        raise SystemExit(f"profile-zverdvd.txt: not NAME=value: {line}")
    profile.setdefault(name, value)

path = os.path.join(here, "flags.json")
catalog = json.load(open(path))
changed = 0
for flag in catalog["flags"]:
    before = (flag.get("script_default"), flag.get("script_profiles"))
    if flag["name"] in profile:
        flag["script_default"] = profile[flag["name"]]
    else:
        flag.pop("script_default", None)
    flag.pop("script_profiles", None)
    changed += before != (flag.get("script_default"), flag.get("script_profiles"))
json.dump(catalog, open(path, "w"), ensure_ascii=False, indent=1)
open(path, "a").write("\n")
print(f"flags.json: {changed} switches brought in line with profile-zverdvd.txt")
