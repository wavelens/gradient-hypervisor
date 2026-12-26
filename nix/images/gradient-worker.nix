{ bashInteractive
, buildEnv
, cacert
, closureInfo
, coreutils
, dockerTools
, git
, gradient
, gradient-nix
, lib
, openssh
, writeShellScriptBin
, writeTextDir
}:
let
  buildUsers = map (index: { name = "nixbld${toString index}"; uid = 30000 + index; }) (lib.range 1 128);

  entrypoint = writeShellScriptBin "gradient-worker-entrypoint" ''
    set -e
    chmod 0700 /var/lib/gradient-worker

    nix-daemon --store local &
    daemon=$!
    until [ -S /nix/var/nix/daemon-socket/socket ]; do
      kill -0 "$daemon"
      sleep 0.1
    done

    gradient-worker "$@" &
    worker=$!
    trap 'kill -TERM "$worker"' TERM INT
    while kill -0 "$daemon" 2>/dev/null && kill -0 "$worker" 2>/dev/null; do
      status=0
      wait -n || status=$?
    done
    exit "$status"
  '';

  nixConf = writeTextDir "etc/nix/nix.conf" ''
    experimental-features = nix-command flakes git-hashing
    build-users-group = nixbld
    sandbox-fallback = false
    max-jobs = auto
  '';

  passwd = writeTextDir "etc/passwd" (lib.concatLines ([
    "root:x:0:0:root:/root:/bin/sh"
    "nobody:x:65534:65534:nobody:/var/empty:/bin/false"
  ] ++ map ({ name, uid }: "${name}:x:${toString uid}:30000:Nix build user:/var/empty:/bin/false") buildUsers));

  group = writeTextDir "etc/group" (lib.concatLines [
    "root:x:0:"
    "nixbld:x:30000:${lib.concatMapStringsSep "," (user: user.name) buildUsers}"
    "nogroup:x:65534:"
  ]);

  root = buildEnv {
    name = "gradient-worker-root";
    paths = [ bashInteractive cacert coreutils git gradient gradient-nix openssh nixConf passwd group entrypoint ];
    pathsToLink = [ "/bin" "/etc" ];
  };
in
dockerTools.buildLayeredImage {
  name = "gradient-worker";
  tag = gradient.version;
  contents = [ root ];

  # The worker's local store must see the image's store paths as valid.
  extraCommands = ''
    mkdir -p nix/var/nix/gcroots root tmp var/lib/gradient-worker
    chmod 1777 tmp
    chmod 0700 root
    NIX_REMOTE="local?root=$PWD" USER=nobody \
      ${gradient-nix}/bin/nix-store --load-db < ${closureInfo { rootPaths = [ root ]; }}/registration
    ln -s ${root} nix/var/nix/gcroots/gradient-worker
  '';

  config = {
    Entrypoint = [ "${entrypoint}/bin/gradient-worker-entrypoint" ];
    WorkingDir = "/var/lib/gradient-worker";
    Env = [
      "PATH=/bin"
      "HOME=/root"
      "USER=root"
      "SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt"
      "NIX_SSL_CERT_FILE=${cacert}/etc/ssl/certs/ca-bundle.crt"
      "GRADIENT_WORKER_NIX_BIN=/bin/nix"
      "GRADIENT_WORKER_SSH_BIN=/bin/ssh"
    ];
  };
}
