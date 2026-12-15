{
  description = "Unofficial Linux/Android WebRTC proof-of-concept client for OpenAI Skydive";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = {
    self,
    nixpkgs,
    fenix,
    flake-utils,
  }:
    flake-utils.lib.eachDefaultSystem (
      system: let
        pkgs = nixpkgs.legacyPackages.${system};
        python = pkgs.python312;
        toolchain = fenix.packages.${system}.stable.withComponents ["cargo" "clippy" "rustc" "rustfmt"];
        rustPlatform = pkgs.makeRustPlatform {
          cargo = toolchain;
          rustc = toolchain;
        };
        manifest = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package;
        sctp = pkgs.applyPatches {
          name = "freefall-sctp-0.17.4";
          src = pkgs.fetchurl {
            name = "crate-webrtc-sctp-0.17.4.tar.gz";
            url = "https://static.crates.io/crates/webrtc-sctp/webrtc-sctp-0.17.4.crate";
            hash = "sha256-Y2Y+1XP2DvJubPnmzPDxNQ2roewOn8E/m1UhWc7sj5o=";
          };
          patches = [./reserve-stream-zero.patch];
        };
        prepareSctp = ''
          mkdir -p .deps
          ln -sfn ${sctp} .deps/webrtc-sctp
        '';
        runtimeTools = with pkgs; [grim wtype fuzzel pulseaudio espeak-ng];
        buildDeps = with pkgs; [libopus cairo pango pipewire libxcb libglvnd libgbm libdrm];
        uiLibs = with pkgs; [
          libGL
          libxkbcommon
          wayland
          libx11
          libxcursor
          libxi
          libxrandr
        ];
        freefall = rustPlatform.buildRustPackage {
          pname = manifest.name;
          inherit (manifest) version;
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./src
              ./examples
              ./tests/input.rs
            ];
          };
          postPatch = prepareSctp;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [
            pkgs.nasm
            pkgs.pkg-config
            pkgs.makeBinaryWrapper
            pkgs.rustPlatform.bindgenHook
          ];
          buildInputs = buildDeps ++ uiLibs;
          FONTCONFIG_FILE = pkgs.makeFontsConf {fontDirectories = [pkgs.dejavu_fonts];};
          postFixup = ''
            wrapProgram "$out/bin/freefall" \
              --prefix PATH : "${pkgs.lib.makeBinPath runtimeTools}" \
              --suffix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath uiLibs}"
          '';
          meta.mainProgram = "freefall";
        };
        testPython = python.withPackages (ps: [ps.aiohttp ps.pillow]);
        devPackages =
          [
            testPython
            pkgs.ruff
            pkgs.just
            pkgs.alejandra
            toolchain
            pkgs.nasm
            pkgs.pkg-config
            pkgs.rustPlatform.bindgenHook
          ]
          ++ buildDeps
          ++ uiLibs
          ++ runtimeTools;
        shellHook = ''
          if test -f reserve-stream-zero.patch; then
            ${prepareSctp}
          fi
          export LD_LIBRARY_PATH="''${LD_LIBRARY_PATH:+$LD_LIBRARY_PATH:}${pkgs.lib.makeLibraryPath uiLibs}"
        '';
      in {
        packages.default = freefall;
        packages.freefall-rtc = freefall // {meta = freefall.meta // {mainProgram = "freefall-rtc";};};

        devShells =
          {
            default = pkgs.mkShell {
              packages = devPackages;
              inherit shellHook;
            };
          }
          // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            headless = pkgs.mkShell {
              packages =
                devPackages
                ++ [
                  # libinput 1.32 added a scroll method missing in Sway 1.12's switch.
                  (pkgs.sway-unwrapped.overrideAttrs (old: {
                    mesonFlags = old.mesonFlags ++ ["-Dwerror=false"];
                  }))
                  pkgs.dbus
                  pkgs.mousepad
                  pkgs.galculator
                  pkgs.kdePackages.kolourpaint
                  pkgs.ffmpeg
                  pkgs.wl-clipboard
                  pkgs.source-serif-pro
                  pkgs.sox
                  (pkgs.tesseract.override {enableLanguages = ["eng"];})
                ];
              inherit shellHook;
            };
          };

        formatter = pkgs.alejandra;
      }
    );
}
