"""Core scanner, block resolver, and surgical saver for edit-core-comm."""

from __future__ import annotations

import dataclasses
import glob
import hashlib
import os
import re
from pathlib import Path
from typing import Any, Sequence

from doc_curation.md.content_processor import section_helper
from doc_curation.md.content_processor.details import common as details_common
from doc_curation.md.content_processor.include import seeker as include_seeker
from doc_curation.md.content_processor.include import transformer as include_transformer
from local_diff_san import core as local_diff_core

DEFAULT_HUGO_BASE_DIR = "/home/vvasuki/gitland/vishvAsa"

_FRONTMATTER_RE = re.compile(
  r"\A(?:\+\+\+\r?\n(?:.*?\r?\n)?\+\+\+(?:\r?\n|\Z)|---\r?\n(?:.*?\r?\n)?---(?:\r?\n|\Z))",
  flags=re.DOTALL,
)
_TOML_TITLE_RE = re.compile(r'(?m)^title\s*=\s*["\'](.+?)["\']\s*$')
_YAML_TITLE_RE = re.compile(r'(?m)^title\s*:\s*["\']?(.+?)["\']?\s*$')

_GENERIC_WRAPPERS = frozenset({"सर्वाष् टीकाः", "सर्वा अवतारिकाः"})
_AVATARIKA_SUMMARY_RE = re.compile(r"(?:अवतारिका|विनियोग|प्रस्तावः?|भूमिका|^विषयः$|Note$)")
_VOLATILE_SVARA_SUFFIX_RE = re.compile(
  r"\s*\((?:\d+/\d+\s+व्यत्यस्त-स्वराः|स्वराः\s+पूर्याः|यन्त्र-स्वरः)\)\s*$"
)
_PADAPATHA_CLEAN_RE = re.compile(r"^(पद-?पाठः\s*\(यान्त्रिकः)\s*[-–—]\s*[^)]*\)$")
_TRAILING_NUMERIC_ID_RE = re.compile(r"\s*[-–—]\s*[०-९0-9]+(?:\s*[,–\-]\s*[०-९0-9]+)*\s*$")


class BlockConflictError(RuntimeError):
  """Raised when an on-disk block changed externally before saving."""


@dataclasses.dataclass
class EditableBlock:
  """One editable Markdown block resolved to its authoritative source file."""

  block_id: str
  role: str  # "vp" | "commentary" | "avatarika" | "mula" | "padapatha"
  filter_key: str
  group_title: str
  block_title: str
  source_file: str
  display_file: str
  storage_kind: str  # "inline_details" | "static_details" | "static_bare"
  leaf_idx: int
  body: str
  orig_sha1: str
  host_files: list[str] = dataclasses.field(default_factory=list)
  include_url: str = ""

  def to_dict(self, *, file_statuses: dict[str, str] | None = None, hugo_base_dir: str | None = None) -> dict[str, Any]:
    src = os.path.normpath(self.source_file)
    return {
      "block_id": self.block_id,
      "role": self.role,
      "filter_key": self.filter_key,
      "group_title": self.group_title,
      "block_title": self.block_title,
      "source_file": src,
      "source_rel": vishvasa_rel_path(src, hugo_base_dir),
      "source_git_xy": (file_statuses or {}).get(src, "clean"),
      "display_file": self.display_file,
      "storage_kind": self.storage_kind,
      "leaf_idx": self.leaf_idx,
      "body": self.body,
      "orig_sha1": self.orig_sha1,
      "host_files": list(self.host_files),
      "host_files_rel": [vishvasa_rel_path(hf, hugo_base_dir) for hf in self.host_files],
      "include_url": self.include_url,
    }


@dataclasses.dataclass
class EditUnit:
  """A verse/mantra unit pairing its विश्वास-प्रस्तुतिः with commentary/layer blocks."""

  unit_id: str
  display_file: str
  file_title: str
  section_heading: str
  unit_idx: int
  vp_block: EditableBlock | None
  other_blocks: list[EditableBlock] = dataclasses.field(default_factory=list)

  def to_dict(self, *, file_statuses: dict[str, str] | None = None, hugo_base_dir: str | None = None) -> dict[str, Any]:
    return {
      "unit_id": self.unit_id,
      "display_file": self.display_file,
      "display_rel": vishvasa_rel_path(self.display_file, hugo_base_dir),
      "file_title": self.file_title,
      "section_heading": self.section_heading,
      "unit_idx": self.unit_idx,
      "vp_block": self.vp_block.to_dict(file_statuses=file_statuses, hugo_base_dir=hugo_base_dir) if self.vp_block else None,
      "other_blocks": [b.to_dict(file_statuses=file_statuses, hugo_base_dir=hugo_base_dir) for b in self.other_blocks],
    }


def _sha1_text(txt: str) -> str:
  return hashlib.sha1(txt.encode("utf-8")).hexdigest()[:16]


def _strip_frontmatter(txt: str) -> tuple[str, str]:
  """Split leading YAML/TOML frontmatter anchored at start of file."""
  m = _FRONTMATTER_RE.match(txt)
  if not m:
    return "", txt
  return m.group(0), txt[m.end() :]


def _extract_file_title(fm: str, fp: str) -> str:
  if fm:
    m = _TOML_TITLE_RE.search(fm) or _YAML_TITLE_RE.search(fm)
    if m:
      return m.group(1).strip()
  return os.path.splitext(os.path.basename(fp))[0]


