//! Shared engine for the `airspy_si5351c` and `airspy_r820t`
//! register tools, ported from `airspy-tools/src/airspy_si5351c.c`
//! and `airspy_r820t.c`: the order-sensitive `-n`/`-r`/`-w`/`-c`
//! replay of the C getopt loops, the break-on-error register dump,
//! and the si5351c multisynth parameter math. Device-facing print
//! formats stay in the binaries; everything here is hardware-free
//! and unit-tested.

use crate::output::OperationError;
use libairspy_rs::commands::{R820T_REGISTER_MAX, R820T_WRITE_MIN};
use std::io::{self, Write};

use crate::gpio_cli::{ReplayOutcome, execute_plan, parse_u8};

mod multisynth;

pub use multisynth::{
    DIV_LUT, MS_COUNT, MsParams, Multisynth, ms_int_output_mhz, ms_output_mhz, ms_params,
    output_divider, read_multisynth,
};

/// Per-tool differences between the two C register tools.
#[derive(Debug, Clone, Copy)]
pub struct RegToolSpec {
    /// `REGISTER_NUM_MAX` (31) in `airspy_r820t.c`; the si5351c tool
    /// accepts every 8-bit register (`dump_registers` walks 0..256).
    pub register_max: u8,
    /// First writable register. Lower addresses remain available for reads.
    pub write_min: u8,
    /// `airspy_r820t.c` has a range message for `-n` and for `-w`,
    /// and the tool prints them as the C tool does.
    /// `airspy_si5351c.c` has none. Its `parse_int` shows usage alone
    /// for text that is not a number, and a number over 255 loses its
    /// upper bits. Deviation: without a C text the tool names the
    /// rejected number and the range itself (#242).
    pub c_range_messages: bool,
}

/// R820T selectors include the status registers for reads only.
pub const R820T_SPEC: RegToolSpec = RegToolSpec {
    register_max: R820T_REGISTER_MAX,
    write_min: R820T_WRITE_MIN,
    c_range_messages: true,
};

/// `airspy_si5351c.c`'s behavior.
pub const SI5351C_SPEC: RegToolSpec = RegToolSpec {
    register_max: u8::MAX,
    write_min: 0,
    c_range_messages: false,
};

/// One replayed occurrence of the C getopt loop's options, in
/// command-line order. Values stay raw strings — C parses each at
/// its own loop iteration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegOp {
    /// `-n <register>` — latch the register for later operations.
    Register(String),
    /// `-r` — dump the latched register, or all registers.
    Read,
    /// `-w <value>` — write the latched register.
    Write(String),
    /// `-c` — the tool-specific configuration operation.
    Config,
}

/// What a `-r` acts on: no register latched yet → the full dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegReadScope {
    /// `dump_registers` — every register up to the tool's maximum.
    All,
    /// `dump_register` — one register.
    Single(u8),
}

/// `dump_registers` in both C tools: walk `0..=register_max` and
/// stop at the first failed read.
pub fn dump_all_registers(
    register_max: u8,
    per_register: &mut impl FnMut(u8) -> Result<(), OperationError>,
) -> Result<(), OperationError> {
    for register in 0..=register_max {
        per_register(register)?;
    }
    Ok(())
}

/// A validated register request. Replay keeps the requested read scope,
/// while [`run_reg_command`] expands it into single-register reads.
pub enum RegAction<R> {
    /// Dump a scope or one register.
    Read(R),
    /// Write a value to a register.
    Write(u8, u8),
    /// Perform this tool's configuration operation.
    Config,
}

