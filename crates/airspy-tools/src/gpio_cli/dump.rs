//! GPIO dumps and read diagnostics shared by both command-line tools.

use super::{GPIO_PINS, GPIO_PORTS, ReadScope};
use crate::output::OperationError;
use libairspy_rs::Error;
use libairspy_rs::commands::{GpioPin, GpioPort};
use std::io;

/// Visit selected pins in port and pin order. Stop at the first error
/// so a later success cannot hide a failed read as in C's `dump_port`.
pub fn dump_scope(
    scope: ReadScope,
    per_pin: &mut impl FnMut(GpioPort, GpioPin) -> Result<(), OperationError>,
) -> Result<(), OperationError> {
    match scope {
        ReadScope::PortPin(port, pin) => per_pin(port, pin),
        ReadScope::Port(port) => {
            for pin in GPIO_PINS {
                per_pin(port, pin)?;
            }
            Ok(())
        }
        ReadScope::All => {
            for port in GPIO_PORTS {
                dump_scope(ReadScope::Port(port), per_pin)?;
            }
            Ok(())
        }
    }
}

/// Read levels and directions for `airspy_gpio`. Only print a data row
/// after both reads succeed, even if the level was already available.
pub fn dump_levels(
    scope: ReadScope,
    mut level: impl FnMut(GpioPort, GpioPin) -> Result<u8, Error>,
    mut direction: impl FnMut(GpioPort, GpioPin) -> Result<u8, Error>,
    mut out: impl FnMut(String) -> io::Result<()>,
) -> Result<(), OperationError> {
    dump_scope(scope, &mut |port, pin| {
        let value = read_pin("airspy_gpio_read", port, pin, level(port, pin), &mut out)?;
        let dir = read_direction(port, pin, &mut direction, &mut out)?;
        out(format!(
            "gpio[{}][{:2}] -> 0x{value:02X} {dir}",
            port as u8, pin as u8
        ))?;
        Ok(())
    })
}

/// Read directions alone for `airspy_gpiodir`.
pub fn dump_directions(
    scope: ReadScope,
    mut direction: impl FnMut(GpioPort, GpioPin) -> Result<u8, Error>,
    mut out: impl FnMut(String) -> io::Result<()>,
) -> Result<(), OperationError> {
    dump_scope(scope, &mut |port, pin| {
        let dir = read_direction(port, pin, &mut direction, &mut out)?;
        out(format!("gpiodir[{}][{:2}] -> {dir}", port as u8, pin as u8))?;
        Ok(())
    })
}

fn read_direction(
    port: GpioPort,
    pin: GpioPin,
    direction: &mut impl FnMut(GpioPort, GpioPin) -> Result<u8, Error>,
    out: &mut impl FnMut(String) -> io::Result<()>,
) -> Result<&'static str, OperationError> {
    // dump_port_pin in airspy_gpio.c and airspy_gpiodir.c tests value == 1.
    const DIRECTION_OUTPUT: u8 = 1;
    let value = read_pin("airspy_gpiodir_read", port, pin, direction(port, pin), out)?;
    Ok(if value == DIRECTION_OUTPUT {
        "out(1)"
    } else {
        "in(0)"
    })
}

