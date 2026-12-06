import runpy
import unittest
from pathlib import Path


local_links = runpy.run_path(str(Path(__file__).resolve().parents[1] / "examples/repo-link-verifier.py"))["local_links"]


class LocalLinksTest(unittest.TestCase):
    def test_ignores_inline_examples_and_keeps_real_links(self):
        markdown = "Examples use `![alt](url)` and `` `![alt](asset.png)` ``. See [`docs`](guide.md)."
        self.assertEqual(list(local_links(markdown)), [("guide.md", "guide.md")])

    def test_closing_ticks_can_cross_lines_but_not_paragraphs(self):
        markdown = "Use `![example](url)\ninline`, then [read](real.md).\n\nUnmatched ` before [read](second.md)."
        self.assertEqual(list(local_links(markdown)), [("real.md", "real.md"), ("second.md", "second.md")])

    def test_keeps_escaped_backticks_and_skips_fenced_examples(self):
        markdown = "\\`[real](target.md)\\`\n\n```md\n[example](url)\n```\n[real](another.md)"
        self.assertEqual(list(local_links(markdown)), [("target.md", "target.md"), ("another.md", "another.md")])


if __name__ == "__main__":
    unittest.main()
