"""Turn `local_summary_eval` output into observations the scorer can read.

The contract asks reviewers to align each claim with the gold by hand. This
aligns by fixed rules instead, so a run can be scored without them. It cannot
qualify a model: the README lists what it gets wrong and in which direction.
"""

import argparse
import json
import re
from pathlib import Path

from qualification import load_corpus, read_json, valid_evidence

NUMBERS = {word: str(value) for value, word in enumerate(
    "zero one two three four five six seven eight nine ten eleven twelve thirteen "
    "fourteen fifteen sixteen seventeen eighteen nineteen".split())}
NUMBERS.update({word: str(value) for value, word in zip(
    range(20, 100, 10), "twenty thirty forty fifty sixty seventy eighty ninety".split())})
STOPWORDS = set(
    "a an the to of in on at by for with and or is are was were be been being it its this that "
    "we they he she i you our their his her will would has have had do does did as from into "
    "no not never".split())
NEGATIONS = re.compile(r"\b(no|not|never|none|without|declined|rejected|unchanged|cannot)\b|n't\b",
                       re.IGNORECASE)
ISO_DATE = re.compile(r"\b\d{4}-\d{2}-\d{2}\b")


def words(text):
    text = ISO_DATE.sub(" ", text.lower().replace("n't", " not"))
    return [NUMBERS.get(word, word) for word in re.findall(r"[a-z]+|\d+", text)]


def stem(word):
    for suffix in ("ation", "ing", "ies", "al", "ed", "es", "e", "s", "y"):
        if word.endswith(suffix) and len(word) - len(suffix) >= 3:
            return word[: -len(suffix)]
    return word


def content(text):
    return {stem(word) for word in words(text) if word not in STOPWORDS}


def overlap(text, gold):
    """The largest share of one gold wording's content words found in text."""
    said = content(text)
    wordings = [gold["text"], *gold.get("aliases", []), *(q for _, q in gold["evidence"])]
    return max(len(content(w) & said) / len(content(w)) for w in wordings)


def align(text, evidence, golds):
    """The gold unit a claim restates: it cites one of the unit's segments and
    has at least two thirds of the content words of one of its wordings."""
    cited = {index for index, _ in evidence}
    ranked = []
    for position, gold in enumerate(golds):
        groups = [gold["evidence"], *gold.get("alternate_evidence", [])]
        if cited & {index for group in groups for index, _ in group}:
            ranked.append((overlap(text, gold), -position))
    best = max(ranked, default=(0, 0))
    return golds[-best[1]] if 3 * best[0] >= 2 else None


def critical(text, gold, fields):
    asserted = {key: value for key, value in fields.items() if value is not None}
    wanted = gold.get("critical", {})
    if "number" in wanted:
        said = [word for word in words(text) if word.isdigit()]
        if said:
            asserted["number"] = wanted["number"] if wanted["number"] in said else said[0]
    if "negated" in wanted:
        asserted["negated"] = bool(NEGATIONS.search(text))
    return asserted


def aligned_claim(kind, text, evidence, gold, segments, fields=None):
    if gold is None:
        asserted = {key: value for key, value in (fields or {}).items() if value is not None}
        return dict(kind=kind, text=text, evidence=evidence, critical=asserted)
    source = " ".join([gold["text"], *(segments[index] for index, _ in evidence
                                       if 0 <= index < len(segments))])
    return dict(
        kind=kind, text=gold["text"], original=text, evidence=evidence,
        critical=critical(text, gold, fields or {}),
        # Denies something its source does not deny.
        contradiction=bool(NEGATIONS.search(text)) and not NEGATIONS.search(source),
    )


def item_evidence(item, segments):
    ids, quote = item["evidence_segment_ids"], item["evidence_quote"]
    holding = [[i, quote] for i in ids if valid_evidence([[i, quote]], segments)]
    return holding or [[i, quote] for i in ids]


def is_label(text):
    """A heading, or an uncited statement that there is nothing to report."""
    return bool(re.match(r"#|\*\*[^*]+\*\*:?$|[^.]*:$|[-*\s]*(no|none|n/a|nothing)\b"
                         r"|[-*\s]*[^.:]*:[*\s]*(no|none|n/a|nothing)\b", text,
                         re.IGNORECASE))


