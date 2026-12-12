# The fleet

bedside shows many machines from one terminal. Each machine runs its own
daemon; the TUI on your machine lists them under `[hosts]` and reads
them over TCP (with a token per client; through an SSH tunnel if you like),
and can find more on the local network. The history collector and programs
built on bedside-client can also reach a host with `ssh HOST bedside
connect --stdio`, without a TCP listener. One daemon can also keep a copy of every host's history.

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
`jobs`, `agents`, `alerts`, `ports`, `show`, `tail`) takes `--host` too.

A host entry with a token may also say `encrypt = "on"` or `"required"`
(builds with the `encrypt` feature): its connections, from the TUI, the
fleet view, `--host` and the collector, are then encrypted, keyed by the
token ([SECURITY.md](SECURITY.md#encryption)):

```toml
[hosts]
lab = { addr = "lab.lan:7777", token = "file:~/.config/bedside/keys/lab", encrypt = "required" }
```

Hosts found on the network connect without encryption.

## The fleet view

`f` (or `--fleet`) shows every host in `[hosts]` at once, one box each:
CPU, GPU and RAM meters with short histories, a CPU graph with the GPU
mirrored below when there is room, power and battery in the border, and a
line with network, busiest disk, hottest sensor, load and the busiest
process. The view keeps its own connections with the same backoff (name
lookups run on a thread, every address is tried) and fills the graphs with
the last few minutes on connect. A host listed twice is shown once. In short
panes the hosts sit side by side. Cards keep at least 5 rows; with more
hosts than fit the view scrolls by card rows and the footer counts the
hosts above and below. Up to 256 hosts are shown; more are counted.

When the cards do not fit, the view shows a table instead, one line per
host: a state dot, its number (`1`-`9` open it), state, CPU, memory, power,
busiest GPU, agent tokens per minute, running jobs, load, uptime and, on
wide screens, a CPU history; columns drop out as the window narrows. `v`
picks cards or the table by hand. The hosts sort by any column (`n` `s` `c` `m` `w` `g` `t`
`l` `u` for name, state, CPU, memory, power, GPU, agent tokens/min, load
and uptime; `<` / `>` step through every column; a click on a heading; the
same key again reverses the order) and `/` filters them by name, in
the cards as in the table. The table asks each host for nothing the cards
do not, except its running jobs every 15 s.

`e` shows the fleet's period view (`d` steps through today, 7 and 30
days, `D` types in a number of days, `n` `w` `c` `t` sort by name, kWh,
cost and tokens): per host the energy at the wall (kWh,
average watts and the hours with samples, by the same rules as `summary`),
its cost at that host's `price_per_kwh`, the coding agents' tokens, cost
and sessions, and the agent-coord jobs and their energy, over today or the
last 7, 30 or `D` days (calendar days, today included), with the fleet's
totals below (a daemon keeps job totals for its 200 labels with the most
energy; when it has more, its job counts read `≥`). It is built from what
every daemon already keeps: the agents'
per-day totals, the jobs' totals by label and the power series' rollups,
asked for once a minute.

## Jobs and agents across the fleet

From the fleet view, `j` and `a` open the jobs and agents views for every
host at once: each host's jobs tagged with their host, and every host's
coding-agent sessions with a host column and the totals summed. `f` goes
back to the host's own view.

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

## Finding hosts on the network

The fleet view can also show daemons it finds on the local network, so a
new machine shows up without a `[hosts]` entry. Both sides opt in, and
both are off by default:

```toml
[discovery]
advertise = true    # daemon: answer "who runs bedside?" on the local network
browse = true       # TUI: the fleet view looks for daemons (or bedside --discover)
# name = "nas"      # the name advertised (default: the host name)
# token = "file:~/.config/bedside/keys/fleet"   # for found hosts without a key file
# keys = "~/.config/bedside/keys"               # a found host NAME's key file: keys/NAME
```

- **How.** DNS-SD over multicast DNS (`_bedside._tcp`, UDP port 5353 on
  224.0.0.251, IPv4 only), written into bedside with no extra crate. A
  daemon advertises only with `advertise = true` and a bound `[api]
  listen` address that is IPv4 and not loopback (`0.0.0.0` or the LAN
  address; `[::]` is passed over, as it may be IPv6 only; it starts once
  such a listener binds); it shares port 5353
  with the system's own responder (mDNSResponder on macOS, Avahi on
  Linux, the DNS client on Windows) and answers queries from the local
  link (a subnet of one of its interfaces), never sending anything
  unasked. Other tools see it too: `dns-sd -B _bedside._tcp` on
  macOS, `avahi-browse -r _bedside._tcp` on Linux.
- **What a daemon tells the network:** its name, the TCP API's port, the
  protocol version and whether it wants a token (`proto=3`, `auth=1`), and
  the address the asker reaches it at. Never a token, a version string,
  metrics or anything else.
- **Browsing** sends one query out of every IPv4 interface (again after a
  second) and reads answers for 2 s, at most 64 hosts; the fleet view does
  this when it opens and every 2 minutes while it is open. `bedside
  discover` does it once and prints what it found and what each is to
  this config (this machine, a `[hosts]` entry, or new), with the commands
  to add the new ones. Browsing itself opens no connection. A host found
  again at a new address or port is moved there.
- **In the fleet view** a found host is marked `found` and numbered after
  the `[hosts]` ones. One that is this machine, has the name or address
  of a `[hosts]` entry, or reports the name of a host already shown is
  left out. A found host connects like any other, with the usual
  authentication: its key file `keys/NAME` if there is one (NAME with
  anything but letters, digits, `.`, `_` and `-` written `_`), else
  `[discovery] token`; a daemon with `auth = off` gets no token. One that
  wants a token and has none is never connected, from the fleet or the
  host view: its card says "found, no token" and shows the command to run
  on it (`bedside token add <this machine>`) and where to save the line it
  prints; once saved, the next browse or open of the view connects it.

What it costs: with `advertise = true` the daemon keeps one more thread,
blocked on the UDP socket, waking every 5 s and for each multicast DNS
packet on the network (read and dropped unless it asks for bedside); it
answers at most 20 queries a second. On a LAN carrying about 45
multicast DNS packets a second, the thread used 0.28 s of CPU in 10
minutes on an M1 Pro Mac (0.05 % of a core) and 0.03 s on a Ryzen 3 PRO
Linux box, and the daemon about 0.05 MB more memory. Off, nothing runs and
nothing is bound. The code adds 65 KB to the binary.

What it exposes: anyone on the same network segment can learn that a
host runs bedside, on which port, and whether it wants a token, as
anyone could by scanning for the port. Routers do not forward multicast
DNS, so it stays on the local link; a Tailscale address is not
advertised to the tailnet (it carries no multicast). Advertising does
not open the API any further than `[api] listen` and `auth` already do:
leave it off on networks you do not trust.
