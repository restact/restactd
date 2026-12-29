#!/usr/bin/env python3
"""Guard: the job graph of .github/workflows/ci.yml. Usage: check-ci-jobs.py [WORKFLOW_FILE] | --selftest (no argument: ci.yml, then every other workflow, the composite actions and the Makefile).
Exit 1 on a finding.

Rules (rules only, no exact timeouts, so a re-tune does not touch this file):
  * the required check "spike-smoke + conformance (JS + Python required)" is the job `suites`, a verdict
    over classify, gate, suites-host and suites-lanes that builds nothing, runs only
    scripts/ci/ci-result.sh on toJSON(needs) and runs on every outcome but a cancelled run (!cancelled(): a
    cancelled run's waiting verdict ends cancelled, not skipped, so it neither passes nor shows a false red check);
  * nothing can turn a verdict or a key step into a pass: no continue-on-error on the verdict, gate or suites
    jobs or on their key steps, no step-level if on them, no "|| true" after their commands;
  * nothing waits on lint-test; the heavy jobs wait on `gate` and run only when it succeeded; `gate` is the
    compile gate (check-unsafe, the workspace clippy line of lint-test) and never saves the rust cache;
  * `gate` runs on classify's `compile`, which a code draft sets, so every job that needs it also tests
    `heavy` itself, with no ||;
  * both suites jobs build the three required guests, require both runners on the step that runs the suites,
    use their own rust-cache key and save it, from main only; no job saves the cache from a pull request;
    suites-lanes keeps its classify gates, RESTACT_LANES and its log upload;
  * suites-lanes' job and lanes-step timeouts follow the lane count (a serial run is the slow branch) and the
    step stays at least 5 minutes under the job in both branches;
  * a `schedule` trigger runs a clean nightly (the cache ruling: regular CI reuses caches, the nightly starts
    clean): its concurrency group, evaluated for a schedule and a push on main, differs between them, so it neither
    cancels nor is cancelled by a main push; every cache restore (rust-cache, actions/cache, a setup-* `cache:`
    input) is skipped on it by an `if` that is a conjunction naming `github.event_name != 'schedule'`; each job whose
    rust-cache is skipped sets CARGO_INCREMENTAL=0 on schedule only (rust-cache's own export is gone with it); and
    the node-toolchain action turns setup-node's package-manager cache off on schedule;
  * static, plugins-static and supply-chain do not wait on classify;
  * static runs the bare-wait and cpu-probe guards, and the Makefile's STATIC_GATES lists them;
  * every workflow that runs cargo sets CARGO_NET_RETRY to 10 at workflow level and nothing lowers it; every curl in a
    run block (workflows and composite actions) retries (--retry N>0, --retry-all-errors, --retry-delay) and writes
    with -o/-O; nothing overrides apt's Acquire::Retries (the hosted image sets it);
  * a postgres step with a required database runs every `pg::` lib test, because without the URL they skip and pass;
  * a postgres step runs the whole admin_durable test target with a required database, for the same reason;
  * postgres-lib (nightly and manual runs) runs the whole restactd library suite in parts, each a matrix job with a database of
    its own: pg-lib-part.py deals the tests, and the part's number and the number of parts come from the matrix itself,
    so no part can be missing. Every part sets a database URL and every REQUIRE_ variable;
  * postgres-conformance (nightly and manual runs) runs the conformance suite's postgres leg with a database URL and both
    runners required;
  * every job has a timeout, and every needs entry names a job.
"""
import copy, pathlib, re, sys
import yaml

REQUIRED_NAME = "spike-smoke + conformance (JS + Python required)"
VERDICT_NEEDS = {"classify", "gate", "suites-host", "suites-lanes"}
HEAVY = ("suites-host", "suites-lanes", "postgres-lib", "postgres-conformance", "postgres", "otel", "wasm-runner")
SUITES = ("suites-host", "suites-lanes")
GUEST_BUILDS = ("scripts/build-js-runner.sh", "scripts/build-examples.sh", "scripts/build-py-runner.sh")
UNGATED = ("static", "plugins-static", "supply-chain")
BASE_REF_EXPR = "${{ github.event.pull_request.base.ref }}"
COMPILE_EXPR = "${{ steps.c.outputs.compile }}"
GATE_IF = "${{ !cancelled() && needs.classify.outputs.compile != 'false' }}"
HEAVY_TEST = "needs.classify.outputs.heavy!='false'"
VERDICT_RUN = 'scripts/ci/ci-result.sh "$NEEDS"'
PG_LIB_RUN = 'python3 -I scripts/ci/pg-lib-part.py "$PART" "$PARTS"'
PG_LIB_ENV = {"PART": "${{ strategy.job-index }}", "PARTS": "${{ strategy.job-total }}"}
PG_ADMIN_RUN = "cargo test -p restactd --features postgres --test admin_durable"
PG_ADMIN_REQUIRE = ("RESTACT_TEST_REQUIRE_PG", "RESTACT_REQUIRE_JS", "RESTACT_REQUIRE_DEMO")
PG_LIB_IF = ("${{ !cancelled() && needs.gate.result == 'success' && needs.classify.outputs.heavy != 'false' && "
             "github.event_name != 'pull_request' && github.event_name != 'push' }}")
PG_LIB_REQUIRE = ("RESTACT_TEST_REQUIRE_PG", "RESTACT_REQUIRE_JS", "RESTACT_REQUIRE_PY", "RESTACT_REQUIRE_DEMO", "RESTACT_REQUIRE_SDK")
PG_CONF_RUN = "scripts/conformance-test.sh"
PG_CONF_NARROW = ("RESTACT_CONFORMANCE_ONLY", "RESTACT_CONFORMANCE_NO_SETUP")
PG_CONF_ENV = {"RESTACT_CONFORMANCE_LEGS": "postgres", "RESTACT_REQUIRE_JS": "1", "RESTACT_REQUIRE_PY": "1"}
GATE_CLIPPY = "cargo clippy --workspace --all-targets -- -D warnings"
# Any || on a key step could swallow its failure (|| true, || echo ok); they need none.
NEVER_FAIL = re.compile(r"\|\||;\s*(?:true|:)\s*(?:$|;)|\bset\s+\+e\b", re.M)
RETRY_GATES = ("check-bare-wait", "check-bare-wait-selftest", "cpu-probe-test")
# --retry needs a nonzero count; --retry-all-errors with a pipe or redirect repeats bytes, so a write flag is required too.
CURL_FLAGS = {"--retry": r"--retry\s+[1-9]\d*(?![\w.-])", "--retry-all-errors": r"--retry-all-errors(?![\w-])",
              "--retry-delay": r"--retry-delay\s+\d+(?![\w.-])"}
CURL_OUT = re.compile(r"(?<![\w-])(-[A-Za-z]*[oO]|--output|--remote-name)(?![\w-])")
CARGO_ACTIONS = re.compile(r"\./\.github/actions/(rust-toolchain|release-build)\b")
LANES_TIMEOUT = re.compile(r"^\$\{\{\s*(.+?)\s*==\s*'1'\s*&&\s*(\d+)\s*\|\|\s*(\d+)\s*\}\}$")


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


