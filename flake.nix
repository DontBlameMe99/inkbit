{
  description = "Inkbit, a Noctalia bar widget plugin";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    crane.url = "github:ipetkov/crane";
    flake-utils.url = "github:numtide/flake-utils";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    # The parity harness is a separate crate in this repository, not on
    # crates.io, so it is built from the pinned source.
    noctalia-rs = {
      url = "github:lumi673/noctalia-rs";
      flake = false;
    };
  };

  outputs = {
    self,
    nixpkgs,
    crane,
    flake-utils,
    rust-overlay,
    ...
  } @ inputs:
    flake-utils.lib.eachDefaultSystem (
      system: let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [(import rust-overlay)];
        };

        inherit (pkgs) lib;

        rustToolchain = pkgs.rust-bin.stable.latest.minimal.override {
          extensions = [
            "rust-src"
            "rustfmt"
            "clippy"
            "rust-analyzer"
          ];
          # The release helper, so `cargo build --target
          # x86_64-unknown-linux-musl` works from the dev shell.
          targets = ["x86_64-unknown-linux-musl"];
        };

        craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;

        # The crate build reads noctalia.toml and embeds assets/, so the
        # generated plugin directory is the only thing worth filtering out.
        src = lib.cleanSourceWith {
          src = ./.;
          filter = path: _type:
            !(builtins.elem (baseNameOf (toString path)) [
              "inkbit"
              "target"
              ".tmp"
              ".git"
            ]);
        };

        commonArgs = {
          inherit src;
          strictDeps = true;
          pname = "inkbit";
        };

        cargoArtifacts = craneLib.buildDepsOnly commonArgs;

        plugin = craneLib.mkCargoDerivation (
          commonArgs
          // {
            inherit cargoArtifacts;
            pname = "inkbit-plugin";
            doCheck = false;
            doInstallCargoArtifacts = false;
            buildPhaseCargoCommand = "cargo build --release --locked --package inkbit";
            installPhaseCommand = ''
              mkdir -p $out/inkbit
              target/release/inkbit emit $out/inkbit inkbit-helper
              cp target/release/inkbit $out/inkbit/inkbit-helper
              chmod +x $out/inkbit/inkbit-helper
            '';
          }
        );

        harness = craneLib.buildPackage {
          pname = "noctalia-harness";
          version = "0.4.0";
          src = inputs.noctalia-rs + "/harness";
          cargoLock = inputs.noctalia-rs + "/harness/Cargo.lock";
          doCheck = false;
          strictDeps = true;
        };
      in {
        formatter = pkgs.alejandra;
        packages.default = plugin;
        packages.harness = harness;

        checks = {
          build = plugin;

          clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
            }
          );

          test = craneLib.cargoTest (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoTestExtraArgs = "--workspace";
            }
          );

          fmt = craneLib.cargoFmt {
            inherit src;
          };
        };

        devShells.default = craneLib.devShell {
          checks = self.checks.${system};
          inputsFrom = [plugin];

          packages = with pkgs; [
            rustToolchain
            harness
            bacon
            cargo-audit
            cargo-deny
            cargo-nextest
            cargo-tarpaulin
          ];

          RUST_BACKTRACE = "1";
        };
      }
    );
}
