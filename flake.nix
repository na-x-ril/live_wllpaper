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

      # The daemon loads the Wayland client, the Vulkan loader, and the GL
      # loader with dlopen when it starts. The fixup drops their directories
      # from the run path because no DT_NEEDED entry uses them, so the build
      # adds them back. The result is a normal binary that runs on its own,
      # with no wrapper script between the service and the daemon.
      runtimeLibs =
        pkgs: with pkgs; [
          wayland
          vulkan-loader
          libGL
        ];

      mkLwp =
        pkgs:
        {
          dmabuf ? false,
        }:
        let
          lib = pkgs.lib;
        in
        pkgs.rustPlatform.buildRustPackage (
          {
            pname = if dmabuf then "lwp-dmabuf" else "lwp";
            version = "0.1.0";
            src = lib.cleanSource ./.;
            cargoLock.lockFile = ./Cargo.lock;
            buildFeatures = lib.optional dmabuf "video-dmabuf";
            # The package links with fat LTO, because the size matters for a
            # release and the link happens once. A local build uses the default
            # release profile, which is much faster.
            buildType = "releasefat";
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.patchelf
            ];
            buildInputs =
              with pkgs;
              [
                wayland
                libxkbcommon
                vulkan-loader
                libGL
                dbus
              ]
              ++ lib.optional dmabuf ffmpeg
              ++ lib.optional dmabuf libva;
            postFixup = ''
              for binary in $out/bin/*; do
                patchelf --add-rpath "${pkgs.lib.makeLibraryPath (runtimeLibs pkgs)}" "$binary"
              done
            '';
            doCheck = true;
            meta = {
              description =
                if dmabuf then
                  "GPU-accelerated live wallpapers for Wayland with zero-copy video"
                else
                  "GPU-accelerated static and live wallpapers for Wayland";
              license = lib.licenses.mit;
              mainProgram = "lwp";
              platforms = lib.platforms.linux;
            };
          }
          // lib.optionalAttrs dmabuf {
            # bindgen calls libclang directly, so it does not receive the glibc
            # include path that the Nix cc wrapper adds to NIX_CFLAGS_COMPILE.
            LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
            BINDGEN_EXTRA_CLANG_ARGS = "-isystem ${pkgs.glibc.dev}/include";
          }
        );
    in
    {
      packages = forAllSystems (pkgs: {
        # The default build stays free of FFmpeg and libva. Video wallpapers
        # work through the `ffmpeg` command line, which is a runtime
        # dependency anyway.
        default = mkLwp pkgs { };

        # The zero-copy video path. A helper binary decodes through VA-API and
        # exports each surface as a DRM PRIME dmabuf, so the pixels never
        # reach the CPU. It needs FFmpeg and libva, which is why it is a
        # separate package. The daemon finds the helper next to its own
        # executable, so both land in the same `bin` directory.
        lwp-dmabuf = mkLwp pkgs { dmabuf = true; };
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
            dbus.dev
            llvmPackages.libclang
            clang
          ];

          RUST_SRC_PATH = pkgs.rust.packages.stable.rustPlatform.rustLibSrc;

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
          programs.lwp.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };
        lwp-dmabuf = { lib, pkgs, ... }: {
          imports = [ ./nix/nixos-module.nix ];
          programs.lwp.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.lwp-dmabuf;
        };
      };

      homeManagerModules = {
        default = { lib, pkgs, ... }: {
          imports = [ ./nix/home-module.nix ];
          programs.lwp.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };
        lwp-dmabuf = { lib, pkgs, ... }: {
          imports = [ ./nix/home-module.nix ];
          programs.lwp.package = lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.lwp-dmabuf;
        };
      };

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
