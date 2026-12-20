// SPDX-License-Identifier: GPL-3.0-only
//! Pulse reads Linux PSI files without modifying kernel or cgroup settings.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RESOURCES: [&str; 3] = ["cpu", "memory", "io"];
const DEFAULT_WARNING: f64 = 10.0;
const DEFAULT_CRITICAL: f64 = 25.0;
const BAR_WIDTH: usize = 20;

const HELP: &str = "Pulse 1.0.0 — Linux pressure stall inspector
Usage: pulse [OPTIONS]

Sources (choose one)
  --proc-root DIR     System PSI directory (default /proc/pressure)
  --cgroups           Inspect the entire /sys/fs/cgroup tree
  --cgroup DIR        Inspect one cgroup v2 directory
  --cgroup-root DIR   Inspect a cgroup v2 subtree including its root

Sampling
  --watch SEC         Repeat until interrupted, or until --samples is reached
  --interval SEC      Seconds between samples (default 1 with --samples)
  --samples N         Number of snapshots (default 1, continuous with --watch)
  --warn PCT          Warning when avg10 reaches this percentage (default 10)
  --critical PCT      Critical when avg10 reaches this percentage (default 25)

Output
  --json              JSON Lines, one object per reading
  --csv               CSV with a single header
  -h, --help          Display this help
  -V, --version       Display version";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Format {
    Table,
    Json,
    Csv,
}

#[derive(Debug)]
enum Source {
    System(PathBuf),
    Group(PathBuf),
    Tree(PathBuf),
}

#[derive(Debug)]
struct Options {
    source: Source,
    format: Format,
    interval: Duration,
    samples: Option<u64>,
    warn: f64,
    critical: f64,
}

fn number<T: std::str::FromStr>(value: &str, name: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("invalid {name}: {value:?}"))
}

fn percentage(value: &str, name: &str) -> Result<f64, String> {
    let n = number(value, name)?;
    if !(0.0..=100.0).contains(&n) {
        return Err(format!("{name} must be between 0 and 100"));
    }
    Ok(n)
}

fn set_once<T>(slot: &mut Option<T>, value: T, name: &str) -> Result<(), String> {
    if slot.replace(value).is_some() {
        return Err(format!("choose only one {name}"));
    }
    Ok(())
}

