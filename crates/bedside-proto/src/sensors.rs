//! Sensors (`n` → `N`, text): every temperature, fan, voltage, current and
//! power reading the host exposes, grouped, with battery details
//! (docs/PROTOCOL.md, "Sensors").
//!
//! The payload is header lines (`t=<unix seconds>`; unknown keys are
//! ignored), an empty line, then one row per reading: `group TAB label TAB
//! unit TAB value [TAB max]`. A row with an empty unit and a value that is
//! not a number is a text reading (a battery's state).
//!
//! The info's `sensors=1` ([`crate::info::Info::serves_sensors`]) says the
//! daemon answers `n`; the info names no sensors: their names, units and
//! limits come in the answer, as they are read when asked.
//!
//! ```
//! use bedside_proto::sensors::{self, Group, Unit, Value};
//!
//! let mut text = String::new();
//! sensors::write_header(&mut text, 1_800_000_000);
//! sensors::write_row(&mut text, "cpu", "k10temp Tctl", "C", Some(71.5), Some(95.0));
//! sensors::write_text(&mut text, "battery", "State", "charging");
//! let s = sensors::parse(text.as_bytes()).unwrap();
//! assert_eq!(s.t, Some(1_800_000_000));
//! let r = &s.readings[0];
//! assert_eq!((&r.group, r.label.as_str(), &r.unit, r.number(), r.max), (&Group::Cpu, "k10temp Tctl", &Unit::Celsius, Some(71.5), Some(95.0)));
//! assert_eq!(s.readings[1].value, Value::Text("charging".into()));
//! ```

use crate::codec::Corrupt;
use std::fmt::Write as _;

/// A reading's group. More may come: one this version does not know is
/// [`Group::Other`] with its name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Group {
    /// CPU temperatures and power
    Cpu,
    /// GPU temperatures, fans and power
    Gpu,
    /// NPU / neural accelerator temperatures and state
    Npu,
    /// the SoC (Apple Silicon, APUs, ARM SoCs)
    Soc,
    /// memory
    Memory,
    /// drives (NVMe, SATA)
    Drives,
    /// the battery
    Battery,
    /// fans
    Fans,
    /// the motherboard (Super I/O, EC)
    Board,
    /// power rails and alarms
    Power,
    /// readings of no other group (`other` on the wire)
    Misc,
    /// voltages
    Voltage,
    /// currents
    Current,
    /// a group this version does not know, as sent
    Other(String),
}

impl Group {
    /// The groups in the order a display shows them (unknown ones last).
    pub const ALL: [Group; 13] = [
        Group::Cpu,
        Group::Gpu,
        Group::Npu,
        Group::Soc,
        Group::Memory,
        Group::Drives,
        Group::Battery,
        Group::Fans,
        Group::Board,
        Group::Power,
        Group::Misc,
        Group::Voltage,
        Group::Current,
    ];

    /// The group of a wire name.
    pub fn from_name(s: &str) -> Group {
        match s {
            "cpu" => Group::Cpu,
            "gpu" => Group::Gpu,
            "npu" => Group::Npu,
            "soc" => Group::Soc,
            "memory" => Group::Memory,
            "drives" => Group::Drives,
            "battery" => Group::Battery,
            "fans" => Group::Fans,
            "board" => Group::Board,
            "power" => Group::Power,
            "other" => Group::Misc,
            "voltage" => Group::Voltage,
            "current" => Group::Current,
            _ => Group::Other(s.to_string()),
        }
    }

    /// The name on the wire.
    pub fn name(&self) -> &str {
        match self {
            Group::Cpu => "cpu",
            Group::Gpu => "gpu",
            Group::Npu => "npu",
            Group::Soc => "soc",
            Group::Memory => "memory",
            Group::Drives => "drives",
            Group::Battery => "battery",
            Group::Fans => "fans",
            Group::Board => "board",
            Group::Power => "power",
            Group::Misc => "other",
            Group::Voltage => "voltage",
            Group::Current => "current",
            Group::Other(s) => s,
        }
    }

    /// Its place in [`Group::ALL`]; unknown groups after them all.
    pub fn rank(&self) -> usize {
        Group::ALL.iter().position(|g| g == self).unwrap_or(Group::ALL.len())
    }
}

