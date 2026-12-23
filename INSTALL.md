# Installing bedside

## Package managers

```sh
brew install theontho/tap/bedside           # macOS and Linux (Homebrew)
cargo install bedside                       # any platform, builds from source
scoop bucket add theontho https://github.com/theontho/scoop-bucket
scoop install bedside                       # Windows (Scoop)
```

bedside is not in winget yet: `packaging/winget/` only holds templates of
the manifests. Use Scoop or [install.ps1](#installing-from-an-archive).

On Linux, signed apt, dnf and pacman repositories (x86_64 and arm64,
glibc 2.35 or newer) keep bedside up to date with the rest of the system.
They install `/usr/bin/bedside` and a systemd user unit; run the daemon
with `systemctl --user enable --now bedside`.

Debian and Ubuntu:

```sh
sudo install -d /etc/apt/keyrings
curl -fsSL https://theontho.github.io/bedside/bedside.asc | sudo tee /etc/apt/keyrings/bedside.asc > /dev/null
echo "deb [signed-by=/etc/apt/keyrings/bedside.asc] https://theontho.github.io/bedside/apt ./" | sudo tee /etc/apt/sources.list.d/bedside.list
sudo apt update && sudo apt install bedside
```

Fedora:

```sh
sudo curl -fsSL https://theontho.github.io/bedside/rpm/bedside.repo -o /etc/yum.repos.d/bedside.repo
sudo dnf install bedside
```

Arch Linux:

```sh
curl -fsSL https://theontho.github.io/bedside/bedside.asc | sudo pacman-key --add -
sudo pacman-key --lsign-key 3037DB8B9FD873CBDDA20A5685BF277C716E851C
printf '\n[bedside]\nServer = https://theontho.github.io/bedside/arch/$arch\n' | sudo tee -a /etc/pacman.conf
sudo pacman -Sy bedside-bin
```

Each release also has the `.deb` and `.rpm` files for installing by hand.

With Homebrew, `brew services start bedside` runs the daemon; elsewhere
`bedside service enable` installs and starts it as a user service.

## Upgrading

Upgrade the clients and daemon together, and restart any open TUIs. They
still speak protocol 4, but clients through 0.5.0 can mistake a full daemon's
`E Full` at hello for an authentication failure and retry slowly. If the
local diagnostic connection is available instead, a 0.5.0 TUI can report a
closed connection and retry every second until a slot opens. Updated clients
recognize both cases and the local TUI keeps sampling while it retries.

## Download a release

[Releases](https://github.com/theontho/bedside/releases) have a prebuilt
`bedside` for macOS (Apple silicon and Intel), Linux (x86_64 and arm64,
glibc 2.35 or newer) and Windows (x86_64 and ARM), as
`bedside-<version>-<target>.tar.gz` (`.zip` on Windows), with a
`SHA256SUMS` file. For example, on an Apple silicon Mac:

```sh
v=0.4.0 t=aarch64-apple-darwin
curl -LO https://github.com/theontho/bedside/releases/download/v$v/bedside-$v-$t.tar.gz
curl -LO https://github.com/theontho/bedside/releases/download/v$v/SHA256SUMS
shasum -a 256 --ignore-missing -c SHA256SUMS     # Linux: sha256sum --ignore-missing -c SHA256SUMS
tar -xzf bedside-$v-$t.tar.gz && cd bedside-$v-$t
install -m 0755 bedside ~/.local/bin/bedside
```

Releases after 0.4.3 also have `SHA256SUMS.asc`, the checksums signed with
the key of the package repositories, and a build attestation for each file,
which says that GitHub Actions built it from this repository:

```sh
curl -fsSL https://theontho.github.io/bedside/bedside.asc | gpg --import
gpg --verify SHA256SUMS.asc SHA256SUMS     # key 3037DB8B9FD873CBDDA20A5685BF277C716E851C
gh attestation verify bedside-$v-$t.tar.gz -R theontho/bedside
```

Linux targets are `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`;
the Intel Mac target is `x86_64-apple-darwin`. Windows archives are `.zip`
files, `bedside-$v-x86_64-pc-windows-msvc.zip` and
`bedside-$v-aarch64-pc-windows-msvc.zip` (ARM), holding `bedside.exe`; the PowerShell steps
are below. Each target also has a smaller daemon-only build,
`bedside-lite-$v-<target>`, for headless machines
watched from elsewhere ([below](#the-daemon-only-build-bedside-lite)).
Each archive also holds README.md, this file and `contrib/` with the
service files ([Run the daemon as a user service](#run-the-daemon-as-a-user-service)).

## Installing from an archive

The archive holds the binary, `bedside` (and on Linux the `bedside-read`,
`bedside-smart` and `bedside-vcio` helpers), with no dependencies beyond the system C
library. Install it for your user:

```sh
install -m 0755 bedside ~/.local/bin/bedside      # make sure ~/.local/bin is on PATH
install -m 0755 bedside-read ~/.local/bin/        # Linux Tier-1: read-only counters helper (below)
install -m 0755 bedside-smart ~/.local/bin/       # Linux Tier-2: SMART health helper (below)
install -m 0755 bedside-vcio ~/.local/bin/        # Linux (Pi): VideoCore mailbox helper (below)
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

On Windows, [install.ps1](install.ps1) downloads the matching release
`.zip` (`x86_64-pc-windows-msvc` or `aarch64-pc-windows-msvc`), verifies
it against `SHA256SUMS`, installs `bedside.exe` into
`%LOCALAPPDATA%\bedside\bin`, and adds that directory to your User
`PATH`:

```powershell
# latest release (adds %LOCALAPPDATA%\bedside\bin to User PATH)
.\install.ps1

# also enable and start the per-user daemon (or add -System / -Helper from an Administrator shell)
.\install.ps1 -Service
.\install.ps1 -Service -System
.\install.ps1 -Service -Helper

# daemon-only lite build, specific version, or build from a local git checkout
.\install.ps1 -Lite -Version 0.4.0
.\install.ps1 -FromSource -Service
```

To extract a downloaded `.zip` archive by hand in PowerShell
(`$v` is the version, `x86_64` or `aarch64` the machine):

```powershell
$v = "0.4.0"; $t = "x86_64-pc-windows-msvc"
Expand-Archive "bedside-$v-$t.zip" .
$dir = "$env:LOCALAPPDATA\bedside\bin"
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
`--no-default-features --features storage,net`
(docs/FEATURES.md): the collector and daemon with the on-disk store, the
local API and the TCP API with token authentication and encryption
(docs/SECURITY.md, "Encryption"), plus `status`, `reload`, `storage`,
`show`, `tail`, `summary`, `export`, `ports`, `fsck`, `token`, `service`
and `connect --stdio`. It leaves out the TUI and the
history collector; `bedside --version` says so.

Use it on a headless machine that you watch from elsewhere, through the
fleet view, `--host` or `ssh HOST bedside connect --stdio`: a server, a
NAS, a small board. Take the full build on a machine where you run the TUI
or the history collector. The saving is disk and download; an idle lite
daemon uses about as much memory as a full one.

The binary in each archive, MB (`bedside-read` and `bedside-smart`, the
Linux helpers, are the same in both):

| Target | full | lite |
|---|---|---|
| macOS, Apple silicon | 2.43 | 1.65 |
| macOS, Intel | 2.91 | 1.96 |
| Linux, x86_64 | 3.39 | 2.35 |
| Linux, aarch64 | 2.83 | 1.97 |
| Windows, x86_64 | 2.96 | 1.95 |
| Windows, ARM | 2.51 | 1.67 |

(release.yml's build of 0.4.0, rustc 1.96.1; docs/FEATURES.md has more
feature sets.) Encryption (part of `net`) adds 66 KB on macOS, Apple
silicon, and 132 KB on Linux, x86_64, to the lite and the full build
alike (docs/FEATURES.md, "Encryption in `net`").

The archive's directory is `bedside-lite-<version>-<target>` and the binary
in it is still `bedside`, so it installs the same way as above and in
place of the full one. Package managers (Homebrew, Scoop, apt, dnf, pacman)
and `install.sh` always install the full build (`install.ps1 -Lite` installs
the lite build on Windows). From source:
`cargo install bedside --no-default-features --features storage,net`.

## Build from source

Requires Rust 1.88 or newer. Development uses 1.96.1.

```sh
./install.sh                     # cargo build --release, then ~/.local/bin/bedside
./install.sh --service           # also install and start the daemon as a user service
cargo test --workspace           # the tests of all three crates
```

`install.sh [PREFIX]` installs into another prefix. By hand:
`cargo build --release` and `install -m 0755 target/release/bedside ~/.local/bin/`.

On Windows, `.\install.ps1 -FromSource` (or `cargo build --release`) builds
`target\release\bedside.exe`; copy it to a folder on your `PATH`. From Linux it cross-compiles with
`rustup target add x86_64-pc-windows-gnu` and MinGW-w64
(`cargo build --release --target x86_64-pc-windows-gnu`). Run the TUI in
Windows Terminal or any console with VT support (Windows 10 or newer).

Every part is built by default. Cargo features leave out the TUI (`tui`),
the TCP API and remote hosts (`net`), the on-disk store (`storage`) or the
history collector (`collector`), for example
`cargo build --release --no-default-features --features tui,net` for a
remote viewer. [docs/FEATURES.md](docs/FEATURES.md) lists what each one
covers and what a daemon without storage keeps.

A build from a git checkout that is not at the release tag (`v0.4.0`) is a
development build: `bedside --version` says `bedside 0.4.0dev` and, on the
next line, the branch it was built from (the commit on a detached HEAD);
the TUI's `?` banner says the same. A build from a release tag, a
crates.io download or any source tree without `.git` beside `Cargo.toml`
is a release. Packagers can set `BEDSIDE_BUILD=release` (or `dev`) to
decide it either way; with no git information a development build is
labelled with its build time, from `SOURCE_DATE_EPOCH` when set.

Crates it depends on:

- `libc`, for system calls.
- `bedside-proto` and `bedside-client`, this workspace's library crates
  (the wire protocol and the client), published with it.
- `getrandom`, for the OS random source (the TCP API's nonces, new
  tokens).
- `snow` and `sha2`, for the TCP API's token handshake and encryption
  (the `net` feature).

Everything else is written by hand, including CRC32, JSON, the terminal UI
and the macOS framework bindings. [the Rust port's DEV-NOTES](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/rust/docs/DEV-NOTES.md)
explains why.

Development uses the same commands as CI: `cargo fmt --all --check`,
`cargo clippy --workspace --all-targets -- -D warnings` and
`cargo test --workspace`; docs/FUZZING.md has the fuzz targets. Nothing in
the build or `install.sh` assumes where cargo keeps its build files beyond
`target/` (or `CARGO_TARGET_DIR`), so a shared build cache that keeps
`target/` in place, such as mr-boxington (`mbx`), works unchanged.

## Run the daemon as a user service

Running the daemon is opt-in per machine:

```sh
bedside service enable     # install the unit or LaunchAgent, start it now and at login
bedside service status     # loaded / running, and where the socket and data are
bedside service disable    # stop it; it stays off across logins
bedside service enable --dry-run   # print the steps only
```

`enable` points the service at the binary that ran it, so run it as
`~/.local/bin/bedside service enable` after installing. `./install.sh
--service` installs and then runs `bedside service enable`; running
`./install.sh` again later updates the binary and, with `--service`,
restarts the daemon on it. The files it installs (or copy them by hand):

- Linux: [contrib/bedside.service](contrib/bedside.service) as
  `~/.config/systemd/user/bedside.service`, then
  `systemctl --user daemon-reload && systemctl --user enable --now bedside`.
  systemd starts your services when you log in and stops them when your
  last session ends, unless lingering is on: on a server, run
  `loginctl enable-linger` once, so the daemon runs from boot on. `bedside
  service enable` and `status` say when it is off.
- macOS: [contrib/com.theontho.bedside.plist](contrib/com.theontho.bedside.plist)
  as `~/Library/LaunchAgents/com.theontho.bedside.plist` with `@HOME@`
  replaced by your home directory, then
  `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.bedside.plist`.
  The log goes to `~/Library/Logs/bedside.log`, the previous one, from 1 MiB
  on, to `bedside.log.1`.
- Windows (per-user Scheduled Task, default): a Task Scheduler task named
  `bedside`, from [contrib/bedside-task.xml](contrib/bedside-task.xml) with
  `@BIN@` replaced by the path of `bedside.exe`, `@USER@` by your account
  (name or SID) and `@LOG@` by the log file's path, registered with
  `schtasks /Create /TN bedside /XML bedside-task.xml`. It runs as you
  without a stored password (S4U) and is restarted if it stops. `enable`
  keeps the file and the log, `bedside.log` (`daemon --log`; kept under
  1 MiB, the previous one as `bedside.log.1`), in `%LOCALAPPDATA%\bedside`.
  Windows cannot replace a running `bedside.exe`: run
  `bedside service disable` before updating it, then `enable` again. Both
  ask the running daemon to stop and wait until it has saved its samples
  (a shutdown of Windows does not: the next start recovers them).
- Windows (headless Windows Service, `--system`): for headless Windows
  servers that should collect metrics immediately after reboot with no
  interactive login, run from an elevated Administrator shell:

  ```powershell
  bedside service enable --system             # register and start native Windows Service `bedside`
  bedside service status --system             # service state, start type, pipe and data paths
  bedside service disable --system            # stop the service and set start type to disabled
  bedside service enable --system --dry-run   # print the sc.exe steps only
  ```

  This registers a native Windows Service (`bedside`, running
  `bedside.exe daemon --windows-service`) under `LocalSystem` with automatic
  boot startup, SCM failure recovery (restart after 60 s), and clean
  shutdown on stop or machine reboot. By default it keeps its config, store
  and `bedside.log` in `%ProgramData%\bedside` and serves local
  users on `\\.\pipe\bedside-system` (pass `--config`, `--data` or
  `--socket` to `service enable --system` to override them; query it locally
  with `bedside status --socket \\.\pipe\bedside-system`). Normally the TUI
  and monitoring commands try your default per-user daemon first, then the
  service if that pipe is missing, or if the hello fails with a closed
  connection, I/O error, malformed frame or wrong protocol version (not a
  timeout or authentication failure). `status` reports the pipe used. An
  inaccessible service is ignored unless requested explicitly. Standard users
  get [read-only monitoring](docs/SECURITY.md#the-local-socket), without
  command lines or environments. Upgrade both daemon and client for this access.
  Storage planning and changes, reloads and adding marks never switch pipes:
  elevate and specify `--socket \\.\pipe\bedside-system` to administer the service.
  Because it runs as LocalSystem, `enable` refuses a `bedside.exe` outside Program Files
  and the Windows directory, and a data directory or `config.toml` that
  exists already and does not belong to the administrators (any user can
  make directories in `%ProgramData%`), and gives both to them. To remove the
  service completely after disabling it, run `sc.exe delete bedside`.
- Windows (optional read-only PerfLib V2 helper, `--helper`): Windows denies
  PerfLib V2 counters (Energy Meter power rails, ACPI thermal zones, and
  Processor Actual Frequency) to non-interactive standard logons—including
  the default per-user S4U Scheduled Task, SSH, and remote terminals—unless
  the user is in `Performance Monitor Users` or elevated. Install the narrow
  read-only `bedside-helper` service once from an elevated Administrator shell
  (from an install under `C:\Program Files\bedside\bin\bedside.exe`):

  ```powershell
  bedside service enable --helper             # register and start read-only LocalSystem helper `bedside-helper`
  bedside service status --helper             # helper service state and pipe probe
  bedside service disable --helper            # stop and disable the helper
  ```

  `bedside-helper` listens only locally on `\\.\pipe\bedside-win-helper`
  (`PIPE_REJECT_REMOTE_CLIENTS`) and serves PerfLib V2 counters and the active
  service PID map (no files, configs, process arguments, or writes). Unprivileged
  `bedside` daemons and standalone TUIs use it automatically when direct
  PerfLib V2 returns access denied. [CPU power](#windows-x64-optional-cpu-power)
  requires a separate admin opt-in; `--helper` alone never opens a driver.

Manifest templates for Homebrew, Scoop (`packaging/scoop/bedside.json`),
winget (`packaging/winget/`) and pacman are rendered for a release with
`packaging/render.sh VERSION OUTDIR`.

Only one daemon can use a data directory at a time; `<data>/lock` enforces
this. For tests, use `--data DIR --socket PATH`.

The TCP API, when enabled in the config, needs per-client tokens
(`bedside token add NAME`; docs/SECURITY.md). See README.md for what to do
next, and docs/CONFIG.md for the configuration.

### Windows x64: optional CPU power

**Experimental, off by default.** Only for supported single-socket AMD Zen
models on native Windows x64. Intel is disabled pending hardware validation.
A supported Hyper-V root partition (including VBS) gets package power only:
virtual processor affinity does not prove physical core identity. The optional
kernel driver is machine-wide and can control hardware outside bedside;
a driver fault can crash Windows. Authenticated local users and permitted
remote daemon clients can infer workload activity from these readings. They
see package and, when available, aggregate core watts at about 1 Hz in 0.1 W
steps, not raw energy or individual cores. [Linux restricted RAPL to root
because fine-grained counters can leak information](docs/SECURITY.md#the-local-socket).
Coarser readings reduce but do not eliminate that risk. Read the
[trust model, supported models and exact SHA-256 pins](docs/WINDOWS-RING0.md)
before deciding. No CPU temperature, fan controls or SuperIO probes.

1. As administrator, use the official signed [PawnIO 2.2.0 setup](https://github.com/namazso/PawnIO.Setup/releases/tag/2.2.0)
   and [official modules 0.2.12 ZIP](https://github.com/namazso/PawnIO.Modules/releases/tag/0.2.12).
   Verify both hashes with `Get-FileHash -Algorithm SHA256` and confirm
   `Get-AuthenticodeSignature` reports a valid namazso.eu installer signature.
   Run the installer yourself with official defaults, **not** the unrestricted
   edition. Keep the admin/SYSTEM-only device permissions, Memory Integrity,
   driver blocklist and signing protections intact. If blocked, stop. Don't
   downgrade or replace a shared driver to enable telemetry.
2. From the ZIP copy only `AMDFamily17.bin`
   and `COPYING` into `%ProgramFiles%\bedside\PawnIO`. Keep the machine
   installation, directories and files owned and writable only by trusted
   administrators/SYSTEM, with no links or junctions. No driver binaries or modules
   are supplied, downloaded, installed or updated by bedside. Limiting read
   access to Administrators and SYSTEM also avoids other users holding the
   module open exclusively.
3. From the protected Program Files installation in elevated PowerShell:

   ```powershell
   bedside service enable --helper --pawnio
   bedside service status --helper
   ```

   Alternatively `install.ps1 -Helper -PawnIO` opts the helper in at install
   time. Give the service two readings and clients up to 30 seconds to
   reconnect. If unavailable, the CPU series stay absent, not zero. A helper
   reporting an unknown capability may need an upgrade. Check the driver,
   module pins, permissions and Windows Code Integrity logs before restarting.
   The worker retries sharing conflicts and a driver still starting for up
   to about a minute. After resolving persistent failures, restart the helper.
   If you configured a custom helper pipe with `--socket`, set
   `BEDSIDE_WIN_HELPER_PIPE` in the daemon or standalone client environment
   to that full pipe name. `service status --helper --socket PATH` checks it
   directly. A daemon's own `--socket` is separate.
4. An upgrade without `-Helper` preserves the registered helper arguments,
   including any previous opt-in. `bedside service enable --helper` or
   `install.ps1 -Helper` without the PawnIO flag **removes** the opt-in.
   `bedside service disable --helper` stops both functions. Disable before driver or module upgrades;
   only reviewed versions work. To remove, stop the reader, delete the module
   files and use Windows Settings → Apps → Installed apps → PawnIO → Uninstall
   **only if no other program needs it**. Never force removal.

## Linux privileged helpers (two-tier model)

`bedside` itself always runs unprivileged. On Linux, optional root-only
telemetry is split into **two small helpers by privilege tier** so you only
grant the capabilities you actually want:

### Tier 1: `bedside-read` (`cap_dac_read_search`, open-and-drop)

`bedside-read` covers all root-only read-only kernel sysfs and debugfs counters:

- **CPU power (x86/AMD):** RAPL powercap (`energy_uj` across sockets, `core`,
  `dram`, `psys`) and `amd_energy`/`zenergy` hwmon energy counters.
- **Qualcomm Snapdragon (ARM64):** Hexagon NPU CDSP sleep residency
  (`/sys/kernel/debug/qcom_stats/cdsp` → `npu.u`) and authoritative global
  Adreno/msm GEM resident memory (`/sys/kernel/debug/dri/<msm>/gem` → upgrades
  `q0.mem` over unprivileged `msm` `fdinfo`).

At startup `bedside-read` closes all inherited descriptors, opens only those
fixed read-only kernel files (never taking paths from stdin, args, or env),
then **immediately drops every capability** (`CapEff = CapPrm = CapInh = 0`)
and sets `PR_SET_NO_NEW_PRIVS` before reading any input (protocol in
[docs/PROTOCOL.md](docs/PROTOCOL.md#bedside-read-helper-protocol)).

Grant its capability once (and again after updates, since file capabilities
belong to the inode):

```sh
sudo setcap cap_dac_read_search=ep "$(dirname "$(command -v bedside)")/bedside-read"
```

It is not granted by default because RAPL and debugfs counters are root-only
to limit cross-user side channels. While `bedside-read` is missing or lacks
its capability, `bedside` stats candidate paths once a minute and picks it up
automatically within about a minute of `setcap` or install, without restarting
the daemon. A helper that dies restarts with doubling backoff (up to an hour).

### Tier 2: `bedside-smart` (`cap_dac_read_search,cap_sys_rawio,cap_sys_admin`)

Reading NVMe and SATA SMART health pages requires opening `/dev/nvme*` /
`/dev/sd*` and issuing `NVME_IOCTL_ADMIN_CMD` / `SG_IO` ioctls, which require
higher privileges and runtime device access (hotplug/reopen). Keeping this in
its own Tier-2 binary ensures users who only want Tier-1 read-only metrics
never grant `CAP_SYS_ADMIN`/`CAP_SYS_RAWIO` to anything.

`bedside-smart` sets `PR_SET_NO_NEW_PRIVS`, discovers drives strictly from
`/sys/class/nvme` and `/sys/block` (never taking paths from stdin), and
answers `s`/`S` queries over a pipe (protocol in
[docs/PROTOCOL.md](docs/PROTOCOL.md#bedside-smart-helper-protocol)). Grant its
capabilities once (and again after updates):

```sh
sudo setcap cap_dac_read_search,cap_sys_rawio,cap_sys_admin=ep "$(dirname "$(command -v bedside)")/bedside-smart"
```

Without `bedside-smart`, ZFS pool state, mdraid state, and NVMe controller
liveness in `/sys/class/nvme/*/state` still work without privileges; SMART
health, wear, spare, power-on hours, and error counts appear within ~5 minutes
once `setcap` is granted.

### Migrating from `bedside-rapl` / `bedside-qcom`

`bedside-read` replaces the earlier `bedside-rapl` (and development
`bedside-qcom`) helpers. `./install.sh` and `tools/deploy.sh` remove the old
binaries automatically; if you manage `/usr/local/bin` or `~/.local/bin`
manually:

```sh
bin_dir="$(dirname "$(command -v bedside)")"
sudo rm -f "$bin_dir/bedside-rapl" "$bin_dir/bedside-qcom"
sudo setcap cap_dac_read_search=ep "$bin_dir/bedside-read"
```

The running daemon picks up `bedside-read` automatically within about a minute
(or immediately on `systemctl --user restart bedside`).

## Raspberry Pi

On a Pi, bedside reads the SoC temperature, the CPU clock, the V3D GPU's
utilization (kernel 6.8 or later) and the firmware's under-voltage alarm
(`pi.uv`, also in the sensors panel). It names the CPU by its core
(`Cortex-A72`) and reports the board model as `board`. Two things need
changes on the Pi itself:

- **Memory and I/O stall (PSI):** Raspberry Pi OS kernels build PSI but
  turn it off. Add `psi=1` to `/boot/firmware/cmdline.txt` and reboot to
  get `psi.*` and the memory-stall graph.
- **Power (Raspberry Pi 4 / 400 / CM4):** the Pi 4's MxL7704 PMIC has no
  current sensor, so bedside estimates whole-board AC wall power (`p.sys`),
  CPU power (`p.cpu`), and V3D GPU power (`p.gpu`) from a hardware model
  (CPU utilization, frequency, voltage, V3D busy %, die temperature, and
  active Ethernet/Wi-Fi/Bluetooth/HDMI peripherals). Modeled power is marked
  with `≈` across the TUI, Fleet, `show`, and `summary` (`power_method=model`).
  Without extra privileges, the model uses a BCM2711 `V(f)` lookup table.
  For live core rail voltage (`V_core`) and PMIC die temperature via
  `/dev/vcio`, either add the daemon user to the `video` group:

  ```sh
  sudo usermod -aG video "$USER"
  ```

  or install `bedside-vcio` with `cap_dac_override=ep` (it opens `/dev/vcio`
  read-only once, drops all capabilities, sets `PR_SET_NO_NEW_PRIVS`, and
  only answers fixed read-only `measure_volts core` / `measure_temp pmic`
  queries; protocol in
  [docs/PROTOCOL.md](docs/PROTOCOL.md#bedside-vcio-helper-protocol)):

  ```sh
  sudo setcap cap_dac_override=ep "$(dirname "$(command -v bedside)")/bedside-vcio"
  ```

  If an external I²C `ina219`/`ina226`/`ina260` power monitor is attached
  through the Linux `ina2xx` hwmon driver, bedside reads its real hardware
  `power1_input` as `p.module` and automatically disables the software model.

## All-UID processes and sockets on macOS (optional)

Without root, macOS restricts `proc_pid_rusage` and `KERN_PROCARGS2` to the
daemon user's own processes (hiding system daemons like `WindowServer` and
`kernel_task`), and hides other users' sockets from `bedside ports`.
Wi-Fi PHY metrics (`wifi.rssi`, `wifi.noise`, `wifi.rate`, `wifi.channel`,
and `wifi.cca`) work without root via CoreWLAN and IOReport, and when the
helper is installed it also supplies them via `/usr/bin/wdutil info`.
Through the helper, `bedside` sees every user's processes (including
`Enter` detail counters and `O` → `t` threads), kernel TCP stats, and
listening sockets (a helper of another version is not used, and an older
helper missing newer capabilities is flagged in `bedside status` and the
daemon log).

`bedside macos-helper` is an optional, narrow, read-only LaunchDaemon
listening on `/var/run/bedside-helper.sock` (mode `0600`, for your user
only, verified via `getpeereid`). It runs as root, so it must run from a
copy of bedside that only root can change; from anywhere else (your home
directory, Homebrew) it refuses to serve:

```sh
sudo mkdir -p /Library/PrivilegedHelperTools
sudo install -o root -g wheel -m 755 "$(command -v bedside)" /Library/PrivilegedHelperTools/bedside
/Library/PrivilegedHelperTools/bedside service helper-plist | sudo tee /Library/LaunchDaemons/com.theontho.bedside-helper.plist >/dev/null
sudo launchctl bootstrap system /Library/LaunchDaemons/com.theontho.bedside-helper.plist
```

After an update of bedside, run the `install` line again, then `sudo
launchctl kickstart -k system/com.theontho.bedside-helper`. A helper set up
by bedside 0.4.3 or earlier stops serving when the binary it runs is
updated (`/var/log/bedside-helper.log` says why): `sudo launchctl bootout
system/com.theontho.bedside-helper`, then the steps above. `bedside service
helper-plist` prints the steps too, and how to uninstall it.

The helper does not read environment variables (`bedside ports --env` and
`O` → `e` on your own processes in the TUI) unless the plist is made with
`service helper-plist --allow-env`: it would then read those of your own
processes for any program that runs as you.

When the helper is not installed or stopped, `bedside daemon` silently falls
back to its unprivileged macOS collectors (including CoreWLAN for Wi-Fi
PHY stats).
