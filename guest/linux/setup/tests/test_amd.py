#!/usr/bin/env python3
"""The AMD card's scripts in a scratch root, with every system command a fake. The rules under test:
the host hears which way the guest's 3D went, a Mesa with no native context is built only when it
has to be, and a guest that isn't on an AMD card is left alone."""
import os
import shutil
import stat
import subprocess
import tempfile
import unittest

from test_own_install import OwnGuest

GUEST = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "guest")
RADEONSI = "AMD Radeon 610M (radeonsi, gfx1036, LLVM 20.1.2, DRM 3.64, 7.0.0)"
VIRGL = "virgl (AMD Radeon 610M (radeonsi, gfx1036))"
IRIS = "Mesa Intel(R) Arc(tm) B580 Graphics (BMG G21)"
ANV = "Intel(R) Arc(tm) B580 Graphics (BMG G21)"
ANV_DRIVER = "Intel open-source Mesa driver"


def write(path, text, executable=False):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)
    if executable:
        os.chmod(path, os.stat(path).st_mode | stat.S_IEXEC)


class Guest:
    def __init__(self, folder):
        self.root = os.path.join(folder, "root")
        self.bin = os.path.join(folder, "bin")
        self.scripts = os.path.join(folder, "scripts")
        self.calls = os.path.join(folder, "calls")
        shutil.copytree(GUEST, self.scripts)
        os.makedirs(self.root)
        open(self.calls, "w").close()
        write(os.path.join(self.root, "dev/ttyS0"), "")
        for name in ("modprobe", "systemctl", "udevadm"):
            self.fake(name, "exit 0")
        self.renderers(VIRGL, "Virtio-GPU Venus (AMD Radeon 610M (RADV GFX1036))", "venus")
        self.mesa("26.0.8-1ubuntu0.3")

    def fake(self, name, body):
        write(os.path.join(self.bin, name), f'#!/bin/bash\necho "{name} $*" >> "$CALLS"\n{body}\n', True)

    def boot_on(self, mode, maker=None):
        told = os.path.join(self.root, "sys/firmware/qemu_fw_cfg/by_name/opt/guesthouse")
        write(os.path.join(told, "amd-mode/raw"), mode)
        if maker:
            write(os.path.join(told, "gpu-maker/raw"), maker)

    def renderers(self, gl, device, driver):
        self.fake("eglinfo", f"echo 'OpenGL core profile renderer: {gl}'")
        self.fake("vulkaninfo", f"echo '    deviceName         = {device}'; echo '    driverName         = {driver}'")

    def mesa(self, version):
        self.fake("dpkg-query", f"echo -n {version}")

    def run(self, script):
        environment = dict(os.environ, NVFWD_ROOT=self.root, CALLS=self.calls, PATH=f"{self.bin}:{os.environ['PATH']}")
        return subprocess.run(["bash", os.path.join(self.scripts, script)], env=environment,
                              capture_output=True, text=True)

    def said(self):
        with open(os.path.join(self.root, "dev/ttyS0")) as f:
            return [line.strip() for line in f]

    def called(self, text):
        with open(self.calls) as f:
            return sum(text in line for line in f)


