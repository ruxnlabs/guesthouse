#!/usr/bin/env python3
"""refresh.sh in a scratch root: a guest set up with older scripts takes a driver image's, the way a fresh
setup would, keeps what it had when that fails, and gpu-up.sh hands over to the new scripts at boot."""
import os
import shutil
import subprocess
import tempfile
import unittest

from test_check import FakeGuest
from test_gpu_up import Guest, write

GUEST = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "guest")
OLD_MARK = "# the older scripts\n"
BUILT_FOR = "lib/modules/7.0.0-42-generic/updates/nvfwd/built-for"


class Root:
    """A guest root with older scripts installed, and an image whose setup folder is this tree's."""

    def __init__(self, folder):
        self.root = os.path.join(folder, "root")
        self.bin = os.path.join(folder, "bin")
        self.calls = os.path.join(folder, "calls")
        self.image = os.path.join(folder, "image")
        shutil.copytree(GUEST, os.path.join(self.image, "setup"), ignore=shutil.ignore_patterns("__pycache__"))
        self.installed = os.path.join(self.root, "usr/lib/nvfwd")
        shutil.copytree(GUEST, self.installed, ignore=shutil.ignore_patterns("__pycache__"))
        write(os.path.join(self.installed, "check.sh"), OLD_MARK)
        write(os.path.join(self.installed, "stale.sh"), "")
        for folder_name in ("etc/default/grub.d", "usr/local/sbin", "etc/modprobe.d", "etc/udev/rules.d"):
            os.makedirs(os.path.join(self.root, folder_name), exist_ok=True)
        open(self.calls, "w").close()
        self.fake("id", "echo 0")
        self.fake("uname", "echo 7.0.0-42-generic")
        for name in ("systemctl", "update-grub", "semanage", "restorecon"):
            self.fake(name, "exit 0")

    def fake(self, name, body):
        write(os.path.join(self.bin, name), f'#!/bin/bash\necho "{name} $*" >> "$CALLS"\n{body}\n', True)

    def run(self, *arguments):
        environment = dict(os.environ, NVFWD_ROOT=self.root, CALLS=self.calls, PATH=f"{self.bin}:/usr/bin:/bin")
        return subprocess.run(["bash", os.path.join(self.image, "setup/refresh.sh"), *arguments],
                              env=environment, capture_output=True, text=True, start_new_session=True)

    def path(self, name):
        return os.path.join(self.root, name)

    def read(self, name):
        with open(self.path(name)) as f:
            return f.read()

    def lines(self, start):
        with open(self.calls) as f:
            return [line.strip() for line in f if line.startswith(start)]

    def assert_done_again_when_cut_off(self, test):
        """The guest loses its power each time the new files are about to be on the disk, and takes them again."""
        for cut in (1, 2):
            shutil.rmtree(self.installed)
            shutil.copytree(GUEST, self.installed, ignore=shutil.ignore_patterns("__pycache__"))
            write(os.path.join(self.installed, "check.sh"), OLD_MARK)
            if os.path.exists(self.path("var/lib/nvfwd/guest-files")):
                os.remove(self.path("var/lib/nvfwd/guest-files"))
            open(self.calls, "w").close()
            self.fake("sync", f'[ "$(grep -c ^sync "$CALLS")" != {cut} ] || kill -9 0')
            test.assertEqual(self.run("--if-changed").returncode, -9)
            test.assertEqual(len(self.lines("sync")), cut)
            if cut == 1:
                test.assertEqual(self.read("usr/lib/nvfwd/check.sh"), OLD_MARK, "the old ones stay until then")
            self.fake("sync", "exit 0")
            test.assertEqual(self.run("--if-changed").returncode, 0)
            test.assertNotEqual(self.read("usr/lib/nvfwd/check.sh"), OLD_MARK)
            test.assertFalse(os.path.exists(self.installed + ".new"))
            test.assertEqual(self.run("--if-changed").returncode, 3)


