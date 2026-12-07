{
  description = "Wombat-themed OmniFocus-style task manager PWA (Rust + WASM + SQLite)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      # Must match the `wasm-bindgen = "=x.y.z"` pin in crates/worker/Cargo.toml.
      wasmBindgenFor = pkgs: pkgs.wasm-bindgen-cli_0_2_130;

      # Tooling needed to cross-compile Rust + SQLite's C amalgamation to wasm32.
      wasmEnv = pkgs: {
        # nixpkgs' rustc ships wasm32-unknown-unknown std but not rust-lld.
        CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_LINKER = "${pkgs.lld}/bin/wasm-ld";
        # The wrapped clang injects host flags; the unwrapped one targets wasm32 cleanly.
        CC_wasm32_unknown_unknown = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
        AR_wasm32_unknown_unknown = "${pkgs.llvmPackages.llvm}/bin/llvm-ar";
        CFLAGS_wasm32_unknown_unknown =
          "-resource-dir ${pkgs.llvmPackages.clang-unwrapped.lib}/lib/clang/${pkgs.lib.versions.major pkgs.llvmPackages.clang-unwrapped.version}";
      };
    in
    {
      packages = forAll (pkgs:
        let
          inherit (pkgs) lib;
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./crates
              ./web
              ./scripts
            ];
          };
        in
        {
          default = pkgs.stdenv.mkDerivation ({
            pname = "focus-pwa";
            version = "0.1.0";
            inherit src;

            cargoDeps = pkgs.rustPlatform.importCargoLock { lockFile = ./Cargo.lock; };

            nativeBuildInputs = [
              pkgs.rustPlatform.cargoSetupHook
              pkgs.cargo
              pkgs.rustc
              (wasmBindgenFor pkgs)
              pkgs.binaryen
              pkgs.brotli
              pkgs.python3
            ];

            buildPhase = ''
              runHook preBuild
              bash scripts/build-web.sh "$out"
              runHook postBuild
            '';

            dontInstall = true;
            dontFixup = true;
          } // wasmEnv pkgs);
        });

      apps = forAll (pkgs: {
        # `nix run` — serve the built PWA locally on :8080.
        default = {
          type = "app";
          program = toString (pkgs.writeShellScript "serve" ''
            exec ${pkgs.python3}/bin/python3 -m http.server --directory ${self.packages.${pkgs.stdenv.hostPlatform.system}.default} ''${PORT:-8080}
          '');
        };
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell ({
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            pkgs.rust-analyzer
            (wasmBindgenFor pkgs)
            pkgs.binaryen
            pkgs.brotli
            pkgs.python3
          ];
        } // wasmEnv pkgs);
      });

      checks = forAll (pkgs: {
        build = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      });
    };
}
