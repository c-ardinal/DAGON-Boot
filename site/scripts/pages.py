"""Checks what the two built Console pages carry, and the versions of the built site.

    python site/scripts/pages.py                 # the page dagon serve hands out (crates/dagon-cli/page, from scripts/page.py build)
    python site/scripts/pages.py --demo <dir>    # only the public demo page built into <dir>
    python site/scripts/pages.py --site <dist>   # the site's versions (site/scripts/versions.py) built into <dist>

The served page carries none of the demo: no repository fixture (the test-key
release, the boot core) and no stand-in hub. Neither page carries the
development stand-in for the agent routes, so neither names an agent product
(the pages show DAGON; the served page learns the agents from serve). Exit 1
names what was found; a page folder without index.html is itself a finding.

The public test key itself is not looked for: dagon-sign holds it to mark
images signed with it, so its bytes are in every build of the WebAssembly.
The served page's own release key is the placeholder scripts/page.py builds
it with.

The site has the latest documentation at doc/ and each release in
versions.json at v<x.y.z>/, each with its pages, its llms.txt naming only its
own pages, and a version list offering every version; the root llms.txt names
every release's. A v<x.y.z>/ folder that versions.json does not list is a
finding too.
"""
import json
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
SERVED = ROOT / "crates" / "dagon-cli" / "page"
STAND_IN = re.compile(rb'URLSearchParams\(["`]sim')


def served_problems(page=SERVED):
    if not (page / "index.html").is_file():
        return [f"{page}: no built page (python scripts/page.py build)"]
    out = []
    for p in sorted(page.rglob("*")):
        if not p.is_file():
            continue
        rel = p.relative_to(page).as_posix()
        data = p.read_bytes()
        if re.search(r"(^|/)(sample-|f401-bootcore)", rel):
            out.append(f"{rel}: a repository fixture")
        if STAND_IN.search(data):
            out.append(f"{rel}: the stand-in hub")
        if rel.endswith(".js") and b"Claude" in data:
            out.append(f"{rel}: names Claude")
    return out


def demo_problems(page):
    return [f"{p.relative_to(page).as_posix()}: names Claude" for p in sorted(page.rglob("*.js")) if b"Claude" in p.read_bytes()]


def site_problems(dist):
    manifest = dist / "versions.json"
    if not manifest.is_file():
        return [f"{dist}: no versions.json (python site/scripts/versions.py manifest)"]
    versions = json.loads(manifest.read_text(encoding="utf-8"))["versions"]
    out = [f"{p.name}/: not in versions.json" for p in sorted(dist.glob("v*/")) if p.name[1:] not in versions]
    docs = {"": "doc/", **{v: f"v{v}/doc/" for v in versions}}
    for v, doc in docs.items():
        top = dist / doc / "index.html"
        if not top.is_file():
            out.append(f"{doc}index.html: missing")
            continue
        html = top.read_text(encoding="utf-8")
        out += [f"{doc}index.html: the version list does not offer {other}" for other in docs.values() if versions and f'/{other}"' not in html]
    llms = dist / "llms.txt"
    root = llms.read_text(encoding="utf-8") if llms.is_file() else ""
    out += [f"llms.txt: does not name v{v}/llms.txt" for v in versions if f"/v{v}/llms.txt)" not in root]
    for v in versions:
        own = dist / f"v{v}" / "llms.txt"
        if not own.is_file():
            out.append(f"v{v}/llms.txt: missing")
            continue
        for link in re.findall(r"\]\(([^)]*/doc/[^)]*)\)", own.read_text(encoding="utf-8")):
            if f"/v{v}/doc/" not in link:
                out.append(f"v{v}/llms.txt: names {link}, not a page of v{v}")
    return out


if __name__ == "__main__":
    if "--site" in sys.argv:
        found = site_problems(pathlib.Path(sys.argv[sys.argv.index("--site") + 1]))
    elif "--demo" in sys.argv:
        found = demo_problems(pathlib.Path(sys.argv[sys.argv.index("--demo") + 1]))
    else:
        found = served_problems()
    print("\n".join(found) or "the pages carry only what they should")
    sys.exit(1 if found else 0)
