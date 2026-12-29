# libairspy-rs

[![Codacy Badge](https://app.codacy.com/project/badge/Grade/76a82bc8c8124d67abc41efb5dd2b63b)](https://app.codacy.com/gh/jasonherald/libairspy-rs/dashboard?utm_source=gh&utm_medium=referral&utm_content=&utm_campaign=Badge_grade)
[![Codacy Badge](https://app.codacy.com/project/badge/Coverage/76a82bc8c8124d67abc41efb5dd2b63b)](https://app.codacy.com/gh/jasonherald/libairspy-rs/dashboard?utm_source=gh&utm_medium=referral&utm_content=&utm_campaign=Badge_coverage)
[![crates.io](https://img.shields.io/crates/v/libairspy-rs.svg)](https://crates.io/crates/libairspy-rs)
[![docs.rs](https://img.shields.io/docsrs/libairspy-rs)](https://docs.rs/libairspy-rs)

Pure-Rust port of [airspyone_host](https://github.com/airspy/airspyone_host) —
USB driver and CLI tools for the Airspy R2 / Mini software-defined radio
receivers. The driver uses [`nusb`] for USB access and needs no C library.

The workspace includes the Rust driver and all eight CLI tools. See
[differences from the C API](crates/libairspy/README.md#differences-from-the-c-api)
for unsupported operations and changes in behavior.
The original 10 device tests passed on an Airspy R2 with both rc10-0
and rc10-6 firmware. Three-second captures sustained 9.970–9.975 MSPS
with zero reported drops.
See [CHANGELOG.md](CHANGELOG.md) for the release history.

## Workspace layout

| Crate | Package | License | What |
|---|---|---|---|
| `crates/libairspy` | [`libairspy-rs`] | BSD-3-Clause AND MIT | The driver library: device management, vendor requests, bulk streaming, IQ conversion |
| `crates/airspy-tools` | `airspy-tools` (unpublished) | GPL-2.0-or-later | The eight CLI tools: `airspy_info`, `airspy_rx`, `airspy_gpio`, `airspy_gpiodir`, `airspy_si5351c`, `airspy_r820t`, `airspy_spiflash`, `airspy_calibrate` |

The two-crate split mirrors the upstream C tree's license boundary:
libairspy is BSD-3-Clause (with the IQ converters ported from the last
all-MIT upstream revision, hence `AND MIT`), airspy-tools are GPL. See
[NOTICE](NOTICE) for upstream attribution.

## Design goals

- **Reference behavior.** Test USB requests against the C wire format
  and stock IQ output against golden vectors generated from the C
  converters (bit-exact for both int16 and float32). Compare tool output
  with the C tools, allowing for documented differences such as the
  [capture stop messages](#why-a-capture-stopped).
- **More correct than upstream where it matters.** Genuine upstream
  bugs (out-of-bounds accesses, silent numeric truncations, option
  parsing mistakes) are fixed rather than propagated — each deviation
  documented at its code site and in the changelog. Destructive tool
  operations additionally require an explicit `--force`.
- **Idiomatic surface.** RAII device handles instead of open/close
  pairs, `Result` instead of int codes, typed enums instead of raw
  bytes.
- **Sync first-class, async opt-in.** Callback and `Iterator` sample
  delivery works without an async runtime. The `tokio` and `smol` feature
  flags add `Stream` adapters (same pattern as [`librtlsdr-rs`]).
- **Testable without a radio.** The `test-util` feature adds a
  [simulated radio](crates/libairspy/README.md#testing-without-a-radio)
  that opens a real `Device`, for the tests of code that uses the
  driver.
- **No `unsafe` in the library.** `unsafe_code = "deny"`
  workspace-wide; the tools crate carries three documented exceptions.
  Each is one libc call on a signal disposition: `signal(SIGPIPE,
  SIG_DFL)` for C-parity pipe behavior, a `sigaction` query for an
  inherited ignore, and `signal(…, SIG_IGN)` to protect a flash write.

## Using the driver

Start with the [capture guide](crates/libairspy/README.md#receiving-samples).
Run `cargo doc -p libairspy-rs --no-deps --all-features --open` to see
the blocking, callback, Tokio and smol examples for this checkout.

```toml
[dependencies]
libairspy-rs = "0.4.8"
```

For an existing compatible 0.4.x requirement, run
`cargo update -p libairspy-rs --precise 0.4.8` to update the lockfile.

**Upgrading to 0.4.8** — Existing code compiles unchanged. A program
that pulls samples can now
[retune and change gain meanwhile](crates/libairspy/README.md#retuning-while-pulling-blocks).
`Error::Usb` and `Error::Transfer` no longer return the `nusb` error
from `source()`:
[match the variant](crates/libairspy/README.md#showing-errors-to-a-user)
if your code took it from there. Check the
[0.4.8 release notes](CHANGELOG.md#048---2026-12-28) if your scripts
read a tool's exit status after a command line that it refuses, read
the `Streaming at` lines of `airspy_rx`, write a calibration or
replace a flash backup.

**Upgrading from 0.4.6** — 0.4.7 left the API as it was. A
[flash request](crates/libairspy/README.md#spi-flash) waits up to
five seconds for an answer, where it waited 500 ms, so a write has
time to wait for the erase before it. Check the
[0.4.7 release notes](CHANGELOG.md#047---2026-12-27) if your scripts
read the exit status of `airspy_rx`, redirect `-r -` into a file or
record straight to a block device.

**Upgrading from 0.4.5** — 0.4.6 added API and removed none. If you
match on the error of `Device::open_verified`, add arms for the new
`SelectionError` variants: its failures no longer arrive as
`SelectionError::Device` or `SelectionError::Unidentified`. New for
applications since then are
[error kinds and plain messages](crates/libairspy/README.md#showing-errors-to-a-user),
the [tuning range and gain limits](crates/libairspy/README.md#tuning-and-gain-limits)
as constants and a
[simulated radio](crates/libairspy/README.md#testing-without-a-radio)
for your tests. See the
[0.4.6 release notes](CHANGELOG.md#046---2026-12-27).

**Upgrading from 0.4.4** — 0.4.5 fixed the CLI tools and left the driver
unchanged. Check the
[0.4.5 release notes](CHANGELOG.md#045---2026-12-26) if your scripts
run `airspy_rx` under `nohup`, replace existing recordings or run the
flash tools in the background.

**Upgrading from 0.4.3** — After shutdown, check the total dropped samples
in the [RX termination report](crates/libairspy/README.md#why-rx-ended).
Since 0.4.4 the `airspy_rx` tool exits with status 1 for reported sample
loss, even when it finishes writing the recording. See the
[0.4.4 release notes](CHANGELOG.md#044---2026-12-26) for other changes
that affect capture scripts.

**Upgrading from 0.4.0–0.4.2** — If you save and restore R820T registers, keep
status registers 0–4 out of the write loop. Only write registers 5–31.
Check the [release notes](CHANGELOG.md#043---2026-12-23) for changes to
USB error reporting and duplicate serial handling.

**Upgrading from 0.3.x** requires changing the dependency in
`Cargo.toml`. Before writing or erasing flash, call `device.stop_rx()?`
even on a newly opened handle. For changes to transfer sizes, sample
rates and Tokio features, see the [0.4.0 migration notes](CHANGELOG.md#breaking-changes-and-migration-from-03x).

An R2 can retain automatic gain control (AGC) across applications. If
stations disappear after switching apps, try `device.set_linearity_gain(14)?`
or use `-g 14` as your only `airspy_rx` gain option. Both the linearity
and sensitivity presets disable LNA and mixer AGC. For custom gains,
`device.set_manual_gain(9, 6, 10)?` selects manual mode and sets the LNA,
mixer and VGA to the same values as linearity 14.
See the [R2 measurements](https://github.com/jasonherald/libairspy-rs/issues/73#issuecomment-7873329925).

For `airspy_rx`, choose one preset (`-g` for linearity or `-h` for
sensitivity) or combine manual gains. Manual mode defaults to LNA
`-l 1`, mixer `-m 5` and VGA `-v 5`. For example, `-m 0` alone keeps
the LNA at 1 and VGA at 5. A preset conflicts with any explicit manual
gain, even zero or the default value. The tool rejects conflicting
settings before opening the radio.

When threads share a `Device`, gain and AGC setters wait for each
other. A manual or preset call groups all five requests. Separate
setter calls can still be interleaved, so use `set_manual_gain` for a
complete change. A USB failure ends the sequence without rolling back
earlier requests. Reapply the full setting to restore a known state.

Other devices, sample delivery and unrelated controls do not take the
gain lock. Keep gain updates off the RX callback if waiting for USB
would delay sample processing. Coordinate raw tuner register writes
separately if they can change gain or AGC.

### Selecting a sample rate

Set the sample type before calling `device.samplerates()`. A firmware
entry that produces 3 million IQ samples per second produces 6 million
real or RAW samples per second. Its zero-based index stays the same.

Since 0.4.0, `device.set_samplerate()` and `airspy_rx -a`
interpret values from 1,000,000 upward as output Hz for the selected
type. With IQ rates of 6 and 3 MHz, `-t 3 -a 6000000` and `-t 3 -a 1`
both select 6 MHz real output.

Indices must exist in the selected table and fit the firmware's
index range of 0–63. For rates outside the
table, the firmware accepts only whole kHz at the ADC. Use multiples
of 500 Hz for IQ or 1,000 Hz for real and RAW. The driver rejects
requests that would round or overflow. Firmware support still varies.
Use `device.select_samplerate(request)?` to set the rate and obtain
the output Hz for a recording.

The driver checks the full rate table when opening a radio. Use
`device.try_samplerates()?` to check the result. A failed probe
disables rate selection and RX on that handle. Diagnostics and verified
maintenance remain available. Check the connection and reopen to retry.
`airspy_info` still prints the identity of a board whose rate probe fails.

The driver only infers rates when a stalled count request
and a complete firmware version identify [rc3's two fixed rates](https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc3/common/airspy_commands.h#L40-L42).
Both `airspy_info` and `airspy_rx` label inferred rates. The capture tool
also confirms receiver shutdown and sample packing before opening the
output file.

### Starting RX

Since 0.4.4, you can enable either `tokio` or `smol` and use
[`device.rx_stream_async().await`](crates/libairspy/README.md#async-startup-and-shutdown)
to keep USB setup and shutdown off the executor. Use
`stream.shutdown().await` to wait for cleanup and check its result.

`start_rx`, `rx_blocks`, `rx_stream_tokio` and `rx_stream_smol` now
report endpoint setup errors and immediately visible transfer failures
to the caller. Startup returns once the reader has queued and checked
the initial batch, without waiting for the first samples.

Since 0.4.1, you can call [`rx_termination()`](crates/libairspy/README.md#why-rx-ended)
on the device, iterator or async stream to distinguish a requested stop
from a disconnect or exhausted retries. A successful `stop_rx()` alone
cannot tell you why the stream ended.

The iterator and the async streams borrow the device until they end.
Their `device()` method reaches it meanwhile, so a scanner can
[retune while pulling blocks](crates/libairspy/README.md#retuning-while-pulling-blocks)
and need not switch to the callback API.

To stop from a callback, return `false` and let the owner call
`stop_rx()`. Calling it inside the callback requests cancellation and
returns `Error::Busy`. See [Stopping callback streams](crates/libairspy/README.md#stopping-callback-streams).

### Recording to a file

Choose exactly one output for `airspy_rx`. Use `-r FILE` for a named
recording, `-r -` for stdout or `-w` for an automatically named WAV.
Combining `-w` and `-r` returns status 1 before opening the radio or
creating a recording. Earlier versions silently ignored `-r`.

With the 0.4.0 tools, use a fresh filename for `airspy_rx -r`. A failed
tune or RX startup can truncate an existing recording.

Since 0.4.1, `airspy_rx -r <file>` leaves the destination
untouched until RX delivers samples. By then tuning, RX startup and
any bias request have succeeded. A stop request that arrives before
those samples also leaves it untouched. Use a fresh filename to keep a
previous recording even if capture starts successfully.
Choose a directory you control. Keep its path and symlinks stable
until the tool has truncated or created the file. On Unix the tool
holds the original directory open when possible, so rotating it during
startup leaves the recording in that directory. On platforms without a
usable directory handle, the tool resolves the saved path when it
creates the file.
In a group- or world-writable sticky directory on Linux, the tool opens
an existing file or FIFO only if it belongs to you or the directory owner.

The tool truncates or creates the file while it discards the first
blocks for settling. It records only once the file is ready, so a slow
start delays the recording instead of interrupting it. Replacing a
recording of several gigabytes can take a second or two. Through 0.4.4
this step ran inside the first write. There it dropped samples, and a
larger file could fail the capture at the one-second output limit
([#232](https://github.com/jasonherald/libairspy-rs/issues/232)).

Some filesystems also flush a truncated file when it is closed. On
btrfs, closing a recording that had replaced an earlier one took up to
3.6 seconds in the minutes after a 16 GiB file had been replaced or
deleted. The tool
[waits for the file](#when-the-output-stops-draining). Through 0.4.4
it gave up after one second and returned status 1, although the
recording was complete
([#239](https://github.com/jasonherald/libairspy-rs/issues/239)).
A fresh filename avoids both delays.

- An existing regular file is truncated **in place**. Links and
  permissions are preserved. A capture that ends during settling or a
  write error can leave an empty or partial recording. A later
  disconnect or shutdown failure keeps the samples already written and
  returns status 1.
- For a new file, the tool checks directory access before starting RX.
  It creates no temporary file, so a directory can allow new recordings
  while forbidding deletion. The tool creates the recording exclusively
  once samples arrive. Creation can still fail because of a
  quota, a creation policy or a permission change. A file created during
  setup wins the name and the capture fails.
  A symlink to a missing file stays in place. Unix file permissions
  follow the usual umask and directory defaults. A capture that ends
  during settling or a write error can leave an empty or partial file.
- An empty capture (`-n 0`) never truncates or creates the file.
- Use `-r -` for stdout. FIFOs and devices still stream directly.
  The shell opens its own redirects before the tool runs, so
  `-r - > file` cannot protect a previous recording.

### Why a capture stopped

`airspy_rx` reports the stop reason on stderr. Check its **exit status**
before using a recording. Reaching a limit describes why sampling ended.
Cleanup and recording loss can still affect the result.

If you compare stderr with the C tool or earlier Rust versions, update
your expected output for normal completion. The C tool can print
`User cancel, exiting...` when it reaches `-n`. Earlier Rust versions
also used that line at the WAV size cap. Rust now names the limit
that stopped the recording.

| Message | Meaning |
| --- | --- |
| `Sample count reached` | The callback reached the requested `-n` count. |
| `WAV size limit reached` | The WAV size cap ended recording before a larger count, or no count was specified. |
| `User cancel` | The tool received Ctrl-C or another handled termination signal. |
| `Capture incomplete` | RX ended unexpectedly, for example after a disconnect or too many USB retries. |
| `Capture output failed` | A write, flush, sync or finalization failed. |

A clean stop at either limit or by signal returns **0**. A signal may
leave a shorter recording. Failed setup, unexpected RX termination,
reported sample loss, output failure or failed cleanup returns **1**.
This includes a failed receiver or bias OFF request even if a retry
succeeds. The driver’s first recorded stop reason takes precedence
when a disconnect, the last block and a signal coincide. Only a
successful capture ends with `done`.

### Progress lines and the end of a capture

While it records, `airspy_rx` prints `Streaming at … MSPS` on stderr
once a second, as the C tool does. It differs from the C tool in two
ways.

The line appears only once a rate has been measured. Both tools
average the rate over 50 blocks at a time, which is a third of a
second of samples at 10 MSPS and 1.3 seconds at 2.5 MSPS. The C tool
starts that average at the nominal rate and prints it from the first
second on, so its first line can show a number that nothing measured.
Through 0.4.7 the Rust tool also printed it before the first sample,
and for as long as a file took to be truncated or created. The first
line now comes a second or two into the recording, and a shorter
capture prints none. The `Average speed` line of the summary is
unchanged
([#240](https://github.com/jasonherald/libairspy-rs/issues/240)).

A capture that ends by itself finishes at once. The tool is woken when
it reaches the `-n` count or the WAV size limit, when a write fails
and when the stream fails, for example because the radio is unplugged.
The C tool looks at the stream once a second and learns nothing in
between, and so did the Rust tool through 0.4.7. Such a capture ran up
to a second longer and counted that wait in `Total time`. With `-b 1`
the Rust tool also left bias power on for it. `Total time` now ends
with the capture
([#240](https://github.com/jasonherald/libairspy-rs/issues/240)).

### Signals that stop a capture

On Unix, Ctrl-C (SIGINT), `kill` (SIGTERM) and a terminal hangup
(SIGHUP) each stop RX, switch bias power off and finalize the output.
The C tool handles SIGINT and SIGTERM, but a hangup kills it.

`nohup airspy_rx …` keeps recording after its terminal closes. `nohup`
starts a command with SIGHUP ignored, and the tool leaves an ignored
SIGHUP alone. Stop such a capture with `kill` or let `-n` end it.
Through 0.4.4 the tool replaced the ignored SIGHUP with its own
handler, so a hangup ended the capture with `User cancel` and status 0
([#233](https://github.com/jasonherald/libairspy-rs/issues/233)).

SIGINT and SIGTERM stop a capture even where the tool inherited them as
ignored, as in the C tool. A script's shell ignores SIGINT for each
background job (`airspy_rx … &`). Ctrl-C ends the script, and the
capture must not carry on recording without it.

Once the tool says that it is still waiting for a recording to close,
the same signals end that wait instead. See
[When the output stops draining](#when-the-output-stops-draining).

### When the output stops draining

`airspy_rx` hands one reusable block to the writer at a time. A slow
reader can still fill the driver's receive queue and cause dropped
frames. The tool waits up to **one second per block**. The same
timeout covers the initial WAV header. Truncating or creating a named
file has no timeout of its own, because nothing is recorded until it
finishes.

Finalization flushes buffered data and closes the output. A pipe, a
FIFO, a terminal and a character device get **one second** for it,
whether the tool opened them by name or writes to them as stdout. A
reader that stopped draining could otherwise hold the tool forever.

A named recording or an automatic WAV file gets as long as its
filesystem needs. Closing one can take seconds with every sample
written. btrfs flushes a file as it closes after it replaced an
earlier recording, and a network filesystem sends its cached data
then. A capture that is stopped while the tool still truncates a
large recording ends like any other: with status 0 and an empty file,
once the filesystem is done. Through 0.4.4 these files had the
one-second limit too
([#239](https://github.com/jasonherald/libairspy-rs/issues/239)).

Stdout that the shell redirected to a regular file, as in
`airspy_rx -r - > capture.iq`, is such a file as well. Through 0.4.6
it had the one-second limit. Linux asks a filesystem to flush a file
whenever a program closes it, and NFS, SMB and FUSE mounts such as
sshfs then send their cached data. So a capture with every sample
written could end with `output stalled for one second` and status 1
([#252](https://github.com/jasonherald/libairspy-rs/issues/252)).
On Windows stdout keeps the one-second limit, whatever it is
connected to.

A block device is finished like a file too, whether `-r` names it or
the shell redirected stdout to it. Nothing drains it either. Linux
keeps what a program writes to a block device in memory and writes it
to the device when the last open handle on it closes. On a slow
device that can take longer than a second with every sample written.
Through 0.4.6 a block device named with `-r` had the one-second
limit, so such a capture could end with `output stalled for one
second` and status 1
([#272](https://github.com/jasonherald/libairspy-rs/issues/272)).

After one second the tool prints `Still waiting for FILE to close`,
or `Still waiting for stdout to close` for a file or a block device
on stdout.
From then on Ctrl-C, or another
[signal that stops a capture](#signals-that-stop-a-capture), ends the
wait and the tool returns status 1. A request before that message
changes nothing, so stopping a capture twice in a row cannot cut the
close short. A stalled stderr reader can delay or lose the message, as
described below. The tool then honours a stop request once it has
tried to print it. The C tool waits without a limit, and no further
Ctrl-C ends its wait.

A broken pipe, write failure or timeout returns **status 1** even
after Ctrl-C. Check the exit status before using a recording. A
stalled output can leave a partial block or an unfinished WAV header,
even when the driver reported zero dropped frames.

These limits cover the tool's wait for its writer. A blocked OS write
can remain in progress until the CLI exits. Opening a FIFO still waits
for a reader before RX starts, with normal signal handling in effect.

The exit itself is up to the kernel. It keeps a process while one of
its threads is inside a filesystem call that it does not abandon, and
it closes stdout once more as the process ends. So on a mount that has
stopped answering, the tool prints the failure and settles on status 1,
but the process can stay until the mount answers. On a FUSE mount
whose flush took eight seconds, Ctrl-C after the notice printed the
failure at once, and the process ended when the flush did. A mount
that is slow on every close, even with nothing left to send, delays
the exit by one more close after `done`. Neither is new: 0.4.6
behaves the same on such a mount.

Diagnostics on stderr are best effort. Each message waits at most
200 ms. If the reader stalls, one message can wait behind the current
write and further messages may be skipped, including warnings and the
summary. This does not change the exit status or prevent bias cleanup
and WAV finalization.

### What status 0 says about a recording

Before `airspy_rx` closes a named recording, an automatic WAV file or
a file that stdout was redirected to, it asks the filesystem to put
the recording on storage and waits for the answer. Status 0 and `done`
then mean that every sample was written and that the filesystem
reported it stored. If the filesystem could not store it, the tool
prints `Failed to sync file: FILE: …` and `Capture output failed` and
returns status 1.

Through 0.4.6 the tool closed the file without asking. A filesystem
can accept a write and fail to store it later, for example an NFS
mount whose quota runs out. Such a recording ended with `done` and
status 0
([#254](https://github.com/jasonherald/libairspy-rs/issues/254)).
The C tool ignores the result of `fclose` and reports success as well.

The request is `fsync`. On macOS it is `F_FULLFSYNC`, which also
empties the drive's cache, or `fsync` on a volume without it, such
as an SMB mount. On Windows it is `FlushFileBuffers`. It returns once
the filesystem has written what it still held in memory, so it can
take much longer than a close. The tool waits for it as described under
[When the output stops draining](#when-the-output-stops-draining):
after one second it prints `Still waiting for FILE to close`, and
Ctrl-C then ends the wait with status 1.

A block device is synced in the same way, by name or as stdout. The
kernel then writes what it still holds to the device and asks the
device to empty its own cache. If either fails, the tool prints
`Failed to sync file: FILE: …` and returns status 1. Through 0.4.6 it
closed the device without asking, and a capture whose samples the
device had refused ended with `done` and status 0.

This reports errors. It promises nothing about a power loss. The tool
does not sync the directory that holds a new recording, so whether the
file's name is on storage by then is up to the filesystem. An error
that a filesystem keeps for the close itself, with nothing left to
write, is still not seen.

A pipe, a FIFO, a terminal or a character device is not synced, by
name or as stdout. Status 0 says there that every sample was written
to it. On
Windows that includes stdout redirected to a file. Elsewhere the tool
examines stdout before the receiver starts. If that fails, it cannot
tell a file from a pipe, prints `Failed to open file: -: …` and
returns status 1.

### Checking recordings for dropped samples

`airspy_rx` keeps recording after a gap and **exits with status 1 if the
driver reported any dropped frames**. This applies even when the file
reaches the requested length, the WAV size limit is reached, or you stop
with Ctrl-C. The tool keeps the samples it received and finalizes the WAV
header. It inserts no padding. Only received frames count toward `-n`.

The final summary on stderr includes the total, even when it is zero.
For example, `Dropped frames (I/Q pairs): 65536` means 65,536 complex
samples were lost. For real and RAW output the unit is ADC samples,
including with 12-bit packing. With bias power off, progress messages
also show the running total after the first loss. With `-b 1`, the tool
defers the report until after the bias OFF attempts. With `-r -`, stdout
contains only sample bytes.

This counter covers full blocks the driver discarded when its receive
queue or buffer pool filled. It counts reports on blocks accepted for
recording, including the first one and a partially used final block.
Reports on blocks discarded during startup and settling, or while a
named file is truncated or created, are excluded. USB
retries, short reads and losses without a later delivered block are
outside the count, so zero cannot guarantee a gap-free recording.

### Automatic WAV recordings

`airspy_rx -w` names recordings using the UTC time at setup, the requested
frequency truncated to whole kHz and the sample mode.

| Sample type | Example filename at 100 MHz |
| --- | --- |
| IQ (`-t 0` or the default `-t 2`) | `AirSpy_20261225_101112Z_100000kHz_IQ.wav` |
| Real (`-t 1`, `-t 3` or `-t 4`) | `AirSpy_20261225_101112Z_100000kHz_REAL.wav` |

IQ recordings keep the SDR# filename layout. If your script collects
both modes, include `*_REAL.wav` alongside `*_IQ.wav`. Through 0.4.1,
the timestamp used local time despite the `Z`, and all names ended
in `_IQ.wav`. For older recordings, check the WAV channel count to
distinguish IQ (two) from real (one).

After resolving the sample rate, `-w` checks that the output rate times
the bytes per frame fits the WAV header's 32-bit byte rate. If it
overflows, the tool exits with status 1 before opening the file, starting
RX or enabling bias power. This limit only applies to WAV output.

The tool creates the file exclusively during setup. Two captures with
the same suffix, second and integer kHz can have the same name. If the
name already exists, the command exits with status 1 and leaves the
existing file untouched. Retry with a fresh timestamp.

The tool writes a placeholder before starting RX and keeps the original
file open through finalization. If you rename the recording, the samples
and header stay together. A replacement at the old path is left alone.
Setup failure can leave an empty WAV or an incomplete placeholder.
After a write or flush error, the command returns status 1. It can still
finalize complete frames on disk, provided the file has a full header
and no partial frame.

With `airspy_rx -w -t 4`, the driver converts the 12-bit ADC readings to
signed 16-bit mono PCM, just as it does for `-w -t 3`. It subtracts 2048
and multiplies by 16, so readings of 0, 2048 and 4095 become −32768, 0
and 32752. To keep the original unsigned readings, omit `-w` and use
`-t 4 -r samples.bin` or `-t 4 -r -` for stdout. Each reading occupies
one little-endian 16-bit word, even with USB packing enabled.

### Tuning and the first recorded samples

`airspy_rx -f` takes a frequency in MHz from **24 inclusive to 1900
exclusive**. The default is 900 MHz. Use a decimal number (`97.5`),
scientific notation (`9.75e1`) or hexadecimal (`0x61.8` or `0xC3p-1`).
All four examples tune to 97,500,000 Hz. The optional exponent uses
powers of ten after `e` and powers of two after `p`. Uppercase `E`, `P`
and `0X` work too.

Leading ASCII whitespace and a leading `+` are accepted. Omit units and
trailing whitespace. The tool rejects incomplete numbers, extra text
and non-finite values before opening a radio or output file. As in the
C tool, conversion uses double precision and truncates fractional Hz.
For example, `-f 97.5000019` requests 97,500,001 Hz. Binary rounding can
also put a value just below a whole Hz, so `-f 32.000001` requests
32,000,000 Hz.

`airspy_rx` tunes in standby before starting RX. This keeps
transfers from the previous frequency out of the new
stream. The firmware [saves the frequency](https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/common/r820t.c#L579-L595)
and [restores it after calibration](https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/common/r820t.c#L685-L710).
If tuning fails, the tool never starts RX or enables bias.

The tool ignores callbacks during setup. With `-b 1`, RX is already
running when bias turns on. The tool first drains up to a full pipeline
of old samples by skipping 33 blocks after the ON command succeeds.
That covers 32 host transfers and one more for the
[receiver buffer](https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/airspy_m4/adchs.h#L41-L48).
This adds about 0.16 to 0.87 seconds at the two standard R2 rates,
depending on packing. The default `-b 0` skips this extra drain.

With either bias setting, the tool then discards whole blocks covering
at least 10 ms at the selected output rate. This includes the block
that crosses the cutoff, even if delivery was delayed.
With `-r <file>` it keeps discarding until the file has been truncated
or created.
Only subsequent blocks contribute to `-n`, rate statistics and WAV data.
At 10 MSPS IQ the settling interval uses two unpacked or three packed blocks.
The interval covers the startup transient measured on an R2 with rc10-6.
External equipment powered by the bias tee may need more time.

### Bias power during capture

`airspy_rx` requests bias OFF during receiver setup to clear power
left on by a previous application. The default
`-b 0` leaves it off. With `-b 1`, the tool enables the bias tee only
after checking the output, flushing any WAV header, installing signal
handling, tuning and starting RX. It skips per-second rate messages
while powered so a blocked stderr cannot delay the OFF request.

Once the tool attempts ON, it requests OFF on completion, Ctrl-C,
handled termination signals and errors, including a broken pipe or
an unconfirmed ON. If OFF fails, the tool retries before stopping RX
and, if necessary, once more after shutdown. It reports the error and
exits with status 1 even if a retry succeeds.
**Power may remain on** if all attempts fail or the process is forcibly
killed. Applications using the library still control power explicitly
with `Device::set_rf_bias`.

## Release checks

CI checks that the workspace dependency matches the driver version
and that the CLI stays unpublished. It also checks the places that a
release changes by hand:

- Each dependency snippet, `cargo update --precise` command and
  versioned docs.rs link in the two READMEs and in the driver's
  documentation names the driver version.
- The newest release section of `CHANGELOG.md` is that version.
- Each README link into `CHANGELOG.md` reaches a heading.

CI then packages the driver and builds the packaged files, as
`cargo publish` does.

Before tagging, use Python 3.11 or newer to check the proposed tag,
then build and verify the package locally. Replace `vX.Y.Z` with the
intended tag.

```sh
AIRSPY_RELEASE_TAG=vX.Y.Z python3 -B scripts/test_release.py
cargo package --locked -p libairspy-rs
```

## Building

The minimum supported Rust version is 1.95. For development, rustup uses
the release pinned in `rust-toolchain.toml`. CI also checks the current
stable channel and builds with Rust 1.95.0. To reproduce those builds
locally, use `cargo +stable build --workspace --all-features --locked`
or `cargo +1.95.0 build --workspace --all-features --locked`.

```sh
cargo build            # default features (sync only)
cargo build --all-features
cargo test
```

Ordinary tests use simulated radios. They can run while another program
is using the Airspy. The ignored tests open and reconfigure real devices.
For those tests, close other radio applications, connect only the intended
Airspy and run each suite with one test thread.

```sh
cargo test -p libairspy-rs --test device --release -- --ignored --test-threads=1
# R2 with firmware that supports reading cached tuner registers in standby
cargo test -p airspy-tools --bin airspy_rx --release -- --ignored --test-threads=1
# R2 with steady received power at 100 and 900 MHz at least 12 dB apart
cargo test -p airspy-tools --test rx_settling --release -- --ignored --test-threads=1
```

One capture test writes to a block device. It runs only when
`AIRSPY_RX_TEST_BLOCK_DEVICE` names one, and it overwrites the start
of that device. On Linux `scripts/test_block_device.sh` runs it on a
loop device over a scratch file, as CI does. The script uses `sudo`
to attach the loop device and to start the test binary, because
opening a block device takes root.

```sh
bash scripts/test_block_device.sh
```

To use another scratch device, name it. A file behind a loop device
needs a size before the device is attached. One megabyte is enough.

```sh
AIRSPY_RX_TEST_BLOCK_DEVICE=/dev/loopN cargo test -p airspy-tools --bin airspy_rx -- \
  --exact capture::tests::named::a_named_block_device_takes_a_capture_and_stays_a_device
```

The `samplerate_table_is_populated` test requires firmware-reported
rates. It checks the IQ and real rates at each index and verifies the
10 and 2.5 MSPS IQ entries on the reference NOS builds tested with the R2.
For legacy rc3, add `--skip samplerate_table_is_populated` after the
device suite's `--`. Its fixed rates are inferred and tested offline.

### Windows RX scheduling

On Windows, upstream requests `THREAD_PRIORITY_HIGHEST` for its
[consumer](https://github.com/airspy/airspyone_host/blob/bd15be38e91ebaa3e0bebb1e320255bde4ccf059/libairspy/src/airspy.c#L340-L352)
and [transfer worker](https://github.com/airspy/airspyone_host/blob/bd15be38e91ebaa3e0bebb1e320255bde4ccf059/libairspy/src/airspy.c#L493-L503).
Rust leaves both threads at the platform defaults. The callback runs on
the consumer thread. Blocking it can fill the eight-block ring even if
the reader keeps up.

For a hardware measurement, close other radio applications and connect
one idle Airspy that advertises 10 MSPS IQ. Run this in PowerShell from
the repository root. It tunes to 100 MHz and leaves bias power alone.

```powershell
git rev-parse HEAD
rustc -Vv
foreach ($trial in 1..3) {
    Write-Output "Trial $trial"
    cargo test --locked -p libairspy-rs --release --test rx_scheduling -- --ignored --exact tests::hardware_rx --nocapture
    if ($LASTEXITCODE -ne 0) { throw "RX trial $trial failed" }
}
```

Each trial uses unpacked Int16 IQ and starts timing at the first callback.
It reports elapsed seconds, delivered IQ frames, MSPS and the sum of
`dropped_samples` in each interval.

| Interval | Workload | Hardware check |
| --- | --- | --- |
| Baseline | 256 blocks with a fast callback | Above 9 MSPS, zero reported drops |
| Pressure | Pause the callback once for 500 ms, then collect 64 blocks | At least one reported drop |
| Recovery | 256 more blocks with a fast callback | Above 9 MSPS, zero reported drops |

The pressure interval includes the pause and time to drain queued blocks.
The driver reports full-ring losses on later deliveries. These counters
cannot detect every loss on the radio or USB bus. Keep all three results
with the Windows build, CPU, power plan, USB controller, firmware and
background workload. Repeat under the same conditions before attributing
a baseline or recovery failure to scheduling.

Windows CI also runs the same callback with paced mock transfers through
the Rust workers. It checks backpressure and reports timings in the job
summary. Only a connected radio exercises the Windows USB path. To repeat
the simulation without a radio, run

```sh
cargo test --locked -p libairspy-rs --lib --release --all-features -- --ignored --exact stream::scheduling::tests::paced_rx --nocapture
```

### CLI test coverage

`cargo test -p airspy-tools --test cli_smoke` checks the help text, error
streams and exit codes of all eight executables. Commands that could access
a radio use injected device operations and writers in the test process.
Linux CI traces the all-feature tests and their children for USB access.

To reproduce the workspace report and per-tool coverage table from CI,
run this block from the Git checkout root with Bash, `cargo-llvm-cov`,
`llvm-tools-preview` and Python 3.9 or later installed. It prints the
table only if report generation and validation both succeed.

```sh
bash -eo pipefail <<'BASH'
cargo llvm-cov --locked --workspace --all-features --lcov --output-path lcov.info
env -u GIT_DIR -u GIT_WORK_TREE -u GIT_COMMON_DIR -u GIT_INDEX_FILE \
  git ls-files -z | python3 scripts/normalize_lcov.py lcov.info
python3 scripts/cli_coverage.py lcov.info
BASH
```

The normalization step rewrites source paths in place relative to the
checkout. It rejects reports without line data and sources that do not
map to tracked files. CI validates the report before passing it to the
separate Codacy upload job, which has no checkout.

The table groups production lines under `crates/airspy-tools/src/bin` by
executable. It excludes `tests.rs`, `tests/` and inline `#[cfg(test)] mod tests`
blocks. The workspace report sent to Codacy also includes shared helpers
and inline tests.

## Unsigned command-line values

For board serials, flash addresses and lengths, and integer options in
`airspy_rx`, use decimal digits, hexadecimal with `0x`, or binary with
`0b`. Uppercase prefixes work too. Omit signs and whitespace. For
example, `-g 14`, `-g 0xE` and `-g 0b1110` select the same gain.

The tools reject malformed or overflowing values before opening a radio.
In particular, `airspy_rx -b 4294967297` is an error. Use `-b 1` only
when you intend to enable bias power.

Since 0.4.1, `airspy_rx -n` reports the maximum sample
count for the selected output format if the requested number of bytes
exceeds `u64::MAX`. The default 16-bit IQ format uses four bytes per
pair. WAV mode checks the requested length before applying its smaller
file size cap. It stops at the last complete frame that fits below
4 GiB, including the 44-byte header. For IQ, one frame is an I/Q pair.
Omit `-n` for unlimited samples, subject to that cap.
An explicit `-n 0` requests zero sample bytes.

For packed RAW output (`-t 5 -p 1`), use a multiple of eight with `-n`.
Eight 12-bit samples occupy three little-endian 32-bit words. For
example, `-n 16` writes 24 bytes. The tool rejects partial
groups before opening the radio or output. Omit `-n` to stream the
original bytes unchanged. For other sample counts, use unpacked RAW
(`-t 5 -p 0`) or a converted sample type.

## Command lines that a tool refuses

Every tool answers a command line that its option parser refuses in
the same way, before it opens a radio: a line that names the argument
and says what is wrong with it, then the tool's usage, and exit
status 1. The parser refuses an unknown option, a missing value, an
option given twice and a value that it cannot read, such as a serial
number that is no number. In `airspy_spiflash` and `airspy_calibrate`
it also refuses a command without `-r` or `-w`, options that exclude
each other and a write without `--force`.

```text
$ airspy_r820t --register
error: a value is required for '--register <n>' but none was supplied

For more information, try '--help'.
Usage:
    -n, --register <n>: set register for subsequent operations (read 0–31, write 5–31)
    ...
$ echo $?
1
```

Each tool prints this answer where it prints its other refusals.
`airspy_gpio`, `airspy_gpiodir`, `airspy_r820t` and `airspy_si5351c`
print it on stdout, like everything else that they print, followed by
their usage text. `airspy_rx` prints it on stderr, followed by its
usage text. `airspy_info`, `airspy_spiflash` and `airspy_calibrate`
print it on stderr with a one-line usage and a pointer to `--help`.
`--help` prints on stdout and returns status 0 in every tool.

The C tools answer these command lines in four different ways, and
the Rust tools differ from them on purpose:

| C tool | Its answer, by its source | The Rust tool |
| --- | --- | --- |
| `airspy_rx` | A line and its usage on stderr, status 1 | The same, with the parser's line |
| `airspy_info` | A line and its usage on stdout, status 1 | On stderr |
| `airspy_spiflash`, `airspy_calibrate` | A line on stderr, its usage on stdout, status 1 | Both on stderr |
| `airspy_si5351c` | Its usage on stdout, status 0 | A line first, status 1 |
| `airspy_gpio`, `airspy_gpiodir`, `airspy_r820t` | Its usage on stdout if nothing has run yet, status 0 | A line and usage on stdout, status 1 |

For an unknown option or a missing value, `getopt` prints a line of
its own on stderr in every C tool, before the answer in the table.
For three of the tools that line is the whole answer once an earlier
option has run.

- Status 1 is what the C tools return where they report a failure at
  all. The four that return 0 are wrong: a script cannot tell a
  refused command from one that ran. Those four also open the radio
  first and run every option that comes before the wrong one, and
  they open the first radio that they find when the value of `-s` is
  no number. The Rust tools check the whole command before they open
  a radio.
- The line is the option parser's in all eight tools. It names the
  argument and says what is wrong with it. The C tools' own lines for
  an unknown option are `opt error: 63` and
  `unknown argument '-? (null)'`.
- `airspy_info` keeps this answer on stderr with its other errors, so
  that stdout holds nothing but the inventory that a script reads.
  `airspy_spiflash` and `airspy_calibrate` keep the line and the usage
  together on one stream.

Through 0.4.7 these command lines returned status 2 in every tool,
with the parser's line and a one-line usage on stderr
([#289](https://github.com/jasonherald/libairspy-rs/issues/289)).

## Checking radios with `airspy_info`

`airspy_info` exits with status 0 when it opens at least one matching
radio and reads every opened board's identity and sample rates. It exits
with status 1 if no radio opens, the requested serial is missing, a scan
fails, or any board ID, firmware, part ID, serial or rate read fails.
It continues reporting the other opened boards. Scripts can use stdout
for the available results and stderr for diagnostics.

Without a filter, `airspy_info` uses `Device::open_available()` to visit
each candidate once, stopping after 32 successful opens. As in the C
library, `-s 0` leaves the serial unfiltered. If any radio opens, the
inventory covers only the boards it could claim.

`Device::open()` and `Device::open_serial(0)` try each candidate until
one opens. If all attempts fail, the first USB failure is returned,
including the cause (for example, permission denied or interface busy).
`Error::NotFound` means no Airspy was enumerated in this unfiltered scan.
`list_devices()` reports enumeration errors but skips individual open
failures, missing or unreadable descriptors, malformed or zero serials
and every copy of a duplicate serial. It never claims an interface, so
a listed radio may still be busy.

A nonzero `-s` selects one radio by USB descriptor. The driver accepts
the exact prefix `AIRSPY SN:` and 16 ASCII hex digits in either case.
An inaccessible or unidentified radio cannot be matched to a requested
serial. A unique match reports its own claim error. If two boards report
the requested serial, the command fails before claiming either one.
Flash and calibration commands have
[additional identity checks](#selecting-a-radio-for-firmware-or-calibration).

## Closed output pipes

On Unix, `airspy_info`, the GPIO and register tools, `airspy_spiflash -r`
and `airspy_calibrate -r` stop at the first broken output pipe. They drop
all open radios before terminating by SIGPIPE (usually status 141 in the
shell). Pending commands are skipped. Earlier writes remain in effect.
If backup progress fails, the destination stays untouched.

RX capture and firmware and calibration writes keep their own shutdown
and verification rules.

## GPIO and register commands

`airspy_gpio`, `airspy_gpiodir`, `airspy_r820t` and `airspy_si5351c`
validate the entire command before opening the radio. For example,
`airspy_r820t -c -n 32` rejects register 32 without writing the default
configuration. Empty commands show usage. Valid port, pin or register
selections alone exit quietly. Neither case opens the radio.

Operations run in command-line order. Each uses the selections in effect
at that point. A GPIO write needs both `-p` and `-n`, and a register write
needs `-n`. A device failure stops the command with status 1. Earlier
writes remain in effect, including any completed part of `airspy_r820t -c`.

`airspy_r820t` and the driver support tuner reads from registers 0–31
and writes to 5–31. Registers 0–4 are read-only. The default configuration
still writes registers 5–31 in order. `Device::r820t_read` and
`Device::r820t_write` return `Error::InvalidParam` for unsupported
addresses before sending a USB request. Si5351C register addresses
and write values for both chips still span 0–255. Use decimal numbers
for `-n` and `-w` in both register tools.

A number outside its range ends the command with a line that says why.
`airspy_r820t` prints the C tool's message, which gives the range.
`airspy_si5351c` quotes the number and gives the range, for example
`error: -n "300" is not a register between 0 and 255`. The C tool has
no message there. It shows usage alone for text that is not a number,
and for `-n 300` it reads register 44. A negative number is a value
too, as it is for `getopt` in the C tools, so `-n -1` and `-w -1` get
the same line.

`-c` does something different in each tool, and `--help` says what. In
`airspy_r820t` it writes the default tuner values to registers 5–31. In
`airspy_si5351c` it reads registers and prints the clock configuration,
and writes nothing.

`airspy_si5351c -c` reports MS0 through MS7 in order, assuming an 800 MHz
PLL. MS0 through MS5 use separate fractional register blocks. MS6 and MS7
each read the shared integer block. If a denominator is zero, the command
still prints the parameters and output divider and skips the frequency
for that output. A failed register read stops the dump and any later
operations.

`airspy_gpio -r` reads levels and directions. `airspy_gpiodir -r` reads
directions alone. To select one port, use `-p 2 -r`. Add a pin number
to read a single pin, for example `-p 2 -n 16 -r`.

Both commands stop at the first failed read, report the port and pin
on stdout, and exit with status 1. Earlier complete rows remain in the
output. For compatibility with the C tools, a device error also prints
the legacy `argument error` line. Check the exit status before using a dump.

Both GPIO tools check every `-w` or `--write` value before opening the
radio. Use 0 for low and 1 for high with `airspy_gpio`. With
`airspy_gpiodir`, 0 selects input and 1 selects output. Direction
writes also require `--force`. Any other value ends the command with a
line that quotes it, for example `error: -w "2" is not 0 or 1`, then
usage and status 1, even if an earlier write has a valid value.
`airspy_gpiodir` asks for a missing `--force` first, whatever the
value is, and judges the value once `--force` is there.

A port or pin outside its range ends the command with the C tools'
message, for example `Error parameter -p shall be between 0 and 7`,
then usage and status 1. A negative number after `-p`, `-n` or `-w`
is a value, as it is for `getopt` in the C tools, so `-p -1`, `-n -1`
and `-w -1` get these lines too. Through 0.4.7 the option parser
answered `unexpected argument '-1' found` instead
([#282](https://github.com/jasonherald/libairspy-rs/issues/282)).

The C tools answer these mistakes differently, and the Rust tools
differ from them on purpose. For a port or pin outside its range the
C tools print the same message and their usage, and return status 0.
For a `-w` value they send any number from 0 to 255 to the radio,
print their usage alone for anything else, and return status 0 as
well. A script cannot tell such a run from one that worked. The Rust
tools send nothing but 0 or 1, say what is wrong with the value, and
return status 1
([#131](https://github.com/jasonherald/libairspy-rs/issues/131)).

Through 0.4.7 the option parser refused a wrong `-w` value itself,
with a message of its own on stderr, no usage and status 2. No other
wrong port, pin, register or value in the GPIO and register tools was
answered that way. That check was older than the validation of the
whole command and had no other reason, so it is gone. What the
option parser cannot read as a command at all, such as an unknown
option or a missing value, gets
[the same answer in every tool](#command-lines-that-a-tool-refuses)
([#282](https://github.com/jasonherald/libairspy-rs/issues/282)).

Since 0.4.2, `Device::gpio_write` and `Device::gpiodir_write` return
`Error::InvalidParam` for values above 1 without issuing a USB request.

## Selecting a radio for firmware or calibration

Both `airspy_spiflash` and `airspy_calibrate` accept `-s` or `--serial`.
Use the serial shown by `airspy_info`, including the `0x` prefix for
hexadecimal. For example, `airspy_calibrate -r -s <serial>` reads the
selected board's calibration. Both tools reject zero and values outside
the unsigned 64-bit range.

Writes require `--force`. You can omit the serial only with one connected
Airspy. If several are connected, specify a serial that matches exactly
one board. Every connected Airspy must have a readable, valid USB serial.
If a radio cannot be identified, disconnect the other radios and check USB
permissions. A busy target stops the write. The tools compare the selected
USB serial with the opened board's identity and print the verified serial
before erasing. Reads by serial use the same identity checks before
displaying a record or opening a backup file. Reads without a serial
still use the first available board.

The calibration writer reads the record that sector 2 holds and prints
it, then the planned timestamp and correction, and only then erases. The
tool keeps no other copy of the old record. If the write fails, the
output has the old correction, which `-w` can write again if it is in
the range below. A sector without the record's header is printed as its
12 bytes. If the record cannot be read, the tool stops without erasing.
After the write it reads back all 12 bytes and compares the header,
timestamp and correction. Check the exit status for success.

`-w` takes a correction from -1000000 to 1000000 ppb, which is 1000 ppm
either way. The C tool writes any number. Quartz references stay within
about 100 ppm of their frequency, so the tool takes a larger correction
for a typing error or a number in another unit. `-r` is not limited and
shows whatever the record holds. A record with a larger correction,
written by the C tool or by a release before this limit, is printed
like any other, and this tool does not write that correction again.

### Interrupting a write

Both tools print and flush the plan before erasing. If that output
fails, the tool stops without erasing. The normal interrupt behavior
applies during these checks.

Immediately before erase, the tool stops reacting to interrupts. If
that fails, the write stops before erase. From this point through exit,
Ctrl+C and a closed output pipe do not cancel programming or verification.
On Unix the tool ignores SIGINT, SIGTERM, SIGHUP, SIGQUIT (Ctrl+\\) and
SIGTSTP (Ctrl+Z). No further progress output is needed. Check the
writer's own exit status, especially in a pipeline. Zero means the
programmed bytes matched.

A signal that the tool inherited as ignored stays ignored. Both writers
therefore run under `nohup`, as a background job of a script and behind
a wrapper's `trap ''`. Through 0.4.4 they refused to start there
([#234](https://github.com/jasonherald/libairspy-rs/issues/234)).

Keep the radio powered and connected until the tool exits. A forced
kill, shutdown, loss of power or USB disconnect can still interrupt the
update.

## Backing up and updating firmware

**A failed or interrupted update can leave the radio unable to boot.**
Close radio applications, connect only the intended Airspy and check its
serial with `airspy_info`. Pass that serial to `airspy_spiflash` with `-s`
and a `0x` prefix for hexadecimal values.

`airspy_spiflash -r` requires an unused filename by default. Before it
opens the radio, the tool checks that it can create a file in the
destination's directory. A directory that is missing or takes no new
file ends the command there. The tool then reads the requested range
into memory, writes it to a temporary file beside the destination, and
flushes and syncs that file before publishing it. If a read or save
fails, the previous backup stays in place.

Use `--overwrite` with `-r` only to replace an existing regular file.
The tool does not replace a file that you may not write. Make such a
file writable or choose another name. On Unix the system is asked
whether the user may write the file, so group rights and ACLs count and
root can replace any file. Elsewhere the file's read-only attribute
decides. Replacement installs a new file, so the old file's permissions
and other metadata may change. Use a trusted directory and avoid concurrent
replacements. A name that was unused when the read started remains
protected if another process creates it. The tool rejects symbolic links
as destinations. `--force` only confirms a firmware write.

1. Save two full reads with `-r <new-file> -l 0x100000`. Use a different
   unused filename each time. Check that both files are 1,048,576 bytes
   and compare them byte for byte. Keep the matching backups with the
   serial number so you retain the board's calibration.
2. Obtain the complete raw `airspy_rom_to_ram.bin` for your hardware from
   the [Airspy firmware releases](https://github.com/airspy/airspyone_firmware/releases).
   Check its source and integrity independently. The tool checks size,
   stack pointer and reset vector. It supports the
   [zero-based M4 ROM layout](https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc10-6/common/LPC4370_M4_rom_to_ram.ld#L23-L31)
   with a Thumb reset handler inside the image. A truncated or
   incorrect image can still pass those checks.
3. Use `-w` only for a firmware replacement starting at zero, up to 65,536
   bytes. Archives, fragments and full flash backups are unsuitable.
   `-l` applies only to reads. **`--force` authorizes immediate erasure**
   of the entire first 64 KiB, including any bytes beyond the image.
   The tool prints the opened board's serial and both ranges before
   erasing. There is no second prompt.
4. Keep power and USB connected throughout. After programming, the tool
   reads back the exact image length and compares every byte with the
   staged image. Wait for exit status zero before reconnecting the radio.
   This comparison cannot tell you whether the image will boot.

Both writers stop on a transfer error or a mismatch. They report the
flash address and never retry an erase automatically. If a firmware
update fails, keep the radio powered and check the image and backup
before attempting recovery.

The first write waits for the flash chip to finish the erase. The
datasheets of the two chips that the firmware accepts allow that erase
1 s (W25Q80BV) and 2 s (S25FL032P). Both writers allow each flash
request five seconds. The C tools allow 500 ms
([#235](https://github.com/jasonherald/libairspy-rs/issues/235)).

On success or a returned error, both tools release the device before
exiting. After successful sample-rate discovery, the driver makes a
final best-effort receiver OFF request before releasing interface 0.
This request does not retry a flash operation or change its exit status.
If rate discovery failed, the driver skips that final request. Both
writers still require a confirmed OFF before erasing.

### SPI flash access from Rust

Call `device.stop_rx()?` before writing or erasing on **each new handle**
and again after receiving samples, even if the callback has stopped.
Opening the device leaves its previous RX state unknown. Writes and
erases return `Error::Busy` until the receiver acknowledges OFF and
the driver joins any RX workers. Both CLI writers confirm OFF after
verifying the target and before erasing. Reads remain available during RX.

Only one flash request can run at a time per device handle. A competing
request returns `Error::Busy` immediately. Keep exclusive access to the
handle through the entire erase, program and verification sequence.

An erase returns before the chip has finished it, and the next flash
request is answered when it has. The driver allows each flash request
five seconds and sends it once.

The tools check the entire range before transferring data in chunks of
up to 256 bytes. Each raw `Device::spiflash_read` or `spiflash_write` call
sends one request. It accepts 1–256 bytes anywhere within the 1 MiB flash,
including unaligned starts. For larger buffers, call
[`spiflash::validate_range`](crates/libairspy/src/spiflash.rs) before
the first transfer or erase. Raw writes leave backup and verification
to the caller.

`Device::spiflash_erase_sector` accepts only sectors 2 through 13.
Sector 2 holds calibration. The [rc8 firmware](https://github.com/airspy/airspyone_firmware/blob/v1.0.0-rc8/airspy_m0/airspy_usb_req.c)
introduced this command. If a device rejects it, the driver returns
the error without attempting a firmware erase.

## Contributing

Protected `main`; all changes land via feature-branch pull requests,
reviewed by CodeRabbit, Codacy, and a human. CI enforces rustfmt,
clippy (`-D warnings`), tests, cargo-deny, cargo-audit, and CodeQL.

## License

- `libairspy-rs` crate: [BSD-3-Clause AND MIT](crates/libairspy/LICENSE)
- `airspy-tools` crate: [GPL-2.0-or-later](crates/airspy-tools/LICENSE)

Run `cargo deny --locked check all` from the workspace root to check
dependencies with both optional runtime adapters enabled. Each dependency
must offer a permissive license option listed in [deny.toml](deny.toml).
Only the unpublished `airspy-tools` package has a GPL exception. CI also
checks that its name resolves uniquely to the local CLI. Review the
exception when changing the CLI package version.

[`nusb`]: https://crates.io/crates/nusb
[`libairspy-rs`]: https://crates.io/crates/libairspy-rs
[`librtlsdr-rs`]: https://github.com/jasonherald/librtlsdr-rs
