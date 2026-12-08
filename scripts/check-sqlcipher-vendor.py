import hashlib
from pathlib import Path


def main() -> None:
    vendor = Path(__file__).resolve().parents[1] / "vendor" / "libsqlite3-sys"
    checksums = (vendor / "TRUEMAIL-SHA256SUMS").read_text(encoding="utf-8")
    for line in checksums.splitlines():
        expected, name = line.split(maxsplit=1)
        content = (vendor / name).read_bytes().replace(b"\r\n", b"\n")
        actual = hashlib.sha256(content).hexdigest()
        if actual != expected:
            raise SystemExit(f"Контрольная сумма SQLCipher не совпала: {name}")
        print(f"Проверено: {name}")


if __name__ == "__main__":
    main()
