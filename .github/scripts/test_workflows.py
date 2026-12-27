"""Checks on the workflow files themselves. Offline, standard library only;
reads .github/ next to this script and skips when that is not checked out.

Every action from outside this repository runs at a fixed commit:
`uses: owner/repo[/path]@<40 hex digits> # <version>`, the version being
the tag the commit was taken from (an update changes both together). A
tag can be moved by whoever controls the action's repository, a commit
SHA cannot. Local actions (./...) run from this repository's own commit.
"""
import os
import re
import unittest
from pathlib import PureWindowsPath
from unittest.mock import mock_open, patch

GITHUB_DIR = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), os.pardir))
WORKFLOWS_DIR = os.path.join(GITHUB_DIR, "workflows")
HAVE_WORKFLOWS = os.path.isdir(WORKFLOWS_DIR)

USES_RE = re.compile(r"^\s*(?:-\s+)?uses:\s*(?P<ref>[^\s#]+)(?P<rest>.*)$")
PINNED_RE = re.compile(r"(?P<repo>[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)(?:/[A-Za-z0-9_.-]+)*@(?P<sha>[0-9a-f]{40})")
VERSION_COMMENT_RE = re.compile(r"\s+#\s+(?P<version>v\d+(?:\.\d+)*)\s*")


def workflow_files():
    """Every workflow file and every action defined in this repository."""
    out = []
    for sub in ("workflows", "actions"):
        for dirpath, _dirs, files in os.walk(os.path.join(GITHUB_DIR, sub)):
            out += [os.path.join(dirpath, f) for f in files if f.endswith((".yml", ".yaml"))]
    return sorted(out)


def uses_lines():
    """(where, ref, rest of the line) for every `uses:` line."""
    for path in workflow_files():
        with open(path, encoding="utf-8") as fh:
            for n, line in enumerate(fh.read().splitlines(), 1):
                m = USES_RE.match(line)
                if m:
                    yield f"{os.path.relpath(path, GITHUB_DIR)}:{n}", m.group("ref"), m.group("rest")


def _depth(line):
    return len(line) - len(line.lstrip(" "))


def _content(line):
    return bool(line.strip()) and not line.lstrip().startswith("#")


def jobs_steps(name):
    """{job id: [step, ...]} of .github/workflows/<name>, each step the list
    of its lines. Read by indentation, which is enough for these block-style
    files: jobs are the keys one level under `jobs:`, steps the `- ` items
    of a job's `steps:` list."""
    with open(os.path.join(WORKFLOWS_DIR, name), encoding="utf-8") as fh:
        lines = fh.read().splitlines()
    jobs, job, job_depth, in_jobs, i = {}, None, None, False, 0
    while i < len(lines):
        line = lines[i]
        i += 1
        if not _content(line):
            continue
        if _depth(line) == 0:
            in_jobs = line.rstrip() == "jobs:"
            continue
        if not in_jobs:
            continue
        job_depth = _depth(line) if job_depth is None else job_depth
        if _depth(line) == job_depth:
            job = line.strip().rstrip(":")
            jobs[job] = []
        elif job is not None and line.strip() == "steps:":
            item = None
            while i < len(lines):
                cur = lines[i]
                if _content(cur):
                    item = _depth(cur) if item is None else item
                    if _depth(cur) < item or (_depth(cur) == item and not cur.lstrip().startswith("- ")):
                        break
                    if _depth(cur) == item:
                        jobs[job].append([])
                if jobs[job]:
                    jobs[job][-1].append(cur)
                i += 1
    return jobs


def job_fields(name):
    """{job id: {key: value}} of the keys directly under each job of
    .github/workflows/<name>, each value as written on the key's line (a
    trailing comment dropped; empty for a block such as `steps:`)."""
    with open(os.path.join(WORKFLOWS_DIR, name), encoding="utf-8") as fh:
        lines = fh.read().splitlines()
    jobs, job, job_depth, key_depth, in_jobs = {}, None, None, None, False
    for line in lines:
        if not _content(line):
            continue
        if _depth(line) == 0:
            in_jobs = line.rstrip() == "jobs:"
            continue
        if not in_jobs:
            continue
        job_depth = _depth(line) if job_depth is None else job_depth
        if _depth(line) == job_depth:
            job, key_depth = line.strip().rstrip(":"), None
            jobs[job] = {}
        elif job is not None:
            key_depth = _depth(line) if key_depth is None else key_depth
            m = re.match(r"""^\s*(?P<quote>['"]?)(?P<key>[A-Za-z0-9_-]+)(?P=quote)\s*:\s*(?P<value>.*?)\s*$""", line)
            if _depth(line) == key_depth and m:
                jobs[job][m["key"]] = re.sub(r"\s+#.*$", "", m["value"])
    return jobs



def job_lines(name):
    """(job id, line) for every line under `jobs:` of .github/workflows/<name>
    below a job's own line: its keys, steps, env, conditions."""
    with open(os.path.join(WORKFLOWS_DIR, name), encoding="utf-8") as fh:
        lines = fh.read().splitlines()
    out, job, job_depth, in_jobs = [], None, None, False
    for line in lines:
        if _content(line) and _depth(line) == 0:
            in_jobs, job = line.rstrip() == "jobs:", None
            continue
        if not in_jobs:
            continue
        if _content(line):
            job_depth = _depth(line) if job_depth is None else job_depth
            if _depth(line) == job_depth:
                job = line.strip().rstrip(":")
                continue
        if job is not None:
            out.append((job, line))
    return out

def step_field(step, key):
    """The value of one of a step's own keys (`uses`, `if`, `run`, ...) as
    written on its line, or None."""
    base = _depth(step[0]) + 2
    for k, line in enumerate(step):
        text = line.lstrip()[2:] if k == 0 else line
        if (k == 0 or _depth(line) == base) and _content(line):
            # A key may be written plain, 'single-' or "double-quoted".
            m = re.match(rf"""^\s*(?P<quote>['"]?){re.escape(key)}(?P=quote)\s*:\s*(?P<value>.*?)\s*$""", text)
            if m:
                return m["value"]
    return None


def step_with(step, key, block="with"):
    """One of a step's `with:` inputs (or of another of its blocks, such as
    `env:`) as written (a trailing comment dropped), or None."""
    base = _depth(step[0]) + 2
    in_with, child = False, None
    for k, line in enumerate(step):
        text = " " * base + line.lstrip()[2:] if k == 0 else line
        if not _content(text):
            continue
        if _depth(text) <= base:
            in_with, child = _depth(text) == base and text.strip() == f"{block}:", None
            continue
        if in_with:
            child = _depth(text) if child is None else child
            m = re.match(rf"^\s*{re.escape(key)}:\s*(.*?)\s*$", text)
            if _depth(text) == child and m:
                return re.sub(r"\s+#.*$", "", m.group(1))
    return None


def step_text(step):
    return "\n".join(step)


def step_script(step):
    """The commands of a step's `run:` script, stripped, without blank and
    comment lines."""
    base = _depth(step[0]) + 2
    out, inside = [], False
    for k, line in enumerate(step):
        text = " " * base + line.lstrip()[2:] if k == 0 else line
        if text.strip() and _depth(text) <= base:
            m = re.match(r"^\s*run:\s*(.*?)\s*$", text)
            inside = bool(m) and _depth(text) == base and m.group(1) in ("|", "|-", ">", ">-")
            if m and _depth(text) == base and not inside:
                out.append(m.group(1))
        elif inside and _content(text):
            out.append(text.strip())
    return out


# Commands that delete or empty files and folders: Remove-Item and its
# aliases, Clear-Content / Clear-Item, .NET Delete(), cmd's rd / del,
# robocopy (whose /MIR and /PURGE delete), git clean.
DELETE_RE = re.compile(r"(?i)(?<![\w$-])(?:Remove-Item|ri|rm|rmdir|rd|del|erase|Clear-Content|Clear-Item)(?![\w-])"
                       r"|::Delete\(|\.Delete\(|(?<![\w-])robocopy(?![\w-])|\bgit\s+clean\b")


def expression(value):
    """`${{ x }}` or `x` as x with its whitespace removed."""
    m = re.fullmatch(r"\$\{\{(.*)\}\}", (value or "").strip())
    return re.sub(r"\s+", "", m.group(1) if m else (value or ""))


def job_block(name, job, key):
    """The content lines of the block under one of a job's keys in
    .github/workflows/<name> (`permissions:`, a `>-` condition), each
    stripped, comments dropped."""
    out, key_depth, inside = [], None, False
    for j, line in job_lines(name):
        if j != job or not _content(line):
            continue
        key_depth = _depth(line) if key_depth is None else key_depth
        if _depth(line) <= key_depth:
            inside = _depth(line) == key_depth and re.match(rf"^\s*{re.escape(key)}\s*:", line) is not None
        elif inside:
            out.append(re.sub(r"\s+#.*$", "", line.strip()))
    return out


