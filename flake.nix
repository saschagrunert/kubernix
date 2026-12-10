{
  description = "KuberNix - Single dependency Kubernetes clusters for local testing";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixpkgs-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs supportedSystems f;
    in
    {
      devShells = forAllSystems (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ (import ./nix/overlay.nix) ];
          };
          runtimePackages = import ./nix/packages.nix { inherit pkgs; };
        in
        {
          default = pkgs.mkShell {
            packages = runtimePackages;
          };

          build = pkgs.mkShell {
            packages = runtimePackages ++ (
              with pkgs;
              [
                actionlint
                binutils
                cargo-auditable
                cargo-deny
                cargo-llvm-cov
                clippy
                coreutils
                curl
                gcc
                git
                markdownlint-cli2
                prettier
                procps
                rustc
                cargo
                rustfmt
                shellcheck
              ]
            );
            # The static glibc for make build-static. gcc searches LIBRARY_PATH
            # after the dynamic glibc, so dynamic links keep using it.
            LIBRARY_PATH = "${pkgs.glibc.static}/lib";
            # cargo llvm-cov needs the LLVM tools of the LLVM of rustc
            LLVM_COV = "${pkgs.rustc.llvmPackages.llvm}/bin/llvm-cov";
            LLVM_PROFDATA = "${pkgs.rustc.llvmPackages.llvm}/bin/llvm-profdata";
          };
        }
      );
    };
}
