"""Tests of scripts/rolling-files.py: which files a rolling build publishes, and when it publishes nothing."""

import importlib.util
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
TOOL = HERE / "rolling-files.py"
SPEC = importlib.util.spec_from_file_location("rolling_files", TOOL)
rolling = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(rolling)

ALL = list(rolling.FILES.values())
NO_MAC_FILE = [rolling.FILES["windows"], rolling.FILES["linux"]]
STEP = {"name": "Set up job", "conclusion": "success"}
# As GitHub answered for run 51799917628 (2026-12-25): "The job was not acquired by Runner of type hosted".
NOT_ACQUIRED = {"conclusion": "cancelled", "runner_id": 0, "steps": []}


def jobs(**changed):
    """The jobs of a green run; `macos={...}` changes one leg."""
    listed = [{"name": "prepare", "conclusion": "success", "runner_id": 2, "steps": [STEP]}]
    for leg in rolling.FILES:
        listed.append({"name": f"build ({leg})", "conclusion": "success", "runner_id": 7, "steps": [STEP], **changed.get(leg, {})})
    # publish asks while it runs itself
    return listed + [{"name": "publish", "conclusion": None, "runner_id": 2, "steps": [STEP]}]


class Decide(unittest.TestCase):
    def test_all_three_files_of_a_green_run(self):
        self.assertEqual(rolling.decide(ALL, jobs()), (True, []))

    def test_a_mac_github_did_not_have_is_left_out(self):
        self.assertEqual(rolling.decide(NO_MAC_FILE, jobs(macos=NOT_ACQUIRED)), (False, []))

    def test_a_red_mac_stops_everything(self):
        for file_list in (ALL, NO_MAC_FILE):
            _, reasons = rolling.decide(file_list, jobs(macos={"conclusion": "failure"}))
            self.assertIn("build (macos) ended as failure", reasons)

    def test_a_mac_that_started_and_was_cancelled_stops_everything(self):
        # the time limit of the job ends it as cancelled as well
        for ran in ({"steps": [STEP]}, {"runner_id": 9}):
            _, reasons = rolling.decide(NO_MAC_FILE, jobs(macos={**NOT_ACQUIRED, **ran}))
            self.assertIn("build (macos) ended as cancelled", reasons)

    def test_a_mac_that_never_ran_for_another_reason_stops_everything(self):
        for ended in ("failure", "skipped", None):
            _, reasons = rolling.decide(NO_MAC_FILE, jobs(macos={**NOT_ACQUIRED, "conclusion": ended}))
            self.assertIn(f"build (macos) ended as {ended}", reasons)

    def test_a_green_mac_without_its_file_stops_everything(self):
        _, reasons = rolling.decide(NO_MAC_FILE, jobs())
        self.assertEqual(reasons, ["takt-macos-aarch64.tar.gz is missing"])

    def test_a_mac_file_without_a_mac_job_that_ran_stops_everything(self):
        _, reasons = rolling.decide(ALL, jobs(macos=NOT_ACQUIRED))
        self.assertEqual(reasons, ["build (macos) ended as cancelled"])

    def test_windows_and_linux_are_never_left_out(self):
        for leg in ("windows", "linux"):
            present = [name for name in ALL if name != rolling.FILES[leg]]
            _, reasons = rolling.decide(present, jobs(**{leg: NOT_ACQUIRED}))
            self.assertIn(f"{rolling.FILES[leg]} is missing", reasons)

    def test_a_job_that_is_not_listed_or_listed_twice_stops_everything(self):
        listed = jobs(macos=NOT_ACQUIRED)
        without = [job for job in listed if job["name"] != "build (macos)"]
        self.assertEqual(rolling.decide(NO_MAC_FILE, without)[1], ["0 jobs are called build (macos) instead of one"])
        self.assertEqual(rolling.decide(NO_MAC_FILE, listed + listed[3:4])[1], ["2 jobs are called build (macos) instead of one"])

    def test_a_file_nobody_expects_stops_everything(self):
        self.assertEqual(rolling.decide([*ALL, "extra.zip"], jobs())[1], ["unexpected file extra.zip"])


class Main(unittest.TestCase):
    def run_tool(self, present, text):
        with tempfile.TemporaryDirectory() as folder:
            root = pathlib.Path(folder)
            (root / "dist").mkdir()
            for name in present:
                (root / "dist" / name).write_bytes(b"x")
            (root / "notes.md").write_text("The words.\n", encoding="utf-8", newline="")
            ran = subprocess.run(
                [sys.executable, str(TOOL), "--dist", str(root / "dist"), "--notes", str(root / "notes.md"),
                 "--notes-out", str(root / "out.md")],
                input=text.encode("utf-8"), capture_output=True, check=False)
            out = root / "out.md"
            page = out.read_text(encoding="utf-8") if out.exists() else None
            return ran.returncode, ran.stdout.decode("utf-8").split("\n")[:-1], page

    def test_with_a_mac_the_page_keeps_its_words(self):
        self.assertEqual(self.run_tool(ALL, json.dumps({"jobs": jobs()})), (0, ["expect=3", "macos=true"], "The words.\n"))

    def test_without_a_mac_the_page_says_so_first(self):
        code, out, page = self.run_tool(NO_MAC_FILE, json.dumps({"jobs": jobs(macos=NOT_ACQUIRED)}))
        self.assertEqual((code, out), (0, ["expect=2", "macos=false"]))
        self.assertTrue(page.startswith("> **There is no macOS file in this build.**"), page)
        self.assertTrue(page.endswith("\n\nThe words.\n"), page)

    def test_a_red_mac_gives_no_number_and_no_page(self):
        text = json.dumps({"jobs": jobs(macos={"conclusion": "failure"})})
        self.assertEqual(self.run_tool(NO_MAC_FILE, text), (1, [], None))

    def test_an_answer_that_is_no_list_of_jobs_publishes_nothing(self):
        for text in ("", "{}", '{"jobs": null}', '{"jobs": ["x"]}', "<html>"):
            self.assertEqual(self.run_tool(NO_MAC_FILE, text), (2, [], None), text)


class Workflow(unittest.TestCase):
    """What rolling.yml must do for the decision above to count at all."""

    def setUp(self):
        text = (HERE.parent / ".github" / "workflows" / "rolling.yml").read_text(encoding="utf-8")
        self.publish = text[text.index("\n  publish:\n"):]

    def test_publish_runs_when_the_mac_job_was_given_up_but_not_after_a_red_leg(self):
        self.assertIn("if: ${{ !cancelled() && needs.prepare.outputs.current == 'true' && needs.build.result != 'failure' }}",
                      self.publish)

    def test_publish_takes_number_and_page_from_the_decision(self):
        for line in ("test -f dist/takt-windows-x86_64.zip", "test -f dist/takt-linux-x86_64.tar.gz",
                     "python scripts/rolling-files.py --dist dist", "expect: ${{ steps.files.outputs.expect }}",
                     "notes-file: rolling-notes.md"):
            self.assertIn(line, self.publish)


if __name__ == "__main__":
    unittest.main()