def job_condition(name, job):
    """A job's `if:` as one line (a `>-` block joined), or None."""
    value = job_fields(name)[job].get("if")
    if value in ("|", "|-", ">", ">-"):
        return " ".join(job_block(name, job, "if"))
    return value


def needs_of(fields):
    """The jobs a job's `needs:` names, written `x` or `[x, y]`."""
    return [n.strip() for n in (fields.get("needs") or "").strip("[] ").split(",") if n.strip()]


def conjuncts(expr):
    """The terms `&&` joins at the top level of an expression whose
    whitespace is removed (see expression), or None when `||` joins terms
    there: then no single term has to hold."""
    terms, depth, quoted, start, i = [], 0, False, 0, 0
    while i < len(expr):
        c = expr[i]
        if c == "'":
            quoted = not quoted
        elif not quoted and c in "()":
            depth += 1 if c == "(" else -1
        elif not quoted and depth == 0 and expr.startswith("||", i):
            return None
        elif not quoted and depth == 0 and expr.startswith("&&", i):
            terms.append(expr[start:i])
            start = i = i + 2
            continue
        i += 1
    return terms + [expr[start:]]


STATUS_RE = re.compile(r"(?:always|cancelled|failure|success)\(\)")


def gated_on(name, root):
    """The jobs of .github/workflows/<name> that can run only once job
    `root` has succeeded in the run. A job whose `if:` has no status
    function (success(), always(), cancelled(), failure()) gets GitHub's
    default success(): it runs only when every job it needs succeeded (a
    failed, cancelled or skipped one did not), so it is gated when one of
    those is. A status function replaces the default; then the job is
    gated only when its `if:` requires `needs.<job>.result == 'success'` of
    a gated job it needs, as a term that has to hold on its own (joined by
    `&&` at the top level)."""
    fields = job_fields(name)
    gated, grew = {root}, True
    while grew:
        grew = False
        for job, f in fields.items():
            cond = expression(job_condition(name, job))
            terms = conjuncts(cond)
            if job in gated or terms is None:
                continue
            needs = needs_of(f)
            statuses = STATUS_RE.findall(cond)
            if not statuses or (statuses == ["success()"] and "success()" in terms):
                ok = any(n in gated for n in needs)
            else:
                ok = any(f"needs.{n}.result=='success'" in terms for n in needs if n in gated)
            if ok:
                gated.add(job)
                grew = True
    return gated


def lifecycle_chains():
    """The chains of installer-lifecycle.yml's matrix, as written
    (`chain: [a, b, c]`)."""
    for job, line in job_lines("installer-lifecycle.yml"):
        m = re.fullmatch(r"\s+chain:\s*\[(.*)\]", re.sub(r"\s+#.*$", "", line.rstrip()))
        if job == "lifecycle" and m:
            return [c.strip() for c in m.group(1).split(",") if c.strip()]
    return []


def step_chain(step):
    """The chain a step of the lifecycle runs in: None when its `if:` names
    no chain (it runs in every chain), the chain when it names exactly one
    as a term that has to hold on its own (`matrix.chain == '<chain>'`,
    joined by `&&` at the top level) and the matrix nowhere else, and "?"
    otherwise (two chains, a chain left out, ...)."""
    cond = expression(step_field(step, "if"))
    if "matrix." not in cond:
        return None
    named = [t for t in (conjuncts(cond) or []) if re.fullmatch(r"matrix\.chain=='[^']+'", t)]
    if len(named) == 1 and cond.count("matrix.") == 1:
        return named[0][len("matrix.chain=='"):-1]
    return "?"


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class ActionPins(unittest.TestCase):
    def test_every_outside_action_is_pinned_to_a_commit_with_its_version(self):
        refs = list(uses_lines())
        self.assertGreater(len(refs), 0)
        bad = [f"{where}: {ref}{rest}" for where, ref, rest in refs
               if not ref.startswith("./")
               and not (PINNED_RE.fullmatch(ref) and VERSION_COMMENT_RE.fullmatch(rest))]
        self.assertEqual(bad, [], "write uses: owner/repo@<full commit SHA> # <version tag of that commit>")

    def test_one_commit_per_action_version(self):
        # actions/cache, actions/cache/restore and actions/cache/save are one
        # repository: the same version must name the same commit everywhere.
        commits = {}
        for where, ref, rest in uses_lines():
            pin, comment = PINNED_RE.fullmatch(ref), VERSION_COMMENT_RE.fullmatch(rest)
            if pin and comment:
                key = (pin.group("repo").lower(), comment.group("version"))
                commits.setdefault(key, {}).setdefault(pin.group("sha"), []).append(where)
        self.assertEqual({k: v for k, v in commits.items() if len(v) > 1}, {})