NOT_SCHEDULED = "github.event_name!='schedule'"
IS_SCHEDULED = "github.event_name=='schedule'"
EXPR = re.compile(r"\$\{\{(.*?)\}\}", re.S)
EXPR_TOKEN = re.compile(r"\s+|github\.(workflow|ref|event_name)|('[^']*')|==|!=|&&|\|\||[()]")


def squash(x):
    return re.sub(r"\s+", "", str(x))


def conjuncts(cond):
    # The `if` as a list of its && operands, or None when it uses || (a disjunction can run the step anyway).
    c = EXPR.sub(lambda m: m.group(1), str(cond)).strip()
    if "||" in c:
        return None
    return [re.sub(r"^\((.*)\)$", r"\1", squash(p)) for p in c.split("&&")]


def eval_group(group, ctx):
    # Evaluates a concurrency group over the three github fields it may name; None if it uses anything else.
    def one(m):
        e, pos, py = m.group(1), 0, []
        while pos < len(e):
            t = EXPR_TOKEN.match(e, pos)
            if not t:
                raise ValueError(e)
            pos = t.end()
            s = t.group(0)
            py.append({"&&": " and ", "||": " or "}.get(s) or (f"ctx[{t.group(1)!r}]" if t.group(1) else s))
        # Safe: EXPR_TOKEN admits only github.<field>, string literals and operators, and builtins are removed.
        return str(eval("".join(py), {"__builtins__": {}}, {"ctx": ctx}))
    try:
        return EXPR.sub(one, str(group))
    except (ValueError, SyntaxError, TypeError):
        return None


def setup_node_with(action):
    for s in steps_of(action.get("runs") or {}):
        if "actions/setup-node" in str(s.get("uses", "")):
            return s.get("with") or {}
    return None


def action_errors(action):
    w = setup_node_with(action)
    if w is None:
        return ["node-toolchain: no setup-node step"]
    if squash(w.get("package-manager-cache", "")) != "${{github.event_name!='schedule'}}":
        return ["node-toolchain: setup-node needs package-manager-cache: ${{ github.event_name != 'schedule' }} so the nightly restores no npm cache"]
    return []


def triggers(wf):
    # PyYAML reads the bare key `on` as the boolean True.
    t = wf.get("on", wf.get(True))
    return t if isinstance(t, dict) else {k: None for k in ([t] if isinstance(t, str) else (t or []))}


def cache_restores(job):
    out = []
    for s in steps_of(job):
        u = str(s.get("uses", ""))
        if "rust-cache" in u or re.search(r"actions/cache(?:/restore)?@", u) or (s.get("with") or {}).get("cache"):
            out.append(s)
    return out


def coe_on(x):
    v = x.get("continue-on-error")
    return v is not None and v is not False and str(v).strip().lower() != "false"


def steps_running(job, needle):
    return [s for s in steps_of(job) if needle in str(s.get("run", ""))]


def lanes_timeout(v):
    m = LANES_TIMEOUT.match(str(v).strip())
    return (re.sub(r"\s+", "", m.group(1)), int(m.group(2)), int(m.group(3))) if m else None


def code_of(line):
    """A shell line without its comment: a # starts one only at the start or after whitespace, so ${#x} stays."""
    return re.split(r"(?:^|(?<=\s))#", line, maxsplit=1)[0]


def runs_pg_filter(st):
    """True when the step's one command runs every pg:: test with a required database. Only bare name filters may
    follow the --, because a flag there (--skip, --list) can leave tests out."""
    env = st.get("env") or {}
    if not all(env.get(k) for k in ("RESTACT_DATABASE_URL", "RESTACT_TEST_REQUIRE_PG")):
        return False
    lines = [c for c in (code_of(l).strip() for l in str(st.get("run", "")).splitlines()) if c]
    m = re.fullmatch(r"cargo test -p restactd --features postgres --lib --((?: +[\w:]+)+)", lines[0]) if len(lines) == 1 else None
    return bool(m) and "pg::" in m.group(1).split()


def runs_cargo(wf):
    for j in (wf.get("jobs") or {}).values():
        for st in steps_of(j):
            if CARGO_ACTIONS.search(str(st.get("uses", ""))):
                return True
            if any(re.search(r"\bcargo\b", code_of(l)) for l in str(st.get("run", "")).splitlines()):
                return True
    return False


def retry_rules(wf, composite=False):
    """Network retries; applies to every workflow file and composite action (composite: no workflow-level env)."""
    errs = []
    if not composite and runs_cargo(wf) and str((wf.get("env") or {}).get("CARGO_NET_RETRY")) != "10":
        errs.append("env: CARGO_NET_RETRY must be 10 at workflow level (the workflow runs cargo)")
    for where, env in [("workflow", wf.get("env") or {})] + [(f"{n}", j.get("env") or {}) for n, j in (wf.get("jobs") or {}).items()]:
        if "CARGO_NET_RETRY" in env and str(env["CARGO_NET_RETRY"]) != "10":
            errs.append(f"{where}: env CARGO_NET_RETRY must stay 10")
    for n, j in (wf.get("jobs") or {}).items():
        for st in steps_of(j):
            if "CARGO_NET_RETRY" in (st.get("env") or {}) and str(st["env"]["CARGO_NET_RETRY"]) != "10":
                errs.append(f"{n}: a step env sets CARGO_NET_RETRY to something other than 10")
            text = str(st.get("run", "")).replace("\\\n", " ")
            for line in text.splitlines():
                code = code_of(line)
                if re.search(r"CARGO_NET_RETRY\s*=\s*(?!\"?10\"?(?![\w.]))", code):
                    errs.append(f"{n}: a run step sets CARGO_NET_RETRY to something other than 10: {code.strip()[:60]}")
                if re.search(r"(^|[\s;&|(`])curl\s", code):
                    missing = [f for f, rx in CURL_FLAGS.items() if not re.search(rx, code)]
                    if missing:
                        errs.append(f"{n}: curl lacks {' '.join(missing)}: {code.strip()[:60]}")
                    if not CURL_OUT.search(code):
                        errs.append(f"{n}: curl must write with -o/-O (a retry would repeat bytes already piped): {code.strip()[:60]}")
            if re.search(r"Acquire::Retries", text, re.I):
                errs.append(f"{n}: a run step overrides apt's Acquire::Retries (the hosted image sets it)")
    return errs


def makefile_rules(text):
    gates = set()
    for m in re.finditer(r"^STATIC_GATES\s*[:+]?=(.*)$", text.replace("\\\n", " "), re.M):
        gates |= set(m.group(1).split())
    return [f"Makefile: STATIC_GATES must list {g}" for g in RETRY_GATES if g not in gates]


