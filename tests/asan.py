#!/usr/bin/env python3
"""AddressSanitizer run of Equalizer's end-to-end tests. On demand, never part of a release gate.

Builds Equalizer with AddressSanitizer (nightly Rust, in the toolbox) into a scratch target
folder, then runs the repository's own tests/all.py against that binary. The tests don't change:
what's new is that every memory access in the app's own code is checked, and every malloc and
free is watched. A bad access or a double free ends the app at once with a report saying where
the memory was allocated and freed. The tests see that as a crash, and this script collects
the reports and says what they found.

What it can't see: out-of-bounds accesses inside C libraries (PipeWire, GTK), which aren't
compiled with it (their double and invalid frees are still caught). Only paths the tests reach
are checked. Leak checking is off: GTK and GLib keep allocations on purpose, and the noise would
hide the real findings. The app runs 2 to 3 times slower, so a test that measures time or waits
for the sound can fail on its own: a failed stage without an ASan report is a timing question,
not a finding.

Usage: tests/asan.py [--only a,b] [--seed N] [--events-steps N] [--go] [--no-build]
                     [--build-only] [--out DIR] [--toolbox NAME]
  --only a,b        tests/all.py stage keys (default measure,mic,events,memory; ui takes the pointer)
  --go              you've agreed to the screen and the pointer being taken: don't ask
  --no-build        use the binary from the last build
  --build-only      stop after building and checking that it's instrumented
  --out DIR         where the report and the logs go (default ~/equalizer-asan-report-<stamp>/)

Needs: the toolbox (default equalizer-dev) with a nightly Rust toolchain that has rust-src:
  toolbox run -c equalizer-dev bash -lc '. ~/.cargo/env; rustup toolchain install nightly --profile minimal -c rust-src'
The build goes to ~/.cache/equalizer-asan-target, so the repository's target/ is left alone.

Exit: 0 no AddressSanitizer report and every stage passed; 1 a report, or a stage failed;
2 it couldn't run.
"""
import argparse
import datetime
import glob
import json
import os
import re
import shlex
import subprocess
import sys

HOME = os.path.expanduser("~")
TARGET_DIR = os.path.join(HOME, ".cache", "equalizer-asan-target")
TRIPLE = "x86_64-unknown-linux-gnu"
BINARY = os.path.join(TARGET_DIR, TRIPLE, "release", "equalizer")

ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
ap.add_argument("--only", default="measure,mic,events,memory")
ap.add_argument("--seed", type=int)
ap.add_argument("--events-steps", type=int)
ap.add_argument("--go", action="store_true")
ap.add_argument("--no-build", action="store_true")
ap.add_argument("--build-only", action="store_true")
ap.add_argument("--out")
ap.add_argument("--toolbox", default="equalizer-dev")
args = ap.parse_args()

repo = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
out = os.path.abspath(os.path.expanduser(args.out)) if args.out else os.path.join(HOME, f"equalizer-asan-report-{stamp}")
os.makedirs(out, exist_ok=True)
stages = [s for s in args.only.split(",") if s]


def stop(msg):
    print(f"Can't run: {msg}", file=sys.stderr)
    sys.exit(2)


if not os.path.exists(os.path.join(repo, "Cargo.toml")) or not os.path.exists(os.path.join(repo, "tests", "all.py")):
    stop(f"{repo} doesn't look like the Equalizer repository")
if subprocess.run(["pgrep", "-x", "equalizer"], capture_output=True).returncode == 0:
    stop("an Equalizer is already running: quit it first (it's never closed from here)")