NOT_ON_TAGS = "!startsWith(github.ref,'refs/tags/v')"


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class ReleaseBuild(unittest.TestCase):
    def test_the_install_guide_does_not_promise_certification_for_an_attested_driver(self):
        with open(os.path.join(GITHUB_DIR, "scripts", "Get-AttestedDriver.ps1"), encoding="utf-8") as fh:
            lookup = fh.read()
        with open(os.path.join(os.path.dirname(GITHUB_DIR), "README.md"), encoding="utf-8") as fh:
            guide = fh.read().split("## Install\n", 1)[1].split("\n## ", 1)[0]
        if "$certified -or $m.attested -eq $true" in lookup:
            self.assertFalse("Microsoft has certified the driver." in " ".join(guide.split()),
                             "the guide promises certification for a stable installer that accepts attestation alone")

    def test_the_release_exe_is_compiled_without_a_restored_rust_cache(self):
        # The job that compiles the service exe a tag run hands to signing
        # restores no Rust cache on v* tags: an entry an earlier run wrote
        # could otherwise put prebuilt artifacts into the signed binary.
        steps = jobs_steps("build.yml")["build"]
        self.assertTrue(any("cargo build --release" in step_text(s) for s in steps))
        caches = [s for s in steps if "Swatinem/rust-cache@" in (step_field(s, "uses") or "")]
        self.assertTrue(caches)
        for s in caches:
            self.assertEqual(expression(step_field(s, "if")), NOT_ON_TAGS, step_text(s))

    def test_release_tag_builds_get_more_time(self):
        # Without the Rust cache every tag build compiles every dependency
        # (other runs do only when the cache misses). A timeout there fails
        # the release, and a re-run compiles cold again.
        timeout = expression(job_fields("build.yml")["build"]["timeout-minutes"])
        m = re.fullmatch(r"startsWith\(github\.ref,'refs/tags/v'\)&&(\d+)\|\|(\d+)", timeout)
        self.assertTrue(m, timeout)
        self.assertGreater(int(m.group(1)), int(m.group(2)))

    def test_the_tests_keep_a_rust_cache_of_their_own_and_none_on_tags(self):
        # The tests that gate a release are compiled on v* tags with nothing
        # restored from an entry another run wrote, as the release exe is,
        # and get the build's time for it. Elsewhere the job keeps an entry
        # of its own: rust-cache keys on the job's id when no key is given.
        steps = jobs_steps("build.yml")["test"]
        caches = [s for s in steps if "Swatinem/rust-cache@" in (step_field(s, "uses") or "")]
        self.assertEqual(len(caches), 1)
        self.assertEqual(expression(step_field(caches[0], "if")), NOT_ON_TAGS, step_text(caches[0]))
        self.assertEqual((step_with(caches[0], "shared-key"), step_with(caches[0], "key")), (None, None))
        fields = job_fields("build.yml")
        self.assertEqual(fields["test"]["timeout-minutes"], fields["build"]["timeout-minutes"])

    def test_rust_caches_are_saved_by_runs_on_main_only(self):
        # Every other run restores main's entries (or, in the workflows that
        # run on rig branches, saves none at all), so pull requests and
        # dispatches don't fill the repository's cache budget with entries
        # of their own.
        saving = {}
        for name in sorted(os.listdir(WORKFLOWS_DIR)):
            if not name.endswith((".yml", ".yaml")):
                continue
            for job, steps in jobs_steps(name).items():
                for s in steps:
                    if (step_field(s, "uses") or "").startswith("Swatinem/rust-cache@"):
                        saving[(name, job)] = expression(step_with(s, "save-if"))
        self.assertEqual({k: v for k, v in saving.items() if k[0] == "build.yml"},
                         {("build.yml", job): "github.ref=='refs/heads/main'" for job in ("build", "test", "msrv")})
        self.assertEqual({k: v for k, v in saving.items() if k[0] != "build.yml" and v != "false"}, {})

    def test_only_the_tests_build_without_lto(self):
        # Nothing the test job builds ships, so it links without LTO; the
        # exe `build` hands to signing keeps service/Cargo.toml's release
        # profile: no CARGO_PROFILE_ setting anywhere else in the file.
        self.assertEqual(job_block("build.yml", "test", "env"), ['CARGO_PROFILE_RELEASE_LTO: "off"'])
        settings = [(job, line.strip()) for job, line in job_lines("build.yml")
                    if _content(line) and "CARGO_PROFILE_" in re.sub(r"\s+#.*$", "", line)]
        self.assertEqual(settings, [("test", 'CARGO_PROFILE_RELEASE_LTO: "off"')])
        self.assertNotIn("CARGO_PROFILE_", "\n".join(top_block("build.yml", "env")))

    def test_on_a_tag_the_tests_are_built_with_the_versions_the_release_exe_gets(self):
        # The crate version stamped from the tag the same way, the tag's
        # version checked against Compute version's pattern first, and the
        # same STS_RELEASE_VERSION.
        jobs = jobs_steps("build.yml")
        build = {step_field(s, "name"): s for s in jobs["build"]}
        test = {step_field(s, "name"): s for s in jobs["test"]}
        stamp = "Stamp crate version from the tag (tag builds only)"
        for steps in (build, test):
            self.assertEqual(expression(step_field(steps[stamp], "if")), "startsWith(github.ref,'refs/tags/v')")
        self.assertEqual(step_field(test[stamp], "id"), "ver")
        rewrite = lambda step: [line for line in step_script(step) if "$re" in line]
        self.assertEqual(len(rewrite(build[stamp])), 3)
        self.assertEqual(rewrite(test[stamp]), rewrite(build[stamp]))
        pattern = lambda step: re.findall(r"-cnotmatch '([^']+)'", "\n".join(step_script(step)))
        self.assertEqual(len(pattern(build["Compute version"])), 1)
        self.assertEqual(pattern(test[stamp]), pattern(build["Compute version"]))
        self.assertIn('$v = $env:GITHUB_REF.Substring("refs/tags/v".Length)', step_script(test[stamp]))
        run = test["Test service (unit tests + live update-check fetch)"]
        self.assertEqual(step_with(run, "STS_RELEASE_VERSION", "env"),
                         step_with(build["Build service (cargo --release)"], "STS_RELEASE_VERSION", "env"))

    def test_the_apps_symbols_are_kept_as_an_artifact_and_never_staged_into_setup(self):
        # The release profile writes the app's line tables to a PDB (only
        # while nothing is stripped); the build keeps it as an artifact of
        # its own, a tag's for 90 days, and copies it nowhere else.
        with open(os.path.join(GITHUB_DIR, "..", "service", "Cargo.toml"), encoding="utf-8") as fh:
            release = re.search(r"(?ms)^\[profile\.release\]\n(.*?)^\[", fh.read()).group(1)
        self.assertRegex(release, r'(?m)^debug = "line-tables-only"$')
        self.assertRegex(release, r'(?m)^strip = "none"$')
        steps = jobs_steps("build.yml")["build"]
        kept = [s for s in steps if "stream_to_speaker.pdb" in step_text(s)]
        self.assertEqual([step_field(s, "name") for s in kept], ["Upload the app's symbols"])
        self.assertEqual(step_with(kept[0], "path"), "service/target/release/stream_to_speaker.pdb")
        self.assertEqual(step_with(kept[0], "if-no-files-found"), "error")
        self.assertEqual(expression(step_with(kept[0], "retention-days")), "startsWith(github.ref,'refs/tags/v')&&90||0")
        others = [step for steps in jobs_steps("build.yml").values() for step in steps
                  if "stream_to_speaker.pdb" in step_text(step) and step not in kept]
        self.assertEqual(others, [])

    def test_step_reader(self):
        # The reader the checks in this file rely on sees the jobs, their
        # steps and the steps' inputs.
        jobs = jobs_steps("build.yml")
        for job in ("build", "test", "sign-service", "package", "sign-release", "publish", "msrv"):
            self.assertIn(job, jobs)
        self.assertEqual(jobs["verify-driver"], [])          # calls a workflow: no steps
        names = [step_field(s, "name") for s in jobs["build"]]
        self.assertIn("Build service (cargo --release)", names)
        checkout = jobs["build"][0]
        self.assertEqual(step_field(checkout, "uses").split("@")[0], "actions/checkout")
        self.assertEqual((step_with(checkout, "fetch-depth"), step_with(checkout, "persist-credentials")),
                         ("0", "false"))
        publish = jobs["publish"][0]
        self.assertEqual(step_with(publish, "sparse-checkout"), ".github/scripts")
        self.assertIsNone(step_with(publish, "fetch-depth"))
        fields = job_fields("build.yml")
        self.assertEqual(set(fields), set(jobs))
        self.assertEqual((fields["build"]["runs-on"], fields["msrv"]["runs-on"]), ("windows-2022", "ubuntu-latest"))
        self.assertEqual(fields["build"]["steps"], "")
        self.assertEqual(fields["verify-driver"]["uses"], "./.github/workflows/driver-reproducibility.yml")
        self.assertNotIn("contents", fields["sign-service"])          # under permissions:, not a job key


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class ReleaseGate(unittest.TestCase):
    # The service's tests run in build.yml's `test` job, beside `build`. The
    # installer and its lifecycle test don't wait for them; the release
    # chain does: nothing is signed or published unless they passed.
    NAME = "build.yml"
    TAGS = "startsWith(github.ref,'refs/tags/v')"

    def condition_terms(self, job):
        return conjuncts(expression(job_condition(self.NAME, job)))

    def test_the_tests_run_in_a_job_of_their_own_beside_the_build(self):
        fields = job_fields(self.NAME)
        test = fields["test"]
        self.assertEqual(test["runs-on"], fields["build"]["runs-on"])
        # It runs in every run of the workflow, once, and its result is the
        # tests' result.
        self.assertFalse({"if", "needs", "continue-on-error", "strategy"} & set(test), test)
        self.assertEqual(job_block(self.NAME, "test", "permissions"), ["contents: read"])
        for job in ("build", "installer-changes", "installer-lifecycle"):
            self.assertNotIn("test", needs_of(fields[job]), job)
        jobs = jobs_steps(self.NAME)
        runs = [(job, step) for job, steps in jobs.items() for step in steps
                if any(line.startswith("cargo test") for line in step_script(step))]
        self.assertEqual([job for job, _ in runs], ["test"])
        step = runs[0][1]
        self.assertEqual(step_script(step), [
            "cargo test --release",
            'if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }',
            "cargo test --release -- --ignored live_github_fetch live_update_download",
            'if ($LASTEXITCODE -ne 0) { throw "live update fetch or download failed" }',
        ])
        self.assertEqual((step_field(step, "shell"), step_field(step, "working-directory")), ("pwsh", "service"))
        self.assertIsNone(step_field(step, "if"))
        for s in jobs["test"]:
            self.assertIn(step_field(s, "continue-on-error"), (None, "false"), step_text(s))

    def test_nothing_is_signed_or_published_unless_the_tests_passed(self):
        fields = job_fields(self.NAME)
        gated = gated_on(self.NAME, "test")
        chain = {job for job in fields if self.TAGS in (self.condition_terms(job) or [])}
        self.assertEqual(chain, {"sign-service", "package", "verify-driver", "sign-release", "cleanup", "publish"})
        self.assertLessEqual(chain, gated)
        # Wherever such a job sits, one that asks for a signature or may
        # write to the releases waits for the tests.
        signs = {job for job, steps in jobs_steps(self.NAME).items() for s in steps
                 if (step_field(s, "uses") or "").startswith("./.github/actions/request-signing")}
        writes = {job for job in fields if "contents: write" in job_block(self.NAME, job, "permissions")}
        self.assertEqual(signs, {"sign-service", "sign-release"})
        self.assertEqual(writes, {"sign-service", "package", "sign-release", "publish"})
        self.assertLessEqual(signs | writes, gated)
        # The chain's first job needs the tests itself, and the jobs that
        # sign or publish say so in so many words: their gate does not rest
        # on the conditions of the jobs before them alone.
        self.assertIn("test", needs_of(fields["sign-service"]))
        for job in ("sign-service", "sign-release", "publish"):
            self.assertIn("test", needs_of(fields[job]), job)
            self.assertIn("needs.test.result=='success'", self.condition_terms(job), job)

    def test_the_gate_reader(self):
        # GitHub's default success() needs every job in `needs` to have
        # succeeded; a status function in the condition replaces it, and
        # then only a result check that has to hold on its own gates.
        workflow = "\n".join([
            "jobs:",
            "  t:",
            "    runs-on: x",
            "  plain:",
            "    needs: [other, t]",
            "  chained:",
            "    if: startsWith(github.ref, 'refs/tags/v')",
            "    needs: plain",
            "  free:",
            "    if: ${{ !cancelled() }}",
            "    needs: [t]",
            "  checked:",
            "    if: >-",
            "      !cancelled() &&",
            "      needs.t.result == 'success'",
            "    needs: [t]",
            "  either:",
            "    if: always() && (needs.t.result == 'success' || github.event_name == 'push')",
            "    needs: [t]",
            "  or:",
            "    if: needs.t.result == 'success' || always()",
            "    needs: [t]",
            "  spelled:",
            "    if: success() && github.event_name == 'push'",
            "    needs: t",
            "  loose:",
            "    if: success() || failure()",
            "    needs: [t]",
            "  after-free:",
            "    needs: free",
            "  other:",
            "    runs-on: x",
        ]) + "\n"
        with patch("builtins.open", mock_open(read_data=workflow)):
            self.assertEqual(gated_on("any.yml", "t"), {"t", "plain", "chained", "checked", "spelled"})
            self.assertEqual(job_condition("any.yml", "checked"), "!cancelled() && needs.t.result == 'success'")
            self.assertEqual(needs_of(job_fields("any.yml")["plain"]), ["other", "t"])
        self.assertEqual(conjuncts("a&&(b||c)&&d=='x&&y'"), ["a", "(b||c)", "d=='x&&y'"])
        self.assertIsNone(conjuncts("a&&b||c"))
        # Every `needs:` in build.yml is written on its key's line.
        for job, f in job_fields(self.NAME).items():
            if "needs" in f:
                self.assertTrue(needs_of(f), job)


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class WhereTheseChecksRun(unittest.TestCase):
    def test_build_yml_runs_them_on_pull_requests_and_pushes(self):
        # build.yml runs for every pull request and every push to main; its
        # msrv job has no condition and runs this file right after its
        # checkout.
        with open(os.path.join(WORKFLOWS_DIR, "build.yml"), encoding="utf-8") as fh:
            on = re.search(r"(?ms)^on:\n(.*?)^\S", fh.read()).group(1)
        self.assertRegex(on, r"(?m)^  pull_request:")
        self.assertRegex(on, r"(?m)^  push:")
        fields = job_fields("build.yml")["msrv"]
        self.assertFalse({"if", "needs"} & set(fields), fields)
        steps = jobs_steps("build.yml")["msrv"]
        self.assertEqual(step_field(steps[0], "uses").split("@")[0], "actions/checkout")
        self.assertEqual((step_field(steps[1], "working-directory"), step_field(steps[1], "run")),
                         (".github/scripts", "python3 -m unittest -v test_workflows"))
        endpoint = [step for step in steps if step_script(step) == [".github/scripts/test_installer_endpoint.ps1"]]
        self.assertEqual(len(endpoint), 1)
        self.assertEqual(step_field(endpoint[0], "shell"), "pwsh")
        self.assertIsNone(step_field(endpoint[0], "if"))
        self.assertIn(step_field(endpoint[0], "continue-on-error"), (None, "false"))


