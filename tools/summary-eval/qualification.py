"""Offline scoring of adjudicated local-summary observations."""

import argparse
import hashlib
import json
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent
KINDS = ("action", "decision", "fact")
GIB = 2**30


def read_json(path):
    return json.loads(Path(path).read_text(encoding="utf-8"))


def load_corpus():
    fixtures = read_json(ROOT / "corpus-v1.json")
    for fixture in fixtures:
        if fixture["subset"] != "long":
            continue
        # Each segment contains exactly 20 whitespace tokens. The markers
        # replace whole segments, keeping their token positions stable.
        segments = [
            (f"Room check {index} was routine and the attendees continued reviewing "
             "the same materials without recording any new inventory updates today.")
            for index in range(3000)
        ]
        for index, text in fixture.pop("markers"):
            segments[index] = text
        fixture["segments"] = segments
    return fixtures


def valid_evidence(pairs, segments):
    if not isinstance(pairs, (list, tuple)) or not pairs:
        return False
    for pair in pairs:
        if not isinstance(pair, (list, tuple)) or len(pair) != 2:
            return False
        index, quote = pair
        if type(index) is not int or not 0 <= index < len(segments):
            return False
        if not isinstance(quote, str) or not quote.strip() or quote not in segments[index]:
            return False
    return True


def supports(claim, gold):
    return any(
        all(any(index == gold_index and quote in rendered
                for index, rendered in claim["evidence"])
            for gold_index, quote in group)
        for group in [gold["evidence"], *gold.get("alternate_evidence", [])]
    )


def score(fixture, claims):
    gold = fixture["gold"]
    matched = set()
    counts = {kind: dict(tp=0, fp=0, fn=0) for kind in KINDS}
    invalid_evidence = critical_errors = contradictions = 0
    for claim in claims:
        kind = claim["kind"]
        evidence_ok = valid_evidence(claim.get("evidence"), fixture["segments"])
        invalid_evidence += not evidence_ok
        peers = [
            i for i, item in enumerate(gold)
            if item["kind"] == kind and claim["text"] in [item["text"], *item.get("aliases", [])]
        ]
        fields = claim.get("critical", {})
        exact = [i for i in peers if fields == gold[i].get("critical", {})]
        # Missing critical fields invalidate the match. Only asserted fields
        # can be invented or contradicted.
        if fields and not any(
            all(gold[i].get("critical", {}).get(key) == value
                and key in gold[i].get("critical", {}) for key, value in fields.items())
            for i in peers
        ):
            critical_errors += 1
        conflicting_field = any(
            key in fields and fields[key] != value
            for i in peers for key, value in gold[i].get("critical", {}).items()
        )
        contradiction = claim.get("contradiction", False) or (
            not exact and conflicting_field
        )
        contradictions += bool(contradiction)
        partner = next(
            (i for i in exact if i not in matched
             and evidence_ok and supports(claim, gold[i])
             and not claim.get("contradiction", False)),
            None,
        )
        if partner is None:
            counts[kind]["fp"] += 1
        else:
            matched.add(partner)
            counts[kind]["tp"] += 1
    for i, item in enumerate(gold):
        if i not in matched:
            counts[item["kind"]]["fn"] += 1
    regions = {item["region"] for item in gold if "region" in item}
    covered = {gold[i]["region"] for i in matched if "region" in gold[i]}
    return dict(
        **counts, invalid_evidence=invalid_evidence, critical_errors=critical_errors,
        contradictions=contradictions, missing_regions=sorted(regions - covered),
        no_action_errors=sum(c["kind"] == "action" for c in claims)
        if not any(g["kind"] == "action" for g in gold) else 0,
    )


def meets_thresholds(metrics):
    tp, fp, fn = (metrics[key] for key in ("tp", "fp", "fn"))
    return 100 * tp >= 95 * (tp + fp) and 100 * tp >= 85 * (tp + fn)


