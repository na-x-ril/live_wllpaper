{
  description = "lwp - GPU-accelerated static and live wallpapers for Wayland";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "lwp";
          version = "0.1.0";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = with pkgs; [
            wayland
            libxkbcommon
            vulkan-loader
            libGL
          ];
          doCheck = true;
          meta = {
            description = "GPU-accelerated static and live wallpapers for Wayland";
            license = pkgs.lib.licenses.mit;
            mainProgram = "lwp";
            platforms = pkgs.lib.platforms.linux;
          };
        };
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            rust-analyzer
            pkg-config
            wayland
            wayland-protocols
            wayland-utils
            libxkbcommon
            vulkan-loader
            vulkan-tools
            libGL
            ffmpeg
            libva
            mesa
            llvmPackages.libclang
            clang
          ];
          LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
          # bindgen calls libclang directly, so it does not receive the glibc
          # include path that the Nix cc wrapper adds to NIX_CFLAGS_COMPILE.
          BINDGEN_EXTRA_CLANG_ARGS = "-isystem ${pkgs.glibc.dev}/include";
          LIBVA_DRIVERS_PATH = "${pkgs.mesa}/lib/dri";
          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (
            with pkgs;
            [
              wayland
              libxkbcommon
              vulkan-loader
              libGL
              ffmpeg
              libva
            ]
          );
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-rfc-style);
    };
}
