# Design Requirements

## Cross platform support
Any desktop platform supported by the Godot editor should be supported by `gdenv`.
This includes:
- Windows (x86 and ARM, 64-bit and 32-bit).
- macOS (x86 and ARM, 64-bit only).
- Linux (x86 and ARM, 64-bit and 32-bit).

## Standalone version management
A user must be able to install/list/switch/uninstall Godot versions
and launch a specific installed version, with zero project context involved.
E.g. A project config file should not be needed.
Addon sync and `.gdextension` file generation is not supported in this mode.

## Project-scoped operation
A directory can declare "this is a gdenv-managed project" and get its
Godot version, run args, addons, and GDExtension config resolved
automatically when gdenv is invoked at or below that directory.

## Cargo project integration
All of the above logic must be usable *as a library* from inside
a compiled Godot-Rust crate. I.e. a project can depend on `gdenv-lib` directly
and drive it from its own `run_godot.rs` via `cargo run`, without the `gdenv`
CLI binary being installed, on `PATH`, or involved at all.

## Godot GDExtension discoverability
However gdenv was invoked, **Godot** must be able to locate the gdextension
shared-library artifacts for the platform/profile it's running.
This includes running the Godot editor and exporting a Godot game (via editor or CLI).
