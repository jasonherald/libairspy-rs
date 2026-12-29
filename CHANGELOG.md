# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
(pre-1.0: breaking changes bump the minor version). Releases are marked
by crates.io publishes of `libairspy-rs`.

## [Unreleased]

## [0.4.8] - 2026-12-28

This release lets a program change settings while it pulls samples,
ends a stop without help from the radio and gives every tool one
answer to a command line that it refuses. The driver's API grows by
`device()` on the blocking iterator and the three async streams.
Nothing is removed, so existing code compiles unchanged. Two changes
can reach existing code. `Error::Usb` and `Error::Transfer` no longer
return the `nusb` error from `source()`, so code that took it from
there has to match the variant. `Error::name()` returns
`AIRSPY_ERROR_UNSUPPORTED` for `Error::Unsupported`, an error that no
regular build of the driver returns. On an Airspy R2 a stop also
takes about 0.3 ms longer, because receiver OFF now always goes out
before the reader cancels its transfers. The minimum Rust version
remains 1.95. Only the driver is published to crates.io. The eight
CLI tools ship in the tagged workspace. Every tool now returns
status 1 for a command line that its option parser refuses, where it
returned 2. `airspy_rx` prints a rate only once it has measured one
and ends a finished capture at once. `airspy_calibrate -w` shows the
record that it replaces and takes a correction of up to 1000 ppm
either way. `airspy_spiflash -r` checks its destination before it
opens the radio.

### Stopping without help from the radio

