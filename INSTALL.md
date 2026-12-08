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

Linux (systemd user unit):

```sh
mkdir -p ~/.config/systemd/user
cp contrib/vitals.service ~/.config/systemd/user/vitals.service
systemctl --user daemon-reload && systemctl --user enable --now vitals
```

The unit runs `%h/.local/bin/vitals daemon`; edit `ExecStart` if you
installed the binary elsewhere.

macOS (LaunchAgent):

```sh
mkdir -p ~/Library/LaunchAgents ~/Library/Logs
sed "s#@HOME@#$HOME#g" contrib/com.theontho.vitals.plist \
  > ~/Library/LaunchAgents/com.theontho.vitals.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.vitals.plist
```

The log goes to `~/Library/Logs/vitals.log`.

The TCP API, when enabled in the config, can require per-client tokens
(`vitals token add NAME`, `[api] auth`; see "API tokens" in README.md); without
them it is unauthenticated, so bind it only to a private interface. See README.md for configuration, CPU power on Linux (the
optional `vitals-rapl` helper) and the rest.