@unittest.skipUnless(HAVE_WORKFLOWS, "workflows not checked out")
class InstallerLifecycle(unittest.TestCase):
    def test_uninstall_file_rules_preserve_personal_logs_in_the_install_folder(self):
        path = os.path.join(os.path.dirname(GITHUB_DIR), "installer", "StreamToSpeaker.iss")
        with open(path, encoding="utf-8") as fh:
            rules = fh.read().partition("[UninstallDelete]\n")[2].split("\n[", 1)[0]
        masks = re.findall(r'^\s*Type:\s*files;\s*Name:\s*"([^"]+)"\s*$', rules, re.IGNORECASE | re.MULTILINE)
        for name in ("repair-output-notes.log", "reinstall-driver-notes.log"):
            with self.subTest(name=name):
                personal = PureWindowsPath("{app}", "logs", name)
                for mask in masks:
                    self.assertFalse(personal.match(mask), f"{mask} selects {name} for deletion")

    def test_job_fields_read_plain_and_quoted_keys(self):
        for quote in ("", "'", '"'):
            workflow = (f"jobs:\n  lifecycle:\n    {quote}if{quote}: false\n"
                        f"    {quote}continue-on-error{quote}: true\n")
            with self.subTest(quote=quote), patch("builtins.open", mock_open(read_data=workflow)):
                self.assertEqual(job_fields("installer-lifecycle.yml")["lifecycle"],
                                 {"if": "false", "continue-on-error": "true"})

    def test_step_fields_read_plain_and_quoted_keys(self):
        for quote in ("", "'", '"'):
            step = ["      - name: Repair",
                    f"        {quote}if{quote}: ${{{{ false }}}}",
                    f"        {quote}continue-on-error{quote}: true"]
            with self.subTest(quote=quote):
                self.assertEqual(step_field(step, "if"), "${{ false }}")
                self.assertEqual(step_field(step, "continue-on-error"), "true")

    def test_repair_files_trigger_the_installer_phase(self):
        steps = jobs_steps("build.yml")["installer-changes"]
        script = "\n".join(line for step in steps for line in step_script(step))
        pattern = re.search(r"grep -qE '([^']+)'", script).group(1)
        for name in ("main", "endpoint_name", "platform/win", "platform/win/repair",
                     "platform/install_hashes", "platform/win/repair_policy", "platform/win/install", "platform/win/pnp"):
            path = f"service/src/{name}.rs"
            with self.subTest(path=path):
                self.assertRegex(path, pattern)

    def test_installer_scripts_and_their_tests_trigger_the_installer_phase(self):
        steps = jobs_steps("build.yml")["installer-changes"]
        script = "\n".join(line for step in steps for line in step_script(step))
        pattern = re.search(r"grep -qE '([^']+)'", script).group(1)
        # Setup packs the scripts, and the installer phase runs their tests.
        for path in ("installer/StreamToSpeaker.iss", "scripts/Install-Driver.ps1",
                     "scripts/InstallerFunctions.ps1", "scripts/Set-FirewallRule.ps1",
                     "scripts/tests/InstallerFunctions.Tests.ps1", ".github/scripts/InstallerFinishedPage.cs"):
            with self.subTest(path=path):
                self.assertRegex(path, pattern)
        for path in ("service/src/app.rs", "README.md", "docs/scripts/notes.ps1"):
            with self.subTest(path=path):
                self.assertNotRegex(path, pattern)

    def test_file_hashes_run_on_an_installed_app(self):
        steps = jobs_steps("installer-lifecycle.yml")["lifecycle"]
        ids = [step_field(step, "id") for step in steps]
        index = ids.index("file_hashes")
        self.assertLess(ids.index("tasks"), index)
        self.assertLess(index, ids.index("uninstall_tasks"))
        self.assertIn("-Phase file-hashes", " ".join(step_script(steps[index])))

    def test_app_update_runs_before_the_watched_uninstall(self):
        steps = jobs_steps("installer-lifecycle.yml")["lifecycle"]
        ids = [step_field(step, "id") for step in steps]
        index = ids.index("app_update")
        self.assertEqual(ids[index - 1:index + 2], ["other_account", "app_update", "uninstall"])
        self.assertEqual(step_field(steps[index], "continue-on-error"), "true")
        self.assertEqual(step_field(steps[index], "shell"), "pwsh")
        self.assertIn("-Phase app-update", " ".join(step_script(steps[index])))
        self.assertEqual(step_script(steps[index]), [
            line.replace("-Phase other-account", "-Phase app-update") for line in step_script(steps[index - 1])
        ])
        self.assertIn("-Watched", " ".join(step_script(steps[index + 1])))

    def test_lifecycle_runs_output_repair(self):
        job = job_fields("installer-lifecycle.yml")["lifecycle"]
        if "if" in job:
            self.assertIn(expression(job["if"]), ("always()", "success()", "true"))
        self.assertNotIn("continue-on-error", job)
        steps = jobs_steps("installer-lifecycle.yml")["lifecycle"]
        repair = [step for step in steps if step_field(step, "id") == "repair_output"]
        self.assertEqual(len(repair), 1)
        # It runs whenever its chain runs.
        chain = step_chain(repair[0])
        self.assertIn(chain, lifecycle_chains())
        rest = [t for t in conjuncts(expression(step_field(repair[0], "if"))) if t != f"matrix.chain=='{chain}'"]
        self.assertLessEqual(set(rest), {"always()", "true"})
        self.assertEqual(step_script(repair[0]), [".github/scripts/Test-InstallerLifecycle.ps1 -Phase repair-output"])
        check = [step for step in steps[steps.index(repair[0]) + 1:]
                 if expression(step_field(step, "if")) == f"always()&&matrix.chain=='{chain}'&&steps.repair_output.outcome=='failure'"]
        self.assertEqual(len(check), 1)
        self.assertEqual(step_field(check[0], "shell"), "pwsh")
        self.assertIn(step_field(check[0], "continue-on-error"), (None, "false"))
        self.assertRegex("\n".join(step_script(check[0])), r"^throw\s+[^\n]+$")


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class InstallerLifecycleChains(unittest.TestCase):
    # The lifecycle's phases run in chains at once, one runner per chain
    # from a fresh machine to its last uninstall. What prepares a machine
    # runs in every chain; every other step in exactly one.
    NAME = "installer-lifecycle.yml"
    PREPARATION_IDS = {"src", "pick", "env", "start_audio"}
    PREPARATION_NAMES = {"Collect logs", "Verdict", "Upload logs"}

    def preparation(self, step):
        uses = step_field(step, "uses") or ""
        return (step_field(step, "id") in self.PREPARATION_IDS or step_field(step, "name") in self.PREPARATION_NAMES
                or uses.startswith(("actions/checkout@", "actions/download-artifact@")))

    @staticmethod
    def phase(step):
        m = re.search(r"-Phase ([a-z-]+)", " ".join(step_script(step)))
        return m.group(1) if m else None

    def chains(self):
        """Each chain's steps in the order they run."""
        out = {c: [] for c in lifecycle_chains()}
        for step in jobs_steps(self.NAME)["lifecycle"]:
            chain = step_chain(step)
            for c in ([chain] if chain else list(out)):
                out.setdefault(c, []).append(step)
        return out

    def test_every_step_runs_in_exactly_one_chain_or_prepares_every_chains_machine(self):
        chains = lifecycle_chains()
        self.assertIn(len(chains), (2, 3))
        self.assertEqual(len(set(chains)), len(chains))
        strategy = [line.strip() for job, line in job_lines(self.NAME) if job == "lifecycle"]
        self.assertIn("fail-fast: false", strategy)
        self.assertFalse([line for line in strategy if line.startswith("max-parallel")])
        placed = {}
        for step in jobs_steps(self.NAME)["lifecycle"]:
            label = step_field(step, "id") or step_field(step, "name") or step_field(step, "uses")
            if self.preparation(step):
                self.assertIsNone(step_chain(step), f"{label} prepares every chain's machine")
            else:
                self.assertIn(step_chain(step), chains, f"{label} runs in no chain or in more than one")
                placed[label] = step_chain(step)
        self.assertEqual(set(placed.values()), set(chains))
        # The script's phases are all run, by steps that each run once.
        with open(os.path.join(GITHUB_DIR, "scripts", "Test-InstallerLifecycle.ps1"), encoding="utf-8") as fh:
            phases = set(re.findall(r'"([a-z-]+)"', re.search(r"(?s)\[ValidateSet\((.*?)\)\]", fh.read()).group(1)))
        self.assertEqual({self.phase(s) for s in jobs_steps(self.NAME)["lifecycle"]} - {None}, phases)

    def test_each_chain_keeps_what_its_phases_rely_on(self):
        # In each chain: the machine is prepared before anything is
        # installed; a phase that installs starts on a clean machine (the
        # chain's start or after an uninstall), one that needs the app finds
        # it installed, and the chain ends with the app uninstalled.
        installs = {"install", "no-audio", "tasks", "previous"}
        on_clean = {"refuse-server", "refuse-test-build"}
        anywhere = {"units", "env", "start-audio", "person-file"}
        chains = self.chains()
        for chain, steps in chains.items():
            with self.subTest(chain=chain):
                phases = [self.phase(s) for s in steps if self.phase(s)]
                first = min(i for i, p in enumerate(phases) if p not in anywhere | on_clean)
                self.assertLess(phases.index("env"), first)
                self.assertLess(phases.index("start-audio"), first)
                installed = False
                for p in phases:
                    if p in installs or p in on_clean:
                        self.assertFalse(installed, f"{p} runs on a machine with the app installed")
                        installed = p in installs
                    elif p == "uninstall":
                        self.assertTrue(installed, "uninstall without an install")
                        installed = False
                    elif p not in anywhere:
                        self.assertTrue(installed, f"{p} runs without the app installed")
                self.assertFalse(installed, "the chain ends with the app installed")
        where = {step_field(s, "id"): chain for chain, steps in chains.items() for s in steps if step_chain(s)}
        steps = jobs_steps(self.NAME)["lifecycle"]
        for s in steps:
            script = " ".join(step_script(s))
            # The watched app draws with Mesa, installed before it in its chain.
            if self.phase(s) in ("running-app", "app-update") or "-Watched" in script:
                self.assertEqual(where[step_field(s, "id")], where["mesa"])
                self.assertLess(steps.index(next(x for x in steps if step_field(x, "id") == "mesa")), steps.index(s))
            # The earlier releases are downloaded in the chain that installs them.
            if "steps.prev." in (step_field(s, "if") or ""):
                self.assertEqual(where[step_field(s, "id")], where["prev"], step_field(s, "id"))
        # A folder of the person's: written, installed in and checked in one chain.
        folders = {}
        for s in steps:
            for folder in re.findall(r"-(?:InstallDir|EarlierDir) '([^']+)'", " ".join(step_script(s))):
                folders.setdefault(folder, set()).add(step_chain(s))
        self.assertTrue(folders)
        self.assertEqual({f: c for f, c in folders.items() if len(c) != 1}, {})


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class Checkouts(unittest.TestCase):
    def test_jobs_with_actions_from_outside_github_keep_no_token_in_git_config(self):
        # actions/checkout leaves the job's token in .git/config unless told
        # not to. A job that also runs an action from another publisher
        # (rust-toolchain, rust-cache, setup-msbuild) must not hand it over.
        checked, bad = 0, []
        for name in sorted(os.listdir(WORKFLOWS_DIR)):
            if not name.endswith((".yml", ".yaml")):
                continue
            for job, steps in jobs_steps(name).items():
                uses = [step_field(s, "uses") or "" for s in steps]
                if not any(u and not u.startswith(("./", "actions/")) for u in uses):
                    continue
                for step, u in zip(steps, uses):
                    if u.startswith("actions/checkout@"):
                        checked += 1
                        if step_with(step, "persist-credentials") != "false":
                            bad.append(f"{name} job {job}: {step[0].strip()}")
        self.assertGreaterEqual(checked, 5)
        self.assertEqual(bad, [])


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class ReproducibilityBuildDirectory(unittest.TestCase):
    # The driver rebuild's directory comes from the release (the submitted
    # .sys's PDB path, the manifest) or from an input. repro_compare.py
    # builddir decides what happens there (the checkout is built in place;
    # any other directory must not exist yet and is created), and the job
    # deletes nothing but folders of its own under RUNNER_TEMP.
    @staticmethod
    def reproduce_steps():
        return jobs_steps("driver-reproducibility.yml")["reproduce"]

    def test_the_build_step_gets_its_directory_from_builddir_first(self):
        build = [s for s in self.reproduce_steps() if (step_field(s, "name") or "").startswith("Build driver")]
        self.assertEqual(len(build), 1)
        lines = step_script(build[0])
        calls = [i for i, line in enumerate(lines) if re.search(r"repro_compare\.py builddir \$root \$ws\b", line)]
        self.assertEqual(len(calls), 1, lines)
        self.assertRegex(lines[calls[0] + 1], r"^if \(\$LASTEXITCODE -ne 0\) \{ throw ")
        self.assertIn("$inPlace = [bool](Get-Content builddir.json -Raw | ConvertFrom-Json).in_place", lines)
        # Until builddir has answered, the step only checks the path.
        start = lines.index("$root = $env:BUILD_ROOT")
        for line in lines[start + 1:calls[0]]:
            if "$root" in line:
                self.assertRegex(line, r"^if \(.*\) \{ throw [^;]*\}$")

    def test_the_job_deletes_only_folders_of_its_own_under_runner_temp(self):
        deleted = []
        for step in self.reproduce_steps():
            lines = step_script(step)
            for i, line in enumerate(lines):
                if not DELETE_RE.search(line):
                    continue
                m = re.fullmatch(r"if \(Test-Path -LiteralPath (\$\w+)\) \{ Remove-Item -LiteralPath \1 -Recurse -Force \}",
                                 line)
                self.assertTrue(m, f"{step_field(step, 'name')}: {line}")
                named = re.fullmatch(rf'{re.escape(m.group(1))} = Join-Path \$env:RUNNER_TEMP "([\w.-]+)"',
                                     lines[i - 1] if i else "")
                self.assertTrue(named, f"{step_field(step, 'name')}: {line} must follow the line naming "
                                       f"{m.group(1)} as a folder under RUNNER_TEMP")
                deleted.append(named.group(1))
        self.assertIn("pristine-src", deleted)

    def test_the_deletion_scanner(self):
        for line in ("if (Test-Path $root) { Remove-Item -Recurse -Force $root }", "rm -r -fo $root",
                     "Get-ChildItem $root | Remove-Item -Recurse", "[IO.Directory]::Delete($root, $true)",
                     "(Get-Item $root).Delete($true)", "cmd /c rd /s /q $root", "cmd /c del /q $root\\*",
                     "Clear-Content $path", "robocopy $empty $root /MIR", "git clean -xdf", "rmdir $root",
                     "ri $root -Recurse"):
            self.assertTrue(DELETE_RE.search(line), line)
        for line in ("Copy-Item -Recurse driver (Join-Path $root \"driver\")", "Write-Host \"nothing was deleted\"",
                     "New-Item -ItemType Directory -Force -Path fresh | Out-Null", "$rd = 1", "-Recurse -Filter",
                     "throw \"build root $root is not a canonical absolute path\"", "Get-ChildItem -Recurse driver"):
            self.assertFalse(DELETE_RE.search(line), line)
        step = ["      - name: x", "        shell: pwsh", "        run: |", "          # a comment",
                "          a", "", "          b", "      # next step", "      - run: c"]
        self.assertEqual(step_script(step), ["a", "b"])
        self.assertEqual(step_script(["      - run: c"]), ["c"])



