"""Проверить переходы между страницами сайта и ссылки на их разделы."""

from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urlsplit


class PageLinks(HTMLParser):
    def __init__(self) -> None:
        super().__init__()
        self.ids: set[str] = set()
        self.links: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        values = dict(attrs)
        if fragment := values.get("id"):
            self.ids.add(fragment)
        if tag == "a" and (link := values.get("href")):
            self.links.append(link)


def main() -> int:
    root = Path(__file__).resolve().parent.parent / "website"
    pages = {}
    for path in sorted(root.rglob("*.html")):
        parser = PageLinks()
        parser.feed(path.read_text(encoding="utf-8"))
        pages[path] = parser
    required = ("index.html", "privacy/index.html", "terms/index.html")
    problems = [f"Отсутствует страница {name}" for name in required if root / name not in pages]
    checked = 0
    for page, parser in pages.items():
        for link in parser.links:
            uri = urlsplit(link)
            if uri.scheme or uri.netloc:
                continue
            path = unquote(uri.path)
            if not path:
                target = page
            elif path.startswith("/"):
                target = (root / path.lstrip("/")).resolve()
            else:
                target = (page.parent / path).resolve()
            if target.is_dir():
                target /= "index.html"
            checked += 1
            if not target.is_relative_to(root) or not target.is_file():
                problems.append(f"{page.relative_to(root)} - неверная ссылка {link}")
            elif uri.fragment and (target not in pages or unquote(uri.fragment) not in pages[target].ids):
                problems.append(f"{page.relative_to(root)} - отсутствует раздел {link}")
    for problem in problems:
        print(problem)
    print(f"Страниц {len(pages)}, проверено ссылок {checked}")
    return int(bool(problems))


if __name__ == "__main__":
    raise SystemExit(main())
