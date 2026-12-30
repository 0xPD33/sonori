{
  description = "Rust development environment";
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    # Rust
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs = {
        nixpkgs.follows = "nixpkgs";
      };
    };
  };

  outputs = { self, nixpkgs, rust-overlay, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        # Pkgs for default shell with sentencepiece override
        pkgs = import nixpkgs {
          inherit system;
          overlays = [
            (import rust-overlay)
            # Override sentencepiece to use system protobuf instead of embedded version
            # This prevents protobuf ABI conflicts with onnxruntime
            (final: prev: {
              sentencepiece = prev.sentencepiece.overrideAttrs (old: {
                buildInputs = (old.buildInputs or []) ++ [
                  final.protobuf
                  final.abseil-cpp
                ];
                # nixpkgs abseil uses std::*_ordering, which needs C++20. The
                # hard-coded set() ignores a -DCMAKE_CXX_STANDARD flag.
                postPatch = (old.postPatch or "") + ''
                  substituteInPlace CMakeLists.txt \
                    --replace-fail "set(CMAKE_CXX_STANDARD 17)" "set(CMAKE_CXX_STANDARD 20)"
                '';
                cmakeFlags = (old.cmakeFlags or []) ++ [
                  # Use modern CMake provider flags (replaces legacy SPM_USE_BUILTIN_PROTOBUF)
                  "-DSPM_PROTOBUF_PROVIDER=package"
                  "-DSPM_ABSL_PROVIDER=package"
                  "-DSPM_BUILD_TEST=OFF"
                ];
              });
            })
          ];
        };

        # Toolchain for default shell
        toolchain = (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
          extensions = [ "rust-src" ];
        };

      in
      {
        devShells = {
          default = pkgs.mkShell {
            name = "rust-dev";
            nativeBuildInputs = with pkgs; [
              pkg-config
              cmake
              # Mold Linker for faster builds (only on Linux)
              (pkgs.lib.optionals stdenv.isLinux mold)
              clang
              llvmPackages.libclang.lib  # For whisper-rs-sys bindgen
            ];
            buildInputs = with pkgs; [
              libxkbcommon
              libxkbcommon.dev
              wayland
              wayland.dev
              xorg.libX11.dev
              xorg.libX11
              xorg.libXcursor
              xorg.libXi
              xorg.libXrandr
              libiconv
              openssl.dev
              alsa-lib
              pipewire  # For ALSA-PipeWire plugin compatibility
              portaudio
              curl
              ctranslate2
              sentencepiece
              openblas  # For whisper.cpp optimization
              vulkan-headers  # For whisper.cpp Vulkan compilation
              spirv-headers  # llama.cpp Vulkan backend
              shaderc  # Provides glslc shader compiler for Vulkan
              rust-analyzer-unwrapped
              wtype
              dotool
              vulkan-loader
              toolchain
            ];

            packages = [ ];

            # Environment variables
            RUST_SRC_PATH = "${toolchain}/lib/rustlib/src/rust/library";
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";  # For whisper-rs-sys bindgen
            ALSA_PLUGIN_DIR = "${pkgs.pipewire}/lib/alsa-lib";  # For ALSA-PipeWire integration

            # OpenBLAS configuration for whisper.cpp acceleration
            BLAS_INCLUDE_DIRS = "${pkgs.openblas.dev}/include";
            OPENBLAS_PATH = "${pkgs.openblas}";

            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (with pkgs; [
              libxkbcommon
              libxkbcommon.dev
              wayland
              wayland.dev
              xorg.libX11
              xorg.libX11.dev
              xorg.libXcursor
              xorg.libXi
              xorg.libXrandr
              libiconv
              openssl.dev
              vulkan-loader
              openblas
              pipewire  # For ALSA-PipeWire plugin compatibility
            ]);
            ORT_LIB_LOCATION = "${pkgs.onnxruntime}/lib";
            ORT_PREFER_DYNAMIC_LINK = "1";
            OPENSSL_STATIC = "0";
            OPENSSL_DIR = pkgs.openssl.dev;
            OPENSSL_INCLUDE_DIR = (
              pkgs.lib.makeSearchPathOutput "dev" "include" [ pkgs.openssl.dev ]
            ) + "/openssl";
            RUSTFLAGS = pkgs.lib.optionalString pkgs.stdenv.isLinux "-C link-arg=-fuse-ld=mold";
          };
        };

        packages = let
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);

          mkSonori = {
            pname ? "sonori",
            buildNoDefaultFeatures ? false,
            buildFeatures ? [ ],
            withWhisper ? true,
            withMagic ? true,
          }:
            let
              withCppEngines = withWhisper || withMagic;
            in
            pkgs.rustPlatform.buildRustPackage (rec {
              inherit pname buildNoDefaultFeatures buildFeatures;
              version = cargoToml.package.version;

              # The VM tests in nix/ must not trigger a rebuild of Sonori.
              src = pkgs.lib.fileset.toSource {
                root = ./.;
                fileset = pkgs.lib.fileset.difference ./. ./nix;
              };

              cargoLock = {
                lockFile = ./Cargo.lock;
                outputHashes = {
                  "dpi-0.1.2" = "sha256-7DW0eaqJ5S0ixl4aio+cAE8qnq77tT9yzbemJJOGDX0=";
                  "llama-cpp-2-0.1.162" = "sha256-6JFtBXcAgqA9/N98cZ8/ORpIhjr67a5VdR+UUdEE4ds=";
                  "speechcore-0.5.5" = "sha256-HbWKghI5WgECD76pnvfcwtxZJJEpmX1T7dDa9u0AeOY=";
                  "tinyasr-0.1.0" = "sha256-ncOUDjXF8KAEr+8hBkEPMTKRN824hAaMWd47lEelP+c=";
                };
              };

              nativeBuildInputs = with pkgs; [
                pkg-config
                makeWrapper  # For wrapping binary with library paths
              ]
              ++ pkgs.lib.optionals stdenv.isLinux [ mold ]
              ++ pkgs.lib.optionals withCppEngines [
                cmake
                clang
                llvmPackages.libclang.lib  # For whisper-rs-sys and llama-cpp-sys-2 bindgen
                vulkan-headers
                shaderc
                git
              ];

              buildInputs = with pkgs; [
                libxkbcommon
                libxkbcommon.dev
                wayland
                wayland.dev
                xorg.libX11.dev
                xorg.libX11
                xorg.libXcursor
                xorg.libXi
                xorg.libXrandr
                libiconv
                openssl.dev
                alsa-lib
                pipewire  # For ALSA-PipeWire plugin compatibility
                portaudio
                curl
                wtype
                dotool
                vulkan-loader
                onnxruntime
                oniguruma # nixpkgs' cargo hook makes onig_sys (tokenizers) link the system copy
              ]
              ++ pkgs.lib.optionals withCppEngines [
                vulkan-headers
              ]
              ++ pkgs.lib.optionals withMagic [
                spirv-headers  # llama.cpp Vulkan backend
              ]
              ++ pkgs.lib.optionals withWhisper [
                openblas
                openblas.dev
              ];

              # Use system ONNX Runtime for Silero VAD and ONNX STT backends
              ORT_STRATEGY = "system";
              ORT_LIB_LOCATION = "${pkgs.onnxruntime}/lib";
              ORT_PREFER_DYNAMIC_LINK = "1";

              RUSTFLAGS = pkgs.lib.optionalString pkgs.stdenv.isLinux "-C link-arg=-fuse-ld=mold";

              # Skip tests in Nix build (CI will run them)
              doCheck = false;

              postInstall = ''
                # Wrap binary with required library paths and Vulkan environment.
                # The driver directory, not a fixed file list, so every installed
                # Vulkan driver is found, also when a desktop menu starts Sonori.
                wrapProgram $out/bin/sonori \
                  --prefix PATH : ${pkgs.lib.makeBinPath [
                    pkgs.wl-clipboard
                    pkgs.wtype
                    pkgs.dotool
                  ]} \
                  --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath ([
                    pkgs.libxkbcommon
                    pkgs.wayland
                    pkgs.xorg.libX11
                    pkgs.xorg.libXcursor
                    pkgs.xorg.libXi
                    pkgs.xorg.libXrandr
                    pkgs.vulkan-loader
                    pkgs.onnxruntime
                    pkgs.alsa-lib
                    pkgs.pipewire  # For ALSA-PipeWire plugin compatibility
                    pkgs.portaudio
                  ] ++ pkgs.lib.optionals withWhisper [ pkgs.openblas ])} \
                  --set ALSA_PLUGIN_DIR ${pkgs.pipewire}/lib/alsa-lib \
                  --prefix XDG_DATA_DIRS : /run/opengl-driver/share

                # Install desktop file
                mkdir -p $out/share/applications
                install -m 644 ${./desktop/dev.sonori.desktop} $out/share/applications/

                # Install AppStream metadata
                mkdir -p $out/share/metainfo
                install -m 644 ${./desktop/dev.sonori.metainfo.xml} $out/share/metainfo/

                # Install icons
                mkdir -p $out/share/icons
                cp -R ${./desktop/icons/hicolor} $out/share/icons/hicolor
              '';

              meta = with pkgs.lib; {
                description = "Local AI-powered speech transcription for Linux";
                homepage = "https://github.com/0xPD33/sonori";
                license = licenses.mit;
                maintainers = [ ];
                platforms = [ "x86_64-linux" "aarch64-linux" ];
                mainProgram = "sonori";
              };
            }
            // pkgs.lib.optionalAttrs withCppEngines {
              LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            }
            // pkgs.lib.optionalAttrs withWhisper {
              BLAS_INCLUDE_DIRS = "${pkgs.openblas.dev}/include";
              OPENBLAS_PATH = "${pkgs.openblas}";
            });

          sonoriPkg = mkSonori { };

          # Lightweight build: Granite, Parakeet, Moonshine, Nemotron, and TinyASR
          # without whisper.cpp or llama.cpp C++ compilation.
          sonoriOnnxPkg = mkSonori {
            pname = "sonori-onnx";
            buildNoDefaultFeatures = true;
            buildFeatures = [
              "backend-granite"
              "backend-parakeet"
              "backend-moonshine"
              "backend-nemotron"
              "backend-tinyasr"
            ];
            withWhisper = false;
            withMagic = false;
          };
        in {
          sonori = sonoriPkg;
          sonori-onnx = sonoriOnnxPkg;
          default = sonoriPkg;
        };

        # VM tests, one desktop each: nix build .#checks.x86_64-linux.vm-sway -L
        checks = pkgs.lib.optionalAttrs pkgs.stdenv.isLinux (import ./nix/vm-tests.nix {
          inherit pkgs;
          sonori = self.packages.${system}.sonori;
        });

        apps = {
          sonori = {
            type = "app";
            program = "${self.packages.${system}.sonori}/bin/sonori";
          };
          sonori-onnx = {
            type = "app";
            program = "${self.packages.${system}.sonori-onnx}/bin/sonori";
          };
          default = {
            type = "app";
            program = "${self.packages.${system}.sonori}/bin/sonori";
          };
        };
      });
}
