from __future__ import annotations

from dataclasses import dataclass
import json
from pathlib import Path
import re
import struct

from .jsonio import read_jsonl
from .workspace import Workspace


SHAPE_TYPE_POLYGON = 5
SHAPE_TYPE_POLYGON_Z = 15
SHAPE_TYPE_POLYGON_M = 25

SHRUB_TRANSLATIONS = {
    "柠条": "caragana",
    "藏锦鸡儿": "tibetan_peashrub",
    "臧锦鸡儿": "tibetan_peashrub",
    "虎榛子": "oryel_hazel",
    "锦鸡儿": "peashrub",
}

FIELD_ALIASES: dict[str, tuple[str, ...]] = {
    "sample_no": ("样地号", "sample_id", "id", "orig_fid", "fid"),
    "dominant_shrub": ("优势灌", "dominant_shrub", "species", "shrub"),
    "group_type": ("类型", "type", "group_name", "group"),
}


@dataclass(frozen=True)
class RawFeature:
    source_file: str
    attrs: dict[str, str]
    bbox: tuple[float, float, float, float]
    points: tuple[tuple[float, float], ...]


def _normalize_field_name(name: str) -> str:
    return re.sub(r"[^0-9a-zA-Z\u4e00-\u9fff]+", "", (name or "").strip()).lower()


def _field_alias_lookup(attrs: dict[str, str], canonical_name: str) -> str:
    aliases = FIELD_ALIASES.get(canonical_name, ())
    normalized = {_normalize_field_name(key): value for key, value in attrs.items()}
    for alias in aliases:
        value = normalized.get(_normalize_field_name(alias))
        if value is not None and str(value).strip():
            return str(value).strip()
    return ""


def _to_ascii_slug(value: str, fallback: str) -> str:
    value = (value or "").strip()
    if not value:
        return fallback
    result = []
    last_sep = False
    for ch in value:
        if ch.isascii() and ch.isalnum():
            result.append(ch.lower())
            last_sep = False
        else:
            if not last_sep:
                result.append("_")
                last_sep = True
    slug = "".join(result).strip("_")
    return slug or fallback


def _translate_shrub(name: str) -> str:
    name = (name or "").strip()
    if re.fullmatch(r"\d+", name):
        return "shrub"
    if name in SHRUB_TRANSLATIONS:
        return SHRUB_TRANSLATIONS[name]
    return _to_ascii_slug(name, "shrub")


def _resolve_group_name(filename: str) -> str:
    lower = filename.lower()
    if "manual" in lower:
        return "manual"
    if "natural_part2l" in lower:
        return "natural_part2_detail"
    if "natural_part" in lower:
        return "natural_part2"
    if "natural_envelope" in lower or ("natural" in lower and "part" not in lower):
        return "natural_part1"
    return "unknown"


def _build_sample_id(attrs: dict[str, str], group_name: str, fallback_index: int) -> str:
    if group_name == "natural_part2":
        orig_fid = (attrs.get("ORIG_FID") or "").strip()
        digits = re.sub(r"\D+", "", orig_fid)
        if digits:
            return f"plot_np2_{int(digits):03d}"
    value = _field_alias_lookup(attrs, "sample_no")
    if value:
        if group_name == "natural_part2":
            digits = re.sub(r"\D+", "", value)
            if digits:
                return f"plot_np2_{int(digits):03d}"
        digits = re.sub(r"\D+", "", value)
        if digits:
            return f"plot_{int(digits)}"
        return f"plot_{_to_ascii_slug(value, str(fallback_index))}"
    return f"plot_{fallback_index}"


def _polygon_wkt(points: tuple[tuple[float, float], ...]) -> str:
    ring = list(points)
    if ring and ring[0] != ring[-1]:
        ring.append(ring[0])
    return "POLYGON((" + ",".join(f"{lon} {lat}" for lon, lat in ring) + "))"


def _decode_dbf_field_name(raw: bytes) -> str:
    name_bytes = raw.split(b"\x00", 1)[0]
    for encoding in ("utf-8", "gbk", "latin1"):
        try:
            return name_bytes.decode(encoding).strip()
        except Exception:
            continue
    return name_bytes.decode("latin1", "ignore").strip()


def _read_dbf_records(path: Path) -> tuple[list[str], list[dict[str, str]]]:
    data = path.read_bytes()
    num_records = struct.unpack("<I", data[4:8])[0]
    header_len = struct.unpack("<H", data[8:10])[0]
    rec_len = struct.unpack("<H", data[10:12])[0]
    fields: list[tuple[str, int]] = []
    offset = 32
    while data[offset] != 0x0D:
        name = _decode_dbf_field_name(data[offset : offset + 11])
        field_len = data[offset + 16]
        fields.append((name, field_len))
        offset += 32
    records: list[dict[str, str]] = []
    record_offset = header_len
    for _ in range(num_records):
        record = data[record_offset : record_offset + rec_len]
        record_offset += rec_len
        if not record or record[:1] == b"*":
            continue
        pos = 1
        row: dict[str, str] = {}
        for name, field_len in fields:
            raw = record[pos : pos + field_len]
            pos += field_len
            text = ""
            for encoding in ("utf-8", "gbk", "latin1"):
                try:
                    text = raw.decode(encoding).strip()
                    break
                except Exception:
                    continue
            row[name] = text
        records.append(row)
    return [name for name, _ in fields], records


