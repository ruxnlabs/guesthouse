# What install.sh sets up on other distributions: the program, KVM, the bridge helper, OpenGL and the
# UEFI firmware.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.guesthouse;
  # The app wants two sets of UEFI code, one with Microsoft's keys enrolled for Windows 11
  # and one without. Both need Secure Boot and SMM.
  # This firmware provides both the code and the firmware descriptors.
  firmware = pkgs.OVMFFull.fd;
  # The native backend starts a Linux machine that has the GPU from firmware with neither. The app takes it
  # only if its settings template is the same as the other's, so both have to be OVMF's 4 MiB size. That is
  # what nixpkgs builds this one with too, and it is in the binary cache.
  firmwareWithoutSmm = pkgs.OVMF.fd;
  nvidia = config.hardware.nvidia.package;
  # The NVIDIA driver branches Guesthouse is tested on, from TESTED_VERSIONS in
  # linux/app-core/src/linux/driver_versions.rs.
  testedBranches = [
    "615"
    "620"
  ];
  untestedNvidia =
    config.hardware.nvidia.enabled && !lib.elem (lib.versions.major nvidia.version) testedBranches;
in
{
  options.programs.guesthouse = {
    enable = lib.mkEnableOption "Guesthouse, which runs Windows and Linux machines on KVM with the real GPU driver";

    package = lib.mkOption {
      type = lib.types.package;
      description = "The Guesthouse package to use.";
    };

    users = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "alice" ];
      description = ''
        Users who may start machines without being logged in at the desktop, as over SSH. They join the
        kvm group, for /dev/udmabuf, which a machine on an AMD card needs. Whoever is logged in at the
        desktop gets that device without this, and /dev/kvm is open to everyone on NixOS.
      '';
    };

    bridges = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "br0" ];
      description = ''
        Bridges that machines may attach to, which the bridge helper only allows for those named here.
        With none, /etc/qemu/bridge.conf isn't written.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    warnings = lib.optional untestedNvidia (
      lib.concatStringsSep " " [
        "Guesthouse is tested with NVIDIA's ${lib.concatStringsSep " and " testedBranches} drivers,"
        "and this system has ${nvidia.version}. Plain machines work, but a Linux machine gets no GPU,"
        "and a Windows machine's GPU hasn't been tried with it."
        "docs/nixos.md in Guesthouse's repo says how to pin a tested one."
      ]
    );

    environment.systemPackages = [
      cfg.package
      # The app reads card names from its pci.ids, and the AMD backend from libdrm's list, which names
      # each card by revision.
      pkgs.hwdata
      pkgs.libdrm.out
    ];
    environment.pathsToLink = [
      "/share/hwdata"
      "/share/libdrm"
    ];

    users.users = lib.genAttrs cfg.users (_: {
      extraGroups = [ "kvm" ];
    });

    hardware.graphics.enable = lib.mkDefault true;

    # A machine with a bridged network starts QEMU's helper, which needs root to attach to the bridge.
    security.wrappers.guesthouse-bridge-helper = {
      setuid = true;
      owner = "root";
      group = "root";
      source = "${cfg.package}/lib/guesthouse/qemu/build/qemu-bridge-helper";
    };

    # While another device views a machine on an NVIDIA card, Guesthouse holds the card's memory clock
    # up through this helper, which needs root for that and does nothing else.
    # A release from before the helper has none, and NixOS refuses a wrapper of a file that isn't there.
    security.wrappers.guesthouse-clock-helper = lib.mkIf (cfg.package.hasClockHelper or false) {
      setuid = true;
      owner = "root";
      group = "root";
      source = "${cfg.package}/lib/guesthouse/guesthouse-clock-helper";
    };

    environment.etc = lib.mkMerge (
      [
        (lib.mkIf (cfg.bridges != [ ]) {
          "qemu/bridge.conf".text = lib.concatLines (map (name: "allow ${name}") cfg.bridges);
        })
      ]
      ++
        lib.mapAttrsToList
          (file: package: {
            "qemu/firmware/${file}".source = "${package}/share/qemu/firmware/${file}";
          })
          {
            "40-edk2-x86_64-sb-enrolled.json" = firmware;
            "50-edk2-x86_64-sb.json" = firmware;
            "50-edk2-x86_64.json" = firmwareWithoutSmm;
          }
    );
  };
}
