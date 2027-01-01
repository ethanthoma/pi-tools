{
  description = "Pi file, discovery, monitor, and CDP browser tools";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    devshell = {
      url = "github:numtide/devshell";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    pi = {
      url = "github:earendil-works/pi/stable";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{ flake-parts, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      imports = [ inputs.devshell.flakeModule ];
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];

      perSystem =
        { pkgs, lib, ... }:
        let
          pi = inputs.pi.packages.${pkgs.stdenv.hostPlatform.system}.default;
          tools = with pkgs; [
            stdenv.cc
            cargo
            rustc
            rustfmt
            clippy
            biome
            nodejs
            typescript
            ast-grep
            nixfmt
            mdformat
            yamlfmt
          ];
          checkCommands = ''
            cargo fmt --check
            cargo clippy --locked --offline --all-targets -- -D warnings
            biome check ./*.js ./*.mjs
            typecheck=$(mktemp -d)
            cp ./*.js "$typecheck/"
            ln -s ${pi}/lib/pi/node_modules "$typecheck/node_modules"
            tsc --allowJs --checkJs --noEmit --skipLibCheck --target es2023 --module preserve \
              --moduleResolution bundler --types node \
              --typeRoots "$typecheck/node_modules/@types" "$typecheck/"*.js
            rm -r "$typecheck"
            mdformat --check --wrap 80 README.md agy-plugin/rules/AGENTS.md
            yamlfmt -lint sgconfig.yml rules rule-tests
            ast-grep scan --config sgconfig.yml
            ast-grep test --config sgconfig.yml --skip-snapshot-tests
          '';
          pi-tools = pkgs.rustPlatform.buildRustPackage {
            pname = "pi-tools";
            version = "0.8.0";
            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./README.md
                ./agy-plugin
                ./src
                ./index.js
                ./monitor.js
                ./browser.js
                ./worker.js
                ./integration.test.mjs
                ./monitor.integration.test.mjs
                ./biome.json
                ./sgconfig.yml
                ./rules
                ./rule-tests
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = tools;
            PI_MONITOR_SHELL = pkgs.runtimeShell;
            preCheck = checkCommands;
            postInstall = ''
              mkdir -p "$out/share/pi-files"
              cp index.js monitor.js browser.js worker.js "$out/share/pi-files/"
              substituteInPlace "$out/share/pi-files/index.js" "$out/share/pi-files/monitor.js" "$out/share/pi-files/browser.js" \
                --replace-fail '@piFiles@' "$out"
              substituteInPlace "$out/share/pi-files/monitor.js" \
                --replace-fail '@shell@' '${pkgs.runtimeShell}'
              substituteInPlace "$out/share/pi-files/browser.js" \
                --replace-fail '@chromium@' '${pkgs.chromium}/bin/chromium'
              cp -r agy-plugin "$out/share/agy-plugin"
              substituteInPlace "$out/share/agy-plugin/mcp_config.json" \
                --replace-fail '@piFiles@' "$out" \
                --replace-fail '@shell@' '${pkgs.runtimeShell}' \
                --replace-fail '@chromium@' '${pkgs.chromium}/bin/chromium'
              substituteInPlace "$out/share/agy-plugin/hooks.json" \
                --replace-fail '@piFiles@' "$out"
            '';
            doInstallCheck = true;
            installCheckPhase = ''
              runHook preInstallCheck
              export HOME="$TMPDIR/home"
              mkdir -p "$HOME"
              PI_PACKAGE=${pi} PI_FILES_EXTENSION="$out/share/pi-files/index.js" \
                PI_MONITOR_EXTENSION="$out/share/pi-files/monitor.js" node --test ./*.test.mjs
              runHook postInstallCheck
            '';
            meta.mainProgram = "pi-files";
          };
          check-pi-tools = pkgs.writeShellApplication {
            name = "check-pi-tools";
            runtimeInputs = tools ++ [ pkgs.git ];
            text = ''
              root=$(git rev-parse --show-toplevel)
              cd "$root"
              export CARGO_TARGET_DIR="$PWD/target"
              cargo build --locked --bins --tests
              ${checkCommands}
              nixfmt --check flake.nix
              export PI_MONITOR_SHELL=${pkgs.runtimeShell}
              cargo test --locked --offline
              PI_PACKAGE=${pi} PI_FILES_BIN="$PWD/target/debug/pi-files" \
                PI_MONITOR_BIN="$PWD/target/debug/pi-monitor" node --test ./*.test.mjs
            '';
          };
        in
        {
          packages.default = pi-tools;
          checks.default = pi-tools;
          devshells.default.packages = tools ++ [ check-pi-tools ];
        };
    };
}
