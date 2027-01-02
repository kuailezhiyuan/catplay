"""Exercise actual USB shell supervision with fake local processes and attributes."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
USB_LIBRARY = ROOT / "yocto/meta-p2l/recipes-bsp/p2l-runtime/files/usb.sh"

class UsbLifecycleTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="p2l-usb-test-")
        self.root = Path(self.temp.name)
        (self.root / "ffs").mkdir()
        (self.root / "UDC").touch()
        manager = self.root / "manager"
        manager.write_text('#!/bin/sh\nset -eu\nprintf "%s\\n" "$P2L_UDC" > UDC\nexec sleep 30\n')
        manager.chmod(0o755)

    def tearDown(self):
        self.temp.cleanup()

    def daemon(self, body):
        path = self.root / "adbd"
        path.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
        path.chmod(0o755)
        return path

    def shell(self, body, timeout=8):
        return subprocess.run(
            ["/bin/sh", "-c", '. "$1"; cd "$2"; ADBD_PID=; MANAGER_PID=; ' + body, "usb-test", str(USB_LIBRARY), str(self.root)],
            text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout,
        )

    def test_binds_only_after_both_endpoint_descriptors_and_unbinds_after_exit(self):
        self.daemon("""
touch ffs/ep1
sleep 1
if [ -s UDC ]; then echo premature-bind >&2; exit 33; fi
touch ffs/ep2
i=0
while [ ! -s UDC ] && [ "$i" -lt 30 ]; do sleep 0.1; i=$((i+1)); done
cp UDC bound-controller
exit 7
""")
        result = self.shell('usb_adb_session UDC ffs musb-test 5 ./adbd ./manager true')
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertNotIn("premature-bind", result.stderr)
        self.assertEqual((self.root / "bound-controller").read_text(), "musb-test\n")
        self.assertEqual((self.root / "UDC").read_text(), "\n")
        self.assertIn("exited (status 7)", result.stderr)

    def iphone_boot(self, probe):
        for path in ("sys/class/udc/musb-test", "sys/kernel/config/usb_gadget", "run/p2l", "sys/class/iphone/probe"):
            (self.root / path).mkdir(parents=True)
        (self.root / "run/p2l/iphone-mode").touch()
        (self.root / "board.conf").touch()
        for name, body in {
            "p2l-iphone-probe": 'echo "$1" > selected-udc\n' + probe,
            "p2l-boot-ready": "cat sys/class/iphone/probe/status > ready",
            "usleep": "sleep 0.05",
        }.items():
            script = self.root / name
            script.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
            script.chmod(0o755)
        script = USB_LIBRARY.with_name("p2l-adb").read_text()
        script = script.replace("/usr/lib/p2l/usb.sh", str(USB_LIBRARY)).replace("/etc/p2l/board.conf", "./board.conf")
        script = script.replace("export PATH=/usr/sbin:/usr/bin:/sbin:/bin", "export PATH=$PWD:/usr/bin:/bin")
        script = script.replace("/usr/sbin/", "./").replace("/sys/", "./sys/").replace("/run/p2l/", "./run/p2l/")
        script = script.replace("while :; do sleep 3600; done", "exit 0")
        return subprocess.run(["/bin/sh", "-c", script], cwd=self.root, text=True, capture_output=True, timeout=5)

    def test_iphone_boot_waits_for_bind_and_never_creates_aoa(self):
        result = self.iphone_boot("""
