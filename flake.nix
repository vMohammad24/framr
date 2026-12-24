{
  description = "Framr - A Wayland screenshot tool written in Rust";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";
  };

  nixConfig = {
    extra-substituters = ["https://framr.cachix.org"];
    extra-trusted-public-keys = ["framr.cachix.org-1:Nn6BXpOrE0I1sO89xW8l2WVcf2FD4UqU6PD30sgRLZk="];
  };

  outputs = {
    self,
    nixpkgs,
    flake-utils,
    crane,
  }: let
    outputs = flake-utils.lib.eachDefaultSystem (
      system: let
        pkgs = import nixpkgs {inherit system;};
        craneLib = crane.mkLib pkgs;
        platform = pkgs.stdenv.hostPlatform;
        packRelocations =
          platform.isLinux
          && platform.isx86_64
          && platform.libc == "glibc"
          && pkgs.lib.versionAtLeast pkgs.stdenv.cc.libc.version "2.36"
          && pkgs.lib.versionAtLeast pkgs.stdenv.cc.bintools.bintools.version "2.38";

        cargoSrc = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = craneLib.filterCargoSources;
          name = "framr-cargo-source";
        };

        commonArgs = {
          src = cargoSrc;
          strictDeps = true;

          buildInputs = with pkgs; [
            dbus
            wayland
            libxkbcommon
            cairo
            pango
            libxcursor
            mesa
            libgbm
            libdrm
            libva-minimal
            ffmpeg
            alsa-lib
            pipewire
          ];

          nativeBuildInputs = with pkgs; [
            pkg-config
            rustPlatform.bindgenHook
            installShellFiles
          ];
        };

        cargoArtifacts = craneLib.buildDepsOnly commonArgs;

        framr = craneLib.buildPackage (commonArgs
          // {
            inherit cargoArtifacts;
            cargoExtraArgs = "--locked --all-features";

            src = pkgs.lib.cleanSourceWith {
              src = ./.;
              filter = path: type:
                (builtins.match ".*/assets/.*" path != null) || (craneLib.filterCargoSources path type);
              name = "framr-full-source";
            };

            postInstall = ''
              ls -lha assets
              install -Dm644 assets/framr-handler.desktop -t $out/share/applications

              installShellCompletion --cmd framr \
                --bash <($out/bin/framr completions bash) \
                --zsh <($out/bin/framr completions zsh) \
                --fish <($out/bin/framr completions fish)

              $out/bin/framr man man-pages
              installManPage man-pages/*.1
            '';

            meta.mainProgram = "framr";
          }
          // pkgs.lib.optionalAttrs packRelocations {
            cargoBuildCommand = "cargoWithProfile rustc";
            cargoBuildExtraArgs = "--bin framr -- -C link-arg=-Wl,-z,pack-relative-relocs";
          });
      in {
        packages.default = framr;

        devShells.default = pkgs.mkShell {
          inputsFrom = [framr];
          nativeBuildInputs = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
          ];
        };
      }
    );
  in
    outputs
    // {
      homeManagerModules.default = {
        pkgs,
        lib,
        ...
      }: {
        imports = [./nix/hm-module.nix];
        programs.framr.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      };
    };
}
