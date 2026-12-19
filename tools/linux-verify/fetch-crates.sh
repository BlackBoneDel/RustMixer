#!/usr/bin/env bash
# Downloads the crates.io sources the Linux verification harness needs from
# GitHub codeload (the sandbox egress only allows GitHub, PyPI and npm; crates.io
# itself is unreachable). Output goes to $VENDOR (default /tmp/verify-vendor)
# and every Cargo.toml is rewritten to use path dependencies inside $VENDOR.
#
# Usage: tools/linux-verify/fetch-crates.sh [VENDOR_DIR]
set -euo pipefail
VENDOR="${1:-/tmp/verify-vendor}"
mkdir -p "$VENDOR"
python3 - "$VENDOR" <<'PY'
import os, sys, io, tarfile, urllib.request, re
VENDOR = sys.argv[1]

# name -> (repo, tag, subdir-inside-tarball)
SOURCES = {
 "serde_219":      ("serde-rs/serde", "v1.0.219", ""),
 "serde_json":     ("serde-rs/json", "v1.0.140", ""),
 "thiserror":      ("dtolnay/thiserror", "2.0.12", ""),
 "tracing":        ("tokio-rs/tracing", "tracing-0.1.41", "tracing"),
 "tracing-core":   ("tokio-rs/tracing", "tracing-0.1.41", "tracing-core"),
 "tracing-attributes": ("tokio-rs/tracing", "tracing-0.1.41", "tracing-attributes"),
 "toml":           ("toml-rs/toml", "toml-v0.8.20", "crates/toml"),
 "toml_edit":      ("toml-rs/toml", "toml-v0.8.20", "crates/toml_edit"),
 "toml_datetime":  ("toml-rs/toml", "toml-v0.8.20", "crates/toml_datetime"),
 "serde_spanned":  ("toml-rs/toml", "toml-v0.8.20", "crates/serde_spanned"),
 "winnow":         ("winnow-rs/winnow", "v0.7.15", ""),
 "indexmap":       ("indexmap-rs/indexmap", "2.14.0", ""),
 "equivalent":     ("indexmap-rs/equivalent", "v1.0.3", ""),
 "hashbrown":      ("rust-lang/hashbrown", "v0.17.2", ""),
 "proc-macro2":    ("dtolnay/proc-macro2", "1.0.107", ""),
 "quote":          ("dtolnay/quote", "1.0.47", ""),
 "syn":            ("dtolnay/syn", "2.0.119", ""),
 "unicode-ident":  ("dtolnay/unicode-ident", "1.0.27", ""),
 "itoa":           ("dtolnay/itoa", "1.0.19", ""),
 "ryu":            ("dtolnay/ryu", "1.0.23", ""),
 "memchr":         ("BurntSushi/memchr", "2.8.4", ""),
 "pin-project-lite": ("taiki-e/pin-project-lite", "v0.2.19", ""),
 "fnv":            ("servo/rust-fnv", "v1.0.7", ""),
 "anyhow":         ("dtolnay/anyhow", "1.0.98", ""),
 "crossbeam-channel": ("crossbeam-rs/crossbeam", "crossbeam-channel-0.5.15", "crossbeam-channel"),
 "crossbeam-utils":   ("crossbeam-rs/crossbeam", "crossbeam-channel-0.5.15", "crossbeam-utils"),
 # Product 3 `chat` feature only (never in the default workspace build).
 "tokio":          ("tokio-rs/tokio", "tokio-1.44.0", "tokio"),
 "bytes":          ("tokio-rs/bytes", "v1.10.1", ""),
 # Product 2 drift correction (rubato 0.16.2 + its numeric dependencies).
 "rubato":         ("HEnquist/rubato", "v0.16.2", ""),
 "num-integer":    ("rust-num/num-integer", "num-integer-0.1.46", ""),
 "num-traits":     ("rust-num/num-traits", "num-traits-0.2.19", ""),
 "autocfg":        ("cuviper/autocfg", "1.5.0", ""),
}
# Extra files that live at the repo root but are included by a subcrate.
EXTRA = [
 ("crossbeam-rs/crossbeam", "crossbeam-channel-0.5.15", "no_atomic.rs", "crossbeam-utils/no_atomic.rs"),
 ("crossbeam-rs/crossbeam", "crossbeam-channel-0.5.15", "build-common.rs", "crossbeam-utils/build-common.rs"),
]

def fetch_tarball(repo, tag):
    url = f"https://codeload.github.com/{repo}/tar.gz/refs/tags/{tag}"
    return urllib.request.urlopen(url, timeout=120).read()

