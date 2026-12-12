#!/usr/bin/env python3
"""Check the repository's own links: every relative link and #anchor in the
Markdown files (README, INSTALL, docs/, crates/) and in site/*.html must
point at a file that exists and, for an anchor, at a heading (Markdown, as
GitHub names it) or an id (HTML) in it. Links to the repository on GitHub
(github.com/theontho/bedside/blob/main/PATH or tree/main/PATH) are checked
as local paths. Other web links are not fetched.

    python3 tools/check-links.py        # exit 1 and a list when a link is broken
"""
import html.parser
import os
import re
import sys
import urllib.parse

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REPO = re.compile(r"^https://github\.com/theontho/bedside/(?:blob|tree)/main/(.*)$")
MD_LINK = re.compile(r"!?\[(?:[^\]`]|`[^`]*`)*\]\(([^)\s]+)(?:\s+\"[^\"]*\")?\)")
HTML_ATTR = re.compile(r"""(?:href|src)\s*=\s*["']([^"']+)["']""")


def md_files():
    for top in ["README.md", "INSTALL.md"]:
        yield os.path.join(ROOT, top)
    for d in ["docs", "crates/bedside-client", "crates/bedside-proto"]:
        for name in sorted(os.listdir(os.path.join(ROOT, d))):
            if name.endswith(".md"):
                yield os.path.join(ROOT, d, name)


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


def anchors(path):
    if path not in _anchors:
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


def check(src, link, errors):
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


def main():
    errors = []
    n = 0
    for f in md_files():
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
                # site/data/*.csv are copied in from docs/shootout/ by pages.yml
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