@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class PartnerCenterCredential(unittest.TestCase):
    def test_only_jobs_in_the_partner_center_environment_read_it(self):
        # AZURE_* are secrets of the partner-center environment, whose
        # deployment policy admits branch main alone; outside it a job gets
        # nothing for them. Exactly the two jobs that call the Hardware API
        # read them, and both run in the environment.
        readers, inside = set(), set()
        for name in sorted(os.listdir(WORKFLOWS_DIR)):
            if not name.endswith((".yml", ".yaml")):
                continue
            readers |= {(name, job) for job, line in job_lines(name) if _content(line) and "secrets.AZURE_" in line}
            inside |= {(name, job) for job, f in job_fields(name).items() if f.get("environment") == "partner-center"}
        expected = {("driver-attest.yml", "reconcile"), ("driver-certified.yml", "download")}
        self.assertEqual(readers, expected)
        self.assertEqual(inside, expected)

    def test_the_credential_free_runs_stay_outside_it(self):
        # Driver attest's dry run and Driver certified's ms_zip_asset path
        # are how a change to these workflows is tried from its branch.
        attest = job_fields("driver-attest.yml")
        self.assertNotIn("environment", attest["dry-run"])
        self.assertIn("!inputs.dry_run", attest["reconcile"].get("if", "") + "".join(
            line for job, line in job_lines("driver-attest.yml") if job == "reconcile"))
        certified = job_fields("driver-certified.yml")
        self.assertEqual(expression(certified["download"]["if"]), "needs.resolve.outputs.mode=='api'")


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class DriverWorkflowScripts(unittest.TestCase):
    # These workflows hold the Partner Center credential or write driver
    # releases. Their scripts take every value from env:, so no value,
    # whoever typed it, becomes script text.
    FILES = ("driver-attest.yml", "driver-attested.yml", "driver-certified.yml")
    INPUTS_RE = re.compile(r"(?<![\w.])inputs\.")

    def test_no_expression_inside_a_run_script(self):
        bad = []
        for name in self.FILES:
            for job, steps in jobs_steps(name).items():
                for step in steps:
                    bad += [f"{name} job {job}: {line}" for line in step_script(step) if "${{" in line]
        self.assertEqual(bad, [])

    def test_the_script_reader_sees_expressions(self):
        steps = [["      - name: x", "        run: |", "          echo ${{ inputs.a }}"],
                 ["      - run: echo ${{ inputs.b }}"],
                 ["      - name: y", "        env:", "          A: ${{ inputs.c }}", "        run: echo \"$A\""]]
        self.assertEqual([[l for l in step_script(s) if "${{" in l] for s in steps],
                         [["echo ${{ inputs.a }}"], ["echo ${{ inputs.b }}"], []])

    def test_only_the_check_step_reads_driver_certifieds_inputs(self):
        # Every later step of driver-certified.yml uses the values that
        # certified.py inputs checked (resolve's outputs).
        uses = lambda line: _content(line) and self.INPUTS_RE.search(line)
        readers = [job for job, line in job_lines("driver-certified.yml") if uses(line)]
        check = [s for s in jobs_steps("driver-certified.yml")["resolve"] if step_field(s, "id") == "inputs"]
        self.assertEqual(len(check), 1)
        in_check = [line for line in check[0] if uses(line)]
        self.assertEqual(len(in_check), 10)
        self.assertEqual(len(readers), len(in_check))
        self.assertEqual(step_field(check[0], "run"), "python3 .github/scripts/certified.py inputs")