/// A reading's unit. More may come: one this version does not know is
/// [`Unit::Other`] with its name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Unit {
    /// none: a count, or a text reading (empty on the wire)
    None,
    /// degrees Celsius (`C`)
    Celsius,
    /// fan speed (`rpm`)
    Rpm,
    /// volts (`V`)
    Volts,
    /// amperes (`A`)
    Amps,
    /// watts (`W`)
    Watts,
    /// percent (`%`)
    Percent,
    /// milliampere-hours (`mAh`)
    MilliampHours,
    /// watt-hours (`Wh`)
    WattHours,
    /// minutes (`min`)
    Minutes,
    /// charge cycles (`cycles`)
    Cycles,
    /// hours (`h`)
    Hours,
    /// seconds since an alarm was last seen, 0 while it is on (`ago`)
    SecondsAgo,
    /// a unit this version does not know, as sent
    Other(String),
}

impl Unit {
    /// The unit of a wire name.
    pub fn from_name(s: &str) -> Unit {
        match s {
            "" => Unit::None,
            "C" => Unit::Celsius,
            "rpm" => Unit::Rpm,
            "V" => Unit::Volts,
            "A" => Unit::Amps,
            "W" => Unit::Watts,
            "%" => Unit::Percent,
            "mAh" => Unit::MilliampHours,
            "Wh" => Unit::WattHours,
            "min" => Unit::Minutes,
            "cycles" => Unit::Cycles,
            "h" => Unit::Hours,
            "ago" => Unit::SecondsAgo,
            _ => Unit::Other(s.to_string()),
        }
    }

    /// The name on the wire.
    pub fn name(&self) -> &str {
        match self {
            Unit::None => "",
            Unit::Celsius => "C",
            Unit::Rpm => "rpm",
            Unit::Volts => "V",
            Unit::Amps => "A",
            Unit::Watts => "W",
            Unit::Percent => "%",
            Unit::MilliampHours => "mAh",
            Unit::WattHours => "Wh",
            Unit::Minutes => "min",
            Unit::Cycles => "cycles",
            Unit::Hours => "h",
            Unit::SecondsAgo => "ago",
            Unit::Other(s) => s,
        }
    }
}

/// A reading's value: a number, or a text (a battery's state, an alarm
/// never seen).
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// a finite number, in the reading's unit
    Number(f64),
    /// a text
    Text(String),
}

/// One row of an `N` answer. Later versions may add fields: build one with
/// [`Reading::new`] and its `with_*` methods.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Reading {
    /// its group
    pub group: Group,
    /// its name on the host: a chip and its label on Linux (`k10temp
    /// Tctl`), the raw SMC key on macOS (`Tp09`), a battery's field
    pub label: String,
    /// its unit
    pub unit: Unit,
    /// its value
    pub value: Value,
    /// the meter's upper bound when the host gives one: a critical
    /// temperature (Linux hwmon `crit`), a fan's maximum, a battery's
    /// design capacity or cycles, 100 for percentages. macOS temperatures
    /// have none: the SMC publishes no limit for them.
    pub max: Option<f64>,
}

impl Reading {
    /// A reading without a maximum.
    pub fn new(group: Group, label: impl Into<String>, unit: Unit, value: Value) -> Reading {
        Reading { group, label: label.into(), unit, value, max: None }
    }

    /// The value when it is a number.
    pub fn number(&self) -> Option<f64> {
        match self.value {
            Value::Number(v) => Some(v),
            Value::Text(_) => None,
        }
    }

    /// The value when it is a text.
    pub fn text(&self) -> Option<&str> {
        match &self.value {
            Value::Text(s) => Some(s),
            Value::Number(_) => None,
        }
    }

    /// The value as a share of [`Reading::max`] (0 to 1, not clamped),
    /// when both are known.
    pub fn fraction(&self) -> Option<f64> {
        let m = self.max.filter(|m| *m > 0.0)?;
        Some(self.number()? / m)
    }
}

/// A parsed `N` payload ([`parse`]). Later versions may add fields.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Sensors {
    /// when the readings were taken, Unix seconds (the `t` header; None
    /// when it is missing)
    pub t: Option<i64>,
    /// the readings, in the daemon's order
    pub readings: Vec<Reading>,
    /// rows that did not read (fewer than four columns), skipped
    pub skipped: usize,
    /// rows were left unread past the bound of
    /// [`parse_at_most`] (never set by [`parse`])
    pub truncated: bool,
}

with_fields!(Reading { with_group => group = Group, with_label => label: String, with_unit => unit = Unit, with_value => value = Value } opt { with_max => max = f64 });
with_fields!(Sensors { with_readings => readings: Vec<Reading>, with_skipped => skipped = usize, with_truncated => truncated = bool } opt { with_t => t = i64 });

