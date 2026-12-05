"""Shared local desktop integration and server helpers for Sanskrit diff tools."""

from __future__ import annotations

import asyncio
import atexit
import json
import logging
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, AsyncIterator, Callable, Sequence
import urllib.error
from urllib.parse import urlparse
import urllib.request
import webbrowser

from pydantic import BaseModel

from pull_requests_san.auth import DEFAULT_OWNER


logger = logging.getLogger(__name__)

LOCAL_PULL_DELAY_SECONDS = 60.0
LOCAL_PULL_TIMEOUT_SECONDS = 120.0


_ACCENT_STRIP_RE = re.compile(r"[\u0951-\u0954\u1cd0-\u1cff\u0300-\u036f]")


class OpenGoldenDictRequest(BaseModel):
  word: str


class OpenPathIdeaRequest(BaseModel):
  path: str
  line: int | None = None


def resolve_idea_binary() -> str | None:
  """Locate an executable IntelliJ IDEA CLI launcher on the local machine."""
  candidates: list[Path] = []
  which_idea = shutil.which("idea")
  if which_idea:
    candidates.append(Path(which_idea))
  candidates.append(Path.home() / ".local/share/JetBrains/Toolbox/apps/intellij-idea/bin/idea")
  scripts_dir = Path.home() / ".local/share/JetBrains/Toolbox/scripts"
  if scripts_dir.is_dir():
    candidates.extend(sorted(p for p in scripts_dir.glob("idea*") if p.is_file()))
  for fallback in ("idea.sh", "jetbrains-idea"):
    w = shutil.which(fallback)
    if w:
      candidates.append(Path(w))
  for cand in candidates:
    try:
      resolved = cand.resolve(strict=True)
    except OSError:
      continue
    if resolved.is_file() and os.access(resolved, os.X_OK):
      return str(cand if os.access(cand, os.X_OK) else resolved)
  return None