def top_block(name, key):
    """The content lines of a top-level key's block in
    .github/workflows/<name> (`on:`, `permissions:`), without comments."""
    with open(os.path.join(WORKFLOWS_DIR, name), encoding="utf-8") as fh:
        lines = fh.read().splitlines()
    out, inside = [], False
    for line in lines:
        if _content(line) and _depth(line) == 0:
            inside = line.rstrip() == f"{key}:"
            continue
        if inside and _content(line):
            out.append(re.sub(r"\s+#.*$", "", line.rstrip()))
    return out


# What YAML reads as true or false when it isn't quoted.
YAML_BOOLEAN_RE = re.compile(r"(?i)y|n|yes|no|on|off|true|false")


def choice_inputs():
    """(where, options, default) for every `type: choice` input of every
    workflow, each value as written, quotes included; default is None when
    the input has none."""
    for path in workflow_files():
        with open(path, encoding="utf-8") as fh:
            lines = [re.sub(r"\s+#.*$", "", line.rstrip()) for line in fh.read().splitlines()]
        for n, line in enumerate(lines):
            if line.strip() != "type: choice":
                continue
            # The input's fields are the lines around this one at its depth
            # or deeper; the input's own name ends them on both sides.
            depth = _depth(line)
            first = last = n
            while first > 0 and (not _content(lines[first - 1]) or _depth(lines[first - 1]) >= depth):
                first -= 1
            while last + 1 < len(lines) and (not _content(lines[last + 1]) or _depth(lines[last + 1]) >= depth):
                last += 1
            options, default = [], None
            for at in range(first, last + 1):
                field = lines[at].strip()
                if _depth(lines[at]) != depth or not _content(lines[at]):
                    continue
                if field.startswith("default:"):
                    default = field[len("default:"):].strip()
                elif field.startswith("options:"):
                    inline = field[len("options:"):].strip()
                    if inline:
                        options = [item.strip() for item in inline.strip("[]").split(",")]
                    else:
                        at += 1
                        while at <= last and lines[at].strip().startswith("- "):
                            options.append(lines[at].strip()[2:].strip())
                            at += 1
            yield f"{os.path.relpath(path, GITHUB_DIR)}:{n + 1}", options, default


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class ChoiceInputs(unittest.TestCase):
    # A run started by hand with nothing filled in gets every input's default.

    def test_a_choice_that_yaml_reads_as_true_or_false_is_quoted(self):
        # `default: on` reaches the workflow as true, which is none of the
        # options a script then checks it against.
        inputs = list(choice_inputs())
        self.assertGreater(len(inputs), 0)
        bare = [(where, value) for where, options, default in inputs
                for value in options + ([default] if default is not None else [])
                if YAML_BOOLEAN_RE.fullmatch(value)]
        self.assertEqual(bare, [])

    def test_a_choices_default_is_one_of_its_options(self):
        def plain(value):
            return value.strip("\"'")
        self.assertEqual([(where, default) for where, options, default in choice_inputs()
                          if default is not None and plain(default) not in [plain(o) for o in options]], [])


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class PanelClick(unittest.TestCase):
    # panel-click.yml runs the app on hosted Windows machines and clicks its
    # tray icon. It runs by hand or on a push to a rig/ branch, reads the
    # repository only, uses no secrets and saves no cache.
    NAME = "panel-click.yml"

    def text(self):
        with open(os.path.join(WORKFLOWS_DIR, self.NAME), encoding="utf-8") as fh:
            return fh.read()

    def test_it_runs_by_hand_and_on_a_push_to_a_rig_branch_only(self):
        on = top_block(self.NAME, "on")
        triggers = [line.strip().rstrip(":") for line in on if _depth(line) == 2]
        self.assertEqual(triggers, ["workflow_dispatch", "push"])
        push = on[[line.strip() for line in on].index("push:") + 1:]
        self.assertEqual([line.strip() for line in push], ["branches: ['rig/**']"])

    def test_its_repository_permissions_are_read_only(self):
        self.assertEqual([line.strip() for line in top_block(self.NAME, "permissions")], ["contents: read"])
        jobs = job_fields(self.NAME)
        self.assertEqual(set(jobs), {"cases", "build", "click"})
        self.assertEqual([job for job, fields in jobs.items() if "permissions" in fields], [])
        self.assertNotIn("secrets.", self.text())
        scripts = [line for steps in jobs_steps(self.NAME).values() for step in steps for line in step_script(step)]
        self.assertTrue(scripts)
        self.assertEqual([line for line in scripts if "${{" in line], [])

    def test_its_actions_are_pinned_and_no_cache_is_saved(self):
        refs = [(ref, rest) for where, ref, rest in uses_lines() if where.startswith(f"workflows/{self.NAME}:")]
        self.assertGreater(len(refs), 0)
        self.assertEqual([ref for ref, rest in refs
                          if not (PINNED_RE.fullmatch(ref) and VERSION_COMMENT_RE.fullmatch(rest))], [])
        self.assertFalse([ref for ref, _ in refs if ref.startswith("actions/cache")])
        caches = [step for steps in jobs_steps(self.NAME).values() for step in steps
                  if (step_field(step, "uses") or "").startswith("Swatinem/rust-cache@")]
        self.assertEqual([step_with(step, "save-if") for step in caches], ["false"])

    def test_the_rigs_powershell_is_parsed_before_anything_is_built(self):
        # Right after the checkout: Windows PowerShell 5.1 parses the rig's
        # scripts and compiles its C# in the build job, the first on
        # Windows; PowerShell 7 parses them in the cases job, earlier still.
        jobs = jobs_steps(self.NAME)
        build, cases = jobs["build"], jobs["cases"]
        self.assertEqual(step_field(build[0], "uses").split("@")[0], "actions/checkout")
        self.assertEqual((step_field(build[1], "shell"), step_field(build[1], "run")),
                         ("powershell", ".github/scripts/Test-RigScripts.ps1 -CompileRig"))
        self.assertEqual(step_field(cases[0], "uses").split("@")[0], "actions/checkout")
        self.assertEqual((step_field(cases[1], "shell"), step_field(cases[1], "run")),
                         ("pwsh", ".github/scripts/Test-RigScripts.ps1"))
        # Every script file the workflow runs is one the parse covers.
        with open(os.path.join(GITHUB_DIR, "scripts", "Test-RigScripts.ps1"), encoding="utf-8") as fh:
            covered = set(re.findall(r'"([A-Za-z-]+\.ps1)"', re.search(r"(?m)^\$Files = @\((.*)\)$", fh.read()).group(1)))
        run = set(re.findall(r"\.github/scripts/([A-Za-z-]+\.ps1)", self.text()))
        self.assertTrue(run)
        self.assertLessEqual(run, covered)

    def test_a_case_whose_script_never_ran_to_its_end_says_the_rig_failed(self):
        steps = jobs_steps(self.NAME)["click"]
        names = [step_field(step, "name") for step in steps]
        rig = names.index("Start the app and click its tray icon")
        said = names.index("Say when the rig itself failed")
        kept = names.index("Keep the pictures and logs")
        self.assertTrue(rig < said < kept)
        self.assertEqual(expression(step_field(steps[said], "if")), "always()")
        self.assertTrue(any("verdict.txt" in line for line in step_script(steps[said])))
        with open(os.path.join(GITHUB_DIR, "scripts", "Test-PanelClick.ps1"), encoding="utf-8") as fh:
            self.assertIn('"verdict.txt"', fh.read())

    def test_one_build_serves_every_case_and_a_failing_case_stops_none(self):
        jobs = job_fields(self.NAME)
        self.assertNotIn("strategy", jobs["build"])
        self.assertEqual(expression(jobs["click"]["runs-on"]), "matrix.case.runner")
        click = [line.strip() for job, line in job_lines(self.NAME) if job == "click"]
        self.assertIn("fail-fast: false", click)
        self.assertIn("case: ${{ fromJSON(needs.cases.outputs.cases) }}", click)

    def test_it_keeps_the_app_for_a_day_and_the_evidence_for_fourteen_and_writes_a_summary(self):
        jobs = jobs_steps(self.NAME)
        uploads = [(job, step_with(s, "name"), step_with(s, "retention-days"))
                   for job, steps in jobs.items() for s in steps
                   if (step_field(s, "uses") or "").startswith("actions/upload-artifact@")]
        self.assertEqual(uploads, [("build", "panel-click-app", "1"),
                                   ("click", "panel-click-${{ matrix.case.name }}", "14")])
        with open(os.path.join(GITHUB_DIR, "scripts", "Test-PanelClick.ps1"), encoding="utf-8") as fh:
            self.assertIn("Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY", fh.read())


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class Watcher(unittest.TestCase):
    # watcher.yml runs the app on a hosted Windows machine, makes it panic
    # and kills it. It runs by hand or on a push to a rig/ branch, reads the
    # repository only, uses no secrets and saves no cache.
    NAME = "watcher.yml"

    def text(self):
        with open(os.path.join(WORKFLOWS_DIR, self.NAME), encoding="utf-8") as fh:
            return fh.read()

    def test_it_runs_by_hand_and_on_a_push_to_a_rig_branch_only(self):
        on = top_block(self.NAME, "on")
        triggers = [line.strip().rstrip(":") for line in on if _depth(line) == 2]
        self.assertEqual(triggers, ["workflow_dispatch", "push"])
        push = on[[line.strip() for line in on].index("push:") + 1:]
        self.assertEqual([line.strip() for line in push], ["branches: ['rig/**']"])

    def test_its_permissions_are_read_only_and_no_value_becomes_script_text(self):
        self.assertEqual([line.strip() for line in top_block(self.NAME, "permissions")], ["contents: read"])
        jobs = job_fields(self.NAME)
        self.assertEqual(set(jobs), {"watcher"})
        self.assertNotIn("permissions", jobs["watcher"])
        self.assertNotIn("secrets.", self.text())
        scripts = [line for steps in jobs_steps(self.NAME).values() for step in steps for line in step_script(step)]
        self.assertTrue(scripts)
        self.assertEqual([line for line in scripts if "${{" in line], [])

    def test_its_actions_are_pinned_and_no_cache_is_saved(self):
        refs = [(ref, rest) for where, ref, rest in uses_lines() if where.startswith(f"workflows/{self.NAME}:")]
        self.assertGreater(len(refs), 0)
        self.assertEqual([ref for ref, rest in refs
                          if not (PINNED_RE.fullmatch(ref) and VERSION_COMMENT_RE.fullmatch(rest))], [])
        caches = [step for steps in jobs_steps(self.NAME).values() for step in steps
                  if (step_field(step, "uses") or "").startswith("Swatinem/rust-cache@")]
        self.assertEqual([step_with(step, "save-if") for step in caches], ["false"])

    def test_the_check_is_parsed_before_the_app_is_built_and_its_evidence_kept(self):
        steps = jobs_steps(self.NAME)["watcher"]
        names = [step_field(step, "name") for step in steps]
        parse = names.index("Parse the check's PowerShell (Windows PowerShell)")
        build = names.index("Build the app")
        check = names.index("Make the app panic, kill it, and see what its watcher does")
        kept = names.index("Keep the pictures and logs")
        self.assertTrue(parse < build < check < kept)
        self.assertEqual(step_field(steps[parse], "shell"), "powershell")
        self.assertTrue(any("Test-Watcher.ps1" in line for line in step_script(steps[parse])))
        self.assertEqual(step_field(steps[check], "shell"), "powershell")
        self.assertEqual(expression(step_field(steps[kept], "if")), "always()")
        self.assertEqual(step_with(steps[kept], "retention-days"), "14")

    def test_the_app_is_built_with_the_made_panic_that_only_such_a_build_has(self):
        # The check makes the app panic through a switch that exists only
        # with debug assertions; the build turns them on, and the check sets
        # the switch for every copy it starts.
        steps = jobs_steps(self.NAME)["watcher"]
        build = [s for s in steps if step_field(s, "name") == "Build the app"]
        self.assertEqual(len(build), 1)
        self.assertIn('CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS: "true"', step_text(build[0]))
        with open(os.path.join(GITHUB_DIR, "..", "service", "src", "main.rs"), encoding="utf-8") as fh:
            main = fh.read()
        self.assertRegex(main, r"#\[cfg\(debug_assertions\)\]\nfn panic_when_asked\(\)")
        self.assertIn('"STREAM_TO_SPEAKER_TEST_PANIC"', main)
        with open(os.path.join(GITHUB_DIR, "scripts", "Test-Watcher.ps1"), encoding="utf-8") as fh:
            self.assertIn("$env:STREAM_TO_SPEAKER_TEST_PANIC = $PanicFile", fh.read())


