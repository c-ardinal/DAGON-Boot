"""Builds the documentation of each release beside the latest one.

    python site/scripts/versions.py manifest <output file>                  # versions.json from the release tags
    python site/scripts/versions.py build <site URL> <dist> [--no-api]      # every version in <dist>/versions.json

The latest documentation is the checked-out sources, at <site>/doc/. Each CLI
release (a cli-v<x.y.z> tag; release candidates have none) keeps its own copy
at <site>/v<x.y.z>/doc/, with its Rust API at doc/api/ and its own llms.txt at
<site>/v<x.y.z>/llms.txt. The Console demo is only the latest, at <site>/demo/.

A version's pages, the generated reference pages among them, are that tag's
site/src/content as committed; nothing is regenerated. The site around them
(Astro configuration, components, packages) is the current one, so every
version gets the same header and the same version list. versions.json lists
the versions, newest first; the latest is not in it.
"""
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

import llms

ROOT = pathlib.Path(__file__).resolve().parents[2]
SITE = ROOT / "site"
TAG = re.compile(r"^cli-v(\d+)\.(\d+)\.(\d+)$")
# A version is built in a folder inside site/ named by this prefix (see build).
BUILDING = ".building-"
# What of the current site a version's build leaves out; the tag's own src/content stays.
NOT_FRAMEWORK = ("node_modules", "dist", ".astro", "content", f"{BUILDING}*")


def released(tags):
    """The versions of the CLI release tags among `tags`, newest first. Release candidates are left out."""
    found = [tuple(map(int, m.groups())) for m in map(TAG.match, tags) if m]
    return [".".join(map(str, v)) for v in sorted(set(found), reverse=True)]


def manifest(tags):
    return {"versions": released(tags)}


def tags():
    out = subprocess.run(["git", "tag", "--list", "cli-v*"], cwd=ROOT, check=True, capture_output=True, text=True)
    return out.stdout.split()


def redirect(to):
    return (
        '<!doctype html>\n<html lang="ja">\n  <head>\n    <meta charset="utf-8" />\n    <title>DAGON</title>\n'
        f'    <meta http-equiv="refresh" content="0; url={to}" />\n    <link rel="canonical" href="{to}" />\n'
        f'  </head>\n  <body>\n    <p><a href="{to}">DAGON のドキュメント</a></p>\n  </body>\n</html>\n'
    )


def framework(src, dst):
    """Lay the current site over a tag's site/, keeping the tag's src/content."""
    skip = shutil.ignore_patterns(*NOT_FRAMEWORK)
    for p in src.iterdir():
        if p.name in skip(src, [p.name]):
            continue
        if p.is_dir():
            shutil.copytree(p, dst / p.name, dirs_exist_ok=True, ignore=skip)
        else:
            shutil.copy2(p, dst / p.name)


def build(version, url, dist, versions_file, api=True):
    tag = f"cli-v{version}"
    out = dist / f"v{version}"
    # Inside site/, so the build finds the current packages in site/node_modules by Node's own lookup
    # (a linked node_modules makes Astro compile one component under two paths).
    with tempfile.TemporaryDirectory(prefix=f"{BUILDING}{tag}-", dir=SITE) as d:
        tree = pathlib.Path(d)
        archive = subprocess.run(["git", "archive", "--format=tar", tag], cwd=ROOT, check=True, capture_output=True)
        subprocess.run(["tar", "-x", "-C", str(tree)], input=archive.stdout, check=True)
        site = tree / "site"
        framework(SITE, site)
        env = dict(os.environ, SITE_URL=url, DOCS_VERSION=version, DOCS_VERSIONS=str(versions_file.resolve()))
        subprocess.run(["npm", "run", "build"], cwd=site, env=env, check=True)
        if out.exists():
            shutil.rmtree(out)
        shutil.copytree(site / "dist" / f"v{version}", out)
        if api:
            # The tag's own toolchain (its rust-toolchain.toml) and lock file.
            target = dict(os.environ, CARGO_TARGET_DIR=str(tree / "target"))
            subprocess.run(["cargo", "doc", "--workspace", "--no-deps", "--locked"], cwd=tree, env=target, check=True)
            shutil.copytree(tree / "target" / "doc", out / "doc" / "api")
        (out / "llms.txt").write_text(
            llms.render(url, version=version, docs=site / "src" / "content" / "docs"), encoding="utf-8", newline="\n"
        )
        (out / "index.html").write_text(redirect("doc/"), encoding="utf-8", newline="\n")


def main(argv):
    if len(argv) == 2 and argv[0] == "manifest":
        out = pathlib.Path(argv[1])
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(json.dumps(manifest(tags()), indent=2) + "\n", encoding="utf-8", newline="\n")
        return 0
    if len(argv) in (3, 4) and argv[0] == "build" and argv[3:] in ([], ["--no-api"]):
        dist = pathlib.Path(argv[2])
        versions_file = dist / "versions.json"
        for version in json.loads(versions_file.read_text(encoding="utf-8"))["versions"]:
            print(f"== v{version}", flush=True)
            build(version, argv[1], dist, versions_file, api=argv[3:] != ["--no-api"])
        return 0
    sys.exit(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
