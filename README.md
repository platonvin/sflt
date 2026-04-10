# SFLT SoundFont Player

Hey! If you're reading this, chances are you're interested in compiling, modifying or messing around with the SFLT codebase. It's a bit of a mess, but we'll get through it together.

## Compiling

SFLT is written in the [Rust](https://rustup.rs/) programming language. If you want to compile SFLT yourself, make sure you have an up-to-date version of Rust (and its bundled package manager, Cargo) installed on your PC.

You should choose either `wgpu` **(Metal/DX12/Vulkan)** or `glow` **(OpenGL)** for the rendering backend. \
On **Windows**, `glow` is used in official builds for performance/compatibility reasons, while **MacOS/Linux** builds use `wgpu`.

To compile the **FL Studio** version of SFLT, use the following command in the workspace root (the folder this README file is in):

For **wgpu** rendering: `cargo build -p=sflt-fl --features=wgpu --release` \
For **glow** rendering: `cargo build -p=sflt-fl --features=glow --release`

The resulting binary will be placed in `target/release/`.

To compile the **VST3/CLAP** version of SFLT, use this command instead:

For **wgpu** rendering: `cargo xtask bundle sflt-nih --features=wgpu --release` \
For **glow** rendering: `cargo xtask bundle sflt-nih --features=glow --release`

The resulting binary will be placed in `target/bundled/`.

For a non-optimized debug build, just omit the `--release` part from any of these commands. (If you needed me to tell you that, maybe brush up on your Rust skills before diving into the codebase.)

For **Windows**, you can run `cargo i` to copy native FL Studio plugin to its Generators (i.e. install).
A local (-march=native) installation could be
```bash
sflt> cargo -Z"build-std=std,panic_abort" build -p sflt-fl --features glow --profile native
sflt> cargo i
```

> NOTE: You should **NOT** try to compile both versions of SFLT at once. The `sflt-common` crate conditionally enables and disables certain parts of its code based on the `fl` feature flag. This will lead to messed up builds if you try to compile FL and non-FL versions in one go, because of [feature unification](https://doc.rust-lang.org/cargo/reference/features.html#feature-unification) in Cargo.

On Mac, the **AU** version of SFLT is built with [`clap-wrapper`](https://github.com/free-audio/clap-wrapper). You'll need to download `clap-wrapper` and configure it to turn the CLAP build into an AU bundle. I used [this guide](https://github.com/robbert-vdh/nih-plug/issues/63#issuecomment-2403367665) to get it working on my machine.

## Codebase structure

The codebase is divided into several crates. Here's what they do:

### `sfl2`

This is the SoundFont synthesis engine at the heart of SFLT.  This crate handles loading SoundFonts and (most of) the actual audio synthesis process. The only parts not handled here are `ExclusiveClass` processing, panning, and chorus/reverb.

### `sflt-common`

This crate contains the shared code between the FL and VST3/CLAP/AU versions of SFLT, including:

- The UI code
- Configuration saving/loading
- Managing the shared SoundFont database
- Wrangling the plugin's various parameters into a somewhat unified format
- FX processing (someday)

The vast majority of the code in `sflt-common` is in the (admittedly huge and messy) `gui.rs` module. This contains the entirety of SFLT's `egui`-based user interface.

### `sflt-fl`

This is the native FL Studio version of SFLT. It's built with a custom fork of the `fpsdk` crate, which provides a Rust binding for the C++ FL Studio SDK.

SFLT forks a lot of crates, usually to do gross things that their public APIs don't allow. All of the forks are available on [my GitHub](https://github.com/estroBiologist) if you need them.

### `sflt-nih`

This is the VST3/CLAP/AU version of SFLT, built with a fork of the `nih_plug` plugin framework. It's big, it's messy, but it works. Not much else to say about this one.

### `xtask`

Just a helper crate that allows calling `xtask` from the command line.
