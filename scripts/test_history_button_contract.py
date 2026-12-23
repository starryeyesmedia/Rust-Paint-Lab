"""Regression tests for the alpha-workflow-smoke history button marker contract."""

import ast
from pathlib import Path
import unittest


SMOKE_SCRIPT = Path(__file__).with_name("alpha-workflow-smoke.py")


class HistoryButtonContractTests(unittest.TestCase):
    def test_smoke_script_compiles_cleanly(self):
        source = SMOKE_SCRIPT.read_text(encoding="utf-8")
        ast.parse(source, filename=str(SMOKE_SCRIPT))

    def test_click_scaled_rect_never_receives_raw_six_field_history_button_state(self):
        """Ensure every history_button_state() result passed to click_scaled_rect is sliced to 5 fields."""
        source = SMOKE_SCRIPT.read_text(encoding="utf-8")
        tree = ast.parse(source, filename=str(SMOKE_SCRIPT))

        history_vars = set()
        for node in ast.walk(tree):
            if isinstance(node, ast.Assign):
                if any(
                    isinstance(sub, ast.Call)
                    and isinstance(sub.func, ast.Name)
                    and sub.func.id == "history_button_state"
                    for sub in ast.walk(node.value)
                ):
                    for target in node.targets:
                        if isinstance(target, ast.Name):
                            history_vars.add(target.id)

        self.assertIn("undo_button", history_vars)
        self.assertIn("redo_button", history_vars)

        for node in ast.walk(tree):
            if (
                isinstance(node, ast.Call)
                and isinstance(node.func, ast.Name)
                and node.func.id == "click_scaled_rect"
                and node.args
            ):
                arg = node.args[0]
                # Reject direct click_scaled_rect(wait(lambda: history_button_state(...)))
                has_direct_call = any(
                    isinstance(sub, ast.Call)
                    and isinstance(sub.func, ast.Name)
                    and sub.func.id == "history_button_state"
                    for sub in ast.walk(arg)
                )
                self.assertFalse(
                    has_direct_call,
                    f"Line {node.lineno}: click_scaled_rect called directly with 6-field history_button_state()",
                )
                # Reject unsliced click_scaled_rect(undo_button) / click_scaled_rect(redo_button)
                if isinstance(arg, ast.Name):
                    self.assertNotIn(
                        arg.id,
                        history_vars,
                        f"Line {node.lineno}: click_scaled_rect called with unsliced 6-field variable '{arg.id}'",
                    )


if __name__ == "__main__":
    unittest.main()
