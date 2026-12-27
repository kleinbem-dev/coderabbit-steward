{
  lib,
  rustPlatform,
  buildNpmPackage,
  importNpmLock,
  nodejs,
  pkg-config,
  sqlite,
  versionCheckHook,
  nix-update-script,
  runCommand,
  curl,
}:

let
  version = "0.1.0";

  localSrc = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../README.md
      ../LICENSE
      ../migrations
      ../src
      ../tests
      ../web/package.json
      ../web/package-lock.json
      ../web/.npmrc
      ../web/tsconfig.json
      ../web/vite.config.ts
      ../web/src
      ../web/static
      ../web/test
    ];
  };

  # Git dependencies in package-lock.json can be locked as git+ssh or git+https.
  # Fetch the pinned commit over https and `npm pack` it, as npm does for a git
  # dependency: only the package's `files` end up in node_modules.
  gitPrefixes = [
    "git+ssh://git@github.com/"
    "git+https://github.com/"
  ];
  isGitHubGit = url: lib.any (pfx: lib.hasPrefix pfx url) gitPrefixes;
  stripGitPrefix = url: lib.foldl' (acc: pfx: lib.removePrefix pfx acc) url gitPrefixes;
  gitPackages = lib.filterAttrs (
    _: p: isGitHubGit (p.resolved or "")
  ) (lib.importJSON ../web/package-lock.json).packages;
  gitSource =
    p:
    let
      parts = lib.splitString "#" (stripGitPrefix p.resolved);
      repo = lib.removeSuffix ".git" (lib.head parts);
    in
    runCommand "${baseNameOf repo}-${lib.last parts}.tgz"
      {
        src = builtins.fetchGit {
          url = "https://github.com/${repo}";
          rev = lib.last parts;
          allRefs = true;
        };
        nativeBuildInputs = [ nodejs ];
      }
      ''
        export HOME="$TMPDIR"
        cp -r "$src" package && chmod -R u+w package
        mkdir "$TMPDIR/out"
        (cd package && npm pack --ignore-scripts --pack-destination "$TMPDIR/out")
        mv "$TMPDIR"/out/*.tgz "$out"
      '';

  web = buildNpmPackage {
    pname = "coderabbit-steward-web";
    inherit version;
    src = "${localSrc}/web";

    # Sources come from the lock's own integrity hashes, so a dependency bump
    # (Dependabot) needs no npmDepsHash edit here.
    npmDeps = importNpmLock {
      npmRoot = ../web;
      packageSourceOverrides = lib.mapAttrs (_: gitSource) gitPackages;
    };
    inherit (importNpmLock) npmConfigHook;

    strictDeps = true;
    __structuredAttrs = true;

    doCheck = true;
    checkPhase = ''
      runHook preCheck
      npm test
      npm run check
      runHook postCheck
    '';

    installPhase = ''
      runHook preInstall
      mkdir -p $out
      cp -r build/. $out/
      runHook postInstall
    '';
  };
in
rustPlatform.buildRustPackage (finalAttrs: {
  pname = "coderabbit-steward";
  inherit version;
  src = localSrc;

  cargoLock = {
    lockFile = ../Cargo.lock;
  };

  strictDeps = true;
  __structuredAttrs = true;

  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ sqlite ];

  env = {
    LIBSQLITE3_SYS_USE_PKG_CONFIG = "1";
  };

  checkType = "debug";
  # The API tests serve on a loopback port.
  __darwinAllowLocalNetworking = true;

  postInstall = ''
    mkdir -p $out/share/coderabbit-steward/web
    cp -r ${finalAttrs.passthru.web}/. $out/share/coderabbit-steward/web/
  '';

  nativeInstallCheckInputs = [ versionCheckHook ];
  doInstallCheck = true;

  passthru = {
    inherit web;
    updateScript = nix-update-script { };
    tests = {
      daemon-smoke =
        runCommand "coderabbit-steward-daemon-smoke"
          {
            nativeBuildInputs = [
              finalAttrs.finalPackage
              curl
            ];
          }
          ''
            export HOME="$TMPDIR/home"
            mkdir -p "$HOME"

            cr-steward daemon \
              --listen 127.0.0.1:18484 \
              --database-url "sqlite://$TMPDIR/steward.db?mode=rwc" &
            DAEMON_PID=$!
            trap 'kill "$DAEMON_PID" 2>/dev/null || true' EXIT

            ready=0
            for _ in $(seq 1 30); do
              if curl -fsS http://127.0.0.1:18484/health >/dev/null 2>&1; then
                ready=1
                break
              fi
              sleep 0.2
            done
            test "$ready" -eq 1

            health="$(curl -fsS http://127.0.0.1:18484/health)"
            grep -q '"status":"healthy"' <<<"$health"

            budget_json="$(curl -fsS http://127.0.0.1:18484/api/v1/budget)"
            grep -q '^\[' <<<"$budget_json"

            index_html="$(curl -fsS http://127.0.0.1:18484/)"
            grep -qi '<!doctype html>' <<<"$index_html"

            kill "$DAEMON_PID"
            wait "$DAEMON_PID" || true
            touch "$out"
          '';
    };
  };

  meta = {
    description = "Budget tracker, scheduler, coverage map, and findings steward for CodeRabbit OSS";
    homepage = "https://github.com/kleinbem-dev/coderabbit-steward";
    license = lib.licenses.mit;
    maintainers = with lib.maintainers; [ kleinbem ];
    mainProgram = "cr-steward";
    platforms = lib.platforms.unix;
  };
})
