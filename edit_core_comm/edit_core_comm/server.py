"""FastAPI web GUI and CLI for edit-core-comm."""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import threading
import time
import urllib.parse
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any, Callable, Sequence

import uvicorn
from edit_core_comm import core
from fastapi import FastAPI, HTTPException, Query, Request
from fastapi.responses import HTMLResponse, RedirectResponse, StreamingResponse
from pull_requests_san import local_helpers
from pull_requests_san.assets import load_shared_diff_css
from pydantic import BaseModel

_TEMPLATE_PATH = Path(__file__).with_name("templates") / "edit_core_comm.html"
DEFAULT_PORT = 8774
DEFAULT_LOCAL_DIFF_PORT = 8772


def load_html_template() -> str:
  """Read the editor HTML template with shared diff_san CSS variables/theme injected."""
  raw = _TEMPLATE_PATH.read_text(encoding="utf-8")
  return raw.replace("/* {{SHARED_DIFF_CSS}} */", load_shared_diff_css())


def discover_vishvasa_dirs(vishvasa_root: Path | None = None) -> list[str]:
  """Discover available ``content`` and ``static`` corpus roots under ``~/gitland/vishvAsa``."""
  base = vishvasa_root or (Path.home() / "gitland" / "vishvAsa")
  if not base.is_dir():
    return []
  found: list[str] = []
  for repo in sorted(base.iterdir()):
    if not repo.is_dir() or repo.name.startswith("."):
      continue
    for sub in ("content", "static"):
      cand = repo / sub
      if cand.is_dir():
        found.append(str(cand))
  return found


def suggest_targets(query: str = "", vishvasa_root: Path | None = None, limit: int = 35) -> list[str]:
  """Return matching ``vishvAsa`` corpus roots plus on-disk subdirectory and ``.md`` completions."""
  roots = discover_vishvasa_dirs(vishvasa_root)
  q_raw = (query or "").strip()
  if not q_raw:
    return roots[:limit]

  q_exp = os.path.expanduser(q_raw)
  p = Path(q_exp)
  disk_hits: list[str] = []
  try:
    if p.is_dir():
      children = sorted(p.iterdir(), key=lambda c: (not c.is_dir(), c.name.lower()))
      for c in children:
        if c.name.startswith("."):
          continue
        if c.is_dir() or c.suffix.lower() == ".md":
          disk_hits.append(str(c))
    elif p.parent.is_dir():
      prefix = p.name.lower()
      children = sorted(p.parent.iterdir(), key=lambda c: (not c.is_dir(), c.name.lower()))
      for c in children:
        if c.name.startswith("."):
          continue
        if (c.is_dir() or c.suffix.lower() == ".md") and c.name.lower().startswith(prefix):
          disk_hits.append(str(c))
  except OSError:
    pass

  tokens = [tok for tok in re.split(r"[\s/]+", q_exp.lower()) if tok]
  matching_roots = [r for r in roots if all(tok in r.lower() for tok in tokens)]
  ordered = list(dict.fromkeys([*disk_hits, *matching_roots, *roots]))
  return ordered[:limit]


def _pick_directory_dialog(initial_dir: str | None = None) -> str | None:
  """Open a native folder picker dialog in the foreground using shared local_helpers."""
  return local_helpers.pick_directory_dialog(
    initial_dir,
    title="Select Directory — edit-core-comm",
  )


def is_hyphene_available() -> bool:
  """Return True when local ``doc_curation.sanskrit.hyphenator.hyphene`` (with neural weights if gated) is usable."""
  try:
    from doc_curation.sanskrit.hyphenator import hyphene, is_neural_hyphenator_available
    return callable(hyphene) and bool(is_neural_hyphenator_available())
  except Exception:
    return False


def hyphenate_block_text(body: str, *, clause_newlines: bool = False) -> str:
  """Hyphenate a Markdown block body using local ``doc_curation.sanskrit.hyphenator.hyphene``."""
  try:
    from doc_curation.sanskrit.hyphenator import hyphene, is_neural_hyphenator_available
  except Exception as exc:
    raise RuntimeError(f"Local hyphene is not installed: {exc}") from exc
  if not callable(hyphene) or not is_neural_hyphenator_available():
    raise RuntimeError("Local hyphene ONNX model/runtime is not available")
  return str(hyphene(body, clause_newlines=clause_newlines))