def extract(tf, root, prefix, dest, extra_rel=None, keep_examples=False):
    base = root + ("/" + prefix if prefix else "")
    os.makedirs(dest, exist_ok=True)
    for m in tf.getmembers():
        if not m.isfile():
            continue
        if extra_rel is not None:
            full = root + "/" + extra_rel
            if m.name != full:
                continue
            rel = os.path.basename(extra_rel)
        else:
            if not m.name.startswith(base + "/"):
                continue
            rel = m.name[len(base) + 1:]
            # skip dev-only trees to keep the vendor dir small
            skipped = ("test_suite/", "fuzz/", "benches/", "tests/", "examples/")
            if keep_examples:
                skipped = ("test_suite/", "fuzz/", "benches/", "tests/")
            if rel.startswith(skipped):
                continue
        p = os.path.join(dest, rel)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, "wb") as f:
            f.write(tf.extractfile(m).read())

cache = {}
for name, (repo, tag, sub) in SOURCES.items():
    dest = os.path.join(VENDOR, name)
    if os.path.exists(os.path.join(dest, "Cargo.toml")):
        print(f"skip {name}")
        continue
    key = (repo, tag)
    if key not in cache:
        cache[key] = fetch_tarball(repo, tag)
    tf = tarfile.open(fileobj=io.BytesIO(cache[key]), mode="r:gz")
    root = tf.getnames()[0].split("/")[0]
    extract(tf, root, sub, dest, keep_examples=(name == "winnow"))
    print(f"fetched {name}")

for repo, tag, rel, target in EXTRA:
    dest = os.path.join(VENDOR, target)
    if os.path.exists(dest):
        continue
    key = (repo, tag)
    if key not in cache:
        cache[key] = fetch_tarball(repo, tag)
    tf = tarfile.open(fileobj=io.BytesIO(cache[key]), mode="r:gz")
    root = tf.getnames()[0].split("/")[0]
    extract(tf, root, "", os.path.dirname(dest), extra_rel=rel)
    print(f"fetched {target}")

# ---- rewrite manifests so no crates.io lookup is needed ---------------------
V = VENDOR
def P(name):
    return f"{V}/{name}"

def strip_targets(path):
    """Removes [[bench]]/[[test]]/[[example]] sections (their files are not vendored)."""
    s = open(path).read()
    out, skip = [], False
    for line in s.splitlines():
        stripped = line.strip()
        if stripped.startswith("[["):
            skip = stripped in ("[[bench]]", "[[test]]", "[[example]]")
        elif stripped.startswith("[") and not stripped.startswith("[["):
            skip = False
        if not skip:
            out.append(line)
    open(path, "w").write("\n".join(out) + "\n")

def rewrite(path, pairs):
    s = open(path).read()
    for a, b in pairs:
        s = s.replace(a, b)
    open(path, "w").write(s)

# serde workspace: root inherits proc-macro2/quote/syn from the workspace table
rewrite(f"{P('serde_219')}/Cargo.toml", [
 ('proc-macro2 = { version = "1.0.74", default-features = false }',
  f'proc-macro2 = {{ path = "{P("proc-macro2")}", default-features = false }}'),
 ('quote = { version = "1.0.35", default-features = false }',
  f'quote = {{ path = "{P("quote")}", default-features = false }}'),
 ('syn = { version = "2.0.81", default-features = false }',
  f'syn = {{ path = "{P("syn")}", default-features = false }}'),
])
rewrite(f"{P('thiserror')}/impl/Cargo.toml", [
 ('proc-macro2 = "1.0.74"', f'proc-macro2 = {{ path = "{P("proc-macro2")}" }}'),
 ('quote = "1.0.35"', f'quote = {{ path = "{P("quote")}" }}'),
 ('syn = "2.0.87"', f'syn = {{ path = "{P("syn")}" }}'),
])
rewrite(f"{P('serde_json')}/Cargo.toml", [
 ('itoa = "1.0"', f'itoa = {{ path = "{P("itoa")}" }}'),
 ('memchr = { version = "2", default-features = false }',
  f'memchr = {{ path = "{P("memchr")}", default-features = false }}'),
 ('ryu = "1.0"', f'ryu = {{ path = "{P("ryu")}" }}'),
 ('serde = { version = "1.0.194", default-features = false }',
  'serde = { version = "1.0.219", default-features = false }'),
 ('serde = { version = "1.0.194", features = ["derive"] }', ''),
])
rewrite(f"{P('toml')}/Cargo.toml", [
 ('serde = "1.0.145"', 'serde = { version = "1" }'),
 ('indexmap = { version = "2.0.0", optional = true }',
  f'indexmap = {{ path = "{P("indexmap")}", optional = true }}'),
 ('toml_edit = { version = "0.22.23", path = "../toml_edit", default-features = false, features = ["serde"], optional = true }',
  f'toml_edit = {{ path = "{P("toml_edit")}", default-features = false, features = ["serde"], optional = true }}'),
 ('toml_datetime = { version = "0.6.8", path = "../toml_datetime", features = ["serde"] }',
  f'toml_datetime = {{ path = "{P("toml_datetime")}", features = ["serde"] }}'),
 ('serde_spanned = { version = "0.6.8", path = "../serde_spanned", features = ["serde"] }',
  f'serde_spanned = {{ path = "{P("serde_spanned")}", features = ["serde"] }}'),
 ('[lints]\nworkspace = true', ''),
 ('repository.workspace = true', ''), ('homepage.workspace = true', ''),
 ('include.workspace = true', ''), ('license.workspace = true', 'license = "MIT OR Apache-2.0"'),
 ('edition.workspace = true', 'edition = "2021"'), ('rust-version.workspace = true', ''),
])
for crate in ("toml_edit", "toml_datetime", "serde_spanned", "winnow",
               "tracing", "tracing-core", "tracing-attributes"):
    rewrite(f"{P(crate)}/Cargo.toml", [
     ('[lints]\nworkspace = true', ''),
     ('repository.workspace = true', ''), ('homepage.workspace = true', ''),
     ('include.workspace = true', ''), ('license.workspace = true', 'license = "MIT OR Apache-2.0"'),
     ('edition.workspace = true', 'edition = "2021"'), ('rust-version.workspace = true', ''),
    ])
