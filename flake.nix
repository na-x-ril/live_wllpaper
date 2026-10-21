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
        # The default build stays free of FFmpeg and libva. Video wallpapers
        # work through the `ffmpeg` command line, which is a runtime
        # dependency anyway.
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "lwp";
          version = "0.1.0";
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          # The package links with fat LTO, because the size matters for a
          # release and the link happens once. A local build uses the default
          # release profile, which is much faster.
          buildType = "releasefat";
          nativeBuildInputs = [
            pkgs.pkg-config
            pkgs.makeWrapper
          ];
          buildInputs = with pkgs; [
            wayland
            libxkbcommon
            vulkan-loader
            libGL
            dbus
          ];
          # The daemon loads the wayland client, the Vulkan loader, the GL
          # loader, and the VA-API driver when it starts. The run path of the
          # binary cannot carry them, because the fixup drops every directory
          # that no linked library needs, so a wrapper sets them.
          postFixup = ''
            for binary in $out/bin/lwp $out/bin/lwp-video-helper; do
              wrapProgram "$binary" \
                --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath [ pkgs.wayland pkgs.vulkan-loader pkgs.libGL pkgs.mesa ]} \
                --prefix XDG_DATA_DIRS : ${pkgs.lib.makeSearchPathOutput "share" "vulkan/icd.d" pkgs.mesa} \
                --set LIBVA_DRIVERS_PATH "${pkgs.mesa}/lib/dri"
            done
          '';
          doCheck = true;
          meta = {
            description = "GPU-accelerated static and live wallpapers for Wayland";
            license = pkgs.lib.licenses.mit;
            mainProgram = "lwp";
            platforms = pkgs.lib.platforms.linux;
          };
        };

        # The zero-copy video path. A helper binary decodes through VA-API and
        # exports each surface as a DRM PRIME dmabuf, so the pixels never
        # reach the CPU. It needs FFmpeg and libva, which is why it is a
        # separate package. The daemon finds the helper next to its own
        # executable, so both land in the same `bin` directory.
        lwp-dmabuf = pkgs.rustPlatform.buildRustPackage {
          pname = "lwp-dmabuf";
          version = "0.1.0";
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          buildFeatures = [ "video-dmabuf" ];
          buildType = "releasefat";
          nativeBuildInputs = [
            pkgs.pkg-config
            pkgs.makeWrapper
          ];
          buildInputs = with pkgs; [
            wayland
            libxkbcommon
            vulkan-loader
            libGL
            ffmpeg
            libva
            dbus
          ];
          # The daemon loads the wayland client, the Vulkan loader, the GL
          # loader, and the VA-API driver when it starts. The run path of the
          # binary cannot carry them, because the fixup drops every directory
          # that no linked library needs, so a wrapper sets them.
          postFixup = ''
            for binary in $out/bin/lwp $out/bin/lwp-video-helper; do
              wrapProgram "$binary" \
                --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath [ pkgs.wayland pkgs.vulkan-loader pkgs.libGL pkgs.mesa ]} \
                --prefix XDG_DATA_DIRS : ${pkgs.lib.makeSearchPathOutput "share" "vulkan/icd.d" pkgs.mesa} \
                --set LIBVA_DRIVERS_PATH "${pkgs.mesa}/lib/dri"
            done
          '';
          # bindgen calls libclang directly, so it does not receive the glibc
          # include path that the Nix cc wrapper adds to NIX_CFLAGS_COMPILE.
          LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
          BINDGEN_EXTRA_CLANG_ARGS = "-isystem ${pkgs.glibc.dev}/include";
          doCheck = true;
          meta = {
            description = "GPU-accelerated live wallpapers for Wayland with zero-copy video";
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
            dbus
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

      # The NixOS and Home Manager modules. They share the options and the
      # systemd unit, and differ only in where the configuration file goes.
      # The default module runs the plain package, the lwp-dmabuf one runs
      # the package with the zero-copy video path.
      nixosModules = {
        default = { lib, pkgs, ... }: {
          imports = [ ./nix/nixos-module.nix ];
          programs.lwp.package = lib.mkDefault
            self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };
        lwp-dmabuf = { lib, pkgs, ... }: {
          imports = [ ./nix/nixos-module.nix ];
          programs.lwp.package = lib.mkDefault
            self.packages.${pkgs.stdenv.hostPlatform.system}.lwp-dmabuf;
        };
      };

      homeManagerModules = {
        default = { lib, pkgs, ... }: {
          imports = [ ./nix/home-module.nix ];
          programs.lwp.package = lib.mkDefault
            self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };
        lwp-dmabuf = { lib, pkgs, ... }: {
          imports = [ ./nix/home-module.nix ];
          programs.lwp.package = lib.mkDefault
            self.packages.${pkgs.stdenv.hostPlatform.system}.lwp-dmabuf;
        };
      };

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