class _LoadRequest(BaseModel):
  target_path: str
  selected_commentaries: list[str] | None = None
  open_browser_if_idle: bool = False


class _SaveBlockRequest(BaseModel):
  block_id: str
  body: str
  sync_prefills: bool = True
  force: bool = False


class _HyphenateBlockRequest(BaseModel):
  block_id: str
  body: str
  clause_newlines: bool = False


class _SaveBatchEntry(BaseModel):
  block_id: str
  body: str


class _SaveBatchRequest(BaseModel):
  edits: list[_SaveBatchEntry]
  sync_prefills: bool = True
  force: bool = False


class _LaunchLocalDiffRequest(BaseModel):
  paths: list[str] = []
  scope: str = "all"
  open_browser: bool = True


class _EditorSession:
  """Thread-safe session holding scanned units, block index, and affected files."""

  def __init__(
    self,
    *,
    initial_target: str | None = None,
    initial_commentaries: Sequence[str] | None = None,
  ) -> None:
    self.lock = threading.RLock()
    self.scan_data: dict[str, Any] | None = None
    self.unit_by_id: dict[str, core.EditUnit] = {}
    self.block_by_id: dict[str, core.EditableBlock] = {}
    self.blocks_by_source: dict[str, list[core.EditableBlock]] = {}
    self.session_edited: dict[str, dict[str, bool]] = {}  # abs_path -> {"edited": bool, "synced": bool}
    self.selected_commentaries_override: list[str] | None = (
      [c for c in initial_commentaries if c] if initial_commentaries else None
    )
    self.scan_version = 0
    self.active_sse_clients = 0
    self.bound_url = ""
    self.shutdown_event = threading.Event()
    if initial_target and os.path.exists(os.path.expanduser(initial_target)):
      self.load_target(initial_target, clear_session=False)

  def load_target(
    self,
    target_path: str,
    *,
    selected_commentaries: Sequence[str] | None = None,
    clear_session: bool = False,
  ) -> dict[str, Any]:
    data = core.scan_target(target_path)
    with self.lock:
      self.scan_data = data
      self.unit_by_id = {u.unit_id: u for u in data["units"]}
      self.block_by_id = {}
      self.blocks_by_source = {}
      for u in data["units"]:
        for b in [u.vp_block, *u.other_blocks]:
          if b is None:
            continue
          self.block_by_id[b.block_id] = b
          self.blocks_by_source.setdefault(os.path.normpath(b.source_file), []).append(b)
      if clear_session:
        self.session_edited.clear()
        self.selected_commentaries_override = None
      if selected_commentaries is not None:
        self.selected_commentaries_override = [c for c in selected_commentaries if c]
      self.scan_version += 1
      return data

  def refresh_git_statuses(self, extra_files: Sequence[str] = ()) -> None:
    with self.lock:
      if self.scan_data is None:
        return
      git_cache: dict[str, str | None] = {}
      roots: set[str] = set()
      candidates = [
        self.scan_data["target_path"],
        *(b.source_file for b in self.block_by_id.values()),
        *(hf for b in self.block_by_id.values() for hf in b.host_files),
        *self.session_edited.keys(),
        *extra_files,
      ]
      for cand in candidates:
        if os.path.exists(cand):
          rr = core.find_git_root(cand, git_cache)
          if rr:
            roots.add(rr)
      statuses: dict[str, str] = {}
      for rr in sorted(roots):
        smap, _ = core.get_git_status_map(rr)
        statuses.update(smap)
      self.scan_data["file_statuses"] = statuses
      abs_t = self.scan_data["target_path"]
      prefix = abs_t.rstrip(os.sep) + os.sep
      ref_set = {
        *(os.path.normpath(b.source_file) for b in self.block_by_id.values()),
        *(os.path.normpath(hf) for b in self.block_by_id.values() for hf in b.host_files),
      }
      self.scan_data["dirty_files"] = sorted(
        p for p, xy in statuses.items() if xy != "clean" and (p == abs_t or p.startswith(prefix) or p in ref_set)
      )
      for fs in self.scan_data["file_summaries"]:
        fp = os.path.normpath(fs["file_path"])
        fs["git_xy"] = statuses.get(fp, "clean")

  def affected_file_entries(self) -> list[dict[str, Any]]:
    with self.lock:
      if self.scan_data is None:
        return []
      statuses: dict[str, str] = self.scan_data.get("file_statuses") or {}
      hbase = self.scan_data.get("hugo_base_dir") or core.DEFAULT_HUGO_BASE_DIR
      ordered_paths = list(
        dict.fromkeys([
          *sorted(self.session_edited.keys()),
          *(self.scan_data.get("dirty_files") or ()),
        ])
      )
      entries: list[dict[str, Any]] = []
      git_cache: dict[str, str | None] = {}
      for raw_p in ordered_paths:
        np = os.path.normpath(raw_p)
        sess = self.session_edited.get(np, {})
        xy = statuses.get(np, "clean")
        if not sess and xy == "clean":
          continue
        rr = core.find_git_root(np, git_cache) if os.path.exists(np) else None
        q_path = urllib.parse.quote(np, safe="")
        entries.append({
          "file_path": np,
          "rel_path": core.vishvasa_rel_path(np, hbase),
          "git_xy": xy,
          "edited_in_session": bool(sess.get("edited")),
          "synced_in_session": bool(sess.get("synced")),
          "repo_root": rr,
          "local_diff_url": f"/api/open_local_diff?path={q_path}",
        })
      return entries


