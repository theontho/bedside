# The fleet

bedside shows many machines from one terminal. Each machine runs its own
daemon; the TUI on your machine lists them under `[hosts]` and reads
them over TCP (with a token per client; through an SSH tunnel if you like).
The history collector and programs built on bedside-client can also reach a
host with `ssh HOST bedside connect --stdio`, without a TCP listener. One
daemon can also keep a copy of every host's history.

## Hosts

```toml
[hosts]                       # for the TUI (tab / fleet) and --host; port 7777 if none
gpu-box = "100.64.0.2:7777"   # no token
nas = { addr = "nas.example.ts.net:7777", token = "file:~/.config/bedside/keys/nas" }
```

On each of those machines the daemon listens on TCP (`[api] listen`) and
holds a token for this client: `bedside token add laptop` there prints the
line to save in the key file here ([SECURITY.md](SECURITY.md#api-tokens)
has the steps). `tab` and `shift-tab` step through the hosts in the TUI,
`--host NAME` opens one, and every report command (`summary`, `export`,
`ports`, `show`, `tail`) takes `--host` too.

A host entry with a token is always encrypted, keyed by the token: its
connections from the TUI, the fleet view, `--host` and the collector. A
daemon that asks for no token is refused rather than read in the clear
([SECURITY.md](SECURITY.md#encryption)).

Every host must run the same protocol version as the client: a host of
bedside 0.3 shows "protocol 3: upgrade bedside there" in the fleet view
(and an error that says so elsewhere), and a 0.3 client reading a 0.4
host is told to upgrade itself.

## Adding a host (`bedside fleet add`)

Instead of editing `config.toml` by hand, run `bedside fleet add` to verify
connectivity and write the entry atomically while preserving existing comments
and sections:

```sh
# Interactive onboarding wizard (prompts for transport, address/SSH target, token and collector)
bedside fleet add

# Non-interactive encrypted TCP + token file (also enables [collector])
bedside fleet add --name nas --addr nas.example.ts.net:7777 \
  --token-file ~/.config/bedside/keys/nas --collector --yes

# Non-interactive SSH host (`ssh HOST bedside connect --stdio`, stored in [collector.host.pi])
bedside fleet add --name pi --ssh ssh://alice@pi.lan --yes

# Preview verification and planned edits without writing anything
bedside fleet add --name nas --addr nas.example.ts.net:7777 --token env:BEDSIDE_NAS_KEY --dry-run
```

`fleet add` handles the `NAME SECRET` token format printed by `bedside token
add` automatically: pass `--token-file PATH` (or `--token file:PATH`) for an
existing private file (checking mode `0600` on Unix), `--token env:VAR` for an
environment variable, or paste an inline `NAME SECRET` (which is saved with
mode `0600` under `<config-dir>/keys/<name>` after the encrypted Noise
handshake succeeds). Unauthenticated TCP is used only when `--no-auth` (or the
explicit plaintext choice in the wizard) is selected. Duplicate host names are
rejected unless `--force` is given or confirmed interactively. See
[CLI.md](CLI.md#fleet-add) for the full option list.

## The fleet view

`f` (or `--fleet`) shows every host in `[hosts]` at once, one box each:
CPU, GPU and RAM meters with short histories, a CPU graph with the GPU
mirrored below when there is room, power and battery in the top border,
the CPU and GPU models in the bottom one (`Ryzen 5 5600X 6-Core · RTX
3090`; the CPU's alone when both do not fit), and a
line with network, busiest disk, hottest sensor, load and the busiest
process. The view keeps its own connections with the same backoff (name
lookups run on a thread, every address is tried) and fills the graphs with
the last few minutes on connect. A host listed twice is shown once. In short
panes the hosts sit side by side. Cards keep at least 5 rows; with more
hosts than fit the view scrolls by card rows and the footer counts the
hosts above and below. Up to 256 hosts are shown; more are counted.

When the cards do not fit, the view shows a table instead, one line per
host: a state dot, its number (`1`-`9` open it), state, CPU, memory, power,
busiest GPU, load, uptime and, on wide screens, a CPU history; columns drop
out as the window narrows. `v` picks cards or the table by hand. The hosts
sort by any column (`n` `s` `c` `m` `w` `g` `l` `u` for name, state, CPU,
memory, power, GPU, load and uptime; `<` / `>` step through every column; a
click on a heading; the same key again reverses the order) and `/` filters
them by name, in the cards as in the table. The table asks each host for
nothing the cards do not.

`e` shows the fleet's period view (`d` steps through today, 7 and 30
days, `D` types in a number of days, `n` `w` `c` sort by name, kWh and
cost): per host the energy at the wall (kWh, average watts and the hours
with samples, by the same rules as `summary`) and its cost at that host's
`price_per_kwh`, over today or the last 7, 30 or `D` days (calendar days,
today included), with the fleet's totals below. It is built from the power
series' rollups that every daemon already keeps, asked for once a minute.

## The history collector

One daemon can keep a copy of the other hosts' history, so it outlives a
host that is down, switched off or wiped: with `[collector]` in its config
it pulls each host's 1-minute and 15-minute buckets over the protocol
every 15 minutes (TCP with the `[hosts]` tokens, or `ssh HOST bedside
connect --stdio`; nothing new listens on the hosts), catches up after an
outage, and keeps them under its own size budget. On that machine,
`summary --host H` and `export --host H` read the copy when H does not
answer, and the fleet view shows the copy's CPU history and period energy
for such a host, marked `(copy)`. `bedside status` lists each host's copy.

```toml
[collector]
enabled = true          # every [hosts] entry; or hosts = ["nas", "pi"]
budget = "2G"
[collector.host.pi]
ssh = "pi.lan"
```

Settings, behaviour, the files and measurements:
[COLLECTOR.md](COLLECTOR.md).