impl Sensors {
    /// The readings sorted for display: by group in [`Group::ALL`] order
    /// (unknown groups last, by name), keeping the daemon's order within a
    /// group.
    pub fn sort_by_group(&mut self) {
        self.readings.sort_by(|a, b| {
            let (ra, rb) = (a.group.rank(), b.group.rank());
            ra.cmp(&rb).then_with(|| if ra == Group::ALL.len() { a.group.name().cmp(b.group.name()) } else { std::cmp::Ordering::Equal })
        });
    }
}

use crate::write_tsv_field as field;

fn fmt_val(out: &mut String, unit: &str, v: f64) {
    let _ = match unit {
        "V" | "A" => write!(out, "{v:.3}"),
        "W" | "C" => write!(out, "{v:.2}"),
        _ => write!(out, "{v:.0}"),
    };
}

/// Start an `N` payload: `t=<unix seconds>` and the empty line.
pub fn write_header(out: &mut String, t: i64) {
    let _ = write!(out, "t={t}\n\n");
}

/// Append a numeric row: `group TAB label TAB unit TAB value [TAB max]`.
/// Nothing for a value that is None or not finite; the max only when it
/// is finite and above 0.
pub fn write_row(out: &mut String, group: &str, label: &str, unit: &str, value: Option<f64>, max: Option<f64>) {
    let Some(v) = value.filter(|v| v.is_finite()) else { return };
    field(out, group);
    out.push('\t');
    field(out, label);
    out.push('\t');
    field(out, unit);
    out.push('\t');
    fmt_val(out, unit, v);
    if let Some(m) = max.filter(|m| m.is_finite() && *m > 0.0) {
        // only a bound that is still above 0 once rounded, so that what
        // is written reads back to the same
        let at = out.len();
        out.push('\t');
        fmt_val(out, unit, m);
        if out[at + 1..].parse::<f64>().is_ok_and(|m| m <= 0.0) {
            out.truncate(at);
        }
    }
    out.push('\n');
}

/// Append a text row (empty unit): `battery TAB State TAB TAB charging`.
pub fn write_text(out: &mut String, group: &str, label: &str, text: &str) {
    text_row(out, group, label, "", text);
}

fn text_row(out: &mut String, group: &str, label: &str, unit: &str, text: &str) {
    for f in [group, label, unit] {
        field(out, f);
        out.push('\t');
    }
    field(out, text);
    out.push('\n');
}

/// Append `r` as a row ([`write_row`], or a text row with its unit).
pub fn write_reading(out: &mut String, r: &Reading) {
    match &r.value {
        Value::Number(v) => write_row(out, r.group.name(), &r.label, r.unit.name(), Some(*v), r.max),
        Value::Text(t) => text_row(out, r.group.name(), &r.label, r.unit.name(), t),
    }
}

/// Write `s` as an `N` payload (a `t` of None as 0).
pub fn write(out: &mut String, s: &Sensors) {
    write_header(out, s.t.unwrap_or(0));
    for r in &s.readings {
        write_reading(out, r);
    }
}

/// Parse an `N` payload. Err ([`Corrupt`]) only for text that is not
/// UTF-8; a row of fewer than four columns is skipped (and counted in
/// [`Sensors::skipped`]), a `max` that is not a number is None, and a
/// value that is not a finite number is a [`Value::Text`].
pub fn parse(payload: &[u8]) -> Result<Sensors, Corrupt> {
    parse_at_most(payload, usize::MAX)
}