rewrite(f"{P('toml_edit')}/Cargo.toml", [
 ('indexmap = { version = "2.3.0", features = ["std"] }',
  f'indexmap = {{ path = "{P("indexmap")}", features = ["std"] }}'),
 ('winnow = { version = "0.7.0", optional = true }',
  f'winnow = {{ path = "{P("winnow")}", optional = true }}'),
 ('serde = { version = "1.0.145", optional = true }', 'serde = { version = "1", optional = true }'),
 ('toml_datetime = { version = "0.6.8", path = "../toml_datetime" }',
  f'toml_datetime = {{ path = "{P("toml_datetime")}" }}'),
 ('serde_spanned = { version = "0.6.8", path = "../serde_spanned", features = ["serde"], optional = true }',
  f'serde_spanned = {{ path = "{P("serde_spanned")}", features = ["serde"], optional = true }}'),
])
rewrite(f"{P('toml_datetime')}/Cargo.toml", [
 ('serde = { version = "1.0.145", optional = true }', 'serde = { version = "1", optional = true }'),
])
rewrite(f"{P('serde_spanned')}/Cargo.toml", [
 ('serde = { version = "1.0.145", optional = true }', 'serde = { version = "1", optional = true }'),
])
rewrite(f"{P('indexmap')}/Cargo.toml", [
 ('equivalent = { version = "1.0", default-features = false }',
  f'equivalent = {{ path = "{P("equivalent")}", default-features = false }}'),
 ('hashbrown = { version = "0.17", default-features = false }',
  f'hashbrown = {{ path = "{P("hashbrown")}", default-features = false }}'),
])
rewrite(f"{P('tracing')}/Cargo.toml", [
 ('tracing-core = { path = "../tracing-core", version = "0.1.33", default-features = false }',
  f'tracing-core = {{ path = "{P("tracing-core")}", default-features = false }}'),
 ('tracing-attributes = { path = "../tracing-attributes", version = "0.1.28", optional = true }',
  f'tracing-attributes = {{ path = "{P("tracing-attributes")}", optional = true }}'),
 ('log = { version = "0.4.17", optional = true }', ''),
 ('pin-project-lite = "0.2.9"', f'pin-project-lite = {{ path = "{P("pin-project-lite")}" }}'),
 ('log-always = ["log"]', 'log-always = []'),
])
rewrite(f"{P('tracing-core')}/Cargo.toml", [
 ('once_cell = { version = "1.13.0", optional = true }', ''),
 ('std = ["once_cell"]', 'std = []'),
])
# tracing-core uses once_cell::sync::Lazy under std; std::sync::LazyLock is the
# drop-in replacement.
rewrite(f"{P('tracing-core')}/src/lazy.rs", [
 ('pub(crate) use once_cell::sync::Lazy;', 'pub(crate) use std::sync::LazyLock as Lazy;'),
])
rewrite(f"{P('tracing-attributes')}/Cargo.toml", [
 ('proc-macro2 = "1.0.60"', f'proc-macro2 = {{ path = "{P("proc-macro2")}" }}'),
 ('quote = "1.0.20"', f'quote = {{ path = "{P("quote")}" }}'),
 ('syn = { version = "2.0", default-features = false, features = [',
  f'syn = {{ path = "{P("syn")}", default-features = false, features = ['),
])
rewrite(f"{P('crossbeam-channel')}/Cargo.toml", [
 ('crossbeam-utils = { version = "0.8.18", path = "../crossbeam-utils", default-features = false }',
  f'crossbeam-utils = {{ path = "{P("crossbeam-utils")}", default-features = false }}'),
])
for crate in ("crossbeam-channel", "crossbeam-utils"):
    rewrite(f"{P(crate)}/Cargo.toml", [('[lints]\nworkspace = true', '')])