def open_path_in_intellij(
  target_path: str | Path,
  *,
  line: int | None = None,
  idea_resolver: Callable[[], str | None] | None = None,
  popen_fn: Callable[..., Any] | None = None,
) -> dict[str, Any]:
  """Open an existing file on disk in IntelliJ IDEA at an optional 1-based line number."""
  target = Path(target_path).expanduser().resolve()
  if not target.is_file():
    raise FileNotFoundError(f"Local file not found: {target}")
  idea_bin = (idea_resolver or resolve_idea_binary)()
  if not idea_bin:
    raise RuntimeError("IntelliJ IDEA CLI binary ('idea') not found")
  cmd = [idea_bin]
  if line is not None and line >= 1:
    cmd.extend(["--line", str(line)])
  cmd.append(str(target))
  (popen_fn or subprocess.Popen)(cmd, start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
  return {"ok": True, "file_path": str(target), "line": line, "command": cmd}


def resolve_vscode_binary() -> str | None:
  """Locate an executable VS Code CLI launcher on the local machine."""
  candidates: list[Path] = []
  for name in ("code", "code-insiders", "codium"):
    w = shutil.which(name)
    if w:
      candidates.append(Path(w))
  for p_str in ("/usr/bin/code", "/usr/local/bin/code", "/snap/bin/code"):
    candidates.append(Path(p_str))
  candidates.append(Path.home() / ".local/bin/code")
  for cand in candidates:
    try:
      resolved = cand.resolve(strict=True)
    except OSError:
      continue
    if resolved.is_file() and os.access(resolved, os.X_OK):
      return str(cand if os.access(cand, os.X_OK) else resolved)
  return None


def open_path_in_vscode(
  target_path: str | Path,
  *,
  line: int | None = None,
  code_resolver: Callable[[], str | None] | None = None,
  popen_fn: Callable[..., Any] | None = None,
) -> dict[str, Any]:
  """Open an existing file on disk in VS Code at an optional 1-based line number."""
  target = Path(target_path).expanduser().resolve()
  if not target.is_file():
    raise FileNotFoundError(f"Local file not found: {target}")
  code_bin = (code_resolver or resolve_vscode_binary)()
  if not code_bin:
    raise RuntimeError("VS Code CLI binary ('code') not found")
  cmd = [code_bin]
  if line is not None and line >= 1:
    cmd.extend(["--goto", f"{target}:{line}"])
  else:
    cmd.append(str(target))
  (popen_fn or subprocess.Popen)(cmd, start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
  return {"ok": True, "file_path": str(target), "line": line, "command": cmd}


def open_local_file_in_intellij(
  local_org_dir: str | Path,
  repo: str,
  rel_path: str,
  *,
  line: int | None = None,
  idea_resolver: Callable[[], str | None] | None = None,
  popen_fn: Callable[..., Any] | None = None,
) -> dict[str, Any]:
  """Open a locally checked-out file under ``local_org_dir/repo/rel_path`` in IntelliJ IDEA."""
  if not repo or "/" in repo or "\\" in repo or repo in (".", ".."):
    raise ValueError("Invalid repository name")
  if not rel_path or Path(rel_path).is_absolute():
    raise ValueError("Invalid relative file path")
  org_root = Path(local_org_dir).expanduser().resolve()
  repo_root = (org_root / repo).resolve()
  if not repo_root.is_relative_to(org_root):
    raise ValueError("Invalid repository path outside org directory")
  target = (repo_root / rel_path).resolve()
  if not target.is_relative_to(repo_root):
    raise ValueError("Invalid local path outside repository directory")
  return open_path_in_intellij(
    target,
    line=line,
    idea_resolver=idea_resolver,
    popen_fn=popen_fn,
  )


def resolve_goldendict_binary() -> str | None:
  """Locate an executable GoldenDict binary on PATH."""
  for name in ("goldendict", "goldendict-ng"):
    path = shutil.which(name)
    if path:
      return path
  return None


def open_in_goldendict(
  word: str,
  *,
  gd_resolver: Callable[[], str | None] | None = None,
  popen_fn: Callable[..., Any] | None = None,
) -> dict[str, Any]:
  """Look up unaccented ``word`` in GoldenDict."""
  query = _ACCENT_STRIP_RE.sub("", (word or "")).strip()
  if not query:
    raise ValueError("Empty lookup word")
  gd_bin = (gd_resolver or resolve_goldendict_binary)()
  if not gd_bin:
    raise RuntimeError("GoldenDict CLI binary ('goldendict') not found")
  cmd = [gd_bin, query]
  (popen_fn or subprocess.Popen)(cmd, start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
  return {"ok": True, "word": query, "command": cmd}


def open_url_in_browser(
  url: str,
  *,
  open_tab_fn: Callable[[str], bool] | None = None,
) -> dict[str, Any]:
  """Open a validated https://github.com/ URL in the user's main web browser."""
  cleaned = (url or "").strip()
  parsed = urlparse(cleaned)
  if parsed.scheme != "https" or parsed.netloc.lower() != "github.com" or parsed.username or parsed.password:
    raise ValueError(f"Only https://github.com/ URLs are allowed, got {url!r}")
  opened = (open_tab_fn or webbrowser.open_new_tab)(cleaned)
  return {"ok": bool(opened), "url": cleaned}


def find_free_port(preferred: int = 8770) -> int:
  """Return ``preferred`` if bindable on localhost, otherwise the next available port."""
  for port in [preferred, *range(preferred + 1, preferred + 30), 0]:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
      if sys.platform != "win32":
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
      try:
        s.bind(("127.0.0.1", port))
        return s.getsockname()[1]
      except OSError:
        continue
  return preferred


def _active_x11_window_id() -> str | None:
  if not os.environ.get("DISPLAY"):
    return None
  xdotool = shutil.which("xdotool")
  if not xdotool:
    return None
  try:
    out = subprocess.check_output([xdotool, "getactivewindow"], stderr=subprocess.DEVNULL, text=True, timeout=1.0).strip()
    return out if out.isdigit() else None
  except Exception:
    return None


def _raise_window_by_pid_or_title(*, pid: int | None = None, title: str = "", timeout_seconds: float = 2.0) -> None:
  if not (os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY")):
    return
  xdotool = shutil.which("xdotool")
  wmctrl = shutil.which("wmctrl")
  if not (xdotool or wmctrl):
    return
  deadline = time.monotonic() + max(0.1, timeout_seconds)
  while time.monotonic() < deadline:
    activated = False
    if xdotool and pid:
      try:
        wids = subprocess.check_output(
          [xdotool, "search", "--onlyvisible", "--pid", str(pid)],
          stderr=subprocess.DEVNULL,
          text=True,
          timeout=1.0,
        ).split()
        for wid in wids:
          if wid.isdigit():
            subprocess.run([xdotool, "windowactivate", wid], stderr=subprocess.DEVNULL, stdout=subprocess.DEVNULL, check=False, timeout=1.0)
            subprocess.run([xdotool, "windowraise", wid], stderr=subprocess.DEVNULL, stdout=subprocess.DEVNULL, check=False, timeout=1.0)
            activated = True
      except Exception:
        pass
    if not activated and wmctrl and title:
      try:
        res = subprocess.run([wmctrl, "-F", "-a", title], stderr=subprocess.DEVNULL, stdout=subprocess.DEVNULL, check=False, timeout=1.0)
        if res.returncode == 0:
          activated = True
      except Exception:
        pass
    if activated:
      return
    time.sleep(0.08)


def pick_directory_dialog(
  initial_dir: str | None = None,
  *,
  title: str = "Select Directory",
  fallback_dir: str | None = None,
) -> str | None:
  """Open a native folder picker dialog brought cleanly to the foreground when possible."""
  start = initial_dir if (initial_dir and os.path.isdir(initial_dir)) else (fallback_dir or str(Path.home() / "gitland" / "vishvAsa"))
  if not os.path.isdir(start):
    start = str(Path.home())

  zenity = shutil.which("zenity")
  if zenity:
    cmd = [zenity, "--file-selection", "--directory", f"--title={title}", "--modal", f"--filename={start.rstrip('/')}/"]
    active_wid = _active_x11_window_id()
    if active_wid:
      cmd.append(f"--attach={active_wid}")
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    threading.Thread(
      target=_raise_window_by_pid_or_title,
      kwargs={"pid": proc.pid, "title": title, "timeout_seconds": 2.0},
      daemon=True,
    ).start()
    stdout, _ = proc.communicate()
    if proc.returncode == 0 and stdout and stdout.strip():
      return stdout.strip()
    return None

  kdialog = shutil.which("kdialog")
  if kdialog:
    cmd = [kdialog, "--getexistingdirectory", start, "--title", title]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    threading.Thread(
      target=_raise_window_by_pid_or_title,
      kwargs={"pid": proc.pid, "title": title, "timeout_seconds": 2.0},
      daemon=True,
    ).start()
    stdout, _ = proc.communicate()
    if proc.returncode == 0 and stdout and stdout.strip():
      return stdout.strip()
  return None


def resolve_local_git_repo(
  local_org_dir: str | Path | None,
  owner: str,
  repo: str,
) -> Path | None:
  """Return the local Git checkout for ``owner/repo`` under ``local_org_dir`` if present."""
  if not local_org_dir:
    return None
  try:
    root = Path(local_org_dir).expanduser().resolve()
  except OSError:
    return None
  if not root.is_dir():
    return None
  if owner.lower() not in (root.name.lower(), DEFAULT_OWNER.lower()):
    return None
  cleaned_repo = (repo or "").strip()
  if not cleaned_repo or "/" in cleaned_repo or "\\" in cleaned_repo or cleaned_repo in (".", ".."):
    return None
  try:
    repo_root = (root / cleaned_repo).resolve()
  except OSError:
    return None
  if not repo_root.is_relative_to(root) or not repo_root.is_dir():
    return None
  if not (repo_root / ".git").exists():
    return None
  return repo_root


def pull_local_git_repo(
  local_org_dir: str | Path | None,
  owner: str,
  repo: str,
  *,
  timeout_seconds: float = LOCAL_PULL_TIMEOUT_SECONDS,
  run_fn: Callable[..., Any] | None = None,
) -> dict[str, Any] | None:
  """Run ``git pull --ff-only`` in the local checkout, or return None when not applicable."""
  repo_root = resolve_local_git_repo(local_org_dir, owner, repo)
  if repo_root is None:
    return None
  cmd = ["git", "-C", str(repo_root), "pull", "--ff-only"]
  env = {**os.environ, "GIT_TERMINAL_PROMPT": "0"}
  runner = run_fn or subprocess.run
  try:
    res = runner(cmd, capture_output=True, text=True, timeout=timeout_seconds, env=env, check=False)
  except (OSError, subprocess.SubprocessError) as exc:
    logger.warning("Local git pull failed for %s: %s", repo_root, exc)
    return {"repo_root": str(repo_root), "ok": False, "output": str(exc)}
  output = f"{res.stdout or ''}{res.stderr or ''}".strip()
  ok = res.returncode == 0
  if ok:
    logger.info("Pulled merged changes into %s", repo_root)
  else:
    logger.warning("Local git pull failed in %s (exit %s): %s", repo_root, res.returncode, output)
  return {"repo_root": str(repo_root), "ok": ok, "output": output}


def schedule_local_git_pull(
  local_org_dir: str | Path | None,
  owner: str,
  repo: str,
  *,
  delay_seconds: float = LOCAL_PULL_DELAY_SECONDS,
) -> bool:
  """Schedule a best-effort ``git pull --ff-only`` after a merged PR has propagated."""
  repo_root = resolve_local_git_repo(local_org_dir, owner, repo)
  if repo_root is None:
    return False

  def _run() -> None:
    pull_local_git_repo(local_org_dir, owner, repo)

  if delay_seconds <= 0:
    _run()
    return True
  timer = threading.Timer(delay_seconds, _run)
  timer.daemon = True
  timer.start()
  return True


def focus_app_window(
  title_substring: str,
  *,
  excluded_classes: Sequence[str] = ("google-chrome.Google-chrome", "chromium.Chromium"),
) -> bool:
  """Activate an existing dedicated browser/app window matching ``title_substring`` on X11."""
  if not title_substring or not os.environ.get("DISPLAY"):
    return False
  wmctrl = shutil.which("wmctrl")
  if not wmctrl:
    return False
  try:
    out = subprocess.check_output([wmctrl, "-lx"], stderr=subprocess.DEVNULL, text=True, timeout=1.5)
  except Exception:
    return False
  needle = title_substring.lower()
  excl_lower = {c.lower() for c in excluded_classes}
  for raw_line in out.splitlines():
    parts = raw_line.split(None, 4)
    if len(parts) < 5:
      continue
    wid, _desk, wm_class, _host, win_title = parts
    if wm_class.lower() in excl_lower:
      continue
    if needle in win_title.lower():
      subprocess.run([wmctrl, "-i", "-a", wid], stderr=subprocess.DEVNULL, stdout=subprocess.DEVNULL, check=False, timeout=1.0)
      return True
  return False


def launch_browser(url: str) -> None:
  """Open ``url`` in a Chromium app window if available, else the default browser."""
  time.sleep(0.6)
  chrome = shutil.which("google-chrome") or shutil.which("chromium")
  if chrome and (os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY")):
    try:
      subprocess.Popen([chrome, f"--app={url}"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
      return
    except Exception:
      pass
  webbrowser.open(url)


def focus_or_launch_browser(url: str, *, title_substring: str = "") -> None:
  """Focus an existing dedicated app window matching ``title_substring`` or launch ``url`` in ``--app`` mode."""
  if title_substring and focus_app_window(title_substring):
    return
  launch_browser(url)


_PYTHON_EXE_RE = re.compile(r"^(?:python|pypy)(?:\d+(?:\.\d+)*)?$", re.I)
_PYTHON_TWO_ARG_OPTS = frozenset({"-W", "-X", "--check-hash-based-pycs"})


def is_matching_server_cmdline(
  argv: Sequence[str],
  *,
  entry_names: Sequence[str],
  module_names: Sequence[str],
  script_suffixes: Sequence[str],
) -> bool:
  """Return True if ``argv`` launches the matching web server (ignoring ``--export-static``, ``--help``, or ``-c``)."""
  args = [str(a) for a in argv if str(a)]
  if not args:
    return False
  for tok in args[1:]:
    if tok in ("-h", "--help", "--export-static") or tok.startswith("--export-static="):
      return False

  exe_name = Path(args[0]).name
  if _PYTHON_EXE_RE.fullmatch(exe_name):
    i = 1
    while i < len(args):
      tok = args[i]
      if tok == "-m":
        return i + 1 < len(args) and args[i + 1] in module_names
      if tok.startswith("-m") and len(tok) > 2:
        return tok[2:] in module_names
      if tok == "-c" or tok.startswith("-c"):
        return False
      if tok in _PYTHON_TWO_ARG_OPTS:
        i += 2
        continue
      if tok.startswith("-"):
        i += 1
        continue
      script_norm = tok.replace("\\", "/")
      script_base = Path(tok).name
      return script_base in entry_names or any(
        script_norm == suf or script_norm.endswith("/" + suf) for suf in script_suffixes
      )
    return False

  return exe_name in entry_names


def _ancestor_pids(pid: int | None = None) -> set[int]:
  cur = int(pid or os.getpid())
  seen = {cur}
  proc_root = Path("/proc")
  if not proc_root.is_dir():
    try:
      ppid = os.getppid()
      if ppid > 1:
        seen.add(ppid)
    except Exception:
      pass
    return seen
  while cur > 1:
    try:
      stat_txt = (proc_root / str(cur) / "stat").read_text(encoding="utf-8", errors="replace")
      rparen = stat_txt.rfind(")")
      if rparen < 0:
        break
      rest = stat_txt[rparen + 2 :].split()
      ppid = int(rest[1]) if len(rest) > 1 else 0
    except Exception:
      break
    if ppid <= 1 or ppid in seen:
      break
    seen.add(ppid)
    cur = ppid
  return seen


def iter_process_cmdlines() -> list[tuple[int, list[str]]]:
  """Enumerate ``(pid, argv)`` pairs for current-user processes via ``/proc`` (or ``ps`` on non-/proc POSIX)."""
  uid = os.getuid() if hasattr(os, "getuid") else None
  proc_root = Path("/proc")
  if proc_root.is_dir():
    entries: list[tuple[int, list[str]]] = []
    for child in proc_root.iterdir():
      if not child.name.isdigit():
        continue
      pid = int(child.name)
      try:
        if uid is not None and child.stat().st_uid != uid:
          continue
        raw = (child / "cmdline").read_bytes()
      except OSError:
        continue
      if not raw:
        continue
      argv = [p.decode("utf-8", errors="replace") for p in raw.split(b"\x00") if p]
      if argv:
        entries.append((pid, argv))
    return entries

  if sys.platform == "win32":
    return []
  cmd = ["ps"]
  if uid is not None:
    cmd.extend(["-u", str(uid)])
  cmd.extend(["-o", "pid=,args="])
  proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
  if proc.returncode != 0:
    return []
  out: list[tuple[int, list[str]]] = []
  for ln in proc.stdout.splitlines():
    stripped = ln.strip()
    if not stripped:
      continue
    parts = stripped.split(None, 1)
    if len(parts) != 2 or not parts[0].isdigit():
      continue
    try:
      argv = shlex.split(parts[1])
    except ValueError:
      argv = parts[1].split()
    out.append((int(parts[0]), argv))
  return out


def _is_pid_running(pid: int) -> bool:
  stat_path = Path(f"/proc/{pid}/stat")
  if stat_path.parent.parent.is_dir():
    try:
      stat_txt = stat_path.read_text(encoding="utf-8", errors="replace")
      rparen = stat_txt.rfind(")")
      if rparen >= 0:
        state_tok = stat_txt[rparen + 2 :].lstrip().split(None, 1)[0]
        if state_tok == "Z":
          return False
    except OSError:
      return False
  try:
    os.kill(pid, 0)
    return True
  except (ProcessLookupError, PermissionError, OSError):
    return False


def kill_other_server_instances(
  *,
  entry_names: Sequence[str],
  module_names: Sequence[str],
  script_suffixes: Sequence[str],
  label: str = "",
  timeout_seconds: float = 2.5,
  iter_cmdlines_fn: Callable[[], list[tuple[int, list[str]]]] | None = None,
  kill_fn: Callable[[int, int], None] | None = None,
  is_running_fn: Callable[[int], bool] | None = None,
) -> list[int]:
  """Terminate other running server instances matching ``entry_names`` / ``module_names`` / ``script_suffixes``."""
  if sys.platform == "win32" and iter_cmdlines_fn is None:
    return []
  excluded = _ancestor_pids()
  lister = iter_cmdlines_fn or iter_process_cmdlines
  targets = [
    pid
    for pid, argv in lister()
    if pid not in excluded
    and is_matching_server_cmdline(
      argv,
      entry_names=entry_names,
      module_names=module_names,
      script_suffixes=script_suffixes,
    )
  ]
  if not targets:
    return []

  killer = kill_fn or os.kill
  checker = is_running_fn or _is_pid_running
  signaled: list[int] = []
  for pid in targets:
    try:
      killer(pid, signal.SIGTERM)
      signaled.append(pid)
    except ProcessLookupError:
      pass
    except OSError:
      pass

  if not signaled:
    return []

  deadline = time.monotonic() + max(0.0, timeout_seconds)
  alive = list(signaled)
  while alive and time.monotonic() < deadline:
    time.sleep(0.05)
    alive = [pid for pid in alive if checker(pid)]

  if alive and hasattr(signal, "SIGKILL"):
    for pid in alive:
      try:
        killer(pid, signal.SIGKILL)
      except ProcessLookupError:
        pass
      except OSError:
        pass
    kill_deadline = time.monotonic() + 0.5
    while alive and time.monotonic() < kill_deadline:
      time.sleep(0.05)
      alive = [pid for pid in alive if checker(pid)]

  killed = sorted(set(signaled))
  if killed and label:
    print(f"Stopped {len(killed)} previous {label} server(s): {', '.join(str(p) for p in killed)}", flush=True)
  return killed


def server_registry_path(app_name: str) -> Path:
  """Return the localhost discovery file path for ``app_name``."""
  base = os.environ.get("DIFF_SAN_SERVER_REGISTRY_DIR", "").strip()
  root = Path(base).expanduser() if base else (Path.home() / ".cache" / "diff_san" / "servers")
  return root / f"{app_name}.json"


def unregister_running_server(app_name: str, *, pid: int | None = None) -> None:
  """Remove the server discovery file for ``app_name`` if it belongs to ``pid`` (default current process)."""
  path = server_registry_path(app_name)
  target_pid = int(pid or os.getpid())
  try:
    raw = path.read_text(encoding="utf-8")
    data = json.loads(raw)
    if isinstance(data, dict) and int(data.get("pid") or -1) == target_pid:
      path.unlink(missing_ok=True)
  except Exception:
    pass


def register_running_server(app_name: str, *, pid: int, port: int, url: str) -> Path:
  """Atomically record the running localhost server ``url``/``pid``/``port`` and clean up on normal exit."""
  path = server_registry_path(app_name)
  path.parent.mkdir(parents=True, exist_ok=True)
  payload = json.dumps({"app": app_name, "pid": int(pid), "port": int(port), "url": url})
  tmp = tempfile.NamedTemporaryFile("w", encoding="utf-8", dir=str(path.parent), delete=False)
  try:
    tmp.write(payload)
    tmp.close()
    os.replace(tmp.name, path)
  except Exception:
    if os.path.exists(tmp.name):
      os.unlink(tmp.name)
    raise
  atexit.register(unregister_running_server, app_name, pid=int(pid))
  return path


def _fetch_json_url(url: str, *, timeout: float = 0.8) -> dict[str, Any] | None:
  req = urllib.request.Request(url, method="GET", headers={"Accept": "application/json"})
  try:
    with urllib.request.urlopen(req, timeout=timeout) as resp:
      if resp.status != 200:
        return None
      parsed = json.loads(resp.read().decode("utf-8", errors="replace"))
      return parsed if isinstance(parsed, dict) else None
  except Exception:
    return None


def post_json(url: str, payload: dict[str, Any], *, timeout: float = 5.0) -> dict[str, Any]:
  """POST ``payload`` as JSON to a localhost server endpoint and return parsed JSON response."""
  data = json.dumps(payload).encode("utf-8")
  req = urllib.request.Request(
    url,
    data=data,
    method="POST",
    headers={"Content-Type": "application/json", "Accept": "application/json"},
  )
  with urllib.request.urlopen(req, timeout=timeout) as resp:
    raw = resp.read().decode("utf-8", errors="replace")
    parsed = json.loads(raw) if raw.strip() else {}
    return parsed if isinstance(parsed, dict) else {}


def probe_running_server(
  app_name: str,
  *,
  default_port: int,
  meta_path: str = "/api/meta",
  timeout: float = 0.8,
) -> dict[str, Any] | None:
  """Return ``{'url', 'meta'}`` if an instance of ``app_name`` already answers HTTP on registry or ``default_port``."""
  candidates: list[str] = []
  reg_path = server_registry_path(app_name)
  try:
    reg_data = json.loads(reg_path.read_text(encoding="utf-8"))
    reg_url = str(reg_data.get("url") or "").strip() if isinstance(reg_data, dict) else ""
    if reg_url:
      candidates.append(reg_url)
  except Exception:
    pass
  default_url = f"http://127.0.0.1:{int(default_port)}/"
  if default_url not in candidates and default_url.rstrip("/") not in [c.rstrip("/") for c in candidates]:
    candidates.append(default_url)

  norm_path = "/" + meta_path.lstrip("/")
  for base in candidates:
    clean_base = base.rstrip("/") + "/"
    meta = _fetch_json_url(clean_base.rstrip("/") + norm_path, timeout=timeout)
    if isinstance(meta, dict) and meta.get("app") == app_name:
      return {"url": clean_base, "meta": meta}
  return None


async def iter_version_sse_events(
  request: Any,
  *,
  get_version: Callable[[], int],
  shutdown_event: Any,
  on_connect: Callable[[], None],
  on_disconnect: Callable[[], None],
  event_field: str = "version",
  poll_interval: float = 0.25,
) -> AsyncIterator[bytes]:
  """Stream Server-Sent Events whenever ``get_version()`` advances, exiting promptly on disconnect or shutdown."""
  on_connect()
  try:
    last_ver = get_version()
    yield f"data: {json.dumps({event_field: last_ver})}\n\n".encode("utf-8")
    while not shutdown_event.is_set():
      try:
        if await request.is_disconnected():
          break
      except Exception:
        break
      cur_ver = get_version()
      if cur_ver != last_ver:
        last_ver = cur_ver
        yield f"data: {json.dumps({event_field: cur_ver})}\n\n".encode("utf-8")
      await asyncio.sleep(poll_interval)
  finally:
    on_disconnect()
