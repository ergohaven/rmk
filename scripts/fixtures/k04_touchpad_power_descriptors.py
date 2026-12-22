"""Check side identity across all K:04 definitions."""
import json
from pathlib import Path


board = Path(__file__).resolve().parents[2] / "keyboards/k04"
for path in sorted(board.glob("vial*.json")):
    definition = json.loads(path.read_text())
    fields = [(group["name"], field) for group in definition["settings"]
              for field in group["fields"] if field.get("qsid") in (153, 154)]
    expected = [(side + " modules", {"type": "boolean", "title": "Touchpad power saving", "qsid": qsid, "bit": 0})
                for side, qsid in [("Left", 153), ("Right", 154)]]
    assert fields == expected, (path, fields, expected)
print("K:04 descriptor scope, side identity and boolean fields: PASS")
