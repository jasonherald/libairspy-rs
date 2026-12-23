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
libairspy-rs = "0.4.2"
```

If your application uses `"0.4.0"` or `"0.4.1"`, run
`cargo update -p libairspy-rs --precise 0.4.2` to update the lockfile.
Since 0.4.2, `Device::gpio_write` and `Device::gpiodir_write` reject
values other than 0 or 1 with `Error::InvalidParam` before USB I/O.

### Migrating from 0.3.x

Update the version requirement in `Cargo.toml`. Existing `"0.3"`
requirements stay on the previous series.

- Keep a mutable device handle and call `device.stop_rx()?` before
  writing or erasing flash, even immediately after opening. Otherwise
  the driver returns `Error::Busy`. Split larger transfers as described
  under [SPI flash](#spi-flash).
- Choose the sample type before setting a rate. Remove any workaround
  that halved literal Hz for real or RAW output. Handle errors from
  `device.try_samplerates()?` and the RX constructor.
- If your app uses the Tokio runtime, enable the appropriate runtime
  feature on your own Tokio dependency. The driver only needs `sync`.

### Manual gain

An R2 can retain automatic gain control (AGC) across applications.
For manual reception, use `device.set_manual_gain(lna, mixer, vga)?`
to disable both AGCs and apply the three gains. The linearity and
sensitivity presets also disable both AGCs. Individual gain setters
leave the AGC modes unchanged.

## Selecting a sample rate

Choose the sample type first, then read `device.samplerates()`. Each
entry gives the output rate for that format. Real and RAW rates are
twice the IQ rates at the same index.

Since 0.4.0, `device.set_samplerate()` matches literal Hz from 1,000,000
upward against the active format's rates. Smaller values must be valid
zero-based table indices in the range 0–63. Use
`device.select_samplerate(request)?` to set the rate and get the
selected output Hz in one call.

Off-table requests must fit the firmware's 16-bit ADC rate in whole kHz.
That allows multiples of 500 Hz up to 32,767,500 Hz for IQ or multiples
of 1,000 Hz up to 65,535,000 Hz for real and RAW. These limits describe
the USB encoding. The radio must also support the requested rate.

All open methods validate the rate table before configuring packing.
If discovery fails, `device.samplerates()`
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
complete version to recognize pre-rc6 firmware.

Before creating a capture file, call `device.prepare_rx()?` to confirm
receiver shutdown and the wire format. It returns `true` for packed
samples and `false` for unpacked. An unknown mode triggers a retry of
the unpacked default. `start_rx()` reuses a confirmed shutdown until
it attempts to enable RX. Explicit `stop_rx()` still requests OFF.
Enabling RX and starting the workers can still fail after preparation.

## Starting RX

`start_rx`, `rx_blocks`, `rx_stream_tokio` and `rx_stream_smol`
wait for the reader to open the bulk endpoint and
queue 16 transfers. The async constructors do this before the first poll.
Startup checks the initial batch's immediately available completions in
order and keeps early samples for normal delivery. It does not wait for
the first block.

The USB library reports submission failures through ordered completions.
Errors behind a pending transfer or arriving later follow the running
stream's retry and stop policy.

If setup fails after enabling RX, the driver joins both workers if started,
attempts receiver OFF and returns the original error. Check `stop_rx()?`
to confirm shutdown before maintenance.

### Why RX ended

Version 0.4.1 added `rx_termination()` to the device, blocking iterator,
Tokio stream and smol stream. After a successful start, the method
returns `None` until a stop cause is recorded. It works even if the sample
channel is full or the iterator or stream has already returned `None`.

For example, a radio app can check for a USB disconnect after the
blocking iterator ends.

```rust
use libairspy_rs::{Device, Result, RxStopReason, TransferError};

fn was_disconnected(device: &mut Device) -> Result<bool> {
    let mut blocks = device.rx_blocks()?;
    for block in &mut blocks {
        // Process the owned samples here.
        drop(block);
    }
    Ok(matches!(
        blocks.rx_termination().map(|end| end.reason),
        Some(RxStopReason::Transfer(TransferError::Disconnected))
    ))
}
```

`Requested` means the application stopped RX or dropped an adapter.
`Callback` means the callback returned `false`. `ReaderPanicked` and
`ConsumerPanicked` identify which worker unwound. `Transfer`
carries the fatal USB error. `RetryLimit` carries the last timeout,
short transfer or retryable USB error. The first recorded reason wins.

Buffered samples and cleanup can outlast the first report. Drop the
adapter or call `device.stop_rx()` after callback streaming, then read
`device.rx_termination()` again for the final `worker_panicked`,
`receiver_off_error` and
`drain_timed_out` fields. The first OFF error remains visible even if a
retry succeeds. If `prepare_rx()` joins the previous stream, its OFF
confirmation also counts as cleanup for that stream. A successful new
start clears the previous report.
Startup errors come directly from the constructor and leave the last
successfully started stream's report intact.

### Stopping callback streams

Return `false` from the callback to cancel. Let the device owner call
`stop_rx()` to join the workers. Calling `stop_rx()` inside the callback
requests cancellation and returns `Error::Busy`. Calling `prepare_rx()`
or restarting from that callback also returns `Error::Busy`.
Dropping the device inside the callback lets the reader attempt OFF
asynchronously. Keep the device with its owner and check `stop_rx()`
when you need to confirm shutdown.

Keep the callback independent of the device lock. Stopping, preparing,
restarting or dropping the device can wait for the callback to finish.
Release any locks it needs first, and never wait for shutdown inside
the callback. For example, share an atomic cancellation flag with the
callback and keep the device on its owner thread.

If a worker panics, the operation that joins it (`stop_rx()`, `prepare_rx()`
or a subsequent start) returns `Error::StreamingThread`. The report sets
`worker_panicked` even when another stop cause was recorded first or an
adapter joined the workers during drop. Check the report for any OFF
failure, then retry `stop_rx()` to confirm shutdown before maintenance.

## SPI flash

Keep raw reads and writes to 1–256 bytes per request, entirely within
the 1 MiB flash. Check the full range before splitting a larger buffer.
Numbered erases are limited to sectors 2 through 13 on supported firmware.
Sector 2 holds calibration. Back up the radio before programming and
verify writes by reading the bytes back.

Call `device.stop_rx()?` before writing or erasing on each new handle
and again after RX, even after an automatic stop. Keep exclusive access
to the handle throughout programming and verification.

The driver returns `Error::Busy` for overlapping flash requests or
attempts to modify flash before the driver confirms RX shutdown.
See [range validation and a chunked read example](https://docs.rs/libairspy-rs/0.4.2/libairspy_rs/spiflash/index.html).

## License

`BSD-3-Clause AND MIT` — BSD-3-Clause matching upstream
libairspy, MIT for the IQ converters ported from the last all-MIT
upstream revision. See the repository
[NOTICE](https://github.com/jasonherald/libairspy-rs/blob/main/NOTICE)
for upstream attribution.

[libairspy]: https://github.com/airspy/airspyone_host
