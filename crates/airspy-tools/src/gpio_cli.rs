//! Shared engine for the `airspy_gpio` and `airspy_gpiodir` binaries,
//! ported from `airspy-tools/src/airspy_gpio.c` and
//! `airspy_gpiodir.c` (near-identical twins): C-semantics `parse_u8`,
//! the port/pin tables, and the order-sensitive option replay of the
//! C getopt loops. Both tools share the read order and diagnostics.
//! The binaries supply the device operations and output sink.

use crate::output::OperationError;
use libairspy_rs::commands::{GpioPin, GpioPort};
use std::io::{self, Write};

mod dump;
pub use dump::{dump_directions, dump_levels, dump_scope};

/// `PORT_NUM_MIN` in `airspy_gpio.c` / `airspy_gpiodir.c`.
pub const PORT_NUM_MIN: u8 = 0;
/// `PORT_NUM_MAX` in `airspy_gpio.c` / `airspy_gpiodir.c`.
pub const PORT_NUM_MAX: u8 = 7;
/// `PIN_NUM_MIN` in `airspy_gpio.c` / `airspy_gpiodir.c`.
pub const PIN_NUM_MIN: u8 = 0;
/// `PIN_NUM_MAX` in `airspy_gpio.c` / `airspy_gpiodir.c`.
pub const PIN_NUM_MAX: u8 = 31;

/// The ports in C iteration order (`GPIO_PORT0..GPIO_PORT7`, the
/// `dump_ports` loop in `airspy_gpio.c` / `airspy_gpiodir.c`); index
/// = port number, length = `PORT_NUM_MAX + 1`.
pub const GPIO_PORTS: [GpioPort; PORT_NUM_MAX as usize + 1] = [
    GpioPort::Port0,
    GpioPort::Port1,
    GpioPort::Port2,
    GpioPort::Port3,
    GpioPort::Port4,
    GpioPort::Port5,
    GpioPort::Port6,
    GpioPort::Port7,
];

/// The pins in C iteration order (`GPIO_PIN0..GPIO_PIN31`, the
/// `dump_port` loop in `airspy_gpio.c` / `airspy_gpiodir.c`); index =
/// pin number, length = `PIN_NUM_MAX + 1`.
pub const GPIO_PINS: [GpioPin; PIN_NUM_MAX as usize + 1] = [
    GpioPin::Pin0,
    GpioPin::Pin1,
    GpioPin::Pin2,
    GpioPin::Pin3,
    GpioPin::Pin4,
    GpioPin::Pin5,
    GpioPin::Pin6,
    GpioPin::Pin7,
    GpioPin::Pin8,
    GpioPin::Pin9,
    GpioPin::Pin10,
    GpioPin::Pin11,
    GpioPin::Pin12,
    GpioPin::Pin13,
    GpioPin::Pin14,
    GpioPin::Pin15,
    GpioPin::Pin16,
    GpioPin::Pin17,
    GpioPin::Pin18,
    GpioPin::Pin19,
    GpioPin::Pin20,
    GpioPin::Pin21,
    GpioPin::Pin22,
    GpioPin::Pin23,
    GpioPin::Pin24,
    GpioPin::Pin25,
    GpioPin::Pin26,
    GpioPin::Pin27,
    GpioPin::Pin28,
    GpioPin::Pin29,
    GpioPin::Pin30,
    GpioPin::Pin31,
];

