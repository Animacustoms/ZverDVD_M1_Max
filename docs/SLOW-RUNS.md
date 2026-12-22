# Slow runs: App Nap

Some runs fall into a slow state partway through and stay slow (the README's Status section says how often). Two causes were found on the maintainers' MacBook Pro M4 Pro (48 GB) on 28 and 29 November 2026, and one macOS setting for each removed it in their tests: raising `vm.global_user_wire_limit` (0 of 7 boat runs slow, against about 40% before) and turning App Nap off (one launch so far). Neither is tested on other Macs, which is why the launcher changes neither. The evidence is in [WHATS-NEW.md](../WHATS-NEW.md) ("Slow state: two causes found") and the measuring rules are in [DEVELOPING.md](../DEVELOPING.md).

The sections below moved here from the README on 30 November 2026. The commands and cautions are unchanged.

## Optional: App Nap

No `sudo`. It stays until you undo it and takes effect from the game's next launch.

```sh
defaults write -g NSAppSleepDisabled -bool YES     # App Nap off
defaults delete -g NSAppSleepDisabled              # undo
```

- It turns App Nap off for all your apps, not only the game, so apps in the background use a little more power.
- In our test the first launch after it never entered App Nap and had no low-priority samples. One launch so far.
- A fix inside our Wine, for the game alone, is planned.

## If runs slow down partway

Two signs tell the two causes apart. Run these right after a slow run. Type `/usr/bin/log` in full: in zsh, plain `log` is a different command.

```sh
# App Nap: above 0 means macOS throttled the game
/usr/bin/log show --last 30m --predicate 'process == "runningboardd" AND eventMessage CONTAINS "Set AppNap state" AND eventMessage CONTAINS "wine"' | grep -c "cpu:Y"
```