- A stop now wakes the reader thread itself. The reader waits up to
  500 ms at a time for a USB transfer to complete, and nothing in the
  driver ended that wait when RX stopped. An Airspy R2 hid this,
  because its firmware fails the pending transfers about 1 ms after
  receiver OFF and `stop_rx` returns in 1 to 2 ms. A radio or
  firmware that leaves them pending would have held `stop_rx`, a
  dropped iterator or stream and a restart for up to 500 ms each.
  `stop_rx` now wakes the reader once receiver OFF is sent, and the
  reader cancels its transfers. The C library cancels them at the same
  point. A callback that returns `false` wakes the reader too, so
  receiver OFF follows at once. The C library notices such a stop at
  its next USB event
  ([#246](https://github.com/jasonherald/libairspy-rs/issues/246)).
- A stop from the owner (`stop_rx`, or a dropped iterator or stream)
  now always sends receiver OFF before the reader cancels its
  transfers, as the C library does. Before, a transfer that completed
  between the stop request and OFF let the reader cancel first. On an
  R2 this order makes a stop about 0.3 ms slower
  ([#246](https://github.com/jasonherald/libairspy-rs/issues/246)).

### Error names and the error chain

- `Error::Usb` and `Error::Transfer` no longer return the `nusb` error
  that they carry from `source()`. Its text is their message, so a
  report that walks the error chain, such as anyhow's `{:#}`, printed
  it twice: `AIRSPY_ERROR_LIBUSB (-1000): endpoint stalled: endpoint
  stalled`. No variant of `Error` has a source now. Code that took the
  `nusb` error from `source()` has to match the variant instead, which
  holds it
  ([#243](https://github.com/jasonherald/libairspy-rs/issues/243)).
- `Error::name()` now returns `AIRSPY_ERROR_UNSUPPORTED` for
  `Error::Unsupported`. It returned `airspy unknown error`, as
  `airspy_error_name()` does in the C library, whose switch has no
  case for that constant. That is a mistake in C, and the driver no
  longer copies it. `Display` already printed the constant. No tool
  output changes, because the driver returns this error only in its
  own unit tests
  ([#243](https://github.com/jasonherald/libairspy-rs/issues/243)).
- The documentation of `Error::NoMem`, `Error::StreamingStopped` and
  `Error::Other` now says that the driver does not return them. They
  exist for their C codes and are to be removed in 0.5.0
  ([#245](https://github.com/jasonherald/libairspy-rs/issues/245)).

### Capture progress and the end of a capture

- `airspy_rx` now prints `Streaming at … MSPS` only once it has
  measured a rate. The C tool starts its average at the nominal rate
  and prints it from the first second on, so its first line can show a
  number that nothing measured. The Rust tool also printed it before
  the first sample and while a file was still being truncated or
  created. The first line now follows the first 50 recorded blocks, a
  third of a second of samples at 10 MSPS and 1.3 seconds at 2.5 MSPS.
  The lines still come once a second
  ([#240](https://github.com/jasonherald/libairspy-rs/issues/240)).
- A capture that ends by itself now finishes at once. The tool is
  woken when it reaches the `-n` count or the WAV size limit, when a
  write fails and when the stream fails. It used to look at the stream
  once a second, as the C tool does, so such a capture ran up to a
  second longer, counted that wait in `Total time` and, with `-b 1`,
  left bias power on for it
  ([#240](https://github.com/jasonherald/libairspy-rs/issues/240)).
- The documentation of `Device::start_rx` now says when the driver
  drops the callback: when delivery ends, without waiting for
  `stop_rx`, and with the cause of the end already recorded. A value
  that the closure owns can tell another thread from its `Drop` that
  no more samples will come, which is how `airspy_rx` learns that a
  capture is over. The driver already did this, and tests now hold it
  to it
  ([#240](https://github.com/jasonherald/libairspy-rs/issues/240)).

### Command lines that a tool refuses

- Every tool now answers a command line that its option parser
  refuses as it answers a command that it refuses itself: the line
  that names the argument, then the tool's usage, and exit status 1.
  That holds for an unknown option, a missing value, an option given
  twice, a value that the parser cannot read, and in `airspy_spiflash`
  and `airspy_calibrate` for a missing `-r` or `-w`, options that
  exclude each other and a write without `--force`. These used to
  return status 2 with the parser's line and a one-line usage on
  stderr. `airspy_gpio`, `airspy_gpiodir`, `airspy_r820t` and
  `airspy_si5351c` now print the answer on stdout, where they print
  everything else, and these four and `airspy_rx` follow it with
  their own usage text. `airspy_info`, `airspy_spiflash` and
  `airspy_calibrate` keep the one-line usage on stderr, now also
  after a missing or a wrong value. The C tools `airspy_info`,
  `airspy_rx`, `airspy_spiflash` and `airspy_calibrate` return
  status 1 here. The C GPIO and register tools return 0, after
  running the options before the wrong one, which hides the refusal
  from a script. `--help` is unchanged. The README has the answers of
  the C tools one by one, and why the Rust tools differ
  ([#289](https://github.com/jasonherald/libairspy-rs/issues/289)).

### GPIO tool messages

- `airspy_gpio` and `airspy_gpiodir` now take a negative number after
  `-p`, `-n` and `-w` as the value, as `getopt` does in the C tools.
  `-p -1` and `-n -1` get the C tools' range message, such as
  `Error parameter -p shall be between 0 and 7`, then usage and
  status 1. The option parser used to answer `unexpected argument
  '-1' found`
  ([#282](https://github.com/jasonherald/libairspy-rs/issues/282)).
- A `-w` value other than 0 or 1 now ends both tools with a line that
  quotes it, such as `error: -w "2" is not 0 or 1`, then usage and
  status 1. That is how they answer a port or pin outside its range,
  and how the register tools answer a wrong register or value. The
  option parser used to refuse the value with a message of its own,
  no usage and status 2. That check was older than the validation of
  the whole command and had no other reason. `airspy_gpiodir` now
  asks for a missing `--force` before it judges the value, where the
  option parser used to answer first. The C tools send any value from
  0 to 255 to the radio, print their usage alone for anything else,
  and return status 0 either way, as they do after their range
  message. The README now says so, and why the Rust tools differ
  ([#131](https://github.com/jasonherald/libairspy-rs/issues/131),
  [#282](https://github.com/jasonherald/libairspy-rs/issues/282)).

### Settings during a pull stream

- The blocking iterator and the three async streams now have a
  `device()` method that returns `&Device` while they run. They borrow
  the device mutably, so a program could not retune or change gain
  before it dropped them, and a scanner had to use the callback API.
  `set_freq`, the gain, AGC and bias setters and `select_samplerate`
  take `&self` and are now in reach, and so is everything else that
  takes `&self`, such as register and GPIO access. Flash writes and
  erases stay refused until RX is confirmed off. Starting and stopping
  RX, the sample type and packing take `&mut Device` and are out of
  reach. The C library has no pull API, and its callback leaves the
  handle free for these calls
  ([#236](https://github.com/jasonherald/libairspy-rs/issues/236)).

### Register tool messages

- `airspy_si5351c` now says why it rejects a number. A register or a
  value outside 0–255, or text that is not a number, gets a line such
  as `error: -n "300" is not a register between 0 and 255` before the
  usage text. The tool printed usage alone, so nothing said what was
  wrong. The C tool has no message to copy. It shows usage alone for
  text that is not a number, and for `-n 300` it reads register 44.
  `airspy_r820t` keeps the C tool's range messages. Both tools now
  take a negative number after `-n` and `-w` as the value, as `getopt`
  does in the C tools, so `-n -1` gets the range message. The option
  parser used to answer `unexpected argument '-1' found`
  ([#242](https://github.com/jasonherald/libairspy-rs/issues/242)).
- `--help` of both register tools now says what `-c` does. The two
  shared the text `the tool-specific configuration operation`. In
  `airspy_r820t`, `-c` writes the default tuner values to registers
  5–31. In `airspy_si5351c` it reads registers and prints the clock
  configuration
  ([#242](https://github.com/jasonherald/libairspy-rs/issues/242)).

### Calibration writes

- `airspy_calibrate -w` now reads the record that the sector holds and
  prints it before the planned one, and only then erases. The tool
  erased without a look at the old record, and after a failed write it
  told the user to check a backup that it had never made. That advice
  now points to the printed record and to `-r`. A sector without the
  record's header is printed as its 12 bytes. If the record cannot be
  read, the tool stops without erasing. The C tool does not read the
  record either
  ([#247](https://github.com/jasonherald/libairspy-rs/issues/247)).
- `airspy_calibrate -w` now takes a correction from -1000000 to
  1000000 ppb and refuses one outside that range before it opens the
  radio. It took any 32-bit number, as the C tool does. The limit is
  1000 ppm either way, ten times what the loosest quartz references
  are specified at, so it turns away a typing error or a number in
  another unit before the erase. `-r` still shows whatever the record
  holds
  ([#247](https://github.com/jasonherald/libairspy-rs/issues/247)).

### Flash backup destinations

- `airspy_spiflash -r` now checks that it can create a file in the
  destination's directory before it opens the radio. A directory that
  was missing or took no new file was noticed after the whole flash
  had been read
  ([#247](https://github.com/jasonherald/libairspy-rs/issues/247)).
- `airspy_spiflash -r --overwrite` no longer replaces a file that the
  user may not write. The backup is renamed over the old file, which a
  directory permits whatever the file's own permissions say, so a
  backup made read-only for safekeeping was replaced. The tool now
  fails before it opens the radio and asks for another name or a
  writable file. On Unix the system is asked whether the user may
  write the file, so root can still replace any file. Elsewhere the
  read-only attribute decides
  ([#247](https://github.com/jasonherald/libairspy-rs/issues/247)).

## [0.4.7] - 2026-12-27

This release lets a flash write wait for the erase before it, and
makes `airspy_rx` wait for a recording's storage and report what it
did not store. The driver's API is unchanged, so existing code
compiles unchanged. One behaviour of the driver changes: a flash
request waits up to five seconds for an answer, where it waited
500 ms. The minimum Rust version remains 1.95. Only the driver is
published to crates.io. The eight CLI tools ship in the tagged
workspace. `airspy_spiflash` and `airspy_calibrate` get the longer
wait. `airspy_rx` no longer fails a complete capture because a file
on stdout or a block device was slow to close, and returns status 1
where a recording was not stored. The other tools behave as before.

### Flash request timeout

- Flash requests now wait up to five seconds for an answer. The C
  library and earlier releases wait 500 ms. The firmware starts a
  64 KiB erase and answers at once, then holds the next flash request
  until the erase has finished. The datasheets allow the two flash
  chips that the firmware accepts 1 s (W25Q80BV) and 2 s (S25FL032P)
  for that erase, so the first write of `airspy_spiflash -w` or
  `airspy_calibrate -w` could time out and leave the sector erased.
  Every other request keeps 500 ms. If the radio stops answering during
  a flash request, the error now comes after five seconds. This
  deviation from C follows from the firmware source and the datasheets.
  It was not measured on a radio
  ([#235](https://github.com/jasonherald/libairspy-rs/issues/235)).

### Stdout redirected to a file

- `airspy_rx -r - > FILE` now waits for the file to close for as long
  as its filesystem needs, like a named recording. Stdout used to get
  one second for its final flush and close, whatever it was connected
  to. Linux asks a filesystem to flush a file on every close, and NFS,
  SMB and FUSE send their cached data then. So a capture with every
  sample written could end with `output stalled for one second,
  recording may be incomplete` and status 1. After one second the tool
  prints `Still waiting for stdout to close`. From then on a stop
  request ends the wait with status 1. A pipe, a FIFO, a terminal or a
  character device on stdout keeps the one-second limit. So does
  stdout on Windows, where the tool does not tell a file from a pipe.
  `--help` names both cases. The failure and the fix were reproduced
  on a FUSE mount whose flush takes three seconds, and on the radio
  with a delay injected into `close`. NFS and SMB were not tried
  ([#252](https://github.com/jasonherald/libairspy-rs/issues/252)).

### Recordings that the filesystem did not store

- `airspy_rx` now syncs a named recording, an automatic WAV file and
  a file that stdout was redirected to before it closes them. When
  the filesystem reports that it could not store the recording, the
  tool prints `Failed to sync file: FILE: …` and `Capture output
  failed` and returns status 1. It used to drop the file, and a drop
  discards what the close reports. A filesystem that accepts a write
  and fails to store it later, such as an NFS mount whose quota runs
  out, could so leave an incomplete recording behind `done` and
  status 0. The sync returns once the recording is on storage, which
  takes longer than a close. The tool waits for it as for the close,
  with the `Still waiting for FILE to close` notice after one second.
  On macOS a volume without `F_FULLFSYNC` gets `fsync`. A pipe, a
  FIFO, a terminal or a character device is not synced, and neither is
  the directory that holds a new recording. The unreported error and
  the fix were reproduced on a FUSE mount that accepts every write and
  then answers the sync and the close with `EDQUOT`. NFS was not
  tried. `-r -` now fails before the receiver starts when stdout
  cannot be examined, because the tool could not tell a file from a
  pipe ([#254](https://github.com/jasonherald/libairspy-rs/issues/254)).

### Recordings written straight to a block device

- `airspy_rx` now finishes a block device like a file, whether `-r`
  names it or the shell redirected stdout to it. It syncs the device
  before closing it, waits for that as long as the device needs, and
  prints `Still waiting for FILE to close` after one second. A block
  device used to count as a stream. Linux keeps what is written to a
  block device in memory and writes it out when the last handle on it
  closes. So a capture to a slow device named with `-r` could end with
  `output stalled for one second, recording may be incomplete` and
  status 1 with every sample written. And when the device refused the
  samples, nothing reported it: the capture ended with `done` and
  status 0, by name and as stdout. Now the tool prints `Failed to sync
  file: FILE: …` and `Capture output failed` and returns status 1. A
  character device keeps the one-second limit and is not synced.
  `--help` names both. The stall, the unreported error and the fix
  were reproduced in a Linux guest under QEMU, on a virtual disk with
  throttled writes and on one that fails writes or cache flushes.
  macOS was not tried
  ([#272](https://github.com/jasonherald/libairspy-rs/issues/272)).

## [0.4.6] - 2026-12-27

This release adds to the driver's API for applications that wrap it: a
simulated radio for their tests, error kinds and plain messages, the
receiver's limits as constants and verified-open errors that name the
stage and the radio. Nothing is removed, so existing code compiles
unchanged. One behaviour changes: `Device::open_verified` reports its
failures through new `SelectionError` variants, so a `match` arm for
`SelectionError::Device` or `SelectionError::Unidentified` no longer
receives them. The minimum Rust version remains 1.95. Only the driver
is published to crates.io. The eight CLI tools ship in the tagged
workspace. They behave as before, except that `airspy_spiflash` and
`airspy_calibrate` print the new messages when a verified open fails.

### Simulated radio for tests

- The new `test-util` feature adds `libairspy_rs::test_util`. Its
  `SimulatedRadio` opens a real `Device` with no hardware, for the tests
  of applications and libraries that use the driver. A test queues
  sample blocks and stream failures, makes a chosen vendor request
  fail, replaces the reply to a request and reads back the requests
  that the driver sent. A running stream receives queued blocks in
  order and loses none, so a test gives the same result on every run.
  `flood_blocks` makes the consumer fall behind on purpose. The radio
  serves one stream at a time.
- The feature is off by default and adds no dependency. With it off,
  the public API is unchanged. With it on, no existing function behaves
  differently: `Device::open`, `Device::open_verified` and
  `list_devices` still scan the USB bus. Enable it under
  `[dev-dependencies]`. Which requests the driver sends for a call is
  not part of the API, so assert the requests that a test is about
  ([#257](https://github.com/jasonherald/libairspy-rs/issues/257)).

### Verified open errors

- `Device::open_verified` now says which stage failed and which radio
  the failure is about. `SelectionError` has six new variants: `Scan`
  for a failed USB scan, `Open` for a connected Airspy that cannot be
  opened, `SerialRead` for one whose serial descriptor read fails, for
  example by a timeout or an unplugged radio, `UnusableSerial` for one
  whose serial descriptor is absent, malformed or zero, `Claim` for a
  failed claim of the selected radio and `Identity` for a failed read
  of its board identity.
- `Open`, `SerialRead` and `UnusableSerial` name the radio by the new
  `UsbLocation`: its bus, its device address and the serial that the
  operating system read at enumeration, if any. The new `RadioRole`
  says whether that radio is the requested one. `Claim` and `Identity`
  carry the serial of the selected radio.
- These failures no longer arrive as `SelectionError::Device` or
  `SelectionError::Unidentified`, and `open_verified` returns neither
  any more. Both variants remain, so existing code compiles, but a
  `match` arm for `Device(error)` or `Unidentified` no longer receives
  them. Add arms for the new variants. `Device` still wraps an `Error`
  that you convert with `From`.
- The messages of the earlier variants are unchanged. Where
  `airspy_spiflash` and `airspy_calibrate` use a verified open, they
  print the new messages for these failures, for example `cannot claim
  the Airspy with serial 0x…: AIRSPY_ERROR_LIBUSB (-1000): interface is
  busy (errno 16)`
  ([#260](https://github.com/jasonherald/libairspy-rs/issues/260)).

### Error messages and kinds

- `Error::message()` returns the description of an error without the C
  constant and its code, for an application that shows the error to its
  user. `Error::NotFound` prints `AIRSPY_ERROR_NOT_FOUND (-5): device
  not found`, and its message is `device not found`.
- `Error::kind()` returns the new `ErrorKind`, a category to choose your
  own wording by. `InUse` (another program holds the radio),
  `PermissionDenied` and `Disconnected` all arrive as `Error::Usb` and
  can now be told apart without a direct `nusb` dependency. `Busy` is a
  conflict inside one handle. A stalled request is `Rejected` and a
  request that ran into its timeout is `TimedOut`.
- `Display`, `code()` and `name()` are unchanged, and the tools print
  the same text as before
  ([#259](https://github.com/jasonherald/libairspy-rs/issues/259)).

### Receiver limits

- `libairspy_rs::device` now exports the receiver's limits, so an
  application no longer has to copy them from the tools.
  `DOCUMENTED_FREQ_RANGE_HZ` is the tuning range in `airspy.h`, 24 MHz
  to 1.75 GHz. `AIRSPY_RX_FREQ_RANGE_HZ` is the range that `airspy_rx`
  accepts, 24 MHz up to but not including 1.9 GHz. `LNA_GAIN_MAX`,
  `MIXER_GAIN_MAX`, `VGA_GAIN_MAX`, `LINEARITY_GAIN_MAX` and
  `SENSITIVITY_GAIN_MAX` are the highest values of the gain setters.
  `Device::set_freq` still sends any frequency and the gain setters
  still clamp. The tools take their limits from these constants and
  behave as before
  ([#258](https://github.com/jasonherald/libairspy-rs/issues/258)).

## [0.4.5] - 2026-12-26

This release fixes the CLI tools. The driver's code is the same as in
0.4.4, so an application that depends on `libairspy-rs` does not need
to update. The minimum Rust version remains 1.95. Only the driver is
published to crates.io. The eight CLI tools ship in the tagged
workspace. Scripts that run `airspy_rx` should check the changes to
stop signals, to replacing a recording and to closing one below.

### Replacing a recording

- `airspy_rx -r` no longer loses samples when it replaces a large
  existing recording. The output worker now truncates or creates the
  file as soon as RX delivers samples, while the tool still discards
  blocks for settling. Recording starts once the file is ready. This
  step used to run inside the first write. Truncating several gigabytes
  there outlasted the driver's queue, and a larger file failed the
  capture at the one-second output limit. A capture that ends during
  settling can now leave an empty file. A failed tune, RX startup or
  bias request still leaves the destination untouched. So do `-n 0` and
  a stop request that arrives before the first samples
  ([#232](https://github.com/jasonherald/libairspy-rs/issues/232)).

### Closing a recording

- `airspy_rx` now waits for a named recording or an automatic WAV file
  to close for as long as its filesystem needs. It used to allow one
  second, then report `output stalled for one second` and return
  status 1 with every sample on disk. On btrfs that could happen
  whenever the recording replaced an existing file, because btrfs
  flushes such a file as it closes. Stopping a capture while a large
  recording was still being truncated failed the same way. It now ends
  with status 0 and an empty file. After one second the tool prints
  `Still waiting for FILE to close`. From then on a stop request ends
  the wait with status 1, so a filesystem that never answers cannot
  hold the tool. Pipes, FIFOs, devices and stdout keep the one-second
  limit ([#239](https://github.com/jasonherald/libairspy-rs/issues/239)).
- Not fixed yet: an error that the filesystem reports only as the
  recording closes goes unnoticed, and the tool returns status 0.
  Through 0.4.4 a close that took longer than one second returned
  status 1 for the timeout, whatever its result
  ([#254](https://github.com/jasonherald/libairspy-rs/issues/254)).

### Inherited signal settings

- `nohup airspy_rx` now keeps recording after its terminal closes. The
  tool leaves a SIGHUP that it inherited as ignored alone. It used to
  install its own handler, so a hangup ended the capture with
  `User cancel` and status 0. SIGINT and SIGTERM still stop a capture
  in every case, as in the C tool
  ([#233](https://github.com/jasonherald/libairspy-rs/issues/233)).
- `airspy_spiflash -w` and `airspy_calibrate -w` now run under `nohup`,
  as a background job of a script and behind a wrapper's `trap ''`.
  They used to refuse whenever SIGINT, SIGTERM or SIGHUP was already
  ignored, and blamed a handler that did not exist
  ([#234](https://github.com/jasonherald/libairspy-rs/issues/234)).
- On Unix, both writers now ignore SIGQUIT (Ctrl+\\) and SIGTSTP
  (Ctrl+Z) as well, from just before the erase until exit. They set
  the five signals to ignored instead of installing a handler, so a
  signal can no longer interrupt a system call during the write.

### Signal handling dependencies

- On Unix the tools now register signals one at a time through
  `signal-hook`. `ctrlc` can only replace SIGINT, SIGTERM and SIGHUP
  together, and remains for Windows. The tools crate gains two one-line
  `unsafe` calls, a `sigaction` query and `signal(…, SIG_IGN)`.

## [0.4.4] - 2026-12-26

For a compatible 0.4.x requirement, run
`cargo update -p libairspy-rs --precise 0.4.4`. The minimum Rust version
remains 1.95. Only the driver is published to crates.io. The eight CLI
tools ship in the tagged workspace. Scripts that use `airspy_rx` should
check the stricter argument validation and exit statuses below.

### RX shutdown

- On a fatal USB error or exhausted retries, `is_streaming()` now
  returns false before outstanding transfers finish draining. The
  driver skips queued samples. A callback past its final stop check
  can finish, and pull adapters can still deliver blocks they already
  received. Restarting RX waits for the previous workers to finish
  ([#114](https://github.com/jasonherald/libairspy-rs/issues/114)).

### Async RX startup and shutdown

- With either `tokio` or `smol`, `device.rx_stream_async().await` starts
  RX on a background thread. Use `stream.shutdown().await` to check
  teardown errors or `device.finish_async_rx().await` after cancellation.
  The existing constructors still start and stop synchronously. Enabling
  `tokio` now also enables the `async-channel` dependency
  ([#116](https://github.com/jasonherald/libairspy-rs/issues/116)).

### RX buffering

- After shutdown, `Device::rx_termination()` reports the run's total
  `dropped_samples` in I/Q pairs or ADC samples. This includes overruns
  without a later callback. The field is `None` until the workers join.
  The total already includes each delivered block's loss report
  ([#227](https://github.com/jasonherald/libairspy-rs/issues/227)).
- Documented the existing capacity of eight queued blocks plus one held
  by the consumer. Rust can absorb one more block during a callback stall
  than upstream C. The next block queued after a loss reports the number
  of dropped samples
  ([#115](https://github.com/jasonherald/libairspy-rs/issues/115)).

### Capture tool

- `airspy_rx` now reports dropped I/Q pairs or ADC samples on stderr.
  It keeps recording and finalizes the output, then exits with status 1
  for any reported recording loss, even when the requested sample count
  was reached or a signal stopped RX
  ([#120](https://github.com/jasonherald/libairspy-rs/issues/120)).
- `airspy_rx` now stops with status 1 if a sample write or finalization
  stalls for one second. A connected but stalled stderr reader can
  miss diagnostics without preventing bias shutdown, WAV finalization
  or exit ([#121](https://github.com/jasonherald/libairspy-rs/issues/121)).
- `airspy_rx` now distinguishes the requested sample count and WAV size
  limit from a user cancellation. Exact stderr comparisons with the C
  tool must allow for these new stop messages. The command returns
  status 1 if the driver reports a disconnect, failed receiver OFF,
  worker panic or USB drain timeout, even if the final stop succeeds
  ([#140](https://github.com/jasonherald/libairspy-rs/issues/140)).
- `airspy_rx -f` now rejects malformed frequencies before opening the
  radio. Use `-f 97.5` for 97.5 MHz. Inputs such as `97.5MHz` and
  `97.5e+` previously tuned to 97.5 MHz silently. Help now matches the
  existing limits of 24 MHz inclusive and 1900 MHz exclusive
  ([#136](https://github.com/jasonherald/libairspy-rs/issues/136)).
- `airspy_rx` now exits with status 1 before opening the radio or output
  when options conflict. Use either `-w` or `-r`. For preset gain, use
  `-g` or `-h` and remove all manual gain flags (`-l`, `-m`, `-v`).
  Earlier versions silently ignored the `-r` destination with `-w`
  and the manual gains with a preset
  ([#137](https://github.com/jasonherald/libairspy-rs/issues/137)).

### Development

- Updated the development toolchain to Rust 1.101.0 and refreshed the
  workspace dependencies, including `nusb` 0.2.10.
- Added regression tests for USB buffer reuse, iterator and stream
  wakeups, backpressure and shutdown
  ([#147](https://github.com/jasonherald/libairspy-rs/issues/147),
  [#117](https://github.com/jasonherald/libairspy-rs/issues/117)).
- The driver and mock now use the same typed USB control requests.
  Tests check the fields against independent wire values and mark
  simulated write counts that `nusb` cannot report
  ([#148](https://github.com/jasonherald/libairspy-rs/issues/148)).
- Added mock USB tests for board ID, firmware version and part/serial
  reads. Documented when firmware display text can be empty and how
  the driver handles incomplete identity replies
  ([#128](https://github.com/jasonherald/libairspy-rs/issues/128)).
- Extended tests across the R820T register ranges, lazy discovery and
  failed gain updates. Packed IQ output is checked bit for bit against
  the C reference. CI checks the driver version and CLI publishing policy
  ([#215](https://github.com/jasonherald/libairspy-rs/issues/215)).

## [0.4.3] - 2026-12-23

For an existing compatible 0.4.x requirement, run
`cargo update -p libairspy-rs --precise 0.4.3`. The minimum Rust version
remains 1.95. Only the driver is published to crates.io. The CLI tools
ship in the tagged workspace.

### R820T register access

- `Device::r820t_read` accepts registers 0–31 and `Device::r820t_write`
  accepts 5–31. Other addresses now return `Error::InvalidParam` before
  USB I/O. Remove any writes to status registers 0–4 from scripts and
  applications. When restoring a dump, write only registers 5–31.
  `airspy_r820t` checks the entire command before opening
  a radio. Si5351C access and byte values are unchanged
  ([#146](https://github.com/jasonherald/libairspy-rs/issues/146),
  [#213](https://github.com/jasonherald/libairspy-rs/issues/213)).

### Gain control

- Gain and AGC setters on the same `Device` now wait for each other,
  keeping manual and preset updates together. A failed request stops
  the update and can leave earlier changes in effect
  ([#149](https://github.com/jasonherald/libairspy-rs/issues/149)).

### USB discovery and serial selection

- `Device::open()` and `Device::open_serial(0)` now return the first
  open, configuration or claim error when every candidate fails. Handle
  `Error::Usb` for permission or interface failures. An empty scan still
  returns `Error::NotFound`. The new `Device::open_available()` opens the
  first radio immediately and claims others as the iterator advances.
  `airspy_info` uses it for a single pass over the radios. CLI diagnostics
  include the underlying USB error
  ([#102](https://github.com/jasonherald/libairspy-rs/issues/102)).

- `list_devices()` now omits malformed, zero and duplicate USB serials.
  Nonzero `Device::open_serial` requests check for duplicate matches
  before claiming a radio and return `Error::AmbiguousSerial` for a
  duplicate. A unique match now reports its own claim failure.
  `Device::open_serial(0)` still opens the first available device.
  `airspy_info -s` opens a nonzero match only once
  ([#135](https://github.com/jasonherald/libairspy-rs/issues/135)).

### Sample conversion and capture

- Packed ADC sample counts now ignore trailing bytes that do not form
  a complete 32-bit word. Both IQ converters use the stock 47-tap
  filters and retain bit-for-bit agreement with the reference vectors
  ([#198](https://github.com/jasonherald/libairspy-rs/pull/198),
  [#199](https://github.com/jasonherald/libairspy-rs/pull/199)).
- The capture guide covers bounded waits, dropped samples and shutdown
  for callbacks, blocking reads, Tokio and smol. Hardware tests now
  check sustained capture, firmware-specific rates and recovery after
  a stalled callback
  ([#195](https://github.com/jasonherald/libairspy-rs/pull/195),
  [#196](https://github.com/jasonherald/libairspy-rs/pull/196),
  [#197](https://github.com/jasonherald/libairspy-rs/pull/197),
  [#201](https://github.com/jasonherald/libairspy-rs/pull/201)).

## [0.4.2] - 2026-12-22

Applications using `libairspy-rs = "0.4.0"` or `"0.4.1"` can update
their lockfile with `cargo update -p libairspy-rs --precise 0.4.2`.
The minimum Rust version remains 1.95.

### Driver

- `Device::gpio_write` and `Device::gpiodir_write` now return
  `Error::InvalidParam` for values outside 0 or 1 before any USB
  transfer ([#131](https://github.com/jasonherald/libairspy-rs/issues/131)).

### Workspace tools

The CLI changes ship in the tagged workspace. Scripts that collect
real-sample WAV recordings should match `*_REAL.wav`. To preserve
unsigned ADC readings, use `airspy_rx -t 4 -r <filename>` without `-w`.

#### Changed

- The unpublished `airspy-tools` GPIO and register helpers now pass each
  validated `GpioAction` or `RegAction` and the output writer to one handler.
  `run_reg_command` returns a `ReplayOutcome` so callers can print usage to
  the same writer. This refactor preserves command behavior and adds
  hardware-free integration tests for all eight tools
  ([#141](https://github.com/jasonherald/libairspy-rs/issues/141)).

#### Fixed

- `airspy_rx -w` stops at the last complete sample frame below 4 GiB.
  Finalization checks the actual file size and byte rate before rewriting
  the header. An incomplete header or partial frame leaves the file
  unchanged and returns status 1
  ([#112](https://github.com/jasonherald/libairspy-rs/issues/112)).
- `airspy_rx -w -t 4` now centers and scales ADC readings to signed
  16-bit PCM. The midpoint decodes to zero. To preserve unsigned
  readings, use `-t 4 -r <filename>` without `-w`
  ([#113](https://github.com/jasonherald/libairspy-rs/issues/113)).
- `airspy_rx -w` refuses to overwrite an existing automatic filename.
  The header is finalized on the original open file even if it moves
  or another file takes its name during capture
  ([#138](https://github.com/jasonherald/libairspy-rs/issues/138)).
- `airspy_rx -w` now uses UTC for the `Z` timestamp in automatic filenames.
  IQ recordings keep the `_IQ.wav` suffix. Scripts collecting real samples
  (`-t 1`, `-t 3` or `-t 4`) should now match `_REAL.wav`
  ([#139](https://github.com/jasonherald/libairspy-rs/issues/139)).
- `airspy_rx -w` now rejects a byte rate too large for the WAV header
  before opening the recording, starting RX or enabling bias power.
  This also covers rates selected by firmware table index
  ([#175](https://github.com/jasonherald/libairspy-rs/issues/175)).
- `airspy_rx -r` can now create recordings in directories that forbid
  deletion. Setup checks directory access without creating a temporary
  file. The first settled write still creates the recording exclusively
  ([#171](https://github.com/jasonherald/libairspy-rs/issues/171)).
- `airspy_gpio` and `airspy_gpiodir` stop at the first failed read,
  report the port and pin, and exit with status 1. A later successful
  read can no longer hide the failure or allow a queued write to run
  ([#130](https://github.com/jasonherald/libairspy-rs/issues/130)).
- Both GPIO tools check all write values before opening the
  radio and exit with status 2 for an invalid value
  ([#131](https://github.com/jasonherald/libairspy-rs/issues/131)).
- The GPIO and register tools validate every option before opening the
  radio. A bad trailing option can no longer leave earlier writes in
  effect. Empty commands and selectors alone skip device discovery.
  Device failures stop later operations without undoing earlier writes
  ([#132](https://github.com/jasonherald/libairspy-rs/issues/132)).
- Inventory, GPIO, register, flash backup and calibration read commands
  release open radios before terminating by SIGPIPE on Unix. A failed
  output stops queued operations and prevents a partial backup
  ([#186](https://github.com/jasonherald/libairspy-rs/issues/186)).
- `airspy_info` now exits with status 1 when it cannot open a matching
  radio, discovery fails, or a board identity read fails. It still
  reports other opened boards. Reaching the end of a successful scan
  remains a normal exit
  ([#134](https://github.com/jasonherald/libairspy-rs/issues/134)).
- The unpublished `airspy-tools` helpers `ms_output_mhz` and
  `ms_int_output_mhz` now return `Result`. They reject invalid divider
  indices, zero denominators and out-of-range fields with
  `Error::InvalidParam`. The `airspy_si5351c -c` display is unchanged
  ([#129](https://github.com/jasonherald/libairspy-rs/issues/129)).

## [0.4.1] - 2026-12-22

Applications using `libairspy-rs = "0.4.0"` can update their lockfile
with `cargo update -p libairspy-rs --precise 0.4.1`. The minimum Rust
version remains 1.95. The CLI changes below ship in the tagged workspace.
For packed RAW output (`-t 5 -p 1`), use a multiple of eight with `-n`
or omit the limit.

### RX termination reports

- `Device::rx_termination()`, the blocking iterator and both async streams
  expose the first recorded stop cause, including the USB error or final
  retry failure. Receiver shutdown errors and cancellation drain timeouts
  are reported separately. The report survives adapter drop and
  `stop_rx()` until the next successful start
  ([#104](https://github.com/jasonherald/libairspy-rs/issues/104)).

### RX worker teardown

- A reader panic wakes waiting consumers and triggers a receiver OFF
  attempt. Joining a panicked worker returns `Error::StreamingThread`.
  The termination report preserves worker failures even when another
  stop cause was recorded first. Calling `stop_rx()` from the callback
  requests cancellation and returns `Error::Busy`. Return `false` to
  cancel and let the owner complete shutdown
  ([#105](https://github.com/jasonherald/libairspy-rs/issues/105)).

### Unsigned CLI arguments

- Reject signs, whitespace, malformed prefixes and overflow in board
  serials, flash addresses and lengths, and `airspy_rx` integer options.
  An oversized value such as `-b 4294967297` could previously enable
  bias power. Decimal, hexadecimal and binary input remain supported
  ([#107](https://github.com/jasonherald/libairspy-rs/issues/107)).

### Capture bias power

- `airspy_rx` clears retained bias power during receiver setup. With
  `-b 1`, it now waits for output setup, signal handling, tuning
  and RX startup before enabling bias. It requests OFF after every ON attempt,
  including on normal completion, interruption, a broken pipe or an error.
  It skips live rate messages while powered so blocked diagnostics
  cannot delay cleanup. A broken output pipe, failed OFF or failed RX
  shutdown returns status 1.
  Library callers retain explicit control of bias power
  ([#108](https://github.com/jasonherald/libairspy-rs/issues/108)).

### Capture tuning

- `airspy_rx` tunes in standby before queuing sample transfers. After
  setup it discards at least 10 ms of samples in whole blocks before
  writing data or counting toward `-n`. With `-b 1` it first skips 33
  blocks to drain samples queued before power was enabled. The new
  `stream::MAX_RX_BACKLOG_BLOCKS` constant bounds the host backlog.
  In WAV mode a failed tune leaves an empty capture with a finalized header
  ([#109](https://github.com/jasonherald/libairspy-rs/issues/109)).

### Named capture files

- `airspy_rx -r` preserves existing recordings and leaves new paths
  absent if tuning or RX startup fails. The first nonempty write after
  settling truncates an existing regular file in place or creates a new
  file exclusively. Files created by others during startup are preserved.
  Stdout, FIFOs and devices still stream directly
  ([#162](https://github.com/jasonherald/libairspy-rs/issues/162)).

### Capture size validation

- `airspy_rx -n` now checks the byte count for the selected format before
  opening a device or output. Large requests could previously wrap to
  zero bytes and report success. WAV mode validates the full request
  before applying the file size cap
  ([#110](https://github.com/jasonherald/libairspy-rs/issues/110)).
- Packed RAW captures (`airspy_rx -t 5 -p 1`) now require `-n` to be a
  multiple of eight. Previously a successful capture could end with too
  few bytes to decode the requested samples. Omit `-n` for an unrestricted
  stream or use `-p 0` for single-sample limits
  ([#111](https://github.com/jasonherald/libairspy-rs/issues/111)).

## [0.4.0] - 2026-12-19

### Breaking changes and migration from 0.3.x

Change the dependency in `Cargo.toml` to `libairspy-rs = "0.4.0"`.
Cargo keeps a `"0.3"` requirement on the 0.3 series.

- Flash writes and erases on a newly opened device now return
  `Error::Busy` until shutdown is confirmed. Keep a mutable handle and
  call `device.stop_rx()?` before programming, including after automatic
  RX termination. Use `Device::open_verified` to check the board identity.
  Split raw reads and writes into chunks of at most 256 bytes and check
  the full range with `spiflash::validate_range` first.
- Choose the sample type before selecting a rate. Remove any workaround
  that halved literal Hz for real or RAW output. Check
  `device.try_samplerates()?` for rate discovery errors and handle
  startup errors from each RX constructor.
- For workspace tools, use `--overwrite` to replace an existing regular
  backup with `airspy_spiflash -r`. Use a fresh path for `airspy_rx -r`
  because a startup or tuning failure can still truncate the file
  ([#162](https://github.com/jasonherald/libairspy-rs/issues/162)).
- The minimum Rust version remains 1.95. The optional Tokio integration
  now requires only Tokio's `sync` feature. Enable `rt` in your own
  Tokio dependency if your application uses the runtime. The smol
  adapter no longer pulls in `blocking`
  ([#92](https://github.com/jasonherald/libairspy-rs/pull/92)).

### Verified radio selection

- `Device::open_verified` checks for one matching Airspy and compares the
  opened board's identity with its USB serial. Existing discovery and open
  methods retain their behavior.
- Firmware and calibration writes stop on ambiguous, unreadable, busy
  or mismatched targets. Both tools accept `-s` and `--serial` and require
  a unique serial for writes with multiple radios connected. Reads by
  serial also verify board identity. Both tools reject explicit serial
  zero for reads and writes
  ([#96](https://github.com/jasonherald/libairspy-rs/issues/96)).

### Fixed

- RX startup now waits for the bulk endpoint to open and the initial
  transfer pool to be queued. The callback, iterator, Tokio and smol
  APIs return endpoint and immediately observable submission errors
  after worker cleanup and a receiver shutdown attempt
  ([#103](https://github.com/jasonherald/libairspy-rs/issues/103)).
- Device open validates the complete firmware sample-rate table. A failed
  probe disables rate selection and RX on that handle while preserving
  diagnostics and verified maintenance. `Device::try_samplerates()` reports
  the error and `Device::samplerates()` returns an empty list. Only a stalled
  count query on identified rc3 firmware permits inferred rates, labeled by
  `Device::samplerates_inferred()`, `airspy_info` and `airspy_rx`. Truncated
  version replies cannot enable the legacy rate or packing exceptions.
  `airspy_rx` honors bias-off even when rate discovery fails. On a valid
  rate it calls `Device::prepare_rx()` to confirm shutdown and packing
  before creating or truncating the output. RX startup reuses a confirmed
  shutdown until the next attempt to enable the receiver
  ([#101](https://github.com/jasonherald/libairspy-rs/issues/101)).
- `Device::set_samplerate` rejects invalid table indices and off-table
  rates that would round or overflow before touching the USB endpoint.
  The new `Device::select_samplerate` also returns the configured output
  Hz. `airspy_rx` uses that result for display and WAV headers and rejects
  signed or overflowing `-a` arguments
  ([#100](https://github.com/jasonherald/libairspy-rs/issues/100)).
- `Device::set_samplerate` now matches literal Hz against the rates
  advertised for the selected sample type. Previously, a real or RAW
  rate could select an IQ table entry and double the requested capture
  rate. Pass an index to select a specific firmware entry. `airspy_rx`
  also treats exactly 1,000,000 as Hz, matching the driver
  ([#99](https://github.com/jasonherald/libairspy-rs/issues/99)).
- SPI flash writes and erases now require a successful `Device::stop_rx`
  on each new handle and after RX. Both CLI writers confirm receiver OFF
  before erasing. Unconfirmed shutdown, unjoined workers and overlapping
  flash requests on one handle return `Error::Busy` before programming.
  Reads remain available during RX
  ([#150](https://github.com/jasonherald/libairspy-rs/issues/150)).
- Raw SPI flash reads and writes now require 1–256 bytes fully within
  the 1 MiB flash. Numbered erases accept only sectors 2 through 13.
  Invalid requests return `Error::InvalidParam` before USB access.
  Use `spiflash::validate_range` before splitting larger buffers.
  The tools share these limits and still support full backups
  ([#95](https://github.com/jasonherald/libairspy-rs/issues/95)).
- `airspy_spiflash -r` preserves existing backups on USB or file errors.
  It saves the complete range to a temporary file in the destination
  directory before publishing it. Replacing a regular file requires
  `--overwrite`. The firmware confirmation flag `--force` is rejected for
  reads ([#97](https://github.com/jasonherald/libairspy-rs/issues/97)).
- Both flash writers flush the plan before erase and protect programming
  and verification from closed pipes and Ctrl+C. On Unix this includes
  SIGTERM and SIGHUP ([#106](https://github.com/jasonherald/libairspy-rs/issues/106)).
- `airspy_spiflash` and `airspy_calibrate` read back every programmed
  byte before returning success. Transfer errors and mismatches report
  the flash address and recovery guidance
  ([#94](https://github.com/jasonherald/libairspy-rs/issues/94)).
- `airspy_spiflash` now restricts firmware replacements to address zero
  and the first 64 KiB. It checks the image layout and displays the
  target serial, erase range and program range before erasing. Reads
  still cover the full 1 MiB ([#93](https://github.com/jasonherald/libairspy-rs/issues/93)).
- Ordinary tests and coverage runs use simulated device discovery. USB
  enumeration and receiver setup are confined to opt-in hardware tests
  ([#98](https://github.com/jasonherald/libairspy-rs/issues/98)).

## [0.3.1] - 2026-12-19

### Manual gain control

- `Device::set_manual_gain(lna, mixer, vga)` disables both automatic gain
  controls (AGCs) and applies the three gains in the same order as the
  linearity and sensitivity presets. Individual setters retain their
  existing behavior for callers that control each stage separately.
- An R2 can retain AGC across processes, raising the noise floor even
  after a manual gain change ([#73](https://github.com/jasonherald/libairspy-rs/issues/73)).
  `airspy_rx` now disables both AGCs for individual and default gains.
  If any gain request fails, it exits before opening the output file.

## [0.3.0] - 2026-12-19

To upgrade from 0.2.x, set `libairspy-rs = "0.3"` in `Cargo.toml`.
The public API is unchanged. If you use packed samples, check any
assumptions about the number of samples per transfer.

### Changed

- The CLI tools now use Jiff in place of the unmaintained `chrono` crate.
  WAV filenames and calibration timestamps retain their local-time formats.

### Fixed

- **Restore unpacked samples when reopening an Airspy** ([#73](https://github.com/jasonherald/libairspy-rs/issues/73)).
  An R2 can retain packing after an application exits. The next capture
  could look like broadband noise even at the expected sample rate.
  Both open paths now disable packing as the C driver does. If the
  request fails transiently, RX retries before selecting a buffer size.
  The reader also requests receiver OFF after a terminal USB error or
  callback exit, even when the caller keeps the device open.
- **RX stops if the USB endpoint goes silent** ([#72](https://github.com/jasonherald/libairspy-rs/issues/72)).
  Each 500 ms wait without a completion now counts toward the same 64
  retries as short reads and transient USB errors. A full transfer resets
  the count. With no completions at all, the reader stops after about
  32.5 seconds and releases waiting consumers. If RX stops unexpectedly,
  `airspy_rx` now reports an incomplete capture and exits with status 1.
  Ctrl-C, the requested sample count and the WAV size limit still end
  captures normally.
- **Packed (`-p 1`) captures now match the C library's transfer size.**
  Each packed USB transfer carries 147,456 bytes, yielding 98,304 scalar
  samples (49,152 IQ pairs). Previously, packed captures used 262,144
  bytes per transfer, yielding 174,762 scalar samples (87,381 IQ pairs).
  Unpacked transfers remain at 262,144 bytes. No driver API changes.

### Airspy R2 verification

All 10 device tests passed on both rc10-0 and rc10-6 firmware.
Three-second captures sustained 9.970–9.975 MSPS with zero reported
drops. A separate 190-second capture on rc10-6 delivered all 1.9 billion
requested Float32 IQ pairs. See the [test results in PR #84](https://github.com/jasonherald/libairspy-rs/pull/84).

## [0.2.1] - 2026-09-20

Driver refinements from the #74 review (deferred from 0.2.0 as issue #75).
These change USB init/streaming behavior, so each is **re-validated on real
Airspy hardware before this version is published**. No API changes.

### Changed

- **`open_serial` / `list_devices` now read the serial from the device's
  string descriptor** (opening each candidate, as the C library does)
  instead of trusting nusb's enumeration-time `DeviceInfo::serial_number`,
  which can be `None` for a present device — previously dropping a
  supported Airspy and making `open_serial` return `NotFound`.
- **Endpoint-halt clears now use nusb's `Endpoint::clear_halt`**, which
  resets the host-side data toggle (a bare `CLEAR_FEATURE` control transfer
  did not). After a halt reset following bulk traffic the host/device
  toggles could otherwise diverge and stall subsequent transfers. This is
  the `libusb_clear_halt` behavior `airspy.c` relies on.
- **`start_rx` clears the halt synchronously between the receiver-mode OFF
  and RX commands** (`OFF → clear_halt → RX → threads`), matching
  `airspy_start_rx`, instead of deferring it into the reader thread.

### Fixed

- **A persistent bulk-transfer error storm no longer spins the reader.** On
  top of the immediate stop for unrecoverable `Stall`/`InvalidArgument`
  (0.2.0), a run of consecutive non-fatal errors with no successful
  transfer in between now stops the stream after a bounded count (with a
  short backoff between retries). A single transient fault is still
  tolerated — the run resets on the next good transfer.
- **Pool-exhaustion drops** were already counted in 0.2.0; unchanged here.

## [0.2.0] - 2026-09-19

Minor bump (pre-1.0 breaking, per this file's versioning note): the USB
backend swap changes the error types carried by `Error`.

### Changed

- **USB backend migrated from `rusb` (libusb) to `nusb` 0.2** — a pure-Rust,
  no-C-dependency async USB stack. The streaming reader now keeps a pool of
  16 bulk transfers in flight (matching the C `airspyone_host` ring) via
  nusb's `Endpoint` submit / `wait_next_complete` / resubmit loop, replacing
  the previous single synchronous `read_bulk`. The device/control/streaming
  method surface (`open`, `start_rx`, etc.) is unchanged.
- **BREAKING:** `Error::Usb` now wraps `nusb::Error` (was `rusb::Error`), and
  a new `Error::Transfer(nusb::transfer::TransferError)` variant carries
  control-transfer failures (bulk-completion errors are handled inside the
  streaming worker — dropped, or stopped on an unrecoverable status — and
  are not returned to callers). Both keep the `AIRSPY_ERROR_LIBUSB (-1000)`
  code/name. Downstreams that matched on the inner error type must update.

### Fixed

- **Stream starvation and periodic `EIO`/`Fault` under load.** The old
  single-transfer reader starved the USB pipe between reads, dropping the
  stream on newer kernels. The 16-in-flight pool keeps the pipe fed, and the
  reader now tolerates transient bulk-transfer errors (drops the buffer,
  resubmits, and keeps streaming), stopping only on a genuine device
  disconnect rather than aborting on the first non-timeout error.

## [0.1.0] - 2026-08-27

First release: a pure-Rust port of all implemented `airspyone_host`
functionality — library and all eight tools — validated against an
Airspy R2.

### Added

- **`libairspy-rs` library** (license `BSD-3-Clause AND MIT`), a
  faithful wire-compatible port of `libairspy`:
  - Device enumeration, open (plain and by 64-bit serial), and controls for
    frequency, sample rate
    (index-or-Hz), individual LNA/mixer/VGA gains, linearity and
    sensitivity composite gain tables, AGCs, bias tee, 12-bit sample
    packing, receiver mode.
  - Board reads: board id, firmware version string, part id + serial.
  - Peripheral access: si5351c and R820T register read/write, the
    GPIO/GPIO-direction surface, SPI flash read/write/erase.
  - Streaming: the C 8-buffer ring as a sync `read_bulk` reader plus
    consumer thread; callback API (`start_rx`), blocking iterator
    (`rx_blocks`), and feature-gated `tokio`/`smol` adapters.
  - Bit-exact IQ converters ported from the last all-MIT upstream
    revision (`bd15be38`), golden-vector tested against the C
    implementation (int16 and float32 both bit-exact).
  - A mockable `UsbTransport` seam: the entire control and streaming
    surface is unit-tested without hardware (wire-level
    request/response assertions against independently transcribed
    constants).
  - Device-gated integration tests (`--ignored`) covering identity,
    the control surface, every sample type, packed capture, sustained
    zero-drop throughput, and stream restarts.
- **`airspy-tools`** (GPL-2.0-or-later, unpublished): ports of all
  eight CLIs — `airspy_info`, `airspy_rx` (incl. SDR#-compatible WAV
  output), `airspy_gpio`, `airspy_gpiodir`, `airspy_si5351c`,
  `airspy_r820t`, `airspy_spiflash`, `airspy_calibrate` — with
  C-diffable output and C-semantics argument parsing.
- Workspace scaffold and CI (fmt/clippy/test, feature matrix, docs,
  MSRV 1.95, cross-platform, CodeQL, cargo-audit, cargo-deny,
  coverage), licensing and upstream attribution.

### Changed

Deviations from the C implementation, each documented at its code
site. Upstream bugs are fixed rather than propagated:

- Converter out-of-bounds accesses (packed-tail unpack,
  `translate_fs_4`) and the half-uninitialized int16 converter reset.
- `airspy_rx`'s `-b` serial-number copy-paste bug.
- WAV `dwAvgBytesPerSec` missing the channel factor, and the WAV
  size-field wrap past 4 GiB (captures stop at the RIFF limit).
- Flash bounds checks that ignored the address.
- `strtoul`/`atoi` silent truncations on values bound for hardware.
- Register writes to C's unset-selection sentinel registers.
- Destructive tool operations (`airspy_gpiodir -w`, `airspy_spiflash
  -w`, `airspy_calibrate -w`) require an explicit `--force`.
- Failed tool operations exit nonzero (C exits 0).
- `airspy_config_read`/`airspy_config_write` are omitted: they exist
  only as header declarations upstream, with no implementation.

### Validated

- Airspy R2 (firmware `AirSpy NOS v1.0.0-rc10`): 8/8 device-gated
  tests; 9.965 MSPS sustained with zero dropped samples; every tool
  read path byte-identical to C `airspy 1.0.10`; gain chain verified
  (+55.8 dB across the linearity range); LED/register/bias-tee write
  round-trips confirmed.