fn read_pin(
    operation: &str,
    port: GpioPort,
    pin: GpioPin,
    result: Result<u8, Error>,
    out: &mut impl FnMut(String) -> io::Result<()>,
) -> Result<u8, OperationError> {
    let err = match result {
        Ok(value) => return Ok(value),
        Err(err) => err,
    };
    out(format!(
        "{operation}() failed at port {} pin {}: {} ({})",
        port as u8,
        pin as u8,
        err.name(),
        err.code()
    ))?;
    Err(err.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpio_cli::{GpioMode, GpioOp, ReplayOutcome, replay_ops};

    // Independent of the Rust tables. Both C tools define PORT_NUM_MIN
    // through PORT_NUM_MAX as 0..=7 and PIN_NUM_MIN through PIN_NUM_MAX
    // as 0..=31 (airspy_gpio.c and airspy_gpiodir.c, lines 38–42).
    const PORT_COUNT: usize = 8;
    const PINS_PER_PORT: usize = 32;
    const TOTAL_PINS: usize = PORT_COUNT * PINS_PER_PORT;

    #[test]
    fn port_dumps_stop_before_reading_past_a_failed_level() {
        for failed in [GpioPin::Pin0, GpioPin::Pin16, GpioPin::Pin31] {
            let mut directions = Vec::new();
            let mut lines = Vec::new();
            let result = dump_levels(
                ReadScope::Port(GpioPort::Port2),
                |_, pin| {
                    if pin == failed {
                        Err(Error::Busy)
                    } else {
                        Ok(1)
                    }
                },
                |_, pin| {
                    directions.push(pin);
                    Ok(0)
                },
                |line| {
                    lines.push(line);
                    Ok(())
                },
            );
            assert!(matches!(result, Err(OperationError::Device(Error::Busy))));
            assert_eq!(directions, GPIO_PINS[..failed as usize]);
            assert_eq!(lines.len(), failed as usize + 1);
            assert_eq!(
                lines[failed as usize],
                format!(
                    "airspy_gpio_read() failed at port 2 pin {}: AIRSPY_ERROR_BUSY (-6)",
                    failed as u8
                )
            );
        }
    }

    #[test]
    fn both_dumps_report_direction_errors_without_partial_rows() {
        let scope = ReadScope::Port(GpioPort::Port2);
        for failed in [GpioPin::Pin0, GpioPin::Pin16, GpioPin::Pin31] {
            let direction = |_, pin| {
                if pin == failed {
                    Err(Error::NotFound)
                } else {
                    Ok(1)
                }
            };
            let mut levels = Vec::new();
            let mut directions = Vec::new();
            let result = dump_levels(
                scope,
                |_, _| Ok(1),
                direction,
                |line| {
                    levels.push(line);
                    Ok(())
                },
            );
            assert!(matches!(
                result,
                Err(OperationError::Device(Error::NotFound))
            ));
            let result = dump_directions(scope, direction, |line| {
                directions.push(line);
                Ok(())
            });
            assert!(matches!(
                result,
                Err(OperationError::Device(Error::NotFound))
            ));
            for lines in [levels, directions] {
                assert_eq!(lines.len(), failed as usize + 1);
                assert_eq!(
                    lines[failed as usize],
                    format!(
                        "airspy_gpiodir_read() failed at port 2 pin {}: AIRSPY_ERROR_NOT_FOUND (-5)",
                        failed as u8
                    )
                );
            }
        }
    }

    #[test]
    fn only_a_complete_dump_allows_a_later_write() {
        for include_level in [true, false] {
            check_dump_then_write(include_level, None);
            check_dump_then_write(include_level, Some((GpioPort::Port0, GpioPin::Pin31)));
            check_dump_then_write(include_level, Some((GpioPort::Port1, GpioPin::Pin16)));
        }
    }

    fn check_dump_then_write(include_level: bool, failure: Option<(GpioPort, GpioPin)>) {
        let ops = [
            GpioOp::Read,
            GpioOp::Port("2".into()),
            GpioOp::Pin("10".into()),
            GpioOp::Write("1".into()),
        ];
        let mut reads = Vec::new();
        let mut writes = Vec::new();
        let mut direction = |port, pin| {
            reads.push((port, pin));
            if failure == Some((port, pin)) {
                Err(Error::NotFound)
            } else {
                Ok(0)
            }
        };
        let outcome = replay_ops(
            &ops,
            if include_level {
                GpioMode::Levels
            } else {
                GpioMode::Directions { force: true }
            },
            || Ok(Some(())),
            |(), scope| {
                if include_level {
                    dump_levels(scope, |_, _| Ok(1), &mut direction, |_| Ok(()))
                } else {
                    dump_directions(scope, &mut direction, |_| Ok(()))
                }
            },
            |(), port, pin, value| {
                writes.push((port, pin, value));
                Ok(())
            },
            |_| Ok(()),
        )
        .expect("output");
        if let Some((port, pin)) = failure {
            assert_eq!(outcome, ReplayOutcome::Failed);
            assert_eq!(writes, []);
            assert_eq!(
                reads.len(),
                port as usize * PINS_PER_PORT + pin as usize + 1
            );
            assert_eq!(reads.last(), Some(&(port, pin)));
        } else {
            assert_eq!(outcome, ReplayOutcome::Completed);
            assert_eq!(writes, [(GpioPort::Port2, GpioPin::Pin10, 1)]);
            assert_eq!(reads.len(), TOTAL_PINS);
        }
    }

    #[test]
    fn single_pin_dumps_keep_the_c_output_format() {
        let mut lines = Vec::new();
        let scope = ReadScope::PortPin(GpioPort::Port0, GpioPin::Pin0);
        dump_levels(
            scope,
            |_, _| Ok(1),
            |_, _| Ok(0),
            |line| {
                lines.push(line);
                Ok(())
            },
        )
        .expect("level");
        dump_directions(
            scope,
            |_, _| Ok(0),
            |line| {
                lines.push(line);
                Ok(())
            },
        )
        .expect("direction");
        let scope = ReadScope::PortPin(GpioPort::Port3, GpioPin::Pin12);
        dump_levels(
            scope,
            |_, _| Ok(0),
            |_, _| Ok(1),
            |line| {
                lines.push(line);
                Ok(())
            },
        )
        .expect("level");
        dump_directions(
            scope,
            |_, _| Ok(1),
            |line| {
                lines.push(line);
                Ok(())
            },
        )
        .expect("direction");
        assert_eq!(
            lines,
            [
                "gpio[0][ 0] -> 0x01 in(0)",
                "gpiodir[0][ 0] -> in(0)",
                "gpio[3][12] -> 0x00 out(1)",
                "gpiodir[3][12] -> out(1)"
            ]
        );
    }

    #[test]
    fn successful_dumps_visit_exactly_the_selected_pins_in_order() {
        assert_eq!(GPIO_PORTS.len(), PORT_COUNT);
        assert_eq!(GPIO_PINS.len(), PINS_PER_PORT);
        assert_eq!(GPIO_PORTS.last(), Some(&GpioPort::Port7));
        assert_eq!(GPIO_PINS.last(), Some(&GpioPin::Pin31));

        let mut calls = Vec::new();
        dump_scope(ReadScope::All, &mut |port, pin| {
            calls.push((port, pin));
            Ok(())
        })
        .expect("all pins");
        assert_eq!(calls.len(), TOTAL_PINS);
        for (index, (port, pin)) in calls.into_iter().enumerate() {
            assert_eq!(port as usize, index / PINS_PER_PORT);
            assert_eq!(pin as usize, index % PINS_PER_PORT);
        }

        let mut single = Vec::new();
        let result = dump_scope(
            ReadScope::PortPin(GpioPort::Port3, GpioPin::Pin9),
            &mut |port, pin| {
                single.push((port, pin));
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(single, [(GpioPort::Port3, GpioPin::Pin9)]);
    }
}