class UbuntuRefresh(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.guest = Root(folder.name)
        # What Ubuntu's seed brought and the image has no copy of.
        write(os.path.join(self.guest.installed, "Xwayland"), "#!/bin/sh\n")

    def test_the_images_scripts_and_settings_go_in_and_the_seeds_extras_stay(self):
        result = self.guest.run("--if-changed")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotEqual(self.guest.read("usr/lib/nvfwd/check.sh"), OLD_MARK)
        self.assertTrue(os.path.exists(self.guest.path("usr/lib/nvfwd/Xwayland")))
        self.assertIn("PowerKeyIgnoreInhibited=yes", self.guest.read("etc/systemd/logind.conf.d/90-nvfwd.conf"))
        self.assertEqual(self.guest.lines("update-grub"), ["update-grub"], "its settings were new")
        self.assertIn("systemctl daemon-reload", self.guest.lines("systemctl"))
        self.assertIn("systemctl reload systemd-logind", self.guest.lines("systemctl"))
        self.assertFalse(os.path.exists(self.guest.path("usr/bin/Xwayland")), "no diversion, no wrapper")
        self.assertFalse(os.path.exists(self.guest.path("var/lib/nvfwd/guest-files.previous")))
        self.assertTrue(self.guest.read("var/lib/nvfwd/guest-files").strip())

    def test_the_viewers_input_port_is_the_desktop_users_alone(self):
        os.makedirs(self.guest.path("etc/nvfwd"), exist_ok=True)
        write(self.guest.path("etc/nvfwd/account.conf"), "user=alice\n")
        result = self.guest.run("--if-changed")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        port = [line for line in self.guest.read("etc/udev/rules.d/70-nvfwd.rules").splitlines()
                if "nvfwd.input" in line and not line.startswith("#")]
        self.assertEqual(port, ['SUBSYSTEM=="virtio-ports", ATTR{name}=="nvfwd.input", OWNER="alice", MODE="0600"'])

    def test_a_new_build_script_builds_again(self):
        write(self.guest.path(BUILT_FOR), "old\n")
        write(os.path.join(self.guest.installed, "build-parts.sh"), OLD_MARK)
        self.guest.run()
        self.assertFalse(os.path.exists(self.guest.path(BUILT_FOR)))

    def test_scripts_that_build_the_same_keep_the_build(self):
        write(self.guest.path(BUILT_FOR), "old\n")
        self.assertEqual(self.guest.run().returncode, 0)
        self.assertEqual(self.guest.read(BUILT_FOR), "old\n")

    def test_a_guest_installed_with_these_scripts_takes_nothing(self):
        shutil.copy(os.path.join(GUEST, "check.sh"), os.path.join(self.guest.installed, "check.sh"))
        self.assertEqual(self.guest.run("--if-changed").returncode, 3)
        self.assertEqual(self.guest.lines("systemctl"), [])
        self.assertTrue(self.guest.read("var/lib/nvfwd/guest-files").strip())
        self.assertEqual(self.guest.run("--if-changed").returncode, 3)

    def test_a_failed_copy_leaves_the_installed_scripts_alone(self):
        self.guest.fake("cp", 'case "$*" in *guest-files.previous*) mkdir -p "${@: -1}"; exit 1;; esac; exec /usr/bin/cp "$@"')
        self.assertEqual(self.guest.run("--if-changed").returncode, 1)
        self.assertEqual(self.guest.read("usr/lib/nvfwd/check.sh"), OLD_MARK)
        self.assertTrue(os.path.exists(self.guest.path("usr/lib/nvfwd/gpu-up.sh")))
        self.assertIn("keeping a copy", self.guest.read("var/lib/nvfwd/guest-files-problem"))

    def test_the_same_image_again_does_nothing(self):
        self.guest.run("--if-changed")
        open(self.guest.calls, "w").close()
        self.assertEqual(self.guest.run("--if-changed").returncode, 3)
        self.assertEqual(self.guest.lines("systemctl"), [])
        self.assertEqual(self.guest.run().returncode, 0, "asked by hand, it runs anyway")

    def test_a_guest_cut_off_before_the_files_are_on_the_disk_takes_them_again(self):
        self.guest.assert_done_again_when_cut_off(self)

    def test_the_wrapper_is_refreshed_where_the_first_boot_diverted_xwayland(self):
        write(self.guest.path("usr/bin/Xwayland.real"), "")
        self.guest.run()
        self.assertEqual(self.guest.read("usr/bin/Xwayland"), "#!/bin/sh\n")

    def test_a_failure_keeps_the_scripts_it_had_and_says_why(self):
        self.guest.fake("systemctl", '[ "$1" != daemon-reload ]')
        result = self.guest.run("--if-changed")
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertEqual(self.guest.read("usr/lib/nvfwd/check.sh"), OLD_MARK)
        self.assertTrue(os.path.exists(self.guest.path("usr/lib/nvfwd/stale.sh")))
        self.assertEqual(sorted(os.listdir(self.guest.installed)), sorted(os.listdir(os.path.join(self.guest.image, "setup")) + ["stale.sh", "Xwayland"]))
        self.assertFalse(os.path.exists(self.guest.path("usr/lib/nvfwd.new")))
        self.assertIn("installing the settings failed", self.guest.read("var/lib/nvfwd/guest-files-problem"))
        self.assertFalse(os.path.exists(self.guest.path("var/lib/nvfwd/guest-files")), "it tries again next boot")

    def test_it_needs_root(self):
        self.guest.fake("id", "echo 1000")
        self.assertEqual(self.guest.run().returncode, 1)
        self.assertEqual(self.guest.read("usr/lib/nvfwd/check.sh"), OLD_MARK)


class OwnRefresh(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.guest = Root(folder.name)
        write(self.guest.path("etc/nvfwd/own-install.conf"), "family=fedora\nlibraries=/usr/lib64\ndesktop=plain\n")
        link = self.guest.path("etc/systemd/system/display-manager.service")
        os.makedirs(os.path.dirname(link))
        os.symlink("/usr/lib/systemd/system/plasmalogin.service", link)
        write(self.guest.path("usr/lib/systemd/user/plasma-powerdevil.service"), "")

    def test_a_hand_installed_guest_takes_the_images_scripts_and_keeps_its_choices(self):
        write(self.guest.path("etc/xdg/powerdevilrc"), "mine\n")
        write(self.guest.path("sys/fs/selinux/enforce"), "1\n")
        result = self.guest.run("--if-changed")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotEqual(self.guest.read("usr/lib/nvfwd/check.sh"), OLD_MARK)
        self.assertFalse(os.path.exists(self.guest.path("usr/lib/nvfwd/stale.sh")))
        self.assertEqual(self.guest.read("etc/xdg/powerdevilrc"), "mine\n", "only written when missing")
        self.assertIn("desktop=plain\n", self.guest.read("etc/nvfwd/own-install.conf"))
        self.assertIn("After=nvfwd-gpu.service", self.guest.read("etc/systemd/system/plasmalogin.service.d/nvfwd.conf"))
        self.assertIn("PowerKeyIgnoreInhibited=yes", self.guest.read("etc/systemd/logind.conf.d/90-nvfwd.conf"))
        self.assertEqual(len(self.guest.lines("restorecon")), 1, "SELinux labels stay right")
        self.assertIn("systemctl enable nvfwd-gpu.service nvfwd-desktop-watch.service", self.guest.lines("systemctl"))
        self.assertEqual(self.guest.lines("dnf"), [], "no packages at boot")
        self.assertEqual(self.guest.run("--if-changed").returncode, 3)

    def test_a_failure_after_the_copy_tries_again_next_boot(self):
        self.guest.fake("systemctl", '[ "$1" != daemon-reload ]')
        self.assertEqual(self.guest.run("--if-changed").returncode, 1)
        self.assertEqual(self.guest.read("usr/lib/nvfwd/check.sh"), OLD_MARK)
        self.assertFalse(os.path.exists(self.guest.path("var/lib/nvfwd/guest-files")))
        self.guest.fake("systemctl", "exit 0")
        self.assertEqual(self.guest.run("--if-changed").returncode, 0)

    def test_a_hand_installed_guest_cut_off_before_the_files_are_on_the_disk_takes_them_again(self):
        self.guest.assert_done_again_when_cut_off(self)

    def test_a_missing_powerdevilrc_is_written(self):
        self.guest.run()
        self.assertIn("PowerButtonAction=8", self.guest.read("etc/xdg/powerdevilrc"))

    def test_an_amd_guest_takes_its_amd_units_and_hook_and_not_the_forwarded_gpus(self):
        # An AMD guest is known by its unit, and has no NVIDIA driver image to refresh from.
        write(self.guest.path("etc/systemd/system/nvfwd-amd.service"), "old\n")
        result = self.guest.run("--if-changed")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotEqual(self.guest.read("usr/lib/nvfwd/check.sh"), OLD_MARK, "its scripts are refreshed")
        self.assertIn("systemctl enable nvfwd-amd.service", self.guest.lines("systemctl"))
        self.assertTrue(os.path.exists(self.guest.path("etc/dnf/libdnf5-plugins/actions.d/nvfwd-mesa.actions")),
                        "the Mesa hook is reinstalled")
        # The forwarded GPU's settings are left out, so nothing needs a driver image.
        self.assertNotIn("systemctl enable nvfwd-gpu.service nvfwd-desktop-watch.service",
                         self.guest.lines("systemctl"))
        self.assertFalse(os.path.exists(self.guest.path("etc/modprobe.d/nvfwd.conf")))
        # The power button's are not: the app shuts an AMD guest down with it too.
        self.assertIn("PowerKeyIgnoreInhibited=yes", self.guest.read("etc/systemd/logind.conf.d/90-nvfwd.conf"))
        self.assertIn("PowerButtonAction=8", self.guest.read("etc/xdg/powerdevilrc"))


class GpuUpHandsOver(unittest.TestCase):
    def guest(self, refresh_exit):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        guest = Guest(folder.name)
        guest.add_device()
        guest.add_layers()
        # The image's own refresh.sh, and the scripts it would leave behind.
        guest.fake("mount", f"""d=$NVFWD_ROOT/opt/nv/driver; mkdir -p $d/lib $d/bin $d/json/egl_external_platform.d $d/setup
printf 'version=615.78.08\\nid=615.78.08-abc\\ntested=yes\\n' > $d/manifest; touch $d/sources.tar
touch $d/json/egl_external_platform.d/10_nvidia_wayland.json
printf '#!/bin/bash\\necho "refresh $*" >> "$CALLS"\\necho broke > $NVFWD_ROOT/var/lib/nvfwd/guest-files-problem\\nexit {refresh_exit}\\n' > $d/setup/refresh.sh""")
        os.makedirs(os.path.join(guest.root, "var/lib/nvfwd"), exist_ok=True)
        write(os.path.join(guest.root, "usr/lib/nvfwd/gpu-up.sh"),
              '#!/bin/bash\necho "new gpu-up $NVFWD_REFRESHED" >> "$CALLS"\n', True)
        return guest

    def test_new_scripts_take_over_from_the_old(self):
        guest = self.guest(0)
        guest.run()
        self.assertEqual(guest.called("refresh --if-changed"), 1)
        self.assertEqual(guest.called("new gpu-up 1"), 1)
        self.assertEqual(guest.called("modprobe nvidia"), 0, "the new scripts do the rest")

    def test_with_nothing_new_it_carries_on(self):
        guest = self.guest(3)
        guest.run()
        self.assertEqual(guest.called("new gpu-up"), 0)
        self.assertEqual(guest.state()["gpu"], "on")

    def test_a_failed_refresh_still_brings_the_gpu_up_and_says_why(self):
        guest = self.guest(1)
        guest.run()
        self.assertEqual(guest.state()["gpu"], "on")
        with open(os.path.join(guest.root, "run/motd.d/49-nvfwd-refresh")) as f:
            self.assertIn("weren't refreshed from the driver image: broke", f.read())


class CheckSaysWhenScriptsAreBehind(unittest.TestCase):
    def test_older_scripts_and_a_failed_refresh_are_said(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        guest = FakeGuest(folder.name)
        guest.file("opt/nv/driver/setup/refresh.sh", "")
        guest.file("var/lib/nvfwd/guest-files", "0000000000000000\n")
        self.assertIn("older than the driver image's", guest.run().stdout)
        guest.file("var/lib/nvfwd/guest-files-problem", "copying the scripts failed\n")
        self.assertIn("weren't refreshed from the driver image: copying the scripts failed", guest.run().stdout)


if __name__ == "__main__":
    unittest.main()