@unittest.skipUnless(HAVE_WORKFLOWS, "the workflow files are not checked out next to this script")
class DisplayRecoveryWorkflow(unittest.TestCase):
    # Puts the app through a display's moments on a hosted machine. It runs
    # by hand and on a push to a rig branch, reads the repository only, uses
    # no secrets and restores the Rust cache build.yml saves, saving none.
    NAME = "display-recovery.yml"
    SCRIPT = "Test-DisplayRecovery.ps1"

    def text(self):
        with open(os.path.join(WORKFLOWS_DIR, self.NAME), encoding="utf-8") as fh:
            return fh.read()

    def script(self):
        with open(os.path.join(GITHUB_DIR, "scripts", self.SCRIPT), encoding="utf-8") as fh:
            return fh.read()

    def test_it_runs_by_hand_and_on_a_push_to_a_rig_branch_only(self):
        on = top_block(self.NAME, "on")
        triggers = [line.strip().rstrip(":") for line in on if _depth(line) == 2]
        self.assertEqual(triggers, ["workflow_dispatch", "push"])
        push = on[[line.strip() for line in on].index("push:") + 1:]
        self.assertEqual([line.strip() for line in push], ["branches: ['rig/**']"])

    def test_its_repository_permissions_are_read_only(self):
        self.assertEqual([line.strip() for line in top_block(self.NAME, "permissions")], ["contents: read"])
        jobs = job_fields(self.NAME)
        self.assertEqual(set(jobs), {"recover"})
        self.assertNotIn("permissions", jobs["recover"])
        self.assertNotIn("secrets.", self.text())
        scripts = [line for steps in jobs_steps(self.NAME).values() for step in steps for line in step_script(step)]
        self.assertTrue(scripts)
        self.assertEqual([line for line in scripts if "${{" in line], [])

    def test_its_actions_are_pinned_and_it_restores_the_build_cache_only(self):
        refs = [(ref, rest) for where, ref, rest in uses_lines() if where.startswith(f"workflows/{self.NAME}:")]
        self.assertGreater(len(refs), 0)
        self.assertEqual([ref for ref, rest in refs
                          if not (PINNED_RE.fullmatch(ref) and VERSION_COMMENT_RE.fullmatch(rest))], [])
        self.assertFalse([ref for ref, _ in refs if ref.startswith("actions/cache")])
        caches = [step for step in jobs_steps(self.NAME)["recover"]
                  if (step_field(step, "uses") or "").startswith("Swatinem/rust-cache@")]
        # build.yml's job is "build"; a cache is keyed on the job's id
        # unless a shared key names another.
        self.assertIn("build", job_fields("build.yml"))
        self.assertEqual([(step_with(s, "save-if"), step_with(s, "shared-key")) for s in caches], [("false", "build")])

    def test_the_script_is_parsed_before_anything_is_built(self):
        steps = jobs_steps(self.NAME)["recover"]
        self.assertEqual(step_field(steps[0], "uses").split("@")[0], "actions/checkout")
        self.assertEqual(step_field(steps[1], "shell"), "powershell")
        parse = "\n".join(step_script(steps[1]))
        self.assertIn("Parser]::ParseFile", parse)
        self.assertIn(self.SCRIPT, parse)
        names = [step_field(step, "name") for step in steps]
        self.assertLess(1, names.index("Build the app"))
        run = set(re.findall(r"\.github/scripts/([A-Za-z-]+\.ps1)", self.text()))
        self.assertEqual(run, {self.SCRIPT})

    def test_its_build_makes_up_refusals_and_the_script_asks_for_them(self):
        build = next(step for step in jobs_steps(self.NAME)["recover"] if step_field(step, "name") == "Build the app")
        self.assertIn('CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS: "true"', step_text(build))
        script = self.script()
        self.assertIn('$env2["EFRAME_FAIL_GL_SWITCH"] = $FailPattern', script)
        self.assertIn('$env3["EFRAME_FAIL_FIRST_GL_SWITCHES"] = "$FailFirst"', script)

    def test_both_injections_are_required_for_the_current_build(self):
        step = next(s for s in jobs_steps(self.NAME)["recover"] if step_field(s, "name") == "Put the app through the display's moments")
        self.assertIn("APP_REF: ${{ inputs.app_ref }}", step_text(step))
        self.assertIn("-AllowMissingRefusals:([bool]$env:APP_REF)", step_text(step))
        script = self.script()
        self.assertIn("if ($madeUp -or -not $AllowMissingRefusals)", script)
        self.assertIn("$reached = $madeUp -and ($switches -gt 0) -and ($swaps -gt 0)", script)
        self.assertIn('Add-Result "refusals reaching frames" $reached', script)
        self.assertIn("if ($startupInjection -or -not $AllowMissingRefusals)", script)
        self.assertIn('Add-Result "refusals at start" ($startupInjection -and $refusedAtStart -ge $FailFirst)', script)
        for marker in ("EFRAME_FAIL_FIRST_GL_SETUP", "EFRAME_FAIL_FIRST_GL_SURFACE", "EFRAME_FAIL_FIRST_GL_TEXTURE"):
            self.assertIn(f'$env3["{marker}"] = "1"', script)
            self.assertIn(f'if (-not $AllowMissingRefusals -or $log3.Contains("{marker}:"))', script)

    def test_it_judges_the_app_by_its_own_window_answering_and_drawing(self):
        script = self.script()
        # Found by process id, window class and title (the app's message
        # boxes carry the title too), answering, and changing when pointed at.
        self.assertIn('$WindowClass = "Window Class"', script)
        self.assertIn("FindOwnWindow($proc.Id, $WindowClass, $MainTitle)", script)
        self.assertIn("Answers($hwnd, 3000)", script)
        self.assertIn("Test-Drawing $hwnd", script)
        self.assertNotIn("FindWindowW", script)
        # Stopping and starting the display adapter can't hold the run up.
        self.assertEqual(len(re.findall(r'Invoke-Limited "(?:stopping|starting) it"', script)), 2)

    def test_drawing_requires_the_pc_row_to_change_and_change_back(self):
        script = self.script()
        probe = script.split("function Test-Drawing(", 1)[1].split("function Test-App(", 1)[0]
        # The client starts at (8, 31) in both hosted captures. The PC row
        # spans y=156..191 in both, though the outer heights are 446 and 546.
        self.assertIn("ClientToScreen($hwnd, [ref]$origin)", probe)
        offset = re.search(r"\$rowY = \$origin\.Y \+ \[int\]\(\$client\.Right \* (\d+) / (\d+)\)", probe)
        self.assertIsNotNone(offset)
        y = 31 + round(382 * int(offset[1]) / int(offset[2]))
        self.assertIn(y, range(156, 192))
        # A frozen row or a one-way change must fail the same drawing gate.
        self.assertIn("$away = [DisplayRig]::Grab($patch)", probe)
        self.assertIn("$changed = Wait-RowPixels $hwnd $patch $away $false", probe)
        self.assertIn("$restored = $changed -and $moved -and (Wait-RowPixels $hwnd $patch $away $true)", probe)
        self.assertIn("return $restored", probe)
        poll = script.split("function Wait-RowPixels(", 1)[1].split("function Test-Drawing(", 1)[0]
        self.assertIn("[DisplayRig]::Same($away, [DisplayRig]::Grab($patch)) -eq $same", poll)
        timeout = re.search(r"while \(\$timer\.Elapsed\.TotalSeconds -lt (\d+)\)", poll)
        self.assertIsNotNone(timeout)
        self.assertGreater(int(timeout[1]), 3.1)  # observed time to the next shown frame

    def test_it_keeps_the_evidence_for_fourteen_days_and_writes_a_summary(self):
        uploads = [(step_with(s, "name"), step_with(s, "retention-days"))
                   for s in jobs_steps(self.NAME)["recover"]
                   if (step_field(s, "uses") or "").startswith("actions/upload-artifact@")]
        self.assertEqual(uploads, [("display-recovery", "14")])
        self.assertIn("Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY", self.script())


if __name__ == "__main__":
    unittest.main()
