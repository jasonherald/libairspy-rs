# libairspy-rs

Pure-Rust port of [libairspy] — USB driver for the Airspy R2 / Mini
software-defined radio receivers, with no C library dependency.

A faithful port: USB wire behavior, sample-pipeline semantics, and DSP
output match the original C library (the IQ converters are bit-exact
against golden vectors from the C implementation), behind an idiomatic
Rust surface — RAII device handles, `Result`-based errors, typed enums,
and callback/`Iterator`/`Stream` sample delivery. Async integrations
for tokio and smol are opt-in via feature flags; the sync path needs no
features and no `unsafe`.

The original 10 device tests passed on an Airspy R2 with both rc10-0 and rc10-6
firmware. Three-second captures sustained 9.970–9.975 MSPS with zero
reported drops.

## Getting started

Use Rust 1.95 or newer. The driver uses [`nusb`](https://crates.io/crates/nusb)
for USB access.

```toml
[dependencies]
libairspy-rs = "0.3.1"
```

An R2 can retain automatic gain control (AGC) across applications.
For manual reception, use `device.set_manual_gain(lna, mixer, vga)?`
to disable both AGCs and apply the three gains. The linearity and
sensitivity presets also disable both AGCs. Individual gain setters
leave the AGC modes unchanged.

## Selecting a sample rate

Choose the sample type first, then read `device.samplerates()`. Each
entry gives the output rate for that format. Real and RAW rates are
twice the IQ rates at the same index.

With 0.3.1, pass the zero-based index to `device.set_samplerate()` for
real and RAW formats. Its literal lookup uses the undoubled IQ table.
The development branch matches literal Hz from 1,000,000 upward against
the active format's rates. Smaller values must be valid table indices
in the range 0–63. Use `device.select_samplerate(request)?` to set the
rate and get the selected output Hz in one call.

Off-table requests must fit the firmware's 16-bit ADC rate in whole kHz.
That allows multiples of 500 Hz up to 32,767,500 Hz for IQ or multiples
of 1,000 Hz up to 65,535,000 Hz for real and RAW. These limits describe
the USB encoding. The radio must also support the requested rate.

On the development branch, all open methods validate the rate table
before configuring packing. If discovery fails, `device.samplerates()`
returns an empty list. Use `device.try_samplerates()?` to get the
original transfer error, `Error::TransferLengthMismatch` for a short
reply, `Error::InvalidSamplerateCount` for a count outside 1–64 or
`Error::InvalidSamplerate` for a zero IQ rate or one that would
overflow when doubled. Rate selection and RX startup return the same
error before any further USB requests. Dropping a handle with a failed
probe releases it without sending receiver OFF. Explicit `stop_rx()`
remains available for maintenance. Reopen the device to retry.

Diagnostics and verified maintenance remain available after a failed
probe. `Device::open_verified` wraps claim and board identity read errors
in `SelectionError::Device` and reports a serial mismatch as
`SelectionError::Mismatch`. Once the open succeeds, `try_samplerates()`
returns rate errors directly, for example
`Err(Error::InvalidSamplerateCount { count })`.

The [rc3 release](https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc3/common/airspy_commands.h#L40-L42)
uses fixed IQ rates of 10 and 2.5 MHz. The query arrived in
[rc4](https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc4/airspy_m0/airspy_usb_req.c#L733-L767).
Only a stalled count query followed by a complete, NUL-terminated rc3
version enables the fixed table. Check `device.samplerates_inferred()`
to tell when the driver used it. The packing check also requires a
complete version to recognize pre-rc6 firmware. Version 0.3.1 assumes
the fixed rates on any query error.

Before creating a capture file, call `device.prepare_rx()?` to confirm
receiver shutdown and the wire format. It returns `true` for packed
samples and `false` for unpacked. An unknown mode triggers a retry of
the unpacked default. `start_rx()` reuses a confirmed shutdown until
it attempts to enable RX. Explicit `stop_rx()` still requests OFF.
Enabling RX and starting the workers can still fail after preparation.

## Starting RX

On the development branch, `start_rx`, `rx_blocks`, `rx_stream_tokio`
and `rx_stream_smol` wait for the reader to open the bulk endpoint and
queue 16 transfers. The async constructors do this before the first poll.
Startup checks the initial batch's immediately available completions in
order and keeps early samples for normal delivery. It does not wait for
the first block.
The USB library reports submission failures through ordered completions.
Errors behind a pending transfer or arriving later follow the running
stream's retry and stop policy.

If setup fails after enabling RX, the driver joins both workers if started,
attempts receiver OFF and returns the original error. Check `stop_rx()?`
to confirm shutdown before maintenance. Version 0.3.1 can report startup
success even if opening the endpoint fails.

## SPI flash

Keep raw reads and writes to 1–256 bytes per request, entirely within
the 1 MiB flash. Check the full range before splitting a larger buffer.
Numbered erases are limited to sectors 2 through 13 on supported firmware.
Sector 2 holds calibration. Back up the radio before programming and
verify writes by reading the bytes back.

Call `device.stop_rx()?` before writing or erasing on each new handle
and again after RX, even after an automatic stop. Keep exclusive access
to the handle throughout programming and verification.

Version 0.3.1 leaves these checks to the caller. The development branch
adds [range validation and a chunked read example](https://github.com/jasonherald/libairspy-rs/blob/main/crates/libairspy/src/spiflash.rs)
and returns `Error::Busy` for overlapping flash requests or attempts to
modify flash before the driver confirms RX shutdown.

## License

`BSD-3-Clause AND MIT` — BSD-3-Clause matching upstream
libairspy, MIT for the IQ converters ported from the last all-MIT
upstream revision. See the repository
[NOTICE](https://github.com/jasonherald/libairspy-rs/blob/main/NOTICE)
for upstream attribution.

[libairspy]: https://github.com/airspy/airspyone_host
