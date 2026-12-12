# Installing bedside from a release archive

The archive holds one binary, `bedside`, with no dependencies beyond the
system C library. Install it for your user:

```sh
install -m 0755 bedside ~/.local/bin/bedside      # make sure ~/.local/bin is on PATH
bedside --version
bedside                                          # TUI; samples by itself until a daemon runs
```

A command run over ssh (`ssh HOST bedside connect --stdio`, as programs
built on bedside-client use it) gets a non-interactive shell, which
does not read the profile that puts `~/.local/bin` on the `PATH` (macOS
gives it `/usr/bin:/bin:/usr/sbin:/sbin`), so it exits with 127. Either
run it with the full path (`ssh HOST '~/.local/bin/bedside' connect
--stdio`) or with that directory added, as bedside-client's
`transport::ssh_command` does; or link it into a directory on the system
`PATH` yourself (`sudo ln -s ~/.local/bin/bedside /usr/local/bin/`).
`install.sh` leaves the system directories alone.

On macOS, a binary downloaded with a browser is quarantined; clear that with
`xattr -d com.apple.quarantine bedside` before running it (archives fetched
with curl or `gh release download` are not quarantined).

On Windows the archive is a `.zip` holding `bedside.exe`. In PowerShell
(`$v` is the version, `x86_64` or `aarch64` the machine):

```powershell
$v = "0.3.0"; $t = "x86_64-pc-windows-msvc"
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

## The daemon-only build (bedside-lite)

Each release also has a smaller build for every target,
`bedside-lite-<version>-<target>.tar.gz` (`.zip` on Windows), listed in the
same `SHA256SUMS`. It is bedside built with
`--no-default-features --features storage,net,alerts` (docs/FEATURES.md):
the collector and daemon with the on-disk store, the local API, the TCP
API with token authentication, and alert rules with their notifications
(README, "Alerts"), plus `status`, `show`, `tail`, `summary`, `export`,
`fsck`, `token`, `service`, `alerts` and `connect --stdio`. It leaves out
the TUI, coding-agent tracking and agent-coord job tracking;
`bedside --version` says so.

Use it on a headless machine that you watch from elsewhere, through the
fleet view, `--host` or `ssh HOST bedside connect --stdio`, and where no
coding agents or agent-coord jobs run: a server, a NAS, a small board. Take
the full build on a machine where you run the TUI or track agents or jobs.
The saving is disk and download; an idle lite daemon uses about as much
memory as a full one with `agents = false` in its config.

The binary in each archive, MB (bedside-rapl, the Linux helper, is the
same in both):

| Target | full | lite |
|---|---|---|
| macOS, Apple silicon | 2.33 | 1.02 |
| macOS, Intel | 2.75 | 1.17 |
| Linux, x86_64 | 3.06 | 1.33 |
| Linux, aarch64 | 2.55 | 1.16 |
| Windows, x86_64 | 2.73 | 1.02 |
| Windows, ARM | 2.25 | 0.90 |

(release.yml's build of 0.3.0, rustc 1.96.1, before the lite build took
in `alerts`; docs/FEATURES.md has more feature sets.) Alerts add about
0.08 MB to it: on macOS, Apple silicon, 1.11 MB with `storage,net` and
1.19 MB with `storage,net,alerts` (main after 0.3.0, rustc 1.96.1).

The archive's directory is `bedside-lite-<version>-<target>` and the binary
in it is still `bedside`, so it installs the same way as above and in
place of the full one. Package managers (Homebrew, Scoop, apt, dnf, pacman)
and `install.sh` always install the full build. From source:
`cargo install bedside --no-default-features --features storage,net,alerts`.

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