rewrite(f"{P('tokio')}/Cargo.toml", [
 ('[lints]\nworkspace = true', ''),
 ('pin-project-lite = "0.2.11"', f'pin-project-lite = {{ path = "{P("pin-project-lite")}" }}'),
 ('bytes = { version = "1.2.1", optional = true }',
  f'bytes = {{ path = "{P("bytes")}", optional = true }}'),
 ('tokio-macros = { version = "~2.5.0", path = "../tokio-macros", optional = true }', ''),
 ('macros = ["tokio-macros"]', 'macros = []'),
 ('backtrace = { version = "0.3.58" }', ''),
 ('[target.\'cfg(tokio_taskdump)\'.dependencies]', ''),
 ('socket2 = { version = "0.5.5", optional = true, features = ["all"] }', ''),
 ('libc = { version = "0.2.168", optional = true }', ''),
 ('signal-hook-registry = { version = "1.1.1", optional = true }', ''),
 ('mio = { version = "1.0.1", optional = true, default-features = false }', ''),
 ('parking_lot = { version = "0.12.0", optional = true }', ''),
])
# The feature table references optional deps (mio, socket2, libc, ...) that are
# not vendored; replace it with the offline subset the harness needs.
def rewrite_tokio_features():
    path = f"{P('tokio')}/Cargo.toml"
    txt = open(path).read()
    start = txt.index("[features]")
    end = txt.index("[dependencies]")
    features = '''[features]
default = []
full = ["fs", "io-util", "rt", "rt-multi-thread", "sync", "time"]
fs = []
io-util = ["bytes"]
io-std = []
macros = []
net = ["bytes"]
process = ["bytes"]
rt = []
rt-multi-thread = ["rt"]
signal = []
sync = []
test-util = ["rt", "sync", "time"]
time = []

'''
    open(path, "w").write(txt[:start] + features + txt[end:])
rewrite_tokio_features()
rewrite(f"{P('bytes')}/Cargo.toml", [
 ('[lints]\nworkspace = true', ''),
 ('serde = { version = "1.0.60", default-features = false, optional = true }',
  'serde = { version = "1.0.60", default-features = false, optional = true }'),
])
# rubato 0.16: FFT resampler is optional and pulls realfft/num-complex, which
# are not vendored; the harness uses the sinc resamplers only.
rewrite(f"{P('rubato')}/Cargo.toml", [
 ('fft_resampler = ["realfft", "num-complex"]', 'fft_resampler = []'),
 ('realfft = { version = "3.3.0", optional = true }', ''),
 ('num-complex = { version = "0.4", optional = true }', ''),
 ('num-integer = "0.1.45"', f'num-integer = {{ path = "{P("num-integer")}" }}'),
 ('num-traits = "0.2"', f'num-traits = {{ path = "{P("num-traits")}" }}'),
])
# rubato's dev-dependencies are not vendored; drop the whole section so no
# second `num-traits` source path exists (Cargo rejects target-dependent paths).
_rb = f"{P('rubato')}/Cargo.toml"
_txt = open(_rb).read()
if "[dev-dependencies]" in _txt:
    open(_rb, "w").write(_txt[:_txt.index("[dev-dependencies]")])
rewrite(f"{P('num-integer')}/Cargo.toml", [
 ('[dependencies.num-traits]\nversion = "0.2.11"\ndefault-features = false\nfeatures = ["i128"]',
  f'[dependencies.num-traits]\npath = "{P("num-traits")}"\ndefault-features = false\nfeatures = ["i128"]'),
])
rewrite(f"{P('num-traits')}/Cargo.toml", [
 ('autocfg = "1"', f'autocfg = {{ path = "{P("autocfg")}" }}'),
 ('libm = { version = "0.2.0", optional = true }', ''),
 ('libm = ["dep:libm"]', 'libm = []'),
])

for crate in os.listdir(V):
    manifest = os.path.join(V, crate, "Cargo.toml")
    if os.path.exists(manifest):
        strip_targets(manifest)
print("done ->", VENDOR)
PY
