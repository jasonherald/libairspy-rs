//! Peripheral register access, ported from `airspy.c`:
//! si5351c / R820T register I/O and the GPIO surface.
//!
//! The `airspy_config_read` / `airspy_config_write` declarations in
//! `airspy.h` have **no implementation anywhere in the reference
//! revision** (nothing in `airspy.c` or the tools references them), so
//! this port omits them rather than inventing wire behavior.

use crate::commands::{Command, GpioPin, GpioPort, R820T_REGISTER_MAX, R820T_WRITE_MIN};
use crate::device::Device;
use crate::error::{Error, Result};
use crate::transfer::NO_WVALUE;

/// Number of pin bits below the port in airspy.c's `port_pin`.
const GPIO_PORT_SHIFT: u8 = 5;

/// Both GPIO write handlers in the firmware's `airspy_m0/airspy_usb_req.c`
/// require `value < 2`.
const GPIO_VALUE_MAX: u8 = 1;

/// Pack `port << 5 | pin` (the `port_pin` computation shared by every
/// GPIO function in airspy.c).
fn port_pin(port: GpioPort, pin: GpioPin) -> u16 {
    u16::from((port as u8) << GPIO_PORT_SHIFT | pin as u8)
}

impl Device {
    /// Read one register-style byte: the IN pattern with the register
    /// (or port/pin) in `wIndex`, returning the byte (`result < 1` →
    /// the libusb error, as in C).
    fn in_byte(&self, command: Command, index: u16) -> Result<u8> {
        let mut value = [0u8; 1];
        let n = self.vendor_in(command, NO_WVALUE, index, &mut value)?;
        if n < value.len() {
            return Err(Error::TransferLengthMismatch {
                expected: value.len(),
                actual: n,
            });
        }
        Ok(value[0])
    }

    /// Write an si5351c clock-generator register
    /// (`airspy_si5351c_write`).
    pub fn si5351c_write(&self, register: u8, value: u8) -> Result<()> {
        self.out_setter(
            Command::Si5351cWrite,
            u16::from(value),
            u16::from(register),
            &[],
        )
    }

    /// Read an si5351c clock-generator register
    /// (`airspy_si5351c_read`).
    pub fn si5351c_read(&self, register: u8) -> Result<u8> {
        self.in_byte(Command::Si5351cRead, u16::from(register))
    }

    /// Write an R820T tuner register (`airspy_r820t_write`).
    ///
    /// Registers 5–31 ([`R820T_WRITE_MIN`] through [`R820T_REGISTER_MAX`])
    /// accept a full byte. Other addresses return [`Error::InvalidParam`]
    /// without a USB transfer. Coordinate raw writes with gain and AGC
    /// updates on a shared device.
    pub fn r820t_write(&self, register: u8, value: u8) -> Result<()> {
        if !(R820T_WRITE_MIN..=R820T_REGISTER_MAX).contains(&register) {
            return Err(Error::InvalidParam);
        }
        self.out_setter(
            Command::R820tWrite,
            u16::from(value),
            u16::from(register),
            &[],
        )
    }

    /// Read an R820T tuner register (`airspy_r820t_read`).
    ///
    /// Registers 0–31 are readable. Addresses above [`R820T_REGISTER_MAX`]
    /// return [`Error::InvalidParam`] without a USB transfer.
    pub fn r820t_read(&self, register: u8) -> Result<u8> {
        if register > R820T_REGISTER_MAX {
            return Err(Error::InvalidParam);
        }
        self.in_byte(Command::R820tRead, u16::from(register))
    }

    fn write_gpio_pin(
        &self,
        command: Command,
        port: GpioPort,
        pin: GpioPin,
        value: u8,
    ) -> Result<()> {
        if value > GPIO_VALUE_MAX {
            return Err(Error::InvalidParam);
        }
        self.out_setter(command, u16::from(value), port_pin(port, pin), &[])
    }

    /// Write a GPIO level (`airspy_gpio_write`). Use 0 for low or 1 for high.
    ///
    /// Other values return [`Error::InvalidParam`] without a USB transfer.
    pub fn gpio_write(&self, port: GpioPort, pin: GpioPin, value: u8) -> Result<()> {
        self.write_gpio_pin(Command::GpioWrite, port, pin, value)
    }

    /// Read a GPIO level (`airspy_gpio_read`; 0 or 1).
    pub fn gpio_read(&self, port: GpioPort, pin: GpioPin) -> Result<u8> {
        self.in_byte(Command::GpioRead, port_pin(port, pin))
    }

    /// Set a GPIO direction (`airspy_gpiodir_write`). Use 0 for input
    /// or 1 for output.
    ///
    /// Other values return [`Error::InvalidParam`] without a USB transfer.
    pub fn gpiodir_write(&self, port: GpioPort, pin: GpioPin, value: u8) -> Result<()> {
        self.write_gpio_pin(Command::GpiodirWrite, port, pin, value)
    }

