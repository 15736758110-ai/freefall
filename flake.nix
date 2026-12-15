{
  description = "Unofficial Linux/Android WebRTC proof-of-concept client for OpenAI Skydive";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = {
    self,
    nixpkgs,
    flake-utils,
  }:
    flake-utils.lib.eachDefaultSystem (
      system: let
        pkgs = nixpkgs.legacyPackages.${system};
        python = pkgs.python312;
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
      in {
        packages.default = python.pkgs.buildPythonApplication {
          pname = "skydive-linux";
          version = "0.1.0";
          pyproject = true;
          src = ./.;

          build-system = [python.pkgs.setuptools];
          nativeBuildInputs = [pkgs.wrapGAppsHook3 pkgs.gobject-introspection];
          buildInputs = giDeps;
          dependencies = [
            python.pkgs.aiohttp
            python.pkgs.pillow
            python.pkgs.pygobject3
            python.pkgs.pycairo
          ];

          nativeCheckInputs = [python.pkgs.pytestCheckHook];
          pythonImportsCheck = ["skydive_linux"];
        };

        devShells.default = pkgs.mkShell {
          packages =
            [
              pythonEnv
              pkgs.ruff
              pkgs.just
              pkgs.alejandra
            ]
            ++ giDeps;
          shellHook = ''
            export GI_TYPELIB_PATH="${pkgs.lib.makeSearchPath "lib/girepository-1.0" giDeps}:''${GI_TYPELIB_PATH:-}"
            export LD_PRELOAD="${pkgs.gtk-layer-shell}/lib/libgtk-layer-shell.so''${LD_PRELOAD:+:$LD_PRELOAD}"
          '';
        };

        formatter = pkgs.alejandra;
      }
    );
}
