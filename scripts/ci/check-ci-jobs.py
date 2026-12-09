#!/usr/bin/env python3
"""Guard: the job graph of .github/workflows/ci.yml. Usage: check-ci-jobs.py [WORKFLOW_FILE] | --selftest.
Exit 1 on a finding.

Rules (rules only, no exact timeouts, so a re-tune does not touch this file):
  * the required check "spike-smoke + conformance (JS + Python required)" is the job `suites`, a verdict
    over classify, gate, suites-host and suites-lanes that builds nothing and runs scripts/ci/ci-result.sh
    on toJSON(needs);
  * nothing waits on lint-test; the heavy jobs wait on `gate` and run only when it succeeded; `gate` is the
    compile gate (check-unsafe, workspace clippy) and never saves the rust cache;
  * both suites jobs build the three required guests and require both runners, share one rust-cache key and
    at most one of them saves it, from main only; suites-lanes keeps its classify gates and its log upload;
  * static, plugins-static and supply-chain do not wait on classify;
  * every job and the lanes step have a timeout, the step's at least 5 minutes shorter than its job's,
    and every needs entry names a job.
"""
import copy, pathlib, sys
import yaml

REQUIRED_NAME = "spike-smoke + conformance (JS + Python required)"
VERDICT_NEEDS = {"classify", "gate", "suites-host", "suites-lanes"}
HEAVY = ("suites-host", "suites-lanes", "postgres", "otel", "wasm-runner")
SUITES = ("suites-host", "suites-lanes")
GUEST_BUILDS = ("scripts/build-js-runner.sh", "scripts/build-examples.sh", "scripts/build-py-runner.sh")
UNGATED = ("static", "plugins-static", "supply-chain")


def needs_of(job):
    n = job.get("needs") or []
    return [n] if isinstance(n, str) else list(n)


def steps_of(job):
    return job.get("steps") or []


def run_text(job):
    return "\n".join(str(s.get("run", "")) for s in steps_of(job))


def step_text(s):
    return str(s.get("run", "")) + "\n" + "\n".join(str(v) for v in (s.get("env") or {}).values())


def cache_steps(job):
    return [s for s in steps_of(job) if "rust-cache" in str(s.get("uses", ""))]


def saves(step):
    v = (step.get("with") or {}).get("save-if")
    return v is not False and str(v).strip().lower() != "false"


