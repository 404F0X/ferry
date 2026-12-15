# vendor/

`quinn-proto/` is quinn-proto 0.11.19 from crates.io (MIT OR Apache-2.0, licenses alongside),
used through `[patch.crates-io]` in the workspace `Cargo.toml`. One change, marked
"Ferry patch":

- `congestion::Controller::pacing_rate()` (default `None`): a controller may set its own pacing
  rate. Upstream quinn always paces at 1.25 x window / smoothed RTT. FerryCC v3 needs a wide
  window (to keep sending through Wi-Fi ACK gaps) and pacing at its rate estimate (so the wide
  window does not become a queue); see `core/src/cc.rs`.
- `lib.rs`: `#![allow(deprecated)]` (upstream warnings, now compiled as a path dependency).
- `connection/mod.rs`: where the pacer is asked for a delay, a controller rate is converted
  into the window the pacer would turn into that rate.

To update quinn-proto: copy the new release here and re-apply the two marked hunks.
