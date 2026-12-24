import importlib.util
from pathlib import Path
import unittest


spec = importlib.util.spec_from_file_location(
    "startup_benchmark", Path(__file__).with_name("benchmark-tui-startup.py"))
benchmark = importlib.util.module_from_spec(spec)
spec.loader.exec_module(benchmark)


class PromptPaintTest(unittest.TestCase):
    def test_split_prompt_redraws_are_matched_on_screen_not_in_the_stream(self):
        screen = benchmark.Screen(watch="startup-check-prompt")
        screen.feed(b"\x1b[32;5Hs   \x1b[35;2HEnter send\x1b[32;")
        self.assertNotIn("startup-check-prompt", screen)
        screen.feed(b"6H\x1b[32;6Htartup-check-prompt\x1b[0m\x1b[32;25H")
        self.assertIn("startup-check-prompt", screen)

        screen.feed(b"\x1b[32;5H!\x1b]7501;message=not-on-screen\x1b\\")
        self.assertIn("!tartup-check-prompt", screen)
        self.assertNotIn("not-on-screen", screen)
        self.assertNotIn("startup-check-prompt", screen)
        self.assertTrue(screen.seen_watch)
