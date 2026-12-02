# ferrokit

An independent Rust GUI toolkit targeting behavioral compatibility with a subset of Qt: the object model, the event loop, signals and slots,
painting, text layout, style sheets, widgets and layouts, and a Win32 platform layer.

> **Status: 0.x, unstable API, not published to crates.io.**
> Windows x86_64 is the primary desktop target (`Win32` + opt-in `DirectComposition`).
> macOS (`objc2 0.6` AppKit main-thread checks) and Linux (`x11rb` under Xvfb + pure-Rust `wayland-client` with in-process `wayland-server` tests) are actively tested in CI, though full interactive desktop QA on real macOS/Wayland hardware remains experimental.

## Why

ferrokit came out of porting a PySide6 desktop application to Rust. The two versions ran on
different UI stacks, so keeping their behaviour in step was hard. Implementing the parts of Qt that
the application relies on, with Qt's own semantics, lets code written against Qt's model be ported
without rediscovering how each widget and layout behaves.

## Crates

| crate | contents |
|---|---|
| `ferrokit-core` | object model (parent and child objects, properties, meta objects), events, event loop, signals and slots, timers, threads, I/O helpers |
| `ferrokit-gui` | geometry, colours, painter (software rasteriser), text shaping and fonts, images |
| `ferrokit-platform` | native windows, screens, cursor, clipboard, tray icons, menus, dialogs (Win32, Cocoa/AppKit, Linux X11 & Wayland) |
| `ferrokit-widgets` | widgets, layouts, style sheets (QSS), tool tips, menus |
| `ferrokit-derive` | derive macro for the object model |
| `ferrokit-model` | standalone concurrency model (`loom`, `shuttle`, `ThreadSanitizer`, `kani`) mirroring `ferrokit-core`'s 9-level lock hierarchy |

See [ARCHITECTURE.md](ARCHITECTURE.md) for the crate dependency graph, backend matrix, and verification pyramid, and [deny.toml](deny.toml) for the dependency license policy (`cargo deny check licenses`).

## How close to Qt is it?

Behaviour was aligned with Qt 6.11 by comparing against it, mostly through PySide6 6.11.2, and the
tests pin the cases that were compared. It is a subset and not a drop-in replacement: many
differences remain, and the API follows Qt's semantics rather than its C++ signatures.

## Building and testing

```
cargo build
cargo test --workspace
```

- Tests share process-wide state, so `.cargo/config.toml` runs them one thread at a time.
- Many tests use Windows system fonts (Segoe UI, Arial, Microsoft JhengHei and others). On Linux,
  CI installs the Microsoft core fonts and Noto CJK to get the same families.
- `tools/run_test_binaries.py` runs every test binary on its own with a time limit.
- Developed and tested with the current stable Rust toolchain (rustc 1.98.1 at the time of writing);
  CI uses the toolchain that GitHub's runner images provide and prints its version in the log. No
  minimum supported Rust version is tested or promised. The crates use edition 2024, and the locked
  dependency `unicode-segmentation` alone needs Rust 1.85.

## Environment variables

| variable | effect |
|---|---|
| `FERROKIT_ENABLE_DCOMP=1` | use the DirectComposition presenter on Windows (opt-in; it falls back to the layered-window presenter on failure) |
| `FERROKIT_RESIZE_DEBUG=1` or a path | log interactive-resize diagnostics to stderr and a file |
| `FERROKIT_STARTUP_TRACE=1` or a path | log startup timing |
| `FERROKIT_FONT_ENGINE=outline` | force the generic outline font backend |
| `FERROKIT_HEADLESS` | macOS back end only: treat the session as headless (`CI`, `GITHUB_ACTIONS` and `QT_QPA_PLATFORM=offscreen` do the same) |

## License

`ferrokit-gui`, `ferrokit-platform`, `ferrokit-widgets`, `ferrokit-derive`, `ferrokit-model`, and
`fuzz` are dual-licensed under `MIT OR Apache-2.0` ([LICENSE-MIT](LICENSE-MIT),
[LICENSE-APACHE](LICENSE-APACHE)). `ferrokit-core` is licensed under
`(MIT OR Apache-2.0) AND BSD-3-Clause` due to Robert Penner's easing equations in
`crates/ferrokit-core/src/animation/easing.rs` ([LICENSES/BSD-3-Clause.txt](LICENSES/BSD-3-Clause.txt),
[NOTICE](NOTICE)).

ferrokit is an independent Rust GUI toolkit targeting observable behavioral compatibility with Qt 6
APIs; see [NOTICE](NOTICE) for third-party attributions. Qt is a registered trademark of The Qt
Company Ltd. and its subsidiaries; this project is independent and is not affiliated with, endorsed
by, or sponsored by The Qt Company.

Every source file starts with an `SPDX-License-Identifier` line matching its license
(`MIT OR Apache-2.0`, or `(MIT OR Apache-2.0) AND BSD-3-Clause` for `easing.rs`). Unless you
explicitly state otherwise, any contribution intentionally submitted for inclusion in ferrokit is
dual-licensed as `MIT OR Apache-2.0`, without any additional terms or conditions.
