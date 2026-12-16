#!/usr/bin/env python3
"""Check the repository's own links: every relative link and #anchor in the
Markdown files (README, INSTALL, docs/, crates/) and in site/*.html must
point at a file that exists and, for an anchor, at a heading (Markdown, as
GitHub names it) or an id (HTML) in it. Links to the repository on GitHub
(github.com/theontho/bedside/blob/main/PATH or tree/main/PATH) are checked
as local paths. The release notes link to files as of their tag
(blob/vX.Y.Z/PATH): those are read from the tag, or from the checkout for a
version not tagged yet. The data files site/app.js and the pages load
(data/NAME.csv) must be in site/data/ or come from docs/shootout/, as
pages.yml copies them. Other web links are not fetched.

    python3 tools/check-links.py        # exit 1 and a list when a link is broken
"""
import html.parser
import os
import re
import subprocess
import sys
import urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REPO = re.compile(r"^https://github\.com/theontho/bedside/(?:blob|tree)/main/(.*)$")
TAGGED = re.compile(r"^https://github\.com/theontho/bedside/(?:blob|tree)/(v[0-9][^/]*)/(.*)$")
MD_LINK = re.compile(r"!?\[(?:[^\]`]|`[^`]*`)*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
HTML_ATTR = re.compile(r"""(?:href|src)\s*=\s*["']([^"']+)["']""")


def md_files():
    for top in ["README.md", "INSTALL.md"]:
        yield os.path.join(ROOT, top)
    for d in ["docs", "crates/bedside-client", "crates/bedside-proto"]:
        for name in sorted(os.listdir(os.path.join(ROOT, d))):
            if name.endswith(".md"):
                yield os.path.join(ROOT, d, name)


def note_files():
    d = os.path.join(ROOT, ".github", "release-notes")
    return [os.path.join(d, n) for n in sorted(os.listdir(d)) if n.endswith(".md")]


def git(*args):
    """What git prints, or None when it fails."""
    try:
        r = subprocess.run(["git", "-C", ROOT, *args], capture_output=True, text=True, encoding="utf-8")
    except OSError:
        return None
    return r.stdout if r.returncode == 0 else None


def strip_code(text):
    """The text without fenced code blocks and inline code."""
    text = re.sub(r"^```.*?^```", "", text, flags=re.S | re.M)
    return re.sub(r"`[^`\n]*`", "", text)


def slug(heading):
    """A heading's anchor as GitHub makes it."""
    s = re.sub(r"<[^>]*>", "", heading)  # HTML tags (an <img>) are not part of it
    s = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", s)  # a link counts by its text
    s = s.strip().lower()
    s = re.sub(r"[^\w\- ]", "", s)
    return s.replace(" ", "-")


class Ids(html.parser.HTMLParser):
    def __init__(self):
        super().__init__()
        self.ids = set()

    def handle_starttag(self, tag, attrs):
        for k, v in attrs:
            if k in ("id", "name") and v:
                self.ids.add(v)


_anchors = {}
TAGS = set((git("tag", "--list", "v*") or "").split())


def anchors(path, text=None):
    if path not in _anchors:
        if text is None:
            text = open(path, encoding="utf-8").read()
        if path.endswith(".md"):
            text = re.sub(r"^```.*?^```", "", text, flags=re.S | re.M)
            seen, out = {}, set()
            for m in re.finditer(r"^#{1,6}\s+(.*?)\s*#*\s*$", text, flags=re.M):
                base = slug(m.group(1))
                n = seen.get(base, 0)
                seen[base] = n + 1
                out.add(base if n == 0 else f"{base}-{n}")
            out.update(re.findall(r"""<a\s+(?:id|name)=["']([^"']+)["']""", text))
            _anchors[path] = out
        else:
            p = Ids()
            p.feed(text)
            _anchors[path] = p.ids
    return _anchors[path]


def check_tagged(src, link, tag, target, errors):
    """A link to a file of the release `tag`."""
    path, _, frag = target.partition("#")
    path = urllib.parse.unquote(path.split("?")[0])
    name = os.path.relpath(src, ROOT)
    if git("cat-file", "-e", f"{tag}:{path}") is None:
        errors.append(f"{name}: {link}: no such file in {tag}")
    elif frag and path.endswith(".md"):
        if urllib.parse.unquote(frag) not in anchors(f"{tag}:{path}", git("show", f"{tag}:{path}")):
            errors.append(f"{name}: {link}: no anchor #{frag} in {tag}")


def check(src, link, errors):
    m = TAGGED.match(link)
    if m:
        tag, target = m.groups()
        if not TAGS:
            return  # a checkout without tags (or no git): nothing to read it from
        if tag in TAGS:
            return check_tagged(src, link, tag, target, errors)
        # the next release: its tag will be this checkout
        link = f"https://github.com/theontho/bedside/blob/main/{target}"
    m = REPO.match(link)
    if m:
        target, base = m.group(1), ROOT
    elif re.match(r"^[a-z][a-z0-9+.-]*:", link) or link.startswith("//"):
        return
    else:
        target, base = link, os.path.dirname(src)
    path, _, frag = target.partition("#")
    path = urllib.parse.unquote(path.split("?")[0])
    dest = os.path.normpath(os.path.join(base, path)) if path else src
    if not os.path.exists(dest):
        errors.append(f"{os.path.relpath(src, ROOT)}: {link}: no such file")
        return
    if frag and os.path.isfile(dest) and dest.endswith((".md", ".html")):
        if urllib.parse.unquote(frag) not in anchors(dest):
            errors.append(f"{os.path.relpath(src, ROOT)}: {link}: no anchor #{frag}")


def site_data(errors):
    """Every data/NAME.csv that site/ loads exists after pages.yml's copy."""
    with open(os.path.join(ROOT, "docs", "shootout", "CURRENT"), encoding="utf-8") as f:
        current = f.read().strip()
    js = open(os.path.join(ROOT, "site", "app.js"), encoding="utf-8").read()

    def strings(s):
        return re.findall(r'"([a-z0-9-]+)"', s)

    names = {}
    for m in re.finditer(r"files: \[([^\]]*)\]", js):
        names.update(dict.fromkeys(strings(m.group(1)), "app.js"))
    pi = re.search(r"const PI_APPEND = \[([^\]]*)\]", js)
    win = re.search(r"const win = \[(.*?)\]\.filter", js, flags=re.S)
    if not names or not pi or not win:
        errors.append("site/app.js: its lists of data files look different now: update tools/check-links.py")
        return 0
    # beside those, app.js asks for the Raspberry Pi and Windows files of
    # some, and silently leaves them out when they are missing
    more = [f"{f}-pi" for f in [*strings(pi.group(1)), "binaries"] if f in names] + ["parity-pi"]
    more += re.findall(r'\["([a-z0-9-]+)", onPage', win.group(1))
    names.update(dict.fromkeys(more, "app.js"))
    for page in sorted(os.listdir(os.path.join(ROOT, "site"))):
        if page.endswith(".html"):
            for link in HTML_ATTR.findall(open(os.path.join(ROOT, "site", page), encoding="utf-8").read()):
                if link.startswith("data/"):
                    names[link[len("data/") :].removesuffix(".csv")] = page
    for name, user in sorted(names.items()):
        paths = [f"site/data/{name}.csv", f"docs/shootout/{name}.csv", f"docs/shootout/{name}-{current}.csv"]
        if not any(os.path.exists(os.path.join(ROOT, p)) for p in paths):
            errors.append(f"site/{user}: data/{name}.csv: in neither site/data/ nor docs/shootout/")
    return len(names)


def main():
    errors = []
    n = site_data(errors)
    for f in [*md_files(), *note_files()]:
        for link in MD_LINK.findall(strip_code(open(f, encoding="utf-8").read())):
            n += 1
            check(f, link, errors)
        # <img src> and <a href> written as HTML in Markdown
        for link in HTML_ATTR.findall(strip_code(open(f, encoding="utf-8").read())):
            n += 1
            check(f, link, errors)
    site = os.path.join(ROOT, "site")
    for name in sorted(os.listdir(site)):
        if name.endswith(".html"):
            f = os.path.join(site, name)
            for link in HTML_ATTR.findall(open(f, encoding="utf-8").read()):
                # checked by site_data
                if link.startswith("data/"):
                    continue
                n += 1
                check(f, link, errors)
    for e in errors:
        print(e)
    print(f"{n} links checked, {len(errors)} broken", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
