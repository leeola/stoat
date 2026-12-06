{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/master";
    rust-overlay.url = "github:oxalica/rust-overlay";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      flake-utils,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };
        rust-toolchain = (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
          extensions = [ "rust-analysis" ];
        };

        # The darwin target rides in the devshell only, so scripts/check-darwin.sh
        # has a std to type-check against while the package builds keep the
        # host-only toolchain and their closures stay as they are. Built from the
        # toolchain file rather than by a second override on rust-toolchain, so
        # the extension list is stated once.
        devToolchain = (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
          extensions = [ "rust-analysis" ];
          targets = [ "aarch64-apple-darwin" ];
        };

        rustPlatform = pkgs.makeRustPlatform {
          cargo = rust-toolchain;
          rustc = rust-toolchain;
        };

        # winit and wgpu dlopen these at runtime, so nothing links them at
        # build time and an RPATH on the installed binary is what finds them.
        runtimeLibs = with pkgs; [
          wayland
          libxkbcommon
          libGL
          vulkan-loader
          libx11
          libxcursor
          libxrandr
          libxi
        ];

        # The CPU the general-purpose packages compile for.
        #
        # x86-64-v3 (AVX2, FMA, BMI2) is every Intel from Haswell (2013) and
        # every AMD from Zen (2017) onward, so the floor excludes no machine
        # that runs a GPU terminal, and a named level keeps the build
        # reproducible across builders. Apple Silicon gets no floor: the
        # aarch64-apple-darwin target already defaults to the M1 feature set,
        # which every Mac that runs this code has.
        floorTargetCpu = if pkgs.stdenv.hostPlatform.isx86_64 then "x86-64-v3" else null;

        # The commit the flake builds, for the stamp the build scripts put in
        # each binary. The package source is a store copy with no `.git` and the
        # sandbox has no git, so the scripts find no repository to ask. A dirty
        # tree reports its HEAD with a `-dirty` suffix.
        commit = self.rev or self.dirtyRev or "unknown";

        # The time of that commit, as `YYYY-MM-DDTHH:MM:SSZ`. A git flake's
        # last-modified time is the committer time of its commit, and
        # `lastModifiedDate` holds it as `YYYYMMDDHHMMSS` in UTC.
        commitTime =
          let
            stamp = self.lastModifiedDate or "";
            part = start: len: builtins.substring start len stamp;
          in
          if builtins.stringLength stamp == 14 then
            "${part 0 4}-${part 4 2}-${part 6 2}T${part 8 2}:${part 10 2}:${part 12 2}Z"
          else
            "unknown";

        # Derivation attributes shared by every package, compiled for
        # `targetCpu`: a rustc `-C target-cpu` name, or null for the target's
        # default. `native` works, but a derivation's hash does not cover the
        # builder's CPU, so a native build that reaches another machine through
        # a cache carries instructions that machine may lack.
        #
        # pkg-config and zlib serve libgit2-sys and libz-sys. libduckdb-sys
        # links nixpkgs' libduckdb, which ships no pkg-config file, so the two
        # DUCKDB_* variables point its build script at the `lib` and `dev`
        # outputs. The `duckdb` crate's version encodes the DuckDB release its
        # checked-in bindings declare (1.10505.0 binds DuckDB 1.5.5), so a flake
        # update that moves `pkgs.duckdb` to another release takes the matching
        # `duckdb = "=..."` pin in Cargo.toml in the same commit, and the
        # reverse.
        commonPackage = targetCpu: mkPackage: {
          version = "0.1.0";
          # A git flake's source holds only tracked and staged files, so
          # `target/` and the untracked `.cargo/config.toml` (whose job limit
          # would throttle a Nix build) never reach the store.
          src = self;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [
            pkgs.zlib
            pkgs.duckdb
          ];
          # The verification commands in CLAUDE.md own testing, and the workspace
          # tests need the devshell's software-rasterizer setup.
          doCheck = false;
          # Silence nixpkgs cc-wrapper's target-mismatch warning emitted
          # when Rust's `cc` crate canonicalizes Apple triples before
          # invoking clang (e.g. `aarch64-apple-darwin` -> `arm64-apple-macosx`).
          NIX_CC_WRAPPER_SUPPRESS_TARGET_WARNING = "1";
          # The libduckdb outputs the comment over commonPackage describes.
          DUCKDB_LIB_DIR = "${pkgs.duckdb.lib}/lib";
          DUCKDB_INCLUDE_DIR = "${pkgs.duckdb.dev}/include";
          RUSTFLAGS = pkgs.lib.optionalString (targetCpu != null) "-C target-cpu=${targetCpu}";
          # Both binaries' build scripts read these in place of git.
          STOAT_COMMIT = commit;
          STOAT_COMMIT_TIME = commitTime;
          # `pkg.withTargetCpu "znver4"` rebuilds the same package for a named
          # CPU, for a consumer that wants a machine-specific build that stays
          # reproducible.
          passthru.withTargetCpu = mkPackage;
        };

        # The macOS icon, rendered from the same SVG the Linux desktop entry
        # names so the two platforms never drift apart. A separate derivation
        # keeps an icon edit from rebuilding the Rust workspace.
        stoattyIcns =
          pkgs.runCommand "stoatty.icns"
            {
              nativeBuildInputs = [
                pkgs.resvg
                pkgs.libicns
              ];
            }
            ''
              for size in 16 32 128 256 512; do
                resvg -w $size -h $size ${./assets/stoatty.svg} icon_$size.png
              done
              png2icns $out icon_16.png icon_32.png icon_128.png icon_256.png icon_512.png
            '';

        mkStoat =
          targetCpu:
          rustPlatform.buildRustPackage (
            commonPackage targetCpu mkStoat
            // {
              pname = "stoat";
              cargoBuildFlags = [
                "-p"
                "stoat_bin"
              ];
              meta = {
                description = "The stoat editor CLI";
                mainProgram = "stoat";
              };
            }
          );

        # Both binaries in one derivation. stoatty resolves `stoat` as a
        # sibling of its own executable before consulting PATH, so shipping
        # them together needs no wrapper and cannot skew versions.
        mkStoatty =
          targetCpu:
          rustPlatform.buildRustPackage (
            commonPackage targetCpu mkStoatty
            // {
              pname = "stoatty";
              cargoBuildFlags = [
                "-p"
                "stoatty_bin"
                "-p"
                "stoat_bin"
              ];

              # Linux gets a desktop entry, macOS an app bundle. The bundle's
              # MacOS directory links to bin/ rather than holding a copy, so a
              # Finder launch runs the same file as a shell launch and the
              # sibling `stoat` lookup still lands next to it.
              postInstall =
                if pkgs.stdenv.hostPlatform.isDarwin then
                  ''
                    app=$out/Applications/Stoatty.app/Contents
                    install -Dm444 assets/Info.plist $app/Info.plist
                    install -Dm444 ${stoattyIcns} $app/Resources/stoatty.icns
                    ln -s $out/bin $app/MacOS
                  ''
                else
                  ''
                    install -Dm444 assets/stoatty.desktop $out/share/applications/stoatty.desktop
                    install -Dm444 assets/stoatty.svg $out/share/icons/hicolor/scalable/apps/stoatty.svg
                  '';

              # An RPATH rather than a wrapper that sets a library path.
              # stoatty spawns shells, and a wrapper's environment leaks into
              # every child process the user starts from one.
              postFixup = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
                patchelf --add-rpath "${pkgs.lib.makeLibraryPath runtimeLibs}" $out/bin/stoatty
              '';

              meta = {
                description = "GPU terminal hosting the stoat editor";
                mainProgram = "stoatty";
              };
            }
          );

        packages = rec {
          stoat = mkStoat floorTargetCpu;
          stoatty = mkStoatty floorTargetCpu;

          # The machine-specific channel. Built on the machine that runs them,
          # these use every instruction its CPU has.
          stoat-native = mkStoat "native";
          stoatty-native = mkStoatty "native";

          default = stoatty;
        };
      in
      {
        inherit packages;

        apps = {
          stoat = {
            type = "app";
            program = "${packages.stoat}/bin/stoat";
          };
          stoatty = {
            type = "app";
            program = "${packages.stoatty}/bin/stoatty";
          };
        };

        devShell = pkgs.mkShell (
          rec {
            buildInputs =
              with pkgs;
              [
                pkg-config
                binutils
                gcc
                rust-analyzer
                # using a hardcoded rustfmt version to support nightly rustfmt features.
                rust-bin.nightly."2026-11-11".rustfmt
                devToolchain
                # Drives the feature-powerset compile check in scripts/check-features.sh.
                cargo-hack
                # The C compiler scripts/check-darwin.sh points the darwin target
                # at, for the crates that build C (tree-sitter, the grammars,
                # libgit2-sys, libz-sys). Zig ships the darwin libc headers; the
                # host gcc rejects Apple's flags.
                zig
                # The libduckdb every cargo build links. LD_LIBRARY_PATH below
                # picks its `lib` output up from this list.
                duckdb
                # A color emoji face for the terminal to fall back to. The
                # bundled faces cover text and symbols but carry no emoji, and
                # the fallback only finds an installed one.
                noto-fonts-color-emoji

              ]
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
                # GUI runtime libraries
                wayland
                libxkbcommon
                libGL
                # X11 fallback libraries
                libx11
                libxcursor
                libxrandr
                libxi
              ];

            # Library path for GUI applications
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (
              buildInputs
              ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [
                # Wayland runtime libraries
                pkgs.wayland
                pkgs.libxkbcommon
                pkgs.libGL
                pkgs.vulkan-loader
                # X11 fallback libraries
                pkgs.libx11
                pkgs.libxcursor
                pkgs.libxrandr
                pkgs.libxi
              ]
            );

            # Point fontconfig at the emoji face above. It adds to the standard
            # font directories rather than replacing them, so everything else
            # the machine has stays visible.
            FONTCONFIG_FILE = pkgs.makeFontsConf {
              fontDirectories = [ pkgs.noto-fonts-color-emoji ];
            };

            # Silence nixpkgs cc-wrapper's target-mismatch warning emitted
            # when Rust's `cc` crate canonicalizes Apple triples before
            # invoking clang (e.g. `aarch64-apple-darwin` -> `arm64-apple-macosx`).
            NIX_CC_WRAPPER_SUPPRESS_TARGET_WARNING = "1";

            # The version rule for this libduckdb is stated over commonPackage.
            DUCKDB_LIB_DIR = "${pkgs.duckdb.lib}/lib";
            DUCKDB_INCLUDE_DIR = "${pkgs.duckdb.dev}/include";

            # difftastic line-based diffing for TUI snapshots.
            DFT_OVERRIDE = "stoat/src/snapshots/*.snap:text";
          }
          // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            # Lavapipe, Mesa's software rasterizer. The renderer's headless
            # tests ask Vulkan for an adapter and fail when none answers, so
            # on a machine with no GPU driver lavapipe is what answers in this
            # shell.
            #
            # Registered through the loader's additive variable rather than
            # VK_ICD_FILENAMES, which replaces the driver list outright. This
            # shell also runs the real application, and pinning it to a
            # software rasterizer would make that render in software on a
            # machine that has a GPU.
            VK_ADD_DRIVER_FILES = "${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.${pkgs.stdenv.hostPlatform.parsed.cpu.name}.json";
          }
        );
      }
    );
}