def _resolve_local_diff_paths(store: _EditorSession, paths: Sequence[str], scope: str) -> list[str]:
  cleaned = [os.path.normpath(os.path.abspath(os.path.expanduser(p))) for p in paths if str(p).strip()]
  if cleaned:
    return list(dict.fromkeys(cleaned))
  with store.lock:
    if scope == "session":
      return sorted(store.session_edited.keys())
    entries = store.affected_file_entries()
    if entries:
      return [e["file_path"] for e in entries]
    if store.scan_data:
      return [store.scan_data["target_path"]]
  return []


def ensure_local_diff_running(
  paths: Sequence[str],
  *,
  open_browser: bool = False,
  default_port: int = DEFAULT_LOCAL_DIFF_PORT,
  popen_fn: Callable[..., Any] | None = None,
  focus_browser_fn: Callable[[str], None] | None = None,
) -> str:
  """Reuse or spawn ``local-diff-san --head`` loaded with ``paths`` in a dedicated browser window."""
  clean_paths = [os.path.normpath(p) for p in paths if str(p).strip()]
  existing = local_helpers.probe_running_server("local-diff-san", default_port=default_port, meta_path="/api/meta")
  if existing:
    base_url = str(existing["url"]).rstrip("/") + "/"
    if clean_paths:
      mode = "git_dir" if (len(clean_paths) == 1 and os.path.isdir(clean_paths[0])) else "git_head"
      payload = {
        "mode": mode,
        "paths": clean_paths,
        "rev": "HEAD",
        "open_browser_if_idle": False,
        "explicit": True,
      }
      local_helpers.post_json(base_url.rstrip("/") + "/api/compare", payload, timeout=15.0)
    if open_browser:
      launcher = focus_browser_fn or (lambda u: local_helpers.focus_or_launch_browser(u, title_substring="local-diff-san"))
      threading.Thread(target=launcher, args=(base_url,), daemon=True).start()
    return base_url

  cmd = [sys.executable, "-m", "local_diff_san", "--head"]
  if not open_browser:
    cmd.append("--no-browser")
  cmd.extend(["--port", str(default_port), *clean_paths])
  (popen_fn or subprocess.Popen)(
    cmd,
    start_new_session=True,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
  )
  deadline = time.monotonic() + 8.0
  while time.monotonic() < deadline:
    probed = local_helpers.probe_running_server("local-diff-san", default_port=default_port, meta_path="/api/meta")
    if probed:
      return str(probed["url"]).rstrip("/") + "/"
    time.sleep(0.15)
  raise RuntimeError("Timed out waiting for local-diff-san server to start")


