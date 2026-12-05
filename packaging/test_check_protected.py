"""Check how the release probe reads mutation arguments from the TUI."""

import importlib.util
from pathlib import Path
from types import SimpleNamespace
import unittest


SPEC = importlib.util.spec_from_file_location("check_protected", Path(__file__).with_name("check-protected.py"))
protected = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(protected)


class MutationReviewTests(unittest.TestCase):
    def test_reads_wrapped_arguments_with_or_without_remembered_approval(self):
        for extra in ([], ["  Always allow this tool in this project"]):
            with self.subTest(extra=extra):
                rows = [
                    'Arguments:',
                    '{"title":"Reviewed-issue","description":"Exact  spacing",',
                    '"team":"Demo"}',
                    '› Cancel',
                    '  Send this operation once',
                    *extra,
                ]
                title = ' Review one MCP mutation '
                screen = SimpleNamespace(display=[
                    '  ┌' + title.ljust(58, '─') + '┐',
                    *('  │' + row.ljust(58) + '│' for row in rows),
                    '  └' + '─' * 58 + '┘',
                ])
                review = protected.mutation_review(screen)
                self.assertEqual(protected.reviewed_arguments(review), protected.ARGS)