def check(wf):
    errs = retry_rules(wf)
    jobs = wf.get("jobs") or {}
    stat = "\n".join(code_of(l) for l in run_text(jobs.get("static") or {}).splitlines())
    for g in RETRY_GATES:
        if not re.search(r"\bmake\b[^\n]*(?<![\w-])" + re.escape(g) + r"(?![\w-])", stat):
            errs.append(f"static: must run make {g}")

    def job(name):
        if name not in jobs:
            errs.append(f"{name}: no such job")
        return jobs.get(name) or {}

    def key_step(label, st):
        # A step that can fail the run must not be able to pass it.
        if coe_on(st):
            errs.append(f"{label}: continue-on-error would let it pass when it fails")
        if "if" in st:
            errs.append(f"{label}: must not carry an if (it would skip the check)")
        if NEVER_FAIL.search(str(st.get("run", ""))):
            errs.append(f"{label}: its command must not be followed by '|| true' or the like")

    for n, j in jobs.items():
        for d in needs_of(j):
            if d not in jobs:
                errs.append(f"{n}: needs {d}, which is not a job")
        if n != "suites-lanes" and not isinstance(j.get("timeout-minutes"), int):
            errs.append(f"{n}: no timeout-minutes")
        if "lint-test" in needs_of(j):
            errs.append(f"{n}: must not wait on lint-test (it runs alongside; gate is the compile gate)")
        for c in cache_steps(j):
            if saves(c) and "refs/heads/main" not in str((c.get("with") or {}).get("save-if")):
                errs.append(f"{n}: a saving rust-cache must be limited to refs/heads/main (no save from a pull request)")

        for c in cache_restores(j):
            if NOT_SCHEDULED not in (conjuncts(c.get("if", "")) or []):
                errs.append(f"{n}: a cache restore needs an if that is a conjunction naming {NOT_SCHEDULED} (no ||): the nightly runs clean")

        # rust-cache exports CARGO_INCREMENTAL=0 only when it restores, so the nightly, which skips it, sets it itself.
        if cache_steps(j) and not any(
                "CARGO_INCREMENTAL=0" in str(s.get("run", "")) and "GITHUB_ENV" in str(s.get("run", ""))
                and conjuncts(s.get("if", "")) == [IS_SCHEDULED] for s in steps_of(j)):
            errs.append(f"{n}: a step with if: github.event_name == 'schedule' must write CARGO_INCREMENTAL=0 to GITHUB_ENV (the nightly skips rust-cache)")

    for n in ("suites", "gate") + HEAVY:
        if coe_on(jobs.get(n) or {}):
            errs.append(f"{n}: job-level continue-on-error would report success when it fails")

    named = [n for n, j in jobs.items() if j.get("name") == REQUIRED_NAME]
    if named != ["suites"]:
        errs.append(f"the job named '{REQUIRED_NAME}' must be exactly `suites`, got {named}")
    s = job("suites")
    if set(needs_of(s)) != VERDICT_NEEDS:
        errs.append(f"suites: needs must be exactly {sorted(VERDICT_NEEDS)}, got {sorted(needs_of(s))}")
    if str(s.get("if", "")).strip() != "${{ !cancelled() }}":
        errs.append("suites: if must be exactly ${{ !cancelled() }}: a cancelled run's verdict ends cancelled, which is "
                    "neither a pass nor a false red check")
    verdict = steps_running(s, "scripts/ci/ci-result.sh")
    if not verdict or not any("toJSON(needs)" in str((st.get("env") or {}).get("NEEDS", "")) for st in verdict):
        errs.append("suites: a step must run scripts/ci/ci-result.sh on env NEEDS: toJSON(needs)")
    for st in verdict:
        key_step("suites verdict step", st)
        if str(st.get("run", "")).strip() != VERDICT_RUN:
            errs.append(f"suites: the verdict step's run must be exactly {VERDICT_RUN}")
    if "cargo" in run_text(s) or any("rust-cache" in str(st.get("uses", "")) for st in steps_of(s)):
        errs.append("suites: the verdict job builds nothing (no cargo, no rust-cache)")

    # The base branch reaches the classifier through env, never spliced into the script, and from the base ref: a
    # ready PR into a base other than main must classify heavy (restactd#2045).
    cl = steps_running(job("classify"), "scripts/ci/classify-event.sh")
    if not cl:
        errs.append("classify: a step must run scripts/ci/classify-event.sh")
    for st in cl:
        if str((st.get("env") or {}).get("BASE_REF", "")).strip() != BASE_REF_EXPR:
            errs.append(f"classify: the classify-event.sh step's env BASE_REF must be exactly {BASE_REF_EXPR}")
        if '"$BASE_REF"' not in str(st.get("run", "")):
            errs.append('classify: the classify-event.sh step must pass "$BASE_REF" to the script')
        if "github.event" in str(st.get("run", "")):
            errs.append("classify: the classify-event.sh step's run must not inline an event expression (pass it through env)")

    if str((job("classify").get("outputs") or {}).get("compile", "")).strip() != COMPILE_EXPR:
        errs.append(f"classify: outputs.compile must be exactly {COMPILE_EXPR}")
    g = job("gate")
    if "classify" not in needs_of(g):
        errs.append("gate: must need classify")
    if str(g.get("if", "")).strip() != GATE_IF:
        errs.append(f"gate: if must be exactly {GATE_IF}")
    for n, j in jobs.items():
        if n != "suites" and "gate" in needs_of(j) and HEAVY_TEST not in (conjuncts(j.get("if", "")) or []):
            errs.append(f"{n}: needs gate, so its if must be a conjunction naming {HEAVY_TEST} (no ||): the gate also runs on drafts")
    unsafe = steps_running(g, "make check-unsafe")
    if not unsafe:
        errs.append("gate: must run make check-unsafe")
    for st in unsafe:
        key_step("gate check-unsafe step", st)
    clippy = steps_running(g, "cargo clippy")
    if not any(str(st.get("run", "")).strip() == GATE_CLIPPY for st in clippy):
        errs.append(f"gate: must run exactly '{GATE_CLIPPY}' (lint-test's line, no narrowing, no exclusions)")
    for st in clippy:
        key_step("gate clippy step", st)
    gc = cache_steps(g)
    if not gc or any(saves(c) for c in gc):
        errs.append("gate: needs a rust-cache step and none may save (save-if: false)")

    for n in HEAVY:
        j = job(n)
        if "gate" not in needs_of(j):
            errs.append(f"{n}: must need gate")
        cond = str(j.get("if", "")).strip()
        if "needs.gate.result == 'success'" not in cond or "always()" in cond or not cond.startswith("${{ !cancelled() &&"):
            errs.append(f"{n}: if must be ${{ !cancelled() && ... needs.gate.result == 'success' ... }} (no always())")

    keys = {}
    for n in SUITES:
        j = job(n)
        for b in GUEST_BUILDS:
            hits = steps_running(j, b)
            if not hits:
                errs.append(f"{n}: must run {b} (a required guest build)")
            for st in hits:
                key_step(f"{n} {b}", st)
        cs = cache_steps(j)
        if not cs:
            errs.append(f"{n}: needs a rust-cache step")
        if cs and not any(saves(c) for c in cs):
            errs.append(f"{n}: its rust-cache step must save (from main), the suites jobs each own a cache entry")
        keys[n] = {str((c.get("with") or {}).get("shared-key")) for c in cs}
    if any("None" in k for k in keys.values()) or len(set().union(*keys.values())) < sum(len(k) for k in keys.values()):
        errs.append(f"each suites job needs its own rust-cache shared-key, got {keys}")

    h, l = job("suites-host"), job("suites-lanes")
    host_steps, lanes_steps = steps_running(h, "scripts/ci/host-tests.sh"), steps_running(l, "scripts/ci/lanes.sh")
    if not host_steps or "scripts/ci/lanes.sh" in run_text(h):
        errs.append("suites-host: must run host-tests.sh and not lanes.sh")
    if not lanes_steps or "scripts/ci/host-tests.sh" in run_text(l):
        errs.append("suites-lanes: must run lanes.sh and not host-tests.sh")
    for n, j, sts in (("suites-host", h, host_steps), ("suites-lanes", l, lanes_steps)):
        for st in sts:
            key_step(f"{n} suites step", st)
            seen = {**(j.get("env") or {}), **(st.get("env") or {})}
            for var in ("RESTACT_REQUIRE_JS", "RESTACT_REQUIRE_PY"):
                if str(seen.get(var)) != "1":
                    errs.append(f"{n}: {var}=1 must be visible to the step that runs the suites (job or step env)")
    for st in lanes_steps:
        e = st.get("env") or {}
        if "RESTACT_LANES" not in e:
            errs.append("suites-lanes: the lanes step must set RESTACT_LANES")
        if "needs.classify.outputs.mcp" not in str(e.get("RESTACT_GATE_MCP")):
            errs.append("suites-lanes: RESTACT_GATE_MCP must come from needs.classify.outputs.mcp")
        if "needs.classify.outputs.plugins_e2e" not in str(e.get("RESTACT_GATE_PLUGINS_E2E")):
            errs.append("suites-lanes: RESTACT_GATE_PLUGINS_E2E must come from needs.classify.outputs.plugins_e2e")
        jt, stt = lanes_timeout(l.get("timeout-minutes")), lanes_timeout(st.get("timeout-minutes"))
        lanes_expr = re.sub(r"\s+", "", str(e.get("RESTACT_LANES", "")).replace("${{", "").replace("}}", ""))
        want = re.sub(r"\s+", "", lanes_expr)
        if not jt or not stt:
            errs.append("suites-lanes: the job and lanes-step timeouts must be ${{ (<RESTACT_LANES expression>) == '1' && SERIAL || PARALLEL }} (a serial run takes longer than a parallel one)")
        else:
            for who, t in (("job", jt), ("step", stt)):
                if t[0].strip("()") != want.strip("()"):
                    errs.append(f"suites-lanes: the {who} timeout must branch on the same expression as RESTACT_LANES")
            if stt[1] > jt[1] - 5 or stt[2] > jt[2] - 5:
                errs.append(f"suites-lanes: the lanes step needs a timeout at least 5 below the job's in both branches ({stt[1:]} vs {jt[1:]})")
            if jt[1] <= jt[2] or stt[1] <= stt[2]:
                errs.append("suites-lanes: the serial ('1') branch must allow more time than the parallel one")
    if not lanes_steps:
        errs.append("suites-lanes: no step runs lanes.sh")
    if not any("upload-artifact" in str(st.get("uses", "")) and ("failure()" in str(st.get("if", "")) or "always()" in str(st.get("if", "")))
               for st in steps_of(l)):
        errs.append("suites-lanes: needs an upload-artifact step that runs on failure()")

    for n in UNGATED:
        if "classify" in needs_of(job(n)):
            errs.append(f"{n}: reads nothing from classify, so it must not wait on it")

    pg_steps = [st for st in steps_of(job("postgres")) if runs_pg_filter(st)]
    if not pg_steps:
        errs.append("postgres: a step with RESTACT_DATABASE_URL and RESTACT_TEST_REQUIRE_PG must run the lib tests with the filter pg::, "
                    "as its only command and with name filters alone (no --skip, --exact, --ignored or --list)")
    for st in pg_steps:
        key_step("postgres: the pg:: step", st)

    pg_admin = [st for st in steps_of(job("postgres")) if str(st.get("run", "")).strip() == PG_ADMIN_RUN]
    if not pg_admin:
        errs.append(f"postgres: a step's run must be exactly '{PG_ADMIN_RUN}' (no name filter, no --skip)")
    for st in pg_admin:
        key_step("postgres: the admin_durable step", st)
        env = st.get("env") or {}
        if not env.get("RESTACT_DATABASE_URL"):
            errs.append("postgres: the admin_durable step must set RESTACT_DATABASE_URL")
        for var in PG_ADMIN_REQUIRE:
            if str(env.get(var)) != "1":
                errs.append(f"postgres: the admin_durable step must set {var}=1 (without it a test that lacks its database or guest skips and passes)")

    if str(job("postgres-lib").get("if", "")).strip() != PG_LIB_IF:
        errs.append(f"postgres-lib: if must be exactly {PG_LIB_IF} (it runs in the nightly and on a manual run)")
    strategy = job("postgres-lib").get("strategy") or {}
    matrix = strategy.get("matrix") or {}
    parts = matrix.get("part") if isinstance(matrix, dict) and set(matrix) == {"part"} else None
    if not isinstance(parts, list) or len(parts) < 2 or parts != list(range(1, len(parts) + 1)):
        errs.append("postgres-lib: strategy.matrix must be 'part: [1, 2, ...]' and nothing else (each entry is one part, on a runner and database of its own)")
    if strategy.get("fail-fast") is not False:
        errs.append("postgres-lib: strategy.fail-fast must be false (a red part would cancel the others)")
    if not (job("postgres-lib").get("services") or {}).get("postgres"):
        errs.append("postgres-lib: each part needs a postgres service of its own")
    pg_lib = [st for st in steps_of(job("postgres-lib")) if str(st.get("run", "")).strip() == PG_LIB_RUN]
    if not pg_lib:
        errs.append(f"postgres-lib: a step's run must be exactly '{PG_LIB_RUN}' (no name filter, no --skip)")
    for st in pg_lib:
        key_step("postgres-lib test step", st)
        env = st.get("env") or {}
        for var, want in PG_LIB_ENV.items():
            if str(env.get(var, "")).strip() != want:
                errs.append(f"postgres-lib: the test step must set {var} to {want} (a number written by hand can leave a part out)")
        if not env.get("RESTACT_DATABASE_URL"):
            errs.append("postgres-lib: the test step must set RESTACT_DATABASE_URL")
        for var in PG_LIB_REQUIRE:
            if str(env.get(var)) != "1":
                errs.append(f"postgres-lib: the test step must set {var}=1 (without it a test that lacks its database or guest skips and passes)")

    if str(job("postgres-conformance").get("if", "")).strip() != PG_LIB_IF:
        errs.append(f"postgres-conformance: if must be exactly {PG_LIB_IF} (it runs in the nightly and on a manual run)")
    pg_conf = [st for st in steps_of(job("postgres-conformance")) if str(st.get("run", "")).strip() == PG_CONF_RUN]
    if not pg_conf:
        errs.append(f"postgres-conformance: a step's run must be exactly '{PG_CONF_RUN}'")
    for st in pg_conf:
        key_step("postgres-conformance suite step", st)
        env = st.get("env") or {}
        if not env.get("RESTACT_DATABASE_URL"):
            errs.append("postgres-conformance: the suite step must set RESTACT_DATABASE_URL")
        for var, want in PG_CONF_ENV.items():
            if str(env.get(var)) != want:
                errs.append(f"postgres-conformance: the suite step must set {var}={want} (without it the suite runs on another store, or skips a tier and passes)")
        for var in PG_CONF_NARROW:
            if any(var in (e.get("env") or {}) for e in (st, job("postgres-conformance"), wf)):
                errs.append(f"postgres-conformance: {var} must not be set (it narrows the suite)")

    # A main run that starts must finish: it is the integration run, and main alone saves the caches. Newer main
    # pushes still wait in the group, where the newest pending run replaces older pending ones.
    conc = wf.get("concurrency") or {}
    if re.sub(r"\s+", "", str(conc.get("cancel-in-progress", ""))) != "${{github.ref!='refs/heads/main'}}":
        errs.append("concurrency: cancel-in-progress must be ${{ github.ref != 'refs/heads/main' }} (never cancel a running main run)")
    if "schedule" not in triggers(wf):
        errs.append("on: a schedule trigger (the clean nightly run) is missing")
    g = {k: eval_group(conc.get("group", ""), dict(workflow="CI", ref=r, event_name=e))
         for k, (e, r) in {"sched": ("schedule", "refs/heads/main"), "push": ("push", "refs/heads/main"),
                           "other": ("push", "refs/heads/x")}.items()}
    if None in g.values():
        errs.append("concurrency: the group uses an expression this check cannot evaluate (github.workflow, ref, event_name and string literals only)")
    elif g["sched"] == g["push"]:
        errs.append("concurrency: a scheduled run on main shares its group with a push to main, so one would cancel or queue behind the other")
    elif g["push"] == g["other"]:
        errs.append("concurrency: the group must still differ per ref")
    return errs


