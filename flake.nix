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
        manifest = (builtins.fromTOML (builtins.readFile ./native/Cargo.toml)).package;
        sctp = pkgs.applyPatches {
          name = "freefall-sctp-0.17.4";
          src = pkgs.fetchurl {
            name = "crate-webrtc-sctp-0.17.4.tar.gz";
            url = "https://static.crates.io/crates/webrtc-sctp/webrtc-sctp-0.17.4.crate";
            hash = "sha256-Y2Y+1XP2DvJubPnmzPDxNQ2roewOn8E/m1UhWc7sj5o=";
          };
          patches = [./native/reserve-stream-zero.patch];
        };
        prepareSctp = ''
          mkdir -p .deps
          ln -sfn ${sctp} .deps/webrtc-sctp
        '';
        rtc = rustPlatform.buildRustPackage {
          pname = manifest.name;
          inherit (manifest) version;
          src = ./native;
          postPatch = prepareSctp;
          cargoLock.lockFile = ./native/Cargo.lock;
          nativeBuildInputs = [pkgs.nasm pkgs.pkg-config];
          buildInputs = [pkgs.libopus pkgs.cairo pkgs.pango];
          FONTCONFIG_FILE = pkgs.makeFontsConf {fontDirectories = [pkgs.dejavu_fonts];};
        };
        giDeps = [
          pkgs.gtk3
          pkgs.gtk-layer-shell
          pkgs.gobject-introspection
          pkgs.pango
          pkgs.cairo
          pkgs.gdk-pixbuf
        ];
        pythonEnv = python.withPackages (ps: [
          ps.aiohttp
          ps.pillow
          ps.pygobject3
          ps.pycairo
        ]);
        devPackages =
          [
            pythonEnv
            pkgs.ruff
            pkgs.just
            pkgs.alejandra
            toolchain
            pkgs.nasm
            pkgs.pkg-config
            pkgs.libopus
            pkgs.pulseaudio
            pkgs.espeak-ng
          ]
          ++ giDeps;
        shellHook = ''
          if test -f native/reserve-stream-zero.patch; then
            (cd native && ${prepareSctp})
          fi
          export GI_TYPELIB_PATH="${pkgs.lib.makeSearchPath "lib/girepository-1.0" giDeps}:''${GI_TYPELIB_PATH:-}"
          export LD_PRELOAD="${pkgs.gtk-layer-shell}/lib/libgtk-layer-shell.so''${LD_PRELOAD:+:$LD_PRELOAD}"
        '';
      in {
        packages.freefall-rtc = rtc;
        packages.default = python.pkgs.buildPythonApplication {
          pname = "freefall";
          version = "0.1.0";
          pyproject = true;
          src = ./.;

          build-system = [python.pkgs.setuptools];
          nativeBuildInputs = [pkgs.wrapGAppsHook3 pkgs.gobject-introspection];
          buildInputs = giDeps;
          preFixup = ''
            gappsWrapperArgs+=(
              --prefix PATH : "${pkgs.lib.makeBinPath [rtc pkgs.grim pkgs.wtype pkgs.fuzzel pkgs.pulseaudio pkgs.espeak-ng]}"
              --prefix PYTHONPATH : "$out/${python.sitePackages}:${pythonEnv}/${python.sitePackages}"
              --prefix LD_PRELOAD : "${pkgs.gtk-layer-shell}/lib/libgtk-layer-shell.so"
            )
          '';
          dependencies = [
            python.pkgs.aiohttp
            python.pkgs.pillow
            python.pkgs.pygobject3
            python.pkgs.pycairo
          ];

          nativeCheckInputs = [python.pkgs.pytestCheckHook];
          pythonImportsCheck = ["freefall"];
        };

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
                  pkgs.grim
                  pkgs.wtype
                  pkgs.fuzzel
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
