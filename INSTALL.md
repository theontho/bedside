# Installing vitals from a release archive

The archive holds one binary, `vitals`, with no dependencies beyond the
system C library. Install it for your user:

```sh
install -m 0755 vitals ~/.local/bin/vitals      # make sure ~/.local/bin is on PATH
vitals --version
vitals                                          # TUI; samples by itself until a daemon runs
```

On macOS, a binary downloaded with a browser is quarantined; clear that with
`xattr -d com.apple.quarantine vitals` before running it (archives fetched
with curl or `gh release download` are not quarantined).

## Run the daemon as a user service

The daemon records history and serves the TUI and the read-only API.
Running it is opt-in per machine:

```sh
~/.local/bin/vitals service enable    # install the unit/LaunchAgent, start now and at login
vitals service status
vitals service disable                # stop it and keep it off
```

`enable` writes `~/.config/systemd/user/vitals.service` on Linux or
`~/Library/LaunchAgents/com.theontho.vitals.plist` on macOS (log:
`~/Library/Logs/vitals.log`) pointing at the binary that ran it, then
(re)starts it; run it again after replacing the binary. `--dry-run` prints
the steps. The templates are `contrib/vitals.service` and
`contrib/com.theontho.vitals.plist` if you would rather install them by
hand.

The TCP API, when enabled in the config, can require per-client tokens
(`vitals token add NAME`, `[api] auth`; see "API tokens" in README.md); without
them it is unauthenticated, so bind it only to a private interface. See README.md for configuration, CPU power on Linux (the
optional `vitals-rapl` helper) and the rest.