def load(p):
    return yaml.safe_load(pathlib.Path(p).read_text())


def step_by(w, jobname, needle, field="run"):
    for st in steps_of(w["jobs"][jobname]):
        if needle in str(st.get(field, "")):
            return st
    raise KeyError(f"{jobname}: no step with {field} containing {needle}")


def drop_step(w, jobname, needle, field="run"):
    st = step_by(w, jobname, needle, field)
    w["jobs"][jobname]["steps"].remove(st)


def strip_var(w, jobname, var):
    j = w["jobs"][jobname]
    (j.get("env") or {}).pop(var, None)
    for st in steps_of(j):
        (st.get("env") or {}).pop(var, None)


def lanes_step(w): return step_by(w, "suites-lanes", "scripts/ci/lanes.sh")
def host_step(w): return step_by(w, "suites-host", "scripts/ci/host-tests.sh")
def db_step(w): return next(s for s in steps_of(w["jobs"]["postgres"]) if " pg:: " in str(s.get("run", "")) and s.get("env"))
def admin_step(w): return step_by(w, "postgres", "--test admin_durable")
def lib_step(w): return step_by(w, "postgres-lib", "pg-lib-part.py")
def lib_strategy(w): return w["jobs"]["postgres-lib"]["strategy"]
def conf_step(w): return step_by(w, "postgres-conformance", PG_CONF_RUN)
def cache_of(w, n): return cache_steps(w["jobs"][n])[0]
def inc_step(w, n): return next(s for s in steps_of(w["jobs"][n]) if "CARGO_INCREMENTAL" in str(s.get("run", "")))