/// `parse_u8` in `airspy_gpio.c` / `airspy_gpiodir.c`: `strtol` base
/// 10 (leading `isspace()` whitespace and one optional sign), the
/// whole string consumed (`s != s_end && *s_end == 0`), then
/// `0 <= value < 256`. `None` is C's `AIRSPY_ERROR_INVALID_PARAM`.
pub fn parse_u8(s: &str) -> Option<u8> {
    let s = s.trim_start_matches([' ', '\t', '\n', '\x0B', '\x0C', '\r']);
    let (negative, digits) = match s.strip_prefix(['+', '-']) {
        Some(rest) => (s.starts_with('-'), rest),
        None => (false, s),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: i64 = 0;
    for c in digits.chars() {
        // A non-digit is C's *s_end != 0 reject path.
        let d = c.to_digit(10)?;
        // strtol clamps to LONG_MAX on overflow — saturating keeps
        // the value out of range just the same.
        value = value.saturating_mul(10).saturating_add(i64::from(d));
    }
    if negative {
        value = -value;
    }
    u8::try_from(value).ok()
}

// Both C tools document 0 and 1 in usage(). They still send any byte
// to the radio, and for text that is no byte they show usage alone
// and return 0. Unlike them, refuse everything but 0 and 1: sending
// such a value is wrong, and so is reporting success for a write
// that was not made (#131).
//
// Keep the full byte parser for register writes and port/pin
// selection.
fn parse_gpio_value(raw: &str) -> Option<u8> {
    parse_u8(raw).filter(|value| *value <= 1)
}

/// One option in command-line order. Retain the original decimal
/// strings for replay. [`replay_ops`] judges them, so that every wrong
/// number gets the tool's own line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpioOp {
    /// `-p <port>` — latch the port for later operations.
    Port(String),
    /// `-n <pin>` — latch the pin for later operations.
    Pin(String),
    /// `-r` — dump using the currently latched selection.
    Read,
    /// `-w <value>` — write to the currently latched selection.
    Write(String),
}

/// What a `-r` acts on, from the C sentinel rules: no port latched →
/// everything (a latched pin is ignored); port only → the whole
/// port; port and pin → the single pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadScope {
    /// `dump_ports` — all pins on all ports.
    All,
    /// `dump_port` — all pins on one port.
    Port(GpioPort),
    /// `dump_port_pin` — one pin.
    PortPin(GpioPort, GpioPin),
}

/// Whether writes set a level or change the pin direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpioMode {
    /// Level writes need no confirmation.
    Levels,
    /// Direction writes require explicit confirmation.
    Directions {
        /// The user supplied `--force`.
        force: bool,
    },
}

/// Result of a GPIO or register command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayOutcome {
    /// No options to replay. Print usage but exit successfully.
    NoOps,
    /// All options succeeded, including a bare selector.
    Completed,
    /// Validation failed before opening a device.
    Invalid,
    /// Opening the device or executing an operation failed.
    Failed,
}

