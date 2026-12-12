# Jobs

bedside tracks [agent-coord](https://github.com/theontho/skill-dump) jobs
and compares what each job reserved with what it used. On Linux it reads
each job's cgroup: CPU, memory, IO, pressure, GPU memory and utilization
(NVIDIA through NVML; AMD, Intel and other DRM drivers through the
processes' DRM fdinfo), and apportioned energy. On macOS, which has no
cgroups, it walks each lease's process tree: CPU, memory (phys_footprint),
disk IO, measured energy and Apple GPU busy time; pressure and VRAM are not
available there ("n/a"), and the disk IO and energy of
children that exit between 2 s samples are undercounted (details in [FORMAT.md](FORMAT.md#job-files-jobs)).
agent-coord is optional: without it (no `state.json` in `agent_coord_dir`)
everything else works, the jobs view says "agent-coord not found on this
host" and `bedside jobs` lists nothing. `jobs = false` in the config turns job
tracking off; the jobs view and `bedside jobs` then say so.

Jobs are measured on Linux and macOS. The `jobs` Cargo feature builds this
in (docs/FEATURES.md).

## The jobs view

`j` in the TUI lists each job of the last 24 hours.
`d` switches to totals by label over 7 or 30 days or the last `D` days,
typed in (saved as `job_days` in `[btop]`): jobs, wall time, core-hours
used and reserved, p95 cores, peak memory, GPU hours and VRAM peak, energy
and cost. In the fleet view, `j` shows every host's jobs, tagged with
their host, and the fleet's period view (`e`) has each host's jobs and
their energy.

## `bedside jobs`

```sh
bedside jobs --since 7d                  # totals by label
bedside jobs --since 7d --by as          # by the agent that asked for them
bedside jobs --by repo --json
```

Each row has the jobs, wall time, core-hours used against reserved, p95
cores, peak memory against the reservation, VRAM peak, GPU hours, energy
and cost; running jobs are marked. Use it to size agent-coord's `--cores`
and `--mem`.

## Kept

Per-job series and summaries are kept in `jobs/` in the data directory for
`[retention] jobs` (180 days) and within `[budget] jobs`. An agent-coord
job that ends can fire an alert (`jobs.done`, `jobs.gpu.done`,
docs/ALERTS.md).