def mutations():
    def m_needs_lint(w): w["jobs"]["suites-host"]["needs"] = ["classify", "gate", "lint-test"]
    def m_verdict_needs(w): w["jobs"]["suites"]["needs"] = ["classify", "gate", "suites-host"]
    def m_verdict_if(w): w["jobs"]["suites"]["if"] = "${{ always() }}"
    def m_verdict_if_success(w): w["jobs"]["suites"]["if"] = "${{ success() }}"
    def m_verdict_if_dropped(w): w["jobs"]["suites"].pop("if")
    def m_verdict_toJSON(w): step_by(w, "suites", "ci-result.sh")["env"] = {"NEEDS": "x"}
    def m_verdict_builds(w): w["jobs"]["suites"]["steps"].append({"run": "cargo build"})
    def m_verdict_name(w): w["jobs"]["suites"]["name"] = "other"
    def m_verdict_coe(w): step_by(w, "suites", "ci-result.sh")["continue-on-error"] = True
    def m_verdict_step_if(w): step_by(w, "suites", "ci-result.sh")["if"] = "${{ false }}"
    def m_verdict_or_true(w): step_by(w, "suites", "ci-result.sh")["run"] += " || true"
    def m_suites_job_coe(w): w["jobs"]["suites"]["continue-on-error"] = True
    def m_host_job_coe(w): w["jobs"]["suites-host"]["continue-on-error"] = True
    def m_lanes_job_coe(w): w["jobs"]["suites-lanes"]["continue-on-error"] = "true"
    def m_gate_job_coe(w): w["jobs"]["gate"]["continue-on-error"] = True
    def m_gate_if(w): w["jobs"]["gate"]["if"] = "${{ !cancelled() }}"
    def m_gate_unsafe(w): drop_step(w, "gate", "make check-unsafe")
    def m_gate_unsafe_coe(w): step_by(w, "gate", "make check-unsafe")["continue-on-error"] = True
    def m_gate_clippy(w): step_by(w, "gate", "cargo clippy")["run"] = "cargo clippy -p restactd -- -D warnings"
    def m_gate_clippy_coe(w): step_by(w, "gate", "cargo clippy")["continue-on-error"] = True
    def m_gate_clippy_or_true(w): step_by(w, "gate", "cargo clippy")["run"] += " || true"
    def m_gate_clippy_exclude(w): step_by(w, "gate", "cargo clippy")["run"] = "cargo clippy --workspace --exclude restactd --all-targets -- -D warnings"
    def m_gate_saves(w): cache_of(w, "gate").setdefault("with", {})["save-if"] = "${{ github.ref == 'refs/heads/main' }}"
    def m_otel_nogate(w): w["jobs"]["otel"]["needs"] = ["classify"]
    def m_otel_always(w): w["jobs"]["otel"]["if"] = "${{ always() || needs.gate.result == 'success' }}"
    def m_pg_if(w): w["jobs"]["postgres"]["if"] = "${{ !cancelled() }}"
    def m_pg_filter(w):
        st = db_step(w)
        st["run"] = st["run"].replace(" pg:: ", " pg::webhook_replay_tests ")
    def pg_run(change):
        def m(w):
            st = db_step(w)
            st["run"] = change(str(st["run"]).strip())
        return m
    m_pg_skip = pg_run(lambda r: f"{r} --skip pg::webhook_replay_tests")
    m_pg_or_true = pg_run(lambda r: f"{r} || true")
    m_pg_comment = pg_run(lambda r: f"# {r}\ntrue")
    def m_pg_step_if(w): db_step(w)["if"] = "${{ false }}"
    def m_pg_no_url(w): db_step(w)["env"].pop("RESTACT_DATABASE_URL")
    def m_pg_no_require(w): db_step(w)["env"].pop("RESTACT_TEST_REQUIRE_PG")
    def m_admin_filter(w): admin_step(w)["run"] += " -- seed_dirs::"
    def m_admin_no_feature(w): admin_step(w)["run"] = "cargo test -p restactd --test admin_durable"
    def m_admin_dropped(w): drop_step(w, "postgres", "--test admin_durable")
    def m_admin_step_if(w): admin_step(w)["if"] = "${{ false }}"
    def m_admin_coe(w): admin_step(w)["continue-on-error"] = True
    def m_admin_no_url(w): admin_step(w)["env"].pop("RESTACT_DATABASE_URL")
    def m_admin_no_require(w): admin_step(w)["env"].pop("RESTACT_TEST_REQUIRE_PG")
    def m_admin_no_js(w): admin_step(w)["env"].pop("RESTACT_REQUIRE_JS")
    def m_admin_no_demo(w): admin_step(w)["env"].pop("RESTACT_REQUIRE_DEMO")
    def lib_run(change):
        def m(w): lib_step(w)["run"] = change(str(lib_step(w)["run"]).strip())
        return m
    m_lib_filter = lib_run(lambda r: f"{r} -- pg::")
    m_lib_skip = lib_run(lambda r: f"{r} -- --skip pg::")
    m_lib_or_true = lib_run(lambda r: f"{r} || true")
    m_lib_comment = lib_run(lambda r: f"# {r}\ntrue")
    def m_lib_step_if(w): lib_step(w)["if"] = "${{ false }}"
    def m_lib_job_coe(w): w["jobs"]["postgres-lib"]["continue-on-error"] = True
    def m_lib_never(w): w["jobs"]["postgres-lib"]["if"] = PG_LIB_IF.replace(" }}", " && github.event_name != 'schedule' }}")
    def m_lib_every_run(w): w["jobs"]["postgres-lib"]["if"] = w["jobs"]["otel"]["if"]
    def m_lib_in_verdict(w): w["jobs"]["suites"]["needs"].append("postgres-lib")
    def m_lib_dropped(w): w["jobs"].pop("postgres-lib")
    def m_lib_whole(w): lib_step(w)["run"] = "cargo test -p restactd --features postgres --lib --no-fail-fast"
    def m_lib_part_fixed(w): lib_step(w)["env"]["PART"] = "0"
    def m_lib_parts_fixed(w): lib_step(w)["env"]["PARTS"] = "2"
    def m_lib_fail_fast(w): lib_strategy(w).pop("fail-fast")
    def m_lib_no_matrix(w): w["jobs"]["postgres-lib"].pop("strategy")
    def m_lib_part_gap(w): lib_strategy(w)["matrix"]["part"] = [1, 3]
    def m_lib_part_excluded(w): lib_strategy(w)["matrix"]["exclude"] = [{"part": 2}]
    def m_lib_no_service(w): w["jobs"]["postgres-lib"].pop("services")
    def m_lib_no_url(w): lib_step(w)["env"].pop("RESTACT_DATABASE_URL")
    def m_lib_no_require(w): lib_step(w)["env"].pop("RESTACT_TEST_REQUIRE_PG")
    def m_lib_no_js(w): lib_step(w)["env"].pop("RESTACT_REQUIRE_JS")
    def m_conf_dropped(w): w["jobs"].pop("postgres-conformance")
    def m_conf_every_run(w): w["jobs"]["postgres-conformance"]["if"] = w["jobs"]["otel"]["if"]
    def m_conf_job_coe(w): w["jobs"]["postgres-conformance"]["continue-on-error"] = True
    def m_conf_step_if(w): conf_step(w)["if"] = "${{ false }}"
    def m_conf_or_true(w): conf_step(w)["run"] += " || true"
    def m_conf_no_url(w): conf_step(w)["env"].pop("RESTACT_DATABASE_URL")
    def m_conf_other_leg(w): conf_step(w)["env"]["RESTACT_CONFORMANCE_LEGS"] = "all"
    def m_conf_no_js(w): conf_step(w)["env"].pop("RESTACT_REQUIRE_JS")
    def m_conf_only_step(w): conf_step(w)["env"]["RESTACT_CONFORMANCE_ONLY"] = "CORE/DISC-01"
    def m_conf_only_job(w): w["jobs"]["postgres-conformance"]["env"] = {"RESTACT_CONFORMANCE_ONLY": "CORE/DISC-01"}
    def m_conf_no_setup_wf(w): w.setdefault("env", {})["RESTACT_CONFORMANCE_NO_SETUP"] = "1"
    def m_conf_no_py(w): conf_step(w)["env"].pop("RESTACT_REQUIRE_PY")
    def m_no_build(w): drop_step(w, "suites-lanes", "build-py-runner")
    def m_build_coe(w): step_by(w, "suites-host", "build-js-runner")["continue-on-error"] = True
    def m_build_if(w): step_by(w, "suites-lanes", "build-examples")["if"] = "${{ false }}"
    def m_no_require(w): strip_var(w, "suites-host", "RESTACT_REQUIRE_JS")
    def m_require_moved(w):
        strip_var(w, "suites-lanes", "RESTACT_REQUIRE_PY")
        w["jobs"]["suites-lanes"]["steps"][0].setdefault("env", {})["RESTACT_REQUIRE_PY"] = "1"
    def m_lanes_unset(w): lanes_step(w)["env"].pop("RESTACT_LANES")
    def m_host_lanes(w): w["jobs"]["suites-host"]["steps"].append({"run": "bash scripts/ci/lanes.sh"})
    def m_lanes_host(w): w["jobs"]["suites-lanes"]["steps"].append({"run": "scripts/ci/host-tests.sh"})
    def m_host_coe(w): host_step(w)["continue-on-error"] = True
    def m_host_or_true(w): host_step(w)["run"] += " || true"
    def m_host_or_echo(w): host_step(w)["run"] += " || echo ok"
    def m_host_if(w): host_step(w)["if"] = "${{ false }}"
    def m_lanes_coe(w): lanes_step(w)["continue-on-error"] = True
    def m_lanes_semicolon_true(w): lanes_step(w)["run"] += "; true"
    def m_lanes_if(w): lanes_step(w)["if"] = "${{ github.event_name == 'push' }}"
    def m_mcp(w): lanes_step(w)["env"]["RESTACT_GATE_MCP"] = "1"
    def m_plugins(w): lanes_step(w)["env"]["RESTACT_GATE_PLUGINS_E2E"] = "1"
    def m_upload(w): step_by(w, "suites-lanes", "upload-artifact", "uses")["if"] = "${{ success() }}"
    def m_keys(w): cache_of(w, "suites-lanes")["with"]["shared-key"] = cache_of(w, "suites-host")["with"]["shared-key"]
    def m_lanes_nosave(w): cache_of(w, "suites-lanes")["with"]["save-if"] = False
    def m_host_nosave(w): cache_of(w, "suites-host")["with"]["save-if"] = False
    def m_save_anywhere(w): cache_of(w, "suites-host")["with"]["save-if"] = True
    def m_pr_saves(w): w["jobs"]["otel"]["steps"].append({"uses": "Swatinem/rust-cache@v2", "with": {"shared-key": "otel"}})
    def m_static_classify(w): w["jobs"]["static"]["needs"] = "classify"
    def m_supply_classify(w): w["jobs"]["supply-chain"]["needs"] = ["classify"]
    def m_timeout(w): w["jobs"]["otel"].pop("timeout-minutes")
    def m_step_timeout(w): lanes_step(w)["timeout-minutes"] = w["jobs"]["suites-lanes"]["timeout-minutes"]
    def m_step_notimeout(w): lanes_step(w).pop("timeout-minutes")
    def m_job_timeout_fixed(w): w["jobs"]["suites-lanes"]["timeout-minutes"] = 75
    def m_serial_squeezed(w): lanes_step(w)["timeout-minutes"] = "${{ (inputs.lanes || vars.RESTACT_CI_LANES || '1') == '1' && 130 || 65 }}"
    def m_serial_parallel_swapped(w):
        for t in (w["jobs"]["suites-lanes"], lanes_step(w)):
            t["timeout-minutes"] = re.sub(r"&& (\d+) \|\| (\d+)", r"&& \2 || \1", t["timeout-minutes"])
    def m_main_cancelled(w): w["concurrency"]["cancel-in-progress"] = True
    def m_no_schedule(w): triggers(w).pop("schedule")
    def m_sched_shares_group(w): w["concurrency"]["group"] = "${{ github.workflow }}-${{ github.ref }}"
    def m_sched_group_suffix(w): w["concurrency"]["group"] = "${{ github.workflow }}-${{ github.ref }}-schedule"
    def m_group_not_per_ref(w): w["concurrency"]["group"] = "${{ github.workflow }}-${{ github.event_name }}"
    def m_cache_if_or(w): cache_of(w, "suites-host")["if"] = "${{ github.ref != 'refs/heads/x' || github.event_name != 'schedule' }}"
    def m_incremental_dropped(w): w["jobs"]["suites-host"]["steps"].remove(inc_step(w, "suites-host"))
    def m_incremental_unconditional(w): inc_step(w, "gate").pop("if")
    def m_incremental_on(w): inc_step(w, "suites-lanes")["run"] = 'echo CARGO_INCREMENTAL=1 >> "$GITHUB_ENV"'
    def m_incremental_other_event(w): inc_step(w, "gate")["if"] = "github.event_name == 'push'"
    def m_cache_if_dropped(w): cache_of(w, "suites-host").pop("if")
    def m_cache_if_other(w): cache_of(w, "suites-lanes")["if"] = "${{ github.event_name == 'push' }}"
    def m_gate_cache_if_dropped(w): cache_of(w, "gate").pop("if")
    def m_actions_cache(w): w["jobs"]["otel"]["steps"].append({"uses": "actions/cache@v4", "with": {"path": "x", "key": "k"}})
    def m_setup_cache(w): w["jobs"]["static"]["steps"].append({"uses": "actions/setup-python@v6", "with": {"cache": "pip"}})
    def m_gates_gone(w):
        for st in steps_of(w["jobs"]["static"]):
            st["run"] = re.sub(r"\s(check-bare-wait-selftest|check-bare-wait|cpu-probe-test)(?![\w-])", "", str(st.get("run", "")))
    def m_one_gate_gone(w):
        for st in steps_of(w["jobs"]["static"]):
            st["run"] = re.sub(r"\scpu-probe-test(?![\w-])", "", str(st.get("run", "")))
    def m_net_retry_gone(w): (w.get("env") or {}).pop("CARGO_NET_RETRY", None)
    def m_net_retry_value(w): w.setdefault("env", {})["CARGO_NET_RETRY"] = 3
    def m_net_retry_job(w): w["jobs"]["static"].setdefault("env", {})["CARGO_NET_RETRY"] = 0
    def m_net_retry_step(w): w["jobs"]["static"]["steps"][0].setdefault("env", {})["CARGO_NET_RETRY"] = "1"
    def m_net_retry_export(w): w["jobs"]["static"]["steps"].append({"run": "export CARGO_NET_RETRY=0"})
    def m_curl_bare(w): w["jobs"]["static"]["steps"].append({"run": "curl -fsSL -o x https://example.invalid/x"})
    def m_curl_no_delay(w): w["jobs"]["static"]["steps"].append({"run": "curl -fsSL --retry 5 --retry-all-errors -o x \\\n  https://example.invalid/x"})
    def m_curl_no_all(w): w["jobs"]["static"]["steps"].append({"run": "curl --retry 5 --retry-delay 2 https://example.invalid/x"})
    def m_curl_retry_zero(w): w["jobs"]["static"]["steps"].append({"run": "curl -fsSL --retry 0 --retry-all-errors --retry-delay 2 -o x https://example.invalid/x"})
    def m_curl_backtick(w): w["jobs"]["static"]["steps"].append({"run": "v=`curl -fsSL -o x https://example.invalid/x`"})
    def m_curl_after_hash_brace(w): w["jobs"]["static"]["steps"].append({"run": 'echo "${#x}"; curl -fsSL -o x https://example.invalid/x'})
    def m_curl_piped(w): w["jobs"]["static"]["steps"].append({"run": "curl -fsSL --retry 5 --retry-all-errors --retry-delay 2 https://example.invalid/x | sh"})
    def m_apt_lowercase(w): w["jobs"]["static"]["steps"].append({"run": "sudo apt-get -o acquire::retries=3 update"})
    def m_apt_override(w): w["jobs"]["static"]["steps"].append({"run": "sudo apt-get -o Acquire::Retries=3 update"})
    def m_base_ref_dropped(w): step_by(w, "classify", "classify-event.sh")["env"].pop("BASE_REF")
    def m_base_ref_head(w): step_by(w, "classify", "classify-event.sh")["env"]["BASE_REF"] = "${{ github.event.pull_request.head.ref }}"
    def m_base_ref_inlined(w):
        st = step_by(w, "classify", "classify-event.sh")
        st["env"].pop("BASE_REF")
        st["run"] = st["run"].replace('"$BASE_REF"', BASE_REF_EXPR)
    def m_base_ref_unpassed(w):
        st = step_by(w, "classify", "classify-event.sh")
        st["run"] = st["run"].replace(' "$BASE_REF"', "")
    def m_typo(w): w["jobs"]["wasm-runner"]["needs"] = ["classify", "gat"]
    def m_gate_heavy_only(w): w["jobs"]["gate"]["if"] = "${{ !cancelled() && needs.classify.outputs.heavy != 'false' }}"
    def m_compile_output(w): w["jobs"]["classify"]["outputs"].pop("compile")
    def m_heavy_dropped(w): w["jobs"]["otel"]["if"] = "${{ !cancelled() && needs.gate.result == 'success' }}"
    def m_heavy_or(w): w["jobs"]["postgres"]["if"] = "${{ !cancelled() && needs.gate.result == 'success' && needs.classify.outputs.heavy != 'false' || needs.gate.result == 'success' }}"
    def m_new_behind_gate(w): w["jobs"]["extra"] = {"runs-on": "ubuntu-26.04", "needs": ["gate"], "timeout-minutes": 5, "if": "${{ !cancelled() && needs.gate.result == 'success' }}", "steps": [{"run": "make x"}]}
    return sorted((k, v) for k, v in locals().items() if k.startswith("m_") and callable(v))


