# Pulse

Pulse is a read-only Linux terminal tool for inspecting CPU, memory and I/O
pressure. Run it during a package upgrade or compilation to see when tasks
wait for resources. Compare the system view with a service's cgroup to narrow
down where the stalls occur.

Rust 1.100 or later, edition 2024. No external crates, daemon or configuration
file. Application code and tests are in `src/main.rs`.

## Build and run

From the project directory on Linux with Cargo and a linker installed, run

```bash
cargo test --locked
cargo build --release --locked
./target/release/pulse
./target/release/pulse --watch 2
```

Press Ctrl+C to stop watching. To install for your user, run
`cargo install --path . --locked` and ensure Cargo's bin directory is on PATH.

To try synthetic data without kernel support, run

```bash
./target/release/pulse --proc-root examples/pressure
```

The example shows 12.50% CPU some pressure and 31.00% I/O some pressure.
Static examples produce zero change after the first sample.

## Inspect a workload

```bash
pulse --cgroups
pulse --cgroup-root /sys/fs/cgroup/system.slice
pulse --cgroup /sys/fs/cgroup/system.slice/httpd.service --watch 2
```

Use a path that exists on your host. For a systemd unit, look up its path with
`systemctl show -p ControlGroup --value httpd.service` and prepend
`/sys/fs/cgroup` to the result. The tree scan includes its root and walks child
directories without following directory symlinks. Each sample rediscovers
groups. On large hosts, selecting one group reduces overhead. Parent and child
readings can overlap, so adding them can double-count stalls.

## Record a history

```bash
pulse --interval 5 --samples 12 --csv > pressure.csv
pulse --watch 2 --json > pressure.jsonl
pulse --warn 5 --critical 15 --samples 10
pulse --help
```

The first snapshot runs immediately. The interval is measured between scan
starts. An overrun starts the next scan immediately. A scan reads files
sequentially, so the timestamp marks the scan start. A fixed sample count
defaults to one second between snapshots. Intervals accept 0.01 to 86400 seconds.

Pulse flushes each snapshot to standard output. JSON Lines uses one JSON
object per reading. CSV writes a single header. Group records by sample,
scope, resource and kind. The unix_ms field is milliseconds since the Unix
epoch. Diagnostics go to stderr. Pulse keeps only the previous snapshot and
the current scan in memory. Redirect output to keep a history across runs.

## Interpret pressure

- **some** measures time when at least one task was stalled on the resource.
- **full** measures time when all non-idle tasks in the scope were stalled.
  Pulse omits system CPU full because Linux leaves it undefined. It preserves
  CPU full when present in cgroup data.
- **avg10, avg60, avg300** are kernel pressure percentages over 10, 60 and
  300 seconds. A high CPU some value means tasks waited for CPU time.
  CPU utilization is a different measurement.
- **total_us** is the cumulative stall counter in microseconds. **delta_us**
  is the difference from the preceding reading for the same path, resource
  and kind. A first observation or counter decrease yields a dash, JSON null
  or an empty CSV field. Reuse of a group path with a higher counter cannot
  be distinguished from an increase in the original group.
- **Status** uses avg10. Defaults are WARN at 10% and CRIT at 25%, inclusive.
  These are configurable display thresholds. Tune them to your workload.
  Each bar position represents approximately five percentage points.

## Availability and exit codes

The kernel must expose readable PSI files in /proc/pressure or per-resource
*.pressure files on cgroup v2. Check these paths on the host if a container
hides them. Pulse never changes kernel settings. Use trusted directories for
custom sources. Tree scans skip missing pressure files because groups can exit
and controllers can be absent. Single-scope scans report missing files.

| Code | Meaning |
| --- | --- |
| 0 | Scan completed, including any WARN or CRIT readings |
| 1 | No usable readings or output failure |
| 2 | Invalid arguments |
| 3 | Some readings succeeded and at least one scan error occurred |

## Development

Edit the thresholds and bar width near the top of the source. The parser,
filesystem scanner, output functions and sampling loop are separate. After
changes run `cargo fmt --check` and `cargo test --offline`.

[Linux PSI documentation](https://docs.kernel.org/accounting/psi.html)

Licensed under GPL-3.0-only. See LICENSE.