    /// Read a GPIO direction (`airspy_gpiodir_read`).
    pub fn gpiodir_read(&self, port: GpioPort, pin: GpioPin) -> Result<u8> {
        self.in_byte(Command::GpiodirRead, port_pin(port, pin))
    }
}

#[cfg(test)]
mod tests {
    use crate::commands::{GpioPin, GpioPort};
    use crate::control::tests::mock_device;
    use crate::transport::mock::{ControlCall, wire};

    // Independent of the driver's bounds. REGISTER_NUM_MAX and
    // CONF_R820T_START_REG in airspy_r820t.c.
    const LAST_REGISTER: u8 = 31;
    const FIRST_WRITABLE: u8 = 5;

    #[test]
    fn r820t_rejects_invalid_registers_without_usb() {
        let (transport, device) = mock_device();
        for register in LAST_REGISTER + 1..=u8::MAX {
            let result = device.r820t_read(register);
            assert!(
                matches!(result, Err(crate::Error::InvalidParam)),
                "read {register} returned {result:?}"
            );
        }
        for register in (0..FIRST_WRITABLE).chain(LAST_REGISTER + 1..=u8::MAX) {
            let result = device.r820t_write(register, 0xff);
            assert!(
                matches!(result, Err(crate::Error::InvalidParam)),
                "write {register} returned {result:?}"
            );
        }
        assert_eq!(transport.take_recorded(), []);
    }

    #[test]
    fn r820t_preserves_every_supported_register_address() {
        let (transport, device) = mock_device();
        for register in 0..=LAST_REGISTER {
            // Distinguish register numbers from data even at address zero.
            let value = !register;
            transport.script_reads(vec![Ok(vec![value])]);
            assert_eq!(device.r820t_read(register).expect("read"), value);
            assert_eq!(
                transport.take_recorded(),
                [ControlCall {
                    request_type: wire::VENDOR_IN,
                    request: wire::R820T_READ,
                    value: 0,
                    index: u16::from(register),
                    data: vec![0],
                    timeout: wire::CTRL_TIMEOUT,
                }]
            );
        }
        for register in FIRST_WRITABLE..=LAST_REGISTER {
            let value = !register;
            device.r820t_write(register, value).expect("write");
            assert_eq!(
                transport.take_recorded(),
                [ControlCall {
                    request_type: wire::VENDOR_OUT,
                    request: wire::R820T_WRITE,
                    value: u16::from(value),
                    index: u16::from(register),
                    data: vec![],
                    timeout: wire::CTRL_TIMEOUT,
                }]
            );
        }
    }