def find_git_root(path: str | Path, cache: dict[str, str | None] | None = None) -> str | None:
  """Locate the enclosing Git repository root for ``path`` using ``local_diff_san``."""
  abs_p = os.path.normpath(os.path.abspath(os.fspath(path)))
  key = abs_p if os.path.isdir(abs_p) else os.path.dirname(abs_p)
  if cache is not None and key in cache:
    return cache[key]
  rr = local_diff_core.find_git_root(abs_p)
  out = str(rr) if rr else None
  if cache is not None:
    cache[key] = out
  return out


def get_git_status_map(repo_root: str) -> tuple[dict[str, str], list[str]]:
  """Return ``({abs_path: porcelain_xy}, staged_rel_paths)`` via ``local_diff_san``."""
  try:
    st_map, staged, _ = local_diff_core.get_git_status_map(repo_root)
    return st_map, staged
  except Exception:
    return {}, []


def infer_hugo_base_dir(scan_path: str) -> str:
  """Infer parent ``vishvAsa`` workspace directory containing sibling repos."""
  abs_p = os.path.abspath(os.path.expanduser(scan_path))
  probe = abs_p if os.path.isdir(abs_p) else os.path.dirname(abs_p)
  parts = Path(probe).parts
  for i, part in enumerate(parts):
    if part == "vishvAsa" and i > 0:
      return str(Path(*parts[: i + 1]))
  cur = Path(probe)
  for parent in [cur, *cur.parents]:
    if (parent / "content").is_dir() or (parent / "static").is_dir():
      return str(parent.parent)
  return DEFAULT_HUGO_BASE_DIR


def vishvasa_rel_path(path: str | None, hugo_base_dir: str | None = None) -> str:
  """Format ``path`` relative to the ``vishvAsa`` root (starting at ``<repo>/...``)."""
  if not path:
    return ""
  norm_p = os.path.normpath(os.path.expanduser(path))
  base = os.path.normpath(hugo_base_dir) if hugo_base_dir else DEFAULT_HUGO_BASE_DIR
  if base:
    try:
      rel = os.path.relpath(norm_p, base)
      if not rel.startswith("..") and rel != ".":
        return rel
    except ValueError:
      pass
  norm_s = norm_p.replace("\\", "/")
  for marker in ("/vishvAsa/", "/repo/"):
    if marker in norm_s:
      return norm_s.split(marker, 1)[1]
  parts = Path(norm_p).parts
  for seg in ("vedAH", "vedAH_Rk", "vedAH_yajuH", "vedAH_sAma", "mahAbhAratam", "rAmAyaNam"):
    if seg in parts:
      return os.path.join(*parts[parts.index(seg) :])
  return norm_p


def normalize_commentary_key(group_title: str, block_title: str) -> str:
  """Compute a stable cross-verse commentary selection key from group + summary title."""
  grp = _VOLATILE_SVARA_SUFFIX_RE.sub("", (group_title or "").strip()).strip()
  blk = _VOLATILE_SVARA_SUFFIX_RE.sub("", (block_title or "").strip()).strip()
  blk = _PADAPATHA_CLEAN_RE.sub(r"\1)", blk)
  if blk and not blk.startswith(("मूलम्", "विश्वास-प्रस्तुतिः")):
    cleaned = _TRAILING_NUMERIC_ID_RE.sub("", blk).strip()
    if cleaned:
      blk = cleaned
  if grp and grp not in _GENERIC_WRAPPERS:
    if grp == "मूलम्" and blk.startswith("मूलम्"):
      return blk
    if blk and blk != grp:
      return f"{grp} › {blk}"
    return grp
  return blk or grp or "Comment"


def classify_block_role(group_title: str, block_title: str, *, filter_key: str = "") -> str:
  """Classify a block into ``vp``, ``avatarika``, ``mula``, ``padapatha``, or ``commentary``."""
  grp = (group_title or "").strip()
  blk = _VOLATILE_SVARA_SUFFIX_RE.sub("", (block_title or "").strip()).strip()
  if blk.startswith("विश्वास-प्रस्तुतिः") or grp.startswith("विश्वास-प्रस्तुतिः"):
    return "vp"
  if blk.startswith(("पद-पाठः", "पदपाठः")):
    return "padapatha"
  if blk == "मूलम्" or blk.startswith(("मूलम् -", "मूलम् (")) or (grp == "मूलम्" and blk == "मूलम्"):
    return "mula"
  if grp == "सर्वा अवतारिकाः" or (_AVATARIKA_SUMMARY_RE.search(blk) and "टीका" not in blk):
    return "avatarika"
  if filter_key == "मूलम्":
    return "mula"
  return "commentary"


def _effective_wrapper_group(group_title: str) -> str:
  grp = (group_title or "").strip()
  return "" if grp in _GENERIC_WRAPPERS else grp


def _match_details_pattern(pattern: str, title: str) -> bool:
  if not pattern:
    return True
  try:
    return re.search(pattern, title) is not None
  except re.error:
    return pattern in title


def _leaf_index_map(txt: str) -> dict[tuple[int, int], int]:
  """Map ``(body_start, close_start)`` of leaf non-include ``<details>`` to leaf ordinal."""
  leaves = details_common.parse_details(
    txt, skip_js_includes=True, leaves_only=True, require_summary=True
  )
  return {(b.body_start, b.close_start): idx for idx, b in enumerate(leaves)}


