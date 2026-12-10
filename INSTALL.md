# Installing bedside from a release archive

The archive holds one binary, `bedside`, with no dependencies beyond the
system C library. Install it for your user:

```sh
install -m 0755 bedside ~/.local/bin/bedside      # make sure ~/.local/bin is on PATH
bedside --version
bedside                                          # TUI; samples by itself until a daemon runs
```

On macOS, a binary downloaded with a browser is quarantined; clear that with
`xattr -d com.apple.quarantine bedside` before running it (archives fetched
with curl or `gh release download` are not quarantined).

On Windows the archive is a `.zip` holding `bedside.exe`. In PowerShell
(`$v` is the version, `x86_64` or `aarch64` the machine):

```powershell
$v = "0.1.0"; $t = "x86_64-pc-windows-msvc"
Expand-Archive "bedside-$v-$t.zip" .
$dir = "$env:LOCALAPPDATA\Programs\bedside"
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item "bedside-$v-$t\bedside.exe" $dir
# add $dir to your PATH once (new terminals pick it up)
[Environment]::SetEnvironmentVariable("Path", [Environment]::GetEnvironmentVariable("Path", "User") + ";$dir", "User")
& "$dir\bedside.exe" --version
```

It needs Windows 10 or Windows Server 2016 or newer. A browser marks a
download as coming from the internet; `Unblock-File` on the zip before
extracting it clears that.

## Run the daemon as a user service

The daemon records history and serves the TUI and the read-only API.
Running it is opt-in per machine:

```sh
~/.local/bin/bedside service enable    # install the unit/LaunchAgent, start now and at login
bedside service status
bedside service disable                # stop it and keep it off
```

`enable` writes `~/.config/systemd/user/bedside.service` on Linux or
`~/Library/LaunchAgents/com.theontho.bedside.plist` on macOS (log:
`~/Library/Logs/bedside.log`) pointing at the binary that ran it, then
(re)starts it; run it again after replacing the binary. `--dry-run` prints
the steps. The templates are `contrib/bedside.service` and
`contrib/com.theontho.bedside.plist` if you would rather install them by
hand.

On Windows, `enable` registers a Task Scheduler task named `bedside` from
`contrib/bedside-task.xml` that runs the daemon at boot and at logon as you
(log: `%LOCALAPPDATA%\bedside\bedside.log`). Windows cannot replace a running
`bedside.exe`: `disable` first, replace it, then `enable`.

The TCP API, when enabled in the config, can require per-client tokens
(`bedside token add NAME`, `[api] auth`; see "API tokens" in README.md); without
them it is unauthenticated, so bind it only to a private interface. See README.md for configuration, CPU power on Linux (the
optional `bedside-rapl` helper) and the rest.