if not args.no_build:
    toolchains = subprocess.run(["toolbox", "run", "-c", args.toolbox, "bash", "-lc", ". ~/.cargo/env; rustup toolchain list"],
                                capture_output=True, text=True)
    if "nightly" not in toolchains.stdout:
        stop(f"the toolbox {args.toolbox} has no nightly toolchain (see the install line in --help)")
    # Touch the sources: a scratch target folder shared between trees can keep a stale build.
    build = (
        f". ~/.cargo/env; cd {shlex.quote(repo)} && touch src/*.rs src/*/*.rs && "
        # Symbols and line tables, so a report names functions and lines (the repository's
        # release profile strips them). This only changes the scratch build.
        f"CARGO_TARGET_DIR={shlex.quote(TARGET_DIR)} RUSTFLAGS='-Zsanitizer=address' "
        f"CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_DEBUG=line-tables-only "
        f"cargo +nightly build --release --locked -Zbuild-std --target {TRIPLE}"
    )
    print("Building with AddressSanitizer (a few minutes: the standard library is built too)...", flush=True)
    log = os.path.join(out, "build.log")
    with open(log, "w") as f:
        r = subprocess.run(["toolbox", "run", "-c", args.toolbox, "bash", "-lc", build], stdout=f, stderr=subprocess.STDOUT)
    if r.returncode != 0:
        print(open(log).read()[-3000:])
        stop(f"the build failed (log: {log})")

if not os.path.exists(BINARY):
    stop(f"no binary at {BINARY}")
# An instrumented binary has the sanitizer runtime linked in, with its messages; a plain one
# doesn't, and would "pass" without checking anything. (The release profile strips symbols,
# so the entry points' names can't be looked for.)
with open(BINARY, "rb") as f:
    if b"ERROR: AddressSanitizer" not in f.read():
        stop(f"{BINARY} isn't built with AddressSanitizer")
print(f"Binary: {BINARY} (instrumented)", flush=True)
if args.build_only:
    sys.exit(0)

asan_dir = os.path.join(out, "asan-reports")
os.makedirs(asan_dir, exist_ok=True)
env = dict(
    os.environ,
    # No leak check (see above). abort_on_error: a report ends the app with a signal, so the
    # tests see a crash. log_path: one file per process, kept even when the test hides stderr.
    ASAN_OPTIONS=f"detect_leaks=0:abort_on_error=1:halt_on_error=1:detect_stack_use_after_return=1:log_path={asan_dir}/asan",
)
cmd = [sys.executable, os.path.join(repo, "tests", "all.py"), "--binary", BINARY, "--only", ",".join(stages), "--out", os.path.join(out, "all")]
if "memory" in stages:
    cmd.append("--memory")
if args.go:
    cmd.append("--go")
if args.seed is not None:
    cmd += ["--seed", str(args.seed)]
if args.events_steps is not None:
    cmd += ["--events-steps", str(args.events_steps)]
print("Running:", " ".join(shlex.quote(c) for c in cmd), flush=True)
r = subprocess.run(cmd, env=env)

findings = []
for path in sorted(glob.glob(os.path.join(asan_dir, "asan*"))):
    text = open(path, errors="replace").read()
    head = re.search(r"ERROR: AddressSanitizer: .*", text)
    summary = re.search(r"SUMMARY: AddressSanitizer: .*", text)
    frames = [l.strip() for l in text.splitlines() if re.match(r"\s*#\d+ ", l)][:6]
    findings.append({"file": path, "error": head.group(0) if head else "unknown", "summary": summary.group(0) if summary else "", "top_frames": frames})

report = {
    "stamp": stamp,
    "binary": BINARY,
    "stages": stages,
    "all_py_exit": r.returncode,
    "asan_reports": findings,
    "note": "A failed stage without an ASan report is a slowdown (the app runs 2 to 3 times slower), not a finding.",
}
json_path = os.path.join(out, f"equalizer-asan-report-{stamp}.json")
json.dump(report, open(json_path, "w"), indent=2)

print("\n" + "=" * 70)
if findings:
    print(f"AddressSanitizer reported {len(findings)} problem(s):")
    for f in findings:
        print(f"  {f['error']}\n    {f['summary']}")
        for fr in f["top_frames"]:
            print(f"      {fr}")
elif r.returncode == 0:
    print("No AddressSanitizer reports, and every stage passed.")
else:
    print(f"No AddressSanitizer reports, but tests/all.py exited {r.returncode}. Without a report, a failed stage is\n"
          "most likely the slowdown: read the stage logs in the 'all' folder before calling it a finding.")
print(f"Report: {json_path}")
sys.exit(1 if findings or r.returncode else 0)