def selftest():
    root = pathlib.Path(__file__).resolve().parents[2]
    good = load(pathlib.Path(__file__).parent / "testdata" / "ci-jobs-good.yml")
    real = load(root / ".github/workflows/ci.yml")
    base_real = check(real)
    fail = 0

    def report(label, ok, detail=""):
        nonlocal fail
        print(("ok   " if ok else "FAIL ") + label + (f": {detail}" if detail and not ok else ""))
        fail |= not ok

    e = check(good)
    report("good fixture has no findings", not e, "; ".join(e))
    # A group keyed on the event name separates the two just as well as the fixture's expression does.
    w = copy.deepcopy(good)
    w["concurrency"]["group"] = "${{ github.workflow }}-${{ github.event_name }}-${{ github.ref }}"
    e = check(w)
    report("an event_name concurrency group is accepted", not e, "; ".join(e))
    action = load(root / ".github/actions/node-toolchain/action.yml")
    e = action_errors(action)
    report("node-toolchain turns the package-manager cache off on schedule", not e, "; ".join(e))
    for label, val in (("dropped", None), ("on", True), ("unconditional off", False)):
        a = copy.deepcopy(action)
        sw = setup_node_with(a)
        sw.pop("package-manager-cache", None)
        if val is not None:
            sw["package-manager-cache"] = val
        report(f"node-toolchain package-manager-cache {label} is refused", bool(action_errors(a)), "no finding")
    for name, mut in mutations():
        w = copy.deepcopy(good)
        mut(w)
        report(f"{name[2:]} is refused (fixture)", bool(check(w)), "no finding")
        # The same mutation on the real workflow, so a rule that only fits the fixture's shape cannot pass unnoticed.
        # A finding the unmutated workflow already has hides the mutation's, so that case is skipped, not passed.
        w = copy.deepcopy(real)
        try:
            mut(w)
        except (KeyError, IndexError, StopIteration) as ex:
            report(f"{name[2:]} applies to ci.yml", False, repr(ex))
            continue
        new = [x for x in check(w) if x not in base_real]
        if new:
            report(f"{name[2:]} is refused (ci.yml)", True)
        elif base_real:
            print(f"skip {name[2:]} (ci.yml): findings it would add are already present")
        else:
            report(f"{name[2:]} is refused (ci.yml)", False, "no finding")
    gates = " ".join(RETRY_GATES)
    report("Makefile rule accepts the full list", not makefile_rules(f"STATIC_GATES := a b\nSTATIC_GATES += {gates}\n"))
    report("Makefile rule reads a list with one gate per line", not makefile_rules("STATIC_GATES := \\\n  " + " \\\n  ".join(RETRY_GATES) + "\n"))
    report("Makefile rule refuses a missing gate", bool(makefile_rules("STATIC_GATES := a cpu-probe-test\n")))
    report("Makefile rule is not satisfied by a longer name", bool(makefile_rules(f"STATIC_GATES := {gates.replace('cpu-probe-test', 'cpu-probe-test-x')}\n")))
    return fail | tree_selftest()


