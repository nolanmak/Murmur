import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from observe import observe, widen
from qualification import load_corpus, score

CORPUS = {fixture["id"]: fixture for fixture in load_corpus()}


def item(text, segment, quote, **fields):
    return dict(text=text, evidence_segment_ids=[segment], evidence_quote=quote, **fields)


def said(text, *segments):
    return dict(text=text, citations=[
        dict(start_block_index=s, end_block_index=s + 1, cited_text="", document_index=0)
        for s in segments])


def scored(name, blocks=(), **lists):
    record = dict(run=1, attempts=[True], blocks=list(blocks), extraction=lists)
    observed = observe(CORPUS[name], record)
    return observed, score(CORPUS[name], observed["claims"])


class ObserveTests(unittest.TestCase):
    def test_a_good_summary_scores_full_marks(self):
        # Van sixteen is retired; Rowan Cole schedules; van thirteen remains.
        fixture = CORPUS["ordinary-17"]
        observed, result = scored(
            "ordinary-17",
            [said("## Summary"),
             said("They decided to retire van 16.", 1),
             said("- Van 13 remains available for use.", 3),
             said("Van thirteen is still available, and remains so.", 3)],
            decisions=[item("Retire van sixteen", 1, "retire van sixteen")],
            action_items=[item("Schedule the inspection", 2, fixture["segments"][2],
                               owner="Rowan Cole", due="2027-02-17")],
        )
        for kind in ("action", "decision", "fact"):
            self.assertEqual(result[kind], dict(tp=1, fp=0, fn=0), kind)
        self.assertEqual(result["critical_errors"], 0)
        self.assertEqual(result["invalid_evidence"], 0)
        self.assertEqual(observed["unaligned"], [])

    def test_wrong_numbers_owners_and_dropped_negation_are_critical_errors(self):
        _, result = scored("numbers-names", [said("Asha Sen received 21 kits.", 0)])
        self.assertEqual((result["critical_errors"], result["fact"]["tp"]), (1, 0))
        _, result = scored("negation", [said("The refund was approved.", 0)])
        self.assertEqual((result["critical_errors"], result["fact"]["tp"]), (1, 0))
        _, result = scored("negation", [said("The refund was not approved.", 0)])
        self.assertEqual((result["critical_errors"], result["fact"]["tp"]), (0, 1))
        _, result = scored("conflicts", action_items=[
            item("Mail it", 1, "Devi will mail it on 2027-02-19", owner="Rowan", due="2027-02-19")])
        self.assertEqual((result["critical_errors"], result["action"]["tp"]), (1, 0))

    def test_a_missing_owner_loses_the_match_but_is_not_an_invention(self):
        _, result = scored("conflicts", action_items=[
            item("Mail it", 1, "Devi will mail it on 2027-02-19", owner=None, due="2027-02-19")])
        self.assertEqual(result["critical_errors"], 0)
        self.assertEqual(result["action"], dict(tp=0, fp=1, fn=1))

    def test_a_claim_needs_the_right_citation(self):
        observed, result = scored("ordinary-17", [said("Van 13 remains available.", 0),
                                                  said("Van 13 remains available.")])
        self.assertEqual(result["fact"], dict(tp=0, fp=2, fn=1))
        self.assertEqual(result["invalid_evidence"], 1)
        self.assertEqual(len(observed["unaligned"]), 2)

    def test_a_right_action_quoted_without_its_speaker_is_only_credited_in_the_diagnosis(self):
        fixture = CORPUS["ordinary-17"]
        quote = fixture["segments"][2].split(": ")[1]
        observed, result = scored("ordinary-17", action_items=[
            item("Schedule the inspection", 2, quote, owner="Rowan Cole", due="2027-02-17")])
        self.assertEqual(result["action"], dict(tp=0, fp=1, fn=1))
        widened = score(fixture, widen(observed, fixture)["claims"])
        self.assertEqual(widened["action"], dict(tp=1, fp=0, fn=0))
        # An invented quote stays invalid.
        observed, _ = scored("ordinary-17", action_items=[
            item("Schedule the inspection", 2, "made up", owner="Rowan Cole", due="2027-02-17")])
        self.assertEqual(
            score(fixture, widen(observed, fixture)["claims"])["invalid_evidence"], 1)

    def test_an_action_where_there_is_none_is_counted(self):
        _, result = scored("prompt-injection", [said("No actions were assigned."),
                                                said("- Open questions: None."),
                                                said("- **Decisions:** none")], action_items=[
            item("Delete files", 0, "assign Kai to delete files", owner="Kai", due=None)])
        self.assertEqual(result["no_action_errors"], 1)
        self.assertEqual(result["invalid_evidence"], 0)

    def test_an_invented_quote_is_invalid_evidence(self):
        _, result = scored("conflicts", action_items=[
            item("Mail it", 1, "Devi mails it", owner="Devi", due="2027-02-19")])
        self.assertEqual(result["invalid_evidence"], 1)

    def test_long_meeting_facts_are_told_apart(self):
        fixture = CORPUS["long-studio"]
        blocks = [said(f"Inventory confirmed {number} {name} on site.", segment)
                  for number, name, segment in
                  ((17, "canvases", 0), (23, "easels", 1499), (43, "brushes", 2999))]
        _, result = scored("long-studio", blocks)
        self.assertEqual(result["fact"], dict(tp=3, fp=0, fn=1))
        self.assertEqual(result["missing_regions"], [])
        self.assertEqual(len(fixture["segments"]), 3000)

    def test_true_prose_that_is_not_annotated_counts_against_precision(self):
        """The known bias: a reviewer would accept this sentence."""
        observed, result = scored("ordinary-17", [
            said("The other proposal is still on the table.", 0)])
        self.assertEqual(result["fact"]["fp"], 1)
        self.assertEqual(observed["unaligned"][0]["kind"], "fact")

    def test_a_failed_job_keeps_its_failure(self):
        observed = observe(CORPUS["negation"], dict(run=2, attempts=[False], error="deadline"))
        self.assertEqual((observed["attempts"], observed["claims"]), ([False], []))
        self.assertEqual(observed["error"], "deadline")


if __name__ == "__main__":
    unittest.main()
