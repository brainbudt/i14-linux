import stat
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
ROOTFS = ROOT / "rootfs"
ETC = ROOTFS / "overlay/etc"
INIT = ETC / "init.d/i14-zram"
CONF = ETC / "conf.d/i14-zram"


class I14ZramServiceTests(unittest.TestCase):
    def test_init_script_is_executable_and_valid_sh(self):
        mode = stat.S_IMODE(INIT.stat().st_mode)
        self.assertTrue(mode & stat.S_IXUSR, f"expected executable init script, got {oct(mode)}")
        res = subprocess.run(["sh", "-n", str(INIT)], capture_output=True, text=True)
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_defaults_to_512_mib_in_ram_zram(self):
        conf = CONF.read_text()
        script = INIT.read_text()
        self.assertIn('I14_ZRAM_SIZE_MB="512"', conf)
        self.assertIn('ZRAM_DEV="/dev/zram0"', script)
        self.assertIn("mkswap", script)
        self.assertIn("swapon", script)
        self.assertIn("swapoff", script)
        self.assertNotIn("/mnt/data", script)

    def test_registered_in_boot_runlevel_in_rootfs_builder(self):
        builder = (ROOTFS / "build-alpine-rootfs.sh").read_text()
        self.assertIn("i14-zram", builder)


if __name__ == "__main__":
    unittest.main()