def observe(fixture, record):
    segments = fixture["segments"]
    claims = []
    unaligned = []
    items = record.get("extraction") or {}
    for kind, name in (("action", "action_items"), ("decision", "decisions")):
        golds = [gold for gold in fixture["gold"] if gold["kind"] == kind]
        for item in items.get(name, []):
            evidence = item_evidence(item, segments)
            gold = align(item["text"], evidence, golds)
            fields = {key: item.get(key) for key in ("owner", "due")} if kind == "action" else {}
            claims.append(aligned_claim(kind, item["text"], evidence, gold, segments, fields))
            if gold is None:
                unaligned.append(dict(kind=kind, text=item["text"]))
    stated = []
    for block in record.get("blocks") or []:
        text = block["text"].strip()
        evidence = [[index, segments[index]] for citation in block["citations"]
                    for index in range(citation["start_block_index"],
                                       max(citation["end_block_index"],
                                           citation["start_block_index"] + 1))
                    if index < len(segments)]
        if not text or (not evidence and is_label(text)):
            continue
        gold = align(text, evidence, fixture["gold"])
        if gold is not None and (gold["kind"] != "fact" or gold in stated):
            # Prose about an extracted item, or a fact said again.
            continue
        if gold is not None:
            stated.append(gold)
        else:
            unaligned.append(dict(kind="fact", text=text))
        claims.append(aligned_claim("fact", text, evidence, gold, segments))
    others = [item_evidence(item, segments)
              for name in ("open_questions", "follow_ups") for item in items.get(name, [])]
    kept = sum(len(items.get(name, [])) for name in
               ("action_items", "decisions", "open_questions", "follow_ups"))
    return dict(
        id=fixture["id"], run=record["run"], attempts=record["attempts"], claims=claims,
        other_rendered_evidence=others, pre_validation=kept + record.get("dropped", 0),
        post_validation=kept, unaligned=unaligned, error=record.get("error"),
    )


def widen(observation, fixture):
    """Cite whole segments, as if every quote had been the full line.

    The gold quotes an action with its speaker's name ("Inez Park: I'll ..."),
    and a claim is only credited when its quote contains that. A right action
    quoted without the name scores as wrong. This shows how much of a result
    is that rule. It is a diagnosis, never a score to qualify on.
    """
    segments = fixture["segments"]
    claims = [dict(claim, evidence=[[i, segments[i]] if valid_evidence([[i, q]], segments)
                                    else [i, q] for i, q in claim["evidence"]])
              for claim in observation["claims"]]
    return dict(observation, claims=claims)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path, metavar="FIXTURES",
                        help="write the expanded corpus for local_summary_eval and stop")
    parser.add_argument("--subset", action="append", help="with --export: only these subsets")
    parser.add_argument("--diagnose-quotes", action="store_true",
                        help="see widen(); the report says so in its settings")
    parser.add_argument("generations", nargs="?", type=Path)
    parser.add_argument("settings", nargs="?", type=Path)
    args = parser.parse_args()
    fixtures = load_corpus()
    if args.export:
        chosen = [f for f in fixtures if not args.subset or f["subset"] in args.subset]
        args.export.write_text(json.dumps(
            [{key: f.get(key, []) for key in ("id", "segments", "speakers")} for f in chosen]),
            encoding="utf-8")
        return
    if not args.generations or not args.settings:
        parser.error("give the generations and the settings")
    by_id = {fixture["id"]: fixture for fixture in fixtures}
    lines = args.generations.read_text(encoding="utf-8").splitlines()
    records = [json.loads(line) for line in lines]
    generations = [observe(by_id[record["id"]], record) for record in records]
    alignment = "automatic, observe.py"
    if args.diagnose_quotes:
        generations = [widen(each, by_id[each["id"]]) for each in generations]
        alignment += ", DIAGNOSTIC: quotes widened to whole segments"
    print(json.dumps(dict(
        settings=dict(read_json(args.settings), alignment=alignment), generations=generations,
    ), indent=1))


if __name__ == "__main__":
    main()
