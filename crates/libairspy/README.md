# libairspy-rs

Pure-Rust port of [libairspy] — USB driver for the Airspy R2 / Mini
software-defined radio receivers, with no C library dependency.

The driver delivers samples through callbacks, a blocking iterator or
optional Tokio and smol streams. Both stock IQ converters match the C
test vectors bit for bit. See [differences from the C API](#differences-from-the-c-api)
before migrating an application.

The original 10 device tests passed on an Airspy R2 with both rc10-0 and rc10-6
firmware. Three-second captures sustained 9.970–9.975 MSPS with zero
reported drops.

## Getting started

Use Rust 1.95 or newer. The driver uses [`nusb`](https://crates.io/crates/nusb)
for USB access.

```toml
[dependencies]
libairspy-rs = "0.4.8"
```

For an existing compatible 0.4.x requirement, run
`cargo update -p libairspy-rs --precise 0.4.8` to update the lockfile.

### Updating from an earlier 0.4.x release

0.4.8 adds API and removes none, so existing code compiles unchanged.
New is `device()` on the blocking iterator and on the three async
streams, so that you can
[retune or change gain while you pull blocks](#retuning-while-pulling-blocks).
Two changes can reach existing code. `Error::Usb` and
`Error::Transfer` no longer return the `nusb` error that they carry
from `source()`, so a report that walks the error chain prints it
once: [match the variant](#showing-errors-to-a-user) if you took it
from there. `Error::name()` returns `AIRSPY_ERROR_UNSUPPORTED` for
`Error::Unsupported`, where it returned `airspy unknown error`. A stop
no longer relies on the radio to end the reader's wait: `stop_rx`
wakes the reader itself. `Error::NoMem`, `Error::StreamingStopped` and
`Error::Other`, which the driver never returns, are to be removed in
0.5.0.

0.4.7 left the API as it was. One behaviour changed: a
[flash request](#spi-flash) waits up to five seconds for an answer,
where it waited 500 ms. The firmware answers the request that follows
an erase only when the erase has finished, so a write could time out
behind it. A radio that stops answering during a flash request is
reported after five seconds.

0.4.6 added API and removed none. One behaviour changed:
`Device::open_verified` reports its failures through
[new `SelectionError` variants](#when-a-verified-open-fails) that name
the stage and the radio. A `match` arm for `SelectionError::Device` or
`SelectionError::Unidentified` no longer receives them. Also new in
0.4.6 are
[`Error::kind()` and `Error::message()`](#showing-errors-to-a-user),
the [tuning range and gain limits](#tuning-and-gain-limits) as constants
and a [simulated radio](#testing-without-a-radio) for your tests.

0.4.5 changed only the CLI tools in the workspace. Its driver is the
same as in 0.4.4.

In 0.4.4, [async startup and shutdown](#async-startup-and-shutdown)
are available with either `tokio` or `smol`. Existing constructors keep
their synchronous startup behavior. After shutdown, check
[`device.rx_termination()`](#why-rx-ended) for the run's total
`dropped_samples`, including overruns after the final callback.

If you are updating from 0.4.0–0.4.2, also review the changes in 0.4.3.

- If you restore a [tuner register dump](#tuner-registers), skip the
  read-only status registers 0–4. Write only registers 5–31.
- Handle USB errors from `Device::open()` and `Device::open_serial(0)`
  when all candidates fail. An empty scan returns `Error::NotFound`.
  For a nonzero serial, `Error::AmbiguousSerial` means multiple radios
  report that serial. Disconnect the other matches before retrying.
- Use `Device::open_available()` to inventory available radios in one
  scan. It opens the first radio immediately and claims others as you
  advance the iterator.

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

## Receiving samples

The [crate documentation][guide] includes a complete capture of up to
eight IQ blocks. The examples compile as Rust doctests without opening
USB. Running the capture yourself requires an accessible radio.

1. Choose the receiver. `Device::open()` and `Device::open_serial(0)`
   select the first available device. For a specific radio, pass a
   nonzero serial from `list_devices()`. A duplicate match returns
   `Error::AmbiguousSerial` before any interface is claimed.
   [`Device::open_verified`][verified] also requires every candidate to
   be identifiable and compares the selected serial with the board's reply.
2. Set the sample type, [select a rate][rate], tune in Hz and set the
   gain and bias power explicitly. A radio can retain settings across
   applications. Stopping RX or dropping the device does **not** switch
   off the bias tee. After any attempt to enable it, request OFF with
   `device.set_rf_bias(false)` and check the result on every exit path.
3. Pick a delivery method. [`rx_blocks`][blocks] yields owned blocks.
   `.take(8)` bounds the number of blocks but each read can wait.
   [`start_rx`][callback] lends samples to a callback on the consumer
   thread. Keep it short. Copy any samples you need to retain and avoid
   blocking sends or disk I/O. See [callback shutdown](#stopping-callback-streams).
4. Check [`rx_termination`][termination] after shutdown. A successful
   stop alone cannot tell you whether RX ended early.

### Async startup and shutdown

Enable either [`tokio`][tokio] or [`smol`][smol]. Both provide
`device.rx_stream_async().await`. The stream borrows the configured
device exclusively. A dedicated thread handles USB setup, receiver OFF
and worker joins. Both features use `async-channel` for this path.
Your application supplies the executor and `futures-core = "0.3"` for
the `Stream` trait.

```rust
use futures_core::Stream;
use libairspy_rs::{Device, Result, RxTermination, reader::OwnedTransfer};
use std::{future::poll_fn, pin::Pin};

async fn read_one(device: &mut Device) -> Result<(Option<OwnedTransfer>, Option<RxTermination>)> {
    let mut stream = device.rx_stream_async().await?;
    let block = poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await;
    stream.shutdown().await?;
    Ok((block, device.rx_termination()))
}
```

Dropping the stream or cancelling startup or shutdown requests background
cleanup. Call `device.finish_async_rx().await` to collect the result before
checking the final report, changing sample type or packing, or performing
maintenance. Both format setters stay busy through cleanup even when
`is_streaming()` already reports that delivery has stopped.
An immediate async restart waits for that cleanup and returns any pending
error before attempting another start. On failure the owner thread waits
until you collect the result or drop the device. A synchronous `stop_rx()`
collects pending cleanup and sends a fresh receiver OFF request, even
when the background request succeeded. Dropping
the device with cleanup pending delegates the final OFF retry and
interface release to the background thread.

`rx_stream_tokio()` and `rx_stream_smol()` still block during construction
and drop. Device open, configuration, `prepare_rx()`, [`stop_rx()`][stop] and
ordinary device destruction can also block. Keep those operations off
the executor. Stop a synchronous callback session before switching APIs.

### Retuning while pulling blocks

The blocking iterator and the three async streams borrow the device
mutably until they are dropped or shut down. Each has a `device()` method
that reaches the device meanwhile. `set_freq`, the gain, AGC and bias
setters and `select_samplerate` take `&self`, so a scanner can stay with
the pull API.

```rust
use libairspy_rs::Device;

/// Measure `dwell` blocks on each channel in turn, after `settle`
/// blocks that may still hold samples of the channel before.
fn scan(
    device: &mut Device,
    channels: &[u32],
    settle: usize,
    dwell: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut blocks = device.rx_blocks()?;
    for &freq_hz in channels {
        blocks.device().set_freq(freq_hz)?;
        let mut measured = 0;
        for block in blocks.by_ref().skip(settle).take(dwell) {
            // Measure `block.samples` here.
            measured += 1;
        }
        if measured < dwell {
            // RX ended early. Report why, and not a complete scan.
            let end = blocks.rx_termination();
            return Err(format!("RX ended at {freq_hz} Hz: {end:?}").into());
        }
    }
    Ok(())
}
```

Count the blocks, as the example does. `take` yields fewer when RX ends,
and a loop that does not count them reports a complete scan. A complete
scan can still have lost samples, so check [`rx_termination`][termination]
once the adapter is gone.

A `for` loop over the iterator keeps it borrowed until the loop ends.
Reach the device between two loops, as above, or call `next()` in a
`while let` loop. With a stream, call `device()` between two polls.

A setter returns when the radio has answered its requests, and it blocks
its thread until then. Most setters send one request. `set_manual_gain`,
`set_linearity_gain` and `set_sensitivity_gain` send five.

Blocks that were already on their way hold samples from before the
change. Nothing marks them, so the example discards `settle` blocks after
each retune. See [`BlockIter::device`][lend] for the upper bound.

Starting and stopping RX, the sample type and packing take `&mut Device`
and stay out of reach while the adapter lives. Everything that takes
`&self` is in reach, not the setters alone: the register and GPIO calls
and flash reads as well. Flash writes and erases stay refused until RX
is confirmed off. To give other code the samples and nothing more, pass
the adapter as `impl Iterator<Item = OwnedTransfer>` or as
`impl Stream<Item = OwnedTransfer>`, which have no `device()`.

Bias power stays your duty here too. Dropping the adapter stops RX and
leaves the bias tee as it was set.

The C library has no pull API. Its callback leaves the handle free for
these calls, and `device()` gives the pull adapters the same.

### Counting lost samples

The iterator and async streams allocate and copy a sample vector per
block so you can keep it after the callback buffer is reused. Use
`start_rx()` for borrowed samples. A full adapter channel stalls the
consumer just like a slow callback.

The Rust driver keeps eight queue slots available while the consumer
holds one block. [Upstream C](https://github.com/airspy/airspyone_host/blob/bd15be38e91ebaa3e0bebb1e320255bde4ccf059/libairspy/src/airspy.c#L429-L477)
counts the callback's block toward its limit of eight. The extra buffer
lets Rust absorb a longer stall at the cost of up to one block of extra
queueing delay. USB transfers and adapter channels have separate limits.

If the callback holds block 1, the reader can queue blocks 2–9. If the
queue stays full through block 12, it discards blocks 10–12 and keeps
the earlier blocks in order. If space opens for block 13, that block
reports all three losses in [`Transfer::dropped_samples`][drops]. If the
stream stops before block 13 arrives, the callbacks report zero loss.

After shutdown, read `device.rx_termination()` before starting another run.
Its `dropped_samples` field is `None` until the workers join. In both
examples the final total is three blocks, or `Some(196_608)` I/Q pairs
for unpacked IQ. This includes losses attached to queued blocks that never
reached the callback. **Do not add callback counts to this total.**

Both counters use I/Q pairs for IQ and ADC samples for real or RAW,
including 12-bit packing. Only full blocks discarded because the ring
or buffer pool filled count as overruns. Short USB reads, transfer errors,
queued samples skipped during shutdown and application queue losses are
separate. A total of `Some(0)` cannot guarantee a gap-free recording.

### Manual gain

An R2 can retain automatic gain control (AGC) across applications.
For manual reception, use `device.set_manual_gain(lna, mixer, vga)?`
to disable both AGCs and apply the three gains. The linearity and
sensitivity presets also disable both AGCs. Individual gain setters
leave the AGC modes unchanged.

Since 0.4.3, gain and AGC calls on the same device wait for each other.
If a grouped update fails, earlier commands can remain in effect.
Reapply the complete setting to restore a known configuration.

### Tuning and gain limits

`device.set_freq(hz)` sends any frequency to the radio and leaves the
decision to the firmware. To refuse a request first, check it against
one of the two ranges in `libairspy_rs::device`:

- `DOCUMENTED_FREQ_RANGE_HZ` is the range in the [C header][header],
  24 MHz to 1.75 GHz.
- `AIRSPY_RX_FREQ_RANGE_HZ` is the range that the reference `airspy_rx`
  tool accepts, 24 MHz up to but not including 1.9 GHz.

The same module exports the highest value of each gain setter:
`LNA_GAIN_MAX` (14), `MIXER_GAIN_MAX` (15), `VGA_GAIN_MAX` (15),
`LINEARITY_GAIN_MAX` (21) and `SENSITIVITY_GAIN_MAX` (21). The setters
clamp larger values, as the C library does.

### Tuner registers

Use `Device::r820t_read` for registers 0–31 and `Device::r820t_write`
for registers 5–31. The driver rejects unsupported addresses with
`Error::InvalidParam` before USB I/O. Both chips accept byte values
from 0 to 255, and Si5351C addresses still span the full byte range.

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
probe. `Device::open_verified` reports a failed claim as
`SelectionError::Claim`, a failed board identity read as
`SelectionError::Identity` and a serial mismatch as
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

`Device::version_string()` returns display text. A successful zero-byte
read or a leading NUL gives an empty string. Neither enables legacy
rates or packing assumptions. USB failures return `Error::Transfer`.
`Device::board_id()` and `Device::partid_serialno()` require the full
1-byte and 24-byte replies respectively. A short read returns
`Error::TransferLengthMismatch` and cannot verify a radio's serial number.

Before creating a capture file, call `device.prepare_rx()?` to confirm
receiver shutdown and the wire format. It returns `true` for packed
samples and `false` for unpacked. An unknown mode triggers a retry of
the unpacked default. `start_rx()` reuses a confirmed shutdown until
it attempts to enable RX. Explicit `stop_rx()` still requests OFF.
Enabling RX and starting the workers can still fail after preparation.

## Starting RX

`start_rx`, `rx_blocks`, `rx_stream_tokio` and `rx_stream_smol`
wait for the reader to open the bulk endpoint and
queue 16 transfers. The two runtime-specific constructors do this before
the first poll. Awaiting `rx_stream_async()` provides the same readiness
check without blocking the executor on USB.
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

See the [USB disconnect example][termination] for how to distinguish
a disconnect from an application stop.

`Requested` means the application stopped RX or dropped an adapter.
`Callback` means the callback returned `false`. `ReaderPanicked` and
`ConsumerPanicked` identify which worker unwound. `Transfer`
carries the fatal USB error. `RetryLimit` carries the last timeout,
short transfer or retryable USB error. The first recorded reason wins.

On a fatal transfer error or retry exhaustion, `is_streaming()` becomes
false before the reader cancels and drains outstanding USB transfers.
The driver skips blocks still in its sample queue. A callback that passed
the final stop check after conversion can finish, and a pull adapter can
still deliver blocks it already received. Starting RX again waits for the
previous workers to finish.

Await `stream.shutdown()` for `rx_stream_async()`, drop a synchronous
adapter or call `device.stop_rx()` after callback streaming, then read
`device.rx_termination()` again for the final `worker_panicked`,
`receiver_off_error`, `drain_timed_out` and `dropped_samples` fields.
The first OFF error remains visible even if a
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

## Showing errors to a user

`Error` prints the C constant and code in front of each description, as
the C tools do: `AIRSPY_ERROR_NOT_FOUND (-5): device not found`. An
application that shows errors to its user has two more accessors.

`error.message()` is the description alone, here `device not found`.
Print it with `{}` or call `to_string()`. For `Error::Usb` and
`Error::Transfer` it is the text of the USB error, which can contain an
error number of the operating system.

Because that text is already their message, the two variants do not
return the `nusb` error that they carry from `source()`. A report that
walks the error chain, such as anyhow's `{:#}`, prints it once. Match
the variant when you need the `nusb` error itself.

`error.kind()` returns an `ErrorKind`, so that you can choose your own
wording by cause. A radio that another program holds, a missing
permission and an unplugged radio all arrive as `Error::Usb`. Their
kinds differ, and you need no `nusb` type to tell them apart:

```rust
use libairspy_rs::{Error, ErrorKind};

fn advice(error: &Error) -> String {
    match error.kind() {
        ErrorKind::InUse => "Close the other program that uses the radio.".into(),
        ErrorKind::PermissionDenied => "Allow this user to access the radio.".into(),
        ErrorKind::Disconnected => "Plug the radio in again.".into(),
        // More kinds can be added, so keep a fallback.
        _ => error.message().to_string(),
    }
}
```

`ErrorKind::InUse` means that something outside your handle holds the
radio. `ErrorKind::Busy` is a conflict inside your own handle, such as
changing the sample type while RX runs. The other kinds are
`InvalidArgument`, `NotFound`, `Unsupported`, `Rejected` (the radio
stalled a request), `TimedOut`, `Protocol` (an unusable answer),
`Internal` and `Other`.

### When a verified open fails

`Device::open_verified` fails if any connected Airspy cannot be opened
or identified, because that radio could be a second match. Its
`SelectionError` says which stage failed and which radio the failure is
about:

| Variant | Failed stage | Radio |
|---|---|---|
| `Scan` | listing USB devices | none, the whole scan failed |
| `Open` | opening a connected Airspy | `radio` and `role` |
| `SerialRead` | reading its serial descriptor | `radio` and `role` |
| `UnusableSerial` | checking that serial: it is absent, malformed or zero | `radio` and `role` |
| `Claim` | claiming the selected radio | `serial` |
| `Identity` | reading its board identity | `serial` |
| `Mismatch` | comparing both identities | `descriptor` and `board` |

`radio` is a `UsbLocation`: the bus, the device address and the serial
that the operating system read when it enumerated the radio, if it read
one. `role` is `RadioRole::Requested` when that serial is the one you
asked for and `RadioRole::Other` when it is a different one. It is
`RadioRole::Unknown` when you requested no serial or none was read.
The scan stops at the first radio that it cannot open or identify, so
`Other` says nothing about the requested radio: it can still be absent
or fail later.

`Scan`, `Open`, `SerialRead`, `Claim` and `Identity` also carry the
driver's `Error`, so `kind()` and `message()` apply:

```rust
use libairspy_rs::{ErrorKind, RadioRole, SelectionError};

fn explain(error: &SelectionError) -> String {
    match error {
        SelectionError::Claim { error, .. } if error.kind() == ErrorKind::InUse => {
            "Another program is using the selected radio.".into()
        }
        SelectionError::Open { role: RadioRole::Requested, error, .. }
            if error.kind() == ErrorKind::PermissionDenied =>
        {
            "Allow this user to access the selected radio.".into()
        }
        SelectionError::Open { radio, role: RadioRole::Other, .. } => {
            format!("A different Airspy at {radio} cannot be opened. Unplug it or fix access to it.")
        }
        // More variants can be added, so keep a fallback.
        other => other.to_string(),
    }
}
```

Each of these variants prints its cause as part of its own message and
returns no `source()`, so a report that walks the error chain prints the
cause once.

## Testing without a radio

The `test-util` feature adds `libairspy_rs::test_util`, a simulated radio
for the tests of code that uses a `Device`. Enable it for your tests only:

```toml
[dev-dependencies]
libairspy-rs = { version = "0.4.8", features = ["test-util"] }
```

`SimulatedRadio::open()` returns a real `Device`. Your code runs against
the driver's own request encoding, receive workers, errors and
[termination report](#why-rx-ended). Only the radio is replaced.

```rust
use libairspy_rs::commands::Command;
use libairspy_rs::test_util::SimulatedRadio;
use libairspy_rs::{ErrorKind, RxStopReason, TransferError};
use std::sync::mpsc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let radio = SimulatedRadio::r2();
    let mut device = radio.open();

    // Three blocks, then the radio is unplugged.
    radio.queue_blocks(3);
    radio.fail_stream(TransferError::Disconnected);
    let (blocks, received) = mpsc::channel();
    device.start_rx(move |transfer| blocks.send(transfer.dropped_samples).is_ok())?;
    assert_eq!(received.iter().count(), 3);
    // Join the workers. The reader switches the receiver off as it ends.
    device.stop_rx()?;
    let report = device.rx_termination().expect("the stream ended");
    assert_eq!(report.reason, RxStopReason::Transfer(TransferError::Disconnected));

    // One request fails, with the driver's own error.
    radio.fail_next(Command::SetFreq, TransferError::Stall);
    let error = device.set_freq(100_000_000).expect_err("stalled");
    assert_eq!(error.kind(), ErrorKind::Rejected);

    // What the driver sent, in order.
    let sent = radio.requests();
    assert_eq!(sent.last().map(|request| request.command), Some(Command::SetFreq));
    Ok(())
}
```

The radio sends its queue in order. It holds a block back until the
driver has room for it, and it holds a failure back until the callback
has returned for every block before it. So no queued block is lost and a
test gives the same result on every run, however slow the callback is.
To test how your code handles lost samples, `flood_blocks` sends blocks
without waiting.

Two limits apply, as on a real radio. A stream that stops discards the
blocks that it has taken and not yet delivered, so wait in the callback
for the blocks a test needs before it stops the stream. And the radio
serves one stream at a time: while one device receives, another device
of the same radio gets `Error::Busy` from its start.

`SimulatedRadio` answers every vendor request. By default it reports the
serial, sample rates and firmware version it was built with, and zeros
for everything else. `set_reply` replaces the reply to one command. It
is a scripted peer and no model of the firmware: it checks no ranges and
reads back nothing that was written.

`requests()` returns what the driver sent, including what its worker
threads send. When a stream ends by itself, the reader switches the
receiver off shortly after the callback is dropped. Call `stop_rx()`,
which joins the workers, before a test compares the end of the log.

The feature adds no dependency and changes no existing function.
`Device::open`, `Device::open_verified` and `list_devices` still scan the
USB bus and never find a simulated radio. Keep your own tests off the bus
by injecting the function that opens the radio, and return
`SimulatedRadio::open()` from it.

### Stability of the test utilities

`test_util` follows the crate's version like the rest of the API, with
one exception. Which requests the driver sends for a call, and in what
order, is not part of the API and can change in a patch release. Assert
the requests that your test is about, such as receiver OFF before the
bias tee is switched, and not the whole log.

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

The firmware starts an erase and answers at once. It answers the next
flash request when the erase has finished, which can take up to two
seconds. The driver therefore allows each flash request five seconds.
A request that gets no answer returns `Error::Transfer`, and its
`kind()` is `ErrorKind::TimedOut`.
See [range validation and a chunked read example](https://docs.rs/libairspy-rs/0.4.8/libairspy_rs/spiflash/index.html).

## Differences from the C API

- Serial selection requires the full [firmware descriptor][serial] with
  `AIRSPY SN:` followed by exactly 16 ASCII hex digits. Firmware releases
  rc3 through rc10-6 use uppercase digits. Lowercase digits also work.
  Signed, partial, truncated and zero identities are rejected.
  `list_devices()` and nonzero `Device::open_serial` skip inaccessible
  or unidentifiable candidates. The list omits every copy of a repeated
  serial. Use `Device::open_verified` before modifying flash.
- Only the stock IQ filters are supported. There are no equivalents of
  `airspy_set_conversion_filter_float32` or `airspy_set_conversion_filter_int16`.
  For custom filtering and conversion, request real samples.
- The driver opens devices itself and has no `airspy_open_fd`. The
  [reference header][header] declares `airspy_config_read` and
  `airspy_config_write` without an upstream implementation.
  The Rust API omits both.
- No global `airspy_init` or `airspy_exit` is needed. Dropping the
  device releases the handle. Rust callbacks return `true` to continue
  and `false` to stop. C callbacks return zero to continue.
- Literal Hz use the active sample type's table. The C library uses the
  IQ table even for real and RAW output. Rust also starts each capture
  with fully initialized converter state, handles partial buffers safely
  and checks [flash ranges and receiver shutdown](#spi-flash).
- A flash request may take five seconds. The C library allows it 500 ms,
  like every other request. The request that follows an erase has to
  wait for the erase, which can take longer than that.
- A callback that returns `false` wakes the reader thread, which then
  switches the receiver off at once. The C library notices such a stop
  at its next USB event, which a silent endpoint delays by up to
  500 ms. `stop_rx` wakes the reader once receiver OFF is sent, where
  the C library cancels its transfers, so neither stop waits on the
  radio.
- `Error::name()` returns `AIRSPY_ERROR_UNSUPPORTED` for
  `Error::Unsupported`. The switch in `airspy_error_name()` has no case
  for that constant, so the C function returns `airspy unknown error`,
  which is a mistake. Every other name is the string that the C
  function returns.

## License

`BSD-3-Clause AND MIT` — BSD-3-Clause matching upstream
libairspy, MIT for the IQ converters ported from the last all-MIT
upstream revision. See the repository
[NOTICE](https://github.com/jasonherald/libairspy-rs/blob/main/NOTICE)
for upstream attribution.

[libairspy]: https://github.com/airspy/airspyone_host
[serial]: https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/airspy_m0/usb_descriptor.c#L189-L259
[header]: https://github.com/airspy/airspyone_host/blob/bd15be38e91ebaa3e0bebb1e320255bde4ccf059/libairspy/src/airspy.h
[guide]: https://docs.rs/libairspy-rs/latest/libairspy_rs/
[verified]: https://docs.rs/libairspy-rs/latest/libairspy_rs/device/struct.Device.html#method.open_verified
[rate]: https://docs.rs/libairspy-rs/latest/libairspy_rs/device/struct.Device.html#method.select_samplerate
[blocks]: https://docs.rs/libairspy-rs/latest/libairspy_rs/device/struct.Device.html#method.rx_blocks
[lend]: https://docs.rs/libairspy-rs/latest/libairspy_rs/reader/struct.BlockIter.html#method.device
[callback]: https://docs.rs/libairspy-rs/latest/libairspy_rs/device/struct.Device.html#method.start_rx
[tokio]: https://docs.rs/libairspy-rs/latest/libairspy_rs/device/struct.Device.html#method.rx_stream_tokio
[smol]: https://docs.rs/libairspy-rs/latest/libairspy_rs/device/struct.Device.html#method.rx_stream_smol
[termination]: https://docs.rs/libairspy-rs/latest/libairspy_rs/device/struct.Device.html#method.rx_termination
[stop]: https://docs.rs/libairspy-rs/latest/libairspy_rs/device/struct.Device.html#method.stop_rx
[drops]: https://docs.rs/libairspy-rs/latest/libairspy_rs/stream/struct.Transfer.html#structfield.dropped_samples
