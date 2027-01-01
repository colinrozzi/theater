{
  description = "Theater - A WebAssembly actor runtime for reproducible, isolated, and observable programs";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    flake-utils.url = "github:numtide/flake-utils";

    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, rust-overlay, flake-utils, crane, ... }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };

        # Rust toolchain matching workspace rust-version
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [
            "rust-src"
            "rust-analyzer"
            "clippy"
            "rustfmt"
            "llvm-tools-preview"
          ];
          targets = [ "wasm32-unknown-unknown" "wasm32-wasip1" ];
        };

        # Setup crane with our toolchain
        craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;

        # Source filtering - include Cargo files, Rust sources, WIT files, and Pact files
        theaterSrc = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = path: type:
            (pkgs.lib.hasSuffix ".wit" path) ||
            (pkgs.lib.hasSuffix ".pact" path) ||
            (pkgs.lib.hasSuffix ".toml" path) ||
            (craneLib.filterCargoSources path type);
        };

        src = theaterSrc;

        # Common build arguments
        commonArgs = {
          inherit src;
          strictDeps = true;

          buildInputs = with pkgs; [
            openssl
          ] ++ pkgs.lib.optionals pkgs.stdenv.isDarwin [
            pkgs.libiconv
          ];

          nativeBuildInputs = with pkgs; [
            pkg-config
            llvmPackages.llvm
            llvmPackages.clang
            cmake
          ];

          # Required for wasmtime build
          LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
        };

        # Build dependencies only (for caching)
        cargoArtifacts = craneLib.buildDepsOnly (commonArgs // {
          pname = "theater-deps";
          version = "0.3.9";
        });

        # Build the workspace
        theaterPackage = craneLib.buildPackage (commonArgs // {
          inherit cargoArtifacts;
          pname = "theater";
          version = "0.3.9";

          # Build all workspace members
          cargoExtraArgs = "--workspace";

          # Skip tests - they require pre-built WASM test actors
          doCheck = false;
        });

        # Clippy check
        theaterClippy = craneLib.cargoClippy (commonArgs // {
          inherit cargoArtifacts;
          cargoClippyExtraArgs = "--workspace -- --deny warnings";
        });

        # Format check
        theaterFmt = craneLib.cargoFmt {
          inherit src;
        };

        # Tests
        theaterTests = craneLib.cargoTest (commonArgs // {
          inherit cargoArtifacts;
          cargoTestExtraArgs = "--workspace";
        });

        # Doc check
        theaterDoc = craneLib.cargoDoc (commonArgs // {
          inherit cargoArtifacts;
          cargoDocExtraArgs = "--workspace --no-deps";
        });

        # What a CI job's cargo commands compile that isn't this repo's: every dependency, built by
        # those same commands over empty crates. It changes with the Cargo.tomls, Cargo.lock and
        # the toolchain, not with the code. `nix develop .#ci-NAME` has it as $CI_DEPS, and
        # tools/ci-cargo.sh puts it in target/.
        manifests = pkgs.lib.fileset.toSource {
          root = ./.;
          fileset = pkgs.lib.fileset.unions [ ./Cargo.toml ./Cargo.lock ./crates ];
        };
        # It's built in the dev shell's environment, so a build script finds nothing changed there.
        ciDeps = name: commands: self.devShells.${system}.default.overrideAttrs (old: {
          name = "theater-ci-deps-${name}";
          src = craneLib.mkDummySrc { src = manifests; };
          nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.zstd ];
          vendor = craneLib.vendorCargoDeps { src = manifests; };
          phases = [ "unpackPhase" "buildPhase" "installPhase" ];
          buildPhase = ''
            # (no runHook: the shell has crane's hooks, for its own builds)
            # A build script can name a file by its path here, and cargo then looks whether it is
            # still there: so target/ is made where it stays
            export CARGO_HOME=$PWD/cargo-home CARGO_TARGET_DIR=$out/target
            mkdir -p $CARGO_HOME
            cp $vendor/config.toml $CARGO_HOME/
            ${commands}
          '';
          installPhase = ''
            cp $vendor/config.toml $out/
            # without what the empty crates made
            find $out/target \( -name 'theater*' -o -name 'libtheater*' \) -prune -exec rm -rf {} +
            tar -C $out/target -c . | zstd -T0 -10 -o $out/target.tar.zst
            find $out/target -type f -not -path "*/build/*/out/*" -delete
            find $out/target -type d -empty -delete
          '';
        });
        ciJobs = {
          test = ciDeps "test" ''
            cargo check --locked --workspace
            cargo test --locked --workspace --lib --no-run
          '';
          coverage = ciDeps "coverage" ''
            cargo llvm-cov --locked --no-report --workspace --lib
            find $out/target -name '*.profraw' -delete # what running the empty tests recorded
          '';
          release = ciDeps "release" "cargo build --locked -p theater-cli --release";
        };
        ciShell = deps: self.devShells.${system}.default.overrideAttrs (old: {
          nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.zstd ];
          CI_DEPS = "${deps}";
        });
      in
      {
        # Checks run by `nix flake check`
        checks = {
          inherit theaterPackage theaterClippy theaterFmt theaterTests theaterDoc;
        };

        # Packages
        packages = {
          default = theaterPackage;
          theater = theaterPackage;

          # Script to build all WASM test actors
          build-test-actors = pkgs.writeShellScriptBin "build-test-actors" ''
            set -e
            echo "Building test actors..."
            for dir in test-actors/*/; do
              if [ -f "$dir/Cargo.toml" ]; then
                name=$(basename "$dir")
                echo "  Building $name..."
                (cd "$dir" && cargo build --target wasm32-unknown-unknown --release 2>&1 | tail -1)
              fi
            done
            echo "All test actors built."
          '';

          # Rebuild every canonical example actor. The guardrail that keeps the
          # examples honest: if one drifts from the current interfaces it stops
          # compiling and this fails loudly. Run: `nix run .#build-examples`.
          build-examples = pkgs.writeShellScriptBin "build-examples" ''
            set -e
            echo "Building examples..."
            failed=""
            for dir in examples/*/; do
              if [ -f "$dir/Cargo.toml" ]; then
                name=$(basename "$dir")
                echo "  Building $name..."
                if ! (cd "$dir" && cargo build --target wasm32-unknown-unknown --release); then
                  failed="$failed $name"
                fi
              fi
            done
            if [ -n "$failed" ]; then
              echo "Examples FAILED to build:$failed"
              exit 1
            fi
            echo "All examples built."
          '';

          # Script to build test actors then run tests
          test = pkgs.writeShellScriptBin "theater-test" ''
            set -e
            echo "=== Building test actors ==="
            nix run .#build-test-actors
            echo ""
            echo "=== Running tests ==="
            cargo test --lib "''${@}"
            echo ""
            echo "=== Running integration tests ==="
            cargo test --workspace --test '*' "''${@}"
          '';

          # Verify all crates can be packaged for publishing
          publish-check = pkgs.writeShellScriptBin "theater-publish-check" ''
            set -e
            echo "Packaging all publishable crates..."
            cargo package --workspace --allow-dirty
            echo "All crates package successfully!"
          '';

          # Release: bump changed crates and create a PR
          # Only crates with changes since the last git tag get version bumps.
          # cargo publish --workspace skips crates whose version already exists on crates.io.
          release = pkgs.writeShellScriptBin "theater-release" ''
            set -e

            BUMP="''${1:-patch}"

            # Find the last release tag
            LAST_TAG=$(${pkgs.git}/bin/git describe --tags --abbrev=0 2>/dev/null || echo "")
            if [ -z "$LAST_TAG" ]; then
              echo "No previous tag found, bumping all crates"
              DIFF_BASE="--root"
            else
              echo "Changes since $LAST_TAG:"
              DIFF_BASE="$LAST_TAG..HEAD"
            fi

            # Find changed crate directories
            CHANGED_CRATES=""
            BUMPED=""
            for dir in crates/*/; do
              crate_name=$(basename "$dir")
              toml="$dir/Cargo.toml"
              [ -f "$toml" ] || continue

              # Check if this crate has changes
              if [ "$DIFF_BASE" = "--root" ] || ${pkgs.git}/bin/git diff --quiet "$DIFF_BASE" -- "$dir" 2>/dev/null; [ $? -ne 0 ]; then
                # Get current version
                CURRENT=$(${pkgs.gnugrep}/bin/grep -m1 '^version = ' "$toml" | ${pkgs.gnused}/bin/sed 's/version = "\(.*\)"/\1/')
                IFS='.' read -r MAJOR MINOR PATCH <<< "$CURRENT"

                case "$BUMP" in
                  patch) PATCH=$((PATCH + 1)) ;;
                  minor) MINOR=$((MINOR + 1)); PATCH=0 ;;
                  major) MAJOR=$((MAJOR + 1)); MINOR=0; PATCH=0 ;;
                esac

                NEW="$MAJOR.$MINOR.$PATCH"
                ${pkgs.gnused}/bin/sed -i "s/^version = \"$CURRENT\"/version = \"$NEW\"/" "$toml"
                BUMPED="$BUMPED  $crate_name: $CURRENT -> $NEW\n"
              fi
            done

            if [ -z "$BUMPED" ]; then
              echo "No crates have changes since $LAST_TAG"
              exit 0
            fi

            echo ""
            echo -e "Bumped:\n$BUMPED"

            # Update Cargo.lock
            cargo update --workspace 2>/dev/null || true

            # Create a short summary for the branch name
            BRANCH="release-$(date +%Y%m%d)"

            if command -v jj &>/dev/null; then
              jj describe -m "release: bump changed crates"
              jj bookmark create "$BRANCH" -r @ 2>/dev/null || jj bookmark set "$BRANCH" -r @
              jj git push --bookmark "$BRANCH" --allow-new
            else
              git checkout -b "$BRANCH"
              git add -A
              git commit -m "release: bump changed crates"
              git push -u origin "$BRANCH"
            fi

            BODY=$(echo -e "Bump changed crates since $LAST_TAG.\n\n$BUMPED\nMerging will publish to crates.io.")

            ${pkgs.gh}/bin/gh pr create \
              --title "release: bump changed crates" \
              --body "$BODY" \
              --base main \
              --head "$BRANCH"

            echo ""
            echo "PR created. Merge to publish changed crates to crates.io."
          '';

          # Create a PR from the current jj revision
          pr = pkgs.writeShellScriptBin "theater-pr" ''
            set -e
            DESCRIPTION=$(jj log -r @ --no-graph -T 'description' 2>/dev/null)
            if [ -z "$DESCRIPTION" ] || [ "$DESCRIPTION" = "(no description set)" ]; then
              echo "Error: Current revision has no description. Run: jj describe -m 'your change'"
              exit 1
            fi

            TITLE=$(echo "$DESCRIPTION" | head -1)
            BRANCH=$(echo "$TITLE" | tr '[:upper:]' '[:lower:]' | tr ' ' '-' | tr -cd 'a-z0-9-' | ${pkgs.gnused}/bin/sed 's/--*/-/g; s/^-//; s/-$//' | head -c 50)

            echo "Creating PR: $TITLE"
            echo "Branch: $BRANCH"
            echo ""

            jj bookmark create "$BRANCH" -r @ 2>/dev/null || jj bookmark set "$BRANCH" -r @
            jj git push --bookmark "$BRANCH" --allow-new

            ${pkgs.gh}/bin/gh pr create \
              --title "$TITLE" \
              --body "$DESCRIPTION" \
              --base main \
              --head "$BRANCH"
          '';
        };

        # Development shell
        devShells.default = craneLib.devShell {
          checks = self.checks.${system};

          packages = with pkgs; [
            cargo-watch
            cargo-edit
            cargo-audit
            cargo-expand
            cargo-udeps
            cargo-nextest
            cargo-llvm-cov

            wasmtime
            wasm-tools
            wit-bindgen
            binaryen # wasm-merge — packr::link shells out to it to fuse self-contained composites

            pkg-config
            openssl
            llvmPackages.llvm
            llvmPackages.clang
            cmake

            lldb

            ripgrep
            gh
          ] ++ pkgs.lib.optionals pkgs.stdenv.isDarwin [
            pkgs.libiconv
          ];

          RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";
          LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
          RUST_BACKTRACE = "1";

          shellHook = ''
            echo ""
            echo "Theater Development Environment"
            echo "Rust: $(rustc --version)"
            echo ""
            echo "Commands:"
            echo "  cargo build                    Build the workspace"
            echo "  cargo test                     Run tests"
            echo "  cargo clippy                   Run linter"
            echo "  nix run .#build-test-actors    Build WASM test actors"
            echo "  nix run .#test                 Build actors + run all tests"
            echo "  nix run .#pr                   Create PR from jj revision"
            echo "  nix run .#release -- patch     Bump version, create release PR"
            echo "  nix run .#publish-check        Verify all crates package correctly"
            echo ""
          '';
        };

        # The dev shell, and a CI job's dependencies, compiled
        devShells.ci-test = ciShell ciJobs.test;
        devShells.ci-coverage = ciShell ciJobs.coverage;
        devShells.ci-release = ciShell ciJobs.release;
      });
}