def create_app(
  *,
  initial_target: str | None = None,
  initial_commentaries: Sequence[str] | None = None,
  local_diff_launcher: Callable[..., str] | None = None,
) -> FastAPI:
  """Create the FastAPI application for edit-core-comm."""
  store = _EditorSession(
    initial_target=initial_target,
    initial_commentaries=initial_commentaries,
  )
  ld_launcher = local_diff_launcher or ensure_local_diff_running

  @asynccontextmanager
  async def _lifespan(_app: FastAPI):
    try:
      yield
    finally:
      store.shutdown_event.set()

  app = FastAPI(title="edit-core-comm — Vishvasa Core & Commentary Editor", lifespan=_lifespan)
  app.state.store = store

  @app.get("/", response_class=HTMLResponse)
  def index() -> HTMLResponse:
    return HTMLResponse(load_html_template())

  @app.get("/api/meta")
  def api_meta() -> dict[str, Any]:
    with store.lock:
      target_p = store.scan_data["target_path"] if store.scan_data else (initial_target or "")
      scan_d = store.scan_data["scan_dir"] if store.scan_data else ""
      defaults = store.scan_data["default_commentaries"] if store.scan_data else []
      sel = store.selected_commentaries_override if store.selected_commentaries_override is not None else defaults
      return {
        "app": "edit-core-comm",
        "supports_paths": True,
        "target_path": target_p,
        "scan_dir": scan_d,
        "scan_version": store.scan_version,
        "has_active_ui": store.active_sse_clients > 0,
        "has_comm_override": store.selected_commentaries_override is not None,
        "selected_commentaries": sel,
        "has_hyphene": is_hyphene_available(),
      }

  @app.get("/api/events")
  async def api_events(request: Request) -> StreamingResponse:
    def _inc() -> None:
      with store.lock:
        store.active_sse_clients += 1

    def _dec() -> None:
      with store.lock:
        store.active_sse_clients = max(0, store.active_sse_clients - 1)

    return StreamingResponse(
      local_helpers.iter_version_sse_events(
        request,
        get_version=lambda: store.scan_version,
        shutdown_event=store.shutdown_event,
        on_connect=_inc,
        on_disconnect=_dec,
        event_field="version",
      ),
      media_type="text/event-stream",
      headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no"},
    )

  @app.get("/api/presets")
  def api_presets() -> dict[str, Any]:
    with store.lock:
      return {
        "presets": discover_vishvasa_dirs(),
        "target_path": store.scan_data["target_path"] if store.scan_data else (initial_target or ""),
      }

  @app.get("/api/suggest_dirs")
  def api_suggest_dirs(q: str = Query("")) -> dict[str, Any]:
    return {"suggestions": suggest_targets(q)}

  @app.post("/api/browse")
  def api_browse() -> dict[str, Any]:
    with store.lock:
      cur = store.scan_data["scan_dir"] if store.scan_data else initial_target
    return {"target_path": _pick_directory_dialog(cur)}

  @app.post("/api/load")
  def api_load(req: _LoadRequest) -> dict[str, Any]:
    try:
      data = store.load_target(
        req.target_path,
        selected_commentaries=req.selected_commentaries,
        clear_session=True,
      )
    except FileNotFoundError as exc:
      raise HTTPException(status_code=404, detail=str(exc)) from exc
    with store.lock:
      should_open = bool(req.open_browser_if_idle and store.active_sse_clients <= 0 and store.bound_url)
      open_url = store.bound_url
      version = store.scan_version
    if should_open and open_url:
      threading.Thread(target=local_helpers.launch_browser, args=(open_url,), daemon=True).start()
    return {
      "ok": True,
      "target_path": data["target_path"],
      "total_units": len(data["units"]),
      "scan_version": version,
    }

  @app.post("/api/rescan")
  def api_rescan() -> dict[str, Any]:
    with store.lock:
      cur_t = store.scan_data["target_path"] if store.scan_data else (initial_target or "")
    if not cur_t:
      raise HTTPException(status_code=400, detail="No folder or file loaded")
    try:
      data = store.load_target(cur_t, clear_session=False)
    except FileNotFoundError as exc:
      raise HTTPException(status_code=404, detail=str(exc)) from exc
    return {"ok": True, "target_path": data["target_path"], "total_units": len(data["units"]), "scan_version": store.scan_version}

  @app.post("/api/refresh_git")
  def api_refresh_git() -> dict[str, Any]:
    store.refresh_git_statuses()
    return {"ok": True, "affected_files": store.affected_file_entries()}

  @app.get("/api/workspace")
  def api_workspace(
    comm: list[str] = Query(default=[]),
    file_filter: str = Query(""),
    search: str = Query(""),
    only_with_comm: bool = Query(False),
    only_dirty: bool = Query(False),
    page: int = Query(1, ge=1),
    page_size: int = Query(25, ge=0, le=500),
  ) -> dict[str, Any]:
    with store.lock:
      if store.scan_data is None:
        return {
          "target_path": "",
          "scan_dir": "",
          "is_file": False,
          "hugo_base_dir": core.DEFAULT_HUGO_BASE_DIR,
          "catalog": [],
          "selected_commentaries": [],
          "file_summaries": [],
          "affected_files": [],
          "total_units": 0,
          "filtered_total": 0,
          "page": 1,
          "page_size": page_size,
          "total_pages": 1,
          "units": [],
          "scan_version": store.scan_version,
          "has_hyphene": is_hyphene_available(),
        }

      data = store.scan_data
      catalog = data["catalog"]
      valid_keys = {c["key"] for c in catalog}

      if comm == ["__none__"]:
        selected: list[str] = []
      elif comm:
        selected = list(dict.fromkeys(c for c in comm if c in valid_keys))
        if not selected and catalog:
          selected = list(data["default_commentaries"])
      elif store.selected_commentaries_override is not None:
        selected = list(dict.fromkeys(c for c in store.selected_commentaries_override if c in valid_keys))
        if not selected and catalog:
          selected = list(data["default_commentaries"])
      else:
        selected = list(data["default_commentaries"])

      sel_set = set(selected)
      sel_rank = {k: i for i, k in enumerate(selected)}
      q = (search or "").strip().lower()
      f_filt = os.path.normpath(file_filter) if file_filter.strip() else ""
      statuses: dict[str, str] = data.get("file_statuses") or {}
      hbase = data["hugo_base_dir"]

      matched_units: list[core.EditUnit] = []
      for u in data["units"]:
        if f_filt and os.path.normpath(u.display_file) != f_filt:
          continue
        comm_blocks = sorted(
          (b for b in u.other_blocks if b.filter_key in sel_set),
          key=lambda b: sel_rank.get(b.filter_key, len(selected)),
        )
        if only_with_comm and sel_set and not comm_blocks:
          continue
        if only_dirty:
          unit_blocks = [b for b in [u.vp_block, *comm_blocks] if b is not None]
          if not any(
            statuses.get(os.path.normpath(b.source_file), "clean") != "clean"
            or os.path.normpath(b.source_file) in store.session_edited
            for b in unit_blocks
          ):
            continue
        if q:
          hay_parts = [u.section_heading, u.file_title, u.display_file]
          if u.vp_block:
            hay_parts.append(u.vp_block.body)
          for b in comm_blocks:
            hay_parts.extend((b.filter_key, b.block_title, b.body))
          if q not in "\n".join(hay_parts).lower():
            continue
        matched_units.append(u)

      filtered_total = len(matched_units)
      eff_ps = filtered_total if (page_size == 0) else page_size
      total_pages = max(1, (filtered_total + eff_ps - 1) // eff_ps) if eff_ps > 0 else 1
      cur_page = min(page, total_pages)
      if page_size == 0:
        page_slice = matched_units
      else:
        start = (cur_page - 1) * page_size
        page_slice = matched_units[start : start + page_size]

      serialized_units: list[dict[str, Any]] = []
      for u in page_slice:
        ud = {
          "unit_id": u.unit_id,
          "display_file": u.display_file,
          "display_rel": core.vishvasa_rel_path(u.display_file, hbase),
          "file_title": u.file_title,
          "section_heading": u.section_heading,
          "unit_idx": u.unit_idx,
          "vp_block": (
            u.vp_block.to_dict(file_statuses=statuses, hugo_base_dir=hbase)
            if u.vp_block
            else None
          ),
          "selected_blocks": [
            b.to_dict(file_statuses=statuses, hugo_base_dir=hbase)
            for b in sorted(
              (blk for blk in u.other_blocks if blk.filter_key in sel_set),
              key=lambda blk: sel_rank.get(blk.filter_key, len(selected)),
            )
          ],
          "available_keys": list(dict.fromkeys(b.filter_key for b in u.other_blocks)),
        }
        serialized_units.append(ud)

      affected = store.affected_file_entries()
      return {
        "target_path": data["target_path"],
        "scan_dir": data["scan_dir"],
        "is_file": data["is_file"],
        "hugo_base_dir": hbase,
        "catalog": catalog,
        "selected_commentaries": selected,
        "file_summaries": data["file_summaries"],
        "affected_files": affected,
        "all_affected_local_diff_url": "/api/open_local_diff?scope=all",
        "session_local_diff_url": "/api/open_local_diff?scope=session",
        "total_units": len(data["units"]),
        "filtered_total": filtered_total,
        "page": cur_page,
        "page_size": page_size,
        "total_pages": total_pages,
        "units": serialized_units,
        "scan_version": store.scan_version,
        "has_hyphene": is_hyphene_available(),
      }

  def _apply_save_one(blk: core.EditableBlock, body: str, *, sync_prefills: bool, force: bool) -> dict[str, Any]:
    assert store.scan_data is not None
    src_norm = os.path.normpath(blk.source_file)
    siblings = store.blocks_by_source.get(src_norm, ())
    res = core.save_block(
      blk,
      body,
      sibling_blocks=siblings,
      sync_prefills=sync_prefills,
      hugo_base_dir=store.scan_data["hugo_base_dir"],
      scan_dir=store.scan_data["scan_dir"],
      force=force,
    )
    if res["saved"]:
      s_ent = store.session_edited.setdefault(res["source_file"], {"edited": False, "synced": False})
      s_ent["edited"] = True
      for rh in res["refreshed_hosts"]:
        h_ent = store.session_edited.setdefault(rh, {"edited": False, "synced": False})
        h_ent["synced"] = True
    return res

  @app.post("/api/save_block")
  def api_save_block(req: _SaveBlockRequest) -> dict[str, Any]:
    with store.lock:
      if store.scan_data is None:
        raise HTTPException(status_code=400, detail="No folder or file loaded")
      blk = store.block_by_id.get(req.block_id)
      if blk is None:
        raise HTTPException(status_code=404, detail=f"Unknown block_id: {req.block_id}")
      try:
        res = _apply_save_one(blk, req.body, sync_prefills=req.sync_prefills, force=req.force)
      except core.BlockConflictError as exc:
        raise HTTPException(status_code=409, detail=str(exc)) from exc
      except FileNotFoundError as exc:
        raise HTTPException(status_code=404, detail=str(exc)) from exc
      except ValueError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc
      if res["saved"]:
        store.refresh_git_statuses(res["affected_files"])
      affected_paths = res["affected_files"]
      q_args = "&".join(f"path={urllib.parse.quote(p, safe='')}" for p in affected_paths)
      return {
        "ok": True,
        "block_id": req.block_id,
        **res,
        "local_diff_url": f"/api/open_local_diff?{q_args}" if q_args else "",
        "affected_files_panel": store.affected_file_entries(),
      }

  @app.post("/api/save_blocks")
  def api_save_blocks(req: _SaveBatchRequest) -> dict[str, Any]:
    if not req.edits:
      return {"ok": True, "results": [], "affected_files": [], "affected_files_panel": store.affected_file_entries()}
    with store.lock:
      if store.scan_data is None:
        raise HTTPException(status_code=400, detail="No folder or file loaded")
      results: list[dict[str, Any]] = []
      all_affected: list[str] = []
      for ent in req.edits:
        blk = store.block_by_id.get(ent.block_id)
        if blk is None:
          raise HTTPException(status_code=404, detail=f"Unknown block_id: {ent.block_id}")
        try:
          res = _apply_save_one(blk, ent.body, sync_prefills=req.sync_prefills, force=req.force)
        except core.BlockConflictError as exc:
          raise HTTPException(status_code=409, detail=str(exc)) from exc
        except FileNotFoundError as exc:
          raise HTTPException(status_code=404, detail=str(exc)) from exc
        except ValueError as exc:
          raise HTTPException(status_code=400, detail=str(exc)) from exc
        results.append({"block_id": ent.block_id, **res})
        for af in res["affected_files"]:
          if af not in all_affected:
            all_affected.append(af)
      if all_affected:
        store.refresh_git_statuses(all_affected)
      q_args = "&".join(f"path={urllib.parse.quote(p, safe='')}" for p in all_affected)
      return {
        "ok": True,
        "results": results,
        "affected_files": all_affected,
        "local_diff_url": f"/api/open_local_diff?{q_args}" if q_args else "",
        "affected_files_panel": store.affected_file_entries(),
      }

  @app.post("/api/hyphenate_block")
  def api_hyphenate_block(req: _HyphenateBlockRequest) -> dict[str, Any]:
    with store.lock:
      if store.scan_data is None:
        raise HTTPException(status_code=400, detail="No folder or file loaded")
      if req.block_id not in store.block_by_id:
        raise HTTPException(status_code=404, detail=f"Unknown block_id: {req.block_id}")
    try:
      hyphenated = hyphenate_block_text(req.body, clause_newlines=req.clause_newlines)
    except RuntimeError as exc:
      raise HTTPException(status_code=501, detail=str(exc)) from exc
    return {
      "ok": True,
      "block_id": req.block_id,
      "body": hyphenated,
      "changed": hyphenated != req.body,
    }

  @app.get("/api/open_local_diff")
  def api_open_local_diff(
    path: list[str] = Query(default=[]),
    scope: str = Query("all"),
  ) -> RedirectResponse:
    resolved_paths = _resolve_local_diff_paths(store, path, scope)
    if not resolved_paths:
      raise HTTPException(status_code=400, detail="No affected files available to diff.")
    try:
      url = ld_launcher(resolved_paths, open_browser=False)
    except Exception as exc:
      raise HTTPException(status_code=500, detail=f"Could not launch local-diff-san: {exc}") from exc
    return RedirectResponse(url=url, status_code=302)

  @app.post("/api/launch_local_diff")
  def api_launch_local_diff(req: _LaunchLocalDiffRequest) -> dict[str, Any]:
    resolved_paths = _resolve_local_diff_paths(store, req.paths, req.scope)
    if not resolved_paths:
      raise HTTPException(status_code=400, detail="No affected files available to diff.")
    try:
      url = ld_launcher(resolved_paths, open_browser=bool(req.open_browser))
    except Exception as exc:
      raise HTTPException(status_code=500, detail=f"Could not launch local-diff-san: {exc}") from exc
    return {"ok": True, "url": url, "paths": resolved_paths}

  @app.post("/api/open_in_idea")
  def api_open_in_idea(req: local_helpers.OpenPathIdeaRequest) -> dict[str, Any]:
    try:
      return local_helpers.open_path_in_intellij(req.path, line=req.line)
    except FileNotFoundError as exc:
      raise HTTPException(status_code=404, detail=str(exc)) from exc
    except Exception as exc:
      raise HTTPException(status_code=500, detail=str(exc)) from exc

  @app.post("/api/open_in_vscode")
  def api_open_in_vscode(req: local_helpers.OpenPathIdeaRequest) -> dict[str, Any]:
    try:
      return local_helpers.open_path_in_vscode(req.path, line=req.line)
    except FileNotFoundError as exc:
      raise HTTPException(status_code=404, detail=str(exc)) from exc
    except Exception as exc:
      raise HTTPException(status_code=500, detail=str(exc)) from exc

  @app.post("/api/open_in_goldendict")
  def api_open_in_goldendict(req: local_helpers.OpenGoldenDictRequest) -> dict[str, Any]:
    try:
      return local_helpers.open_in_goldendict(req.word)
    except ValueError as exc:
      raise HTTPException(status_code=400, detail=str(exc)) from exc
    except Exception as exc:
      raise HTTPException(status_code=500, detail=str(exc)) from exc

  return app


def main(argv: Sequence[str] | None = None) -> int:
  p = argparse.ArgumentParser(
    description="Launch edit-core-comm — focused editor for विश्वास-प्रस्तुतिः and selected commentary.",
  )
  p.add_argument("target", nargs="?", default=None, help="Optional folder or Markdown file to load.")
  p.add_argument("--dir", dest="dir_flag", default=None, help="Initial folder or Markdown file to load.")
  p.add_argument(
    "-c",
    "--comm",
    action="append",
    default=[],
    help="Commentary filter key to preselect (can be passed repeatedly).",
  )
  p.add_argument("--port", type=int, default=DEFAULT_PORT, help=f"Port on 127.0.0.1 (default: {DEFAULT_PORT}).")
  p.add_argument("--no-browser", action="store_true", help="Do not auto-open browser window.")
  p.add_argument("--restart", action="store_true", help="Stop any running edit-core-comm server and start fresh.")
  args = p.parse_args(argv)

  raw_target = args.dir_flag or args.target
  abs_target = os.path.abspath(os.path.expanduser(raw_target)) if raw_target else None
  if abs_target and not os.path.exists(abs_target):
    print(f"Path not found: {abs_target}", file=sys.stderr)
    return 2

  selected_comms = [c for c in (args.comm or []) if c] or None

  if not args.restart:
    existing = local_helpers.probe_running_server("edit-core-comm", default_port=args.port, meta_path="/api/meta")
    if existing:
      url = str(existing["url"])
      meta = existing.get("meta") if isinstance(existing.get("meta"), dict) else {}
      if abs_target:
        try:
          local_helpers.post_json(
            url.rstrip("/") + "/api/load",
            {
              "target_path": abs_target,
              "selected_commentaries": selected_comms,
              "open_browser_if_idle": (not args.no_browser),
            },
            timeout=60.0,
          )
          print(f"Loaded {abs_target} in running edit-core-comm server at {url}", flush=True)
          return 0
        except Exception as exc:
          print(f"Existing edit-core-comm server at {url} failed to load ({exc}); starting a new server.", file=sys.stderr)
      else:
        print(f"edit-core-comm already running at {url}", flush=True)
        if not args.no_browser and not meta.get("has_active_ui"):
          local_helpers.launch_browser(url)
        return 0

  app = create_app(initial_target=abs_target, initial_commentaries=selected_comms)
  local_helpers.kill_other_server_instances(
    entry_names=("edit-core-comm", "edit_core_comm"),
    module_names=("edit_core_comm", "edit_core_comm.__main__", "edit_core_comm.server"),
    script_suffixes=("edit_core_comm/__main__.py", "edit_core_comm/server.py"),
    label="edit-core-comm",
  )
  port = local_helpers.find_free_port(args.port)
  url = f"http://127.0.0.1:{port}/"
  app.state.store.bound_url = url
  local_helpers.register_running_server("edit-core-comm", pid=os.getpid(), port=port, url=url)
  print(f"edit-core-comm running at {url}", flush=True)
  if not args.no_browser:
    threading.Thread(target=local_helpers.launch_browser, args=(url,), daemon=True).start()
  try:
    uvicorn.run(app, host="127.0.0.1", port=port, log_level="warning")
  finally:
    local_helpers.unregister_running_server("edit-core-comm", pid=os.getpid())
  return 0
