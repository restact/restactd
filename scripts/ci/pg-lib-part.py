#!/usr/bin/env python3
"""One part of the restactd library tests with a PostgreSQL database.

Usage: pg-lib-part.py INDEX TOTAL | --selftest    (INDEX counts from 0)

The parts are dealt from the test binary's own list, so there is no filter to forget a test in: a test's place in the
sorted list decides its part. Every part builds the same list from the same commit. A part fails when a test fails,
when the parts together are not the whole list with none twice, when the number of tests that ran is not its own, or
when the tests marked #[ignore] are not exactly the ones in IGNORED.
"""
import pathlib, re, subprocess, sys, tempfile

CARGO = ["cargo", "test", "-p", "restactd", "--features", "postgres", "--lib", "--no-fail-fast", "--"]
# Benches, calibrations, generators and a child another test starts. A new #[ignore] is added here on purpose, or the run is red.
IGNORED = frozenset((
    "pg::store::tests::pg_a_ancestry_bench_ten_thousand_own_rows",
    "telemetry::instruments_tests::write_the_metric_list",
    "tests::compile_cache_tests::figures::f1_one_pass_over_a_full_default_cache",
    "tests::compile_cache_tests::figures::f2_reserve_and_settle_holds_without_a_pass",
    "tests::compile_child_calibration::compile_child_calibration_figures",
    "tests::parsed_memory_tests::parsed_memory_child",
    "tests::property_resolution_cost_tests::property_resolution_bench",
    "tests::store_probe_tests::probe_bench_ten_thousand_own_rows",
))
RESULT = re.compile(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored; \d+ measured; (\d+) filtered out")


def deal(names, total):
    return [names[i::total] for i in range(total)]


def deal_errors(names, parts):
    dealt = [n for p in parts for n in p]
    errs = []
    if not names:
        errs.append("the test binary lists no test")
    if len(set(dealt)) != len(dealt):
        errs.append("a test is in two parts, or listed twice")
    if set(dealt) != set(names):
        errs.append("the parts are not the whole list")
    if not all(parts):
        errs.append("a part is empty")
    return errs


def ignored_errors(ignored, known):
    return [f"{n} is ignored but is not in IGNORED" for n in sorted(set(ignored) - known)] + \
        [f"{n} is in IGNORED but is not an ignored test" for n in sorted(known - set(ignored))]


def result_errors(output, mine, listed, known):
    """The last summary counts: a test that runs the test binary again can print one of its own before it."""
    found = RESULT.findall(output)
    if not found:
        return ["no test result line"]
    passed, failed, ignored, out = map(int, found[-1])
    skip = len(known.intersection(mine))
    got, want = (passed + failed, ignored, out), (len(mine) - skip, skip, listed - len(mine))
    if got != want:
        return ["%d tests ran, %d were ignored and %d filtered out" % got + ", not %d, %d and %d" % want]
    return []


def list_tests(cargo, *flags):
    """The names, or None when the listing fails."""
    r = subprocess.run([*cargo, "--list", "--format", "terse", *flags], stdout=subprocess.PIPE, text=True)
    return None if r.returncode else sorted(l[: -len(": test")] for l in r.stdout.splitlines() if l.endswith(": test"))


def run_part(index, total, cargo=CARGO, known=IGNORED):
    if not 0 <= index < total:
        print(f"pg-lib-part: no part {index} of {total}", file=sys.stderr)
        return 2
    names, ignored = list_tests(cargo), list_tests(cargo, "--ignored")
    if names is None or ignored is None:
        print("pg-lib-part: the test list failed", file=sys.stderr)
        return 1
    parts = deal(names, total)
    errs = deal_errors(names, parts)
    if not errs:
        mine = parts[index]
        print(f"pg-lib-part: part {index + 1} of {total}: {len(mine)} of {len(names)} tests", flush=True)
        seen = []
        # Each name is a whole argument to --exact, so a name that is the start of another takes no second test.
        with subprocess.Popen([*cargo, "--exact", *mine], stdout=subprocess.PIPE, text=True, errors="replace") as p:
            for line in p.stdout:
                print(line, end="", flush=True)
                if "test result:" in line:
                    seen.append(line)
        # After the run, so a new #[ignore] is red without costing the night its tests.
        errs = result_errors("".join(seen), mine, len(names), set(ignored)) + ignored_errors(ignored, known)
        if p.returncode:
            errs.append(f"cargo test ended with {p.returncode}")
    for e in errs:
        print("pg-lib-part: " + e, file=sys.stderr)
    return 1 if errs else 0


FAKE = '''
import sys
mode, args = sys.argv[1], sys.argv[2:]
names = ["a::one", "a::one_more", "b::two", "c::three", "d::four"]
if mode == "twice": names.append("a::one")
if mode == "none": names = []
skipped = {"b::two", "d::four"} if mode == "newignore" else set() if mode == "unignored" else {"b::two"}
if "--list" in args:
    if mode == "nolist": sys.exit(101)
    if "--ignored" in args: names = sorted(skipped)
    print("".join(n + ": test\\n" for n in names), end="")
    sys.exit()
ran = [n for n in names if n in args]
open(sys.argv[0] + ".ran", "a").write("".join(n + "\\n" for n in ran))
n = len(ran) - (mode == "short")
i = len(skipped.intersection(ran)) + (mode == "skips")
print("test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.1s")
if mode != "cut":
    bad = mode == "fails"
    print(f"test result: {'FAILED' if bad else 'ok'}. {n - bad - i} passed; {int(bad)} failed; {i} ignored; 0 measured; {len(names) - n} filtered out; finished in 0.1s")
sys.exit(101 if mode == "fails" else 0)
'''


def selftest():
    fail = 0

    def report(label, ok):
        nonlocal fail
        print(("ok   " if ok else "FAIL ") + label)
        fail |= not ok

    with tempfile.TemporaryDirectory(prefix="pg-lib-part.") as d:
        fake = pathlib.Path(d) / "fake.py"
        fake.write_text(FAKE)
        ran = pathlib.Path(f"{fake}.ran")

        def run(mode, index, total=2):
            return run_part(index, total, [sys.executable, "-I", str(fake), mode], frozenset(("b::two",)))

        for total in (1, 2, 3):
            ran.write_text("")
            ok = all(run("good", i, total) == 0 for i in range(total))
            got = sorted(ran.read_text().split())
            report(f"{total} part(s) run every test once", ok and got == ["a::one", "a::one_more", "b::two", "c::three", "d::four"])
        for mode, label in (("fails", "a failing test"), ("short", "a test that did not run"), ("cut", "a run without its result line"),
                            ("skips", "a test ignored only when it ran"), ("newignore", "an ignored test that is not known"),
                            ("unignored", "a known ignored test that is not ignored"), ("twice", "a test listed twice"), ("none", "an empty list"), ("nolist", "a list that fails")):
            report(f"{label} is refused", run(mode, 0) != 0)
        report("a part past the last is refused", run("good", 2) != 0)
        report("more parts than tests is refused", run("good", 0, 6) != 0)
    names = ["a", "b", "c"]
    report("parts that miss a test are refused", bool(deal_errors(names, [["a"], ["b"]])))
    report("parts that share a test are refused", bool(deal_errors(names, [["a", "b"], ["b", "c"]])))
    return int(fail)


if __name__ == "__main__":
    if sys.argv[1:] == ["--selftest"]:
        sys.exit(selftest())
    if len(sys.argv) != 3 or not all(a.isdecimal() for a in sys.argv[1:]):
        sys.exit(__doc__)
    sys.exit(run_part(int(sys.argv[1]), int(sys.argv[2])))