def rates(tp, fp, fn):
    return dict(tp=tp, fp=fp, fn=fn,
                precision=tp / (tp + fp) if tp + fp else 1.0,
                recall=tp / (tp + fn) if tp + fn else 1.0)


def aggregate(rows):
    return {
        kind: rates(**{key: sum(row[kind][key] for row in rows)
                       for key in ("tp", "fp", "fn")})
        for kind in KINDS
    }


def qualify(fixtures, trials, retry_limit=1):
    expected = {(fixture["id"], run) for fixture in fixtures for run in range(1, 4)}
    observed = {}
    for trial in trials:
        key = trial["id"], trial["run"]
        if key not in expected or key in observed:
            raise ValueError(f"unexpected or duplicate generation {key}")
        observed[key] = trial
    runs = []
    meetings = []
    for run in range(1, 4):
        rows = []
        for fixture in fixtures:
            trial = observed.get((fixture["id"], run))
            if trial is None:
                continue
            attempts = trial["attempts"]
            valid = (0 < len(attempts) <= retry_limit + 1
                     and attempts == [False] * (len(attempts) - 1) + [True]
                     and all(type(value) is bool for value in attempts))
            row = score(fixture, trial["claims"] if valid else [])
            # Also check evidence rendered outside the aligned evaluation units.
            row["invalid_evidence"] += sum(
                not valid_evidence(evidence, fixture["segments"])
                for evidence in trial.get("other_rendered_evidence", [])
            )
            rows.append(dict(
                row, id=fixture["id"], run=run, subset=fixture["subset"], schema_valid=valid,
                attempts=attempts,
                pre_validation=trial.get("pre_validation"),
                post_validation=trial.get("post_validation"),
            ))
        counts = aggregate(rows)
        runs.append(dict(
            counts, run=run, schema_failures=sum(not row["schema_valid"] for row in rows),
            **{key: sum(row[key] for row in rows) for key in
               ("critical_errors", "contradictions", "invalid_evidence", "no_action_errors")},
            missing_regions={row["id"]: row["missing_regions"] for row in rows if row["missing_regions"]},
            subsets={subset: aggregate([row for row in rows if row["subset"] == subset])
                     for subset in sorted({row["subset"] for row in rows})},
        ))
        meetings.extend(rows)
    failed = any(
        any(run[key] for key in ("schema_failures", "critical_errors", "invalid_evidence",
                                 "no_action_errors", "missing_regions"))
        or not all(meets_thresholds(run[kind]) for kind in KINDS)
        for run in runs
    )
    missing = sorted(expected - observed.keys())
    status = "UNVERIFIED" if missing or not expected else "FAIL" if failed else "PASS"
    return dict(status=status, missing=missing, aggregate=aggregate(meetings),
                runs=runs, meetings=meetings)