def _extract_static_vp_blocks(
  tgt_fp: str,
  *,
  display_fp: str,
  host_files: Sequence[str],
  details_pattern: str = "",
  include_url: str = "",
  cache: dict[str, list[details_common.DetailBlock]],
) -> list[EditableBlock]:
  txt = open(tgt_fp, encoding="utf-8", errors="ignore").read()
  _, body_after_fm = _strip_frontmatter(txt)
  stripped = body_after_fm.strip("\n")
  if tgt_fp not in cache:
    cache[tgt_fp] = details_common.parse_details(
      txt, skip_js_includes=True, leaves_only=True, require_summary=True
    )
  leaves = cache[tgt_fp]
  matching = [
    (idx, blk)
    for idx, blk in enumerate(leaves)
    if blk.title.startswith("विश्वास-प्रस्तुतिः") and _match_details_pattern(details_pattern, blk.title)
  ]
  if matching:
    out: list[EditableBlock] = []
    for idx, blk in matching:
      b_txt = blk.body_raw.strip("\n")
      out.append(
        EditableBlock(
          block_id=_sha1_text(f"vp|{tgt_fp}|static_details|{idx}|{blk.title}"),
          role="vp",
          filter_key="विश्वास-प्रस्तुतिः",
          group_title="",
          block_title=blk.title,
          source_file=os.path.normpath(tgt_fp),
          display_file=display_fp,
          storage_kind="static_details",
          leaf_idx=idx,
          body=b_txt,
          orig_sha1=_sha1_text(b_txt),
          host_files=list(host_files),
          include_url=include_url,
        )
      )
    return out
  return [
    EditableBlock(
      block_id=_sha1_text(f"vp|{tgt_fp}|static_bare|0"),
      role="vp",
      filter_key="विश्वास-प्रस्तुतिः",
      group_title="",
      block_title="विश्वास-प्रस्तुतिः",
      source_file=os.path.normpath(tgt_fp),
      display_file=display_fp,
      storage_kind="static_bare",
      leaf_idx=0,
      body=stripped,
      orig_sha1=_sha1_text(stripped),
      host_files=list(host_files),
      include_url=include_url,
    )
  ]


def _extract_static_layer_blocks(
  tgt_fp: str,
  *,
  display_fp: str,
  group_title: str,
  host_files: Sequence[str],
  details_pattern: str = "",
  include_url: str = "",
  cache: dict[str, list[details_common.DetailBlock]],
) -> list[EditableBlock]:
  txt = open(tgt_fp, encoding="utf-8", errors="ignore").read()
  fm, body_after_fm = _strip_frontmatter(txt)
  stripped = body_after_fm.strip("\n")
  if tgt_fp not in cache:
    cache[tgt_fp] = details_common.parse_details(
      txt, skip_js_includes=True, leaves_only=True, require_summary=True
    )
  leaves = cache[tgt_fp]
  eff_group = _effective_wrapper_group(group_title)
  if leaves:
    out: list[EditableBlock] = []
    for idx, blk in enumerate(leaves):
      if details_pattern and not _match_details_pattern(details_pattern, blk.title):
        continue
      fkey = normalize_commentary_key(eff_group, blk.title)
      role = classify_block_role(group_title, blk.title, filter_key=fkey)
      b_txt = blk.body_raw.strip("\n")
      out.append(
        EditableBlock(
          block_id=_sha1_text(f"layer|{tgt_fp}|static_details|{idx}|{blk.title}"),
          role=role,
          filter_key=fkey,
          group_title=eff_group,
          block_title=blk.title,
          source_file=os.path.normpath(tgt_fp),
          display_file=display_fp,
          storage_kind="static_details",
          leaf_idx=idx,
          body=b_txt,
          orig_sha1=_sha1_text(b_txt),
          host_files=list(host_files),
          include_url=include_url,
        )
      )
    return out
  if not stripped:
    return []
  fallback_title = eff_group or _extract_file_title(fm, tgt_fp)
  fkey = normalize_commentary_key("", fallback_title)
  role = classify_block_role(group_title, fallback_title, filter_key=fkey)
  return [
    EditableBlock(
      block_id=_sha1_text(f"layer|{tgt_fp}|static_bare|0"),
      role=role,
      filter_key=fkey,
      group_title="",
      block_title=fallback_title,
      source_file=os.path.normpath(tgt_fp),
      display_file=display_fp,
      storage_kind="static_bare",
      leaf_idx=0,
      body=stripped,
      orig_sha1=_sha1_text(stripped),
      host_files=list(host_files),
      include_url=include_url,
    )
  ]


def _is_multi_cluster_composite_target(tgt_fp: str, url: str) -> bool:
  """Return True when ``tgt_fp`` is a whole-chapter/composite file rather than a single layer include."""
  if "/vishvAsa-prastutiH/" in url or "/sarvASh_TIkAH/" in url or "/mUlam/" in url:
    return False
  try:
    tgt_txt = open(tgt_fp, encoding="utf-8", errors="ignore").read()
  except OSError:
    return False
  if "js_include" in tgt_txt:
    return True
  return any(
    b.title.startswith("विश्वास-प्रस्तुतिः")
    for b in details_common.parse_details(tgt_txt, skip_js_includes=True, leaves_only=True, require_summary=True)
  )


