"""Build the static policy site from docs/PRIVACY.md.

Usage (from the repository root): python site/build.py
Output: site/dist/, ready for Cloudflare Pages or GitHub Pages
(build command: python site/build.py, output directory: site/dist).

Handles the small Markdown subset the policy uses: # headings, paragraphs,
**bold**, `code` and [links](url).
"""
import html
import os
import re

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "site", "dist")

PAGE = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
:root {{ color-scheme: light dark; --bg:#FAF8F2; --fg:#1d221d; --muted:#5d5a52; --accent:#013E37; }}
@media (prefers-color-scheme: dark) {{ :root {{ --bg:#20231F; --fg:#F2EFE6; --muted:#B8AD96; --accent:#FFEFB3; }} }}
body {{ margin:0; background:var(--bg); color:var(--fg); font:17px/1.6 -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; }}
main {{ max-width:42rem; margin:0 auto; padding:3rem 1.25rem 4rem; }}
h1 {{ font-size:2rem; line-height:1.2; margin:0 0 1rem; }}
h2 {{ font-size:1.2rem; margin:2rem 0 .5rem; color:var(--accent); }}
a {{ color:var(--accent); }}
code {{ font:.9em ui-monospace, Menlo, monospace; }}
footer {{ margin-top:3rem; color:var(--muted); font-size:.9rem; }}
</style>
</head>
<body><main>
{body}
<footer>AI Harness</footer>
</main></body>
</html>
"""


def inline(text):
    t = html.escape(text, quote=False)
    t = re.sub(r"\*\*(.+?)\*\*", r"<strong>\1</strong>", t)
    t = re.sub(r"`(.+?)`", r"<code>\1</code>", t)
    t = re.sub(r"\[(.+?)\]\((https?://[^)\s]+)\)", r'<a href="\2">\1</a>', t)
    return t


def render(md):
    out, para, title = [], [], "Privacy policy"
    def flush():
        if para:
            out.append("<p>" + inline(" ".join(para)) + "</p>")
            para.clear()
    for line in md.splitlines():
        m = re.match(r"^(#{1,3})\s+(.*)$", line)
        if m:
            flush()
            level = len(m.group(1))
            if level == 1:
                title = m.group(2).strip()
            out.append(f"<h{level}>{inline(m.group(2).strip())}</h{level}>")
        elif not line.strip():
            flush()
        else:
            para.append(line.strip())
    flush()
    return title, "\n".join(out)


def main():
    src = open(os.path.join(ROOT, "docs", "PRIVACY.md"), encoding="utf-8").read()
    title, body = render(src)
    page = PAGE.format(title=html.escape(title), body=body)
    for rel in ("privacy/index.html", "index.html"):
        path = os.path.join(OUT, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w", encoding="utf-8", newline="\n") as f:
            f.write(page)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