// Every rejection comes with the line that says why. The quotes around
// a number that the Si5351C tool rejects show a space after it.
fn plan_registers(
    spec: RegToolSpec,
    ops: &[RegOp],
) -> Result<Vec<RegAction<RegReadScope>>, String> {
    let parse = |raw: &str, flag: &str, what: &str, max| {
        parse_u8(raw).filter(|v| *v <= max).ok_or_else(|| {
            if spec.c_range_messages {
                format!("Error parameter {flag} shall be between 0 and {max}")
            } else {
                format!("error: {flag} {raw:?} is not {what} between 0 and {max}")
            }
        })
    };
    let mut register = None;
    let mut actions = Vec::new();
    for op in ops {
        match op {
            RegOp::Register(raw) => {
                register = Some(parse(raw, "-n", "a register", spec.register_max)?);
            }
            RegOp::Read => actions.push(RegAction::Read(
                register.map_or(RegReadScope::All, RegReadScope::Single),
            )),
            RegOp::Write(raw) => {
                let value = parse(raw, "-w", "a value", u8::MAX)?;
                let target = register.ok_or("error: -w requires -n")?;
                if target < spec.write_min {
                    return Err(format!(
                        "error: -w requires a register between {} and {}",
                        spec.write_min, spec.register_max
                    ));
                }
                actions.push(RegAction::Write(target, value));
            }
            RegOp::Config => actions.push(RegAction::Config),
        }
    }
    Ok(actions)
}

/// Validate the entire command before opening USB. The tool-specific
/// `-c` operation runs in place and preserves the selected register.
/// Device callbacks report failures and stop the remaining operations.
pub fn replay_reg_ops<D, W: Write>(
    spec: RegToolSpec,
    ops: &[RegOp],
    open: impl FnOnce(&mut W) -> io::Result<Option<D>>,
    execute: impl FnMut(&D, RegAction<RegReadScope>, &mut W) -> Result<(), OperationError>,
    out: &mut W,
) -> io::Result<ReplayOutcome> {
    if ops.is_empty() {
        return Ok(ReplayOutcome::NoOps);
    }
    let actions = match plan_registers(spec, ops) {
        Ok(actions) => actions,
        Err(message) => {
            writeln!(out, "{message}")?;
            return Ok(ReplayOutcome::Invalid);
        }
    };
    execute_plan(actions, open, execute, out)
}

/// Run either register tool with its single-register handlers. A read
/// without a selector walks the tool's full range in ascending order.
pub fn run_reg_command<D, W: Write>(
    spec: RegToolSpec,
    matches: &clap::ArgMatches,
    open: impl FnOnce(&mut W) -> io::Result<Option<D>>,
    mut execute: impl FnMut(&D, RegAction<u8>, &mut W) -> Result<(), OperationError>,
    out: &mut W,
) -> io::Result<ReplayOutcome> {
    replay_reg_ops(
        spec,
        &reg_ops_from_matches(matches),
        open,
        |device, action, out| match action {
            RegAction::Read(RegReadScope::All) => {
                dump_all_registers(spec.register_max, &mut |register| {
                    execute(device, RegAction::Read(register), out)
                })
            }
            RegAction::Read(RegReadScope::Single(register)) => {
                execute(device, RegAction::Read(register), out)
            }
            RegAction::Write(register, value) => {
                execute(device, RegAction::Write(register, value), out)
            }
            RegAction::Config => execute(device, RegAction::Config, out),
        },
        out,
    )
}

/// The shared clap command for both register tools — the C
/// `getopt_long(argc, argv, "cn:rw:s:", long_options, ...)` table.
/// `serial_long` mirrors the C difference: `airspy_si5351c.c` lists
/// a `--serial` long option, `airspy_r820t.c` has only `-s`.
///
/// `config_help` says what `-c` does in this tool. One tool writes
/// registers with it and the other only reads them, so the two cannot
/// share a text (#242).
pub fn reg_command(
    name: &'static str,
    about: &'static str,
    config_help: &str,
    serial_long: bool,
) -> clap::Command {
    let mut serial = crate::serial_arg();
    if serial_long {
        serial = serial.long("serial");
    }
    clap::Command::new(name)
        .about(about)
        .disable_help_flag(true)
        .arg(
            clap::Arg::new("help")
                .long("help")
                .action(clap::ArgAction::Help)
                .help("Print help"),
        )
        .args(operation_args(config_help))
        .arg(serial)
}