fn parse_options(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut source = None;
    let mut format = None;
    let mut interval = None;
    let mut watch = false;
    let mut samples = None;
    let mut warn = DEFAULT_WARNING;
    let mut critical = DEFAULT_CRITICAL;

    while let Some(flag) = args.next() {
        let mut next = || {
            args.next()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match flag.as_str() {
            "--proc-root" => set_once(&mut source, Source::System(next()?.into()), "source")?,
            "--cgroup" => set_once(&mut source, Source::Group(next()?.into()), "source")?,
            "--cgroups" => set_once(&mut source, Source::Tree("/sys/fs/cgroup".into()), "source")?,
            "--cgroup-root" => set_once(&mut source, Source::Tree(next()?.into()), "source")?,
            "--json" => set_once(&mut format, Format::Json, "output format")?,
            "--csv" => set_once(&mut format, Format::Csv, "output format")?,
            "--warn" => warn = percentage(&next()?, &flag)?,
            "--critical" => critical = percentage(&next()?, &flag)?,
            "--samples" => {
                let count = number(&next()?, &flag)?;
                if count == 0 {
                    return Err("--samples must be positive".into());
                }
                set_once(&mut samples, count, "sample count")?;
            }
            "--watch" | "--interval" => {
                watch = flag == "--watch";
                let seconds: f64 = number(&next()?, &flag)?;
                if !(0.01..=86400.0).contains(&seconds) {
                    return Err("interval must be 0.01 to 86400 seconds".into());
                }
                set_once(&mut interval, Duration::from_secs_f64(seconds), "interval")?;
            }
            _ => return Err(format!("unknown option {flag:?}")),
        }
    }
    if warn >= critical {
        return Err("--warn must be below --critical".into());
    }
    if interval.is_some() && !watch && samples.is_none() {
        return Err("use --interval with --samples, or use --watch for continuous sampling".into());
    }
    if !watch && samples.is_none() {
        samples = Some(1);
    }
    Ok(Options {
        source: source.unwrap_or_else(|| Source::System("/proc/pressure".into())),
        format: format.unwrap_or(Format::Table),
        interval: interval.unwrap_or(Duration::from_secs(1)),
        samples,
        warn,
        critical,
    })
}

// Kernel fields are identified by name. Ignore future key=value extensions.
#[derive(Debug, Clone, Copy)]
struct Pressure {
    avg10: f64,
    avg60: f64,
    avg300: f64,
    total_us: u64,
}

fn parse_psi(input: &str) -> Result<Vec<(&str, Pressure)>, String> {
    let mut result = Vec::new();
    for line in input.lines() {
        let mut words = line.split_whitespace();
        let Some(kind) = words.next() else { continue };
        if !matches!(kind, "some" | "full") {
            continue;
        }
        if result.iter().any(|(name, _)| *name == kind) {
            return Err(format!("duplicate {kind} line"));
        }
        let mut fields = BTreeMap::new();
        for word in words {
            let (key, value) = word
                .split_once('=')
                .ok_or_else(|| format!("bad field {word:?}"))?;
            if fields.insert(key, value).is_some() {
                return Err(format!("duplicate {key}"));
            }
        }
        let field = |key: &str| {
            fields
                .get(key)
                .copied()
                .ok_or_else(|| format!("missing {kind}.{key}"))
        };
        let pressure = Pressure {
            avg10: percentage(field("avg10")?, "avg10")?,
            avg60: percentage(field("avg60")?, "avg60")?,
            avg300: percentage(field("avg300")?, "avg300")?,
            total_us: number(field("total")?, "total")?,
        };
        result.push((kind, pressure));
    }
    if !result.iter().any(|(kind, _)| *kind == "some") {
        return Err("missing some line".into());
    }
    Ok(result)
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct Key {
    scope: String,
    resource: &'static str,
    kind: String,
}

type Snapshot = BTreeMap<Key, Pressure>;

#[derive(Default)]
struct Scan {
    readings: Snapshot,
    errors: usize,
}

impl Scan {
    fn issue(&mut self, path: &Path, reason: impl std::fmt::Display) {
        eprintln!("pulse: {path:?}: {reason}");
        self.errors += 1;
    }

    fn read_scope(&mut self, dir: &Path, system: bool, tree: bool) {
        let scope = if system {
            "system".to_owned()
        } else {
            dir.to_string_lossy().into_owned()
        };
        for resource in RESOURCES {
            let path = if system {
                dir.join(resource)
            } else {
                dir.join(format!("{resource}.pressure"))
            };
            let text = match fs::read_to_string(&path) {
                Ok(data) => data,
                // A controller can be absent, or a workload can exit mid-scan.
                Err(e) if tree && e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    self.issue(&path, e);
                    continue;
                }
            };
            match parse_psi(&text) {
                Err(e) => self.issue(&path, e),
                Ok(rows) => {
                    for (kind, pressure) in rows {
                        // Linux defines CPU full for cgroups only.
                        if system && resource == "cpu" && kind == "full" {
                            continue;
                        }
                        let key = Key {
                            scope: scope.clone(),
                            resource,
                            kind: kind.into(),
                        };
                        self.readings.insert(key, pressure);
                    }
                }
            }
        }
    }

    fn read_tree(&mut self, root: &Path) {
        let mut pending = vec![root.to_owned()];
        while let Some(dir) = pending.pop() {
            self.read_scope(&dir, false, true);
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) => {
                    self.issue(&dir, e);
                    continue;
                }
            };
            for entry in entries {
                match entry {
                    Ok(item) => match item.file_type() {
                        Ok(t) if t.is_dir() => pending.push(item.path()),
                        Ok(_) => {}
                        Err(e) => self.issue(&item.path(), e),
                    },
                    Err(e) => self.issue(&dir, e),
                }
            }
        }
    }

    fn collect(source: &Source) -> Self {
        let mut scan = Self::default();
        match source {
            Source::System(path) => scan.read_scope(path, true, false),
            Source::Group(path) => scan.read_scope(path, false, false),
            Source::Tree(path) => scan.read_tree(path),
        }
        scan
    }
}

fn severity(avg10: f64, options: &Options) -> &'static str {
    if avg10 >= options.critical {
        "CRIT"
    } else if avg10 >= options.warn {
        "WARN"
    } else {
        "OK"
    }
}

fn bar(value: f64) -> String {
    let filled = (value * BAR_WIDTH as f64 / 100.0).round() as usize;
    format!("{}{}", "#".repeat(filled), ".".repeat(BAR_WIDTH - filled))
}