class AmdUp(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.guest = Guest(folder.name)

    def up(self):
        result = self.guest.run("amd/amd-up.sh")
        self.assertEqual(result.returncode, 0, result.stderr)
        return self.guest.said()

    def test_a_boot_that_is_not_on_an_amd_card_says_nothing(self):
        self.assertEqual(self.up(), [])
        self.assertEqual(self.guest.called("systemctl"), 0)

    def test_venus_says_its_vulkan_device(self):
        self.guest.boot_on("venus")
        said = self.up()
        self.assertEqual(len(said), 1)
        self.assertTrue(said[0].startswith("guesthouse-amd venus Virtio-GPU Venus"), said)
        self.assertEqual(self.guest.called("start --no-block"), 0, "Venus needs no build")

    def test_a_mesa_with_native_context_is_not_built_again(self):
        self.guest.boot_on("native")
        self.guest.renderers(RADEONSI, "AMD Radeon 610M (RADV GFX1036)", "radv")
        said = self.up()
        self.assertTrue(said[0].startswith(f"guesthouse-amd native {RADEONSI}"), said)
        self.assertEqual(self.guest.called("start --no-block"), 0)

    def test_the_distros_mesa_on_native_context_starts_the_build(self):
        self.guest.boot_on("native")
        self.assertEqual(self.up(), [])
        self.assertEqual(self.guest.called("systemctl start --no-block nvfwd-mesa-build.service"), 1)

    def test_a_mesa_built_here_that_still_is_not_radeonsi_is_a_failure(self):
        self.guest.boot_on("native")
        self.guest.mesa("26.0.8-1ubuntu0.3+guesthouse1")
        said = self.up()
        self.assertTrue(said[0].startswith("guesthouse-amd failed GL is on virgl"), said)
        self.assertEqual(self.guest.called("start --no-block"), 0)

    def test_radv_has_to_be_there_as_well_as_radeonsi(self):
        self.guest.boot_on("native")
        self.guest.renderers(RADEONSI, "llvmpipe (LLVM 20.1.2, 256 bits)", "llvmpipe")
        self.assertTrue(self.up()[0].startswith("guesthouse-amd failed Vulkan is on llvmpipe"))

    def test_an_intel_card_on_native_context_is_iris_and_anv(self):
        self.guest.boot_on("native", "intel")
        self.guest.renderers(IRIS, ANV, ANV_DRIVER)
        said = self.up()
        self.assertTrue(said[0].startswith(f"guesthouse-amd native {IRIS}, {ANV} ({ANV_DRIVER})"), said)
        self.assertEqual(self.guest.called("start --no-block"), 0)

    def test_anv_has_to_be_there_as_well_as_iris(self):
        self.guest.boot_on("native", "intel")
        self.guest.renderers(IRIS, "llvmpipe (LLVM 20.1.2, 256 bits)", "llvmpipe")
        self.assertEqual(self.up()[0], "guesthouse-amd failed Vulkan is on llvmpipe (LLVM 20.1.2, 256 bits) "
                                       "(llvmpipe) and not ANV")

    def test_the_hosts_intel_card_seen_through_virgl_is_not_native_context(self):
        self.guest.boot_on("native", "intel")
        self.guest.mesa("26.2.4-1ubuntu1+guesthouse1xe")
        self.guest.renderers(f"virgl ({IRIS})", "llvmpipe (LLVM 20.1.2, 256 bits)", "llvmpipe")
        self.assertTrue(self.up()[0].startswith("guesthouse-amd failed GL is on virgl"))

    def test_a_mesa_built_for_an_amd_card_is_built_again_for_an_intel_one(self):
        self.guest.boot_on("native", "intel")
        self.guest.mesa("26.2.4-1ubuntu1+guesthouse1")
        self.assertEqual(self.up(), [])
        self.assertEqual(self.guest.called("systemctl start --no-block nvfwd-mesa-build.service"), 1)

    def test_a_mesa_built_for_an_intel_card_serves_an_amd_one(self):
        self.guest.boot_on("native")
        self.guest.mesa("26.2.4-1ubuntu1+guesthouse1xe")
        said = self.up()
        self.assertTrue(said[0].startswith("guesthouse-amd failed GL is on virgl"), said)
        self.assertEqual(self.guest.called("start --no-block"), 0, "it has AMD's native context too")

    def test_the_nvidia_step_leaves_an_amd_boot_alone(self):
        self.guest.boot_on("native")
        for name in ("blkid", "mount", "umount", "mountpoint", "ldconfig"):
            self.guest.fake(name, "exit 0")
        result = self.guest.run("gpu-up.sh")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.guest.said(), [], "the AMD step does the talking")
        self.assertFalse(os.path.exists(os.path.join(self.guest.root, "run/nvfwd/state")))


