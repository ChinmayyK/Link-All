#!/usr/bin/env python3
"""Builds docs/store/privacy.html from docs/store/privacy-policy.md.

The page is one self-contained file (no scripts, no external requests), ready
to host at the address the Play listing links to. The note to the publisher at
the top of the markdown is left out. Run it again after editing the policy.

Set LINKALL_SUPPORT_EMAIL to fill in the contact line. Without it the page
still carries the placeholder, and the script says so: do not host that page.
"""
import html
import os
import re
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent
src = root / "docs/store/privacy-policy.md"
out = root / "docs/store/privacy.html"


def inline(text: str) -> str:
    text = html.escape(text, quote=False)
    text = re.sub(r"\*\*(.+?)\*\*", r"<strong>\1</strong>", text)
    text = re.sub(r"`(.+?)`", r"<code>\1</code>", text)
    text = re.sub(r"\[(.+?)\]\((https?://[^)]+)\)", r'<a href="\2">\1</a>', text)
    return re.sub(r"(?<![\">])(https://[^\s<),]+[^\s<).,])", r'<a href="\1">\1</a>', text)


lines = src.read_text().split("\n")
title = lines[0].lstrip("# ").strip()
# Skip the publisher's note: everything between the title and "Last updated".
start = next(i for i, l in enumerate(lines) if l.startswith("Last updated"))
body, para, in_list = [], [], False


def flush():
    global para
    if para:
        body.append("<p>" + inline(" ".join(para)) + "</p>")
        para = []


for line in lines[start:]:
    if line.startswith("## "):
        flush()
        if in_list:
            body.append("</ul>")
            in_list = False
        body.append(f"<h2>{inline(line[3:])}</h2>")
    elif line.startswith("- "):
        flush()
        if not in_list:
            body.append("<ul>")
            in_list = True
        body.append(f"<li>{inline(line[2:])}</li>")
    elif line.startswith("  ") and in_list and line.strip():
        body[-1] = body[-1][:-5] + " " + inline(line.strip()) + "</li>"
    elif not line.strip():
        flush()
        if in_list:
            body.append("</ul>")
            in_list = False
    else:
        para.append(line.strip())
flush()
if in_list:
    body.append("</ul>")

page = f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{html.escape(title)}</title>
<style>
body{{font:16px/1.6 system-ui,sans-serif;max-width:42rem;margin:2rem auto;padding:0 1rem;color:#1b1b1f;background:#fff}}
h1{{font-size:1.8rem}} h2{{font-size:1.2rem;margin-top:2rem}}
a{{color:#2557d6}} code{{background:#f0f0f3;padding:0 .25em;border-radius:3px}}
@media (prefers-color-scheme:dark){{body{{color:#e6e6ea;background:#121214}}a{{color:#8ab0ff}}code{{background:#26262b}}}}
</style>
</head>
<body>
<h1>{html.escape(title)}</h1>
{chr(10).join(body)}
</body>
</html>
"""
email = os.environ.get("LINKALL_SUPPORT_EMAIL", "").strip()
if email:
    page = page.replace("&lt;your support address&gt;", html.escape(email))
elif "your support address" in page:
    print("WARNING: the contact line is still a placeholder. Set LINKALL_SUPPORT_EMAIL.", file=sys.stderr)
out.write_text(page)
print(f"wrote {out.relative_to(root)}", file=sys.stderr)