def _extract_units_from_file(
  fp: str,
  hugo_base_dir: str,
  *,
  host_map: dict[str, list[str]],
  static_leaf_cache: dict[str, list[details_common.DetailBlock]],
  composite_targets_out: list[str] | None = None,
) -> list[EditUnit]:
  """Parse a single Markdown file into ordered ``EditUnit`` objects."""
  txt = open(fp, encoding="utf-8", errors="ignore").read()
  norm_fp = os.path.normpath(fp)
  fm, _ = _strip_frontmatter(txt)
  file_title = _extract_file_title(fm, fp)
  all_headings = section_helper.find_headings(
    txt,
    min_level=1,
    max_level=4,
    skip_details=True,
    skip_js_includes=True,
    skip_frontmatter=True,
    skip_fenced_code=True,
  )

  def _heading_at(pos: int) -> str:
    last = ""
    for h in all_headings:
      if h.start <= pos:
        last = f"{'#' * h.level} {h.title}"
      else:
        break
    return last

  resolved_cache: dict[str, str | None] = {}

  def _res_url(u: str) -> str | None:
    if u not in resolved_cache:
      resolved_cache[u] = include_seeker.resolve_include_file_path(u, hugo_base_dir, fp)
    return resolved_cache[u]

  # Resolve non-overlapping innermost canonical includes + delegate whole-file composite includes
  all_inc = include_seeker.parse_js_includes(txt, recursive=True, require_url=True)
  comp_spans: list[tuple[int, int]] = []
  cand_layer_incs: list[tuple[include_seeker.JsIncludeBlock, str, str, str]] = []
  for inc_blk in all_inc:
    u = inc_blk.url.strip()
    tgt = _res_url(u)
    if not tgt or not os.path.isfile(tgt):
      continue
    norm_tgt = os.path.normpath(tgt)
    if norm_tgt == norm_fp:
      continue
    if _is_multi_cluster_composite_target(norm_tgt, u):
      comp_spans.append((inc_blk.start, inc_blk.end))
      if composite_targets_out is not None and norm_tgt not in composite_targets_out:
        composite_targets_out.append(norm_tgt)
      continue
    title_attr = (include_seeker.get_tag_attr(inc_blk.open_tag, "title") or "").strip()
    det_pat = (include_seeker.get_tag_attr(inc_blk.open_tag, "detailsPattern") or "").strip()
    cand_layer_incs.append((inc_blk, norm_tgt, title_attr, det_pat))

  # Filter out parent unresolved wrappers or nested duplicates inside composite spans
  resolved_incs = [
    item
    for item in cand_layer_incs
    if not any(cs <= item[0].start and item[0].end <= ce for cs, ce in comp_spans)
  ]
  leaf_map = _leaf_index_map(txt)
  top_details = details_common.parse_details(
    txt, skip_js_includes=True, recursive=False, require_summary=True
  )

  # Build chronologically ordered top-level items: ("detail", start, DetailBlock) | ("inc", start, tuple)
  timeline: list[tuple[int, str, Any]] = []
  for blk in top_details:
    if any(cs <= blk.start and blk.end <= ce for cs, ce in comp_spans):
      continue
    timeline.append((blk.start, "detail", blk))
  for entry in resolved_incs:
    timeline.append((entry[0].start, "inc", entry))
  timeline.sort(key=lambda t: t[0])

  units: list[EditUnit] = []
  cur_unit: EditUnit | None = None
  cur_unit_has_post_tika: bool = False
  pending_pre: list[EditableBlock] = []
  pending_pre_heading: str = ""

  def _make_inline_block(blk: details_common.DetailBlock, group_title: str) -> EditableBlock:
    eff_group = _effective_wrapper_group(group_title)
    fkey = normalize_commentary_key(eff_group, blk.title)
    role = classify_block_role(group_title, blk.title, filter_key=fkey)
    l_idx = leaf_map.get((blk.body_start, blk.close_start), -1)
    if l_idx < 0:
      # Fallback when an outer detail itself wraps non-leaf children
      all_det = details_common.parse_details(txt, skip_js_includes=True, recursive=True, require_summary=True)
      for di, d in enumerate(all_det):
        if d.body_start == blk.body_start and d.close_start == blk.close_start:
          l_idx = di
          break
    b_txt = blk.body_raw.strip("\n")
    return EditableBlock(
      block_id=_sha1_text(f"inline|{norm_fp}|{blk.body_start}|{blk.close_start}|{blk.title}"),
      role=role,
      filter_key=fkey,
      group_title=eff_group,
      block_title=blk.title,
      source_file=norm_fp,
      display_file=norm_fp,
      storage_kind="inline_details",
      leaf_idx=max(0, l_idx),
      body=b_txt,
      orig_sha1=_sha1_text(b_txt),
      host_files=list(host_map.get(norm_fp, ())),
    )

  def _is_timeline_vp_or_avatarika(t_idx: int) -> bool:
    if t_idx < 0 or t_idx >= len(timeline):
      return False
    _, t_kind, t_obj = timeline[t_idx]
    if t_kind == "detail":
      t_title = (t_obj.title or "").strip()
      if t_title.startswith("विश्वास-प्रस्तुतिः") or t_title == "सर्वा अवतारिकाः":
        return True
      return classify_block_role("", t_title) == "avatarika"
    inc_b, _, t_attr, _ = t_obj
    u_u = inc_b.url.strip()
    return (
      "/vishvAsa-prastutiH/" in u_u
      or t_attr.startswith("विश्वास-प्रस्तुतिः")
      or t_attr == "सर्वा अवतारिकाः"
    )

  def _close_on_heading_change(start_pos: int) -> str:
    nonlocal cur_unit, cur_unit_has_post_tika, pending_pre, pending_pre_heading
    h_now = _heading_at(start_pos)
    if cur_unit is not None and h_now and h_now != cur_unit.section_heading:
      cur_unit = None
      cur_unit_has_post_tika = False
    if pending_pre and h_now and pending_pre_heading and h_now != pending_pre_heading:
      u_idx = len(units)
      units.append(
        EditUnit(
          unit_id=_sha1_text(f"unit|{norm_fp}|{u_idx}|standalone|{pending_pre[0].block_id}"),
          display_file=norm_fp,
          file_title=file_title,
          section_heading=pending_pre_heading,
          unit_idx=u_idx,
          vp_block=None,
          other_blocks=list(pending_pre),
        )
      )
      pending_pre = []
      pending_pre_heading = ""
    return h_now

  def _attach_layer_group(
    blocks: Sequence[EditableBlock],
    start_pos: int,
    *,
    is_avatarika_group: bool,
    t_idx: int,
  ) -> None:
    nonlocal cur_unit, cur_unit_has_post_tika, pending_pre, pending_pre_heading
    if not blocks:
      return
    h_now = _close_on_heading_change(start_pos)
    if is_avatarika_group:
      next_starts_unit = _is_timeline_vp_or_avatarika(t_idx + 1)
      if cur_unit is None or cur_unit_has_post_tika or next_starts_unit:
        cur_unit = None
        cur_unit_has_post_tika = False
        pending_pre.extend(blocks)
        if h_now:
          pending_pre_heading = h_now
        return
      cur_unit.other_blocks.extend(blocks)
      return

    if cur_unit is not None:
      cur_unit.other_blocks.extend(blocks)
      cur_unit_has_post_tika = True
      return

    # Standalone VP-less layer cluster (e.g. pratīka सर्वाष् टीकाः after a new heading/avatārikā, or commentary-only file)
    u_idx = len(units)
    attached = [*pending_pre, *blocks]
    pending_pre = []
    pending_pre_heading = ""
    cur_unit = EditUnit(
      unit_id=_sha1_text(f"unit|{norm_fp}|{u_idx}|standalone|{attached[0].block_id}"),
      display_file=norm_fp,
      file_title=file_title,
      section_heading=h_now,
      unit_idx=u_idx,
      vp_block=None,
      other_blocks=attached,
    )
    cur_unit_has_post_tika = True
    units.append(cur_unit)

  def _push_vp_block(vp_eb: EditableBlock, start_pos: int) -> None:
    nonlocal cur_unit, cur_unit_has_post_tika, pending_pre, pending_pre_heading
    h_now = _close_on_heading_change(start_pos)
    u_idx = len(units)
    pre_attached = list(pending_pre)
    pending_pre = []
    pending_pre_heading = ""
    cur_unit = EditUnit(
      unit_id=_sha1_text(f"unit|{norm_fp}|{u_idx}|{vp_eb.block_id}"),
      display_file=norm_fp,
      file_title=file_title,
      section_heading=h_now,
      unit_idx=u_idx,
      vp_block=vp_eb,
      other_blocks=pre_attached,
    )
    cur_unit_has_post_tika = False
    units.append(cur_unit)

  for t_idx, (pos, kind, obj) in enumerate(timeline):
    if kind == "detail":
      blk: details_common.DetailBlock = obj
      if blk.title.startswith("विश्वास-प्रस्तुतिः"):
        if blk.has_children:
          children = details_common.parse_details(blk.body_raw, skip_js_includes=True, recursive=False, require_summary=True)
          for ch in children:
            adj = dataclasses.replace(
              ch,
              body_start=blk.body_start + ch.body_start,
              close_start=blk.body_start + ch.close_start,
            )
            eb = _make_inline_block(adj, "")
            if eb.role == "vp":
              _push_vp_block(eb, pos)
            else:
              _attach_layer_group([eb], pos, is_avatarika_group=(eb.role == "avatarika"), t_idx=t_idx)
        else:
          _push_vp_block(_make_inline_block(blk, ""), pos)
      elif blk.has_children or blk.title in _GENERIC_WRAPPERS:
        children = details_common.parse_details(
          blk.body_raw, skip_js_includes=True, recursive=False, require_summary=True
        )
        if children:
          group_ebs = []
          for ch in children:
            adj = dataclasses.replace(
              ch,
              body_start=blk.body_start + ch.body_start,
              close_start=blk.body_start + ch.close_start,
            )
            group_ebs.append(_make_inline_block(adj, blk.title))
          is_av = (blk.title == "सर्वा अवतारिकाः") or all(eb.role == "avatarika" for eb in group_ebs)
          _attach_layer_group(group_ebs, pos, is_avatarika_group=is_av, t_idx=t_idx)
        else:
          eb = _make_inline_block(blk, "")
          _attach_layer_group([eb], pos, is_avatarika_group=(eb.role == "avatarika"), t_idx=t_idx)
      else:
        eb = _make_inline_block(blk, "")
        _attach_layer_group([eb], pos, is_avatarika_group=(eb.role == "avatarika"), t_idx=t_idx)
    else:
      inc_blk, tgt_fp, title_attr, det_pat = obj
      hosts = list(dict.fromkeys([norm_fp, *host_map.get(tgt_fp, ())]))
      u_url = inc_blk.url.strip()
      if "/vishvAsa-prastutiH/" in u_url or title_attr.startswith("विश्वास-प्रस्तुतिः"):
        vp_list = _extract_static_vp_blocks(
          tgt_fp,
          display_fp=norm_fp,
          host_files=hosts,
          details_pattern=det_pat,
          include_url=u_url,
          cache=static_leaf_cache,
        )
        for vp_eb in vp_list:
          _push_vp_block(vp_eb, pos)
      else:
        layer_list = _extract_static_layer_blocks(
          tgt_fp,
          display_fp=norm_fp,
          group_title=title_attr,
          host_files=hosts,
          details_pattern=det_pat,
          include_url=u_url,
          cache=static_leaf_cache,
        )
        is_av = (title_attr == "सर्वा अवतारिकाः") or (bool(layer_list) and all(eb.role == "avatarika" for eb in layer_list))
        _attach_layer_group(layer_list, pos, is_avatarika_group=is_av, t_idx=t_idx)

  # Trailing pre-blocks or standalone commentary/note file without any विश्वास-प्रस्तुतिः
  if pending_pre:
    if not units or (pending_pre_heading and pending_pre_heading != units[-1].section_heading):
      u_idx = len(units)
      units.append(
        EditUnit(
          unit_id=_sha1_text(f"unit|{norm_fp}|{u_idx}|orphan"),
          display_file=norm_fp,
          file_title=file_title,
          section_heading=pending_pre_heading or _heading_at(0),
          unit_idx=u_idx,
          vp_block=None,
          other_blocks=list(pending_pre),
        )
      )
    else:
      units[-1].other_blocks.extend(pending_pre)

  return units