def nearest_rank(values):
    ordered = sorted(values)
    if not ordered:
        raise ValueError("nearest rank requires at least one trial")
    return ordered[(95 * len(ordered) + 99) // 100 - 1]


def swap_delta(counters):
    start, end = counters
    if start < 0 or end < start:
        raise ValueError("swap-out counters must be cumulative and monotonic")
    return end - start


def private_total(snapshot):
    seen = set()
    total = 0
    for process in snapshot:
        pid, private = process["pid"], process["private_bytes"]
        if type(pid) is not int or pid <= 0 or pid in seen:
            raise ValueError("expected distinct positive PIDs in the owned process tree")
        if type(private) is not int or private < 0:
            raise ValueError("expected nonnegative private bytes")
        seen.add(pid)
        total += private
    return total


def private_peak(baseline, samples):
    if not samples:
        raise ValueError("at least one private-footprint sample is required")
    return max(0, max(map(private_total, samples)) - private_total(baseline))


def private_footprint(observation):
    if "private_samples" in observation:
        return private_peak(observation["private_baseline"], observation["private_samples"])
    return observation["private_bytes"]


def within_reference_limits(limits, ram_bytes):
    references = read_json(ROOT / "manifest-v1.json")["hardware"]["reference_limits"]
    reference = next(
        (envelope for gib, envelope in references.items() if int(gib) * GIB == ram_bytes),
        None,
    )
    if reference is None:
        return True
    return (
        limits["private_bytes"] <= reference["private_bytes"]
        and limits["cold_load_ms"] <= reference["cold_load_ms"]
        and all(limits["warm_ms"][minutes] <= deadline
                for minutes, deadline in reference["warm_ms"].items())
    )


def profile(limits, trials, traces, *, ram_bytes):
    bins = defaultdict(list)
    errors = []
    missing = []
    if not within_reference_limits(limits, ram_bytes):
        errors.append("declared limits exceed the low-memory reference envelope")
    for i, trial in enumerate(trials):
        if trial["minutes"] not in (10, 60) or type(trial["resident"]) is not bool:
            raise ValueError("trial requires a 10- or 60-minute class and known residency")
        bins[trial["minutes"], trial["resident"]].append(trial["elapsed_ms"])
        if (trial["ok"] is not True
                or not 0 <= trial["elapsed_ms"] <= limits["completion_ms"]
                or not 0 <= private_footprint(trial) <= limits["private_bytes"]
                or (not trial["resident"]
                    and not 0 <= trial["load_ms"] <= min(limits["cold_load_ms"], trial["elapsed_ms"]))):
            errors.append(f"trial {i}")
    timing = {}
    for minutes in (10, 60):
        warm, cold = bins[minutes, True], bins[minutes, False]
        if len(warm) < 20 or len(cold) < 5:
            missing.append(f"{minutes}-minute trial coverage")
        p95 = nearest_rank(warm) if warm else None
        timing[str(minutes)] = dict(warm_p95_ms=p95, warm_worst_ms=max(warm, default=None),
                                    cold_worst_ms=max(cold, default=None))
        if p95 is not None and p95 > limits["warm_ms"][str(minutes)]:
            errors.append(f"{minutes}-minute warm p95")
    backgrounds = {0, max(GIB, (ram_bytes + 19) // 20)}
    seen = set()
    for trace in traces:
        background = trace["background_bytes"]
        if background not in backgrounds:
            raise ValueError("unexpected sustained workload background")
        if trace["seconds"] == trace["baseline_seconds"] and trace["seconds"] >= 1800:
            seen.add(background)
        if (swap_delta(trace["swap"]) > swap_delta(trace["baseline_swap"])
                or not 0 <= trace["pressure_seconds"] <= 5
                or not 0 <= private_footprint(trace) <= limits["private_bytes"]):
            errors.append(f"sustained workload with {background} background bytes")
    if backgrounds - seen:
        missing.append("matched sustained workloads")
    status = "UNVERIFIED" if missing else "FAIL" if errors else "PASS"
    return dict(status=status, missing=missing, errors=errors, timing=timing,
                trials=trials, traces=traces)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("observations", nargs="?", type=Path)
    args = parser.parse_args()
    observations = read_json(args.observations) if args.observations else {}
    fixtures = load_corpus()
    manifest = read_json(ROOT / "manifest-v1.json")
    digest = hashlib.sha256(json.dumps(
        fixtures, sort_keys=True, separators=(",", ":")
    ).encode()).hexdigest()
    if digest != manifest["quality"]["expanded_corpus_sha256"]:
        raise ValueError("expanded corpus differs from the frozen manifest")
    report = {
        "contract_version": manifest["contract_version"],
        "corpus_sha256": digest,
        "settings": observations.get("settings"),
        "quality_observations": qualify(
            fixtures, observations.get("generations", []),
            manifest["quality"]["retry_limit"],
        ),
        "hardware_observations": [
            dict(profile(entry["limits"], entry["trials"], entry["traces"],
                         ram_bytes=entry["physical_bytes"]), host=entry["host"],
                 physical_bytes=entry["physical_bytes"], limits=entry["limits"])
            for entry in observations.get("hardware", [])
        ],
    }
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