def check(wf):
    errs = []
    jobs = wf.get("jobs") or {}

    def job(name):
        if name not in jobs:
            errs.append(f"{name}: no such job")
        return jobs.get(name) or {}

    for n, j in jobs.items():
        for d in needs_of(j):
            if d not in jobs:
                errs.append(f"{n}: needs {d}, which is not a job")
        if not isinstance(j.get("timeout-minutes"), int):
            errs.append(f"{n}: no timeout-minutes")
        if "lint-test" in needs_of(j):
            errs.append(f"{n}: must not wait on lint-test (it runs alongside; gate is the compile gate)")

    named = [n for n, j in jobs.items() if j.get("name") == REQUIRED_NAME]
    if named != ["suites"]:
        errs.append(f"the job named '{REQUIRED_NAME}' must be exactly `suites`, got {named}")
    s = job("suites")
    if set(needs_of(s)) != VERDICT_NEEDS:
        errs.append(f"suites: needs must be exactly {sorted(VERDICT_NEEDS)}, got {sorted(needs_of(s))}")
    if str(s.get("if", "")).strip() != "${{ !cancelled() }}":
        errs.append("suites: if must be exactly ${{ !cancelled() }} so a skipped part still reaches the verdict")
    verdict = [st for st in steps_of(s) if "scripts/ci/ci-result.sh" in str(st.get("run", ""))]
    if not verdict or not any("toJSON(needs)" in step_text(st) for st in verdict):
        errs.append("suites: a step must run scripts/ci/ci-result.sh on toJSON(needs)")
    if "cargo" in run_text(s) or any("rust-cache" in str(st.get("uses", "")) for st in steps_of(s)):
        errs.append("suites: the verdict job builds nothing (no cargo, no rust-cache)")

    g = job("gate")
    if "classify" not in needs_of(g):
        errs.append("gate: must need classify")
    if "needs.classify.outputs.heavy != 'false'" not in str(g.get("if", "")):
        errs.append("gate: if must contain needs.classify.outputs.heavy != 'false'")
    gt = run_text(g)
    if "make check-unsafe" not in gt:
        errs.append("gate: must run make check-unsafe")
    if not any("cargo clippy" in ln and "--workspace" in ln and "--all-targets" in ln and "-D warnings" in ln
               for ln in gt.splitlines()):
        errs.append("gate: must run cargo clippy --workspace --all-targets with -D warnings on one command line")
    gc = cache_steps(g)
    if not gc or any(saves(c) for c in gc):
        errs.append("gate: needs a rust-cache step and none may save (save-if: false)")

    for n in HEAVY:
        j = job(n)
        if "gate" not in needs_of(j):
            errs.append(f"{n}: must need gate")
        if "needs.gate.result == 'success'" not in str(j.get("if", "")):
            errs.append(f"{n}: if must contain needs.gate.result == 'success'")

    keys, savers = set(), []
    for n in SUITES:
        j = job(n)
        t = run_text(j)
        for b in GUEST_BUILDS:
            if b not in t:
                errs.append(f"{n}: must run {b} (a required guest build)")
        envs = [j.get("env") or {}] + [st.get("env") or {} for st in steps_of(j)]
        for var in ("RESTACT_REQUIRE_JS", "RESTACT_REQUIRE_PY"):
            if not any(str(e.get(var)) == "1" for e in envs):
                errs.append(f"{n}: must set {var}=1")
        cs = cache_steps(j)
        if not cs:
            errs.append(f"{n}: needs a rust-cache step")
        for c in cs:
            keys.add(str((c.get("with") or {}).get("shared-key")))
            if saves(c):
                savers.append(n)
                if "refs/heads/main" not in str((c.get("with") or {}).get("save-if")):
                    errs.append(f"{n}: a saving rust-cache must be limited to refs/heads/main")
    if len(keys) > 1 or "None" in keys:
        errs.append(f"the suites jobs must share one rust-cache shared-key, got {sorted(keys)}")
    if len(savers) > 1:
        errs.append(f"at most one suites job may save the rust cache, got {savers}")

    h, l = job("suites-host"), job("suites-lanes")
    if "scripts/ci/host-tests.sh" not in run_text(h) or "scripts/ci/lanes.sh" in run_text(h):
        errs.append("suites-host: must run host-tests.sh and not lanes.sh")
    if "scripts/ci/lanes.sh" not in run_text(l) or "scripts/ci/host-tests.sh" in run_text(l):
        errs.append("suites-lanes: must run lanes.sh and not host-tests.sh")
    ls = [st for st in steps_of(l) if "scripts/ci/lanes.sh" in str(st.get("run", ""))]
    for st in ls:
        e = st.get("env") or {}
        if "needs.classify.outputs.mcp" not in str(e.get("RESTACT_GATE_MCP")):
            errs.append("suites-lanes: RESTACT_GATE_MCP must come from needs.classify.outputs.mcp")
        if "needs.classify.outputs.plugins_e2e" not in str(e.get("RESTACT_GATE_PLUGINS_E2E")):
            errs.append("suites-lanes: RESTACT_GATE_PLUGINS_E2E must come from needs.classify.outputs.plugins_e2e")
        lt, jt = st.get("timeout-minutes"), l.get("timeout-minutes")
        if not isinstance(lt, int) or not isinstance(jt, int) or lt > jt - 5:
            errs.append(f"suites-lanes: the lanes step needs its own timeout-minutes at least 5 below the job's ({lt} vs {jt})")
    if not ls:
        errs.append("suites-lanes: no step runs lanes.sh")
    if not any("upload-artifact" in str(st.get("uses", "")) and "failure()" in str(st.get("if", ""))
               for st in steps_of(l)):
        errs.append("suites-lanes: needs an upload-artifact step that runs on failure()")

    for n in UNGATED:
        if "classify" in needs_of(job(n)):
            errs.append(f"{n}: reads nothing from classify, so it must not wait on it")
    return errs


def load(p):
    return yaml.safe_load(pathlib.Path(p).read_text())