def scan_tree(root):
    """Everything outside ci.yml's own graph: the retry rules over the other workflows, and the Makefile."""
    errs = []
    for sib in sorted(p for g in ("*.yml", "*.yaml") for p in (root / ".github/workflows").glob(g)):
        if sib.name != "ci.yml":
            errs += [f"{sib.name}: {e}" for e in retry_rules(load(sib))]
    for act in sorted(p for g in ("action.yml", "action.yaml") for p in (root / ".github/actions").glob("*/" + g)):
        steps = ((load(act) or {}).get("runs") or {}).get("steps")
        errs += [f"{act.parent.name}: {e}" for e in retry_rules({"jobs": {"action": {"steps": steps}}}, composite=True)]
    return errs + makefile_rules((root / "Makefile").read_text())


def tree_selftest():
    import tempfile
    fail = 0
    gates = "STATIC_GATES := " + " ".join(RETRY_GATES) + "\n"
    bare = "name: x\non: push\njobs:\n  j:\n    runs-on: ubuntu-26.04\n    steps:\n      - run: curl -fsSL -o x https://example.invalid/x\n"
    cargo = "name: x\non: push\njobs:\n  j:\n    runs-on: ubuntu-26.04\n    steps:\n      - run: cargo build\n"
    action = "name: a\nruns:\n  using: composite\n  steps:\n    - shell: bash\n      run: curl -fsSL -o x https://example.invalid/x\n"
    cells = (
        ("a clean tree passes", {}, True),
        ("a workflow with a bare curl is refused", {".github/workflows/w.yml": bare}, False),
        ("a .yaml workflow with a bare curl is refused", {".github/workflows/w.yaml": bare}, False),
        ("a composite action with a bare curl is refused", {".github/actions/a/action.yml": action}, False),
        ("a workflow that runs cargo without CARGO_NET_RETRY is refused", {".github/workflows/w.yml": cargo}, False),
        ("a workflow that runs cargo with CARGO_NET_RETRY passes", {".github/workflows/w.yml": cargo.replace("jobs:", "env:\n  CARGO_NET_RETRY: 10\njobs:")}, True),
    )
    for label, files, want in cells:
        with tempfile.TemporaryDirectory(prefix="ci-jobs.", dir=None) as d:
            root = pathlib.Path(d)
            (root / ".github/workflows").mkdir(parents=True)
            (root / "Makefile").write_text(gates)
            for rel, text in files.items():
                (root / rel).parent.mkdir(parents=True, exist_ok=True)
                (root / rel).write_text(text)
            got = not scan_tree(root)
        print(("ok   " if got == want else "FAIL ") + label)
        fail |= got != want
    return fail


def main(argv):
    if argv[1:] == ["--selftest"]:
        return selftest()
    p = argv[1] if len(argv) > 1 else str(pathlib.Path(__file__).resolve().parents[2] / ".github/workflows/ci.yml")
    errs = check(load(p))
    if len(argv) <= 1:
        errs += action_errors(load(pathlib.Path(__file__).resolve().parents[2] / ".github/actions/node-toolchain/action.yml"))
        errs += scan_tree(pathlib.Path(__file__).resolve().parents[2])
    for e in errs:
        print("check-ci-jobs: " + e, file=sys.stderr)
    if not errs:
        print("check-ci-jobs: ok")
    return 1 if errs else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