/// `-c`, `-n`, `-r` and `-w`, in the order of `--help`. Each is an
/// append, so that every occurrence keeps its index. `-c` and `-r`
/// take no value.
///
/// `-n` and `-w` accept a negative number as their value. `getopt`
/// hands `-1` to them as their argument, and the C tools then judge
/// the number. Without this the parser would take `-1` for an option
/// and answer with its own error, before the range check that names
/// the number (#242).
///
/// This builder stands after [`reg_command`] and returns a `Vec` for
/// the reason that `flash_args` gives: Codacy's Lizard misreads the
/// char literals and may count what follows them into one function.
fn operation_args(config_help: &str) -> Vec<clap::Arg> {
    vec![
        clap::Arg::new("config")
            .short('c')
            .long("config")
            .action(clap::ArgAction::Append)
            .num_args(0)
            .default_missing_value("c")
            .help(config_help.to_owned()),
        clap::Arg::new("register")
            .short('n')
            .long("register")
            .value_name("n")
            .allow_negative_numbers(true)
            .action(clap::ArgAction::Append)
            .help("set register number for subsequent read/write operations"),
        clap::Arg::new("read")
            .short('r')
            .long("read")
            .action(clap::ArgAction::Append)
            .num_args(0)
            .default_missing_value("r")
            .help("read register specified by last -n argument, or all registers"),
        clap::Arg::new("write")
            .short('w')
            .long("write")
            .value_name("v")
            .allow_negative_numbers(true)
            .action(clap::ArgAction::Append)
            .help("write register specified by last -n argument with value <v>"),
    ]
}