def selftest():
    good_path = pathlib.Path(__file__).parent / "testdata" / "ci-jobs-good.yml"
    good = load(good_path)
    fail = 0

    def report(label, ok, detail=""):
        nonlocal fail
        print(("ok   " if ok else "FAIL ") + label + (f": {detail}" if detail and not ok else ""))
        fail |= not ok

    e = check(good)
    report("good fixture has no findings", not e, "; ".join(e))

    def steps(w, n):
        return w["jobs"][n]["steps"]

    def drop_step(w, n, pred):
        w["jobs"][n]["steps"] = [s for s in steps(w, n) if not pred(s)]

    def m_needs_lint(w): w["jobs"]["suites-host"]["needs"] = ["classify", "gate", "lint-test"]
    def m_verdict_needs(w): w["jobs"]["suites"]["needs"] = ["classify", "gate", "suites-host"]
    def m_verdict_if(w): w["jobs"]["suites"]["if"] = "${{ always() }}"
    def m_verdict_toJSON(w): w["jobs"]["suites"]["steps"][1]["env"] = {"NEEDS": "x"}
    def m_verdict_builds(w): steps(w, "suites").append({"run": "cargo build"})
    def m_verdict_name(w): w["jobs"]["suites"]["name"] = "other"
    def m_gate_if(w): w["jobs"]["gate"]["if"] = "${{ !cancelled() }}"
    def m_gate_unsafe(w): drop_step(w, "gate", lambda s: "check-unsafe" in str(s.get("run")))
    def m_gate_clippy(w): steps(w, "gate")[-1]["run"] = "cargo clippy -p restactd -- -D warnings"
    def m_gate_saves(w): steps(w, "gate")[0]["with"]["save-if"] = "${{ github.ref == 'refs/heads/main' }}"
    def m_otel_nogate(w): w["jobs"]["otel"]["needs"] = ["classify"]
    def m_pg_if(w): w["jobs"]["postgres"]["if"] = "${{ !cancelled() }}"
    def m_no_build(w): drop_step(w, "suites-lanes", lambda s: "build-py-runner" in str(s.get("run")))
    def m_no_require(w): w["jobs"]["suites-host"].pop("env")
    def m_host_lanes(w): steps(w, "suites-host").append({"run": "bash scripts/ci/lanes.sh"})
    def m_lanes_host(w): steps(w, "suites-lanes").append({"run": "scripts/ci/host-tests.sh"})
    def m_mcp(w): steps(w, "suites-lanes")[-2]["env"]["RESTACT_GATE_MCP"] = "1"
    def m_plugins(w): steps(w, "suites-lanes")[-2]["env"]["RESTACT_GATE_PLUGINS_E2E"] = "1"
    def m_upload(w): steps(w, "suites-lanes")[-1]["if"] = "${{ success() }}"
    def m_keys(w): steps(w, "suites-lanes")[0]["with"]["shared-key"] = "other"
    def m_two_savers(w): steps(w, "suites-lanes")[0]["with"]["save-if"] = "${{ github.ref == 'refs/heads/main' }}"
    def m_save_anywhere(w): steps(w, "suites-host")[0]["with"]["save-if"] = True
    def m_static_classify(w): w["jobs"]["static"]["needs"] = "classify"
    def m_supply_classify(w): w["jobs"]["supply-chain"]["needs"] = ["classify"]
    def m_timeout(w): w["jobs"]["otel"].pop("timeout-minutes")
    def m_step_timeout(w): steps(w, "suites-lanes")[-2]["timeout-minutes"] = 73
    def m_step_notimeout(w): steps(w, "suites-lanes")[-2].pop("timeout-minutes")
    def m_typo(w): w["jobs"]["wasm-runner"]["needs"] = ["classify", "gat"]

    for name, mut in sorted((k, v) for k, v in locals().items() if k.startswith("m_") and callable(v)):
        w = copy.deepcopy(good)
        mut(w)
        errs = check(w)
        report(f"{name[2:]} is refused", bool(errs), "no finding")
    return fail


def main(argv):
    if argv[1:] == ["--selftest"]:
        return selftest()
    p = argv[1] if len(argv) > 1 else str(pathlib.Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml")
    errs = check(load(p))
    for e in errs:
        print("check-ci-jobs: " + e, file=sys.stderr)
    if not errs:
        print("check-ci-jobs: ok")
    return 1 if errs else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
