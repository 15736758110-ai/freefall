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
        pythonEnv = python.withPackages (ps: [
          ps.aiohttp
          ps.pillow
        ]);
      in {
        packages.default = python.pkgs.buildPythonApplication {
          pname = "skydive-linux";
          version = "0.1.0";
          pyproject = true;
          src = ./.;

          build-system = [python.pkgs.setuptools];
          dependencies = [
            python.pkgs.aiohttp
            python.pkgs.pillow
          ];

          nativeCheckInputs = [python.pkgs.pytestCheckHook];
          pythonImportsCheck = ["skydive_linux"];
        };

        devShells.default = pkgs.mkShell {
          packages = [
            pythonEnv
            pkgs.ruff
            pkgs.just
            pkgs.alejandra
          ];
        };

        formatter = pkgs.alejandra;
      }
    );
}
