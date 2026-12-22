{
  lib,
  stdenv,
  cargo,
  rustc,
  rustPlatform,
  cmake,
  kdePackages,
  pkg-config,
  fcitx5,
  libxkbcommon,
  aws-lc,
  oniguruma,
}:

stdenv.mkDerivation {
  pname = "fcitx5-karukan";
  version = (lib.importTOML ../Cargo.toml).workspace.package.version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../.cargo
      ../Cargo.toml
      ../Cargo.lock
      ../karukan-cli
      ../karukan-engine
      ../karukan-im/core
      ../karukan-im/fcitx5/Cargo.toml
      ../karukan-im/fcitx5/include
      ../karukan-im/fcitx5/src
      (lib.fileset.difference ../karukan-im/fcitx5/fcitx5-addon (
        lib.fileset.maybeMissing ../karukan-im/fcitx5/fcitx5-addon/build
      ))
      ../THIRD_PARTY_LICENSES
    ];
  };

  cargoDeps = rustPlatform.importCargoLock { lockFile = ../Cargo.lock; };

  nativeBuildInputs = [
    cargo
    rustc
    rustPlatform.cargoSetupHook
    rustPlatform.bindgenHook
    cmake
    kdePackages.extra-cmake-modules
    pkg-config
  ];
  buildInputs = [
    fcitx5
    libxkbcommon
    aws-lc
    oniguruma
  ];

  cmakeDir = "../karukan-im/fcitx5/fcitx5-addon";
  cmakeFlags = [ "-DKARUKAN_NATIVE=OFF" ];
  env.CARGO_NET_OFFLINE = "true";

  preBuild = ''
    export CMAKE_BUILD_PARALLEL_LEVEL="$NIX_BUILD_CORES"
  '';

  postInstall = ''
    install -Dm644 ../THIRD_PARTY_LICENSES -t "$out/share/doc/fcitx5-karukan"
  '';

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    test -f "$out/share/fcitx5/addon/karukan.conf"
    test -f "$out/share/fcitx5/inputmethod/karukan.conf"
    ldd "$out/lib/fcitx5/karukan.so" | grep -F "libkarukan_fcitx5.so => $out/lib/fcitx5/"
    runHook postInstallCheck
  '';

  meta = {
    description = "Karukan Japanese input method for Fcitx 5";
    homepage = "https://github.com/togatoga/karukan";
    license = with lib.licenses; [
      mit
      asl20
    ];
    platforms = lib.platforms.linux;
  };
}
