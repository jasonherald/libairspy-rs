//! Peripheral register access, ported from `airspy.c`:
//! si5351c / R820T register I/O and the GPIO surface.
//!
//! The `airspy_config_read` / `airspy_config_write` declarations in
//! `airspy.h` have **no implementation anywhere in the reference
//! revision** (nothing in `airspy.c` or the tools references them), so
//! this port omits them rather than inventing wire behavior.

use crate::commands::{Command, GpioPin, GpioPort};
use crate::device::Device;
use crate::error::{Error, Result};
use crate::transfer::NO_WVALUE;

/// Bits the port number occupies above the pin in the `port_pin`
/// packing — the `((uint8_t)port) << 5` shift shared by every GPIO
/// function in airspy.c.
const GPIO_PORT_SHIFT: u8 = 5;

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
    pub fn r820t_write(&self, register: u8, value: u8) -> Result<()> {
        self.out_setter(
            Command::R820tWrite,
            u16::from(value),
            u16::from(register),
            &[],
        )
    }

    /// Read an R820T tuner register (`airspy_r820t_read`).
    pub fn r820t_read(&self, register: u8) -> Result<u8> {
        self.in_byte(Command::R820tRead, u16::from(register))
    }

    /// Read a GPIO level (`airspy_gpio_read`; 0 or 1).
    pub fn gpio_read(&self, port: GpioPort, pin: GpioPin) -> Result<u8> {
        self.in_byte(Command::GpioRead, port_pin(port, pin))
    }

    /// Set a GPIO direction (`airspy_gpiodir_write`; 0 = input,
    /// 1 = output).
    pub fn gpiodir_write(&self, port: GpioPort, pin: GpioPin, value: u8) -> Result<()> {
        self.out_setter(
            Command::GpiodirWrite,
            u16::from(value),
            port_pin(port, pin),
            &[],
        )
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
    use crate::transport::mock::wire;

    #[test]
    fn si5351c_and_r820t_register_writes() {
        let (transport, device) = mock_device();
        device.si5351c_write(0x10, 0xAB).expect("si");
        device.r820t_write(0x05, 0xCD).expect("r820t");
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 2);
        for (c, (req, val, reg)) in calls.iter().zip([
            (wire::SI5351C_WRITE, 0xAB, 0x10),
            (wire::R820T_WRITE, 0xCD, 0x05),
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
        transport.script_reads(vec![Ok(vec![0x5A]), Ok(vec![0xA5])]);
        assert_eq!(device.si5351c_read(0x11).expect("si"), 0x5A);
        assert_eq!(device.r820t_read(0x06).expect("r820t"), 0xA5);
        let calls = transport.take_recorded();
        assert_eq!(calls.len(), 2);
        for (c, (req, reg)) in calls
            .iter()
            .zip([(wire::SI5351C_READ, 0x11), (wire::R820T_READ, 0x06)])
        {
            assert_eq!(c.request_type, wire::VENDOR_IN);
            assert_eq!(c.request, req);
            assert_eq!((c.value, c.index), (0, reg));
            assert_eq!(c.data.len(), 1);
            assert_eq!(c.timeout, wire::CTRL_TIMEOUT);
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