/// Recover the C getopt loop's op sequence in command-line order
/// (clap argument indices), like the GPIO tools do.
pub fn reg_ops_from_matches(matches: &clap::ArgMatches) -> Vec<RegOp> {
    let mut ops: Vec<(usize, RegOp)> = Vec::new();
    for (id, make) in [
        ("register", RegOp::Register as fn(String) -> RegOp),
        ("write", RegOp::Write as fn(String) -> RegOp),
    ] {
        if let (Some(values), Some(indices)) =
            (matches.get_many::<String>(id), matches.indices_of(id))
        {
            ops.extend(indices.zip(values).map(|(i, v)| (i, make(v.clone()))));
        }
    }
    for (id, op) in [("read", RegOp::Read), ("config", RegOp::Config)] {
        if let Some(indices) = matches.indices_of(id) {
            ops.extend(indices.map(|i| (i, op.clone())));
        }
    }
    ops.sort_by_key(|(i, _)| *i);
    ops.into_iter().map(|(_, op)| op).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use libairspy_rs::Error;

    /// Recording harness for one tool spec.
    fn run(spec: RegToolSpec, ops: &[RegOp]) -> (ReplayOutcome, Vec<String>, Vec<String>) {
        let mut opened = false;
        let log = std::cell::RefCell::new(Vec::new());
        let mut out = Vec::new();
        let outcome = replay_reg_ops(
            spec,
            ops,
            |_| {
                opened = true;
                Ok(Some(&log))
            },
            |log, action, _| {
                log.borrow_mut().push(match action {
                    RegAction::Read(scope) => format!("read {scope:?}"),
                    RegAction::Write(register, value) => format!("write {register} {value}"),
                    RegAction::Config => "config".into(),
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
    fn reg_ops_recover_command_line_order() {
        let matches = reg_command("t", "t", "c", true)
            .try_get_matches_from(["t", "-n", "10", "-w", "22", "-c", "-n", "12", "-r"])
            .expect("parse");
        assert_eq!(
            reg_ops_from_matches(&matches),
            [
                RegOp::Register("10".into()),
                RegOp::Write("22".into()),
                RegOp::Config,
                RegOp::Register("12".into()),
                RegOp::Read,
            ]
        );
        // r820t has no --serial long option; si5351c does.
        assert!(
            reg_command("t", "t", "c", false)
                .try_get_matches_from(["t", "--serial", "0x1"])
                .is_err()
        );
        assert!(
            reg_command("t", "t", "c", true)
                .try_get_matches_from(["t", "--serial", "0x1"])
                .is_ok()
        );
    }

    #[test]
    fn repeated_flag_occurrences_keep_their_indices() {
        // -r and -c are zero-value appends so every occurrence keeps
        // its own clap index; interleavings replay in order.
        let matches = reg_command("t", "t", "c", true)
            .try_get_matches_from(["t", "-r", "-c", "-n", "5", "-r", "-c"])
            .expect("parse");
        assert_eq!(
            reg_ops_from_matches(&matches),
            [
                RegOp::Read,
                RegOp::Config,
                RegOp::Register("5".into()),
                RegOp::Read,
                RegOp::Config,
            ]
        );
    }

    #[test]
    fn a_negative_number_is_a_value_and_reaches_the_range_check() {
        // getopt hands "-1" to -n and -w as their argument, and the C
        // tools then judge the number. A parser that took it for an
        // option would answer with its own error instead (#242).
        let matches = reg_command("t", "t", "c", true)
            .try_get_matches_from(["t", "-n", "-1", "-r", "--write", "-1"])
            .expect("parse");
        let ops = reg_ops_from_matches(&matches);
        assert_eq!(
            ops,
            [
                RegOp::Register("-1".into()),
                RegOp::Read,
                RegOp::Write("-1".into()),
            ]
        );
        let (outcome, log, out) = run(SI5351C_SPEC, &ops);
        assert_eq!(outcome, ReplayOutcome::Invalid);
        assert_eq!(log, Vec::<String>::new());
        assert_eq!(
            out,
            [r#"error: -n "-1" is not a register between 0 and 255"#]
        );
        // An option after -n is still an option, and -n lacks its value.
        assert!(
            reg_command("t", "t", "c", true)
                .try_get_matches_from(["t", "-n", "-r"])
                .is_err()
        );
    }

    #[test]
    fn register_specs_keep_tuner_and_clock_limits_separate() {
        assert_eq!(
            (
                R820T_SPEC.register_max,
                R820T_SPEC.write_min,
                R820T_SPEC.c_range_messages
            ),
            (31, 5, true)
        );
        assert_eq!(
            (
                SI5351C_SPEC.register_max,
                SI5351C_SPEC.write_min,
                SI5351C_SPEC.c_range_messages
            ),
            (255, 0, false)
        );
    }

    #[test]
    fn tuner_status_registers_are_readable_but_reject_the_entire_write_plan() {
        for register in 0..=4 {
            let select = RegOp::Register(register.to_string());
            let (outcome, log, _) = run(R820T_SPEC, &[select.clone(), RegOp::Read]);
            assert_eq!(outcome, ReplayOutcome::Completed);
            assert_eq!(log, [format!("read Single({register})")]);

            let ops = [
                RegOp::Register("5".into()),
                RegOp::Write("42".into()),
                RegOp::Config,
                select,
                RegOp::Read,
                RegOp::Write("0".into()),
            ];
            let (outcome, log, messages) = run(R820T_SPEC, &ops);
            assert_eq!(outcome, ReplayOutcome::Invalid);
            assert_eq!(log, Vec::<String>::new());
            assert_eq!(messages, ["error: -w requires a register between 5 and 31"]);
        }
    }

    #[test]
    fn register_tools_allow_full_byte_writes_at_both_writable_limits() {
        for (spec, limits) in [(R820T_SPEC, [5, 31]), (SI5351C_SPEC, [0, 255])] {
            for register in limits {
                let ops = [
                    RegOp::Register(register.to_string()),
                    RegOp::Write("255".into()),
                ];
                let (outcome, log, _) = run(spec, &ops);
                assert_eq!(outcome, ReplayOutcome::Completed);
                assert_eq!(log, [format!("write {register} 255")]);
            }
        }
    }

    #[test]
    fn read_uses_latched_register_or_dumps_all() {
        let (o, log, _) = run(R820T_SPEC, &[RegOp::Read]);
        assert_eq!(o, ReplayOutcome::Completed);
        assert_eq!(log, ["read All"]);

        let (_, log, _) = run(
            R820T_SPEC,
            &[RegOp::Register("12".into()), RegOp::Read, RegOp::Read],
        );
        assert_eq!(log, ["read Single(12)", "read Single(12)"]);
    }

    #[test]
    fn ops_replay_in_command_line_order() {
        let (o, log, _) = run(
            SI5351C_SPEC,
            &[
                RegOp::Register("10".into()),
                RegOp::Write("22".into()),
                RegOp::Config,
                RegOp::Register("12".into()),
                RegOp::Read,
            ],
        );
        assert_eq!(o, ReplayOutcome::Completed);
        assert_eq!(log, ["write 10 22", "config", "read Single(12)"]);
    }

    #[test]
    fn register_writes_still_accept_the_full_byte_range() {
        for spec in [R820T_SPEC, SI5351C_SPEC] {
            for value in u8::MIN..=u8::MAX {
                let (outcome, log, _) = run(
                    spec,
                    &[RegOp::Register("5".into()), RegOp::Write(value.to_string())],
                );
                assert_eq!(outcome, ReplayOutcome::Completed);
                assert_eq!(log, [format!("write 5 {value}")]);
            }
        }
    }

    #[test]
    fn r820t_register_range_error_prints_c_message() {
        // airspy_r820t.c case 'n': out-of-range prints the message,
        // sets result = OTHER, and the loop breaks.
        let (o, log, out) = run(R820T_SPEC, &[RegOp::Register("32".into()), RegOp::Read]);
        assert_eq!(o, ReplayOutcome::Invalid);
        assert_eq!(log, Vec::<String>::new());
        assert_eq!(out, ["Error parameter -n shall be between 0 and 31"]);

        let (_, _, out) = run(R820T_SPEC, &[RegOp::Register("abc".into())]);
        assert_eq!(out, ["Error parameter -n shall be between 0 and 31"]);
    }

    #[test]
    fn r820t_write_parse_error_prints_c_message() {
        // airspy_r820t.c case 'w': parse failure prints the 0..255
        // message.
        let (o, _, out) = run(
            R820T_SPEC,
            &[RegOp::Register("5".into()), RegOp::Write("256".into())],
        );
        assert_eq!(o, ReplayOutcome::Invalid);
        assert_eq!(out, ["Error parameter -w shall be between 0 and 255"]);
    }

    #[test]
    fn si5351c_names_a_rejected_number_and_the_range_it_missed() {
        // airspy_si5351c.c's parse_int has no range check and casts
        // long to uint8, so -n 300 would read register 44. A parse
        // failure there prints usage alone. Deviation: both are
        // rejected, with the number and the range named (#242).
        let (o, log, out) = run(SI5351C_SPEC, &[RegOp::Register("300".into()), RegOp::Read]);
        assert_eq!(o, ReplayOutcome::Invalid);
        assert_eq!(log, Vec::<String>::new());
        assert_eq!(
            out,
            [r#"error: -n "300" is not a register between 0 and 255"#]
        );

        // The quotes show what an eye would miss.
        for (value, named) in [
            ("abc", r#""abc""#),
            ("256", r#""256""#),
            ("-1", r#""-1""#),
            ("7 ", r#""7 ""#),
            ("", r#""""#),
        ] {
            let (o, log, out) = run(
                SI5351C_SPEC,
                &[RegOp::Register("10".into()), RegOp::Write(value.into())],
            );
            assert_eq!(o, ReplayOutcome::Invalid);
            assert_eq!(log, Vec::<String>::new());
            assert_eq!(
                out,
                [format!(
                    "error: -w {named} is not a value between 0 and 255"
                )]
            );
        }

        // Register 255 is a valid si5351c register (no C range check).
        let (o, log, _) = run(SI5351C_SPEC, &[RegOp::Register("255".into()), RegOp::Read]);
        assert_eq!(o, ReplayOutcome::Completed);
        assert_eq!(log, ["read Single(255)"]);
    }

    #[test]
    fn write_requires_register_selection() {
        // Deviation: without -n, C writes register 255 (r820t's
        // REGISTER_INVALID sentinel) or register 0 (si5351c's
        // default) on the wire.
        for spec in [R820T_SPEC, SI5351C_SPEC] {
            let (o, log, out) = run(spec, &[RegOp::Write("1".into())]);
            assert_eq!(o, ReplayOutcome::Invalid);
            assert_eq!(log, Vec::<String>::new());
            assert_eq!(out, ["error: -w requires -n"]);
        }
    }

    #[test]
    fn bare_register_suppresses_usage_and_no_ops_reports_noops() {
        // C's case 'n' stores the parse result, so a bare -n ends
        // with SUCCESS; no options at all leaves AIRSPY_ERROR_OTHER.
        let (o, log, _) = run(R820T_SPEC, &[RegOp::Register("3".into())]);
        assert_eq!(o, ReplayOutcome::Completed);
        assert_eq!(log, Vec::<String>::new());

        let (o, _, _) = run(R820T_SPEC, &[]);
        assert_eq!(o, ReplayOutcome::NoOps);
    }

    #[test]
    fn invalid_register_commands_do_not_open_even_with_earlier_config_or_writes() {
        for spec in [R820T_SPEC, SI5351C_SPEC] {
            let too_high = (u16::from(spec.register_max) + 1).to_string();
            for invalid in [
                RegOp::Register(too_high),
                RegOp::Write("256".into()),
                RegOp::Write("abc".into()),
            ] {
                let ops = [
                    RegOp::Config,
                    RegOp::Register("5".into()),
                    RegOp::Write("42".into()),
                    RegOp::Read,
                    invalid,
                ];
                let (outcome, calls, _) = run(spec, &ops);
                assert_eq!(outcome, ReplayOutcome::Invalid);
                assert_eq!(calls, Vec::<String>::new());
            }
            let ops = [
                RegOp::Config,
                RegOp::Write("1".into()),
                RegOp::Register("5".into()),
            ];
            let (outcome, calls, _) = run(spec, &ops);
            assert_eq!(outcome, ReplayOutcome::Invalid);
            assert_eq!(calls, Vec::<String>::new());
        }
    }

    #[test]
    fn repeated_config_preserves_the_selected_register() {
        for spec in [R820T_SPEC, SI5351C_SPEC] {
            let ops = [
                RegOp::Register("5".into()),
                RegOp::Config,
                RegOp::Write("42".into()),
                RegOp::Config,
                RegOp::Read,
            ];
            let (outcome, calls, _) = run(spec, &ops);
            assert_eq!(outcome, ReplayOutcome::Completed);
            assert_eq!(calls, ["config", "write 5 42", "config", "read Single(5)"]);
        }
    }

    #[test]
    fn device_failure_keeps_earlier_writes_and_stops_later_operations() {
        let mut writes = Vec::new();
        let mut out = Vec::new();
        let outcome = replay_reg_ops(
            R820T_SPEC,
            &[
                RegOp::Register("5".into()),
                RegOp::Write("42".into()),
                RegOp::Config,
                RegOp::Write("0".into()),
            ],
            |_| Ok(Some(())),
            |(), action, _| match action {
                RegAction::Read(_) => unreachable!("no reads requested"),
                RegAction::Write(register, value) => {
                    writes.push((register, value));
                    Ok(())
                }
                RegAction::Config => Err(Error::NotFound.into()),
            },
            &mut out,
        )
        .expect("output");
        assert_eq!(outcome, ReplayOutcome::Failed);
        assert_eq!(writes, [(5, 42)]);
        assert!(out.is_empty(), "device errors are not argument errors");
    }

    #[test]
    fn dump_all_breaks_on_first_error() {
        // dump_registers in both C tools stops at the first failed read.
        let mut calls = Vec::new();
        let result = dump_all_registers(31, &mut |register| {
            calls.push(register);
            if register == 2 {
                Err(Error::NotFound.into())
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(calls, [0, 1, 2]);

        let mut count = 0u32;
        let result = dump_all_registers(255, &mut |_| {
            count += 1;
            Ok(())
        });
        assert!(result.is_ok());
        assert_eq!(count, 256);
    }
}