def _build_host_map(scan_files: Sequence[str], hugo_base_dir: str) -> dict[str, list[str]]:
  """Build ``target_file -> [host_files]`` across scanned files and sibling content roots."""
  roots: list[str] = []
  for sf in scan_files:
    parent = os.path.dirname(os.path.abspath(sf))
    norm_parts = list(Path(parent).parts)
    if "static" in norm_parts:
      st_idx = norm_parts.index("static")
      for layer in ("vishvAsa-prastutiH", "sarvASh_TIkAH", "mUlam", "sarva-prastutiH"):
        if layer in norm_parts[st_idx:]:
          norm_parts = norm_parts[: norm_parts.index(layer, st_idx)]
          break
      c_parts = list(norm_parts)
      c_parts[st_idx] = "content"
      cand = os.path.join(*c_parts)
      if os.path.isdir(cand) and cand not in roots:
        roots.append(cand)
  host_map: dict[str, list[str]] = {}
  seen: set[str] = set()
  res_cache: dict[str, str | None] = {}

  def _scan_host(hfp: str) -> None:
    nh = os.path.normpath(hfp)
    if nh in seen or not os.path.isfile(nh):
      return
    seen.add(nh)
    try:
      txt = open(nh, encoding="utf-8", errors="ignore").read()
    except OSError:
      return
    if "js_include" not in txt:
      return
    for blk in include_seeker.parse_js_includes(txt, recursive=True, require_url=True):
      u = blk.url.strip()
      if u not in res_cache:
        t = include_seeker.resolve_include_file_path(u, hugo_base_dir, nh)
        res_cache[u] = os.path.normpath(t) if t and os.path.isfile(t) else None
      tgt = res_cache[u]
      if tgt and tgt != nh:
        lst = host_map.setdefault(tgt, [])
        if nh not in lst:
          lst.append(nh)

  for sf in scan_files:
    _scan_host(sf)
  for root in roots:
    for hfp in sorted(glob.glob(os.path.join(root, "**", "*.md"), recursive=True)):
      if os.path.basename(hfp) not in ("_index.md", "file_list.md"):
        _scan_host(hfp)
  return host_map