impl ReplayOutcome {
    /// Preserve the C tools' usage rules and return status 1 on errors.
    ///
    /// Unlike `airspy_gpio.c`, `airspy_gpiodir.c`, `airspy_r820t.c` and
    /// `airspy_si5351c.c`. Once the radio is open, they return 0 after
    /// an error message and their usage, and only a failed close gives
    /// `EXIT_FAILURE`. A script cannot tell a refused or failed command
    /// from one that ran.
    pub fn finish(
        self,
        usage: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<std::process::ExitCode> {
        if self != Self::Completed {
            usage()?;
        }
        Ok(match self {
            Self::NoOps | Self::Completed => std::process::ExitCode::SUCCESS,
            Self::Invalid | Self::Failed => std::process::ExitCode::FAILURE,
        })
    }
}

// A valid selector alone suppresses usage, but needs no device. Keep
// ownership here so every return after open drops the device.
pub(crate) fn execute_plan<D, A, W: Write>(
    actions: Vec<A>,
    open: impl FnOnce(&mut W) -> io::Result<Option<D>>,
    mut execute: impl FnMut(&D, A, &mut W) -> Result<(), OperationError>,
    out: &mut W,
) -> io::Result<ReplayOutcome> {
    if actions.is_empty() {
        return Ok(ReplayOutcome::Completed);
    }
    let Some(device) = open(out)? else {
        return Ok(ReplayOutcome::Failed);
    };
    for action in actions {
        match execute(&device, action, out) {
            Ok(()) => {}
            Err(OperationError::Device(_)) => return Ok(ReplayOutcome::Failed),
            Err(OperationError::Output(error)) => return Err(error),
        }
    }
    Ok(ReplayOutcome::Completed)
}

/// One validated GPIO request with selectors resolved in command-line order.
pub enum GpioAction {
    /// Dump the selected pins.
    Read(ReadScope),
    /// Set the selected level or direction.
    Write(GpioPort, GpioPin, u8),
}

fn selector<T: Copy>(raw: &str, table: &[T], flag: &str) -> Result<T, String> {
    parse_u8(raw)
        .and_then(|v| table.get(usize::from(v)))
        .copied()
        .ok_or_else(|| {
            format!(
                "Error parameter {flag} shall be between 0 and {}",
                table.len() - 1
            )
        })
}

// Resolve selectors at each operation, even when a later option
// changes them. Changing the port does not reset the selected pin.
fn plan_gpio(ops: &[GpioOp], mode: GpioMode) -> Result<Vec<GpioAction>, String> {
    if matches!(mode, GpioMode::Directions { force: false })
        && ops.iter().any(|op| matches!(op, GpioOp::Write(_)))
    {
        return Err("error: -w reconfigures GPIO direction and can damage the GPIO/MCU; re-run with --force to confirm".into());
    }
    let mut actions = Vec::new();
    let mut port = None;
    let mut pin = None;
    for op in ops {
        match op {
            GpioOp::Port(raw) => port = Some(selector(raw, &GPIO_PORTS, "-p")?),
            GpioOp::Pin(raw) => pin = Some(selector(raw, &GPIO_PINS, "-n")?),
            GpioOp::Read => actions.push(GpioAction::Read(match (port, pin) {
                (None, _) => ReadScope::All,
                (Some(port), None) => ReadScope::Port(port),
                (Some(port), Some(pin)) => ReadScope::PortPin(port, pin),
            })),
            GpioOp::Write(raw) => {
                // The C tools have no line for this, only their usage.
                // Name the value, quoted as `airspy_si5351c` quotes its
                // numbers: the quotes show what an eye would miss.
                let value = parse_gpio_value(raw)
                    .ok_or_else(|| format!("error: -w {raw:?} is not 0 or 1"))?;
                let (Some(port), Some(pin)) = (port, pin) else {
                    return Err("error: -w requires -p and -n".into());
                };
                actions.push(GpioAction::Write(port, pin, value));
            }
        }
    }
    Ok(actions)
}

/// Validate every option before opening USB, then run in command-line
/// order. Keep the C tools' trailing `argument error` line after the
/// device-specific diagnostic. The outcome distinguishes a failed
/// operation from an invalid command. Earlier writes are never undone.
pub fn replay_ops<D, W: Write>(
    ops: &[GpioOp],
    mode: GpioMode,
    open: impl FnOnce(&mut W) -> io::Result<Option<D>>,
    mut execute: impl FnMut(&D, GpioAction, &mut W) -> Result<(), OperationError>,
    out: &mut W,
) -> io::Result<ReplayOutcome> {
    if ops.is_empty() {
        return Ok(ReplayOutcome::NoOps);
    }
    let actions = match plan_gpio(ops, mode) {
        Ok(actions) => actions,
        Err(message) => {
            writeln!(out, "{message}")?;
            return Ok(ReplayOutcome::Invalid);
        }
    };
    execute_plan(
        actions,
        open,
        |device, action, out| {
            let result = execute(device, action, out);
            if let Err(OperationError::Device(err)) = &result {
                writeln!(out, "argument error: {} ({})", err.name(), err.code())?;
            }
            result
        },
        out,
    )
}

/// The shared serial-number print and device open from both C tools'
/// `main()`: the `-s` first-pass print, `airspy_open_sn` vs
/// `airspy_open`, and the C failure message (stdout) — the caller
/// prints its usage and exits on `None` (the message has already
/// been printed here, C-style).
pub fn open_from_matches<D>(
    matches: &clap::ArgMatches,
    open: impl FnOnce(Option<u64>) -> libairspy_rs::Result<D>,
    out: &mut impl Write,
) -> io::Result<Option<D>> {
    let serial = matches.get_one::<u64>("serial").copied();
    if let Some(serial) = serial {
        writeln!(out, "Board serial number to open: 0x{serial:016X}")?;
    }
    match open(serial) {
        Ok(device) => Ok(Some(device)),
        Err(err) => {
            let context = if serial.is_some() {
                "airspy_open_sn()"
            } else {
                "airspy_open()"
            };
            crate::output::device_error(out, context, &err)?;
            Ok(None)
        }
    }
}

/// The shared clap command for both GPIO tools — the C
/// `getopt_long(argc, argv, "p:n:rw:s:", long_options, ...)` option
/// table. Every operation option repeats, and the original
/// command-line order is recovered with [`ops_from_matches`].
///
/// `-p`, `-n` and `-w` accept a negative number as their value.
/// `getopt` hands `-1` to them as their argument, and the C tools then
/// judge the number. Without this the parser would take `-1` for an
/// option and answer with its own error, before the check that names
/// the number (#282).
///
/// None of the three has a value parser. [`replay_ops`] judges every
/// number before USB opens, so a wrong one gets the tool's own line,
/// usage and status 1, whichever option it follows. Through 0.4.7 a
/// value parser refused a wrong `-w` value with clap's message and
/// status 2. It was older than the check of the whole command, and
/// left `-w` with an answer unlike those of `-p` and `-n`.
pub fn gpio_command(name: &'static str, about: &'static str) -> clap::Command {
    clap::Command::new(name)
        .about(about)
        .disable_help_flag(true)
        .arg(
            clap::Arg::new("help")
                .long("help")
                .action(clap::ArgAction::Help)
                .help("Print help"),
        )
        .arg(
            clap::Arg::new("port")
                .short('p')
                .long("port_no")
                .value_name("p")
                .allow_negative_numbers(true)
                .action(clap::ArgAction::Append)
                .help("set port number<p>[0,7] for subsequent read/write operations"),
        )
        .arg(
            clap::Arg::new("pin")
                .short('n')
                .long("pin_no")
                .value_name("n")
                .allow_negative_numbers(true)
                .action(clap::ArgAction::Append)
                .help("set pin number<n>[0,31] for subsequent read/write operations"),
        )
        .arg(
            // Append with zero values so every -r occurrence records
            // its own index (Count keeps only a total).
            clap::Arg::new("read")
                .short('r')
                .long("read")
                .action(clap::ArgAction::Append)
                .num_args(0)
                .default_missing_value("r")
                .help("read the selection set by the last -p/-n, or all ports/pins"),
        )
        .arg(
            clap::Arg::new("write")
                .short('w')
                .long("write")
                .value_name("v")
                .allow_negative_numbers(true)
                .action(clap::ArgAction::Append)
                .help("write the selection set by the last -p/-n with value<v>[0,1]"),
        )
        .arg(crate::serial_arg())
}

/// Recover the C getopt loop's op sequence: each occurrence of
/// `-p`/`-n`/`-r`/`-w` in original command-line order (clap argument
/// indices), so later `-p`/`-n` retarget later operations exactly as
/// in C.
pub fn ops_from_matches(matches: &clap::ArgMatches) -> Vec<GpioOp> {
    let mut ops: Vec<(usize, GpioOp)> = Vec::new();
    for (id, make) in [
        ("port", GpioOp::Port as fn(String) -> GpioOp),
        ("pin", GpioOp::Pin as fn(String) -> GpioOp),
        ("write", GpioOp::Write as fn(String) -> GpioOp),
    ] {
        if let (Some(values), Some(indices)) =
            (matches.get_many::<String>(id), matches.indices_of(id))
        {
            ops.extend(indices.zip(values).map(|(i, v)| (i, make(v.clone()))));
        }
    }
    if let Some(indices) = matches.indices_of("read") {
        ops.extend(indices.map(|i| (i, GpioOp::Read)));
    }
    ops.sort_by_key(|(i, _)| *i);
    ops.into_iter().map(|(_, op)| op).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use libairspy_rs::Error;

    #[test]
    fn ops_recover_command_line_order() {
        // The imperative C loop depends on interleaving: -p 0 -r -p 1
        // -n 2 -w 1 must replay in exactly that order.
        let matches = gpio_command("t", "t")
            .try_get_matches_from(["t", "-p", "0", "-r", "-p", "1", "-n", "2", "-w", "1", "-r"])
            .expect("parse");
        assert_eq!(
            ops_from_matches(&matches),
            [
                GpioOp::Port("0".into()),
                GpioOp::Read,
                GpioOp::Port("1".into()),
                GpioOp::Pin("2".into()),
                GpioOp::Write("1".into()),
                GpioOp::Read,
            ]
        );
        let none = gpio_command("t", "t")
            .try_get_matches_from(["t"])
            .expect("parse");
        assert_eq!(ops_from_matches(&none), []);
    }

    #[test]
    fn constants_match_c_defines() {
        assert_eq!(PORT_NUM_MIN, 0);
        assert_eq!(PORT_NUM_MAX, 7);
        assert_eq!(PIN_NUM_MIN, 0);
        assert_eq!(PIN_NUM_MAX, 31);
    }

    #[test]
    fn parse_u8_follows_c_strtol_semantics() {
        // parse_u8 in airspy_gpio.c: strtol base 10, full consumption
        // (s != s_end && *s_end == 0), then 0 <= v < 256.
        assert_eq!(parse_u8("0"), Some(0));
        assert_eq!(parse_u8("255"), Some(255));
        assert_eq!(parse_u8(" 12"), Some(12));
        assert_eq!(parse_u8("+7"), Some(7));
        assert_eq!(parse_u8("256"), None);
        assert_eq!(parse_u8("-1"), None);
        assert_eq!(parse_u8("0x10"), None);
        assert_eq!(parse_u8("12abc"), None);
        assert_eq!(parse_u8(""), None);
        assert_eq!(parse_u8("99999999999999999999"), None);
    }

    /// Recording harness: log every read scope and write.
    fn run(ops: &[GpioOp]) -> (ReplayOutcome, Vec<String>, Vec<String>) {
        run_mode(ops, GpioMode::Levels)
    }

    fn run_mode(ops: &[GpioOp], mode: GpioMode) -> (ReplayOutcome, Vec<String>, Vec<String>) {
        let mut opened = false;
        let log = std::cell::RefCell::new(Vec::new());
        let mut out = Vec::new();
        let outcome = replay_ops(
            ops,
            mode,
            |_| {
                opened = true;
                Ok(Some(&log))
            },
            |log, action, _| {
                log.borrow_mut().push(match action {
                    GpioAction::Read(scope) => format!("read {scope:?}"),
                    GpioAction::Write(port, pin, value) => {
                        format!("write {port:?} {pin:?} {value}")
                    }
                });
                Ok(())
            },
            &mut out,
        )
        .expect("output");
        let calls = log.into_inner();
        assert_eq!(
            opened,
            !calls.is_empty(),
            "unexpected device open for {ops:?}"
        );
        let messages = String::from_utf8(out).expect("diagnostics");
        (
            outcome,
            calls,
            messages.lines().map(str::to_owned).collect(),
        )
    }

    #[test]
    fn a_negative_number_is_a_value_and_reaches_the_tools_checks() {
        // getopt hands "-1" to -p, -n and -w as their argument, and the
        // C tools then judge the number. A parser that took it for an
        // option would answer with its own error instead (#282).
        for (args, message) in [
            (
                &["-p", "-1", "-r"][..],
                "Error parameter -p shall be between 0 and 7",
            ),
            (
                &["-n", "-1", "-r"][..],
                "Error parameter -n shall be between 0 and 31",
            ),
            (
                &["-p", "0", "-n", "1", "-w", "-1"][..],
                r#"error: -w "-1" is not 0 or 1"#,
            ),
            (
                &["-p", "0", "-n", "1", "--write", "-1"][..],
                r#"error: -w "-1" is not 0 or 1"#,
            ),
        ] {
            let matches = gpio_command("t", "t")
                .try_get_matches_from(["t"].iter().chain(args))
                .expect("parse");
            let (outcome, log, out) = run(&ops_from_matches(&matches));
            assert_eq!(outcome, ReplayOutcome::Invalid, "{args:?}");
            assert_eq!(log, Vec::<String>::new(), "{args:?}");
            assert_eq!(out, [message]);
        }
        // An option after one of them is still an option, and the first
        // lacks its value.
        for flag in ["-p", "-n", "-w"] {
            let error = gpio_command("t", "t")
                .try_get_matches_from(["t", flag, "-r"])
                .expect_err("a missing value");
            assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
        }
    }

    #[test]
    fn read_scopes_follow_c_sentinel_rules() {
        // C: -r with no -p dumps everything (a set -n is ignored);
        // -p alone dumps the port; -p and -n dump the single pin.
        let (o, log, _) = run(&[GpioOp::Read]);
        assert_eq!(o, ReplayOutcome::Completed);
        assert_eq!(log, ["read All"]);

        let (_, log, _) = run(&[GpioOp::Pin("3".into()), GpioOp::Read]);
        assert_eq!(log, ["read All"]);

        let (_, log, _) = run(&[GpioOp::Port("2".into()), GpioOp::Read]);
        assert_eq!(log, ["read Port(Port2)"]);

        let (_, log, _) = run(&[
            GpioOp::Port("0".into()),
            GpioOp::Pin("12".into()),
            GpioOp::Read,
        ]);
        assert_eq!(log, ["read PortPin(Port0, Pin12)"]);
    }

    #[test]
    fn ops_replay_in_command_line_order() {
        // The C getopt loop is imperative: later -p/-n change what a
        // later -r/-w acts on.
        let (o, log, _) = run(&[
            GpioOp::Port("0".into()),
            GpioOp::Pin("12".into()),
            GpioOp::Read,
            GpioOp::Pin("13".into()),
            GpioOp::Write("1".into()),
        ]);
        assert_eq!(o, ReplayOutcome::Completed);
        assert_eq!(log, ["read PortPin(Port0, Pin12)", "write Port0 Pin13 1"]);
    }

    #[test]
    fn range_errors_print_c_messages_and_stop() {
        let (o, log, out) = run(&[GpioOp::Port("8".into()), GpioOp::Read]);
        assert_eq!(o, ReplayOutcome::Invalid);
        assert_eq!(log, Vec::<String>::new());
        assert_eq!(out, ["Error parameter -p shall be between 0 and 7"]);

        let (o, _, out) = run(&[GpioOp::Pin("32".into())]);
        assert_eq!(o, ReplayOutcome::Invalid);
        assert_eq!(out, ["Error parameter -n shall be between 0 and 31"]);
    }

    #[test]
    fn write_requires_port_and_pin() {
        // Deviation: C passes the 255 sentinel straight to
        // airspy_gpio_write, sending a garbage port_pin on the wire.
        let (o, log, out) = run(&[GpioOp::Write("1".into())]);
        assert_eq!(o, ReplayOutcome::Invalid);
        assert_eq!(log, Vec::<String>::new());
        assert_eq!(out, ["error: -w requires -p and -n"]);
    }

    #[test]
    fn gpio_writes_accept_both_values_and_preserve_decimal_parsing() {
        let matches = gpio_command("t", "t")
            .try_get_matches_from([
                "t", "-p", "7", "-n", "31", "-w", "0", "--write", "1", "-w", "+01",
            ])
            .expect("valid GPIO values");
        let (outcome, log, out) = run(&ops_from_matches(&matches));
        assert_eq!(outcome, ReplayOutcome::Completed);
        assert_eq!(
            log,
            [
                "write Port7 Pin31 0",
                "write Port7 Pin31 1",
                "write Port7 Pin31 1"
            ]
        );
        assert_eq!(out, Vec::<String>::new());
    }

    #[test]
    fn an_invalid_later_write_is_refused_before_the_earlier_one_runs() {
        // The quotes show what an eye would miss.
        for (raw, named) in [
            ("2", r#""2""#),
            ("255", r#""255""#),
            ("256", r#""256""#),
            ("abc", r#""abc""#),
            ("+2", r#""+2""#),
            ("0x1", r#""0x1""#),
            ("1 ", r#""1 ""#),
            ("", r#""""#),
        ] {
            let matches = gpio_command("t", "t")
                .try_get_matches_from(["t", "-p", "0", "-n", "1", "-w", "1", "--write", raw])
                .expect("the tool judges the value, not the option parser");
            let (outcome, log, out) = run(&ops_from_matches(&matches));
            assert_eq!(outcome, ReplayOutcome::Invalid, "{raw:?}");
            // Not even the valid write before it.
            assert_eq!(log, Vec::<String>::new(), "{raw:?}");
            assert_eq!(out, [format!("error: -w {named} is not 0 or 1")]);
        }
    }

    #[test]
    fn gpio_replay_rejects_invalid_values_of_direct_callers() {
        for raw in ["2", "255", "256", "abc", "-1"] {
            let (outcome, log, out) = run(&[
                GpioOp::Port("0".into()),
                GpioOp::Pin("1".into()),
                GpioOp::Write(raw.into()),
                GpioOp::Read,
            ]);
            assert_eq!(outcome, ReplayOutcome::Invalid);
            assert_eq!(log, Vec::<String>::new());
            assert_eq!(out, [format!("error: -w {raw:?} is not 0 or 1")]);
        }
    }

    #[test]
    fn no_ops_reports_noops_outcome() {
        // C: result stays AIRSPY_ERROR_OTHER when no option ran, so
        // usage() prints after open/close and exit stays 0 — but a
        // successful -p/-n alone sets result to SUCCESS (case 'p'
        // stores parse_u8's return), so no usage prints for it.
        let (o, log, out) = run(&[]);
        assert_eq!(o, ReplayOutcome::NoOps);
        assert_eq!(log, Vec::<String>::new());
        assert_eq!(out, Vec::<String>::new());

        let (o, log, _) = run(&[GpioOp::Port("0".into())]);
        assert_eq!(o, ReplayOutcome::Completed);
        assert_eq!(log, Vec::<String>::new());
    }

    #[test]
    fn late_invalid_gpio_options_prevent_all_device_access() {
        for mode in [GpioMode::Levels, GpioMode::Directions { force: true }] {
            for invalid in [
                GpioOp::Pin("32".into()),
                GpioOp::Port("8".into()),
                GpioOp::Write("2".into()),
                GpioOp::Port("abc".into()),
            ] {
                let ops = [
                    GpioOp::Port("0".into()),
                    GpioOp::Pin("1".into()),
                    GpioOp::Write("1".into()),
                    GpioOp::Read,
                    invalid,
                    GpioOp::Port("2".into()),
                ];
                let (outcome, calls, _) = run_mode(&ops, mode);
                assert_eq!(outcome, ReplayOutcome::Invalid);
                assert_eq!(calls, Vec::<String>::new());
            }
            for selector in [GpioOp::Port("0".into()), GpioOp::Pin("1".into())] {
                let ops = [selector, GpioOp::Read, GpioOp::Write("1".into())];
                let (outcome, calls, _) = run_mode(&ops, mode);
                assert_eq!(outcome, ReplayOutcome::Invalid);
                assert_eq!(calls, Vec::<String>::new());
            }
        }
    }

    #[test]
    fn direction_confirmation_applies_before_reads_and_pin_survives_port_changes() {
        let ops = [
            GpioOp::Pin("3".into()),
            GpioOp::Read,
            GpioOp::Port("2".into()),
            GpioOp::Write("1".into()),
            GpioOp::Port("7".into()),
            GpioOp::Read,
            GpioOp::Write("0".into()),
        ];
        let unconfirmed = GpioMode::Directions { force: false };
        let (outcome, calls, out) = run_mode(&ops, unconfirmed);
        assert_eq!(outcome, ReplayOutcome::Invalid);
        assert!(out[0].contains("--force"));
        assert_eq!(calls, Vec::<String>::new());
        assert_eq!(run_mode(&ops[..2], unconfirmed).1, ["read All"]);
        let (outcome, calls, _) = run_mode(&ops, GpioMode::Directions { force: true });
        assert_eq!(outcome, ReplayOutcome::Completed);
        assert_eq!(
            calls,
            [
                "read All",
                "write Port2 Pin3 1",
                "read PortPin(Port7, Pin3)",
                "write Port7 Pin3 0"
            ]
        );
    }

    #[test]
    fn execution_stops_if_open_fails() {
        let outcome = execute_plan(
            vec![()],
            |_| Ok(None::<()>),
            |(), (), _| Ok(()),
            &mut io::sink(),
        )
        .expect("output");
        assert_eq!(outcome, ReplayOutcome::Failed);
    }

    #[test]
    fn execution_drops_the_device_on_success_and_failure() {
        struct Device<'a>(&'a mut bool);
        impl Drop for Device<'_> {
            fn drop(&mut self) {
                *self.0 = true;
            }
        }
        for (result, expected) in [
            (Ok(()), ReplayOutcome::Completed),
            (Err(Error::NotFound.into()), ReplayOutcome::Failed),
        ] {
            let mut dropped = false;
            let outcome = execute_plan(
                vec![result],
                |_| Ok(Some(Device(&mut dropped))),
                |_, r, _| r,
                &mut io::sink(),
            )
            .expect("output");
            assert_eq!(outcome, expected);
            assert!(dropped);
        }
    }

    #[test]
    fn a_failed_write_confirmation_stops_the_next_write() {
        let mut writes = Vec::new();
        let mut diagnostics = Vec::new();
        let result = replay_ops(
            &[
                GpioOp::Port("0".into()),
                GpioOp::Pin("1".into()),
                GpioOp::Write("1".into()),
                GpioOp::Write("0".into()),
            ],
            GpioMode::Levels,
            |_| Ok(Some(())),
            |(), action, _| {
                let GpioAction::Write(_, _, value) = action else {
                    unreachable!("only writes requested")
                };
                writes.push(value);
                Err(io::Error::from(io::ErrorKind::WriteZero).into())
            },
            &mut diagnostics,
        );
        assert_eq!(
            result.expect_err("write confirmation").kind(),
            io::ErrorKind::WriteZero
        );
        assert_eq!(writes, [1]);
        assert_eq!(diagnostics, []);
    }

    #[test]
    fn device_failure_keeps_earlier_writes_and_stops_later_operations() {
        let mut writes = Vec::new();
        let mut out = Vec::new();
        let outcome = replay_ops(
            &[
                GpioOp::Port("0".into()),
                GpioOp::Pin("1".into()),
                GpioOp::Write("1".into()),
                GpioOp::Read,
                GpioOp::Write("0".into()),
            ],
            GpioMode::Levels,
            |_| Ok(Some(())),
            |(), action, _| match action {
                GpioAction::Read(_) => Err(Error::NotFound.into()),
                GpioAction::Write(port, pin, value) => {
                    writes.push((port, pin, value));
                    Ok(())
                }
            },
            &mut out,
        )
        .expect("output");
        assert_eq!(outcome, ReplayOutcome::Failed);
        assert_eq!(writes, [(GpioPort::Port0, GpioPin::Pin1, 1)]);
        assert_eq!(out, b"argument error: AIRSPY_ERROR_NOT_FOUND (-5)\n");
    }
}