/// [`parse`], reading at most `max` readings: the rows after them are
/// not read (a display that shows a bounded number of them need not hold
/// a large answer's every row), and [`Sensors::truncated`] says there
/// were some.
pub fn parse_at_most(payload: &[u8], max: usize) -> Result<Sensors, Corrupt> {
    let text = std::str::from_utf8(payload).map_err(|_| Corrupt)?;
    let mut out = Sensors::default();
    let mut lines = text.split('\n');
    for line in lines.by_ref() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            break;
        }
        if let Some(t) = line.strip_prefix("t=") {
            out.t = t.trim().parse().ok();
        }
    }
    while let Some(line) = lines.next() {
        if out.readings.len() >= max {
            // more rows: any line that is not blank
            out.truncated = std::iter::once(line).chain(lines).any(|l| !l.trim_end_matches('\r').is_empty());
            break;
        }
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let mut f = line.split('\t');
        let (Some(group), Some(label), Some(unit), Some(v)) = (f.next(), f.next(), f.next(), f.next()) else {
            out.skipped += 1;
            continue;
        };
        let value = match v.parse::<f64>().ok().filter(|x| x.is_finite()) {
            Some(n) => Value::Number(n),
            None => Value::Text(v.to_string()),
        };
        let mut r = Reading::new(Group::from_name(group), label, Unit::from_name(unit), value);
        r.max = f.next().and_then(|m| m.parse::<f64>().ok()).filter(|m| m.is_finite());
        out.readings.push(r);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn n_payload_round_trip() {
        let mut b = String::from("t=1800000000\nfuture=1\n\n");
        write_row(&mut b, "cpu", "k10temp Tctl", "C", Some(70.875), Some(95.0));
        write_row(&mut b, "fans", "nct6798 fan2\twith tab", "rpm", Some(1203.0), None);
        write_row(&mut b, "voltage", "in0", "V", None, None); // missing: no row
        write_row(&mut b, "voltage", "in1", "V", Some(f64::NAN), None); // not finite: no row
        write_text(&mut b, "battery", "State", "charging");
        b += "gpu\tg0\tW\t-\nbad line\nnewgroup\tx\tlux\t5\tnope\n";
        let s = parse(b.as_bytes()).unwrap();
        assert_eq!((s.t, s.readings.len(), s.skipped), (Some(1_800_000_000), 5, 1));
        let r = &s.readings;
        assert_eq!((&r[0].group, r[0].label.as_str(), &r[0].unit), (&Group::Cpu, "k10temp Tctl", &Unit::Celsius));
        assert!((r[0].number().unwrap() - 70.88).abs() < 0.001);
        assert_eq!(r[0].max, Some(95.0));
        assert!((r[0].fraction().unwrap() - 70.88 / 95.0).abs() < 0.001);
        assert_eq!((r[1].label.as_str(), r[1].number(), r[1].max), ("nct6798 fan2 with tab", Some(1203.0), None));
        assert_eq!((r[2].text(), &r[2].unit), (Some("charging"), &Unit::None));
        assert_eq!(r[3].value, Value::Text("-".into()));
        assert_eq!((&r[4].group, &r[4].unit, r[4].max), (&Group::Other("newgroup".into()), &Unit::Other("lux".into()), None));
        assert_eq!(parse(b"\xff"), Err(Corrupt));
        assert_eq!(parse_at_most(b.as_bytes(), 2).unwrap().readings, s.readings[..2]);
        // a bound that rounds to 0 is left out at once: written twice, the same
        let tiny = parse(b"t=1\n\ncpu\tx\tC\t1\t0.001\n").unwrap();
        let mut w1 = String::new();
        write(&mut w1, &tiny);
        let mut w2 = String::new();
        write(&mut w2, &parse(w1.as_bytes()).unwrap());
        assert_eq!((w1.as_str(), w2.as_str()), ("t=1\n\ncpu\tx\tC\t1.00\n", "t=1\n\ncpu\tx\tC\t1.00\n"));
        assert_eq!(parse(b"").unwrap(), Sensors::default());
        // written back, the same
        let mut again = String::new();
        write(&mut again, &s);
        let s2 = parse(again.as_bytes()).unwrap();
        assert_eq!((s2.t, s2.readings), (s.t, s.readings));
        // CRLF line endings in header and rows
        let crlf = parse(b"t=42\r\n\r\ncpu\tCore 0\tC\t55.00\t100.00\r\n").unwrap();
        assert_eq!((crlf.t, crlf.readings.len(), crlf.skipped), (Some(42), 1, 0));
        assert_eq!((crlf.readings[0].label.as_str(), crlf.readings[0].number(), crlf.readings[0].max), ("Core 0", Some(55.0), Some(100.0)));
    }

    #[test]
    fn names_round_trip_and_groups_sort() {
        for g in Group::ALL {
            assert_eq!(Group::from_name(g.name()), g);
        }
        for u in ["", "C", "rpm", "V", "A", "W", "%", "mAh", "Wh", "min", "cycles", "ago", "lux"] {
            assert_eq!(Unit::from_name(u).name(), u);
        }
        assert!(Group::Cpu.rank() < Group::Fans.rank() && Group::Other("bogus".into()).rank() == Group::ALL.len());
        let mut s = Sensors::default();
        for g in ["zz", "fans", "aa", "cpu", "fans"] {
            s.readings.push(Reading::new(Group::from_name(g), g, Unit::None, Value::Number(1.0)));
        }
        s.sort_by_group();
        let order: Vec<&str> = s.readings.iter().map(|r| r.group.name()).collect();
        assert_eq!(order, ["cpu", "fans", "fans", "aa", "zz"]);
    }
}