fn json_string(value: &str) -> String {
    let mut s = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            c if c.is_control() => s.push_str(&format!("\\u{:04x}", c as u32)),
            _ => s.push(c),
        }
    }
    s.push('"');
    s
}

fn csv_string(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

fn delta(current: u64, previous: Option<&Pressure>) -> Option<u64> {
    current.checked_sub(previous?.total_us)
}

fn print_snapshot(
    out: &mut impl Write,
    options: &Options,
    sample: u64,
    time_ms: u128,
    current: &Snapshot,
    previous: &Snapshot,
) -> io::Result<()> {
    if options.format == Format::Table {
        writeln!(
            out,
            "Pulse   sample {sample}   Unix ms {time_ms}   WARN {}%   CRIT {}%",
            options.warn, options.critical
        )?;
    }
    if options.format == Format::Csv && sample == 1 {
        writeln!(
            out,
            "sample,unix_ms,scope,resource,kind,avg10,avg60,avg300,total_us,delta_us,status"
        )?;
    }
    let mut last_scope = None;
    for (key, p) in current {
        let Key {
            scope,
            resource,
            kind,
        } = key;
        let Pressure {
            avg10,
            avg60,
            avg300,
            total_us,
        } = p;
        let change = delta(*total_us, previous.get(key));
        let status = severity(*avg10, options);
        match options.format {
            Format::Table => {
                if last_scope != Some(scope) {
                    writeln!(out, "\n[{}]", scope.escape_debug())?;
                    writeln!(
                        out,
                        "Resource Mode    10s %   60s %  300s %        Total us     Delta us  State  10s pressure"
                    )?;
                    last_scope = Some(scope);
                }
                let difference = change.map_or_else(|| "-".into(), |d| d.to_string());
                writeln!(
                    out,
                    "{resource:<8} {kind:<5} {avg10:7.2} {avg60:7.2} {avg300:7.2} {total_us:15} {difference:>12}  {status:<5}  {}",
                    bar(*avg10)
                )?;
            }
            Format::Csv => {
                let difference = change.map_or_else(String::new, |d| d.to_string());
                writeln!(
                    out,
                    "{sample},{time_ms},{},{resource},{kind},{avg10},{avg60},{avg300},{total_us},{difference},{status}",
                    csv_string(scope)
                )?;
            }
            Format::Json => {
                let difference = change.map_or_else(|| "null".into(), |d| d.to_string());
                let name = json_string(scope);
                writeln!(
                    out,
                    r#"{{"sample":{sample},"unix_ms":{time_ms},"scope":{name},"resource":"{resource}","kind":"{kind}","avg10":{avg10},"avg60":{avg60},"avg300":{avg300},"total_us":{total_us},"delta_us":{difference},"status":"{status}"}}"#
                )?;
            }
        }
    }
    if options.format == Format::Table {
        writeln!(out)?;
    }
    out.flush()
}

fn run(options: &Options) -> io::Result<ExitCode> {
    let mut previous = Snapshot::new();
    let mut partial = false;
    let mut out = io::BufWriter::new(io::stdout().lock());
    for sample in 1u64.. {
        let start = Instant::now();
        let time_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let scan = Scan::collect(&options.source);
        if scan.readings.is_empty() {
            eprintln!(
                "pulse: no usable readings for {:?}. Check PSI availability, paths and read permissions.",
                options.source
            );
            return Ok(ExitCode::FAILURE);
        }
        partial |= scan.errors > 0;
        print_snapshot(
            &mut out,
            options,
            sample,
            time_ms,
            &scan.readings,
            &previous,
        )?;
        previous = scan.readings;
        if options.samples == Some(sample) {
            break;
        }
        thread::sleep(options.interval.saturating_sub(start.elapsed()));
    }
    Ok(if partial {
        ExitCode::from(3)
    } else {
        ExitCode::SUCCESS
    })
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("pulse {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let options = match parse_options(args.into_iter()) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("pulse: {e}\nTry pulse --help");
            return ExitCode::from(2);
        }
    };
    match run(&options) {
        Ok(code) => code,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pulse: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOME: &str = "some avg10=12.50 avg60=4.00 avg300=0.25 total=1234567";
    fn options(args: &str) -> Result<Options, String> {
        parse_options(args.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn reads_both_kinds() {
        let text = format!("{SOME}\nfull total=5 avg300=0 avg60=1 avg10=2 future=9");
        let rows = parse_psi(&text).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1.avg10, 12.5);
        assert_eq!(rows[1].1.total_us, 5);
    }

    #[test]
    fn accepts_some_only() {
        assert_eq!(parse_psi(SOME).unwrap()[0].1.total_us, 1234567);
    }

    #[test]
    fn rejects_incomplete_and_duplicate_input() {
        for data in [
            "",
            "some avg10=2",
            &format!("{SOME} total=1"),
            &format!("{SOME}\n{SOME}"),
        ] {
            assert!(parse_psi(data).is_err());
        }
    }

    #[test]
    fn rejects_invalid_metrics() {
        for bad in ["-1", "101", "NaN", "inf", "oops"] {
            assert!(parse_psi(&SOME.replace("12.50", bad)).is_err());
        }
        assert!(parse_psi(&SOME.replace("1234567", "-4")).is_err());
    }

    #[test]
    fn handles_counter_resets() {
        let p = parse_psi(SOME).unwrap()[0].1;
        assert_eq!(delta(1234568, Some(&p)), Some(1));
        assert_eq!(delta(0, Some(&p)), None);
        assert_eq!(delta(0, None), None);
    }

    #[test]
    fn inclusive_thresholds() {
        let o = options("--warn 3 --critical 8").unwrap();
        assert_eq!(severity(2.99, &o), "OK");
        assert_eq!(severity(3.0, &o), "WARN");
        assert_eq!(severity(8.0, &o), "CRIT");
    }

    #[test]
    fn sampling_modes() {
        assert_eq!(options("").unwrap().samples, Some(1));
        assert_eq!(options("--watch 2").unwrap().samples, None);
        assert_eq!(
            options("--interval 5 --samples 12").unwrap().samples,
            Some(12)
        );
        assert_eq!(
            options("--watch 0.1 --samples 2").unwrap().interval,
            Duration::from_millis(100)
        );
    }

    #[test]
    fn invalid_options() {
        for args in [
            "--samples 0",
            "--interval 1",
            "--watch NaN",
            "--watch 0",
            "--json --csv",
            "--warn 50 --critical 10",
            "--cgroups --cgroup /tmp",
            "--critical",
            "--unknown",
        ] {
            assert!(options(args).is_err(), "{args}");
        }
    }

    #[test]
    fn escapes_fields() {
        assert_eq!(json_string("a\"b\nc"), r#""a\"b\u000ac""#);
        assert_eq!(csv_string("a,\"b"), r#""a,""b""#);
    }

    #[test]
    fn bar_scale() {
        assert_eq!(bar(0.0), ".".repeat(BAR_WIDTH));
        assert_eq!(bar(100.0), "#".repeat(BAR_WIDTH));
    }

    #[test]
    fn system_snapshot_omits_cpu_full() {
        let scan = Scan::collect(&Source::System("examples/pressure".into()));
        assert_eq!(scan.errors, 0);
        assert_eq!(scan.readings.len(), 5);
        assert!(
            !scan
                .readings
                .keys()
                .any(|k| k.resource == "cpu" && k.kind == "full")
        );
    }

    #[test]
    fn repeated_csv_uses_one_header() {
        let scan = Scan::collect(&Source::System("examples/pressure".into()));
        let mut output = Vec::new();
        let o = options("--csv").unwrap();
        for n in 1..=2 {
            print_snapshot(&mut output, &o, n, 100, &scan.readings, &scan.readings).unwrap();
        }
        let text = String::from_utf8(output).unwrap();
        assert_eq!(text.lines().count(), 11);
        assert_eq!(text.matches("unix_ms").count(), 1);
    }

    #[test]
    fn cgroup_tree_includes_nested_cpu_full() {
        let root = env::temp_dir().join(format!(
            "pulse-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let child = root.join("example.service");
        fs::create_dir(&child).unwrap();
        for resource in RESOURCES {
            fs::copy(
                Path::new("examples/pressure").join(resource),
                child.join(format!("{resource}.pressure")),
            )
            .unwrap();
        }
        let tree = Scan::collect(&Source::Tree(root.clone()));
        let group = Scan::collect(&Source::Group(child));
        fs::remove_dir_all(root).unwrap();
        assert_eq!(group.errors + tree.errors, 0);
        assert_eq!(tree.readings.len(), 6);
        assert!(tree.readings.keys().eq(group.readings.keys()));
    }
}
