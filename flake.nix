{
  description = "Daily desktop wallpapers for Linux in Rust (GTK4, libadwaita, StatusNotifierItem tray)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
      in
      {
        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = "dayscape";
          version = "0.1.0";
          src = self;

          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = with pkgs; [
            pkg-config
            wrapGAppsHook4
          ];

          buildInputs = with pkgs; [
            gtk4
            libadwaita
            gdk-pixbuf
          ];

          meta = with pkgs.lib; {
            description = "Daily desktop wallpapers for Linux in Rust";
            license = with licenses; [ mit asl20 ];
            platforms = platforms.linux;
            mainProgram = "dayscape";
          };
        };

        apps.default = flake-utils.lib.mkApp {
          drv = self.packages.${system}.default;
        };

        devShells.default = pkgs.mkShell {
          nativeBuildInputs = with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            pkg-config
          ];
          buildInputs = with pkgs; [
            gtk4
            libadwaita
            gdk-pixbuf
          ];
        };
      });
}