class SetupOwn(unittest.TestCase):
    """setup-own.sh from an AMD card's image, in a guest whose Mesa has native context already."""

    def guest(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        guest = OwnGuest(folder.name, "fedora")
        write(os.path.join(guest.image, "manifest"), "gpu=amd\n")
        write(os.path.join(guest.root, "sys/firmware/qemu_fw_cfg/by_name/opt/guesthouse/amd-mode/raw"), "native")
        write(os.path.join(guest.root, "dev/ttyS0"), "")
        guest.fake("modprobe", "exit 0")
        guest.fake("rpm", "echo -n 26.2.3-1.guesthouse1.fc45")
        guest.fake("eglinfo", f"echo 'OpenGL core profile renderer: {RADEONSI}'")
        guest.fake("vulkaninfo", "echo '    deviceName         = AMD Radeon 610M (RADV GFX1036)'; "
                                 "echo '    driverName         = radv'")
        return guest

    def test_the_power_button_shuts_down_as_on_the_forwarded_gpu(self):
        guest = self.guest()
        result = guest.run()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("PowerKeyIgnoreInhibited=yes", guest.read("etc/systemd/logind.conf.d/90-nvfwd.conf"))
        self.assertIn("systemctl reload systemd-logind", guest.lines("systemctl"), "it isn't told to reboot")
        self.assertFalse(guest.exists("etc/xdg/powerdevilrc"), "no Plasma here")
        self.assertIn("systemctl enable nvfwd-amd.service", guest.lines("systemctl"))
        self.assertFalse(guest.exists("etc/modprobe.d/nvfwd.conf"), "the forwarded GPU's settings stay out")

    def test_plasmas_power_button_shuts_down_unless_someone_set_it(self):
        guest = self.guest()
        write(os.path.join(guest.root, "usr/lib/systemd/user/plasma-powerdevil.service"), "")
        self.assertEqual(guest.run().returncode, 0)
        self.assertIn("PowerButtonAction=8", guest.read("etc/xdg/powerdevilrc"))
        write(os.path.join(guest.root, "etc/xdg/powerdevilrc"), "mine\n")
        self.assertEqual(guest.run().returncode, 0)
        self.assertEqual(guest.read("etc/xdg/powerdevilrc"), "mine\n")


class MesaHook(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.guest = Guest(folder.name)

    def hook(self):
        result = self.guest.run("amd/mesa-hook.sh")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_an_update_of_mesa_on_an_amd_card_starts_the_build(self):
        self.guest.boot_on("native")
        self.hook()
        self.assertEqual(self.guest.called("start --no-block nvfwd-mesa-build.service"), 1)

    def test_a_mesa_built_here_or_a_guest_on_nvidia_is_left_alone(self):
        self.hook()
        self.guest.boot_on("native")
        self.guest.mesa("26.0.8-1ubuntu0.3+guesthouse1")
        self.hook()
        self.assertEqual(self.guest.called("systemctl"), 0)

    def test_a_hook_that_cannot_start_the_build_does_not_fail_the_package_manager(self):
        self.guest.boot_on("native")
        self.guest.fake("systemctl", "exit 5")
        self.hook()


class MesaService(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.guest = Guest(folder.name)
        self.guest.fake("pgrep", "exit 1")

    def service(self):
        result = self.guest.run("amd/mesa-service.sh")
        self.assertEqual(result.returncode, 0, result.stderr)
        return self.guest.said()

    def test_a_failed_build_says_why(self):
        self.guest.boot_on("native")
        self.guest.fake("df", "echo header; echo x 1 1 1024 x /")
        said = self.service()
        self.assertEqual(len(said), 1, said)
        self.assertTrue(said[0].startswith("guesthouse-amd failed it needs 8 GiB free"), said)

    def test_32_bit_mesa_is_refused_rather_than_left_behind(self):
        self.guest.boot_on("native")
        self.guest.fake("df", "echo header; echo x 1 1 99999999 x /")
        self.guest.fake("dpkg-query", 'case "$*" in *Architecture*) echo mesa-vulkan-drivers:i386 ;; '
                                      '*) echo -n 26.0.8-1ubuntu0.3 ;; esac')
        said = self.service()
        self.assertIn("32-bit Mesa packages are installed", said[0])

    def test_ubuntus_helper_that_waits_for_shutdown_is_not_an_update_running(self):
        self.guest.boot_on("native")
        self.guest.renderers(RADEONSI, "AMD Radeon 610M (RADV GFX1036)", "radv")
        helper = "/usr/bin/python3 /usr/share/unattended-upgrades/unattended-upgrade-shutdown --wait-for-signal"
        write(os.path.join(self.guest.root, "procs"), f"unattended-upgr\n{helper}\n")
        self.guest.fake("pgrep", f'case $1 in -x) grep -qx "$2" "{self.guest.root}/procs" ;; '
                                 f'-f) grep -qE "$2" "{self.guest.root}/procs" ;; esac')
        self.guest.fake("sleep", "exit 0")
        said = self.service()
        self.assertTrue(said[0].startswith("guesthouse-amd native"), said)
        self.assertEqual(self.guest.called("sleep"), 0, "nothing to wait for")

    def test_a_working_native_context_needs_no_build(self):
        self.guest.boot_on("native")
        self.guest.renderers(RADEONSI, "AMD Radeon 610M (RADV GFX1036)", "radv")
        said = self.service()
        self.assertTrue(said[0].startswith("guesthouse-amd native"), said)
        with open(self.guest.calls) as f:
            self.assertFalse([line for line in f if line.startswith("apt-get")])

    def build_until_the_compiler(self, version):
        """The build as far as dpkg-buildpackage, which fails: what was done to the tree is left to read."""
        self.guest.mesa(version)
        self.guest.fake("df", "echo header; echo x 1 1 99999999 x /")
        upstream = version.split("-")[0]
        self.guest.fake("apt-get", f'case " $* " in *" source "*) mkdir -p mesa-{upstream}/debian; '
                                   f"printf 'override_dh_auto_configure:\\n' > mesa-{upstream}/debian/rules; "
                                   f"printf 'mesa ({version}) resolute; urgency=medium\\n' "
                                   f"> mesa-{upstream}/debian/changelog ;; esac; exit 0")
        self.guest.fake("patch", 'head -n 1 >> "$CALLS"')
        self.guest.fake("dpkg-buildpackage", "exit 1")
        said = self.service()
        self.assertIn("dpkg-buildpackage failed", said[-1])
        tree = os.path.join(self.guest.root, f"var/cache/nvfwd/mesa/mesa-{upstream}/debian")
        with open(os.path.join(tree, "rules")) as rules, open(os.path.join(tree, "changelog")) as changelog:
            return rules.read(), changelog.readline()

    def test_for_an_intel_card_mesa_gets_the_xe_patch_made_for_it_and_both_virtio_layers(self):
        self.guest.boot_on("native", "intel")
        rules, changelog = self.build_until_the_compiler("26.2.4-1ubuntu1")
        self.assertIn("confflags += -Damdgpu-virtio=true -Dintel-virtio-experimental=true\n", rules)
        self.assertTrue(changelog.startswith("mesa (26.2.4-1ubuntu1+guesthouse1xe) resolute;"), changelog)
        self.assertEqual(self.guest.called("patch -p1"), 1)
        self.assertEqual(self.guest.called("Intel Xe native context for Mesa 26.2:"), 1, "the patch for 26.2")

    def test_for_an_amd_card_mesa_is_built_as_it_always_was(self):
        self.guest.boot_on("native")
        rules, changelog = self.build_until_the_compiler("26.2.4-1ubuntu1")
        self.assertIn("confflags += -Damdgpu-virtio=true\n", rules)
        self.assertTrue(changelog.startswith("mesa (26.2.4-1ubuntu1+guesthouse1) resolute;"), changelog)
        self.assertEqual(self.guest.called("patch"), 0)

    def test_a_mesa_built_for_amd_is_built_for_intel_from_the_distros_own(self):
        self.guest.boot_on("native", "intel")
        rules, changelog = self.build_until_the_compiler("26.3.1-2ubuntu1+guesthouse1")
        self.assertEqual(self.guest.called("source mesa=26.3.1-2ubuntu1\n"), 1)
        self.assertEqual(self.guest.called("Intel Xe native context for Mesa 26.3:"), 1, "the patch for 26.3")

    def test_a_mesa_no_xe_patch_was_made_for_goes_on_with_venus(self):
        self.guest.boot_on("native", "intel")
        self.guest.mesa("27.0.1-1ubuntu1")
        said = self.service()
        self.assertEqual(len(said), 1, said)
        self.assertTrue(said[0].startswith("guesthouse-amd failed there's no xe patch for Mesa 27.0, so it goes "
                                           "on with Venus. The patches here are for 26.2 26.3"), said)
        with open(self.guest.calls) as f:
            self.assertFalse([line for line in f if line.startswith("apt-get")], "nothing was fetched to build")


if __name__ == "__main__":
    unittest.main()