def _choose_default_commentaries(catalog: Sequence[dict[str, Any]]) -> list[str]:
  """Pick a clean default commentary filter list (first real commentary, avoiding mūla/padapāṭha clutter)."""
  for entry in catalog:
    if entry["role"] == "commentary":
      return [entry["key"]]
  for entry in catalog:
    if entry["role"] == "avatarika":
      return [entry["key"]]
  for entry in catalog:
    if entry["role"] == "mula":
      return [entry["key"]]
  return [catalog[0]["key"]] if catalog else []


def scan_target(target_path: str) -> dict[str, Any]:
  """Scan a Markdown file or directory into editable VP + commentary units and catalog options."""
  abs_target = os.path.abspath(os.path.expanduser(target_path))
  if not os.path.exists(abs_target):
    raise FileNotFoundError(f"Path not found: {target_path}")

  hugo_base = infer_hugo_base_dir(abs_target)
  is_file = os.path.isfile(abs_target)
  scan_dir = os.path.dirname(abs_target) if is_file else abs_target

  if is_file:
    initial_files = [abs_target]
  else:
    initial_files = [
      fp
      for fp in sorted(glob.glob(os.path.join(abs_target, "**", "*.md"), recursive=True))
      if os.path.basename(fp) not in ("_index.md", "file_list.md")
    ]
    # Include _index.md only if nothing else or if no verse files exist
    idx_md = os.path.join(abs_target, "_index.md")
    if not initial_files and os.path.isfile(idx_md):
      initial_files = [idx_md]

  host_map = _build_host_map(initial_files, hugo_base)
  static_leaf_cache: dict[str, list[details_common.DetailBlock]] = {}

  units: list[EditUnit] = []
  pending: list[str] = list(initial_files)
  visited: set[str] = set()
  unit_offset_global = 0

  idx = 0
  while idx < len(pending):
    fp = pending[idx]
    idx += 1
    norm_fp = os.path.normpath(fp)
    if norm_fp in visited or not os.path.isfile(norm_fp):
      continue
    visited.add(norm_fp)
    if not is_file and os.path.basename(norm_fp) in ("_index.md", "file_list.md"):
      continue
    comp_tgts: list[str] = []
    file_units = _extract_units_from_file(
      norm_fp,
      hugo_base,
      host_map=host_map,
      static_leaf_cache=static_leaf_cache,
      composite_targets_out=comp_tgts,
    )
    for tgt in comp_tgts:
      hlst = host_map.setdefault(tgt, [])
      if norm_fp not in hlst:
        hlst.append(norm_fp)
      if tgt not in visited and os.path.basename(tgt) not in ("_index.md", "file_list.md"):
        pending.append(tgt)
    for u in file_units:
      u.unit_idx = unit_offset_global
      unit_offset_global += 1
      units.append(u)

  # Build commentary catalog sorted by importance (commentary -> avatarika -> mula -> padapatha) then doc order
  role_rank = {"commentary": 0, "avatarika": 1, "mula": 2, "padapatha": 3}
  cat_counts: dict[str, dict[str, Any]] = {}
  for u in units:
    seen_in_unit: set[str] = set()
    for b in u.other_blocks:
      ent = cat_counts.setdefault(
        b.filter_key,
        {"key": b.filter_key, "role": b.role, "block_count": 0, "unit_count": 0, "order": len(cat_counts)},
      )
      ent["block_count"] += 1
      if b.filter_key not in seen_in_unit:
        seen_in_unit.add(b.filter_key)
        ent["unit_count"] += 1

  catalog = sorted(
    cat_counts.values(),
    key=lambda e: (role_rank.get(e["role"], 9), -e["unit_count"] if e["role"] == "commentary" else e["order"], e["order"]),
  )

  # Collect git statuses across all referenced files and the scanned folder
  git_cache: dict[str, str | None] = {}
  repo_roots: set[str] = set()
  tr = find_git_root(abs_target, git_cache)
  if tr:
    repo_roots.add(tr)
  all_ref_files: set[str] = set()
  for u in units:
    all_ref_files.add(os.path.normpath(u.display_file))
    for b in [u.vp_block, *u.other_blocks]:
      if b is None:
        continue
      all_ref_files.add(os.path.normpath(b.source_file))
      for hf in b.host_files:
        all_ref_files.add(os.path.normpath(hf))
  for rf in all_ref_files:
    rr = find_git_root(rf, git_cache)
    if rr:
      repo_roots.add(rr)

  file_statuses: dict[str, str] = {}
  for rr in sorted(repo_roots):
    smap, _ = get_git_status_map(rr)
    file_statuses.update(smap)

  # Discover dirty git files under scan_dir too
  scope_prefix = abs_target.rstrip(os.sep) + os.sep
  dirty_in_scope = sorted(
    p
    for p, xy in file_statuses.items()
    if xy != "clean" and (p == abs_target or p.startswith(scope_prefix) or p in all_ref_files)
  )

  file_summaries: list[dict[str, Any]] = []
  by_disp: dict[str, list[EditUnit]] = {}
  for u in units:
    by_disp.setdefault(u.display_file, []).append(u)
  for df, du_list in by_disp.items():
    dirty_cnt = 0
    for u in du_list:
      for b in [u.vp_block, *u.other_blocks]:
        if b and file_statuses.get(os.path.normpath(b.source_file), "clean") != "clean":
          dirty_cnt += 1
          break
    file_summaries.append({
      "file_path": df,
      "rel_path": vishvasa_rel_path(df, hugo_base),
      "file_title": du_list[0].file_title,
      "unit_count": len(du_list),
      "dirty_units": dirty_cnt,
      "git_xy": file_statuses.get(os.path.normpath(df), "clean"),
    })

  return {
    "target_path": abs_target,
    "scan_dir": scan_dir,
    "is_file": is_file,
    "hugo_base_dir": hugo_base,
    "units": units,
    "catalog": catalog,
    "default_commentaries": _choose_default_commentaries(catalog),
    "file_summaries": file_summaries,
    "file_statuses": file_statuses,
    "dirty_files": dirty_in_scope,
  }


