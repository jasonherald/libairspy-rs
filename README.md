# libairspy-rs

[![Codacy Badge](https://app.codacy.com/project/badge/Grade/76a82bc8c8124d67abc41efb5dd2b63b)](https://app.codacy.com/gh/jasonherald/libairspy-rs/dashboard?utm_source=gh&utm_medium=referral&utm_content=&utm_campaign=Badge_grade)
[![Codacy Badge](https://app.codacy.com/project/badge/Coverage/76a82bc8c8124d67abc41efb5dd2b63b)](https://app.codacy.com/gh/jasonherald/libairspy-rs/dashboard?utm_source=gh&utm_medium=referral&utm_content=&utm_campaign=Badge_coverage)
[![crates.io](https://img.shields.io/crates/v/libairspy-rs.svg)](https://crates.io/crates/libairspy-rs)
[![docs.rs](https://img.shields.io/docsrs/libairspy-rs)](https://docs.rs/libairspy-rs)

Pure-Rust port of [airspyone_host](https://github.com/airspy/airspyone_host) —
USB driver and CLI tools for the Airspy R2 / Mini software-defined radio
receivers. The driver uses [`nusb`] for USB access and needs no C library.

The port covers the `libairspy` control and streaming APIs and all eight
CLI tools. The original 10 device tests passed on an Airspy R2 with both rc10-0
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

- **Faithful port.** Same USB wire behavior, same sample-pipeline
  semantics, DSP output validated against golden vectors generated from
  the C converters (bit-exact for both int16 and float32). Tool output
  is diffable against the C tools.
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
- **No `unsafe` in the library.** `unsafe_code = "deny"`
  workspace-wide; the tools crate carries a single documented
  exception (`signal(SIGPIPE, SIG_DFL)` for C-parity pipe behavior).

## Using the driver

```toml
[dependencies]
libairspy-rs = "0.3.1"
```

An R2 can retain automatic gain control (AGC) across applications. If
stations disappear after switching apps, try `device.set_linearity_gain(14)?`
or add `-g 14` to your `airspy_rx` command. Both the linearity
and sensitivity presets disable LNA and mixer AGC. For custom gains,
`device.set_manual_gain(9, 6, 10)?` selects manual mode and sets the LNA,
mixer and VGA to the same values as linearity 14.
See the [R2 measurements](https://github.com/jasonherald/libairspy-rs/issues/73#issuecomment-7873329925).

## Building

The minimum supported Rust version is 1.95. For development, rustup uses
the stable release pinned in `rust-toolchain.toml`.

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
```

## Contributing

Protected `main`; all changes land via feature-branch pull requests,
reviewed by CodeRabbit, Codacy, and a human. CI enforces rustfmt,
clippy (`-D warnings`), tests, cargo-deny, cargo-audit, and CodeQL.

## License

- `libairspy-rs` crate: [BSD-3-Clause AND MIT](crates/libairspy/LICENSE)
- `airspy-tools` crate: [GPL-2.0-or-later](crates/airspy-tools/LICENSE)

[`nusb`]: https://crates.io/crates/nusb
[`libairspy-rs`]: https://crates.io/crates/libairspy-rs
[`librtlsdr-rs`]: https://github.com/jasonherald/librtlsdr-rs