echo initial > sys/class/iphone/probe/status
sleep 0.2
echo bind > sys/class/iphone/probe/status
while [ ! -e ready ]; do sleep 0.05; done
exit 17
""")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("probe exited (17)", result.stderr)
        self.assertEqual((self.root / "selected-udc").read_text(), "musb-test\n")
        self.assertEqual((self.root / "ready").read_text(), "bind\n")
        self.assertFalse((self.root / "sys/kernel/config/usb_gadget/p2l").exists())

    def test_unbound_iphone_probe_recovers_acm_without_aoa(self):
        result = self.iphone_boot("echo initial > sys/class/iphone/probe/status\nexit 23")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("failed to bind (23)", result.stderr)
        self.assertIn("ACM-only USB recovery bound", result.stderr)
        functions = self.root / "sys/kernel/config/usb_gadget/p2l/functions"
        self.assertEqual([p.name for p in functions.iterdir()], ["acm.usb0"])
        self.assertTrue((self.root / "ready").exists())
        self.assertFalse((self.root / "run/p2l/iphone-probe.pid").exists())

    def test_carlinkit_otalib_shim_usboot_and_gadget_override(self):
        shim_src = ROOT / "tools/p2l-usb-probe/carlinkit-otalib"
        (self.root / "run/p2l").mkdir(parents=True)
        reboot = self.root / "p2l-reboot-fel"
        reboot.write_text('#!/bin/sh\nset -eu\necho fel-called > fel\n')
        reboot.chmod(0o755)
        shim = self.root / "carlinkit_otalib"
        shim.write_text(
            shim_src.read_text()
            .replace("/usr/sbin/p2l-reboot-fel", str(reboot))
            .replace("/run/p2l", str(self.root / "run/p2l"))
        )
        shim.chmod(0o755)

        bad = subprocess.run([str(shim), "invalid"], cwd=self.root, text=True, capture_output=True, timeout=5)
        self.assertEqual(bad.returncode, 2)

        fel = subprocess.run([str(shim), "usboot"], cwd=self.root, text=True, capture_output=True, timeout=5)
        self.assertEqual(fel.returncode, 0, fel.stderr)
        self.assertEqual((self.root / "fel").read_text(), "fel-called\n")

        probe = subprocess.Popen(
            ["/bin/sh", "-c", "trap 'echo term > stopped; exit 0' TERM; while :; do sleep 0.05; done"],
            cwd=self.root,
        )
        try:
            (self.root / "run/p2l/iphone-probe.pid").write_text(f"{probe.pid}\n")
            gadget = subprocess.run([str(shim), "gadget"], cwd=self.root, text=True, capture_output=True, timeout=5)
            self.assertEqual(gadget.returncode, 0, gadget.stderr)
            self.assertTrue((self.root / "run/p2l/usb-dev-override").exists())
            self.assertEqual(probe.wait(timeout=3), 0)
            self.assertEqual((self.root / "stopped").read_text(), "term\n")
        finally:
            if probe.poll() is None:
                probe.kill()
                probe.wait()

    def test_iphone_boot_with_usb_dev_override_skips_probe_and_restarts_into_adb_acm(self):
        for path in ("sys/class/udc/musb-test", "sys/kernel/config/usb_gadget", "run/p2l", "sys/class/iphone/probe"):
            (self.root / path).mkdir(parents=True)
        (self.root / "run/p2l/iphone-mode").touch()
        (self.root / "run/p2l/usb-dev-override").touch()
        (self.root / "board.conf").write_text("P2L_BOARD=ly2872\n")
        probe = self.root / "p2l-iphone-probe"
        probe.write_text('#!/bin/sh\necho ran > probe-ran\nexit 9\n')
        probe.chmod(0o755)
        device = self.root / "p2l-device"
        device.write_text('#!/bin/sh\necho SERIAL\n')
        device.chmod(0o755)
        adbd = self.root / "adbd"
        adbd.write_text('#!/bin/sh\ntouch /dev/null\nexit 0\n')
        adbd.chmod(0o755)
        script = USB_LIBRARY.with_name("p2l-adb").read_text()
        self.assertIn(
            'if usb_adb_session "$G/UDC" "$FFS" "$UDC" 10 /usr/bin/adbd /usr/sbin/usb-manager /usr/sbin/p2l-boot-ready; then',
            script,
        )
        script = script.replace("/usr/lib/p2l/usb.sh", str(USB_LIBRARY)).replace("/etc/p2l/board.conf", "./board.conf")
        script = script.replace("export PATH=/usr/sbin:/usr/bin:/sbin:/bin", "export PATH=$PWD:/usr/bin:/bin")
        script = script.replace(
            'if usb_adb_session "$G/UDC" "$FFS" "$UDC" 10 /usr/bin/adbd /usr/sbin/usb-manager /usr/sbin/p2l-boot-ready; then',
            'echo adb-session > started; exit 0; if true; then',
        )
        script = script.replace("/usr/sbin/", "./").replace("/sys/", "./sys/").replace("/run/p2l/", "./run/p2l/")
        script = script.replace("/dev/usb-ffs/adb", "./ffs")
        script = script.replace('mountpoint -q "$FFS"', "true")
        script = script.replace("while :; do sleep 3600; done", "exit 0")
        result = subprocess.run(["/bin/sh", "-c", script], cwd=self.root, text=True, capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.root / "probe-ran").exists())
        self.assertTrue((self.root / "started").exists(), f"stdout={result.stdout!r} stderr={result.stderr!r}")
        self.assertTrue((self.root / "sys/kernel/config/usb_gadget/p2l/configs/c.1/acm.usb0").is_symlink())
        self.assertTrue((self.root / "sys/kernel/config/usb_gadget/p2l/configs/c.1/ffs.adb").is_symlink())
        self.assertTrue((self.root / "run/p2l/usb-dev-override").exists())

    def test_unbound_iphone_probe_with_override_restarts_instead_of_acm_only(self):
        result = self.iphone_boot(
            "echo initial > sys/class/iphone/probe/status\n"
            "touch run/p2l/usb-dev-override\n"
            "exit 0"
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("USB dev override requested", result.stderr)
        self.assertFalse((self.root / "run/p2l/iphone-probe.pid").exists())
        self.assertFalse((self.root / "sys/kernel/config/usb_gadget/p2l").exists())

    def test_timeout_stops_daemon_without_binding(self):
        self.daemon("exec sleep 30")
        result = self.shell('usb_adb_session UDC ffs musb-test 1 ./adbd ./manager true')
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual((self.root / "UDC").read_text(), "")
        self.assertIn("not ready after 1s", result.stderr)
        self.assertIn("reaped (status", result.stderr)

    def test_early_adbd_exit_has_context_and_acm_recovery_keeps_console_link(self):
        self.daemon("exit 17")
        gadget = self.root / "gadget"
        config = gadget / "configs/c.1"
        config.mkdir(parents=True)
        (gadget / "functions/acm.usb0").mkdir(parents=True)
        (gadget / "UDC").touch()
        (config / "ffs.adb").symlink_to("ffs")
        (config / "acm.usb0").symlink_to("acm")
        (config / "accessory.gs2").symlink_to("accessory")
        result = self.shell('if usb_adb_session UDC ffs musb-test 2 ./adbd ./manager true; then exit 99; fi; usb_acm_recovery "$PWD/gadget" musb-test')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("exited before FunctionFS", result.stderr)
        self.assertIn("status 17", result.stderr)
        self.assertFalse((config / "ffs.adb").is_symlink())
        self.assertTrue((config / "acm.usb0").is_symlink())
        self.assertFalse((config / "accessory.gs2").is_symlink())
        self.assertEqual((gadget / "UDC").read_text(), "musb-test\n")
        self.assertEqual((gadget / "idVendor").read_text(), "0x1d6b\n")
        self.assertIn("ACM-only USB recovery bound", result.stderr)

    def test_manager_exit_stops_adbd_and_recovers_acm_without_application(self):
        self.daemon("touch ffs/ep1 ffs/ep2; exec sleep 30")
        (self.root / "manager").write_text('#!/bin/sh\nset -eu\nprintf "%s\\n" "$P2L_UDC" > UDC\nsleep 2\nexit 23\n')
        gadget = self.root / "gadget"
        (gadget / "configs/c.1").mkdir(parents=True)
        (gadget / "functions/acm.usb0").mkdir(parents=True)
        (gadget / "UDC").touch()
        result = self.shell('if usb_adb_session UDC ffs musb-test 4 ./adbd ./manager true; then exit 99; fi; usb_acm_recovery "$PWD/gadget" musb-test')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("manager exited while adbd was running", result.stderr)
        self.assertIn("reaped (status 23)", result.stderr)
        self.assertIn("ACM-only USB recovery bound", result.stderr)

    def test_no_controller_reports_bounded_failure(self):
        (self.root / "controllers").mkdir()
        result = self.shell("usb_find_udc controllers 1")
        self.assertEqual(result.returncode, 1)
        self.assertIn("no USB device controller", result.stderr)

    def test_binding_failure_stops_adbd_with_context(self):
        (self.root / "bad-UDC").mkdir()
        self.daemon("touch ffs/ep1 ffs/ep2; exec sleep 30")
        (self.root / "manager").write_text('#!/bin/sh\nexit 19\n')
        result = self.shell('usb_adb_session bad-UDC ffs musb-test 3 ./adbd ./manager true')
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("failed to bind gadget", result.stderr)
        self.assertIn("reaped (status", result.stderr)



if __name__ == "__main__":
    unittest.main()