def _find_matching_detail_block(
  txt: str,
  block: EditableBlock,
) -> details_common.DetailBlock | None:
  leaves = details_common.parse_details(
    txt, skip_js_includes=True, leaves_only=True, require_summary=True
  )
  if 0 <= block.leaf_idx < len(leaves) and leaves[block.leaf_idx].title == block.block_title:
    return leaves[block.leaf_idx]
  all_det = details_common.parse_details(
    txt, skip_js_includes=True, recursive=True, require_summary=True
  )
  if 0 <= block.leaf_idx < len(all_det) and all_det[block.leaf_idx].title == block.block_title:
    return all_det[block.leaf_idx]
  same_title = [b for b in leaves if b.title == block.block_title]
  if not same_title:
    same_title = [b for b in all_det if b.title == block.block_title]
  for cand in same_title:
    if _sha1_text(cand.body_raw.strip("\n")) == block.orig_sha1:
      return cand
  return same_title[0] if len(same_title) == 1 else None


def save_block(
  block: EditableBlock,
  new_body: str,
  *,
  sibling_blocks: Sequence[EditableBlock] = (),
  sync_prefills: bool = True,
  hugo_base_dir: str | None = None,
  scan_dir: str | None = None,
  force: bool = False,
) -> dict[str, Any]:
  """Persist edited block body to its authoritative source file and transitively refresh host prefills."""
  fp = os.path.normpath(block.source_file)
  if not fp or not os.path.isfile(fp):
    raise FileNotFoundError(f"Source file not found: {fp}")

  hbase = hugo_base_dir or infer_hugo_base_dir(fp)
  clean_body = (new_body or "").replace("\r\n", "\n").strip("\n")
  orig_txt = open(fp, encoding="utf-8").read()

  if block.storage_kind == "static_bare":
    fm, cur_body_raw = _strip_frontmatter(orig_txt)
    cur_stripped = cur_body_raw.strip("\n")
    cur_sha = _sha1_text(cur_stripped)
    if not force and cur_sha != block.orig_sha1 and cur_stripped != clean_body:
      raise BlockConflictError(f"{fp} changed on disk since last scan — rescan before saving.")
    if cur_stripped == clean_body:
      return {
        "saved": False,
        "source_file": fp,
        "refreshed_hosts": [],
        "affected_files": [],
        "body": cur_stripped,
        "orig_sha1": cur_sha,
      }
    # Preserve leading newline gap after frontmatter when present
    lead_nl = "\n" if (fm and not fm.endswith("\n\n") and cur_body_raw.startswith("\n")) else ""
    if fm and not fm.endswith("\n"):
      lead_nl = "\n" + lead_nl
    new_txt = f"{fm}{lead_nl}{clean_body}\n" if clean_body else f"{fm}"
  else:
    target_blk = _find_matching_detail_block(orig_txt, block)
    if target_blk is None:
      raise BlockConflictError(
        f"Could not locate <details><summary>{block.block_title}</summary> in {fp} — rescan before saving."
      )
    cur_stripped = target_blk.body_raw.strip("\n")
    cur_sha = _sha1_text(cur_stripped)
    if not force and cur_sha != block.orig_sha1 and cur_stripped != clean_body:
      raise BlockConflictError(f"Block {block.block_title!r} in {fp} changed on disk since last scan.")
    if cur_stripped == clean_body:
      return {
        "saved": False,
        "source_file": fp,
        "refreshed_hosts": [],
        "affected_files": [],
        "body": cur_stripped,
        "orig_sha1": cur_sha,
      }
    m_lead = re.match(r"^\n+", target_blk.body_raw)
    lead_ws = m_lead.group(0) if m_lead else "\n\n"
    inner = f"{lead_ws}{clean_body}\n" if clean_body else "\n"
    new_blk_raw = orig_txt[target_blk.start : target_blk.body_start] + inner + orig_txt[target_blk.close_start : target_blk.end]
    new_txt = orig_txt[: target_blk.start] + new_blk_raw + orig_txt[target_blk.end :]

  if not include_seeker.has_balanced_tags(new_txt):
    raise ValueError(f"Edited block would unbalance <details>/<div> tags in {fp}")
  if details_common.count_details_tags(new_txt, skip_js_includes=False) != details_common.count_details_tags(orig_txt, skip_js_includes=False):
    raise ValueError(f"Edited block changed <details> nesting balance in {fp}")

  with open(fp, "w", encoding="utf-8") as fh:
    fh.write(new_txt)

  new_sha = _sha1_text(clean_body)
  block.body = clean_body
  block.orig_sha1 = new_sha
  for sib in sibling_blocks:
    if sib is block:
      continue
    if (
      os.path.normpath(sib.source_file) == fp
      and sib.storage_kind == block.storage_kind
      and sib.leaf_idx == block.leaf_idx
      and sib.block_title == block.block_title
    ):
      sib.body = clean_body
      sib.orig_sha1 = new_sha

  refreshed_hosts: list[str] = []
  if sync_prefills:
    sync_roots = [
      r
      for r in (scan_dir, os.path.dirname(fp), *(os.path.dirname(h) for h in block.host_files))
      if r and os.path.isdir(r)
    ]
    if ("/static/" in fp or block.host_files) and sync_roots:
      refreshed = include_transformer.surgical_prefill_transitive(
        list(dict.fromkeys(sync_roots)),
        [fp],
        hugo_base_dir=hbase,
        only_if_prefilled=True,
        require_balanced_tags=True,
      )
      refreshed_hosts = sorted(os.path.normpath(r) for r in refreshed)

  affected_files = list(dict.fromkeys([fp, *refreshed_hosts]))
  return {
    "saved": True,
    "source_file": fp,
    "refreshed_hosts": refreshed_hosts,
    "affected_files": affected_files,
    "body": clean_body,
    "orig_sha1": new_sha,
  }