    #[test]
    fn si5351c_and_r820t_register_writes() {
        let (transport, device) = mock_device();
        device.si5351c_write(0x10, 0xAB).expect("si");
        device.si5351c_write(0, 0xFF).expect("first si");
        device.si5351c_write(255, 0x00).expect("last si");
        device.r820t_write(0x05, 0xCD).expect("r820t");
        device.r820t_write(31, 0xFF).expect("last r820t");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 5);
        for (c, (req, val, reg)) in calls.iter().zip([
            (wire::SI5351C_WRITE, 0xAB, 0x10),
            (wire::SI5351C_WRITE, 0xFF, 0),
            (wire::SI5351C_WRITE, 0, 255),
            (wire::R820T_WRITE, 0xCD, 0x05),
            (wire::R820T_WRITE, 0xFF, 31),
        ]) {
            assert_eq!(c.request_type, wire::VENDOR_OUT);
            assert_eq!(c.request, req);
            assert_eq!((c.value, c.index), (val, reg));
            assert_eq!(c.data, []);
            assert_eq!(c.timeout, wire::CTRL_TIMEOUT);
        }
    }

    #[test]
    fn si5351c_and_r820t_register_reads() {
        let (transport, device) = mock_device();
        transport.script_reads(vec![
            Ok(vec![0x5A]),
            Ok(vec![0xA5]),
            Ok(vec![0]),
            Ok(vec![4]),
            Ok(vec![31]),
            Ok(vec![255]),
        ]);
        assert_eq!(device.si5351c_read(0x11).expect("si"), 0x5A);
        assert_eq!(device.r820t_read(0x06).expect("r820t"), 0xA5);
        assert_eq!(device.r820t_read(0).expect("first r820t"), 0);
        assert_eq!(device.r820t_read(4).expect("status"), 4);
        assert_eq!(device.r820t_read(31).expect("last r820t"), 31);
        assert_eq!(device.si5351c_read(255).expect("last si"), 255);
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 6);
        for (c, (req, reg)) in calls.iter().zip([
            (wire::SI5351C_READ, 0x11),
            (wire::R820T_READ, 0x06),
            (wire::R820T_READ, 0),
            (wire::R820T_READ, 4),
            (wire::R820T_READ, 31),
            (wire::SI5351C_READ, 255),
        ]) {
            assert_eq!(c.request_type, wire::VENDOR_IN);
            assert_eq!(c.request, req);
            assert_eq!((c.value, c.index), (0, reg));
            assert_eq!(c.data.len(), 1);
            assert_eq!(c.timeout, wire::CTRL_TIMEOUT);
        }
    }

    #[test]
    fn gpio_writes_reject_nonbinary_bytes_without_usb() {
        let (transport, device) = mock_device();
        for value in 2..=u8::MAX {
            let port = GpioPort::Port7;
            let pin = GpioPin::Pin31;
            assert!(
                matches!(
                    device.gpio_write(port, pin, value),
                    Err(crate::Error::InvalidParam)
                ),
                "level {value}"
            );
            assert!(
                matches!(
                    device.gpiodir_write(port, pin, value),
                    Err(crate::Error::InvalidParam)
                ),
                "direction {value}"
            );
            assert_eq!(transport.take_recorded(), [], "value {value}");
        }
    }

    #[test]
    fn rejected_gpio_writes_leave_the_next_usb_error_for_a_valid_write() {
        use crate::Error;
        use nusb::transfer::TransferError;

        let (transport, device) = mock_device();
        let port = GpioPort::Port0;
        let pin = GpioPin::Pin0;
        transport.script_writes(vec![
            Err(TransferError::Stall),
            Err(TransferError::Disconnected),
        ]);
        assert!(matches!(
            device.gpio_write(port, pin, 2),
            Err(Error::InvalidParam)
        ));
        assert!(matches!(
            device.gpio_write(port, pin, 0),
            Err(Error::Transfer(TransferError::Stall))
        ));
        assert!(matches!(
            device.gpiodir_write(port, pin, u8::MAX),
            Err(Error::InvalidParam)
        ));
        assert!(matches!(
            device.gpiodir_write(port, pin, 1),
            Err(Error::Transfer(TransferError::Disconnected))
        ));
        assert_eq!(transport.take_recorded().len(), 2);
    }

    #[test]
    fn gpio_writes_preserve_binary_values_and_address_boundaries() {
        let (transport, device) = mock_device();
        // Independent wIndex expectations from airspy.c's port_pin layout.
        for (port, pin, index) in [
            (GpioPort::Port0, GpioPin::Pin0, 0x00),
            (GpioPort::Port0, GpioPin::Pin31, 0x1F),
            (GpioPort::Port1, GpioPin::Pin0, 0x20),
            (GpioPort::Port7, GpioPin::Pin31, 0xFF),
        ] {
            for value in [0, 1] {
                device.gpio_write(port, pin, value).expect("level");
                device.gpiodir_write(port, pin, value).expect("direction");
                let calls = transport.take_recorded();
                assert_eq!(calls.len(), 2);
                for (call, request) in calls.iter().zip([wire::GPIO_WRITE, wire::GPIODIR_WRITE]) {
                    assert_eq!(call.request_type, wire::VENDOR_OUT);
                    assert_eq!(call.request, request);
                    assert_eq!((call.value, call.index), (u16::from(value), index));
                    assert_eq!(call.data, []);
                    assert_eq!(call.timeout, wire::CTRL_TIMEOUT);
                }
            }
        }
    }

    #[test]
    fn gpio_surface_encodes_port_pin() {
        let (transport, device) = mock_device();
        transport.script_reads(vec![Ok(vec![1]), Ok(vec![0])]);
        device
            .gpio_write(GpioPort::Port2, GpioPin::Pin7, 1)
            .expect("write");
        assert_eq!(
            device
                .gpio_read(GpioPort::Port2, GpioPin::Pin7)
                .expect("read"),
            1
        );
        device
            .gpiodir_write(GpioPort::Port0, GpioPin::Pin31, 1)
            .expect("dir write");
        assert_eq!(
            device
                .gpiodir_read(GpioPort::Port0, GpioPin::Pin31)
                .expect("dir read"),
            0
        );
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 4);
        // Writes are vendor-OUT, reads vendor-IN, all on the shared
        // control timeout.
        for (c, direction) in calls.iter().zip([
            wire::VENDOR_OUT,
            wire::VENDOR_IN,
            wire::VENDOR_OUT,
            wire::VENDOR_IN,
        ]) {
            assert_eq!(c.request_type, direction);
            assert_eq!(c.timeout, wire::CTRL_TIMEOUT);
        }
        // port 2 << 5 | pin 7 = 71; port 0 << 5 | pin 31 = 31.
        assert_eq!(calls[0].request, wire::GPIO_WRITE);
        assert_eq!((calls[0].value, calls[0].index), (1, 71));
        assert_eq!(calls[1].request, wire::GPIO_READ);
        assert_eq!((calls[1].value, calls[1].index), (0, 71));
        assert_eq!(calls[2].request, wire::GPIODIR_WRITE);
        assert_eq!((calls[2].value, calls[2].index), (1, 31));
        assert_eq!(calls[3].request, wire::GPIODIR_READ);
        assert_eq!((calls[3].value, calls[3].index), (0, 31));
    }
}