def _read_polygon_shp(path: Path) -> list[tuple[tuple[float, float, float, float], tuple[tuple[float, float], ...]]]:
    data = path.read_bytes()
    file_length_words = struct.unpack(">I", data[24:28])[0]
    file_length = file_length_words * 2
    offset = 100
    features: list[tuple[tuple[float, float, float, float], tuple[tuple[float, float], ...]]] = []
    while offset + 8 <= file_length and offset + 8 <= len(data):
        _, content_length_words = struct.unpack(">II", data[offset : offset + 8])
        content_length = content_length_words * 2
        body = data[offset + 8 : offset + 8 + content_length]
        offset += 8 + content_length
        if len(body) < 44:
            continue
        shape_type = struct.unpack("<I", body[:4])[0]
        if shape_type not in (SHAPE_TYPE_POLYGON, SHAPE_TYPE_POLYGON_Z, SHAPE_TYPE_POLYGON_M):
            continue
        min_x, min_y, max_x, max_y = struct.unpack("<4d", body[4:36])
        num_parts, num_points = struct.unpack("<2I", body[36:44])
        points_offset = 44 + num_parts * 4
        points: list[tuple[float, float]] = []
        for point_index in range(num_points):
            base = points_offset + point_index * 16
            x, y = struct.unpack("<2d", body[base : base + 16])
            points.append((x, y))
        features.append(((min_y, min_x, max_y, max_x), tuple(points)))
    return features


def read_shapefile(path: Path) -> list[RawFeature]:
    field_names, records = _read_dbf_records(path.with_suffix(".dbf"))
    polygons = _read_polygon_shp(path)
    if len(records) != len(polygons):
        raise RuntimeError(f"shp/dbf record count mismatch: {path}")
    items: list[RawFeature] = []
    for attrs, (bbox, points) in zip(records, polygons):
        normalized_attrs = {key: attrs[key] for key in field_names if key in attrs}
        items.append(RawFeature(source_file=path.name, attrs=normalized_attrs, bbox=bbox, points=points))
    return items


def import_samples(workspace: Workspace, *, input_path: Path, source_name: str, limit: int = 0, dry_run: bool = False) -> dict[str, int]:
    workspace.ensure_layout()
    if input_path.is_dir():
        shapefiles = sorted(path for path in input_path.glob("*.shp") if "part2l" not in path.name.lower())
    elif input_path.suffix.lower() == ".shp":
        shapefiles = [input_path]
    else:
        raise RuntimeError(f"unsupported input path: {input_path}")

    imported = 0
    features_seen = 0
    sample_rows: list[dict] = []
    for shp_path in shapefiles:
        raw_features = read_shapefile(shp_path)
        for index, raw in enumerate(raw_features, start=1):
            features_seen += 1
            if limit > 0 and imported >= limit:
                break
            group_name = _resolve_group_name(raw.source_file)
            sample_id = _build_sample_id(raw.attrs, group_name, index)
            dominant_raw = _field_alias_lookup(raw.attrs, "dominant_shrub")
            dominant_shrub = "shrub" if group_name == "natural_part2" else _translate_shrub(dominant_raw or raw.attrs.get("类型", "") or group_name)
            placemark_name = (
                raw.attrs.get("优势灌")
                or raw.attrs.get("样地号")
                or raw.attrs.get("Id")
                or raw.attrs.get("site")
                or raw.attrs.get("plot")
                or sample_id
            )
            min_lat, min_lon, max_lat, max_lon = raw.bbox
            sample_rows.append(
                {
                    "sample_id": sample_id,
                    "source_name": source_name,
                    "source_file": raw.source_file,
                    "group_name": group_name,
                    "dominant_shrub": dominant_shrub,
                    "placemark_name": placemark_name,
                    "bbox": {
                        "min_lat": float(min_lat),
                        "min_lon": float(min_lon),
                        "max_lat": float(max_lat),
                        "max_lon": float(max_lon),
                    },
                    "geometry_wkt": _polygon_wkt(raw.points),
                    "points": [[float(lon), float(lat)] for lon, lat in raw.points],
                    "properties": raw.attrs,
                }
            )
            imported += 1
        if limit > 0 and imported >= limit:
            break
    if not dry_run:
        existing = {str(row["sample_id"]): row for row in read_jsonl(workspace.samples_path)}
        for row in sample_rows:
            existing[str(row["sample_id"])] = row
        workspace.samples_path.parent.mkdir(parents=True, exist_ok=True)
        with workspace.samples_path.open("w", encoding="utf-8") as fh:
            for sample_id in sorted(existing):
                fh.write(json.dumps(existing[sample_id], ensure_ascii=False) + "\n")
    return {"shapefiles": len(shapefiles), "features_seen": features_seen, "features_imported": imported}


def load_samples(workspace: Workspace, sample_ids: list[str] | None = None) -> list[dict]:
    rows = read_jsonl(workspace.samples_path)
    if sample_ids:
        wanted = set(sample_ids)
        rows = [row for row in rows if str(row["sample_id"]) in wanted]
    return rows
