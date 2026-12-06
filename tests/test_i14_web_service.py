"""Host checks for the optional OpenRC dashboard service."""
import pathlib
import subprocess
import tempfile
import unittest

ROOTFS = pathlib.Path(__file__).resolve().parents[1] / "rootfs"
ETC = ROOTFS / "overlay/etc"
SERVICE = ETC / "init.d/i14-web"
CONFIG = ETC / "conf.d/i14-web"


class WebService(unittest.TestCase):
    def test_supervised_loopback_and_token_defaults(self):
        self.assertEqual(SERVICE.stat().st_mode & 0o777, 0o755)
        # OpenRC reads conf.d before the service, then evaluates command_args.
        script = """
            . "$1" && . "$2" || exit 1
            eval "set -- $command_args"
            printf '%s\n' "$supervisor" "$@"
        """
        for config in ("/dev/null", CONFIG):
            with self.subTest(config=config):
                result = subprocess.run(["sh", "-c", script, "sh", config, SERVICE],
                                        env={}, capture_output=True, text=True, check=True)
                self.assertEqual(result.stdout.splitlines(), [
                    "supervise-daemon", "--bind", "127.0.0.1:8080",
                    "--token-file", "/mnt/data/media/0/i14-linux/web.token",
                ])

    def test_start_requires_a_token_file(self):
        with tempfile.TemporaryDirectory() as directory:
            token = pathlib.Path(directory) / "web token"
            for contents, expected in ((None, 1), ("", 1), ("test-token\n", 0)):
                with self.subTest(contents=contents):
                    if contents is not None:
                        token.write_text(contents)
                    result = subprocess.run(
                        ["sh", "-c", 'eerror() { :; }; . "$1" && start_pre', "sh", SERVICE],
                        env={"I14_WEB_TOKEN_FILE": str(token)},
                    )
                    self.assertEqual(result.returncode, expected)

    def test_image_does_not_enable_web_at_boot(self):
        builder = (ROOTFS / "build-alpine-rootfs.sh").read_text()
        self.assertNotRegex(builder, r"for s in [^;]*\bi14-web\b[^;]*; do")
        self.assertNotRegex(builder, r"(?m)^\s*(?:ln|rc-update)\s+[^\n]*\bi14-web\b")
        self.assertFalse((ETC / "runlevels/default/i14-web").is_symlink())
