# Boots a machine with the module on and looks at what it sets up. Starting a machine isn't tried, as
# that needs a GPU.
self: {
  name = "guesthouse";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ self.nixosModules.default ];
      programs.guesthouse = {
        enable = true;
        users = [ "alice" ];
        bridges = [ "br0" ];
      };
      users.users.alice.isNormalUser = true;
      # bob is logged in at the console and listed nowhere, and carol isn't logged in.
      users.users.bob.isNormalUser = true;
      users.users.carol.isNormalUser = true;
      services.getty.autologinUser = "bob";
      boot.kernelModules = [ "udmabuf" ];
      environment.systemPackages = [ pkgs.acl ];
    };

  testScript =
    { nodes, ... }:
    ''
    import json

    machine.wait_for_unit("multi-user.target")

    machine.succeed("test -u /run/wrappers/bin/guesthouse-bridge-helper")
    ${
      if nodes.machine.programs.guesthouse.package.hasClockHelper or false then
        ''machine.succeed("test -u /run/wrappers/bin/guesthouse-clock-helper")''
      else
        ''machine.fail("test -e /run/wrappers/bin/guesthouse-clock-helper")''
    }
    assert machine.succeed("cat /etc/qemu/bridge.conf") == "allow br0\n"
    machine.succeed("id -nG alice | grep -qw kvm")

    # Whoever is logged in gets /dev/udmabuf and /dev/kvm is everyone's, both from systemd's own rules, which
    # is why nobody has to be listed in users.
    machine.wait_until_succeeds("loginctl list-sessions --no-legend | grep -qw bob")
    machine.wait_until_succeeds("getfacl -p /dev/udmabuf | grep -q '^user:bob:rw-'")
    machine.succeed("su bob -c 'test -r /dev/udmabuf -a -w /dev/udmabuf'")
    machine.fail("su carol -c 'test -w /dev/udmabuf'")
    machine.succeed("su carol -c 'test -r /dev/kvm -a -w /dev/kvm'")
    machine.succeed("test -f /run/current-system/sw/share/hwdata/pci.ids")
    machine.succeed("grep -q '^1114,' /run/current-system/sw/share/libdrm/amdgpu.ids")
    machine.succeed("test -d /run/opengl-driver/lib")

    # Two descriptors with Secure Boot, one of them with Microsoft's keys, and one without it, whose files all
    # exist.
    found = {}
    for name in machine.succeed("ls /etc/qemu/firmware").split():
        found[name] = json.loads(machine.succeed(f"cat /etc/qemu/firmware/{name}"))
    assert len(found) == 3, found
    keys = [d for d in found.values() if "enrolled-keys" in d["features"]]
    assert len(keys) == 1
    needs_smm = {"secure-boot", "requires-smm"}
    without_smm = [d for d in found.values() if not needs_smm & set(d["features"])]
    assert len(without_smm) == 1, found
    for d in found.values():
        assert d["mapping"]["device"] == "flash"
        assert d in without_smm or needs_smm <= set(d["features"])
        for part in ("executable", "nvram-template"):
            machine.succeed("test -s " + d["mapping"][part]["filename"])

    # The app takes the one without SMM only for the same settings file, which it tells by the template.
    blank = {d["mapping"]["nvram-template"]["filename"] for d in found.values() if d not in keys}
    assert len(blank) == 2, blank
    machine.succeed("cmp " + " ".join(sorted(blank)))

    # The program folder is the one the release has, and its programs start.
    machine.succeed("test -x /run/current-system/sw/bin/guesthouse")
    machine.fail("test -e /run/current-system/sw/lib/guesthouse/install.sh")
    program = machine.succeed("dirname $(readlink -f $(command -v guesthouse))").strip().removesuffix("/bin") + "/lib/guesthouse"
    machine.succeed(f"GUESTHOUSE_PROGRAM={program} {program}/guesthouse-check")
    # What the app runs by name has to be on the wrapper's PATH, which is this one.
    tools = "7z qemu-img qemu-io isoinfo genisoimage swtpm ssh-keygen openssl gcc curl pkill timeout sha256sum mkfifo tar passt bwrap"
    path = "${nodes.machine.programs.guesthouse.package.toolPath}"
    machine.succeed(f"grep -qF {path} $(command -v guesthouse)")
    machine.succeed(f"for t in {tools}; do PATH={path} command -v $t || exit 1; done")
    machine.succeed(f"{program}/qemu/build/qemu-system-x86_64 --version")
    '';
}
