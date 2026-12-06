{
  description = "tracekit: embeddable Linux performance profiling for Rust";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forEachSystem =
        shell:
        nixpkgs.lib.genAttrs systems (
          system:
          shell (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );
    in
    {
      devShells = forEachSystem (
        pkgs:
        let
          hostToolchain = pkgs.rust-bin.stable.latest.default;
          probeToolchain = pkgs.rust-bin.nightly."2026-06-01".minimal.override {
            extensions = [ "rust-src" ];
          };
        in
        {
          default = pkgs.mkShell {
            packages = [
              hostToolchain
              pkgs.bpf-linker
              pkgs.libcap
            ];
            TRACEKIT_PROBE_CARGO = "${probeToolchain}/bin/cargo";
          };
        }
      );
    };
}
